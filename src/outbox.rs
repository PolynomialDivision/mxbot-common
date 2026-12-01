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
//! * States: [`State::Pending`] → [`State::Sending`] → [`State::Sent`], [`State::Failed`] or
//!   [`State::Cancelled`]. A row that was being sent when the bot stopped goes again with its
//!   transaction ID ([`Outbox::reconcile`]): the homeserver answers a repeated transaction ID
//!   with the event it has, so it is posted once.
//! * What a row sends is made either when it is queued ([`Outgoing::new`]) or when it goes
//!   out ([`Outgoing::later`]): then [`Outbox::deliver_with`] asks the bot's [`Sender`], which
//!   renders it from the bot's own data (a table keyed by the row's key) and sends it with the
//!   row's transaction ID, or says it is not needed any more.
//! * A row still waiting and never tried can be changed ([`Outbox::replace`]) or cancelled
//!   ([`Outbox::cancel`]); once it is being sent, was tried (it may be in the room already)
//!   or is done, the answer is [`Change::TooLate`] with the row as it is.
//! * A row may belong to a group ([`Outgoing::group`]): whether all of a group is done
//!   ([`Outbox::group_done`]), and dropping it as a whole then ([`Outbox::remove_group`]).
//! * A row may need a step of the bot's after it was sent ([`Outgoing::follow_up`], e.g. the
//!   reaction buttons under it): [`Sender::after_send`], right after the send and before the
//!   next row of the room. Done, the row is acknowledged ([`Outbox::ack`]); a step a stop cut
//!   off is done by the first round after the restart, with the row's `meta` (kept until
//!   then).
//! * Per room, rows go out in the order they were queued. A row that fails in a way the
//!   server may get over (5xx, a timeout, no network) waits with a growing pause, and the
//!   rows behind it in that room wait with it. A refusal that stays (403, the bot was
//!   kicked) ends the row as failed, once, and the next one goes. A room the bot is not
//!   joined to yet, or that was upgraded, holds its rows without counting a try.
//! * A redaction ([`Outgoing::redaction`]) stands alone: it does not wait for the rows before
//!   it, nor do they or the ones after it wait for it. It is tried again after any failure,
//!   a refusal too (the bot's power may be fixed later), as long as the policy lets it, and
//!   is done (cancelled) when the server says the event is not there.
//! * A row may be about another row of the same room ([`Outgoing::edit_of`],
//!   [`Outgoing::redaction_of`]): an edit or a redaction of the message that row posted. It is
//!   aimed at that row's event when it goes out (at once when queued after it went out). An
//!   edit goes in the room's order, so after that row; a redaction waits for that row's event
//!   without counting a try. Either is not needed when that row never went out. Kept in the
//!   JSON and the memory store; the SQLite store refuses them (no column for it).
//! * The backlog and the age of the oldest waiting row are in the status file
//!   ([`crate::status::queue`]).
//!
//! What is on disk: the text of a row that is still to go out, in clear, in the bot's data
//! directory (the JSON file or the bot's database), and a file's bytes in the files
//! directory. Once a row is sent its content is dropped: what stays is the dedup key, the
//! room, the event ID and the times, for [`Policy::keep_sent`] (dedup), then the row goes.
//! A failed row keeps its content for [`Policy::keep_failed`], so an admin can see what did
//! not go out, then it goes too. With [`Policy::forget_done`] nothing of a row is kept once
//! it is done.
//!
//! Three stores behind [`Store`]: [`json::JsonStore`], one file, for the small bots,
//! [`sqlite::SqliteStore`] (feature `sqlite`), a table in the bot's database, where
//! [`sqlite::enqueue`] writes a row inside the caller's transaction, and
//! [`memory::MemoryStore`], nothing on disk (what waits is lost with a restart).

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use matrix_sdk::{
    ruma::{
        events::room::MediaSource, EventId, OwnedEventId, OwnedRoomId, OwnedTransactionId, RoomId,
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
pub mod memory;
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
    /// It will not go out on purpose: cancelled while it waited, or not needed any more when
    /// its turn came ([`Sent::NotNeeded`]). Not a failure.
    Cancelled,
}

impl State {
    /// Still to go out.
    pub fn is_open(self) -> bool {
        matches!(self, State::Pending | State::Sending)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Sending => "sending",
            State::Sent => "sent",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => State::Pending,
            "sending" => State::Sending,
            "sent" => State::Sent,
            "failed" => State::Failed,
            "cancelled" => State::Cancelled,
            _ => return None,
        })
    }
}

/// The event type of a redaction's row ([`Outgoing::redaction`]).
pub const REDACTION: &str = "m.room.redaction";

/// The event an edit of another row names until it is aimed at that row's event
/// ([`Outgoing::edit_of`]).
const UNAIMED: &str = "$unaimed:localhost";

/// The content of a row of `event_type` aimed at `event`: an edit's relation, a redaction's
/// `redacts`.
fn aim(event_type: &str, content: &mut Value, event: &EventId) {
    if event_type == REDACTION {
        content["redacts"] = Value::from(event.as_str());
    } else {
        content["m.relates_to"]["event_id"] = Value::from(event.as_str());
    }
}

/// Where the row an edit or a redaction is about ([`Row::of`]) is.
enum Target {
    /// It went out as this event.
    Event(OwnedEventId),
    /// It is still to go out.
    Waits,
    /// It never went out (failed, cancelled), or there is no such row (any more).
    Gone,
}

/// [`Target`] of the row keyed `of` among `rows`.
fn target_in(rows: Vec<Row>, of: &str) -> Target {
    match rows.into_iter().find(|row| row.key == of) {
        Some(row) if row.state.is_open() => Target::Waits,
        Some(Row {
            state: State::Sent,
            event_id: Some(event),
            ..
        }) => Target::Event(event),
        _ => Target::Gone,
    }
}

const ALL_STATES: [State; 5] = [
    State::Pending,
    State::Sending,
    State::Sent,
    State::Failed,
    State::Cancelled,
];

/// A file a row sends: its bytes are `<files>/<sha256>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFile {
    pub sha256: String,
    pub name: String,
    pub mime: String,
}

impl StoredFile {
    /// Whether it was these bytes (also once sent, when the bytes are gone).
    pub fn holds(&self, data: &[u8]) -> bool {
        self.sha256 == hex(&Sha256::digest(data))
    }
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
    /// The event content as sent; `None` once sent (the text is not kept), and for a row whose
    /// content is made when it goes out ([`Outgoing::later`]).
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
    /// content once sent (once its follow-up is acknowledged, for a row that has one).
    #[serde(default)]
    pub meta: Value,
    /// The group it belongs to ([`Outgoing::group`]).
    #[serde(default)]
    pub group: Option<String>,
    /// The bot does a step after the send ([`Sender::after_send`]).
    #[serde(default)]
    pub follow_up: bool,
    /// That step is done.
    #[serde(default)]
    pub acked: bool,
    /// The key of the row whose event this one edits or takes away ([`Outgoing::edit_of`],
    /// [`Outgoing::redaction_of`]): aimed at that event when it goes out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
}

impl Row {
    /// The key to send it with ([`crate::send::post_with`]): its transaction ID, as it is.
    pub fn send_key(&self) -> SendKey {
        SendKey::stored(self.txn.clone())
    }

    /// Waiting and never tried: what it sends can still be changed or cancelled.
    fn untouched(&self) -> bool {
        self.state == State::Pending && self.attempts == 0
    }
}

/// What became of a change to a waiting row ([`Outbox::replace`], [`Outbox::cancel`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Done.
    Made,
    /// Not done: the row is being sent, was tried already (it may be in the room: a try that
    /// timed out), or is sent, failed or cancelled. As it is now.
    TooLate(Box<Row>),
    /// There is no row with that key.
    NoRow,
}

/// A send to queue ([`Outbox::enqueue`]).
#[derive(Clone, Debug)]
pub struct Outgoing {
    key: String,
    room: OwnedRoomId,
    event_type: String,
    content: Option<Value>,
    file: Option<Arc<Attachment>>,
    txn: OwnedTransactionId,
    meta: Value,
    group: Option<String>,
    follow_up: bool,
    of: Option<String>,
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
            content: Some(message.to_json(None)),
            file: message.attachment().cloned(),
            txn: TransactionId::new(),
            meta: Value::Null,
            group: None,
            follow_up: false,
            of: None,
        }
    }

    /// A message into `room` under `key` that the bot makes when it goes out: its [`Sender`]
    /// renders it then, from what the bot keeps under `key` ([`Outbox::deliver_with`]).
    pub fn later(key: impl Into<String>, room: &RoomId) -> Self {
        Self {
            key: key.into(),
            room: room.to_owned(),
            event_type: "m.room.message".to_owned(),
            content: None,
            file: None,
            txn: TransactionId::new(),
            meta: Value::Null,
            group: None,
            follow_up: false,
            of: None,
        }
    }

    /// Take the event `event` in `room` away (a redaction, with `reason`), under the dedup key
    /// `key`. It stands alone in its room's order and is tried again after any failure until
    /// the event is gone (see the module docs).
    pub fn redaction(
        key: impl Into<String>,
        room: &RoomId,
        event: &EventId,
        reason: Option<&str>,
    ) -> Self {
        let mut content = serde_json::json!({ "redacts": event });
        if let Some(reason) = reason {
            content["reason"] = Value::from(reason);
        }
        Self {
            key: key.into(),
            room: room.to_owned(),
            event_type: REDACTION.to_owned(),
            content: Some(content),
            file: None,
            txn: TransactionId::new(),
            meta: Value::Null,
            group: None,
            follow_up: false,
            of: None,
        }
    }

    /// An edit of the message the row `of` (in this outbox and room) posted, to `message`
    /// (without relation; a file is uploaded when it goes, as for a post), notifying as
    /// `notify` says. It goes in its room's order, so behind that row; then it is aimed at the
    /// row's event. Not needed (cancelled) when that row never went out (failed, cancelled,
    /// gone). Queued after that row went out, it is aimed at once, so the row on disk is a
    /// complete edit.
    pub fn edit_of(
        key: impl Into<String>,
        room: &RoomId,
        of: impl Into<String>,
        message: &Message,
        notify: crate::format::Notify,
    ) -> Self {
        let unaimed = OwnedEventId::try_from(UNAIMED).expect("a valid event ID");
        let mut edit = Self::new(key, room, &message.clone().edit(&unaimed, notify));
        edit.of = Some(of.into());
        edit
    }

    /// Take away the message the row `of` (in this outbox and room) posted, with `reason`: as
    /// [`Self::redaction`], aimed at that row's event once it has one (until then it waits,
    /// without counting a try); not needed when that row never went out.
    pub fn redaction_of(
        key: impl Into<String>,
        room: &RoomId,
        of: impl Into<String>,
        reason: Option<&str>,
    ) -> Self {
        let mut content = serde_json::json!({});
        if let Some(reason) = reason {
            content["reason"] = Value::from(reason);
        }
        Self {
            key: key.into(),
            room: room.to_owned(),
            event_type: REDACTION.to_owned(),
            content: Some(content),
            file: None,
            txn: TransactionId::new(),
            meta: Value::Null,
            group: None,
            follow_up: false,
            of: Some(of.into()),
        }
    }

    /// One of `group`'s rows ([`Outbox::group_done`], [`Outbox::remove_group`]).
    pub fn group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    /// The bot does a step once it was sent ([`Sender::after_send`], which acknowledges it);
    /// until then the row keeps its `meta`, and a step a stop cut off is done after the
    /// restart.
    pub fn follow_up(mut self) -> Self {
        self.follow_up = true;
        self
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
            content: self.content.clone(),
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
            group: self.group.clone(),
            follow_up: self.follow_up,
            acked: false,
            of: self.of.clone(),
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
    /// The row of `key`, changed by `f` in one step (nobody changes it meanwhile) when `f`
    /// says so: as it is then, `None` without one.
    fn modify(&self, key: &str, f: &mut dyn FnMut(&mut Row) -> bool) -> Result<Option<Row>>;
    /// Take the row `id` for a try in one step: one still to go out becomes
    /// [`State::Sending`] and comes back as it is now (changed since it was read, maybe);
    /// `None` when it is not open any more (cancelled meanwhile).
    fn claim(&self, id: u64) -> Result<Option<Row>>;
}

/// [`Outbox::replace`] on one row: the content and `meta` of `with`, if it is untouched.
pub(crate) fn replace_in(row: &mut Row, with: &Outgoing) -> bool {
    if !row.untouched() {
        return false;
    }
    row.event_type = with.event_type.clone();
    row.content = with.content.clone();
    row.meta = with.meta.clone();
    true
}

/// [`Outbox::cancel`] on one row.
pub(crate) fn cancel_in(row: &mut Row) -> bool {
    if !row.untouched() {
        return false;
    }
    row.state = State::Cancelled;
    row.done_at = Some(unix_now());
    row.content = None;
    row.meta = Value::Null;
    true
}

/// [`Outbox::ack`] on one row: its follow-up is done (also when it was before).
pub(crate) fn ack_in(row: &mut Row) -> bool {
    if row.state != State::Sent || !row.follow_up || row.acked {
        return false;
    }
    row.acked = true;
    row.meta = Value::Null;
    true
}

/// What a change did, from the row after it (`None`: there is none) and whether it was made.
pub(crate) fn change_of(row: Option<Row>, made: bool) -> Change {
    match row {
        None => Change::NoRow,
        Some(_) if made => Change::Made,
        Some(row) => Change::TooLate(Box::new(row)),
    }
}

/// Sends the rows whose content is made when they go out ([`Outgoing::later`]), for
/// [`Outbox::deliver_with`].
pub trait Sender: Sync {
    /// Send `row` into `room` (joined) now, with its transaction ID ([`Row::send_key`]) and at
    /// most `retry`'s attempts: render what it says from the bot's data, or say it is not
    /// needed any more. Called again for the same row after a failure or a restart, so the
    /// send must not post twice under its key.
    fn send(
        &self,
        room: &Room,
        row: &Row,
        retry: Retry,
    ) -> impl std::future::Future<Output = Sent> + Send;

    /// The step after `row` (one with [`Outgoing::follow_up`]) went out as `event_id`: right
    /// after the send, before the next row of its room; after a restart again, for a row
    /// whose step a stop cut off. Whether it is done (else: again after the next restart).
    /// It may run twice for a row, so it must not do twice what it did once (keys of its
    /// own: [`Row::send_key`] with [`SendKey::part`]).
    fn after_send(
        &self,
        room: &Room,
        row: &Row,
        event_id: &EventId,
    ) -> impl std::future::Future<Output = bool> + Send {
        let _ = (room, row, event_id);
        async { true }
    }
}

/// What a [`Sender`] did with a row.
#[derive(Debug)]
pub enum Sent {
    /// It went out as this event.
    Event(OwnedEventId),
    /// It went out, not as one event the outbox would keep (an edit of a message there, a
    /// few messages): sent, without an event ID, and no follow-up.
    Delivered,
    /// Not needed any more: the row ends as [`State::Cancelled`], not as a failure.
    NotNeeded,
    /// Sending failed: as the outbox's own sends, waits on a failure the server may get over,
    /// given up on one that stays.
    Error(matrix_sdk::Error),
    /// Failed for a reason of the bot's that may pass (its database, a check against the
    /// server): tried again later, a try counted.
    Later(String),
    /// It can never go out (what it would say is gone): given up.
    Failed(String),
}

/// The [`Sender`] of [`Outbox::deliver`]: there is none, a row made when it goes out is
/// given up.
struct NoSender;

impl Sender for NoSender {
    async fn send(&self, _room: &Room, _row: &Row, _retry: Retry) -> Sent {
        Sent::Failed("a row made when it goes out, and no sender for it".to_owned())
    }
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
    /// How long a sent or cancelled row (without its content) is kept, for the dedup key
    /// (`Duration::MAX`: for good, a bot that looks its sent rows up later).
    pub keep_sent: Duration,
    /// How long a failed row (with its content) is kept.
    pub keep_failed: Duration,
    /// At most this many sent or cancelled rows are kept (the newest).
    pub max_sent: usize,
    /// A row queued longer ago than this is given up instead of tried (news that is stale by
    /// then); `None`: no limit.
    pub max_age: Option<Duration>,
    /// A row that is done (sent, its follow-up done; cancelled; failed) is removed at the end
    /// of the round instead of kept ([`Self::keep_sent`], [`Self::keep_failed`]): for a bot
    /// that keeps nothing of what it sent where (no dedup after the send, no failed content).
    pub forget_done: bool,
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
            forget_done: false,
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
    /// Rows its [`Sender`] sent without one event to name ([`Sent::Delivered`]), as they were.
    pub delivered: Vec<Row>,
    /// Rows its [`Sender`] found not needed any more in this round.
    pub cancelled: Vec<Row>,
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
    /// Its first round is still to come (or one of its rooms was not ready then): that round
    /// does the follow-ups a stop may have cut off.
    first_round: Arc<std::sync::atomic::AtomicBool>,
}

impl<S: Store> Clone for Outbox<S> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            policy: self.policy.clone(),
            files: self.files.clone(),
            status: self.status.clone(),
            wake: Arc::clone(&self.wake),
            first_round: Arc::clone(&self.first_round),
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
            first_round: Arc::new(std::sync::atomic::AtomicBool::new(true)),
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

    pub fn policy(&self) -> &Policy {
        &self.policy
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
        let mut row = outgoing.row(unix_now(), file);
        // about a row that went out already: aimed now, complete on disk
        if let Some(of) = &row.of {
            if let Target::Event(event) = self.target(of).await? {
                if let Some(content) = row.content.as_mut() {
                    aim(&row.event_type, content, &event);
                }
            }
        }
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
    /// transaction ID (posted once). The number of them. (The first round of an outbox does
    /// the follow-ups a stop cut off: [`Sender::after_send`].)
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
        self.blocking(|s| s.rows(&ALL_STATES)).await
    }

    /// Where the row keyed `of` is, for a row about it.
    async fn target(&self, of: &str) -> Result<Target> {
        let of = of.to_owned();
        self.blocking(move |s| Ok(target_in(s.rows(&ALL_STATES)?, &of)))
            .await
    }

    /// The waiting row of `with`'s key says what `with` says (its content and `meta`; the
    /// transaction ID, group and room stay), if it was never tried. A row made when it goes out
    /// gets the new `meta`; what the bot renders it from, it changes itself on [`Change::Made`]
    /// (in the same transaction: [`sqlite::replace`]).
    pub async fn replace(&self, with: Outgoing) -> Result<Change> {
        anyhow::ensure!(
            with.file.is_none(),
            "a file is not replaced in a waiting row"
        );
        let key = with.key.clone();
        self.change(key, move |row| replace_in(row, &with)).await
    }

    /// The waiting row of `key` will not go out ([`State::Cancelled`]), if it was never tried.
    pub async fn cancel(&self, key: &str) -> Result<Change> {
        self.change(key.to_owned(), cancel_in).await
    }

    /// The follow-up of the sent row of `key` is done: it is not done again, its `meta` goes
    /// ([`Sender::after_send`] returning `true` does this). Whether there is such a row (done
    /// before counts).
    pub async fn ack(&self, key: &str) -> Result<bool> {
        let row = self
            .blocking({
                let key = key.to_owned();
                move |s| s.modify(&key, &mut ack_in)
            })
            .await?;
        Ok(row.is_some_and(|r| r.state == State::Sent && r.follow_up && r.acked))
    }

    async fn change(
        &self,
        key: String,
        mut f: impl FnMut(&mut Row) -> bool + Send + 'static,
    ) -> Result<Change> {
        let changed = self
            .blocking(move |s| {
                let mut made = false;
                let row = s.modify(&key, &mut |row| {
                    made = f(row);
                    made
                })?;
                Ok(change_of(row, made))
            })
            .await?;
        if changed == Change::Made {
            self.update_status().await;
        }
        Ok(changed)
    }

    /// Whether every row of `group` is done (sent, failed or cancelled); a group without rows
    /// is.
    pub async fn group_done(&self, group: &str) -> Result<bool> {
        let group = group.to_owned();
        self.blocking(move |s| {
            Ok(!s
                .rows(&[State::Pending, State::Sending])?
                .iter()
                .any(|r| r.group.as_deref() == Some(group.as_str())))
        })
        .await
    }

    /// Drop all rows of `group` (and with them who it went to), if every one is done; whether
    /// it was dropped.
    pub async fn remove_group(&self, group: &str) -> Result<bool> {
        let group = group.to_owned();
        self.blocking(move |s| {
            let rows: Vec<Row> = s
                .rows(&[
                    State::Pending,
                    State::Sending,
                    State::Sent,
                    State::Failed,
                    State::Cancelled,
                ])?
                .into_iter()
                .filter(|r| r.group.as_deref() == Some(group.as_str()))
                .collect();
            if rows.iter().any(|r| r.state.is_open()) {
                return Ok(false);
            }
            s.remove(&rows.iter().map(|r| r.id).collect::<Vec<_>>())?;
            Ok(true)
        })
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

    /// Send what is due, room by room in queue order. A row made when it goes out
    /// ([`Outgoing::later`]) is given up: that takes [`Self::deliver_with`].
    pub async fn deliver(&self, client: &Client) -> Result<Round> {
        self.deliver_with(client, &NoSender).await
    }

    /// [`Self::deliver`], a row made when it goes out sent by `sender`.
    pub async fn deliver_with(&self, client: &Client, sender: &impl Sender) -> Result<Round> {
        let mut round = Round::default();
        if self
            .first_round
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            // the follow-ups a stop may have cut off (after the send, before the step)
            let unacked: Vec<Row> = self
                .blocking(|s| s.rows(&[State::Sent]))
                .await?
                .into_iter()
                .filter(|r| r.follow_up && !r.acked)
                .collect();
            if !unacked.is_empty() {
                info!(
                    count = unacked.len(),
                    "Outbox: sent rows whose follow-up a stop may have cut off get it now"
                );
            }
            for row in unacked {
                let room = client.get_room(&row.room);
                match (room_readiness(room.as_ref()), room, row.event_id.clone()) {
                    (Readiness::Ready, Some(room), Some(event_id)) => {
                        self.follow_up(sender, &room, &row, &event_id).await?;
                    }
                    // not yet: the next round looks again
                    (Readiness::Wait(_), _, _) => {
                        self.first_round
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }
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
        let stale = |row: &Row| {
            self.policy
                .max_age
                .is_some_and(|age| now.saturating_sub(row.created_at) > age.as_secs())
        };
        let mut uploads: HashMap<String, Arc<Attachment>> = HashMap::new();
        for (room_id, rows) in rooms {
            let room = client.get_room(&room_id);
            let (room, rows) = match room_readiness(room.as_ref()) {
                Readiness::Ready => (room.expect("ready rooms are known"), rows.into_iter()),
                Readiness::Wait(reason) => {
                    for row in rows {
                        if stale(&row) {
                            self.give_up_open(row, "too old to post any more", &mut round)
                                .await?;
                            continue;
                        }
                        if row.next_try_at <= now {
                            let at = now + self.policy.room_wait.as_secs();
                            if let Some(mut row) = self.claim(row.id).await? {
                                row.state = State::Pending;
                                row.next_try_at = at;
                                row.last_error = Some(reason.to_owned());
                                self.save(row).await?;
                            } else {
                                continue;
                            }
                        }
                        round.waiting += 1;
                    }
                    continue;
                }
                Readiness::Gone(reason) => {
                    for row in rows {
                        self.give_up_open(row, reason, &mut round).await?;
                    }
                    continue;
                }
            };
            // a redaction stands alone: it neither waits for the others nor holds them
            let (standalone, ordered): (Vec<Row>, Vec<Row>) =
                rows.partition(|row| row.event_type == REDACTION);
            let mut ordered = ordered.into_iter();
            while let Some(row) = ordered.next() {
                if stale(&row) {
                    self.give_up_open(row, "too old to post any more", &mut round)
                        .await?;
                    continue;
                }
                if row.next_try_at > now {
                    // the head waits: so does the rest of the room (order)
                    round.waiting += 1 + ordered.len();
                    break;
                }
                // as it is now: changed or cancelled since the round read it, maybe
                let Some(row) = self.claim(row.id).await? else {
                    continue;
                };
                if self
                    .attempt(&room, row, sender, &mut uploads, &mut round)
                    .await?
                {
                    round.waiting += 1 + ordered.len();
                    break;
                }
            }
            for row in standalone {
                if stale(&row) {
                    self.give_up_open(row, "too old to post any more", &mut round)
                        .await?;
                    continue;
                }
                if row.next_try_at > now {
                    round.waiting += 1;
                    continue;
                }
                let Some(row) = self.claim(row.id).await? else {
                    continue;
                };
                if self
                    .attempt(&room, row, sender, &mut uploads, &mut round)
                    .await?
                {
                    round.waiting += 1;
                }
            }
        }
        self.prune().await?;
        self.update_status().await;
        Ok(round)
    }

    /// Send `row` (claimed) into `room` now and note what became of it: whether it waits for
    /// another try.
    async fn attempt(
        &self,
        room: &Room,
        mut row: Row,
        sender: &impl Sender,
        uploads: &mut HashMap<String, Arc<Attachment>>,
        round: &mut Round,
    ) -> Result<bool> {
        let standalone = row.event_type == REDACTION;
        // about another row: aimed at its event now, or waiting for it, or not needed
        let gone = match row.of.clone() {
            None => false,
            Some(of) => match self.target(&of).await? {
                Target::Event(event) => {
                    if let Some(content) = row.content.as_mut() {
                        aim(&row.event_type, content, &event);
                    }
                    false
                }
                Target::Waits => {
                    row.state = State::Pending;
                    row.next_try_at = unix_now() + self.policy.room_wait.as_secs();
                    row.last_error = Some("waits for the message it is about".to_owned());
                    self.save(row).await?;
                    return Ok(true);
                }
                Target::Gone => true,
            },
        };
        let outcome = match &row.content {
            _ if gone => Sent::NotNeeded,
            Some(_) if standalone => self.send_redaction(room, &row).await,
            Some(_) => match self.send_row(room, &row, uploads).await {
                Ok(event_id) => Sent::Event(event_id),
                Err(SendError::Matrix(e)) => Sent::Error(e),
                Err(SendError::File(e)) => Sent::Failed(format!("{e:#}")),
            },
            None => sender.send(room, &row, self.policy.retry).await,
        };
        let (reason, transient, retry_after) = match outcome {
            Sent::Event(event_id) => {
                let sent = row.clone();
                row.state = State::Sent;
                row.event_id = Some(event_id.clone());
                row.done_at = Some(unix_now());
                row.content = None;
                if !row.follow_up {
                    row.meta = Value::Null;
                }
                row.last_error = None;
                self.save(row).await?;
                if sent.follow_up {
                    self.follow_up(sender, room, &sent, &event_id).await?;
                }
                round.sent.push((sent, event_id));
                return Ok(false);
            }
            Sent::Delivered => {
                let sent = row.clone();
                row.state = State::Sent;
                row.done_at = Some(unix_now());
                row.content = None;
                row.meta = Value::Null;
                row.acked = row.follow_up;
                row.last_error = None;
                self.save(row).await?;
                round.delivered.push(sent);
                return Ok(false);
            }
            Sent::NotNeeded => {
                let before = row.clone();
                row.state = State::Cancelled;
                row.done_at = Some(unix_now());
                row.content = None;
                row.meta = Value::Null;
                self.save(row).await?;
                round.cancelled.push(before);
                return Ok(false);
            }
            Sent::Failed(reason) => {
                self.give_up(row, reason, round).await?;
                return Ok(false);
            }
            // a redaction is tried again whatever the server said (but "not there")
            Sent::Error(e) => {
                let (transient, retry_after) = classify_error(&e);
                (e.to_string(), transient || standalone, retry_after)
            }
            Sent::Later(reason) => (reason, true, None),
        };
        row.attempts += 1;
        let exhausted = self
            .policy
            .max_attempts
            .is_some_and(|max| row.attempts >= max);
        if !transient || exhausted {
            self.give_up(row, reason, round).await?;
            return Ok(false);
        }
        let pause = retry_after.unwrap_or_else(|| self.policy.pause(row.attempts));
        warn!(room_id = %row.room, key = %row.key, attempts = row.attempts,
              "Outbox: sending failed, trying again in {pause:?}: {reason}");
        row.state = State::Pending;
        row.next_try_at = unix_now() + pause.as_secs();
        row.last_error = Some(short(&reason));
        round.error = row.last_error.clone();
        self.save(row).await?;
        Ok(true)
    }

    /// A redaction's row: the event it names taken away, with the row's transaction ID; not
    /// needed when the server says the event is not there.
    async fn send_redaction(&self, room: &Room, row: &Row) -> Sent {
        let content = row.content.as_ref().unwrap_or(&Value::Null);
        let Some(target) = content["redacts"]
            .as_str()
            .and_then(|event| OwnedEventId::try_from(event).ok())
        else {
            return Sent::Failed("a redaction without the event it takes away".to_owned());
        };
        let reason = content["reason"].as_str();
        match crate::send::redact_with(room, &target, reason, &row.send_key(), self.policy.retry)
            .await
        {
            Ok(event_id) => Sent::Event(event_id),
            Err(e)
                if matches!(
                    e.client_api_error_kind(),
                    Some(matrix_sdk::ruma::api::error::ErrorKind::NotFound)
                ) =>
            {
                Sent::NotNeeded
            }
            Err(e) => Sent::Error(e),
        }
    }

    /// The bot's step after `row` went out, acknowledged when it is done.
    async fn follow_up(
        &self,
        sender: &impl Sender,
        room: &Room,
        row: &Row,
        event_id: &EventId,
    ) -> Result<()> {
        if sender.after_send(room, row, event_id).await {
            let key = row.key.clone();
            self.blocking(move |s| s.modify(&key, &mut ack_in)).await?;
        } else {
            warn!(room_id = %row.room, key = %row.key,
                  "Outbox: the step after a send is not done; again after the next start");
        }
        Ok(())
    }

    async fn claim(&self, id: u64) -> Result<Option<Row>> {
        self.blocking(move |s| s.claim(id)).await
    }

    /// Give up `row` as read by the round, unless it changed meanwhile (cancelled).
    async fn give_up_open(&self, row: Row, reason: &str, round: &mut Round) -> Result<()> {
        match self.claim(row.id).await? {
            Some(row) => self.give_up(row, reason.to_owned(), round).await,
            None => Ok(()),
        }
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

    /// Drop sent, cancelled and failed rows past their time (and sent or cancelled ones beyond
    /// [`Policy::max_sent`]), and the files no open row needs.
    async fn prune(&self) -> Result<()> {
        let policy = self.policy.clone();
        let now = unix_now();
        let files_needed = self
            .blocking(move |s| {
                let mut done = s.rows(&[State::Sent, State::Cancelled, State::Failed])?;
                let mut drop = Vec::new();
                done.sort_by_key(|r| std::cmp::Reverse(r.done_at.unwrap_or(0)));
                let mut sent_kept = 0;
                for row in &done {
                    let age = now.saturating_sub(row.done_at.unwrap_or(now));
                    if policy.forget_done {
                        // a follow-up still to do keeps its row until it is done
                        if !(row.state == State::Sent && row.follow_up && !row.acked) {
                            drop.push(row.id);
                        }
                        continue;
                    }
                    let keep = match row.state {
                        State::Sent | State::Cancelled => {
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

/// `content` (rendered without its file) pointing at the uploaded `source`; an edit's
/// `m.new_content` too.
fn with_source(content: &mut Value, source: MediaSource) -> Result<()> {
    let object = content
        .as_object_mut()
        .context("a file's content is not an object")?;
    if let Some(new) = object.get_mut("m.new_content") {
        with_source(new, source.clone())?;
    }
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
