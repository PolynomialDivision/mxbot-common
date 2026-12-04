//! The bot's status file: how its tasks, queues and Matrix sync are doing, for monitoring.
//!
//! When the environment variable [`STATUS_ENV`] names a file (e.g. `/app/status/status.json`),
//! [`crate::Bot`] writes it at start and every [`WRITE_EVERY`], atomically, whether the
//! homeserver answers or not: a monitoring exporter reads only this file (never the store) and
//! can tell "Matrix is down" (old `matrix.last_sync_ok`, every bot) from "a task is broken"
//! (one task's `last_err`, `consecutive_failures`) and from "the bot is frozen or dead" (an old
//! `written_at`). Without the variable nothing is written.
//!
//! What goes in:
//! * tasks: every [`crate::supervise`]d loop and [`crate::schedule`] job, and every
//!   [`crate::supervise::report`]: last round, last success, last error with a short
//!   sanitised reason ([`sanitize_reason`]), failures in a row, totals per outcome, the
//!   expected interval and the next due time where declared;
//! * Matrix: the last successful sync and the failed sync attempts since ([`sync_ok`],
//!   [`sync_failed`], called by [`crate::sync`]), and why the bot refuses to go on with its
//!   session, once it does ([`fatal`]: a token the homeserver rejects, another device's token,
//!   a new store under an old device ID), written at once, before the bot exits;
//! * queues: work waiting to be sent ([`queue`]), with the age of the oldest item;
//! * gauges: a few named numbers of the bot's own ([`gauge`]);
//! * labelled gauges: numbers of the bot's own with a fixed set of labels, a series per set of
//!   values ([`labelled_gauge`]: components by state, checks by source, one series per
//!   component), set one by one or replaced as a whole.
//!
//! ```no_run
//! use mxbot_common::status;
//!
//! let by_state = status::labelled_gauge("components", ["state"]);
//! by_state.set(["current"], 80.0);
//! by_state.set(["update"], 9.0);
//! // set anew each round: a component that is gone loses its series
//! let components = status::labelled_gauge("component", ["stack", "component", "level"]);
//! components.replace([(["caddy", "caddy", "update"], 1.0), (["immich", "server", "current"], 1.0)]);
//! ```
//!
//! Labelled gauges are bounded here and again by the exporter, which does not trust the file:
//! label names `[a-z_][a-z0-9_]*`, none of [`RESERVED_LABELS`] nor `__…`, at most [`MAX_LABELS`];
//! values cut to [`MAX_LABEL_VALUE`] characters, control characters made spaces; at most
//! [`MAX_FAMILIES`] gauges and [`MAX_SERIES`] series per bot, and the file at most
//! [`MAX_BYTES`]. A gauge over a limit is left out whole, never in part, and its series are
//! counted in `labelled_gauges_omitted`. The exporter (house-infra, `house-exporters
//! bot-status`) exports them as `mxbot_labelled_gauge{bot, name, <labels>}`.
//!
//! Schema (version 1), timestamps in Unix seconds, `null` when unknown:
//!
//! ```json
//! {"version": 1, "bot": "email-bot", "pid": 7, "started_at": 1761900000, "written_at": 1761900030,
//!  "matrix": {"last_sync_ok": 1761900029, "sync_failures": 0, "fatal_reason": null},
//!  "tasks": [{"name": "imap sync", "kind": "ticking", "expected_interval_s": 300, "within_s": 600,
//!             "last_tick": 1761900020, "last_ok": 1761900020, "last_err": null, "last_err_reason": null,
//!             "consecutive_failures": 0, "ok_total": 3, "failed_total": 0, "idle_total": 10,
//!             "gave_up_total": 0, "last_gave_up": null, "unavailable_total": 0,
//!             "last_outcome": "idle", "next_due": null}],
//!  "queues": [{"name": "email retry", "pending": 0, "oldest_age_s": null}],
//!  "gauges": [{"name": "members_held_rooms", "value": 2.0}],
//!  "labelled_gauges": [{"name": "components", "labels": ["state"],
//!                       "series": [{"values": ["current"], "value": 80.0}]}],
//!  "labelled_gauges_omitted": 0}
//! ```
//!
//! `last_ok` is the last healthy round, [`Alive::ok`](crate::supervise::Alive::ok) or
//! [`Alive::idle`](crate::supervise::Alive::idle); `gave_up_total` is counted in
//! `failed_total` too, `last_gave_up` is the last give-up (seen even when it came before a
//! reader's first look at the totals). `unavailable_total` counts the rounds another service
//! was down ([`Alive::unavailable`](crate::supervise::Alive::unavailable), in `failed_total`
//! too; `last_outcome` "unavailable"). New fields may be added within version 1
//! (`last_gave_up`, `unavailable_total`, `matrix.fatal_reason`, `labelled_gauges` and
//! `labelled_gauges_omitted` were); readers ignore unknown ones.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tracing::warn;

use crate::supervise::{self, TaskStatus};

/// Environment variable naming the status file, e.g. `/app/status/status.json`.
pub const STATUS_ENV: &str = "MXBOT_STATUS_FILE";

/// How often the file is written.
pub const WRITE_EVERY: Duration = Duration::from_secs(30);

/// The schema version in the file.
pub const VERSION: u32 = 1;

/// The longest reason kept, in characters.
pub const REASON_MAX: usize = 160;

static STARTED_AT: OnceLock<SystemTime> = OnceLock::new();

/// Where [`start`] writes, and for which bot: [`fatal`] writes there at once.
static TARGET: OnceLock<(PathBuf, String)> = OnceLock::new();

fn started_at() -> SystemTime {
    *STARTED_AT.get_or_init(SystemTime::now)
}

/// Start writing the status file named by [`STATUS_ENV`] for `bot`: now and every
/// [`WRITE_EVERY`], and with it the heartbeat file ([`crate::heartbeat`]) from the same
/// verdict ([`crate::health`]). Nothing without either variable; a second call does nothing.
/// Write errors are logged once and never stop the bot. [`crate::Bot`] calls this at start.
pub fn start(bot: impl Into<String>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    started_at();
    let path = std::env::var_os(STATUS_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if path.is_none() && !crate::heartbeat::configured() {
        return;
    }
    let bot = bot.into();
    if let Some(path) = &path {
        let _ = TARGET.set((path.clone(), bot.clone()));
    }
    STARTED.get_or_init(|| {
        tokio::spawn(async move {
            let warned = AtomicBool::new(false);
            loop {
                if let Some(path) = &path {
                    if let Err(error) = write(path, &bot).await {
                        if !warned.swap(true, Ordering::Relaxed) {
                            warn!(path = %path.display(), "Failed to write the status file (further errors suppressed): {error:#}");
                        }
                    }
                }
                crate::heartbeat::record(&crate::health::now()).await;
                tokio::time::sleep(WRITE_EVERY).await;
            }
        });
    });
}

/// Write the status of `bot` to `path` now, atomically, readable by everyone (0644): the
/// monitoring exporter reads it as another user, and it holds nothing secret.
///
/// A temporary file next to it, given its mode before the rename (the exporter never sees the
/// file without it), then renamed over the old one. Never synced to disk: the file is
/// rewritten every [`WRITE_EVERY`] and only describes the running process, so a file lost or
/// cut short by a power loss costs nothing (the exporter reports it unreadable until the next
/// write), while an fsync every 30 s per bot would wear the cache drive for no gain.
pub async fn write(path: &Path, bot: &str) -> anyhow::Result<()> {
    let data = encode(document(bot, SystemTime::now()))?;
    crate::persist::write(path, data, crate::persist::Durable::No, Some(0o644)).await
}

/// The file's bytes, at most [`MAX_BYTES`]: while larger, the last labelled gauge is left out
/// (whole, and counted), since an exporter refuses a larger file and with it everything else
/// in it.
pub fn encode(mut doc: Document) -> anyhow::Result<Vec<u8>> {
    loop {
        let data = serde_json::to_vec_pretty(&doc)?;
        if data.len() <= MAX_BYTES {
            return Ok(data);
        }
        // Without labelled gauges the file is what it was before them.
        let Some(last) = doc.labelled_gauges.pop() else {
            return Ok(data);
        };
        doc.labelled_gauges_omitted += last.series.len() as u64;
    }
}

// ── Matrix ────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MatrixState {
    last_sync_ok: Option<SystemTime>,
    sync_failures: u64,
}

fn matrix_state() -> &'static Mutex<MatrixState> {
    static MATRIX: Mutex<MatrixState> = Mutex::new(MatrixState {
        last_sync_ok: None,
        sync_failures: 0,
    });
    &MATRIX
}

/// A sync response arrived: the homeserver answers. Ends a run of failed attempts.
pub fn sync_ok() {
    let mut state = lock(matrix_state());
    state.last_sync_ok = Some(SystemTime::now());
    state.sync_failures = 0;
}

/// A sync attempt failed (the first sync, or the sync loop gave up and reconnects).
pub fn sync_failed() {
    lock(matrix_state()).sync_failures += 1;
}

/// The last successful sync and the failed attempts since.
pub fn matrix() -> (Option<SystemTime>, u64) {
    let state = *lock(matrix_state());
    (state.last_sync_ok, state.sync_failures)
}

fn fatal_state() -> &'static Mutex<Option<String>> {
    static FATAL: Mutex<Option<String>> = Mutex::new(None);
    &FATAL
}

/// The bot cannot go on with its Matrix session and is about to exit: `reason` (sanitised)
/// goes into the status file as `matrix.fatal_reason`, written now rather than at the next
/// round, since there will be none.
pub async fn fatal(reason: &str) {
    *lock(fatal_state()) = Some(sanitize_reason(reason));
    if let Some((path, bot)) = TARGET.get() {
        if let Err(error) = write(path, bot).await {
            warn!(path = %path.display(), "Failed to write the status file: {error:#}");
        }
    }
}

/// The reason given to [`fatal`], if the bot refused to go on.
pub fn fatal_reason() -> Option<String> {
    lock(fatal_state()).clone()
}

// ── Queues ────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct QueueState {
    pending: u64,
    /// The oldest item's age when it was set, and when it was set: the file shows its age at
    /// the time of writing.
    oldest: Option<(Duration, Instant)>,
}

type Named<T> = Mutex<Vec<(String, Arc<Mutex<T>>)>>;

fn queues() -> &'static Named<QueueState> {
    static QUEUES: Named<QueueState> = Mutex::new(Vec::new());
    &QUEUES
}

/// Work waiting to be sent (an outbox, a retry queue), in the status file under `name`.
/// The same name gives the same queue.
#[derive(Clone, Debug)]
pub struct Queue(Arc<Mutex<QueueState>>);

/// The queue named `name`, registered on first use (empty).
pub fn queue(name: impl Into<String>) -> Queue {
    Queue(named(queues(), name.into()))
}

impl Queue {
    /// `pending` items wait; the oldest has waited `oldest_age` (`None` when empty or unknown).
    /// The file adds the time since this call, so a queue set once an hour still shows the
    /// right age.
    pub fn set(&self, pending: u64, oldest_age: Option<Duration>) {
        let mut state = lock(&self.0);
        state.pending = pending;
        state.oldest = oldest_age.map(|age| (age, Instant::now()));
    }

    /// [`set`](Self::set) from the oldest item's creation time.
    pub fn set_since(&self, pending: u64, oldest: Option<SystemTime>) {
        let age = oldest.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
        self.set(pending, age);
    }
}

// ── Gauges ────────────────────────────────────────────────────────────────────

fn gauges() -> &'static Named<f64> {
    static GAUGES: Named<f64> = Mutex::new(Vec::new());
    &GAUGES
}

/// A number of the bot's own (rooms held, members waiting), in the status file under `name`.
/// The same name gives the same gauge.
#[derive(Clone, Debug)]
pub struct Gauge(Arc<Mutex<f64>>);

/// The gauge named `name`, registered on first use (0).
pub fn gauge(name: impl Into<String>) -> Gauge {
    Gauge(named(gauges(), name.into()))
}

impl Gauge {
    pub fn set(&self, value: f64) {
        *lock(&self.0) = value;
    }
}

// ── Labelled gauges ───────────────────────────────────────────────────────────

/// Most labels of a labelled gauge (the exporter adds `bot` and `name`).
pub const MAX_LABELS: usize = 8;

/// The longest name of a labelled gauge or of one of its labels, in characters.
pub const MAX_NAME: usize = 64;

/// The longest label value kept, in characters; a longer one is cut.
pub const MAX_LABEL_VALUE: usize = 128;

/// Most labelled gauges of a bot.
pub const MAX_FAMILIES: usize = 64;

/// Most series of all labelled gauges of a bot together: a series per component of an
/// inventory of 150, with room for the counts beside it.
pub const MAX_SERIES: usize = 512;

/// The largest status file the exporter reads (house-exporters `bot_status::MAX_BYTES`):
/// labelled gauges that would make the file larger are left out.
pub const MAX_BYTES: usize = 256 * 1024;

/// Label names a labelled gauge may not use: the exporter's own (`bot`, `name`), the ones
/// Prometheus sets at a scrape (`job`, `instance`) and those with a meaning in a histogram or
/// summary (`le`, `quantile`). Names starting with `__` are Prometheus' own too.
pub const RESERVED_LABELS: [&str; 6] = ["bot", "name", "job", "instance", "le", "quantile"];

#[derive(Debug, Default)]
struct Family {
    labels: Vec<String>,
    /// Why the family is never written (bad labels, a name taken with other labels).
    invalid: Option<String>,
    series: BTreeMap<Vec<String>, f64>,
}

fn families() -> &'static Named<Family> {
    static FAMILIES: Named<Family> = Mutex::new(Vec::new());
    &FAMILIES
}

/// Numbers of the bot's own with labels, one series per set of label values (components by
/// state, checks by source), in the status file under `name` with the label names `labels`.
/// `N` is the number of labels: every series gives exactly that many values.
///
/// The same name and labels give the same gauge. A name or labels the exporter would refuse
/// (an empty or long name, a label name not `[a-z_][a-z0-9_]*`, reserved ([`RESERVED_LABELS`],
/// `__…`), given twice, more than [`MAX_LABELS`]) or a name already taken with other labels
/// make a gauge that is logged once and never written: its series count as omitted.
#[derive(Clone, Debug)]
pub struct LabelledGauge<const N: usize>(Arc<Mutex<Family>>);

/// The labelled gauge named `name` with the label names `labels`, registered on first use
/// (without series).
pub fn labelled_gauge<const N: usize>(
    name: impl Into<String>,
    labels: [&str; N],
) -> LabelledGauge<N> {
    let name = name.into();
    let labels: Vec<String> = labels.iter().map(|l| (*l).to_owned()).collect();
    let mut registry = lock(families());
    if let Some((_, family)) = registry
        .iter()
        .find(|(n, family)| *n == name && lock(family).labels == labels)
    {
        return LabelledGauge(Arc::clone(family));
    }
    let invalid = family_error(&name, &labels).or_else(|| {
        registry
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, family)| {
                format!(
                    "the name is taken with the labels {:?}",
                    lock(family).labels
                )
            })
    });
    if let Some(why) = &invalid {
        warn!(gauge = %name, "Labelled gauge {labels:?} is not written to the status file: {why}");
    }
    let family = Arc::new(Mutex::new(Family {
        labels,
        invalid,
        series: BTreeMap::new(),
    }));
    registry.push((name, Arc::clone(&family)));
    LabelledGauge(family)
}

/// Why the exporter would refuse a labelled gauge of this name and labels.
fn family_error(name: &str, labels: &[String]) -> Option<String> {
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Some(format!(
            "the name must be 1 to {MAX_NAME} characters without control characters"
        ));
    }
    if labels.len() > MAX_LABELS {
        return Some(format!("more than {MAX_LABELS} labels"));
    }
    for (i, label) in labels.iter().enumerate() {
        if let Some(why) = label_name_error(label) {
            return Some(format!("label {label:?}: {why}"));
        }
        if labels[..i].contains(label) {
            return Some(format!("label {label:?} is given twice"));
        }
    }
    None
}

/// Why `label` cannot be a label name of a labelled gauge.
pub fn label_name_error(label: &str) -> Option<&'static str> {
    let mut chars = label.chars();
    let well_formed = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !well_formed {
        Some("not [a-z_][a-z0-9_]*")
    } else if label.len() > MAX_NAME {
        Some("too long")
    } else if label.starts_with("__") || RESERVED_LABELS.contains(&label) {
        Some("reserved")
    } else {
        None
    }
}

/// A label value as the file carries it: control characters made spaces, at most
/// [`MAX_LABEL_VALUE`] characters.
pub fn label_value(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_LABEL_VALUE)
        .collect()
}

impl<const N: usize> LabelledGauge<N> {
    /// The series with these label values (in the order of the labels) is `value`. A value
    /// that is not finite is not written (as with [`Gauge`]).
    pub fn set<S: AsRef<str>>(&self, values: [S; N], value: f64) {
        lock(&self.0).series.insert(owned(values), value);
    }

    /// The series with these label values is gone.
    pub fn remove<S: AsRef<str>>(&self, values: [S; N]) {
        lock(&self.0).series.remove(&owned(values));
    }

    /// Exactly these series from now on: one not given is gone (a family set anew each round,
    /// "every component and its state"). Of label values given twice the last counts.
    pub fn replace<S: AsRef<str>>(&self, series: impl IntoIterator<Item = ([S; N], f64)>) {
        let series = series
            .into_iter()
            .map(|(values, value)| (owned(values), value))
            .collect();
        lock(&self.0).series = series;
    }

    /// No series.
    pub fn clear(&self) {
        lock(&self.0).series.clear();
    }
}

fn owned<S: AsRef<str>, const N: usize>(values: [S; N]) -> Vec<String> {
    values.iter().map(|v| v.as_ref().to_owned()).collect()
}

/// Every labelled gauge within the limits, and how many series were left out: those of a
/// gauge that is invalid or over [`MAX_FAMILIES`] or [`MAX_SERIES`] (a gauge is written whole
/// or not at all), and those whose label values became equal to an earlier one's when cut.
fn labelled_docs() -> (Vec<LabelledGaugeDoc>, u64) {
    let registry = lock(families());
    let guards: Vec<_> = registry
        .iter()
        .map(|(name, family)| (name.as_str(), lock(family)))
        .collect();
    bounded(guards.iter().map(|(name, family)| (*name, &**family)))
}

fn bounded<'a>(
    families: impl Iterator<Item = (&'a str, &'a Family)>,
) -> (Vec<LabelledGaugeDoc>, u64) {
    let mut out: Vec<LabelledGaugeDoc> = Vec::new();
    let mut omitted = 0u64;
    let mut total = 0usize;
    for (name, family) in families {
        let mut seen = HashSet::new();
        let mut series = Vec::new();
        for (values, value) in &family.series {
            if !value.is_finite() {
                continue;
            }
            let values: Vec<String> = values.iter().map(|v| label_value(v)).collect();
            if seen.insert(values.clone()) {
                series.push(SeriesDoc {
                    values,
                    value: *value,
                });
            } else {
                omitted += 1;
            }
        }
        if family.invalid.is_some()
            || out.len() == MAX_FAMILIES
            || total + series.len() > MAX_SERIES
        {
            omitted += series.len() as u64;
            continue;
        }
        total += series.len();
        out.push(LabelledGaugeDoc {
            name: name.to_owned(),
            labels: family.labels.clone(),
            series,
        });
    }
    (out, omitted)
}

fn named<T: Default>(registry: &Named<T>, name: String) -> Arc<Mutex<T>> {
    let mut registry = lock(registry);
    if let Some((_, value)) = registry.iter().find(|(n, _)| *n == name) {
        return Arc::clone(value);
    }
    let value = Arc::new(Mutex::new(T::default()));
    registry.push((name, Arc::clone(&value)));
    value
}

// ── The document ──────────────────────────────────────────────────────────────

/// The status file's contents.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Document {
    pub version: u32,
    pub bot: String,
    pub pid: u32,
    pub started_at: Option<u64>,
    pub written_at: Option<u64>,
    pub matrix: MatrixDoc,
    pub tasks: Vec<TaskDoc>,
    pub queues: Vec<QueueDoc>,
    pub gauges: Vec<GaugeDoc>,
    /// Gauges with labels ([`labelled_gauge`]); a field of its own, not entries of `gauges`,
    /// so an exporter from before them reads the file as it did.
    pub labelled_gauges: Vec<LabelledGaugeDoc>,
    /// Series of labelled gauges left out for a limit.
    pub labelled_gauges_omitted: u64,
    /// Healthy now, or why not ([`crate::health`]).
    pub health: crate::health::Verdict,
    /// The binary answers `--healthcheck` ([`crate::health::check_if_asked`]).
    pub healthcheck: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MatrixDoc {
    pub last_sync_ok: Option<u64>,
    pub sync_failures: u64,
    /// Why the bot refused to go on with its session ([`fatal`]); `null` while it runs.
    pub fatal_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TaskDoc {
    pub name: String,
    pub kind: &'static str,
    pub expected_interval_s: Option<u64>,
    pub within_s: Option<u64>,
    pub last_tick: Option<u64>,
    pub last_ok: Option<u64>,
    pub last_err: Option<u64>,
    pub last_err_reason: Option<String>,
    pub consecutive_failures: u64,
    pub ok_total: u64,
    pub failed_total: u64,
    pub idle_total: u64,
    pub gave_up_total: u64,
    pub last_gave_up: Option<u64>,
    pub unavailable_total: u64,
    pub last_outcome: Option<&'static str>,
    pub next_due: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct QueueDoc {
    pub name: String,
    pub pending: u64,
    pub oldest_age_s: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct GaugeDoc {
    pub name: String,
    pub value: f64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct LabelledGaugeDoc {
    pub name: String,
    /// The label names, in the order of each series' `values`.
    pub labels: Vec<String>,
    pub series: Vec<SeriesDoc>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct SeriesDoc {
    pub values: Vec<String>,
    pub value: f64,
}

/// The status of this process as of `now`.
pub fn document(bot: &str, now: SystemTime) -> Document {
    let (last_sync_ok, sync_failures) = matrix();
    let queues = lock(queues())
        .iter()
        .map(|(name, state)| {
            let state = lock(state);
            QueueDoc {
                name: name.clone(),
                pending: state.pending,
                oldest_age_s: state.oldest.map(|(age, at)| (age + at.elapsed()).as_secs()),
            }
        })
        .collect();
    let gauges = lock(gauges())
        .iter()
        .map(|(name, value)| GaugeDoc {
            name: name.clone(),
            value: *lock(value),
        })
        .filter(|gauge| gauge.value.is_finite())
        .collect();
    let (labelled_gauges, labelled_gauges_omitted) = labelled_docs();
    Document {
        version: VERSION,
        bot: bot.to_owned(),
        pid: std::process::id(),
        started_at: unix(Some(started_at())),
        written_at: unix(Some(now)),
        matrix: MatrixDoc {
            last_sync_ok: unix(last_sync_ok),
            sync_failures,
            fatal_reason: fatal_reason(),
        },
        tasks: supervise::snapshot().into_iter().map(task_doc).collect(),
        queues,
        gauges,
        labelled_gauges,
        labelled_gauges_omitted,
        health: crate::health::now(),
        healthcheck: crate::health::answers_flag(),
    }
}

fn task_doc(task: TaskStatus) -> TaskDoc {
    TaskDoc {
        name: task.name,
        kind: task.kind.as_str(),
        expected_interval_s: task.expected.map(|d| d.as_secs()),
        within_s: task.within.map(|d| d.as_secs()),
        last_tick: unix(task.last_tick),
        last_ok: unix(task.last_ok),
        last_err: unix(task.last_err),
        last_err_reason: task.last_err_reason,
        consecutive_failures: task.consecutive_failures,
        ok_total: task.ok_total,
        failed_total: task.failed_total,
        idle_total: task.idle_total,
        gave_up_total: task.gave_up_total,
        last_gave_up: unix(task.last_gave_up),
        unavailable_total: task.unavailable_total,
        last_outcome: task.last_outcome.map(supervise::Outcome::as_str),
        next_due: unix(task.next_due),
    }
}

fn unix(at: Option<SystemTime>) -> Option<u64> {
    at.and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

// ── Reasons ───────────────────────────────────────────────────────────────────

/// Parts of a name that make it a secret's key in `key=value` (anywhere in the name).
const SECRET_PARTS: [&str; 10] = [
    "token", "secret", "password", "passwd", "pass", "key", "auth", "sig", "session", "cookie",
];

/// Names that make it a secret's key in `key: value` too (the whole name, any case).
const SECRET_NAMES: [&str; 16] = [
    "token",
    "access_token",
    "password",
    "passwd",
    "pass",
    "secret",
    "api_key",
    "apikey",
    "x-api-key",
    "authorization",
    "auth",
    "bearer",
    "basic",
    "cookie",
    "session",
    "key",
];

/// Endings that make a name a secret's key in `key: value` (`refresh_token`, `client_secret`,
/// `private_key`, `Proxy-Authorization`, `Set-Cookie`).
const SECRET_ENDINGS: [&str; 9] = [
    "token",
    "password",
    "passwd",
    "secret",
    "_key",
    "-key",
    "apikey",
    "cookie",
    "authorization",
];

/// What ends a value without quotes: `password=x&next`, `{"token":x,"next"}`, `key: x y`.
const VALUE_ENDS: [char; 9] = [' ', ',', ';', '&', '}', ']', ')', '"', '\''];

/// What ends a cookie header's value without quotes (`Cookie: a=1; b=2`): only a quote.
const COOKIE_ENDS: [char; 2] = ['"', '\''];

/// `raw` (an error message) made safe and short for a status file and a health check: one
/// line; URLs without user info, query or fragment; the value of every secret-ish key
/// (`token`, `password`, `api_key`, `Authorization`, … followed by `:` or `=`, with or
/// without spaces and quotes, any case, as in `{"access_token":"…"}` or `password:x`) and
/// `Bearer`/`Basic` credentials replaced by `<redacted>`, long token-like words too; at most
/// [`REASON_MAX`] characters.
pub fn sanitize_reason(raw: &str) -> String {
    let mut tokens = Vec::new();
    let mut rest = raw;
    while let Some(at) = rest.find("://") {
        let scheme_start = rest[..at]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .last()
            .map_or(at, |(i, _)| i);
        if scheme_start == at {
            lex(&rest[..at + 3], &mut tokens);
            rest = &rest[at + 3..];
            continue;
        }
        lex(&rest[..scheme_start], &mut tokens);
        let end = rest[at + 3..]
            .find(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '`')
            })
            .map_or(rest.len(), |i| at + 3 + i);
        tokens.push(Token::Done(clean_url(
            &rest[scheme_start..at],
            &rest[at + 3..end],
        )));
        rest = &rest[end..];
    }
    lex(rest, &mut tokens);
    truncate(redact(&tokens).trim(), REASON_MAX)
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    /// One separator; white space of any length is one `' '`.
    Sep(char),
    /// Already cleaned (a URL).
    Done(String),
}

/// Words and the separators between them: white space, quotes, brackets, braces, parentheses,
/// `,` `:` `;` `=` `&` `?`.
fn lex(text: &str, out: &mut Vec<Token>) {
    let mut word = String::new();
    for c in text.chars() {
        let sep = if c.is_whitespace() || c.is_control() {
            Some(' ')
        } else if matches!(
            c,
            '"' | '\''
                | '`'
                | '{'
                | '}'
                | '['
                | ']'
                | '('
                | ')'
                | ','
                | ':'
                | ';'
                | '='
                | '&'
                | '?'
        ) {
            Some(c)
        } else {
            None
        };
        match sep {
            None => word.push(c),
            Some(sep) => {
                if !word.is_empty() {
                    out.push(Token::Word(std::mem::take(&mut word)));
                }
                if !(sep == ' ' && out.last() == Some(&Token::Sep(' '))) {
                    out.push(Token::Sep(sep));
                }
            }
        }
    }
    if !word.is_empty() {
        out.push(Token::Word(word));
    }
}

fn redact(tokens: &[Token]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Sep(c) => {
                out.push(*c);
                i += 1;
            }
            Token::Done(text) => {
                out.push_str(text);
                i += 1;
            }
            Token::Word(word) => {
                if let Some(value) = secret_value_at(tokens, i) {
                    out.push_str(word);
                    for between in &tokens[i + 1..value] {
                        if let Token::Sep(c) = between {
                            out.push(*c);
                        }
                    }
                    // A cookie header's value is a list of pairs: all of it, to its end.
                    let ends: &[char] = if word.to_ascii_lowercase().contains("cookie") {
                        &COOKIE_ENDS
                    } else {
                        &VALUE_ENDS
                    };
                    i = redact_value(tokens, value, ends, &mut out);
                } else if let Some(value) = credential_at(tokens, i) {
                    out.push_str(word);
                    out.push(' ');
                    i = redact_value(tokens, value, &VALUE_ENDS, &mut out);
                } else {
                    out.push_str(if looks_like_token(word) {
                        "<redacted>"
                    } else {
                        word
                    });
                    i += 1;
                }
            }
        }
    }
    out
}

/// When the word at `i` is a secret's key (followed by quotes or spaces, then `:` or `=`,
/// then spaces): where its value starts.
fn secret_value_at(tokens: &[Token], i: usize) -> Option<usize> {
    let Token::Word(word) = &tokens[i] else {
        return None;
    };
    let name = word
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    let mut j = i + 1;
    while matches!(tokens.get(j), Some(Token::Sep('"' | '\'' | '`' | ' '))) {
        j += 1;
    }
    let secret = match tokens.get(j) {
        Some(Token::Sep(':')) => secret_name(&name),
        Some(Token::Sep('=')) => {
            secret_name(&name) || SECRET_PARTS.iter().any(|part| name.contains(part))
        }
        _ => false,
    };
    if !secret {
        return None;
    }
    j += 1;
    while matches!(tokens.get(j), Some(Token::Sep(' '))) {
        j += 1;
    }
    Some(j)
}

fn secret_name(name: &str) -> bool {
    SECRET_NAMES.contains(&name)
        || SECRET_ENDINGS.iter().any(|end| name.ends_with(end))
        || name.starts_with("session")
}

/// When the word at `i` is `Bearer` or `Basic` followed by a space and a value: where the
/// value starts.
fn credential_at(tokens: &[Token], i: usize) -> Option<usize> {
    let Some(Token::Word(word)) = tokens.get(i) else {
        return None;
    };
    let scheme = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
    (scheme
        && tokens.get(i + 1) == Some(&Token::Sep(' '))
        && matches!(tokens.get(i + 2), Some(Token::Word(_) | Token::Done(_))))
    .then_some(i + 2)
}

/// The value at `start` replaced by `<redacted>` (quoted: up to its closing quote, which is
/// kept; a `Bearer`/`Basic` before the credential is kept too); returns where it ends.
fn redact_value(tokens: &[Token], start: usize, ends: &[char], out: &mut String) -> usize {
    if let Some(Token::Sep(quote @ ('"' | '\'' | '`'))) = tokens.get(start) {
        out.push(*quote);
        let mut j = start + 1;
        while j < tokens.len() && tokens[j] != Token::Sep(*quote) {
            j += 1;
        }
        if j > start + 1 {
            out.push_str("<redacted>");
        }
        if j < tokens.len() {
            out.push(*quote);
            j += 1;
        }
        return j;
    }
    let mut start = start;
    if let Some(value) = credential_at(tokens, start) {
        if let Token::Word(scheme) = &tokens[start] {
            out.push_str(scheme);
            out.push(' ');
        }
        start = value;
    }
    let mut j = start;
    while let Some(token) = tokens.get(j) {
        if matches!(token, Token::Sep(c) if ends.contains(c)) {
            break;
        }
        j += 1;
    }
    if j > start {
        out.push_str("<redacted>");
    }
    j
}

/// `scheme://user:pass@host/path?query#fragment` → `scheme://host/path`, the host and the
/// path's parts cleaned as any text. The user info ends at the last `@` before the query, so a `/` in a
/// password does not leave the rest of it as the host.
fn clean_url(scheme: &str, rest: &str) -> String {
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let rest = rest.rfind('@').map_or(rest, |at| &rest[at + 1..]);
    // The host and each part of the path (a host never holds a secret, but text glued to it
    // without a space might).
    let parts: Vec<String> = rest
        .split('/')
        .map(|part| {
            let mut tokens = Vec::new();
            lex(part, &mut tokens);
            redact(&tokens)
        })
        .collect();
    format!("{scheme}://{}", parts.join("/"))
}

/// 24+ characters of letters and digits (both) and `_-+/=.`: an access token, an API key, a
/// signature.
fn looks_like_token(word: &str) -> bool {
    let word = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
    word.chars().count() >= 24
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.'))
        && word.chars().any(|c| c.is_ascii_digit())
        && word.chars().any(|c| c.is_ascii_alphabetic())
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(max - 1).collect();
    short.push('…');
    short
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task<'a>(doc: &'a Document, name: &str) -> &'a TaskDoc {
        doc.tasks
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("task {name} listed"))
    }

    #[test]
    fn reasons_lose_credentials_and_stay_short() {
        assert_eq!(sanitize_reason("LOGIN refused"), "LOGIN refused");
        assert_eq!(
            sanitize_reason(
                "error sending request for url (https://user:hunter2@imap.example.org/x?access_token=syt_abc#f)"
            ),
            "error sending request for url (https://imap.example.org/x"
        );
        assert_eq!(
            sanitize_reason("GET /api?api_key=abc&city=Berlin failed"),
            "GET /api?api_key=<redacted>&city=Berlin failed"
        );
        assert_eq!(
            sanitize_reason("Authorization: Bearer syt_Zm9vYmFy_abcdef"),
            "Authorization: Bearer <redacted>"
        );
        assert_eq!(
            sanitize_reason("password: hunter2 wrong"),
            "password: <redacted> wrong"
        );
        assert_eq!(
            sanitize_reason("token mfy_0123456789abcdefABCDEF0123 expired"),
            "token <redacted> expired"
        );
        assert_eq!(
            sanitize_reason("https://graph.example/v1/a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4/images"),
            "https://graph.example/v1/<redacted>/images"
        );
        assert_eq!(sanitize_reason("two\nlines\t here"), "two lines here");
        let long = sanitize_reason(&"word ".repeat(100));
        assert_eq!(long.chars().count(), REASON_MAX);
        assert!(long.ends_with('…'));
        // Room and event IDs, plain words and short numbers stay readable.
        assert_eq!(
            sanitize_reason("M_FORBIDDEN in !abc:example.org (HTTP 403)"),
            "M_FORBIDDEN in !abc:example.org (HTTP 403)"
        );
    }

    #[test]
    fn every_shape_of_secret_loses_its_value() {
        for (raw, clean) in [
            (
                r#"{"access_token":"syt_abc","user":"anna"}"#,
                r#"{"access_token":"<redacted>","user":"anna"}"#,
            ),
            (
                r#"{"token": "two words", "next": 3}"#,
                r#"{"token": "<redacted>", "next": 3}"#,
            ),
            ("password:hunter2", "password:<redacted>"),
            (
                "PASSWORD = hunter2 rejected",
                "PASSWORD = <redacted> rejected",
            ),
            ("'passwd'='hunter 2' x", "'passwd'='<redacted>' x"),
            (
                "Authorization:Bearer x then",
                "Authorization:Bearer <redacted> then",
            ),
            (
                "authorization: Basic dXNlcjpw",
                "authorization: Basic <redacted>",
            ),
            ("Basic dXNlcjpw refused", "Basic <redacted> refused"),
            ("secret: s3cr3t, retry", "secret: <redacted>, retry"),
            ("api_key: abc123 invalid", "api_key: <redacted> invalid"),
            ("apikey=abc123", "apikey=<redacted>"),
            ("X-Api-Key: abc123", "X-Api-Key: <redacted>"),
            ("x-api-key:abc:def", "x-api-key:<redacted>"),
            (
                "client_secret=abc&grant=x",
                "client_secret=<redacted>&grant=x",
            ),
            ("refresh_token: r1", "refresh_token: <redacted>"),
            ("session: s1 expired", "session: <redacted> expired"),
            ("Cookie: sid=1; theme=dark", "Cookie: <redacted>"),
            ("key = k1", "key = <redacted>"),
            ("https://user:pa/ss@host", "https://host"),
            (
                "https://user:pa/ss@host/x?y=1#z done",
                "https://host/x done",
            ),
            (
                "url https://u:p@h:8443/a/b,password:x",
                "url https://h:8443/a/b,password:<redacted>",
            ),
        ] {
            assert_eq!(sanitize_reason(raw), clean, "{raw}");
        }
        // Ordinary messages with colons and equals signs stay as they are.
        for plain in [
            "error: connection refused at 12:30",
            "M_LIMIT_EXCEEDED retry_after_ms=2000",
            "@anna:example.org left !room:example.org",
            "token expired",
        ] {
            assert_eq!(sanitize_reason(plain), plain);
        }
        // Still bounded and on one line.
        let long = sanitize_reason(&format!("{{\"password\":\"x\"}}\n{}", "y ".repeat(200)));
        assert!(long.starts_with(r#"{"password":"<redacted>"} y"#));
        assert_eq!(long.chars().count(), REASON_MAX);
    }

    #[test]
    fn the_document_lists_tasks_queues_gauges_and_the_sync() {
        let alive = supervise::report("status doc under test");
        alive.expect_every(Duration::from_secs(600));
        alive.ok();
        alive.failed("IMAP https://u:p@mail.example/?x=1 down");
        alive.failed("still down");
        let outbox = queue("outbox under test");
        outbox.set(3, Some(Duration::from_secs(120)));
        gauge("held under test").set(2.0);
        gauge("nan under test").set(f64::NAN);
        sync_failed();
        sync_ok();
        sync_failed();

        let now = SystemTime::now();
        let doc = document("test-bot", now);
        assert_eq!(doc.version, 1);
        assert_eq!(doc.bot, "test-bot");
        assert_eq!(doc.pid, std::process::id());
        assert!(doc.started_at <= doc.written_at);
        assert!(doc.matrix.last_sync_ok.is_some());
        assert!(doc.matrix.sync_failures >= 1);

        let t = task(&doc, "status doc under test");
        assert_eq!(t.kind, "reported");
        assert_eq!(t.expected_interval_s, Some(600));
        assert_eq!(t.within_s, None);
        assert_eq!((t.ok_total, t.failed_total, t.idle_total), (1, 2, 0));
        assert_eq!(t.consecutive_failures, 2);
        assert_eq!(t.last_outcome, Some("failed"));
        assert_eq!(t.last_err_reason.as_deref(), Some("still down"));
        assert!(t.last_ok.is_some() && t.last_err.is_some());
        assert_eq!(t.last_gave_up, None);

        let q = doc
            .queues
            .iter()
            .find(|q| q.name == "outbox under test")
            .unwrap();
        assert_eq!(q.pending, 3);
        assert!(q.oldest_age_s.unwrap() >= 120);
        assert!(doc
            .gauges
            .iter()
            .any(|g| g.name == "held under test" && g.value == 2.0));
        assert!(
            !doc.gauges.iter().any(|g| g.name == "nan under test"),
            "not a number"
        );

        // The same name is the same queue / gauge / report.
        queue("outbox under test").set(0, None);
        let doc = document("test-bot", now);
        let q = doc
            .queues
            .iter()
            .find(|q| q.name == "outbox under test")
            .unwrap();
        assert_eq!((q.pending, q.oldest_age_s), (0, None));
        supervise::report("status doc under test").idle();
        let doc = document("test-bot", now);
        let t = task(&doc, "status doc under test");
        assert_eq!((t.idle_total, t.consecutive_failures), (1, 0));
        assert_eq!(t.last_outcome, Some("idle"));
        assert_eq!(
            t.last_err_reason.as_deref(),
            Some("still down"),
            "the last error stays"
        );
    }

    fn labelled<'a>(doc: &'a Document, name: &str) -> Option<&'a LabelledGaugeDoc> {
        doc.labelled_gauges.iter().find(|g| g.name == name)
    }

    fn values(gauge: &LabelledGaugeDoc) -> Vec<(Vec<&str>, f64)> {
        gauge
            .series
            .iter()
            .map(|s| (s.values.iter().map(String::as_str).collect(), s.value))
            .collect()
    }

    #[test]
    fn labelled_gauges_are_set_replaced_and_written_beside_the_gauges() {
        let by_state = labelled_gauge("by state under test", ["state"]);
        by_state.set(["current"], 80.0);
        by_state.set(["update"], 9.0);
        by_state.set(["unknown"], f64::NAN);
        // the same name and labels: the same gauge
        labelled_gauge("by state under test", ["state"]).set(["upgrade"], 2.0);
        let components = labelled_gauge("components under test", ["stack", "component"]);
        components.replace([(["caddy", "caddy"], 1.0), (["immich", "server"], 1.0)]);
        gauge("plain under test").set(4.0);

        let doc = document("test-bot", SystemTime::now());
        let states = labelled(&doc, "by state under test").expect("written");
        assert_eq!(states.labels, ["state"]);
        assert_eq!(
            values(states),
            [
                (vec!["current"], 80.0),
                (vec!["update"], 9.0),
                (vec!["upgrade"], 2.0)
            ],
            "sorted by values, the value that is not a number left out"
        );
        assert_eq!(
            values(labelled(&doc, "components under test").unwrap()),
            [
                (vec!["caddy", "caddy"], 1.0),
                (vec!["immich", "server"], 1.0)
            ]
        );
        // not entries of `gauges`: an exporter from before them sees the gauges it always saw
        assert!(doc.gauges.iter().any(|g| g.name == "plain under test"));
        assert!(!doc
            .gauges
            .iter()
            .any(|g| g.name == "by state under test" || g.name == "components under test"));
        assert_eq!(doc.version, 1);

        // replaced as a whole: a component that is gone loses its series
        components.replace([(["caddy".to_string(), "caddy".to_string()], 0.0)]);
        by_state.remove(["update"]);
        let doc = document("test-bot", SystemTime::now());
        assert_eq!(
            values(labelled(&doc, "components under test").unwrap()),
            [(vec!["caddy", "caddy"], 0.0)]
        );
        assert_eq!(
            values(labelled(&doc, "by state under test").unwrap()).len(),
            2
        );
        // cleared, it is still listed (without series): the exporter writes nothing for it
        components.clear();
        let doc = document("test-bot", SystemTime::now());
        assert!(labelled(&doc, "components under test")
            .unwrap()
            .series
            .is_empty());
    }

    #[test]
    fn label_names_the_exporter_would_refuse_are_refused_here() {
        for good in ["state", "_x", "a1_b2", &"x".repeat(MAX_NAME)] {
            assert_eq!(label_name_error(good), None, "{good}");
        }
        for bad in [
            "",
            "State",
            "1x",
            "a-b",
            "a b",
            "ä",
            "__meta",
            "bot",
            "name",
            "job",
            "instance",
            "le",
            "quantile",
            &"x".repeat(MAX_NAME + 1),
        ] {
            assert!(label_name_error(bad).is_some(), "{bad:?}");
        }
        let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        let invalid = [
            labelled_gauge("bad label under test", ["Stack"]).0,
            labelled_gauge("reserved under test", ["instance"]).0,
            labelled_gauge("twice under test", ["a", "a"]).0,
            labelled_gauge("nine under test", nine).0,
            labelled_gauge("", ["a"]).0,
            labelled_gauge("x".repeat(MAX_NAME + 1), ["a"]).0,
            labelled_gauge("line\nbreak under test", ["a"]).0,
        ];
        for family in &invalid {
            assert!(lock(family).invalid.is_some());
        }
        // a name taken with other labels: the second is refused, the first stays as it is
        let first = labelled_gauge("taken under test", ["a"]);
        let second = labelled_gauge("taken under test", ["a", "b"]);
        first.set(["1"], 1.0);
        second.set(["1", "2"], 2.0);
        assert!(lock(&first.0).invalid.is_none());
        assert!(lock(&second.0).invalid.is_some());
        labelled_gauge("bad label under test", ["Stack"]).set(["x"], 1.0);
        let doc = document("test-bot", SystemTime::now());
        let taken: Vec<_> = doc
            .labelled_gauges
            .iter()
            .filter(|g| g.name == "taken under test")
            .collect();
        assert_eq!(taken.len(), 1);
        assert_eq!(values(taken[0]), [(vec!["1"], 1.0)]);
        assert!(labelled(&doc, "bad label under test").is_none());
        assert!(
            doc.labelled_gauges_omitted >= 2,
            "the refused series are counted"
        );
    }

    fn family(labels: &[&str], series: &[(&[&str], f64)]) -> Family {
        Family {
            labels: labels.iter().map(|l| (*l).to_owned()).collect(),
            invalid: None,
            series: series
                .iter()
                .map(|(values, value)| (values.iter().map(|v| (*v).to_owned()).collect(), *value))
                .collect(),
        }
    }

    #[test]
    fn labelled_gauges_beyond_the_limits_are_left_out_whole_and_counted() {
        // values cut and made one line; two that become equal count once
        let long = "v".repeat(MAX_LABEL_VALUE + 20);
        let longer = format!("{long}x");
        let cut = family(
            &["version"],
            &[
                (&["2.11\n9"], 1.0),
                (&[long.as_str()], 2.0),
                (&[longer.as_str()], 3.0),
            ],
        );
        let (docs, omitted) = bounded([("cut", &cut)].into_iter());
        assert_eq!(omitted, 1);
        assert_eq!(docs[0].series[0].values, ["2.11 9"]);
        assert_eq!(docs[0].series[1].values[0].chars().count(), MAX_LABEL_VALUE);
        assert_eq!(docs[0].series.len(), 2);

        // over the series limit: the gauge that does not fit is left out whole, a later one
        // that fits is written
        let mut many = family(&["component"], &[]);
        for i in 0..MAX_SERIES {
            many.series.insert(vec![format!("c{i}")], 1.0);
        }
        let small = family(&["state"], &[(&["current"], 1.0), (&["update"], 1.0)]);
        let single = family(&["state"], &[(&["current"], 1.0)]);
        let mut refused = family(&["state"], &[(&["current"], 1.0)]);
        refused.invalid = Some("test".into());
        let (docs, omitted) = bounded(
            [
                ("small", &small),
                ("many", &many),
                ("single", &single),
                ("refused", &refused),
            ]
            .into_iter(),
        );
        let names: Vec<&str> = docs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["small", "single"]);
        assert_eq!(omitted, MAX_SERIES as u64 + 1);
        // all of it alone fits exactly: 150 components are far inside
        let (docs, omitted) = bounded([("many", &many)].into_iter());
        assert_eq!((docs[0].series.len(), omitted), (MAX_SERIES, 0));

        // over the number of gauges
        let one = family(&["state"], &[(&["current"], 1.0)]);
        let names: Vec<String> = (0..=MAX_FAMILIES).map(|i| format!("g{i}")).collect();
        let (docs, omitted) = bounded(names.iter().map(|n| (n.as_str(), &one)));
        assert_eq!((docs.len(), omitted), (MAX_FAMILIES, 1));
    }

    #[test]
    fn the_file_stays_within_what_the_exporter_reads() {
        let mut doc = document("size-bot", SystemTime::now());
        // other tests' gauges are in the same registry
        doc.labelled_gauges.clear();
        doc.labelled_gauges_omitted = 0;
        let before: serde_json::Value =
            serde_json::from_slice(&encode(doc.clone()).unwrap()).unwrap();
        let wide = |name: &str| LabelledGaugeDoc {
            name: name.to_owned(),
            labels: (0..MAX_LABELS).map(|i| format!("l{i}")).collect(),
            series: (0..MAX_SERIES / 2)
                .map(|i| SeriesDoc {
                    values: (0..MAX_LABELS)
                        .map(|_| format!("{i:0width$}", width = MAX_LABEL_VALUE))
                        .collect(),
                    value: 1.0,
                })
                .collect(),
        };
        doc.labelled_gauges = vec![wide("first"), wide("second")];
        let data = encode(doc).unwrap();
        assert!(data.len() <= MAX_BYTES, "{}", data.len());
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(value["labelled_gauges"].as_array().unwrap().len(), 0);
        assert_eq!(value["labelled_gauges_omitted"], MAX_SERIES as u64);
        let rest = |mut value: serde_json::Value| {
            let object = value.as_object_mut().unwrap();
            object.remove("labelled_gauges");
            object.remove("labelled_gauges_omitted");
            value
        };
        assert_eq!(rest(value), rest(before), "the rest of the file as it was");

        // a gauge of 150 components with five labels fits easily
        let mut doc = document("size-bot", SystemTime::now());
        doc.labelled_gauges = vec![LabelledGaugeDoc {
            name: "component".into(),
            labels: ["stack", "component", "installed", "available", "level"]
                .map(String::from)
                .to_vec(),
            series: (0..150)
                .map(|i| SeriesDoc {
                    values: vec![
                        format!("stack-{i}"),
                        format!("registry.example.org/owner/image-{i}"),
                        "2026.11.10-ls123".into(),
                        "2026.12.1-ls130".into(),
                        "update".into(),
                    ],
                    value: 1.0,
                })
                .collect(),
        }];
        let data = encode(doc).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(
            value["labelled_gauges"][0]["series"]
                .as_array()
                .unwrap()
                .len(),
            150
        );
        assert!(data.len() < MAX_BYTES / 4, "{}", data.len());
    }

    #[tokio::test]
    async fn the_file_is_json_in_the_documented_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");
        supervise::report("file shape under test").gave_up("slot 2026-10-30 given up");
        write(&path, "shape-bot").await.unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "version",
            "bot",
            "pid",
            "started_at",
            "written_at",
            "matrix",
            "tasks",
            "queues",
            "gauges",
            "labelled_gauges",
            "labelled_gauges_omitted",
        ] {
            assert!(value.get(key).is_some(), "{key}");
        }
        // the shape house-exporters' bot-status reads (its tests carry the same text)
        let gauge = LabelledGaugeDoc {
            name: "components".into(),
            labels: vec!["state".into()],
            series: vec![SeriesDoc {
                values: vec!["current".into()],
                value: 80.0,
            }],
        };
        assert_eq!(
            serde_json::to_string(&gauge).unwrap(),
            r#"{"name":"components","labels":["state"],"series":[{"values":["current"],"value":80.0}]}"#
        );
        assert!(value["matrix"].get("last_sync_ok").is_some());
        assert!(value["matrix"]["sync_failures"].is_u64());
        let task = value["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "file shape under test")
            .unwrap();
        for key in [
            "kind",
            "expected_interval_s",
            "within_s",
            "last_tick",
            "last_ok",
            "last_err",
            "last_err_reason",
            "consecutive_failures",
            "ok_total",
            "failed_total",
            "idle_total",
            "gave_up_total",
            "last_gave_up",
            "last_outcome",
            "next_due",
        ] {
            assert!(task.get(key).is_some(), "{key}");
        }
        assert_eq!(task["last_outcome"], "gave_up");
        assert_eq!(task["gave_up_total"], 1);
        assert!(task["last_gave_up"].is_u64());
        assert_eq!(task["failed_total"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644, "readable by the exporter");
        }
        // Written again over the old one, no temporary file left.
        write(&path, "shape-bot").await.unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("status.json")]);
    }
}
