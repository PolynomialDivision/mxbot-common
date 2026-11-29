//! A durable outbox: messages that must reach a room even across a restart of the bot or a
//! homeserver that is away for a while.
//!
//! * One [`Row`] per logical send, under a dedup key: queuing the same key again changes
//!   nothing, also after the row was sent (while it is kept, [`Policy::keep_sent`]).
//! * A row holds what is sent, rendered: the event type and the content JSON
//!   ([`crate::format::Message::to_json`]), the room, the transaction ID chosen when it was
//!   queued, and the bookkeeping of its tries. A [`crate::format::Message`] itself is not
//!   stored. A file's bytes wait next to the store ([`Outbox::with_files`]) and are uploaded
//!   when the row goes out.
//! * States: [`State::Pending`] → [`State::Sending`] → [`State::Sent`] or [`State::Failed`].
//!   A row that was being sent when the bot stopped goes again with its transaction ID
//!   ([`Outbox::reconcile`]): the homeserver answers a repeated transaction ID with the event
//!   it has, so it is posted once.
//! * Per room, rows go out in the order they were queued. A row that fails in a way the
//!   server may get over (5xx, a timeout, no network) waits with a growing pause, and the
//!   rows behind it in that room wait with it. A refusal that stays (403, the bot was
//!   kicked) ends the row as failed, once, and the next one goes. A room the bot is not
//!   joined to yet, or that was upgraded, holds its rows without counting a try.
//! * The backlog and the age of the oldest waiting row are in the status file
//!   ([`crate::status::queue`]).
//!
//! What is on disk: the text of a row that is still to go out, in clear, in the bot's data
//! directory (the JSON file or the bot's database), and a file's bytes in the files
//! directory. Once a row is sent its content is dropped: what stays is the dedup key, the
//! room, the event ID and the times, for [`Policy::keep_sent`] (dedup), then the row goes.
//! A failed row keeps its content for [`Policy::keep_failed`], so an admin can see what did
//! not go out, then it goes too.
//!
//! Two stores behind [`Store`]: [`json::JsonStore`], one file, for the small bots, and
//! [`sqlite::SqliteStore`] (feature `sqlite`), a table in the bot's database, where
//! [`sqlite::enqueue`] writes a row inside the caller's transaction.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use matrix_sdk::{
    ruma::{
        events::room::MediaSource, OwnedEventId, OwnedRoomId, OwnedTransactionId, RoomId,
        TransactionId,
    },
    Client, Room, RoomState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tracing::{error, info, warn};

use crate::{
    format::Message,
    media::Attachment,
    send::{classify_error, Retry, SendKey},
};

pub mod json;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(test)]
mod tests;

/// Where a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Waiting to go out (also after a try that failed for now).
    Pending,
    /// A try has started; a row still in this state after a restart may have arrived.
    Sending,
    /// It went out: [`Row::event_id`].
    Sent,
    /// It will not go out (refused for good, or too many tries).
    Failed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Sending => "sending",
            State::Sent => "sent",
            State::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => State::Pending,
            "sending" => State::Sending,
            "sent" => State::Sent,
            "failed" => State::Failed,
            _ => return None,
        })
    }
}

/// A file a row sends: its bytes are `<files>/<sha256>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFile {
    pub sha256: String,
    pub name: String,
    pub mime: String,
}

/// One logical send.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// Given by the store, growing: the order of queuing.
    pub id: u64,
    /// The dedup key: one row per key.
    pub key: String,
    pub room: OwnedRoomId,
    pub event_type: String,
    /// The event content as sent; `None` once sent (the text is not kept).
    pub content: Option<Value>,
    /// A file to upload before the send ([`Outbox::with_files`]).
    #[serde(default)]
    pub file: Option<StoredFile>,
    /// Chosen when queued, the same for every try.
    pub txn: OwnedTransactionId,
    pub state: State,
    /// Tries that failed.
    pub attempts: u32,
    /// Unix seconds.
    pub created_at: u64,
    /// Not tried before this (Unix seconds).
    pub next_try_at: u64,
    /// When it was sent or given up (Unix seconds).
    #[serde(default)]
    pub done_at: Option<u64>,
    #[serde(default)]
    pub event_id: Option<OwnedEventId>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// The bot's own data about the send (what to do once it went out); dropped with the
    /// content once sent.
    #[serde(default)]
    pub meta: Value,
}

/// A send to queue ([`Outbox::enqueue`]).
#[derive(Clone, Debug)]
pub struct Outgoing {
    key: String,
    room: OwnedRoomId,
    event_type: String,
    content: Value,
    file: Option<Arc<Attachment>>,
    txn: OwnedTransactionId,
    meta: Value,
}

impl Outgoing {
    /// `message` into `room`, under the dedup key `key`. Its transaction ID is a new random
    /// one, kept with the row: tied to the key, a store started anew would get the old event
    /// back from the homeserver for a new message.
    pub fn new(key: impl Into<String>, room: &RoomId, message: &Message) -> Self {
        Self {
            key: key.into(),
            room: room.to_owned(),
            event_type: "m.room.message".to_owned(),
            content: message.to_json(None),
            file: message.attachment().cloned(),
            txn: TransactionId::new(),
            meta: Value::Null,
        }
    }

    /// A transaction ID of the port's ([`SendKey::txn_in`]) instead of a random one.
    pub fn send_key(mut self, key: &SendKey) -> Self {
        self.txn = key.txn_in(&self.room);
        self
    }

    /// The bot's own data, handed back with the row when it was sent ([`Round::sent`]).
    pub fn meta(mut self, meta: Value) -> Self {
        self.meta = meta;
        self
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// The row this becomes (`id` 0: the store gives it one), with `file`'s description.
    fn row(&self, now: u64, file: Option<StoredFile>) -> Row {
        Row {
            id: 0,
            key: self.key.clone(),
            room: self.room.clone(),
            event_type: self.event_type.clone(),
            content: Some(self.content.clone()),
            file,
            txn: self.txn.clone(),
            state: State::Pending,
            attempts: 0,
            created_at: now,
            next_try_at: now,
            done_at: None,
            event_id: None,
            last_error: None,
            meta: self.meta.clone(),
        }
    }
}

/// Where the rows are kept. Calls are short and blocking; [`Outbox`] makes them off the
/// async threads.
pub trait Store: Send + Sync + 'static {
    /// Add `row` under a new, growing ID, unless a row with its key is there: `None` then.
    fn insert(&self, row: Row) -> Result<Option<u64>>;
    /// The rows in `states`, in ID order.
    fn rows(&self, states: &[State]) -> Result<Vec<Row>>;
    /// Replace the row with `row.id`.
    fn update(&self, row: &Row) -> Result<()>;
    /// Drop these rows.
    fn remove(&self, ids: &[u64]) -> Result<()>;
}

/// How rows are tried.
#[derive(Clone, Debug)]
pub struct Policy {
    /// The port's attempts and deadline of one try.
    pub retry: Retry,
    /// Pause after the first failed try; doubled each time, up to [`Self::backoff_max`].
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// Tries before a row is given up; `None`: never (a row that must go out, however late).
    pub max_attempts: Option<u32>,
    /// How long a row waits for a room that is not ready (not joined yet, upgraded) before it
    /// is looked at again. Not a try.
    pub room_wait: Duration,
    /// How long a sent row (without its content) is kept, for the dedup key.
    pub keep_sent: Duration,
    /// How long a failed row (with its content) is kept.
    pub keep_failed: Duration,
    /// At most this many sent rows are kept (the newest).
    pub max_sent: usize,
    /// A row queued longer ago than this is given up instead of tried (news that is stale by
    /// then); `None`: no limit.
    pub max_age: Option<Duration>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            retry: Retry::default(),
            backoff: Duration::from_secs(30),
            backoff_max: Duration::from_secs(3600),
            max_attempts: Some(12),
            room_wait: Duration::from_secs(60),
            keep_sent: Duration::from_secs(7 * 24 * 3600),
            keep_failed: Duration::from_secs(7 * 24 * 3600),
            max_sent: 1000,
            max_age: None,
        }
    }
}

impl Policy {
    fn pause(&self, attempts: u32) -> Duration {
        let doubled = self
            .backoff
            .saturating_mul(1u32 << attempts.saturating_sub(1).min(20));
        doubled.min(self.backoff_max)
    }
}

/// What a [`Outbox::deliver`] round did.
#[derive(Debug, Default)]
pub struct Round {
    /// Rows that went out, as they were before (content and meta still there), with the event.
    pub sent: Vec<(Row, OwnedEventId)>,
    /// Rows given up in this round (each reported here once).
    pub failed: Vec<Row>,
    /// Rows still waiting after the round.
    pub waiting: usize,
    /// The last error of a row that waits, briefly.
    pub error: Option<String>,
}

/// The outbox of a bot: a [`Store`], how rows are tried, and its queue in the status file.
pub struct Outbox<S: Store> {
    store: Arc<S>,
    policy: Policy,
    files: Option<PathBuf>,
    status: crate::status::Queue,
    wake: Arc<tokio::sync::Notify>,
}

impl<S: Store> Clone for Outbox<S> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            policy: self.policy.clone(),
            files: self.files.clone(),
            status: self.status.clone(),
            wake: Arc::clone(&self.wake),
        }
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl<S: Store> Outbox<S> {
    /// The outbox on `store`, shown in the status file as the queue `name`.
    pub fn new(name: &str, store: S) -> Self {
        Self {
            store: Arc::new(store),
            policy: Policy::default(),
            files: None,
            status: crate::status::queue(name),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Files to send wait in `dir` (`<sha256>`, in clear) until no open row needs them.
    /// Without it a message with a file is refused.
    pub fn with_files(mut self, dir: impl Into<PathBuf>) -> Self {
        self.files = Some(dir.into());
        self
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    async fn blocking<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&S) -> Result<T> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .context("outbox store task")?
    }

    /// Queue `outgoing`: whether it is new (a row with its key may be there already, waiting
    /// or sent). Wakes [`Self::wait`].
    pub async fn enqueue(&self, outgoing: Outgoing) -> Result<bool> {
        let file = match &outgoing.file {
            Some(file) => Some(self.keep_file(file).await?),
            None => None,
        };
        let row = outgoing.row(unix_now(), file);
        let added = self.blocking(move |s| s.insert(row)).await?.is_some();
        if added {
            self.wake.notify_one();
        }
        self.update_status().await;
        Ok(added)
    }

    /// Rows queued by others ([`sqlite::enqueue`] in a transaction): look again now.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Until something was queued, or `at_most` passed.
    pub async fn wait(&self, at_most: Duration) {
        let _ = tokio::time::timeout(at_most, self.wake.notified()).await;
    }

    async fn keep_file(&self, file: &Attachment) -> Result<StoredFile> {
        let dir = self
            .files
            .clone()
            .context("this outbox has no files directory (Outbox::with_files)")?;
        let sha256 = hex(&Sha256::digest(file.data()));
        let path = dir.join(&sha256);
        if tokio::fs::metadata(&path).await.is_err() {
            crate::persist::save_bytes_atomic(&path, file.data()).await?;
        }
        Ok(StoredFile {
            sha256,
            name: file.file_name().to_owned(),
            mime: file.mime().to_string(),
        })
    }

    /// After a start: rows a stop interrupted while they were being sent go again, with their
    /// transaction ID (posted once). Their number.
    pub async fn reconcile(&self) -> Result<usize> {
        let interrupted = self
            .blocking(|s| {
                let rows = s.rows(&[State::Sending])?;
                for row in &rows {
                    let mut row = row.clone();
                    row.state = State::Pending;
                    s.update(&row)?;
                }
                Ok(rows.len())
            })
            .await?;
        if interrupted > 0 {
            info!(
                interrupted,
                "Outbox: sends a stop interrupted go again with their transaction IDs"
            );
        }
        self.update_status().await;
        Ok(interrupted)
    }

    /// All rows (tests, admin views).
    pub async fn rows(&self) -> Result<Vec<Row>> {
        self.blocking(|s| s.rows(&[State::Pending, State::Sending, State::Sent, State::Failed]))
            .await
    }

    /// Rows still to go out, and when the oldest was queued.
    pub async fn backlog(&self) -> Result<(u64, Option<SystemTime>)> {
        let open = self
            .blocking(|s| s.rows(&[State::Pending, State::Sending]))
            .await?;
        let oldest = open
            .iter()
            .map(|r| r.created_at)
            .min()
            .map(|at| UNIX_EPOCH + Duration::from_secs(at));
        Ok((open.len() as u64, oldest))
    }

    async fn update_status(&self) {
        match self.backlog().await {
            Ok((pending, oldest)) => self.status.set_since(pending, oldest),
            Err(e) => warn!("Outbox: could not count the backlog: {e:#}"),
        }
    }

    /// Send what is due, room by room in queue order.
    pub async fn deliver(&self, client: &Client) -> Result<Round> {
        let now = unix_now();
        let open = self
            .blocking(|s| s.rows(&[State::Pending, State::Sending]))
            .await?;
        let mut rooms: Vec<(OwnedRoomId, Vec<Row>)> = Vec::new();
        for row in open {
            match rooms.iter_mut().find(|(room, _)| *room == row.room) {
                Some((_, rows)) => rows.push(row),
                None => rooms.push((row.room.clone(), vec![row])),
            }
        }
        let mut round = Round::default();
        let mut uploads: HashMap<String, Arc<Attachment>> = HashMap::new();
        for (room_id, rows) in rooms {
            let room = client.get_room(&room_id);
            match room_readiness(room.as_ref()) {
                Readiness::Ready => {}
                Readiness::Wait(reason) => {
                    for mut row in rows {
                        if self
                            .policy
                            .max_age
                            .is_some_and(|age| now.saturating_sub(row.created_at) > age.as_secs())
                        {
                            self.give_up(row, "too old to post any more".to_owned(), &mut round)
                                .await?;
                            continue;
                        }
                        if row.next_try_at <= now {
                            row.state = State::Pending;
                            row.next_try_at = now + self.policy.room_wait.as_secs();
                            row.last_error = Some(reason.to_owned());
                            self.save(row).await?;
                        }
                        round.waiting += 1;
                    }
                    continue;
                }
                Readiness::Gone(reason) => {
                    for row in rows {
                        self.give_up(row, reason.to_owned(), &mut round).await?;
                    }
                    continue;
                }
            }
            let (rows, stale): (Vec<Row>, Vec<Row>) = rows.into_iter().partition(|row| {
                self.policy
                    .max_age
                    .is_none_or(|age| now.saturating_sub(row.created_at) <= age.as_secs())
            });
            for row in stale {
                self.give_up(row, "too old to post any more".to_owned(), &mut round)
                    .await?;
            }
            let room = room.expect("ready rooms are known");
            let mut rows = rows.into_iter();
            while let Some(mut row) = rows.next() {
                if row.next_try_at > now {
                    // the head waits: so does the rest of the room (order)
                    round.waiting += 1 + rows.len();
                    break;
                }
                row.state = State::Sending;
                self.save(row.clone()).await?;
                match self.send_row(&room, &row, &mut uploads).await {
                    Ok(event_id) => {
                        let sent = row.clone();
                        row.state = State::Sent;
                        row.event_id = Some(event_id.clone());
                        row.done_at = Some(unix_now());
                        row.content = None;
                        row.meta = Value::Null;
                        row.last_error = None;
                        self.save(row).await?;
                        round.sent.push((sent, event_id));
                    }
                    Err(SendError::Matrix(e)) => {
                        let (transient, retry_after) = classify_error(&e);
                        row.attempts += 1;
                        let reason = e.to_string();
                        let exhausted = self
                            .policy
                            .max_attempts
                            .is_some_and(|max| row.attempts >= max);
                        if !transient || exhausted {
                            self.give_up(row, reason, &mut round).await?;
                            continue;
                        }
                        let pause = retry_after.unwrap_or_else(|| self.policy.pause(row.attempts));
                        warn!(room_id = %row.room, key = %row.key, attempts = row.attempts,
                              "Outbox: sending failed, trying again in {pause:?}: {reason}");
                        row.state = State::Pending;
                        row.next_try_at = unix_now() + pause.as_secs();
                        row.last_error = Some(short(&reason));
                        round.error = row.last_error.clone();
                        self.save(row).await?;
                        round.waiting += 1 + rows.len();
                        break;
                    }
                    Err(SendError::File(e)) => {
                        self.give_up(row, format!("{e:#}"), &mut round).await?;
                    }
                }
            }
        }
        self.prune().await?;
        self.update_status().await;
        Ok(round)
    }

    async fn give_up(&self, mut row: Row, reason: String, round: &mut Round) -> Result<()> {
        error!(room_id = %row.room, key = %row.key, attempts = row.attempts,
               "Outbox: given up, not sent: {reason}");
        row.state = State::Failed;
        row.done_at = Some(unix_now());
        row.last_error = Some(short(&reason));
        self.save(row.clone()).await?;
        round.failed.push(row);
        Ok(())
    }

    async fn save(&self, row: Row) -> Result<()> {
        self.blocking(move |s| s.update(&row)).await
    }

    async fn send_row(
        &self,
        room: &Room,
        row: &Row,
        uploads: &mut HashMap<String, Arc<Attachment>>,
    ) -> Result<OwnedEventId, SendError> {
        let mut content = row
            .content
            .clone()
            .ok_or_else(|| SendError::File(anyhow::anyhow!("an open row without content")))?;
        if let Some(file) = &row.file {
            let attachment = match uploads.get(&file.sha256) {
                Some(attachment) => Arc::clone(attachment),
                None => {
                    let attachment = Arc::new(self.load_file(file).await.map_err(SendError::File)?);
                    uploads.insert(file.sha256.clone(), Arc::clone(&attachment));
                    attachment
                }
            };
            let source = attachment
                .upload_with(room, self.policy.retry)
                .await
                .map_err(SendError::Matrix)?;
            with_source(&mut content, source).map_err(SendError::File)?;
        }
        crate::send::send_json(room, &row.event_type, &content, &row.txn, self.policy.retry)
            .await
            .map_err(SendError::Matrix)
    }

    async fn load_file(&self, file: &StoredFile) -> Result<Attachment> {
        let dir = self.files.as_ref().context("no files directory")?;
        let data = tokio::fs::read(dir.join(&file.sha256))
            .await
            .with_context(|| format!("the file of {} is gone", file.name))?;
        let mime = file.mime.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
        Ok(Attachment::new(file.name.clone(), mime, data))
    }

    /// Drop sent and failed rows past their time (and sent ones beyond [`Policy::max_sent`]),
    /// and the files no open row needs.
    async fn prune(&self) -> Result<()> {
        let policy = self.policy.clone();
        let now = unix_now();
        let files_needed = self
            .blocking(move |s| {
                let mut done = s.rows(&[State::Sent, State::Failed])?;
                let mut drop = Vec::new();
                done.sort_by_key(|r| std::cmp::Reverse(r.done_at.unwrap_or(0)));
                let mut sent_kept = 0;
                for row in &done {
                    let age = now.saturating_sub(row.done_at.unwrap_or(now));
                    let keep = match row.state {
                        State::Sent => {
                            sent_kept += 1;
                            age <= policy.keep_sent.as_secs() && sent_kept <= policy.max_sent
                        }
                        _ => age <= policy.keep_failed.as_secs(),
                    };
                    if !keep {
                        drop.push(row.id);
                    }
                }
                if !drop.is_empty() {
                    s.remove(&drop)?;
                }
                let open = s.rows(&[State::Pending, State::Sending])?;
                Ok(open
                    .into_iter()
                    .filter_map(|r| r.file.map(|f| f.sha256))
                    .collect::<HashSet<_>>())
            })
            .await?;
        if let Some(dir) = &self.files {
            if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let is_file = name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit());
                    if is_file && !files_needed.contains(&name) {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
        }
        Ok(())
    }
}

enum SendError {
    Matrix(matrix_sdk::Error),
    File(anyhow::Error),
}

enum Readiness {
    Ready,
    /// Not yet (not joined, invited, upgraded): wait, no try counted.
    Wait(&'static str),
    /// The bot left or was kicked or banned: the server would refuse for good.
    Gone(&'static str),
}

fn room_readiness(room: Option<&Room>) -> Readiness {
    match room {
        None => Readiness::Wait("the bot is not in the room (yet)"),
        Some(room) => match room.state() {
            RoomState::Joined if room.is_tombstoned() => {
                Readiness::Wait("the room was upgraded: point the bot at the new one")
            }
            RoomState::Joined => Readiness::Ready,
            RoomState::Left | RoomState::Banned => {
                Readiness::Gone("the bot is not in the room any more")
            }
            _ => Readiness::Wait("the bot is not in the room (yet)"),
        },
    }
}

/// `content` (rendered without its file) pointing at the uploaded `source`.
fn with_source(content: &mut Value, source: MediaSource) -> Result<()> {
    let object = content
        .as_object_mut()
        .context("a file's content is not an object")?;
    match source {
        MediaSource::Plain(uri) => {
            object.insert("url".to_owned(), Value::String(uri.to_string()));
            object.remove("file");
        }
        MediaSource::Encrypted(file) => {
            object.remove("url");
            object.insert("file".to_owned(), serde_json::to_value(file)?);
        }
    }
    Ok(())
}

fn short(reason: &str) -> String {
    reason.chars().take(200).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A dedup key from parts (each part ends at a NUL, so `["ab", "c"]` and `["a", "bc"]`
/// differ).
pub fn dedup_key(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex(&hasher.finalize()[..16])
}
