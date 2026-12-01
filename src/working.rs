//! "The bot is working on it": 👀 on the message of whoever asked (a command, a photo) while a
//! long job for it runs, so nobody sends it again.
//!
//! * [`Working::on`] runs the job. Only if it still runs after a short grace ([`AFTER`]) does 👀
//!   appear (a quick answer does not flicker); once the job is over, also when it failed, 👀
//!   goes. The mark is the bot's reaction on that message ([`crate::reaction::mark_among`]):
//!   only 👀 comes and goes, other reactions of the bot there stay; a message taken away gets
//!   none. It says nothing the room does not see already: that this message is being handled.
//! * Which messages have the bot's 👀 is kept in a small JSON file (written before the mark is
//!   set): a 👀 left by a restart in the middle of a job, or one the homeserver did not let go of,
//!   is taken away by [`Working::tidy`] (at the start, and before the next job's mark).
//! * Why a reaction and not the typing notice: a typing notice expires after seconds and has to
//!   be renewed while the job runs, shows for the whole room without saying whose request it
//!   is, and is gone for whoever opens the chat later; the reaction sits on the very message.
//! * Switched off (`[matrix] working_reaction = false`), [`Working::on`] only runs the job.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::Result;
use matrix_sdk::{
    ruma::{EventId, OwnedEventId, OwnedRoomId},
    Client, Room,
};
use tracing::{debug, warn};

use crate::{
    persist::{IfDamaged, JsonFile, NotSaved},
    reaction::{self, Marked},
    send::{Retry, SendKey},
};

/// The mark while the bot works.
pub const EYES: &str = "👀";
/// How long a job runs before 👀 appears.
pub const AFTER: Duration = Duration::from_secs(2);
/// How long setting the mark may take (the job runs meanwhile; it is not waited for longer).
const SHOW_WITHIN: Duration = Duration::from_secs(10);
/// How long taking it away may take before it is left to [`Working::tidy`].
const TAKE_WITHIN: Duration = Duration::from_secs(30);

/// 👀 on a message while a long job for it runs ([module docs](self)).
#[derive(Clone)]
pub struct Working {
    inner: Arc<Inner>,
}

struct Inner {
    /// The messages that have (or are about to get) the bot's 👀: event ID → room ID.
    file: Option<JsonFile<BTreeMap<String, String>>>,
    /// Jobs running now per message (their 👀 is no leftover).
    running: StdMutex<HashMap<String, usize>>,
    on: bool,
    after: Duration,
}

impl Working {
    /// From the file `path` (`working.json` in the bot's store; a damaged one is moved aside),
    /// switched on or off (`MatrixConfig::working_reaction`).
    pub async fn open(path: impl Into<PathBuf>, on: bool) -> Result<Self> {
        Self::open_after(path, on, AFTER).await
    }

    /// [`Working::open`] with the grace `after` instead of [`AFTER`] (tests).
    pub async fn open_after(path: impl Into<PathBuf>, on: bool, after: Duration) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Inner {
                file: Some(JsonFile::open(path.into(), IfDamaged::Quarantine).await?),
                running: StdMutex::new(HashMap::new()),
                on,
                after,
            }),
        })
    }

    /// Switched off, without a file: [`Working::on`] only runs the job (tests, a bot without
    /// long jobs).
    pub fn off() -> Self {
        Self {
            inner: Arc::new(Inner {
                file: None,
                running: StdMutex::new(HashMap::new()),
                on: false,
                after: AFTER,
            }),
        }
    }

    /// Whether it is switched on (with a file).
    pub fn is_on(&self) -> bool {
        self.inner.on && self.inner.file.is_some()
    }

    /// Run `job` for `event`, someone's message in `room`: 👀 on it if the job still runs after
    /// the grace, gone when it is over (whatever it returned). What the job returns.
    pub async fn on<T>(&self, room: &Room, event: &EventId, job: impl Future<Output = T>) -> T {
        let Some(file) = self.inner.file.as_ref().filter(|_| self.inner.on) else {
            return job.await;
        };
        let job = std::pin::pin!(job);
        let mut job = job;
        tokio::select! {
            biased;
            done = &mut job => return done,
            () = tokio::time::sleep(self.inner.after) => {}
        }
        let _running = Running::start(&self.inner, event);
        self.leftovers_away(room.client());
        file.change(|marked| {
            marked.insert(event.to_string(), room.room_id().to_string());
        })
        .await
        .unwrap_or_else(NotSaved::logged);
        let showing = tokio::spawn(show(
            room.clone(),
            event.to_owned(),
            Some(EYES),
            SHOW_WITHIN,
        ));
        let done = job.await;
        let _ = showing.await;
        drop(_running);
        self.take_away(room, event).await;
        done
    }

    /// Take away the 👀 of messages no job runs for now (left by a restart in the middle of a
    /// job, or not let go of by the homeserver); kept for the next time where the server could
    /// not say.
    pub async fn tidy(&self, client: &Client) {
        let Some(file) = &self.inner.file else {
            return;
        };
        let marked = file.read(Clone::clone);
        for (event, room) in marked {
            if self.inner.is_running(&event) {
                continue;
            }
            let (Ok(event_id), Ok(room_id)) = (
                OwnedEventId::try_from(event.as_str()),
                OwnedRoomId::try_from(room.as_str()),
            ) else {
                self.forget(&event).await;
                continue;
            };
            match client.get_room(&room_id) {
                Some(room) => self.take_away(&room, &event_id).await,
                None => self.forget(&event).await,
            }
        }
    }

    /// [`Working::tidy`] in the background, when the file names a message no job runs for.
    fn leftovers_away(&self, client: Client) {
        let left = self.inner.file.as_ref().is_some_and(|file| {
            file.read(|marked| marked.keys().any(|event| !self.inner.is_running(event)))
        });
        if left {
            let working = self.clone();
            tokio::spawn(async move { working.tidy(&client).await });
        }
    }

    /// Take the 👀 off `event` unless a job still runs for it; forgotten once it is off (or the
    /// message is gone, or the bot may not change it).
    async fn take_away(&self, room: &Room, event: &EventId) {
        if self.inner.is_running(event.as_str()) {
            return;
        }
        match show(room.clone(), event.to_owned(), None, TAKE_WITHIN).await {
            Marked::Unsure(why) => {
                warn!(room_id = %room.room_id(), %event, "Could not take 👀 away yet, later: {why}")
            }
            _ => self.forget(event.as_str()).await,
        }
    }

    async fn forget(&self, event: &str) {
        let Some(file) = &self.inner.file else {
            return;
        };
        if self.inner.is_running(event) {
            return;
        }
        file.change(|marked| {
            marked.remove(event);
        })
        .await
        .unwrap_or_else(NotSaved::logged);
    }
}

impl Inner {
    fn is_running(&self, event: &str) -> bool {
        self.running
            .lock()
            .expect("running jobs")
            .get(event)
            .is_some_and(|n| *n > 0)
    }
}

/// A job counted as running for its message until dropped (also when the caller gives up).
struct Running {
    inner: Arc<Inner>,
    event: String,
}

impl Running {
    fn start(inner: &Arc<Inner>, event: &EventId) -> Self {
        *inner
            .running
            .lock()
            .expect("running jobs")
            .entry(event.to_string())
            .or_default() += 1;
        Self {
            inner: Arc::clone(inner),
            event: event.to_string(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut running = self.inner.running.lock().expect("running jobs");
        if let Some(n) = running.get_mut(&self.event) {
            *n -= 1;
            if *n == 0 {
                running.remove(&self.event);
            }
        }
    }
}

/// 👀 on `event` (`Some`) or off (`None`), the bot's other reactions there left alone.
async fn show(room: Room, event: OwnedEventId, mark: Option<&str>, within: Duration) -> Marked {
    let retry = Retry::default().within(within);
    let marked = reaction::mark_among(&room, &event, mark, &[EYES], &SendKey::fresh(), retry).await;
    if let Marked::Refused(why) = &marked {
        debug!(room_id = %room.room_id(), %event, "👀 refused: {why}");
    }
    marked
}

#[cfg(test)]
mod tests;
