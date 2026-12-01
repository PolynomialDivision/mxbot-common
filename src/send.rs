//! Sending: the one way a bot's messages, reactions, redactions and pins reach a room.
//!
//! * [`post`] sends a [`Message`] (text, notice, HTML, Markdown, a file, a reply, a thread
//!   reply, an edit) under a [`SendKey`]; [`crate::reaction::react`], [`redact`],
//!   [`crate::pins::apply`] and [`tell_admins`] are the other operations. Each returns the
//!   event ID.
//! * A [`SendKey`] names what is sent (job, occurrence; the room is added), and the
//!   transaction ID comes from it: a send repeated after a crash or a restart is answered
//!   with the event the homeserver already has instead of a second one.
//! * One retry layer, the SDK's: the same request (so one transaction ID by construction)
//!   repeated on transient failures, at most [`Retry`]'s attempts, all inside a deadline;
//!   plus, with `trust = "cross_signed"`, one more try after accepting a changed identity.
//! * [`Chat`] is the same as a trait over room IDs, for code a test runs against
//!   [`crate::testing::FakeChat`]; [`MatrixChat`] is the real one.
//!
//! The functions of the earlier API ([`send_with_retry`], [`send_with_retry_txn`],
//! [`send_until`], [`send_raw_with_retry_txn`], [`in_thread`], [`thread_root`]) stay for
//! one phase and go through the same layer; new code uses the above.

use std::{
    collections::HashSet,
    fmt,
    future::Future,
    sync::{LazyLock, RwLock},
    time::{Duration, Instant, SystemTime},
};

use matrix_sdk::{
    config::RequestConfig,
    ruma::{
        api::{
            client::redact::redact_event,
            error::{ErrorKind, RetryAfter},
        },
        events::{
            relation::Thread,
            room::message::{OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContent},
            MessageLikeEventContent,
        },
        EventId, OwnedEventId, OwnedRoomId, OwnedTransactionId, OwnedUserId, RoomId, TransactionId,
        UserId,
    },
    Client, Room, RoomState,
};

use crate::{admin::Admins, format::Message, pins::PinOutcome, pins::Pins};

/// Attempts of a send by default: the first and eight more. The SDK waits 0.5 s, 1 s, 2 s,
/// 4 s, 8 s, 16 s, then 30 s twice between them (doubling from 0.5 s, no jitter, capped at
/// [`MAX_DELAY`]): about 92 s in all, so a homeserver restart inside [`DEADLINE`] is ridden out.
pub const ATTEMPTS: usize = 9;
/// How long a send may take by default, waits included: a `Retry-After` the server gives
/// replaces the SDK's backoff without a cap, and a hung request takes its full timeout.
pub const DEADLINE: Duration = Duration::from_secs(120);
/// The longest single wait between two attempts the SDK makes (a server's `Retry-After`
/// excepted).
const MAX_DELAY: Duration = Duration::from_secs(30);
/// Attempts of a send that runs until a deadline ([`Retry::until`]): the deadline ends it
/// first. (The SDK itself stops after about 15 minutes of waiting in all.)
const UNTIL_ATTEMPTS: usize = 1_000;

/// How long a send keeps trying: at most a number of attempts (HTTP requests), within a
/// deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    attempts: usize,
    deadline: Deadline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deadline {
    After(Duration),
    At(Instant),
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: if quick_retries() { 2 } else { ATTEMPTS },
            deadline: Deadline::After(DEADLINE),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
thread_local! {
    /// Set on a test's thread by [`crate::testing::quick_retries`].
    pub(crate) static QUICK_RETRIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a test on this thread asked for fewer tries and shorter pauses
/// ([`crate::testing::quick_retries`]); never outside tests.
pub(crate) fn quick_retries() -> bool {
    #[cfg(any(test, feature = "testing"))]
    return QUICK_RETRIES.with(std::cell::Cell::get);
    #[cfg(not(any(test, feature = "testing")))]
    false
}

impl Retry {
    /// At most `attempts` HTTP requests (at least one).
    pub fn attempts(mut self, attempts: usize) -> Self {
        self.attempts = attempts.max(1);
        self
    }

    /// Given up after `deadline`, counted from the start of the send.
    pub fn within(mut self, deadline: Duration) -> Self {
        self.deadline = Deadline::After(deadline);
        self
    }

    /// Transient failures (a homeserver restart, a network outage) retried until `deadline`,
    /// for a post that must not get lost in a short outage but makes no sense later. The first
    /// attempt is made even past the deadline: callers decide beforehand whether to send.
    pub fn until(deadline: Instant) -> Self {
        Self {
            attempts: UNTIL_ATTEMPTS,
            deadline: Deadline::At(deadline),
        }
    }

    /// The most HTTP requests a send makes.
    pub fn limit(&self) -> usize {
        self.attempts
    }

    /// The attempts and the instant the send is given up at, from now; a deadline already
    /// past leaves one attempt (and the request's own timeout).
    fn plan(&self) -> (usize, Option<Instant>) {
        let now = Instant::now();
        let at = match self.deadline {
            Deadline::After(after) => now + after,
            Deadline::At(at) => at,
        };
        if at <= now {
            (1, None)
        } else {
            (self.attempts, Some(at))
        }
    }
}

/// The client's request settings (timeout) with `attempts` and the longest wait between them.
fn request_config(client: &Client, attempts: usize) -> RequestConfig {
    client
        .request_config()
        .retry_limit(attempts)
        .max_retry_time(MAX_DELAY)
}

/// A send that did not finish before its deadline ([`Retry`]); in
/// `matrix_sdk::Error::UnknownError`. Transient: the homeserver may have it by now, and a
/// repeat with the same [`SendKey`] does not post twice.
#[derive(Debug)]
pub struct DeadlinePassed;

impl fmt::Display for DeadlinePassed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the send did not finish before its deadline")
    }
}

impl std::error::Error for DeadlinePassed {}

/// The bot is not in the room a send was for (in `matrix_sdk::Error::UnknownError`).
#[derive(Debug)]
pub struct NotInRoom(pub OwnedRoomId);

impl fmt::Display for NotInRoom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not in room {}", self.0)
    }
}

impl std::error::Error for NotInRoom {}

/// The error of a send that ran out of time ([`DeadlinePassed`]).
pub fn deadline_passed() -> matrix_sdk::Error {
    matrix_sdk::Error::UnknownError(Box::new(DeadlinePassed))
}

/// The error of a send into a room the bot is not in ([`NotInRoom`]).
pub fn not_in_room(room: &RoomId) -> matrix_sdk::Error {
    matrix_sdk::Error::UnknownError(Box::new(NotInRoom(room.to_owned())))
}

/// Whether `error` is a send that ran out of time ([`DeadlinePassed`]).
pub fn is_deadline(error: &matrix_sdk::Error) -> bool {
    matches!(error, matrix_sdk::Error::UnknownError(e) if e.is::<DeadlinePassed>())
}

/// Classify a failed request as retryable (408, 429 / `M_LIMIT_EXCEEDED`, 500, 502, 503, 504,
/// 507, 520, network, a send past its deadline), with any server-suggested delay
/// (`retry_after`). Also for requests other than sends: creating a room, inviting.
pub fn classify_error(error: &matrix_sdk::Error) -> (bool, Option<Duration>) {
    if is_deadline(error) {
        return (true, None);
    }
    let matrix_sdk::Error::Http(http_error) = error else {
        // Serialization, crypto or store errors are not known to be transient.
        return (false, None);
    };
    let Some(api_error) = http_error.as_client_api_error() else {
        // No Matrix error body (connection reset, timeout, …): transient.
        return (true, None);
    };
    let retry_after = api_error.error_kind().and_then(|kind| match kind {
        ErrorKind::LimitExceeded(data) => data.retry_after.as_ref().and_then(|r| match r {
            RetryAfter::Delay(delay) => Some(*delay),
            RetryAfter::DateTime(at) => at.duration_since(SystemTime::now()).ok(),
        }),
        _ => None,
    });
    (
        is_transient_status(api_error.status_code.as_u16()),
        retry_after,
    )
}

/// The statuses a server may get over, as the SDK counts them: a timeout, a rate limit, and
/// the 5xx of an overload or a restart. Any other status is an answer that stays.
pub(crate) fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 507 | 520)
}

// ── Send keys ───────────────────────────────────────────────────────────────

/// What a send is the occurrence of: a counter, the event it answers, an ID from the bot's
/// state. Deliberately not made from a string: a key built from what a message says
/// swallows the next message that says the same (the homeserver answers a known transaction
/// ID with the old event); [`Occurrence::id`] says out loud that a string is an identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Occurrence(String);

impl Occurrence {
    /// An identifier the bot keeps (a slot key, a meeting's ID, a date): never the text of a
    /// message, a person's words, or a value from a feed.
    pub fn id(id: impl fmt::Display) -> Self {
        Self(id.to_string())
    }
}

macro_rules! occurrence_from_number {
    ($($t:ty),*) => {$(
        impl From<$t> for Occurrence {
            fn from(n: $t) -> Self {
                Self(n.to_string())
            }
        }
    )*};
}
occurrence_from_number!(u8, u16, u32, u64, usize, i32, i64);

impl From<&'static str> for Occurrence {
    /// A name in the bot's code (`"closed"`, `"seed"`): a string literal, never text put
    /// together at run time.
    fn from(name: &'static str) -> Self {
        Self(name.to_owned())
    }
}

impl From<&EventId> for Occurrence {
    /// The event a send answers or follows.
    fn from(event: &EventId) -> Self {
        Self(event.to_string())
    }
}

impl From<&OwnedEventId> for Occurrence {
    fn from(event: &OwnedEventId) -> Self {
        Self(event.to_string())
    }
}

impl From<OwnedEventId> for Occurrence {
    fn from(event: OwnedEventId) -> Self {
        Self(event.to_string())
    }
}

impl From<&UserId> for Occurrence {
    /// The person a send is for (a direct message of a job that runs once per person).
    fn from(user: &UserId) -> Self {
        Self(user.to_string())
    }
}

/// The name of a send, and so its transaction ID in each room ([`SendKey::txn_in`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SendKey(Key);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Named {
        job: &'static str,
        occurrence: String,
    },
    Fresh(String),
    Stored(OwnedTransactionId),
    /// A key made at run time (by [`crate::schedule`]: job and slot; by a bot:
    /// [`SendKey::made`]): `txn_for("{key}:{room}")`.
    Made(String),
}

impl SendKey {
    /// The send of `job` (the bot's name for it, e.g. `"calendar:daily"`) for `occurrence`.
    /// In a room it is `txn_for("{job}:{occurrence}:{room}")`, the scheme the bots used with
    /// [`txn_for`] already.
    pub fn new(job: &'static str, occurrence: impl Into<Occurrence>) -> Self {
        Self(Key::Named {
            job,
            occurrence: occurrence.into().0,
        })
    }

    /// A send nobody repeats (an answer to a command): a random ID, the same for every retry
    /// of this send, different per room.
    pub fn fresh() -> Self {
        Self(Key::Fresh(TransactionId::new().to_string()))
    }

    /// A transaction ID the bot keeps itself (an outbox row) or used before in another
    /// format, as it is (the room is not added). Keeps a send started before an update from
    /// being posted twice after it.
    pub fn stored(txn: impl Into<OwnedTransactionId>) -> Self {
        Self(Key::Stored(txn.into()))
    }

    /// The send of a scheduled job's slot under `key` (job and slot, see
    /// [`crate::schedule::post`]): `txn_for("{key}:{room}")`.
    #[cfg(feature = "schedule")]
    pub(crate) fn slot(key: &str) -> Self {
        Self::made(key)
    }

    /// A key the bot makes at run time, its own name for the send with what makes it one
    /// (`"members-hold:{room}:{episode}"`): in a room it is `txn_for("{key}:{room}")`, the scheme
    /// of a bot that named its sends so before.
    pub fn made(key: impl Into<String>) -> Self {
        Self(Key::Made(key.into()))
    }

    /// A send that belongs to this one (a button under the message, its edit): its own key,
    /// made from this one and `part`. For a stored ID: `"{txn}-{part}"`.
    pub fn part(&self, part: impl Into<Occurrence>) -> Self {
        let part = part.into().0;
        Self(match &self.0 {
            Key::Named { job, occurrence } => Key::Named {
                job,
                occurrence: format!("{occurrence}/{part}"),
            },
            Key::Fresh(base) => Key::Fresh(format!("{base}/{part}")),
            Key::Stored(txn) => Key::Stored(format!("{txn}-{part}").into()),
            Key::Made(key) => Key::Made(format!("{key}/{part}")),
        })
    }

    /// The transaction ID of this send in `room`.
    pub fn txn_in(&self, room: &RoomId) -> OwnedTransactionId {
        match &self.0 {
            Key::Named { job, occurrence } => txn_for(&format!("{job}:{occurrence}:{room}")),
            Key::Fresh(base) => txn_for(&format!("fresh:{base}:{room}")),
            Key::Stored(txn) => txn.clone(),
            Key::Made(key) => txn_for(&format!("{key}:{room}")),
        }
    }
}

/// A transaction ID derived from `key`: the same key gives the same ID, so a
/// message sent again after a crash or a restart (a scheduled post the bot's
/// ledger runs again) is answered with the first event instead of a second
/// post. tuwunel remembers transaction IDs per device for good, so the key
/// must name the occurrence (job, date or slot, room), never only the
/// content: a key that comes back later swallows the new message. [`SendKey`] does this.
pub fn txn_for(key: &str) -> OwnedTransactionId {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    OwnedTransactionId::from(format!("mxbot-{hex}"))
}

// ── The one retry layer ─────────────────────────────────────────────────────

/// Run `send` within the deadline `at` (none: as long as it takes).
async fn within<T>(
    at: Option<Instant>,
    send: impl Future<Output = Result<T, matrix_sdk::Error>>,
) -> Result<T, matrix_sdk::Error> {
    match at {
        Some(at) => tokio::time::timeout_at(at.into(), send)
            .await
            .unwrap_or_else(|_| Err(deadline_passed())),
        None => send.await,
    }
}

/// `trust = "cross_signed"`: someone's identity changed and the watcher has not caught up
/// yet. Whether it was accepted now (then the send is tried once more).
async fn accepted_changed_identity(room: &Room, error: &matrix_sdk::Error) -> bool {
    match crate::trust::changed_identities(error) {
        Some(users) if crate::trust::follows_new_identities() => {
            crate::trust::accept_new_identities(&room.client(), users).await
        }
        _ => false,
    }
}

// ── Cleartext mentions ──────────────────────────────────────────────────────

/// Whether a message's `m.mentions` also goes into the cleartext content of its
/// `m.room.encrypted` event (`[matrix] cleartext_mentions`, `cleartext_mentions_except`).
///
/// Downstream and not standard Matrix (MSC3952 keeps `m.mentions` inside the ciphertext): the
/// homeserver's mention push rule then matches the event, so a mention wakes a phone in an
/// encrypted room set to mentions only, and every server in the room learns who is mentioned.
/// The fork of matrix-rust-sdk adds the copy only when asked (`with_cleartext_content`), and
/// only to an event it encrypts: nothing changes in an unencrypted room, and reactions go out
/// unencrypted anyway. Only mentions that name someone (or `@room`) are copied, never `{}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleartextMentions {
    /// The copy is made (default).
    pub on: bool,
    /// Rooms where it is not, even when on.
    pub except: HashSet<OwnedRoomId>,
}

impl Default for CleartextMentions {
    fn default() -> Self {
        Self {
            on: true,
            except: HashSet::new(),
        }
    }
}

impl CleartextMentions {
    /// The setting of a `[matrix]` table.
    pub fn of(matrix: &crate::config::MatrixConfig) -> Self {
        Self {
            on: matrix.cleartext_mentions,
            except: matrix.cleartext_mentions_except.iter().cloned().collect(),
        }
    }

    /// Whether the copy is made in `room`.
    pub fn applies_in(&self, room: &RoomId) -> bool {
        self.on && !self.except.contains(room)
    }

    /// The cleartext fields to ask for when `content` is sent into `room`: its `m.mentions`,
    /// if they name someone or the room and the copy applies there.
    fn fields_for(
        &self,
        room: &RoomId,
        content: &serde_json::Value,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        let mentions = content.get("m.mentions")?;
        let names_someone = mentions
            .get("user_ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|users| !users.is_empty())
            || mentions.get("room") == Some(&serde_json::Value::Bool(true));
        (names_someone && self.applies_in(room)).then(|| {
            let mut fields = serde_json::Map::new();
            fields.insert("m.mentions".to_owned(), mentions.clone());
            fields
        })
    }
}

/// The process's setting: set by [`crate::Bot::start`] from the `[matrix]` table, the default
/// (on everywhere) until then.
static CLEARTEXT_MENTIONS: LazyLock<RwLock<CleartextMentions>> = LazyLock::new(Default::default);

/// Set whether and where a message's `m.mentions` go into the cleartext ([`CleartextMentions`]).
pub fn set_cleartext_mentions(setting: CleartextMentions) {
    *CLEARTEXT_MENTIONS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = setting;
}

/// The setting now.
pub fn cleartext_mentions() -> CleartextMentions {
    CLEARTEXT_MENTIONS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Send `content` of `event_type` with `txn`: the SDK repeats the same request on transient
/// failures, at most `retry`'s attempts, all within its deadline. Its `m.mentions` go into the
/// cleartext too where [`CleartextMentions`] says so.
pub(crate) async fn send_json(
    room: &Room,
    event_type: &str,
    content: &serde_json::Value,
    txn: &TransactionId,
    retry: Retry,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    let (attempts, at) = retry.plan();
    let config = request_config(&room.client(), attempts);
    let cleartext = cleartext_mentions().fields_for(room.room_id(), content);
    within(at, async {
        let mut accepted = false;
        loop {
            let mut send = room
                .send_raw(event_type, content.clone())
                .with_transaction_id(txn)
                .with_request_config(config);
            if let Some(fields) = cleartext.clone() {
                send = send.with_cleartext_content(fields);
            }
            let sent = send.await;
            match sent {
                Ok(sent) => return Ok(sent.response.event_id),
                Err(error) => {
                    if !accepted && accepted_changed_identity(room, &error).await {
                        accepted = true;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    })
    .await
}

/// Send any message-like `content` with `txn` ([`send_json`]).
pub(crate) async fn send_content<C>(
    room: &Room,
    content: &C,
    txn: &TransactionId,
    retry: Retry,
) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent,
{
    let event_type = content.event_type().to_string();
    let json = serde_json::to_value(content)?;
    send_json(room, &event_type, &json, txn, retry).await
}

/// Run another request on the room's behalf (a state event, an upload) with `retry`'s
/// attempts and deadline: `request` gets the request settings to use.
pub(crate) async fn request<T, F, Fut>(
    client: &Client,
    retry: Retry,
    request: F,
) -> Result<T, matrix_sdk::Error>
where
    F: FnOnce(RequestConfig) -> Fut,
    Fut: Future<Output = Result<T, matrix_sdk::Error>>,
{
    let (attempts, at) = retry.plan();
    within(at, request(request_config(client, attempts))).await
}

// ── Operations ──────────────────────────────────────────────────────────────

/// Send `message` into `room` under `key` ([`Retry::default`]). A file is uploaded first
/// (once per kind, see [`crate::media::Attachment::upload`]).
pub async fn post(
    room: &Room,
    message: &Message,
    key: &SendKey,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    post_with(room, message, key, Retry::default()).await
}

/// [`post`] with `retry`.
pub async fn post_with(
    room: &Room,
    message: &Message,
    key: &SendKey,
    retry: Retry,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    let txn = key.txn_in(room.room_id());
    let source = match message.attachment() {
        Some(file) => {
            // The upload first, with its own attempts; failing there is not a failed send.
            file.upload_with(room, retry).await?;
            // Asked again right before the send, from the state the send goes by: a room
            // encrypted during the upload gets the file again, encrypted.
            Some(file.upload_with(room, retry).await?)
        }
        None => None,
    };
    send_json(
        room,
        "m.room.message",
        &message.to_json(source),
        &txn,
        retry,
    )
    .await
}

/// Redact `event` (with `reason`, shown to people) under `key`; the redaction's event ID.
pub async fn redact(
    room: &Room,
    event: &EventId,
    reason: Option<&str>,
    key: &SendKey,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    redact_with(room, event, reason, key, Retry::default()).await
}

/// [`redact`] with `retry`.
pub async fn redact_with(
    room: &Room,
    event: &EventId,
    reason: Option<&str>,
    key: &SendKey,
    retry: Retry,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    let mut request = redact_event::v3::Request::new(
        room.room_id().to_owned(),
        event.to_owned(),
        key.txn_in(room.room_id()),
    );
    request.reason = reason.map(str::to_owned);
    let client = room.client();
    self::request(&room.client(), retry, |config| async move {
        Ok(client
            .send(request)
            .with_request_config(config)
            .await?
            .event_id)
    })
    .await
}

/// The bot's direct chats with `admins` (joined, nobody else in them).
pub fn admin_rooms(client: &Client, admins: &HashSet<OwnedUserId>) -> Vec<Room> {
    client
        .joined_rooms()
        .into_iter()
        .filter(|room| crate::rooms::admin_dm_partner(room, admins).is_some())
        .collect()
}

/// `message` into each of the bot's direct chats with `admins`, under `key` (a transaction
/// ID per room). The rooms it went into with the event IDs; an error when it went into none
/// (no admin has a direct chat with the bot, or every send failed: the last error).
pub async fn tell_admins(
    client: &Client,
    admins: &HashSet<OwnedUserId>,
    message: &Message,
    key: &SendKey,
) -> Result<Vec<(OwnedRoomId, OwnedEventId)>, matrix_sdk::Error> {
    let rooms = admin_rooms(client, admins);
    let mut sent = Vec::new();
    let mut last = None;
    for room in &rooms {
        match post(room, message, key).await {
            Ok(event) => sent.push((room.room_id().to_owned(), event)),
            Err(error) => {
                tracing::warn!(room_id = %room.room_id(), %error, "A notice to an admin failed");
                last = Some(error);
            }
        }
    }
    match (sent.is_empty(), last) {
        (false, _) => Ok(sent),
        (true, Some(error)) => Err(error),
        (true, None) => Err(matrix_sdk::Error::UnknownError(
            "no admin has a direct chat with the bot".into(),
        )),
    }
}

// ── The port as a trait ─────────────────────────────────────────────────────

/// The operations of this module over room IDs, for code that a test runs against
/// [`crate::testing::FakeChat`] instead of a homeserver. [`MatrixChat`] is the real one.
pub trait Chat: Send + Sync {
    /// [`post_with`] into `room`.
    fn post_with(
        &self,
        room: &RoomId,
        message: &Message,
        key: &SendKey,
        retry: Retry,
    ) -> impl Future<Output = Result<OwnedEventId, matrix_sdk::Error>> + Send;

    /// A reaction `reaction` to `target` ([`crate::reaction::react`]).
    fn react(
        &self,
        room: &RoomId,
        target: &EventId,
        reaction: &str,
        key: &SendKey,
    ) -> impl Future<Output = Result<OwnedEventId, matrix_sdk::Error>> + Send;

    /// [`redact`] in `room`.
    fn redact(
        &self,
        room: &RoomId,
        event: &EventId,
        reason: Option<&str>,
        key: &SendKey,
    ) -> impl Future<Output = Result<OwnedEventId, matrix_sdk::Error>> + Send;

    /// [`crate::pins::apply`] in `room`.
    fn set_pins(
        &self,
        room: &RoomId,
        change: &Pins,
    ) -> impl Future<Output = Result<PinOutcome, matrix_sdk::Error>> + Send;

    /// [`tell_admins`].
    fn tell_admins(
        &self,
        message: &Message,
        key: &SendKey,
    ) -> impl Future<Output = Result<Vec<(OwnedRoomId, OwnedEventId)>, matrix_sdk::Error>> + Send;

    /// [`post`] into `room`.
    fn post(
        &self,
        room: &RoomId,
        message: &Message,
        key: &SendKey,
    ) -> impl Future<Output = Result<OwnedEventId, matrix_sdk::Error>> + Send {
        self.post_with(room, message, key, Retry::default())
    }

    /// Take back the bot's reaction `reaction` (its event ID): a redaction.
    fn unreact(
        &self,
        room: &RoomId,
        reaction: &EventId,
        key: &SendKey,
    ) -> impl Future<Output = Result<OwnedEventId, matrix_sdk::Error>> + Send {
        self.redact(room, reaction, None, key)
    }

    /// Pin `event` (last, after what is pinned now).
    fn pin(
        &self,
        room: &RoomId,
        event: &EventId,
    ) -> impl Future<Output = Result<PinOutcome, matrix_sdk::Error>> + Send {
        async move { self.set_pins(room, &Pins::new().pin(event)).await }
    }

    /// Unpin `event`.
    fn unpin(
        &self,
        room: &RoomId,
        event: &EventId,
    ) -> impl Future<Output = Result<PinOutcome, matrix_sdk::Error>> + Send {
        async move { self.set_pins(room, &Pins::new().unpin([event])).await }
    }

    /// Reaction buttons `keys` under `target`, one after the other, the n-th under
    /// `key.part(n)`; each one's result (best effort: one that fails does not stop the next).
    fn buttons<K: AsRef<str> + Sync>(
        &self,
        room: &RoomId,
        target: &EventId,
        keys: &[K],
        key: &SendKey,
    ) -> impl Future<Output = Vec<Result<OwnedEventId, matrix_sdk::Error>>> + Send {
        async move {
            let mut sent = Vec::with_capacity(keys.len());
            for (n, button) in keys.iter().enumerate() {
                sent.push(
                    self.react(room, target, button.as_ref(), &key.part(n))
                        .await,
                );
            }
            sent
        }
    }
}

/// [`Chat`] on a homeserver: the bot's client and its admins.
#[derive(Clone, Debug)]
pub struct MatrixChat {
    client: Client,
    admins: Admins,
}

impl MatrixChat {
    pub fn new(client: Client, admins: Admins) -> Self {
        Self { client, admins }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// `room` if the bot is in it.
    pub fn joined(&self, room: &RoomId) -> Result<Room, matrix_sdk::Error> {
        self.client
            .get_room(room)
            .filter(|r| r.state() == RoomState::Joined)
            .ok_or_else(|| not_in_room(room))
    }
}

impl Chat for MatrixChat {
    async fn post_with(
        &self,
        room: &RoomId,
        message: &Message,
        key: &SendKey,
        retry: Retry,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        post_with(&self.joined(room)?, message, key, retry).await
    }

    async fn react(
        &self,
        room: &RoomId,
        target: &EventId,
        reaction: &str,
        key: &SendKey,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        crate::reaction::react(&self.joined(room)?, target, reaction, key).await
    }

    async fn redact(
        &self,
        room: &RoomId,
        event: &EventId,
        reason: Option<&str>,
        key: &SendKey,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        redact(&self.joined(room)?, event, reason, key).await
    }

    async fn set_pins(
        &self,
        room: &RoomId,
        change: &Pins,
    ) -> Result<PinOutcome, matrix_sdk::Error> {
        crate::pins::apply(&self.joined(room)?, change).await
    }

    async fn tell_admins(
        &self,
        message: &Message,
        key: &SendKey,
    ) -> Result<Vec<(OwnedRoomId, OwnedEventId)>, matrix_sdk::Error> {
        tell_admins(&self.client, &self.admins.current(), message, key).await
    }
}

// ── The earlier API (one phase) ─────────────────────────────────────────────

/// Send `content`, retrying transient failures ([`classify_error`]).
///
/// Every attempt reuses one transaction ID: `PUT /send/{type}/{txnId}` is
/// idempotent, so a retry after a lost *response* returns the original event
/// instead of posting a duplicate.
///
/// Deprecated (kept for one phase): [`post`] with a [`Message`] and [`SendKey::fresh`].
pub async fn send_with_retry<C>(room: &Room, content: C) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    send_content(room, &content, &TransactionId::new(), Retry::default()).await
}

/// [`send_with_retry_txn`] that keeps retrying transient failures (a
/// homeserver restart, a network outage) until `deadline` ([`Retry::until`]), with the same
/// transaction ID throughout. The first attempt is always made, even past the deadline.
///
/// Deprecated (kept for one phase): [`post_with`] with [`Retry::until`].
pub async fn send_until<C>(
    room: &Room,
    content: C,
    txn_id: &TransactionId,
    deadline: Instant,
) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    send_content(room, &content, txn_id, Retry::until(deadline)).await
}

/// [`send_with_retry`] with a transaction ID chosen (and stored) by the
/// caller: a bot that records the ID before sending can retry the same
/// logical message after a restart without posting it twice, as long as
/// the homeserver still remembers the ID. Never reuse an ID for a
/// different message.
///
/// Deprecated (kept for one phase): [`post`] with a [`SendKey`] ([`SendKey::stored`] for an
/// ID the bot keeps).
pub async fn send_with_retry_txn<C>(
    room: &Room,
    content: C,
    txn_id: &TransactionId,
) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    send_content(room, &content, txn_id, Retry::default()).await
}

/// [`send_with_retry_txn`] for raw JSON content, e.g. a message that
/// carries an extra field of the bot's own.
///
/// Deprecated (kept for one phase): [`post`] with [`Message::field`].
pub async fn send_raw_with_retry_txn(
    room: &Room,
    event_type: &str,
    content: serde_json::Value,
    txn_id: &TransactionId,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    send_json(room, event_type, &content, txn_id, Retry::default()).await
}

/// The thread root to answer `event` in: its own thread root, or itself.
///
/// Deprecated (kept for one phase): [`Message::answer_in_thread`].
pub fn thread_root(event: &OriginalSyncRoomMessageEvent) -> OwnedEventId {
    match &event.content.relates_to {
        Some(Relation::Thread(thread)) => thread.event_id.clone(),
        _ => event.event_id.clone(),
    }
}

/// Make `content` a thread reply quoting `reply_to` under `root`.
///
/// Deprecated (kept for one phase): [`Message::thread_reply`].
pub fn in_thread(
    mut content: RoomMessageEventContent,
    root: OwnedEventId,
    reply_to: OwnedEventId,
) -> RoomMessageEventContent {
    content.relates_to = Some(Relation::Thread(Thread::reply(root, reply_to)));
    content
}

#[cfg(test)]
mod tests;
