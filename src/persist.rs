//! Small files in the store directory, written atomically.
//!
//! * [`JsonFile`]: a bot's JSON state in memory and on disk. Every change is a function on the
//!   state, applied and saved under one lock, so two changes at the same moment both stay;
//!   reading never waits for the disk.
//! * One atomic write for every file the library and the bots write: a temporary file next to
//!   the target, its data on disk (fsync), then renamed over the target, so a stop at any
//!   moment leaves the old or the new file, never a short one ([`save_bytes_atomic`],
//!   [`save_json_atomic`], [`save_json_atomic_blocking`]).
//!
//! The format is `serde_json`'s pretty printing, as it always was: a file the bot wrote before
//! reads back, and one written now reads with an older image.

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
};

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use tracing::error;

// ── JsonFile ──────────────────────────────────────────────────────────────────

/// What [`JsonFile::open`] does with a file that is there but does not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfDamaged {
    /// Refuse to open it (the bot does not start): for state whose loss is worse than a bot
    /// that waits for someone to look.
    Fail,
    /// Move it aside (`<name>.corrupt-<unix time>`, logged as an error) and start from the
    /// default: for state the bot can lose or build again.
    Quarantine,
}

/// A bot's state of type `T`, kept in memory and in the JSON file `path`.
///
/// [`JsonFile::change`] applies a change to the state and saves it before the next change
/// starts: the change and its save happen under one lock, so no change is lost to another
/// that loaded the state before it and saved after it. [`JsonFile::read`] looks at the state
/// without waiting for a save. A missing file is `T::default()`; one that does not parse is
/// handled as [`IfDamaged`] says. Cheap to clone (all clones share the state).
///
/// ```no_run
/// # async fn example() -> anyhow::Result<()> {
/// use mxbot_common::persist::{IfDamaged, JsonFile};
///
/// #[derive(Default, serde::Serialize, serde::Deserialize)]
/// struct State {
///     confirmed_by: Vec<String>,
/// }
///
/// let state: JsonFile<State> = JsonFile::open("store/state.json", IfDamaged::Quarantine).await?;
/// let count = state
///     .change(|s| {
///         s.confirmed_by.push("@alice:example.org".to_owned());
///         s.confirmed_by.len()
///     })
///     .await?; // or `.unwrap_or_else(NotSaved::logged)` to log a failed save and go on
/// assert_eq!(state.read(|s| s.confirmed_by.len()), count);
/// # Ok(())
/// # }
/// ```
pub struct JsonFile<T> {
    inner: Arc<Inner<T>>,
}

impl<T> Clone for JsonFile<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

struct Inner<T> {
    path: PathBuf,
    if_damaged: IfDamaged,
    held: Mutex<Held<T>>,
    /// One change at a time, from the change through its save.
    writer: tokio::sync::Mutex<()>,
}

struct Held<T> {
    state: T,
    /// The state in memory is not what the file has (a save failed or was cut off): the next
    /// change saves even when it changes nothing.
    unsaved: bool,
}

/// A change that was applied in memory but could not be saved: its result, and why.
///
/// The change stays in memory (the bot goes on with it), and the next change saves it with
/// its own. `?` turns it into the error ([`anyhow::Error`]); [`NotSaved::logged`] logs it and
/// gives the result.
pub struct NotSaved<R> {
    pub value: R,
    pub error: anyhow::Error,
    path: PathBuf,
}

impl<R> NotSaved<R> {
    /// Log the failed save (as an error, with the file) and return the change's result.
    pub fn logged(self) -> R {
        error!(path = %self.path.display(), "Could not save the state: {:#}", self.error);
        self.value
    }

    /// The error, without the result.
    pub fn into_error(self) -> anyhow::Error {
        self.error
    }
}

impl<R> std::fmt::Debug for NotSaved<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotSaved")
            .field("path", &self.path)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<R> std::fmt::Display for NotSaved<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl<R> From<NotSaved<R>> for anyhow::Error {
    fn from(not_saved: NotSaved<R>) -> Self {
        not_saved.error
    }
}

impl<T> JsonFile<T>
where
    T: Serialize + DeserializeOwned + Default + Send,
{
    /// The state in `path`: `T::default()` when there is no file, a damaged file as
    /// `if_damaged` says. Nothing is written until the first change.
    pub async fn open(path: impl Into<PathBuf>, if_damaged: IfDamaged) -> Result<Self> {
        let path = path.into();
        let state = load(&path, if_damaged).await?;
        Ok(Self {
            inner: Arc::new(Inner {
                path,
                if_damaged,
                held: Mutex::new(Held {
                    state,
                    unsaved: false,
                }),
                writer: tokio::sync::Mutex::new(()),
            }),
        })
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Look at the state. `f` runs under the lock that changes take: keep it short, and take
    /// out what is needed after it (clones, counts).
    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.held().state)
    }

    /// Change the state with `f` and save it; `f`'s result. A change that leaves the state as
    /// it was writes nothing. A save that fails leaves the change in memory and returns it
    /// with the error ([`NotSaved`]); the next change saves both.
    ///
    /// Changes run one after another, each saved before the next begins, so a file never
    /// goes back to an older state. `f` must not wait (it is not async): do what needs the
    /// network before, and check again inside `f` what may have changed meanwhile.
    pub async fn change<R>(&self, f: impl FnOnce(&mut T) -> R) -> Result<R, NotSaved<R>> {
        let _writing = self.inner.writer.lock().await;
        let (value, data) = {
            let mut held = self.held();
            let before = serde_json::to_vec_pretty(&held.state).ok();
            let value = f(&mut held.state);
            let data = match serde_json::to_vec_pretty(&held.state) {
                Ok(data) => data,
                Err(error) => {
                    held.unsaved = true;
                    return Err(self.not_saved(value, error.into()));
                }
            };
            if !held.unsaved && before.as_deref() == Some(&data[..]) {
                return Ok(value);
            }
            held.unsaved = true;
            (value, data)
        };
        match write(&self.inner.path, data, Durable::Yes, None).await {
            Ok(()) => {
                self.held().unsaved = false;
                Ok(value)
            }
            Err(error) => Err(self.not_saved(value, error)),
        }
    }

    /// Read the file again, as at a start: what is in memory goes. A test's restart.
    pub async fn reload(&self) -> Result<()> {
        let _writing = self.inner.writer.lock().await;
        let state = load(&self.inner.path, self.inner.if_damaged).await?;
        *self.held() = Held {
            state,
            unsaved: false,
        };
        Ok(())
    }

    fn held(&self) -> MutexGuard<'_, Held<T>> {
        self.inner
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn not_saved<R>(&self, value: R, error: anyhow::Error) -> NotSaved<R> {
        NotSaved {
            value,
            error,
            path: self.inner.path.clone(),
        }
    }
}

// ── Loading ───────────────────────────────────────────────────────────────────

/// Load `path`, or `T::default()` when the file does not exist; a file that does not parse
/// is an error ([`IfDamaged::Fail`]).
pub async fn load_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    load(path, IfDamaged::Fail).await
}

/// Load `path` as [`load_json_or_default`] does, but a file that does not parse is moved
/// aside and `T::default()` returned ([`IfDamaged::Quarantine`]), so a damaged file costs its
/// contents instead of stopping the bot at every start. For state that can be rebuilt or lost
/// (markers, caches); keep [`load_json_or_default`] where losing it is worse than not
/// starting.
pub async fn load_json_or_quarantine<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    load(path, IfDamaged::Quarantine).await
}

async fn load<T: DeserializeOwned + Default>(path: &Path, if_damaged: IfDamaged) -> Result<T> {
    let raw = match tokio::fs::read(path).await {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    match serde_json::from_slice(&raw) {
        Ok(value) => Ok(value),
        Err(parse_error) if if_damaged == IfDamaged::Quarantine => {
            let aside = sidecar(path, &format!("corrupt-{}", unix_now()));
            tokio::fs::rename(path, &aside)
                .await
                .with_context(|| format!("Moving {} aside", path.display()))?;
            error!(path = %path.display(), moved_to = %aside.display(), %parse_error,
                   "Store file did not parse; moved aside, starting empty");
            Ok(T::default())
        }
        Err(parse_error) => Err(parse_error).with_context(|| format!("Parsing {}", path.display())),
    }
}

// ── The atomic write ──────────────────────────────────────────────────────────

/// Whether a write waits for its data to reach the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Durable {
    /// fsync of the file before the rename and of the directory after it: a power cut leaves
    /// the old or the new file.
    Yes,
    /// Only the rename: a reader never sees a half-written file, but a power cut may leave an
    /// empty or short one. For files rewritten every few seconds that describe the running
    /// process (status, heartbeat).
    No,
}

/// Write `value` as pretty JSON via a temporary file and rename ([`save_bytes_atomic`]).
pub async fn save_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let data = serde_json::to_vec_pretty(value)?;
    write(path, data, Durable::Yes, None).await
}

/// Write `data` to `path` atomically: a temporary file next to it with a unique name (two
/// writers of one file at the same moment do not share it), its data on disk (fsync), then
/// renamed over `path`, so a stop or a power cut leaves the old or the new file, never a
/// short one. The directory is created when missing.
pub async fn save_bytes_atomic(path: &Path, data: &[u8]) -> Result<()> {
    write(path, data.to_vec(), Durable::Yes, None).await
}

/// [`save_json_atomic`] for code that blocks anyway (a store behind a lock, in
/// `spawn_blocking`): the same write.
pub fn save_json_atomic_blocking<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let data = serde_json::to_vec_pretty(value)?;
    write_blocking(path, &data, Durable::Yes, None)
}

/// The one atomic write, off the async threads ([`write_blocking`]).
pub(crate) async fn write(
    path: &Path,
    data: Vec<u8>,
    durable: Durable,
    mode: Option<u32>,
) -> Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || write_blocking(&path, &data, durable, mode))
        .await
        .context("The write stopped")?
}

/// The one atomic write: `data` into a temporary file next to `path` (created with `mode`
/// when given, the umask notwithstanding), on disk when `durable`, then renamed over `path`.
/// On an error the temporary file goes and `path` stays as it was.
pub(crate) fn write_blocking(
    path: &Path,
    data: &[u8],
    durable: Durable,
    mode: Option<u32>,
) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Creating {}", parent.display()))?;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = sidecar(
        path,
        &format!(
            "tmp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let written = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(test)]
        if crash::slow_once(path) {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        #[cfg(test)]
        if let Some(stop) = crash::at(path) {
            if stop == crash::Stop::MidWrite {
                file.write_all(&data[..data.len() / 2])?;
            } else {
                file.write_all(data)?;
            }
            return Err(std::io::Error::other("stopped (test)"));
        }
        file.write_all(data)?;
        if durable == Durable::Yes {
            file.sync_all()?;
        }
        drop(file);
        // The umask may have taken bits away at creation.
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
        }
        std::fs::rename(&tmp, path)
    })();
    if let Err(error) = written {
        // A process killed here leaves the temporary file behind; nothing reads it.
        #[cfg(test)]
        if crash::at(path).is_some() {
            return Err(error).with_context(|| format!("Writing {}", tmp.display()));
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("Writing {}", path.display()));
    }
    // The rename itself on disk too (best effort: not every file system syncs a directory).
    if durable == Durable::Yes {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
}

/// `path` with `.suffix` appended to its file name (`state.json.tmp-1-0`).
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Tests stop a write of one file part-way, as a killed process would.
#[cfg(test)]
pub(crate) mod crash {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Stop {
        /// Half the data in the temporary file, then nothing more.
        MidWrite,
        /// All of it in the temporary file, but no rename.
        BeforeRename,
    }

    static AT: Mutex<Vec<(PathBuf, Stop)>> = Mutex::new(Vec::new());

    pub(crate) fn stop(path: &Path, how: Stop) {
        AT.lock().unwrap().push((path.to_owned(), how));
    }

    pub(crate) fn go_on(path: &Path) {
        AT.lock().unwrap().retain(|(p, _)| p != path);
    }

    pub(crate) fn at(path: &Path) -> Option<Stop> {
        let at = AT.lock().unwrap();
        at.iter().find(|(p, _)| p == path).map(|(_, how)| *how)
    }

    static SLOW: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// The next write of `path` takes its time (before its data go into the file).
    pub(crate) fn slow(path: &Path) {
        SLOW.lock().unwrap().push(path.to_owned());
    }

    pub(crate) fn slow_once(path: &Path) -> bool {
        let mut slow = SLOW.lock().unwrap();
        let before = slow.len();
        slow.retain(|p| p != path);
        slow.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    #[derive(Debug, Default, Clone, PartialEq, Serialize, serde::Deserialize)]
    struct State {
        #[serde(default)]
        seen: Vec<String>,
        #[serde(default)]
        counts: BTreeMap<String, u32>,
        #[serde(default)]
        last: Option<String>,
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn round_trip_is_atomic_and_missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let empty: HashMap<String, u32> = load_json_or_default(&path).await.unwrap();
        assert!(empty.is_empty());

        save_json_atomic(&path, &HashMap::from([("a".to_owned(), 1u32)]))
            .await
            .unwrap();
        let loaded: HashMap<String, u32> = load_json_or_default(&path).await.unwrap();
        assert_eq!(loaded.get("a"), Some(&1));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from("state.json")],
            "no temporary file left"
        );
    }

    #[tokio::test]
    async fn concurrent_writers_of_one_file_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("posted.json");
        let writes = (0..20u32).map(|i| {
            let path = path.clone();
            tokio::spawn(async move { save_json_atomic(&path, &i).await })
        });
        for write in writes {
            write.await.unwrap().unwrap();
        }
        let last: u32 = load_json_or_default(&path).await.unwrap();
        assert!(last < 20);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_corrupt_file_is_moved_aside_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(load_json_or_default::<HashMap<String, u32>>(&path)
            .await
            .is_err());
        let empty: HashMap<String, u32> = load_json_or_quarantine(&path).await.unwrap();
        assert!(empty.is_empty());
        assert!(!path.exists());
        let aside: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(
            aside.len() == 1 && aside[0].starts_with("state.json.corrupt-"),
            "{aside:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&aside[0])).unwrap(),
            "{ not json"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn changes_at_the_same_moment_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        let changes = (0..40u32).map(|i| {
            let file = file.clone();
            tokio::spawn(async move {
                file.change(|s| {
                    s.seen.push(format!("tap {i}"));
                    *s.counts.entry("taps".to_owned()).or_default() += 1;
                })
                .await
                .unwrap()
            })
        });
        for change in changes {
            change.await.unwrap();
        }
        assert_eq!(file.read(|s| s.seen.len()), 40);
        let reopened: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        reopened.read(|s| {
            assert_eq!(s.seen.len(), 40, "every change is in the file");
            assert_eq!(s.counts["taps"], 40);
            for i in 0..40 {
                assert!(s.seen.contains(&format!("tap {i}")));
            }
        });
        assert_eq!(names(dir.path()), ["state.json"], "no temporary file left");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_save_is_not_overtaken_by_the_next_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        crash::slow(&path);
        let first = tokio::spawn({
            let file = file.clone();
            async move { file.change(|s| s.seen.push("first".to_owned())).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        file.change(|s| s.seen.push("second".to_owned()))
            .await
            .unwrap();
        first.await.unwrap().unwrap();
        let on_disk: State = load_json_or_default(&path).await.unwrap();
        assert_eq!(on_disk.seen, ["first", "second"]);
    }

    /// The pattern before `JsonFile`: load, change, save, each on its own. Two that overlap
    /// lose one change; `JsonFile` keeps both (above).
    #[tokio::test]
    async fn load_then_save_with_a_gap_loses_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut first: State = load_json_or_default(&path).await.unwrap();
        let mut second: State = load_json_or_default(&path).await.unwrap();
        first.seen.push("first".to_owned());
        second.seen.push("second".to_owned());
        save_json_atomic(&path, &first).await.unwrap();
        save_json_atomic(&path, &second).await.unwrap();
        let on_disk: State = load_json_or_default(&path).await.unwrap();
        assert_eq!(on_disk.seen, ["second"], "the first change is gone");
    }

    #[tokio::test]
    async fn a_write_stopped_part_way_leaves_the_old_file_whole() {
        for stop in [crash::Stop::MidWrite, crash::Stop::BeforeRename] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.json");
            let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
            file.change(|s| s.last = Some("old".to_owned()))
                .await
                .unwrap();
            let old = std::fs::read(&path).unwrap();

            crash::stop(&path, stop);
            let not_saved = file
                .change(|s| {
                    s.last = Some("new".to_owned());
                    s.seen = (0..1000).map(|i| format!("entry {i}")).collect();
                    "the change's result"
                })
                .await
                .unwrap_err();
            crash::go_on(&path);
            assert_eq!(not_saved.value, "the change's result", "{stop:?}");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                old,
                "{stop:?}: the file is as it was"
            );
            assert_eq!(
                names(dir.path()).len(),
                2,
                "{stop:?}: the cut-off temporary file"
            );

            // the change stays in memory; a start reads the old file
            assert_eq!(file.read(|s| s.last.clone()).as_deref(), Some("new"));
            let started: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
            assert_eq!(started.read(|s| s.last.clone()).as_deref(), Some("old"));

            // the next change saves both, even one that changes nothing
            file.change(|_| ()).await.unwrap();
            let saved: State = load_json_or_default(&path).await.unwrap();
            assert_eq!(saved.last.as_deref(), Some("new"), "{stop:?}");
            assert_eq!(saved.seen.len(), 1000, "{stop:?}");
        }
    }

    #[tokio::test]
    async fn a_damaged_file_fails_or_is_moved_aside_as_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        for damage in [
            &b"{\"seen\": [\"a\""[..],
            &[0xff, 0xfe, b'{'][..],
            b"[1, 2]",
        ] {
            std::fs::write(&path, damage).unwrap();
            let refused = JsonFile::<State>::open(&path, IfDamaged::Fail).await;
            assert!(refused.is_err(), "{damage:?}");
            assert_eq!(std::fs::read(&path).unwrap(), damage, "left as it is");

            let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Quarantine).await.unwrap();
            assert_eq!(file.read(Clone::clone), State::default());
            assert!(!path.exists(), "nothing written before a change");
            let aside: Vec<String> = names(dir.path())
                .into_iter()
                .filter(|n| n.starts_with("state.json.corrupt-"))
                .collect();
            assert_eq!(aside.len(), 1, "{damage:?}");
            assert_eq!(std::fs::read(dir.path().join(&aside[0])).unwrap(), damage);
            std::fs::remove_file(dir.path().join(&aside[0])).unwrap();

            file.change(|s| s.seen.push("fresh".to_owned()))
                .await
                .unwrap();
            let saved: State = load_json_or_default(&path).await.unwrap();
            assert_eq!(saved.seen, ["fresh"]);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[tokio::test]
    async fn the_file_is_serde_jsons_pretty_print_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        let state = State {
            seen: vec!["a".to_owned(), "ü \"quoted\"".to_owned()],
            counts: BTreeMap::from([("b".to_owned(), 2), ("a".to_owned(), 1)]),
            last: None,
        };
        file.change(|s| *s = state.clone()).await.unwrap();
        let written = std::fs::read(&path).unwrap();

        // what the library wrote before JsonFile (`save_json_atomic`), byte for byte
        let before = dir.path().join("before.json");
        save_json_atomic(&before, &state).await.unwrap();
        assert_eq!(written, std::fs::read(&before).unwrap());
        assert_eq!(written, serde_json::to_vec_pretty(&state).unwrap());
        assert_eq!(
            String::from_utf8(written).unwrap(),
            "{\n  \"seen\": [\n    \"a\",\n    \"ü \\\"quoted\\\"\"\n  ],\n  \"counts\": {\n    \"a\": 1,\n    \"b\": 2\n  },\n  \"last\": null\n}"
        );
        // and a file written before reads back
        let reopened: JsonFile<State> = JsonFile::open(&before, IfDamaged::Fail).await.unwrap();
        assert_eq!(reopened.read(Clone::clone), state);
    }

    #[tokio::test]
    async fn a_change_that_changes_nothing_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        assert_eq!(file.change(|s| s.seen.len()).await.unwrap(), 0);
        assert!(!path.exists());
        file.change(|s| s.last = Some("x".to_owned()))
            .await
            .unwrap();
        std::fs::write(&path, "kept as it is, as nothing changed").unwrap();
        file.change(|s| s.last = Some("x".to_owned()))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "kept as it is, as nothing changed"
        );
    }

    #[tokio::test]
    async fn reload_reads_the_file_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        file.change(|s| s.last = Some("memory".to_owned()))
            .await
            .unwrap();
        save_json_atomic(
            &path,
            &State {
                last: Some("disk".to_owned()),
                ..State::default()
            },
        )
        .await
        .unwrap();
        file.reload().await.unwrap();
        assert_eq!(file.read(|s| s.last.clone()).as_deref(), Some("disk"));
    }

    #[tokio::test]
    async fn a_failed_save_is_an_error_for_question_mark_and_logged_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let file: JsonFile<State> = JsonFile::open(&path, IfDamaged::Fail).await.unwrap();
        crash::stop(&path, crash::Stop::BeforeRename);
        async fn propagated(file: &JsonFile<State>) -> Result<usize> {
            Ok(file.change(|s| s.seen.len()).await?)
        }
        file.change(|s| s.seen.push("a".to_owned()))
            .await
            .unwrap_or_else(NotSaved::logged);
        let error = propagated(&file).await.unwrap_err();
        crash::go_on(&path);
        assert!(format!("{error:#}").contains("stopped (test)"), "{error:#}");
    }
}
