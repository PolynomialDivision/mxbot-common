//! Private 1:1 rooms between the bot and one user, and membership checks
//! that ask the homeserver instead of trusting the local store.
//!
//! Authorization never relies on names or on `m.direct` hints (anyone can
//! mark any room as direct). Everything here fails closed: an error, an
//! extra member, a pending invite or a missing encryption event all mean
//! "not private" / "not a member".
//!
//! There is one definition of a private chat ([`judge_state`]) and one verdict on it that a
//! bot keeps ([`Verdicts`]): asked of the server, then held while the room's state, as the
//! sync brings it, says nothing against it.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};

use anyhow::{Context, Result};
use matrix_sdk::{
    ruma::{
        api::client::{
            discovery::get_capabilities::v3::{RoomVersionStability, RoomVersionsCapability},
            room::create_room::{self, RoomPowerLevelsContentOverride},
            state::{get_state_event_for_key, get_state_events},
        },
        assign,
        events::{
            direct::DirectEventContent,
            room::{
                encryption::RoomEncryptionEventContent, join_rules::JoinRule,
                member::MembershipState,
            },
            InitialStateEvent, StateEventType,
        },
        int,
        serde::Raw,
        OwnedRoomId, OwnedUserId, RoomId, RoomVersionId, UserId,
    },
    Client, Room, RoomMemberships, RoomState,
};
use serde_json::Value;
use tokio::time::Instant;

mod chats;

pub use chats::{Book, Chats, Found, Joined, Kept, NoBook, Opened};

/// Room versions the fleet has tested for new private chats, best first.
pub const PREFERRED_ROOM_VERSIONS: [RoomVersionId; 3] =
    [RoomVersionId::V12, RoomVersionId::V11, RoomVersionId::V10];

/// The room version for a new room: the first of `preferred` the server
/// supports as *stable*, else `None` (= the server's default). Room
/// version IDs are opaque strings, so "newest" is never computed: the
/// caller lists the versions it has intentionally tested, best first.
pub fn choose_room_version(
    capability: &RoomVersionsCapability,
    preferred: &[RoomVersionId],
) -> Option<RoomVersionId> {
    preferred
        .iter()
        .find(|version| {
            matches!(
                capability.available.get(*version),
                Some(RoomVersionStability::Stable)
            )
        })
        .cloned()
}

/// The request [`create_private_dm`] sends: an encrypted direct chat
/// inviting only `user`, where only the bot may change state, invite,
/// kick or ban. The bot stays the room's creator (with the highest power
/// level in every room version); `user` keeps the default level 0, which
/// still allows sending messages and reactions and redacting their own.
pub fn private_dm_request(
    user: &UserId,
    version: Option<RoomVersionId>,
) -> create_room::v3::Request {
    let initial_state = vec![InitialStateEvent::with_empty_state_key(
        RoomEncryptionEventContent::with_recommended_defaults(),
    )
    .to_raw_any()];
    // No `users` map: it would replace the server's (which seats the
    // creator at 100 in room versions before 12, and must not list the
    // creator from 12 on).
    let power_levels = assign!(RoomPowerLevelsContentOverride::default(), {
        users_default: Some(int!(0)),
        events_default: Some(int!(0)),
        state_default: Some(int!(100)),
        invite: Some(int!(100)),
        kick: Some(int!(100)),
        ban: Some(int!(100)),
        redact: Some(int!(100)),
    });
    assign!(create_room::v3::Request::new(), {
        invite: vec![user.to_owned()],
        is_direct: true,
        preset: Some(create_room::v3::RoomPreset::PrivateChat),
        initial_state,
        room_version: version,
        power_level_content_override: Raw::new(&power_levels).ok(),
    })
}

/// Create an encrypted private chat with `user` (see [`private_dm_request`])
/// in the first of `preferred` room versions the server supports as stable,
/// else in its default version.
pub async fn create_private_dm(
    client: &Client,
    user: &UserId,
    preferred: &[RoomVersionId],
) -> Result<Room> {
    let version = match client.homeserver_capabilities().room_versions().await {
        Ok(capability) => choose_room_version(&capability, preferred),
        Err(error) => {
            tracing::warn!(%error, "Could not read the server's room versions; using its default");
            None
        }
    };
    tracing::info!(version = ?version.as_ref().map(|v| v.as_str()), "Creating a private chat");
    create_room_rate_limited(
        client,
        || private_dm_request(user, version.clone()),
        RATE_LIMIT_WAIT,
    )
    .await
    .context("Creating a private chat")
}

/// The first wait after a rate limit that names none; doubled for each further one.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(2);
/// The longest wait for a rate limit, whatever the server says.
const RATE_LIMIT_MAX: Duration = Duration::from_secs(30);
const CREATE_ATTEMPTS: u32 = 4;

/// Create a room, again after a rate limit (`M_LIMIT_EXCEEDED`: the server created nothing)
/// and only then. Any other failure may have left a room behind on the server (a timeout, a
/// 5xx after the room was made), so a second request could make a second room.
async fn create_room_rate_limited(
    client: &Client,
    request: impl Fn() -> create_room::v3::Request,
    first_wait: Duration,
) -> matrix_sdk::Result<Room> {
    use matrix_sdk::ruma::api::error::{ErrorKind, RetryAfter};
    let mut backoff = crate::retry::Backoff::new(first_wait, RATE_LIMIT_MAX);
    let mut attempt = 1;
    loop {
        let error = match client.create_room(request()).await {
            Ok(room) => return Ok(room),
            Err(error) => error,
        };
        let Some(ErrorKind::LimitExceeded(limit)) = error.client_api_error_kind() else {
            return Err(error);
        };
        if attempt >= CREATE_ATTEMPTS {
            return Err(error);
        }
        let wait = match &limit.retry_after {
            Some(RetryAfter::Delay(delay)) => *delay,
            Some(RetryAfter::DateTime(at)) => at
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default(),
            None => backoff.next_delay(),
        }
        .min(RATE_LIMIT_MAX);
        tracing::warn!(
            attempt,
            "Creating a room was rate limited; again in {wait:?}"
        );
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

/// Whether the room state `events` (as served by `/state`) describe a private chat of exactly
/// `bot` and `user` ([`judge_state`]).
pub fn is_private_state(events: &[Value], bot: &str, user: &str) -> bool {
    judge_state(events, bot, user).is_ok()
}

/// Why a chat is not private ([`judge_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Someone besides the bot and the user is joined, invited or knocking, or the bot itself
    /// is not joined.
    Others,
    /// The user is not joined (only invited, gone, never there).
    NotJoined,
    /// Someone could come in without the bot's invitation: the join rule is not `invite`.
    JoinRule,
    /// Not end-to-end encrypted.
    Unencrypted,
    /// The server would not show the room's state.
    Refused,
}

/// The one definition of a private chat, for the room state `events` (as served by
/// `/state`): `bot` and `user` are both joined, nobody else is joined, invited or knocking,
/// the join rule is `invite` (no `m.room.join_rules` event means `invite`, as in the
/// server's auth rules), and the room is encrypted with Megolm. The first thing that is
/// not so, in this order.
pub fn judge_state(events: &[Value], bot: &str, user: &str) -> Result<(), Why> {
    let active: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "m.room.member")
        .filter(|e| {
            matches!(
                e["content"]["membership"].as_str(),
                Some("join" | "invite" | "knock")
            )
        })
        .collect();
    let joined = |id: &str| {
        active
            .iter()
            .any(|e| e["state_key"] == *id && e["content"]["membership"] == "join")
    };
    if bot == user
        || active
            .iter()
            .any(|e| e["state_key"] != *bot && e["state_key"] != *user)
        || !joined(bot)
    {
        return Err(Why::Others);
    }
    if !joined(user) {
        return Err(Why::NotJoined);
    }
    let rule = events
        .iter()
        .find(|e| e["type"] == "m.room.join_rules" && e["state_key"] == "")
        .map(|e| e["content"]["join_rule"].as_str());
    if !matches!(rule, None | Some(Some("invite"))) {
        return Err(Why::JoinRule);
    }
    if !events
        .iter()
        .any(|e| e["type"] == "m.room.encryption" && e["content"]["algorithm"] == MEGOLM)
    {
        return Err(Why::Unencrypted);
    }
    Ok(())
}

const MEGOLM: &str = "m.megolm.v1.aes-sha2";

/// A chat that waits for `user`: [`judge_state`] holds once `user`, now invited, joins (the bot
/// joined, `user` invited, nobody else joined, invited or knocking, the join rule `invite`,
/// encrypted). What the bot writes there only `user` can read, as in a chat it has just opened.
pub fn judge_waiting_state(events: &[Value], bot: &str, user: &str) -> Result<(), Why> {
    let invited = events.iter().any(|e| {
        e["type"] == "m.room.member"
            && e["state_key"] == *user
            && e["content"]["membership"] == "invite"
    });
    if !invited {
        return Err(Why::NotJoined);
    }
    let joined: Vec<Value> = events
        .iter()
        .map(|e| {
            let mut e = e.clone();
            if e["type"] == "m.room.member" && e["state_key"] == *user {
                e["content"]["membership"] = "join".into();
            }
            e
        })
        .collect();
    judge_state(&joined, bot, user)
}

/// What the server says about a chat that should be private ([`private_dm_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privacy {
    /// Private ([`judge_state`]).
    Private,
    /// The server answered, and it is not (or refused to show its state).
    NotPrivate(Why),
    /// No answer it could not get over (none at all, 429, a 5xx of an overload): ask again later.
    Unknown,
}

impl Privacy {
    pub fn is_private(self) -> bool {
        self == Privacy::Private
    }
}

/// [`judge_state`] for `room_id`, from the server's current state, telling "not private"
/// apart from "the server did not answer".
pub async fn private_dm_state(client: &Client, room_id: &RoomId, user: &UserId) -> Privacy {
    state_judged(client, room_id, user, judge_state).await
}

/// [`judge_waiting_state`] for `room_id`, from the server's current state (asked every time).
pub async fn waiting_dm_state(client: &Client, room_id: &RoomId, user: &UserId) -> Privacy {
    state_judged(client, room_id, user, judge_waiting_state).await
}

async fn state_judged(
    client: &Client,
    room_id: &RoomId,
    user: &UserId,
    judge: fn(&[Value], &str, &str) -> Result<(), Why>,
) -> Privacy {
    let Some(bot) = client.user_id() else {
        return Privacy::Unknown;
    };
    let events = match state_now(client, room_id).await {
        Ok(events) => events,
        Err(error) if no_answer(&error) => return Privacy::Unknown,
        Err(_) => return Privacy::NotPrivate(Why::Refused),
    };
    match judge(&events, bot.as_str(), user.as_str()) {
        Ok(()) => Privacy::Private,
        Err(why) => Privacy::NotPrivate(why),
    }
}

/// The state of `room_id` as the server has it now.
async fn state_now(client: &Client, room_id: &RoomId) -> matrix_sdk::HttpResult<Vec<Value>> {
    let request = get_state_events::v3::Request::new(room_id.to_owned());
    Ok(client
        .send(request)
        .await?
        .room_state
        .iter()
        .filter_map(|e| e.deserialize_as::<Value>().ok())
        .collect())
}

/// Why a room is not closed ([`closed_room`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    /// Anyone may join, or its join rule is none the bot knows.
    JoinRule,
    /// Not end-to-end encrypted.
    Unencrypted,
    /// Anyone may read its history, or the setting is none the bot knows.
    History,
    /// The server did not say.
    Unknown,
}

impl std::fmt::Display for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Open::JoinRule => "its join rule may let anyone in",
            Open::Unencrypted => "it is not encrypted",
            Open::History => "its history may be readable by anyone",
            Open::Unknown => "the server did not say who may read it",
        })
    }
}

/// Whether what a bot says in a group room stays with the people let into it, for something
/// only they may have (a share link: `mxbot_common::share`): the room is closed as
/// [`judge_closed_state`] says, asked of the server now. Fails closed.
pub async fn closed_room(client: &Client, room_id: &RoomId) -> Result<(), Open> {
    match state_now(client, room_id).await {
        Ok(events) => judge_closed_state(&events),
        Err(_) => Err(Open::Unknown),
    }
}

/// The one definition of a closed room, for the room state `events` (as served by `/state`):
/// people come in by invitation, by asking or as members of a room that is named (`invite`,
/// `knock`, `restricted`, `knock_restricted`), it is encrypted with Megolm, and its history is
/// not `world_readable` (no `m.room.history_visibility` event means `shared`). Unlike in
/// [`judge_state`], a state without a join rule is no closed room: a group room has one.
pub fn judge_closed_state(events: &[Value]) -> Result<(), Open> {
    let content = |kind: &str| {
        events
            .iter()
            .find(|e| e["type"] == *kind && e["state_key"] == "")
            .map(|e| &e["content"])
    };
    let rule = content("m.room.join_rules").and_then(|c| c["join_rule"].as_str());
    if !matches!(
        rule,
        Some("invite" | "knock" | "restricted" | "knock_restricted")
    ) {
        return Err(Open::JoinRule);
    }
    if !content("m.room.encryption").is_some_and(|c| c["algorithm"] == MEGOLM) {
        return Err(Open::Unencrypted);
    }
    let history = content("m.room.history_visibility").map(|c| c["history_visibility"].as_str());
    if !matches!(history, None | Some(Some("shared" | "invited" | "joined"))) {
        return Err(Open::History);
    }
    Ok(())
}

/// How long a bot waits before it asks again about a chat the server could not say anything
/// about ([`Privacy::Unknown`]): for [`crate::dispatch::Outcome::RetryIn`].
pub const ASK_AGAIN: Duration = Duration::from_secs(30);

/// How long a verdict "private" is held before the server is asked again, even while the
/// synced state says nothing against it (a sync that is stuck brings no news).
pub const CONFIRMED_FOR: Duration = Duration::from_secs(10 * 60);

/// The bot's verdict on its private chats ([`judge_state`]), cheap to clone: one per bot
/// ([`crate::Bot::privacy`]), shared by the admin console and the bot's own private chats.
///
/// A chat is private when the server said so ([`private_dm_state`]) within
/// [`CONFIRMED_FOR`] and the bot's store, as the sync has brought the room's state since,
/// says nothing against it: nobody but the bot and the user joined, invited or knocking, the
/// user not gone, the join rule still `invite`, the encryption unchanged. The store is read
/// at every verdict, so a third person joining or invited, or a new join rule, counts from
/// the sync that brings it on, before any event of that sync is handled; a task per chat
/// follows the same state (`Room::subscribe_to_state_events`) and drops the verdict when it
/// changes. Only "private" is held; "not private" and "could not ask" are asked again at
/// the next verdict.
///
/// Held in memory only, per chat: its room ID, the user's ID, until when. Nothing on disk.
#[derive(Clone)]
pub struct Verdicts(Arc<VerdictsInner>);

struct VerdictsInner {
    held: Mutex<HashMap<OwnedRoomId, Held>>,
    hold_for: Duration,
    next: AtomicU64,
}

struct Held {
    user: OwnedUserId,
    until: Instant,
    generation: u64,
    watch: tokio::task::AbortHandle,
}

impl Default for Verdicts {
    fn default() -> Self {
        Self::holding_for(CONFIRMED_FOR)
    }
}

impl Verdicts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Verdicts held for `hold_for` instead of [`CONFIRMED_FOR`].
    pub fn holding_for(hold_for: Duration) -> Self {
        Self(Arc::new(VerdictsInner {
            held: Mutex::default(),
            hold_for,
            next: AtomicU64::new(0),
        }))
    }

    /// Whether `room` is a private chat of the bot and `user` now.
    pub async fn of(&self, room: &Room, user: &UserId) -> Privacy {
        let client = room.client();
        let Some(bot) = client.user_id().map(ToOwned::to_owned) else {
            return Privacy::Unknown;
        };
        let room_id = room.room_id();
        match against(room, &bot, user).await {
            Ok(None) => {}
            Ok(Some(why)) => {
                self.forget(room_id);
                return Privacy::NotPrivate(why);
            }
            Err(error) => {
                tracing::warn!(%room_id, %error, "Could not read a chat's state from the store");
                self.forget(room_id);
                return Privacy::Unknown;
            }
        }
        if self.holds(room_id, user) {
            return Privacy::Private;
        }
        let privacy = match private_dm_state(&client, room_id, user).await {
            // what the sync brought while the server was asked counts too
            Privacy::Private => match against(room, &bot, user).await {
                Ok(None) => Privacy::Private,
                Ok(Some(why)) => Privacy::NotPrivate(why),
                Err(_) => Privacy::Unknown,
            },
            other => other,
        };
        if privacy.is_private() {
            self.hold(room, user);
        } else {
            self.forget(room_id);
        }
        privacy
    }

    /// [`Verdicts::of`] is [`Privacy::Private`].
    pub async fn is_private(&self, room: &Room, user: &UserId) -> bool {
        self.of(room, user).await.is_private()
    }

    /// Drop what is held about `room`: the next verdict asks the server.
    pub fn forget(&self, room: &RoomId) {
        if let Some(held) = self.lock().remove(room) {
            held.watch.abort();
        }
    }

    /// How many chats are held as private now.
    pub fn held(&self) -> usize {
        self.lock().len()
    }

    fn holds(&self, room: &RoomId, user: &UserId) -> bool {
        let mut held = self.lock();
        match held.get(room) {
            Some(h) if h.user == user && Instant::now() < h.until => true,
            Some(_) => {
                if let Some(h) = held.remove(room) {
                    h.watch.abort();
                }
                false
            }
            None => false,
        }
    }

    fn hold(&self, room: &Room, user: &UserId) {
        let generation = self.0.next.fetch_add(1, Ordering::Relaxed);
        let watch = tokio::spawn(watch(
            Arc::downgrade(&self.0),
            room.clone(),
            user.to_owned(),
            generation,
            self.0.hold_for,
        ))
        .abort_handle();
        let held = Held {
            user: user.to_owned(),
            until: Instant::now() + self.0.hold_for,
            generation,
            watch,
        };
        if let Some(old) = self.lock().insert(room.room_id().to_owned(), held) {
            old.watch.abort();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<OwnedRoomId, Held>> {
        self.0.held.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Follow `room`'s members, join rule and encryption as the sync brings them; drop the verdict
/// held under `generation` as soon as the store says something against it, or when it runs
/// out.
async fn watch(
    verdicts: Weak<VerdictsInner>,
    room: Room,
    user: OwnedUserId,
    generation: u64,
    hold_for: Duration,
) {
    use futures_util::StreamExt;
    let Some(bot) = room.client().user_id().map(ToOwned::to_owned) else {
        return;
    };
    let mut changes = futures_util::stream::select_all([
        room.subscribe_to_state_events(StateEventType::RoomMember)
            .boxed(),
        room.subscribe_to_state_events(StateEventType::RoomJoinRules)
            .boxed(),
        room.subscribe_to_state_events(StateEventType::RoomEncryption)
            .boxed(),
    ]);
    let end = tokio::time::sleep(hold_for);
    tokio::pin!(end);
    loop {
        tokio::select! {
            () = &mut end => break,
            change = changes.next() => {
                if change.is_none() || !matches!(against(&room, &bot, &user).await, Ok(None)) {
                    break;
                }
            }
        }
    }
    let Some(inner) = verdicts.upgrade() else {
        return;
    };
    let mut held = inner.held.lock().unwrap_or_else(|e| e.into_inner());
    if held
        .get(room.room_id())
        .is_some_and(|h| h.generation == generation)
    {
        held.remove(room.room_id());
    }
}

/// What the bot's store says against `room` being a private chat of `bot` and `user`: the
/// room's state as the sync brought it. `None`: nothing (whatever it does not know, the
/// server was asked about). `Err`: the store could not be read.
async fn against(room: &Room, bot: &UserId, user: &UserId) -> matrix_sdk::Result<Option<Why>> {
    if room.state() != RoomState::Joined
        || room.joined_members_count() > 2
        || room.invited_members_count() > 0
    {
        return Ok(Some(Why::Others));
    }
    let active = room
        .members_no_sync(RoomMemberships::JOIN | RoomMemberships::INVITE | RoomMemberships::KNOCK)
        .await?;
    if active
        .iter()
        .any(|m| m.user_id() != bot && m.user_id() != user)
    {
        return Ok(Some(Why::Others));
    }
    if let Some(member) = room.get_member_no_sync(user).await? {
        if *member.membership() != MembershipState::Join {
            return Ok(Some(Why::NotJoined));
        }
    }
    if room
        .join_rule()
        .is_some_and(|rule| !matches!(rule, JoinRule::Invite))
    {
        return Ok(Some(Why::JoinRule));
    }
    if let Some(raw) = room
        .get_state_event_static::<RoomEncryptionEventContent>()
        .await?
    {
        use matrix_sdk::deserialized_responses::RawSyncOrStrippedState;
        let event: Option<Value> = match raw {
            RawSyncOrStrippedState::Sync(raw) => raw.deserialize_as().ok(),
            RawSyncOrStrippedState::Stripped(raw) => raw.deserialize_as().ok(),
        };
        if event.is_some_and(|e| e["content"]["algorithm"] != MEGOLM) {
            return Ok(Some(Why::Unencrypted));
        }
    }
    Ok(None)
}

/// No answer a client can act on: a network error, or a status the server may get over
/// ([`crate::send::classify_error`]).
fn no_answer(error: &matrix_sdk::HttpError) -> bool {
    match error.as_client_api_error() {
        None => true,
        Some(api_error) => crate::send::is_transient_status(api_error.status_code.as_u16()),
    }
}

/// [`is_private_state`] for `room_id`, from the server's current state.
/// `false` on any error (fail closed: for deciding what to answer there).
pub async fn is_private_dm(client: &Client, room_id: &RoomId, user: &UserId) -> bool {
    private_dm_state(client, room_id, user).await == Privacy::Private
}

/// Who writes to a bot in a room, for what only members of the operator's rooms may do and only in
/// a private chat ([`crate::Bot::standing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Someone of `[security] dm_rooms`, in their private chat with the bot.
    Member,
    /// A private chat with someone who is in none of these rooms (any more).
    Stranger,
    /// No private chat: a group, however few are in it.
    NotPrivate,
    /// The server did not say: ask again later, allow nothing until then.
    Unknown,
}

/// Whether `room` is the bot's direct chat with `user` and nobody else, by the bot's own
/// `m.direct`: what tells a private chat from a group of two. It says nothing about who is in the
/// room ([`Verdicts`]) and nothing about what they may do. `None`: the server did not say.
pub(crate) async fn is_direct_with(room: &Room, user: &UserId) -> Option<bool> {
    let targets = room.direct_targets();
    if !targets.is_empty() {
        return Some(targets.len() == 1 && targets.iter().all(|t| t.as_user_id() == Some(user)));
    }
    if room.active_members_count() > 2 {
        return Some(false);
    }
    // the first message can come before the sync that brings what the join wrote there
    let direct = room
        .client()
        .account()
        .fetch_account_data_static::<DirectEventContent>()
        .await;
    match direct {
        Ok(None) => Some(false),
        Ok(Some(direct)) => {
            let direct = direct.deserialize().ok()?;
            let mut with = direct
                .iter()
                .filter(|(_, rooms)| rooms.iter().any(|r| r == room.room_id()))
                .map(|(with, _)| with.as_user_id());
            Some(with.next() == Some(Some(user)) && with.next().is_none())
        }
        Err(error) => {
            tracing::warn!(room_id = %room.room_id(), %error, "Could not read the bot's m.direct");
            None
        }
    }
}

/// What the server says about someone's membership in a room right now ([`membership_now`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Membership {
    Joined,
    /// The server answered: not joined (or it refused to show the membership).
    NotJoined,
    /// No answer it could not get over (none at all, 429, a 5xx of an overload): ask again later.
    Unknown,
}

/// Whether `user` is joined to `room_id` right now, asked of the server, telling "no" apart
/// from "the server did not answer" as [`private_dm_state`] does.
pub async fn membership_now(client: &Client, room_id: &RoomId, user: &UserId) -> Membership {
    match is_joined_now(client, room_id, user).await {
        Ok(true) => Membership::Joined,
        Ok(false) => Membership::NotJoined,
        Err(error) => match error.downcast_ref::<matrix_sdk::HttpError>() {
            Some(error) if !no_answer(error) => Membership::NotJoined,
            _ => Membership::Unknown,
        },
    }
}

/// Whether `user` is joined to `room_id` right now, asked of the server
/// (the bot must be in the room to see it). `Ok(false)` when they have no
/// membership there at all; an error for anything the server wouldn't
/// answer: callers treat that as "no", or tell it apart ([`membership_now`]).
pub async fn is_joined_now(client: &Client, room_id: &RoomId, user: &UserId) -> Result<bool> {
    let request = get_state_event_for_key::v3::Request::new(
        room_id.to_owned(),
        StateEventType::RoomMember,
        user.as_str().to_owned(),
    );
    match client.send(request).await {
        Ok(response) => {
            let content: Value = serde_json::from_str(response.event_or_content.get())
                .context("Reading a membership event")?;
            Ok(content["membership"] == "join")
        }
        Err(error)
            if error
                .as_client_api_error()
                .is_some_and(|e| e.status_code.as_u16() == 404) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("Asking the server for a membership"),
    }
}

#[cfg(test)]
mod standing_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::user_id;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn member(id: &str, membership: &str) -> Value {
        json!({"type":"m.room.member", "state_key":id, "content":{"membership":membership}})
    }

    #[test]
    fn a_closed_room_is_by_invitation_encrypted_and_its_history_for_members() {
        let closed = crate::testing::closed_state();
        assert_eq!(judge_closed_state(&closed), Ok(()));
        // the event of `at` with another content, or none
        let with = |at: usize, content: Option<Value>| {
            let mut events = closed.clone();
            match content {
                Some(content) => events[at]["content"] = content,
                None => drop(events.remove(at)),
            }
            judge_closed_state(&events)
        };
        for rule in ["invite", "knock", "restricted", "knock_restricted"] {
            assert_eq!(with(0, Some(json!({"join_rule": rule}))), Ok(()), "{rule}");
        }
        for rule in [
            Some(json!({"join_rule": "public"})),
            Some(json!({"join_rule": "org.example.open"})),
            Some(json!({})),
            None,
        ] {
            assert_eq!(with(0, rule), Err(Open::JoinRule));
        }
        for encryption in [Some(json!({})), Some(json!({"algorithm": "none"})), None] {
            assert_eq!(with(1, encryption), Err(Open::Unencrypted));
        }
        for history in ["shared", "invited", "joined"] {
            let content = json!({"history_visibility": history});
            assert_eq!(with(2, Some(content)), Ok(()), "{history}");
        }
        assert_eq!(with(2, None), Ok(()));
        for history in ["world_readable", "org.example.all"] {
            let content = json!({"history_visibility": history});
            assert_eq!(with(2, Some(content)), Err(Open::History), "{history}");
        }
        // a state event with a key is not the room's
        let mut events = closed.clone();
        events[1]["state_key"] = json!("a");
        assert_eq!(judge_closed_state(&events), Err(Open::Unencrypted));
    }

    #[test]
    fn only_two_joined_members_and_encryption_are_private() {
        let mut events = vec![
            member("@bot:x", "join"),
            member("@a:x", "join"),
            json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}),
        ];
        assert!(is_private_state(&events, "@bot:x", "@a:x"));
        assert!(!is_private_state(&events, "@bot:x", "@other:x"));
        assert!(!is_private_state(&events, "@bot:x", "@bot:x"));
        for membership in ["invite", "join", "knock"] {
            events.push(member("@third:x", membership));
            assert!(!is_private_state(&events, "@bot:x", "@a:x"));
            events.pop();
        }
        // Someone who left doesn't count.
        events.push(member("@third:x", "leave"));
        assert!(is_private_state(&events, "@bot:x", "@a:x"));
        events.pop();
        // The user only invited, not joined yet.
        events[1] = member("@a:x", "invite");
        assert!(!is_private_state(&events, "@bot:x", "@a:x"));
        events[1] = member("@a:x", "join");
        // No encryption.
        events.pop();
        assert!(!is_private_state(&events, "@bot:x", "@a:x"));
    }

    fn join_rule(rule: &str) -> Value {
        json!({"type":"m.room.join_rules", "state_key":"", "content":{"join_rule":rule}})
    }

    #[test]
    fn a_chat_anyone_may_come_into_without_an_invite_is_not_private() {
        let events = |rule: Option<&str>| {
            let mut events = vec![
                member("@bot:x", "join"),
                member("@a:x", "join"),
                json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}),
            ];
            events.extend(rule.map(join_rule));
            events
        };
        // no join rule is `invite` (the server's auth rules say so)
        assert!(is_private_state(&events(None), "@bot:x", "@a:x"));
        assert!(is_private_state(&events(Some("invite")), "@bot:x", "@a:x"));
        for rule in [
            "public",
            "knock",
            "restricted",
            "knock_restricted",
            "private",
            "x",
        ] {
            assert!(
                !is_private_state(&events(Some(rule)), "@bot:x", "@a:x"),
                "{rule}"
            );
        }
    }

    #[test]
    fn why_a_chat_is_not_private() {
        let enc =
            json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}});
        let two = vec![member("@bot:x", "join"), member("@a:x", "join")];
        assert_eq!(judge_state(&two, "@bot:x", "@a:x"), Err(Why::Unencrypted));
        let mut chat = two.clone();
        chat.push(enc.clone());
        assert_eq!(judge_state(&chat, "@bot:x", "@a:x"), Ok(()));
        chat.push(join_rule("public"));
        assert_eq!(judge_state(&chat, "@bot:x", "@a:x"), Err(Why::JoinRule));
        // someone else outweighs the rest
        let mut crowded = vec![member("@third:x", "invite"), member("@bot:x", "join")];
        crowded.push(member("@a:x", "invite"));
        assert_eq!(judge_state(&crowded, "@bot:x", "@a:x"), Err(Why::Others));
        let invited = vec![
            member("@bot:x", "join"),
            member("@a:x", "invite"),
            enc.clone(),
        ];
        assert_eq!(judge_state(&invited, "@bot:x", "@a:x"), Err(Why::NotJoined));
        let without_bot = vec![member("@bot:x", "leave"), member("@a:x", "join"), enc];
        assert_eq!(
            judge_state(&without_bot, "@bot:x", "@a:x"),
            Err(Why::Others)
        );
    }

    fn capability(available: &[(&str, RoomVersionStability)]) -> RoomVersionsCapability {
        RoomVersionsCapability::new(
            RoomVersionId::V10,
            available
                .iter()
                .map(|(v, s)| (RoomVersionId::try_from(*v).unwrap(), s.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    #[test]
    fn room_version_is_the_first_preferred_stable_one_never_a_numeric_max() {
        use RoomVersionStability::*;
        let preferred = [RoomVersionId::V12, RoomVersionId::V11];
        let cap = capability(&[("10", Stable), ("11", Stable), ("12", Stable)]);
        assert_eq!(
            choose_room_version(&cap, &preferred),
            Some(RoomVersionId::V12)
        );
        // 12 only unstable: the next preferred one.
        let cap = capability(&[("10", Stable), ("11", Stable), ("12", Unstable)]);
        assert_eq!(
            choose_room_version(&cap, &preferred),
            Some(RoomVersionId::V11)
        );
        // A "bigger" unknown version is never picked by itself.
        let cap = capability(&[("10", Stable), ("99", Stable)]);
        assert_eq!(choose_room_version(&cap, &preferred), None);
    }

    #[test]
    fn the_private_dm_is_encrypted_direct_and_only_the_bot_rules_it() {
        let request = private_dm_request(user_id!("@a:x"), Some(RoomVersionId::V12));
        assert_eq!(request.invite, [user_id!("@a:x").to_owned()]);
        assert!(request.is_direct);
        assert_eq!(request.room_version, Some(RoomVersionId::V12));
        assert_eq!(
            request.preset,
            Some(create_room::v3::RoomPreset::PrivateChat)
        );
        let state: Vec<Value> = request
            .initial_state
            .iter()
            .map(|e| e.deserialize_as::<Value>().unwrap())
            .collect();
        assert!(state.iter().any(|e| e["type"] == "m.room.encryption"
            && e["content"]["algorithm"] == "m.megolm.v1.aes-sha2"));
        let levels: Value = request
            .power_level_content_override
            .unwrap()
            .deserialize_as()
            .unwrap();
        assert_eq!(levels["invite"], 100);
        assert_eq!(levels["state_default"], 100);
        assert_eq!(levels["users_default"], 0);
        assert!(levels.get("users").is_none());
    }

    // ── Creating the room against a mock homeserver ──────────────────────────

    use crate::testing::{
        matrix_error,
        wiremock::{
            matchers::{method, path_regex},
            Mock, ResponseTemplate,
        },
        MatrixMockServer,
    };

    async fn create_with(answers: Vec<ResponseTemplate>) -> (matrix_sdk::Result<Room>, usize) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let last = answers.len() - 1;
        for (i, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("POST"))
                .and(path_regex(r"/createRoom$"))
                .respond_with(answer);
            let mock = if i < last {
                mock.up_to_n_times(1)
            } else {
                mock
            };
            mock.mount(server.server()).await;
        }
        let result = create_room_rate_limited(
            &client,
            || private_dm_request(user_id!("@a:example.org"), None),
            Duration::from_millis(10),
        )
        .await;
        let requests = server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/createRoom"))
            .count();
        (result, requests)
    }

    fn created() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"room_id": "!new:example.org"}))
    }

    #[tokio::test]
    async fn a_rate_limited_room_creation_is_asked_again() {
        let limited = ResponseTemplate::new(429).set_body_json(json!({
            "errcode": "M_LIMIT_EXCEEDED", "error": "Too many requests", "retry_after_ms": 20,
        }));
        let (result, requests) = create_with(vec![limited, created()]).await;
        assert_eq!(result.unwrap().room_id(), "!new:example.org");
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn a_room_creation_that_may_have_worked_is_not_repeated() {
        for answer in [ResponseTemplate::new(502), matrix_error(500, "M_UNKNOWN")] {
            let (result, requests) = create_with(vec![answer, created()]).await;
            assert!(result.is_err());
            assert_eq!(requests, 1, "no second room");
        }
    }

    // ── The verdict a bot holds ──────────────────────────────────────────────

    use matrix_sdk::ruma::{
        event_id,
        events::room::{join_rules::JoinRule, member::MembershipState},
        room_id, OwnedUserId,
    };
    use matrix_sdk_test::{event_factory::EventFactory, JoinedRoomBuilder};

    const USER: &str = "@resident:example.org";
    const THIRD: &str = "@third:example.org";

    fn chat_state(bot: &str) -> Value {
        json!([
            {"type": "m.room.member", "state_key": bot, "sender": bot,
             "content": {"membership": "join"}, "event_id": "$m1", "origin_server_ts": 0},
            {"type": "m.room.member", "state_key": USER, "sender": USER,
             "content": {"membership": "join"}, "event_id": "$m2", "origin_server_ts": 0},
            {"type": "m.room.join_rules", "state_key": "", "sender": bot,
             "content": {"join_rule": "invite"}, "event_id": "$j", "origin_server_ts": 0},
            {"type": "m.room.encryption", "state_key": "", "sender": bot,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$e",
             "origin_server_ts": 0},
        ])
    }

    /// A private chat of the bot and [`USER`], as the store knows it from a sync and as the
    /// server's `/state` says it is: answered with `state` (a mock that stays, so it says
    /// "private" also after the sync has brought something else).
    async fn private_chat(state: ResponseTemplate) -> (MatrixMockServer, Client, Room) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let room_id = room_id!("!chat:example.org");
        let bot = client.user_id().unwrap().to_owned();
        let user = OwnedUserId::try_from(USER).unwrap();
        let f = EventFactory::new().room(room_id);
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                builder.add_joined_room(
                    JoinedRoomBuilder::new(room_id)
                        .add_state_event(f.member(&bot).into_raw_sync_state())
                        .add_state_event(f.member(&user).into_raw_sync_state())
                        .add_state_event(
                            f.room_join_rules(JoinRule::Invite)
                                .sender(&bot)
                                .into_raw_sync_state(),
                        )
                        .add_state_event(f.room_encryption().sender(&bot).into_raw_sync_state())
                        .set_joined_members_count(2),
                );
            })
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(state)
            .mount(server.server())
            .await;
        let room = client.get_room(room_id).unwrap();
        (server, client, room)
    }

    async fn state_requests(server: &MatrixMockServer) -> usize {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/state"))
            .count()
    }

    /// One sync of `client` that brings `event` into the chat's timeline.
    async fn sync_event(
        server: &MatrixMockServer,
        client: &Client,
        event: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent>,
    ) {
        server
            .mock_sync()
            .ok_and_run(client, |builder| {
                builder.add_joined_room(
                    JoinedRoomBuilder::new(room_id!("!chat:example.org")).add_timeline_event(event),
                );
            })
            .await;
    }

    fn user() -> OwnedUserId {
        OwnedUserId::try_from(USER).unwrap()
    }

    fn third() -> OwnedUserId {
        OwnedUserId::try_from(THIRD).unwrap()
    }

    #[tokio::test]
    async fn a_private_chat_is_asked_of_the_server_once_and_then_held() {
        let (server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        assert_eq!(client.user_id().unwrap(), "@example:localhost");
        let verdicts = Verdicts::new();
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::Private);
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::Private);
        assert_eq!(state_requests(&server).await, 1);
        assert_eq!(verdicts.held(), 1);
        // someone else in that room: not their private chat, asked again
        assert_eq!(
            verdicts.of(&room, &third()).await,
            Privacy::NotPrivate(Why::Others)
        );
    }

    #[tokio::test]
    async fn a_chat_the_server_cannot_say_anything_about_is_asked_again() {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let room_id = room_id!("!chat:example.org");
        server.sync_joined_room(&client, room_id).await;
        let room = client.get_room(room_id).unwrap();
        Mock::given(method("GET"))
            .and(path_regex(r"/state$"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .mount(server.server())
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/state$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
            )
            .mount(server.server())
            .await;
        let verdicts = Verdicts::new();
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::Unknown);
        assert_eq!(verdicts.held(), 0);
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::Private);
    }

    /// The verdict is right from the sync that brings a change on (the next event of the
    /// room is handled after it), though the server's `/state` mock still says "private".
    async fn after(
        change: impl FnOnce(
            &EventFactory,
            &OwnedUserId,
        ) -> matrix_sdk::ruma::serde::Raw<
            matrix_sdk::ruma::events::AnySyncTimelineEvent,
        >,
        why: Why,
    ) {
        let (server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        let bot = client.user_id().unwrap().to_owned();
        let verdicts = Verdicts::new();
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::Private);
        let f = EventFactory::new().room(room.room_id());
        sync_event(&server, &client, change(&f, &bot)).await;
        assert_eq!(verdicts.of(&room, &user()).await, Privacy::NotPrivate(why));
        assert_eq!(verdicts.held(), 0);
        assert_eq!(
            state_requests(&server).await,
            1,
            "the store said so; the server was not asked"
        );
    }

    #[tokio::test]
    async fn a_third_person_joining_ends_the_verdict_at_once() {
        after(|f, _| f.member(third()).into_raw_sync(), Why::Others).await;
    }

    #[tokio::test]
    async fn a_third_person_invited_ends_the_verdict_at_once() {
        after(
            |f, _| f.member(user()).invited(third()).into_raw_sync(),
            Why::Others,
        )
        .await;
    }

    #[tokio::test]
    async fn a_third_person_knocking_ends_the_verdict_at_once() {
        after(
            |f, _| {
                f.member(third())
                    .membership(MembershipState::Knock)
                    .into_raw_sync()
            },
            Why::Others,
        )
        .await;
    }

    #[tokio::test]
    async fn a_new_join_rule_ends_the_verdict_at_once() {
        after(
            |f, _| {
                f.room_join_rules(JoinRule::Public)
                    .sender(user())
                    .into_raw_sync()
            },
            Why::JoinRule,
        )
        .await;
    }

    #[tokio::test]
    async fn the_user_leaving_ends_the_verdict_at_once() {
        after(
            |f, _| {
                f.member(user())
                    .membership(MembershipState::Leave)
                    .into_raw_sync()
            },
            Why::NotJoined,
        )
        .await;
    }

    #[tokio::test]
    async fn the_state_the_sync_brings_drops_the_held_verdict_by_itself() {
        let (server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        let verdicts = Verdicts::new();
        assert!(verdicts.is_private(&room, &user()).await);
        assert_eq!(verdicts.held(), 1);
        // a server that sends the state after the timeline (MSC4222, which the SDK asks for)
        let f = EventFactory::new().room(room.room_id());
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                builder.add_joined_room(
                    JoinedRoomBuilder::new(room.room_id())
                        .use_state_after()
                        .add_timeline_event(f.member(third()).event_id(event_id!("$third")))
                        .add_state_event(
                            f.member(third())
                                .event_id(event_id!("$third"))
                                .into_raw_sync_state(),
                        ),
                );
            })
            .await;
        // nobody asks: the task that follows the room's state drops it
        for _ in 0..100 {
            if verdicts.held() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(verdicts.held(), 0);
    }

    #[tokio::test]
    async fn a_held_verdict_runs_out_and_the_server_is_asked_again() {
        let (server, _client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        let verdicts = Verdicts::holding_for(Duration::from_millis(200));
        assert!(verdicts.is_private(&room, &user()).await);
        assert!(verdicts.is_private(&room, &user()).await);
        assert_eq!(state_requests(&server).await, 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(verdicts.held(), 0, "its task let it go");
        assert!(verdicts.is_private(&room, &user()).await);
        assert_eq!(state_requests(&server).await, 2);
    }

    // ── The register ────────────────────────────────────────────────────────

    use crate::dispatch::Member;

    /// A book in memory: user → (room, joined), and whether `joined` greets.
    #[derive(Clone, Default)]
    struct Memory {
        chats: Arc<Mutex<HashMap<OwnedUserId, Kept>>>,
        /// Greets only at the first join (`false`: at every join, a bot that keeps no flag).
        greets_once: bool,
    }

    impl Memory {
        fn with(user: &str, room: &str, joined: Option<bool>) -> Self {
            let book = Self::default();
            book.chats.lock().unwrap().insert(
                OwnedUserId::try_from(user).unwrap(),
                Kept {
                    room: OwnedRoomId::try_from(room).unwrap(),
                    joined,
                },
            );
            book
        }
        fn kept(&self, user: &str) -> Option<Kept> {
            self.chats
                .lock()
                .unwrap()
                .get(&OwnedUserId::try_from(user).unwrap())
                .cloned()
        }
    }

    impl Book for Memory {
        async fn chat_of(&self, user: &UserId) -> Result<Option<Kept>> {
            Ok(self.chats.lock().unwrap().get(user).cloned())
        }
        async fn owner_of(&self, room: &RoomId) -> Result<Option<OwnedUserId>> {
            Ok(self
                .chats
                .lock()
                .unwrap()
                .iter()
                .find(|(_, k)| k.room == room)
                .map(|(u, _)| u.clone()))
        }
        async fn keep(&self, user: &UserId, room: &RoomId) -> Result<()> {
            self.chats.lock().unwrap().insert(
                user.to_owned(),
                Kept {
                    room: room.to_owned(),
                    joined: Some(false),
                },
            );
            Ok(())
        }
        async fn joined(&self, user: &UserId, _room: &RoomId) -> Result<bool> {
            let mut chats = self.chats.lock().unwrap();
            let kept = chats.get_mut(user).unwrap();
            let greet = !self.greets_once || kept.joined != Some(true);
            kept.joined = Some(true);
            Ok(greet)
        }
    }

    async fn requests(server: &MatrixMockServer, verb: &str, end: &str) -> usize {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == verb && r.url.path().ends_with(end))
            .count()
    }

    async fn answers_create_and_invite(server: &MatrixMockServer) {
        Mock::given(method("POST"))
            .and(path_regex(r"/createRoom$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"room_id": "!new:example.org"})),
            )
            .mount(server.server())
            .await;
        Mock::given(method("POST"))
            .and(path_regex(r"/invite$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(server.server())
            .await;
    }

    fn chats(client: &Client, book: Memory) -> Chats<Memory> {
        Chats::new(client.clone(), Verdicts::new(), book)
    }

    #[tokio::test]
    async fn opening_a_chat_that_is_private_writes_there_and_opens_no_other() {
        let (server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        answers_create_and_invite(&server).await;
        for joined in [Some(true), None] {
            let chats = chats(&client, Memory::with(USER, room.room_id().as_str(), joined));
            assert!(matches!(
                chats.open(&user()).await.unwrap(),
                Opened::Existing(r) if r.room_id() == room.room_id()
            ));
        }
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);
        assert_eq!(requests(&server, "POST", "/invite").await, 0);
    }

    #[tokio::test]
    async fn while_the_server_cannot_say_nothing_is_opened() {
        let (server, client, room) = private_chat(ResponseTemplate::new(502)).await;
        answers_create_and_invite(&server).await;
        for joined in [Some(true), None] {
            let chats = chats(&client, Memory::with(USER, room.room_id().as_str(), joined));
            assert!(matches!(chats.open(&user()).await.unwrap(), Opened::Unsure));
            assert!(matches!(chats.find(&user()).await.unwrap(), Found::Unsure));
        }
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);
        assert_eq!(requests(&server, "POST", "/invite").await, 0);
    }

    #[tokio::test]
    async fn a_chat_they_have_not_joined_yet_is_theirs_again_by_invitation() {
        // the server: only the bot is in it so far
        let (server, client, room) =
            private_chat(ResponseTemplate::new(200).set_body_json(json!([
                {"type": "m.room.member", "state_key": "@example:localhost",
                 "sender": "@example:localhost", "content": {"membership": "join"},
                 "event_id": "$m1", "origin_server_ts": 0},
            ])))
            .await;
        answers_create_and_invite(&server).await;
        let book = Memory::with(USER, room.room_id().as_str(), Some(false));
        assert!(matches!(
            chats(&client, book.clone()).open(&user()).await.unwrap(),
            Opened::Reinvited(r) if r.room_id() == room.room_id()
        ));
        // a bot that does not keep whether they joined: the same
        let book = Memory::with(USER, room.room_id().as_str(), None);
        assert!(matches!(
            chats(&client, book).open(&user()).await.unwrap(),
            Opened::Reinvited(_)
        ));
        assert_eq!(requests(&server, "POST", "/invite").await, 2);
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);
    }

    #[tokio::test]
    async fn a_chat_that_is_not_private_any_more_gives_way_to_a_new_one() {
        let mut state = chat_state("@example:localhost");
        state.as_array_mut().unwrap().push(json!(
            {"type": "m.room.member", "state_key": THIRD, "sender": THIRD,
             "content": {"membership": "join"}, "event_id": "$m3", "origin_server_ts": 0}
        ));
        let (server, client, room) =
            private_chat(ResponseTemplate::new(200).set_body_json(state)).await;
        answers_create_and_invite(&server).await;
        let book = Memory::with(USER, room.room_id().as_str(), Some(true));
        let opened = chats(&client, book.clone()).open(&user()).await.unwrap();
        assert!(
            matches!(&opened, Opened::Created(r) if r.room_id() == "!new:example.org"),
            "{opened:?}"
        );
        assert_eq!(
            requests(&server, "POST", "/invite").await,
            0,
            "joined: not again"
        );
        assert_eq!(
            book.kept(USER),
            Some(Kept {
                room: OwnedRoomId::try_from("!new:example.org").unwrap(),
                joined: Some(false)
            })
        );
        // nobody kept: a new one
        let book = Memory::default();
        assert!(matches!(
            chats(&client, book.clone()).open(&user()).await.unwrap(),
            Opened::Created(_)
        ));
        assert!(book.kept(USER).is_some());
    }

    #[tokio::test]
    async fn a_direct_chat_they_opened_counts_when_the_bot_finds_them() {
        let (server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                builder.add_custom_global_account_data(json!({
                    "type": "m.direct", "content": {USER: [room.room_id()]},
                }));
            })
            .await;
        let plain = chats(&client, Memory::default());
        assert!(matches!(plain.find(&user()).await.unwrap(), Found::None));
        let finding = chats(&client, Memory::default()).finding_direct_chats();
        assert!(matches!(
            finding.find(&user()).await.unwrap(),
            Found::Private(r) if r.room_id() == room.room_id()
        ));
        // taken up as theirs
        let book = Memory::default();
        let adopting = chats(&client, book.clone());
        assert_eq!(
            adopting.adopt(&room, &user()).await.unwrap(),
            Privacy::Private
        );
        assert_eq!(
            book.kept(USER).map(|k| k.room),
            Some(room.room_id().to_owned())
        );
    }

    /// A bot that keeps no chats: their direct chat when it is private, nothing while the
    /// server cannot say, else a new one (and nothing it keeps or greets).
    #[tokio::test]
    async fn a_bot_that_keeps_no_chats_takes_their_direct_chat_or_opens_one() {
        let state = Arc::new(Mutex::new(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        ));
        let answer = state.clone();
        let (server, client, room) =
            private_chat(ResponseTemplate::new(200).set_body_json(json!([]))).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(move |_: &wiremock::Request| answer.lock().unwrap().clone())
            .with_priority(1)
            .mount(server.server())
            .await;
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                builder.add_custom_global_account_data(json!({
                    "type": "m.direct", "content": {USER: [room.room_id()]},
                }));
            })
            .await;
        answers_create_and_invite(&server).await;
        let chats = Chats::new(client.clone(), Verdicts::new(), NoBook).finding_direct_chats();
        assert!(matches!(
            chats.open(&user()).await.unwrap(),
            Opened::Existing(r) if r.room_id() == room.room_id()
        ));
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);

        *state.lock().unwrap() = ResponseTemplate::new(502);
        chats.privacy().forget(room.room_id());
        assert!(matches!(chats.open(&user()).await.unwrap(), Opened::Unsure));
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);

        // the server shows a third person in it: a new chat
        let mut crowded = chat_state("@example:localhost");
        crowded.as_array_mut().unwrap().push(json!(
            {"type": "m.room.member", "state_key": THIRD, "sender": THIRD,
             "content": {"membership": "join"}, "event_id": "$m3", "origin_server_ts": 0}
        ));
        *state.lock().unwrap() = ResponseTemplate::new(200).set_body_json(crowded);
        assert!(matches!(
            chats.open(&user()).await.unwrap(),
            Opened::Created(r) if r.room_id() == "!new:example.org"
        ));
        assert_eq!(requests(&server, "POST", "/invite").await, 0);
        assert_eq!(chats.owner(room.room_id()).await.unwrap(), None);
        assert_eq!(
            chats
                .joined(&room, &joining(user(), Some(MembershipState::Invite)))
                .await
                .unwrap(),
            Joined::Nothing
        );
    }

    /// The server's state of a chat the bot opened for `USER`, who has not joined yet.
    fn waiting_state(bot: &str) -> Value {
        let mut state = chat_state(bot);
        for e in state.as_array_mut().unwrap() {
            if e["state_key"] == USER {
                e["content"]["membership"] = "invite".into();
            }
        }
        state
    }

    #[test]
    fn a_chat_waits_for_them_when_it_is_private_once_they_join() {
        let bot = "@example:localhost";
        assert_eq!(
            judge_waiting_state(waiting_state(bot).as_array().unwrap(), bot, USER),
            Ok(())
        );
        // joined already: private, not waiting
        assert_eq!(
            judge_waiting_state(chat_state(bot).as_array().unwrap(), bot, USER),
            Err(Why::NotJoined)
        );
        let mut crowded = waiting_state(bot);
        crowded.as_array_mut().unwrap().push(json!(
            {"type": "m.room.member", "state_key": THIRD, "sender": bot,
             "content": {"membership": "invite"}, "event_id": "$m3", "origin_server_ts": 0}
        ));
        assert_eq!(
            judge_waiting_state(crowded.as_array().unwrap(), bot, USER),
            Err(Why::Others)
        );
        let unencrypted: Vec<Value> = waiting_state(bot)
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] != "m.room.encryption")
            .cloned()
            .collect();
        assert_eq!(
            judge_waiting_state(&unencrypted, bot, USER),
            Err(Why::Unencrypted)
        );
    }

    /// A bot that keeps no chats writes into the direct chat that waits for them (no second
    /// one); nothing while the server cannot say; a bot with a book invites them to its own
    /// chat or opens one, as before.
    #[tokio::test]
    async fn a_chat_that_waits_for_them_is_taken_by_a_bot_that_keeps_none() {
        let state = Arc::new(Mutex::new(
            ResponseTemplate::new(200).set_body_json(waiting_state("@example:localhost")),
        ));
        let answer = state.clone();
        let (server, client, room) =
            private_chat(ResponseTemplate::new(200).set_body_json(json!([]))).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(move |_: &wiremock::Request| answer.lock().unwrap().clone())
            .with_priority(1)
            .mount(server.server())
            .await;
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                builder.add_custom_global_account_data(json!({
                    "type": "m.direct", "content": {USER: [room.room_id()]},
                }));
            })
            .await;
        answers_create_and_invite(&server).await;
        let chats = Chats::new(client.clone(), Verdicts::new(), NoBook).finding_direct_chats();
        assert!(matches!(chats.find(&user()).await.unwrap(), Found::None));
        assert!(matches!(
            chats.open(&user()).await.unwrap(),
            Opened::Waiting(r) if r.room_id() == room.room_id()
        ));
        assert_eq!(requests(&server, "POST", "/createRoom").await, 0);
        assert_eq!(requests(&server, "POST", "/invite").await, 0);

        // a bot with a book: its own chat, never one it does not keep
        let book = Memory::default();
        assert!(matches!(
            chats_finding(&client, book.clone())
                .open(&user())
                .await
                .unwrap(),
            Opened::Created(_)
        ));
        assert_eq!(requests(&server, "POST", "/createRoom").await, 1);

        *state.lock().unwrap() = ResponseTemplate::new(502);
        assert!(matches!(chats.open(&user()).await.unwrap(), Opened::Unsure));
        assert_eq!(requests(&server, "POST", "/createRoom").await, 1);
    }

    fn chats_finding(client: &Client, book: Memory) -> Chats<Memory> {
        Chats::new(client.clone(), Verdicts::new(), book).finding_direct_chats()
    }

    fn joining(user: OwnedUserId, before: Option<MembershipState>) -> Member {
        Member {
            user,
            membership: MembershipState::Join,
            before,
            display_name: None,
        }
    }

    #[tokio::test]
    async fn the_person_joining_their_private_chat_is_greeted_as_the_book_says() {
        let (_server, client, room) = private_chat(
            ResponseTemplate::new(200).set_body_json(chat_state("@example:localhost")),
        )
        .await;
        let once = Memory {
            greets_once: true,
            ..Memory::with(USER, room.room_id().as_str(), Some(false))
        };
        let chats_once = chats(&client, once);
        let join = joining(user(), Some(MembershipState::Invite));
        assert_eq!(
            chats_once.joined(&room, &join).await.unwrap(),
            Joined::Greet
        );
        assert_eq!(
            chats_once.joined(&room, &join).await.unwrap(),
            Joined::Nothing
        );
        // every join, for a bot that keeps no flag; a profile change is no join
        let every = chats(&client, Memory::with(USER, room.room_id().as_str(), None));
        assert_eq!(every.joined(&room, &join).await.unwrap(), Joined::Greet);
        assert_eq!(every.joined(&room, &join).await.unwrap(), Joined::Greet);
        let profile = joining(user(), Some(MembershipState::Join));
        assert_eq!(
            every.joined(&room, &profile).await.unwrap(),
            Joined::Nothing
        );
        // someone else joining it, or a chat the bot does not keep
        let other = joining(third(), None);
        assert_eq!(every.joined(&room, &other).await.unwrap(), Joined::Nothing);
        let unkept = chats(&client, Memory::default());
        assert_eq!(unkept.joined(&room, &join).await.unwrap(), Joined::Nothing);
    }

    #[tokio::test]
    async fn a_join_the_server_cannot_say_anything_about_is_asked_again_not_greeted() {
        let (_server, client, room) = private_chat(ResponseTemplate::new(502)).await;
        let book = Memory {
            greets_once: true,
            ..Memory::with(USER, room.room_id().as_str(), Some(false))
        };
        let chats = chats(&client, book.clone());
        let join = joining(user(), Some(MembershipState::Invite));
        assert_eq!(chats.joined(&room, &join).await.unwrap(), Joined::Unsure);
        assert_eq!(book.kept(USER).unwrap().joined, Some(false), "not noted");
    }
}
