//! Whether the bot is healthy: one verdict, from what the status module knows, for the status
//! file, the heartbeat file and `<bot> --healthcheck`.
//!
//! Healthy means: the bot has not given up its session ([`crate::status::fatal`]), a sync
//! answered within [`SYNC_STALE`], and no supervised loop is unhealthy
//! ([`crate::supervise::unhealthy`]). The status writer ([`crate::status::start`]) puts the
//! verdict into the status file (`health`) every [`crate::status::WRITE_EVERY`] and, while it
//! is healthy, the time into the heartbeat file; while it is not, `<heartbeat>.reason` names
//! why. One writer: the sync no longer writes the heartbeat itself.
//!
//! `<bot> --healthcheck` ([`check_if_asked`], first thing in `main`) reads the status file
//! another process wrote and exits 0 (healthy) or 1, printing the reason: the verdict, or a
//! status file not written for [`STATUS_STALE`] (the process froze). Without a status file it
//! falls back to the heartbeat file's age, as the shell check did. A bot that calls it says so
//! in its status file (`"healthcheck": true`), so the compose healthcheck knows the image
//! answers the flag.

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

/// The flag `main` answers.
pub const FLAG: &str = "--healthcheck";

/// The longest time without a sync answer that is still healthy (the sync long-polls for
/// 30 s).
pub const SYNC_STALE: Duration = Duration::from_secs(120);

/// A status file older than this: the process no longer writes it.
pub const STATUS_STALE: Duration = Duration::from_secs(120);

static ANSWERS_FLAG: AtomicBool = AtomicBool::new(false);

/// The verdict at one moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub ok: bool,
    /// Why not, when not.
    pub reason: Option<String>,
}

impl Verdict {
    fn bad(reason: String) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
        }
    }
}

/// The verdict now.
pub fn now() -> Verdict {
    at(SystemTime::now())
}

fn at(now: SystemTime) -> Verdict {
    if let Some(reason) = crate::status::fatal_reason() {
        return Verdict::bad(format!("gave up its Matrix session: {reason}"));
    }
    let (last_sync, _) = crate::status::matrix();
    match last_sync {
        None => return Verdict::bad("no Matrix sync yet".to_owned()),
        Some(at) => {
            let quiet = now.duration_since(at).unwrap_or_default();
            if quiet > SYNC_STALE {
                return Verdict::bad(format!("no Matrix sync for {} s", quiet.as_secs()));
            }
        }
    }
    let unhealthy = crate::supervise::unhealthy();
    if !unhealthy.is_empty() {
        let text: Vec<String> = unhealthy
            .iter()
            .map(|u| format!("{}: {}", u.name, u.why))
            .collect();
        return Verdict::bad(text.join("; "));
    }
    Verdict {
        ok: true,
        reason: None,
    }
}

/// Whether this process answers [`FLAG`] (it called [`check_if_asked`]).
pub fn answers_flag() -> bool {
    ANSWERS_FLAG.load(Ordering::Relaxed)
}

/// Call first in `main`: with [`FLAG`] among the arguments, check the running bot's health
/// and exit (0 healthy, 1 not, the reason on stdout); otherwise return at once.
pub fn check_if_asked() {
    ANSWERS_FLAG.store(true, Ordering::Relaxed);
    if !std::env::args().skip(1).any(|arg| arg == FLAG) {
        return;
    }
    let status = std::env::var_os(crate::status::STATUS_ENV).filter(|v| !v.is_empty());
    let heartbeat = std::env::var_os(crate::heartbeat::HEARTBEAT_ENV).filter(|v| !v.is_empty());
    let result = match (status, heartbeat) {
        (Some(status), _) => check_status_file(Path::new(&status), SystemTime::now()),
        (None, Some(heartbeat)) => check_heartbeat_file(Path::new(&heartbeat), SystemTime::now()),
        (None, None) => Err(format!(
            "neither {} nor {} is set",
            crate::status::STATUS_ENV,
            crate::heartbeat::HEARTBEAT_ENV
        )),
    };
    match result {
        Ok(()) => std::process::exit(0),
        Err(reason) => {
            println!("{reason}");
            std::process::exit(1)
        }
    }
}

/// The running bot's health from its status file.
pub fn check_status_file(path: &Path, now: SystemTime) -> Result<(), String> {
    #[derive(serde::Deserialize)]
    struct Health {
        ok: bool,
        reason: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct File {
        written_at: Option<u64>,
        health: Option<Health>,
    }
    let text = std::fs::read(path).map_err(|e| format!("no status file ({e})"))?;
    if text.len() > 256 * 1024 {
        return Err("the status file is too large".to_owned());
    }
    let file: File =
        serde_json::from_slice(&text).map_err(|e| format!("unreadable status file ({e})"))?;
    let now_s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let written = file.written_at.unwrap_or(0);
    let age = now_s.saturating_sub(written);
    if age > STATUS_STALE.as_secs() {
        return Err(format!("the status file was not written for {age} s"));
    }
    match file.health {
        Some(Health { ok: true, .. }) => Ok(()),
        Some(Health { reason, .. }) => Err(reason.unwrap_or_else(|| "unhealthy".to_owned())),
        None => Err("the status file has no verdict".to_owned()),
    }
}

/// The running bot's health from its heartbeat file (no status file): fresh within
/// [`SYNC_STALE`], else `<file>.reason`.
pub fn check_heartbeat_file(path: &Path, now: SystemTime) -> Result<(), String> {
    let reason = || {
        let mut name = path.as_os_str().to_owned();
        name.push(".reason");
        std::fs::read_to_string(name).unwrap_or_else(|_| "no fresh heartbeat".to_owned())
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Err(reason());
    };
    let beat: u64 = text.trim().parse().map_err(|_| reason())?;
    let now_s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if now_s.saturating_sub(beat) < SYNC_STALE.as_secs() {
        Ok(())
    } else {
        Err(reason())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mxbot-health-{}-{}",
            std::process::id(),
            matrix_sdk::ruma::TransactionId::new()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn the_status_files_verdict_is_the_answer_while_the_file_is_fresh() {
        let dir = dir();
        let file = dir.join("status.json");
        std::fs::write(
            &file,
            r#"{"written_at": 1000, "health": {"ok": true, "reason": null}}"#,
        )
        .unwrap();
        assert_eq!(check_status_file(&file, at(1030)), Ok(()));
        assert_eq!(
            check_status_file(&file, at(1200)),
            Err("the status file was not written for 200 s".to_owned()),
            "a frozen process"
        );
        std::fs::write(
            &file,
            r#"{"written_at": 1000, "health": {"ok": false, "reason": "no Matrix sync for 300 s"}}"#,
        )
        .unwrap();
        assert_eq!(
            check_status_file(&file, at(1010)),
            Err("no Matrix sync for 300 s".to_owned())
        );
        std::fs::write(&file, r#"{"written_at": 1000}"#).unwrap();
        assert!(
            check_status_file(&file, at(1010)).is_err(),
            "an older image's file"
        );
        assert!(check_status_file(&dir.join("none.json"), at(1010)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn without_a_status_file_the_heartbeat_decides() {
        let dir = dir();
        let file = dir.join(".heartbeat");
        std::fs::write(&file, "1000").unwrap();
        assert_eq!(check_heartbeat_file(&file, at(1100)), Ok(()));
        assert!(check_heartbeat_file(&file, at(1200)).is_err());
        std::fs::write(dir.join(".heartbeat.reason"), "imap: failing for 12 min").unwrap();
        assert_eq!(
            check_heartbeat_file(&file, at(1200)),
            Err("imap: failing for 12 min".to_owned())
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
