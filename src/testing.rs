//! A mock homeserver for tests (feature `testing`): a bot started against it as in production.
//!
//! [`Homeserver`] is matrix-sdk's [`MatrixMockServer`] with what [`crate::Bot::start`] and the
//! first sync ask of a server already answered: the server's versions, whose session the token
//! is (`whoami`), the device keys, the key backup, an empty sync. These answers have a low
//! priority, so a test overrides any of them by mounting its own on [`Homeserver::server`]
//! (the SDK's `mock_*` endpoints, or [`wiremock`] directly). The bot's account, device and token
//! are [`BOT_USER`], [`BOT_DEVICE`] and [`ACCESS_TOKEN`]; [`Homeserver::matrix_config`] is its
//! `[matrix]` table.
//!
//! The SDK's builders for sync responses and events are [`sdk_test`] (`JoinedRoomBuilder`,
//! `event_factory::EventFactory`, …).
//!
//! [`FakeChat`] is the outbound port ([`crate::send::Chat`]) without a homeserver, for a
//! bot's own tests: it keeps what was sent as the events a homeserver would store.
//!
//! For a bot's inbound pipeline ([`crate::dispatch`]): [`deliver`] hands events to the bot as
//! one sync response and waits until its handlers are through ([`Homeserver::deliver`] also
//! serves them at `/event` afterwards), [`deliver_after_gap`] does so
//! after a gap; [`events`] makes the events (the SDK's `EventFactory`, sent now), and
//! [`Homeserver::join`] / [`Homeserver::admin_dm`] put the bot into a room or an admin's direct
//! chat.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Mutex,
};

use matrix_sdk::{
    ruma::{
        events::{room::MediaSource, AnySyncTimelineEvent},
        serde::Raw,
        DeviceId, EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedMxcUri, OwnedRoomId,
        OwnedTransactionId, RoomId, UserId,
    },
    Client,
};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path_regex},
    Mock, ResponseTemplate,
};

pub use matrix_sdk::test_utils::mocks::MatrixMockServer;
pub use matrix_sdk_test as sdk_test;
pub use wiremock;

use crate::{
    config::{MatrixConfig, SecurityConfig},
    format::Message,
    pins::{PinOutcome, Pins},
    send::{Chat, Retry, SendKey},
    Bot,
};

/// The bot's account on the mock homeserver.
pub const BOT_USER: &str = "@bot:example.org";
/// The bot's device.
pub const BOT_DEVICE: &str = "BOTDEVICE";
/// The bot's access token.
pub const ACCESS_TOKEN: &str = "bot-access-token";

/// The priority of the default answers: below wiremock's default (5), so a test's own mock of
/// the same endpoint wins.
const DEFAULT_PRIORITY: u8 = 10;

/// A mock homeserver that a bot can start against (see the module docs).
pub struct Homeserver {
    server: MatrixMockServer,
    /// What [`Homeserver::accept_sends`] made of the bot's sends.
    made: Made,
    /// What [`Homeserver::deliver`] delivered, by event ID.
    delivered: Delivered,
}

impl Homeserver {
    /// A homeserver where the token is the bot's, for its device, and which holds no keys of
    /// that device yet.
    pub async fn new() -> Self {
        let homeserver = Self {
            server: MatrixMockServer::new().await,
            made: Made::default(),
            delivered: Delivered::default(),
        };
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/[^/]+/event/[^/]+$"))
            .and(homeserver.delivered.clone())
            .respond_with(homeserver.delivered.clone())
            .with_priority(DEFAULT_PRIORITY)
            .mount(homeserver.server.server())
            .await;
        homeserver
            .default_answer(
                "GET",
                r"^/_matrix/client/versions$",
                ResponseTemplate::new(200).set_body_json(json!({
                    "versions": ["v1.1", "v1.2", "v1.3", "v1.4", "v1.5", "v1.6", "v1.7", "v1.8",
                                 "v1.9", "v1.10", "v1.11"],
                })),
            )
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/account/whoami$",
                whoami(BOT_USER, Some(BOT_DEVICE)),
            )
            .await;
        homeserver
            .default_answer(
                "POST",
                r"/keys/upload$",
                ResponseTemplate::new(200).set_body_json(json!({
                    "one_time_key_counts": {"signed_curve25519": 50},
                })),
            )
            .await;
        homeserver
            .default_answer("POST", r"/keys/query$", KeysQuery(None))
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/room_keys/version$",
                ResponseTemplate::new(404).set_body_json(json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "No current backup version",
                })),
            )
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/sync$",
                ResponseTemplate::new(200).set_body_json(json!({"next_batch": "batch-0"})),
            )
            .await;
        homeserver
    }

    /// The SDK's mock server, for the test's own answers.
    pub fn server(&self) -> &MatrixMockServer {
        &self.server
    }

    /// The bot's `[matrix]` table for this server.
    pub fn matrix_config(&self) -> MatrixConfig {
        MatrixConfig {
            homeserver: self.server.uri(),
            user_id: BOT_USER.to_owned(),
            access_token: ACCESS_TOKEN.to_owned(),
            device_id: BOT_DEVICE.to_owned(),
            recovery_key: None,
            cleartext_mentions: true,
            cleartext_mentions_except: Vec::new(),
        }
    }

    /// Start the bot ([`crate::Bot::start`]) with its Matrix store in `store`.
    pub async fn start_bot(&self, store: &Path, security: &SecurityConfig) -> anyhow::Result<Bot> {
        Bot::builder("test-bot", "0.0.0")
            .store_path(store)
            .start(&self.matrix_config(), security)
            .await
    }

    /// From now on `whoami` says the token is `user`'s, for `device` (none: the server does
    /// not say).
    pub async fn whoami_answers(&self, user: &UserId, device: Option<&DeviceId>) {
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(whoami(user.as_str(), device.map(DeviceId::as_str)))
            .mount(self.server.server())
            .await;
    }

    /// From now on the server holds device keys for the bot's device, with this Ed25519 key
    /// (`/keys/query`).
    pub async fn holds_device_key(&self, ed25519: &str) {
        Mock::given(method("POST"))
            .and(path_regex(r"/keys/query$"))
            .respond_with(KeysQuery(Some(ed25519.to_owned())))
            .mount(self.server.server())
            .await;
    }

    /// The requests the server received whose path contains `part`, oldest first.
    pub async fn requests_to(&self, part: &str) -> Vec<wiremock::Request> {
        self.server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.url.path().contains(part))
            .collect()
    }

    async fn default_answer(
        &self,
        verb: &str,
        path: &str,
        response: impl wiremock::Respond + 'static,
    ) {
        Mock::given(method(verb))
            .and(path_regex(path))
            .respond_with(response)
            .with_priority(DEFAULT_PRIORITY)
            .mount(self.server.server())
            .await;
    }
}

impl Homeserver {
    /// The bot is in `room` from now on (one sync).
    pub async fn join(&self, bot: &Bot, room: &RoomId) {
        sync_with(&self.server, &bot.client, |builder| {
            builder.add_joined_room(sdk_test::JoinedRoomBuilder::new(room));
        })
        .await;
    }

    /// The bot is in `room`, its direct chat with `admin` (one sync: both joined, `m.direct`
    /// names the room).
    pub async fn admin_dm(&self, bot: &Bot, room: &RoomId, admin: &UserId) {
        let factory = sdk_test::event_factory::EventFactory::new().room(room);
        sync_with(&self.server, &bot.client, |builder| {
            builder
                .add_joined_room(
                    sdk_test::JoinedRoomBuilder::new(room)
                        .add_state_event(factory.member(&bot.user_id).into_raw_sync_state())
                        .add_state_event(factory.member(admin).into_raw_sync_state())
                        .set_joined_members_count(2),
                )
                .add_global_account_data(
                    factory.direct().add_user(admin.to_owned(), room.to_owned()),
                );
        })
        .await;
        // what the server says about it, as the sync did (the console asks:
        // `private::Verdicts`)
        let member = |who: &UserId| {
            json!({"type": "m.room.member", "state_key": who, "sender": who,
                   "content": {"membership": "join"}, "event_id": format!("$member-{who}"),
                   "origin_server_ts": 0})
        };
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(format!(
                "/_matrix/client/v3/rooms/{room}/state"
            )))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!([member(&bot.user_id), member(admin)])),
            )
            .with_priority(DEFAULT_PRIORITY)
            .mount(self.server.server())
            .await;
    }

    /// The bot's `m.direct` names `room` (one it is in) as its direct chat with `user` (one
    /// sync). What the server says about the room is the test's.
    pub async fn direct(&self, bot: &Bot, room: &RoomId, user: &UserId) {
        let factory = sdk_test::event_factory::EventFactory::new().room(room);
        sync_with(&self.server, &bot.client, |builder| {
            builder.add_global_account_data(
                factory.direct().add_user(user.to_owned(), room.to_owned()),
            );
        })
        .await;
    }

    /// What the server says about `room` from now on, ahead of other answers: its `/state` is
    /// the bot and `user` joined and the room encrypted (a private chat:
    /// [`crate::private::judge_state`]); while the switch it returns is set away, a 502 (the
    /// server cannot say).
    pub async fn private_state(&self, room: &RoomId, user: &UserId) -> Away {
        let away = Away::default();
        let switch = away.clone();
        let member = |who: &str| {
            json!({"type": "m.room.member", "state_key": who, "sender": who,
                   "content": {"membership": "join"}, "event_id": format!("$member-{who}"),
                   "origin_server_ts": 0})
        };
        let state = json!([
            member(BOT_USER),
            member(user.as_str()),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$encryption",
             "origin_server_ts": 0},
        ]);
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(format!(
                "/_matrix/client/v3/rooms/{room}/state"
            )))
            .respond_with(move |_: &wiremock::Request| {
                if switch.is_away() {
                    ResponseTemplate::new(502)
                } else {
                    ResponseTemplate::new(200).set_body_json(state.clone())
                }
            })
            .with_priority(1)
            .mount(self.server.server())
            .await;
        away
    }
}

/// One sync of `client` answered with what `build` puts in, ahead of every other answer, under
/// a sync token of its own (the SDK leaves a response alone whose token is the one it syncs
/// from).
///
/// The answer is mounted for one request, not scoped: wiremock 0.6.5 sorts its mocks by
/// priority in place on every request, so the guard of a scoped mock mounted after one of
/// another priority ([`Homeserver`]'s default answers) later switches off a different mock.
async fn sync_with(
    server: &MatrixMockServer,
    client: &Client,
    build: impl FnOnce(&mut sdk_test::SyncResponseBuilder),
) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut builder = sdk_test::SyncResponseBuilder::new();
    build(&mut builder);
    let mut response = builder.build_json_sync_response();
    // what the default `/keys/upload` answer said: without it the SDK takes a missing count for
    // none left and makes, signs and uploads 50 new one-time keys after every sync (about half
    // a second in a debug build)
    response["device_one_time_keys_count"] = json!({"signed_curve25519": 50});
    response["next_batch"] = format!(
        "mxbot-test-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
    .into();
    Mock::given(method("GET"))
        .and(path_regex(r"/sync$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(server.server())
        .await;
    client
        .sync_once(Default::default())
        .await
        .expect("the mock homeserver's sync");
}

/// Events for a test, in `room`, from `sender`, sent now (the SDK's `EventFactory`:
/// `.text_msg("…")`, `.reaction(target, key)`, `.redaction(target)`, `.member(user)` …, each
/// finished with `.event_id(..)` and `.into_raw_sync()`).
pub fn events(room: &RoomId, sender: &UserId) -> sdk_test::event_factory::EventFactory {
    sdk_test::event_factory::EventFactory::new()
        .room(room)
        .sender(sender)
        .server_ts(u64::from(MilliSecondsSinceUnixEpoch::now().0))
}

/// `events` in the timeline of `room` as one sync response to `client`, then wait until the
/// pipeline has handled them ([`crate::dispatch::Inbound::settled`]).
pub async fn deliver(
    server: &MatrixMockServer,
    client: &Client,
    inbound: &crate::dispatch::Inbound,
    room: &RoomId,
    events: impl IntoIterator<Item = Raw<AnySyncTimelineEvent>>,
) {
    let room = sdk_test::JoinedRoomBuilder::new(room).add_timeline_bulk(events);
    sync_with(server, client, |builder| {
        builder.add_joined_room(room);
    })
    .await;
    inbound.settled().await;
}

/// [`deliver`] with a gap before `events`: the sync says it left events out (`limited`), and
/// where to read back from (`prev_batch`).
pub async fn deliver_after_gap(
    server: &MatrixMockServer,
    client: &Client,
    inbound: &crate::dispatch::Inbound,
    room: &RoomId,
    prev_batch: &str,
    events: impl IntoIterator<Item = Raw<AnySyncTimelineEvent>>,
) {
    let room = sdk_test::JoinedRoomBuilder::new(room)
        .add_timeline_bulk(events)
        .set_timeline_limited()
        .set_timeline_prev_batch(prev_batch);
    sync_with(server, client, |builder| {
        builder.add_joined_room(room);
    })
    .await;
    inbound.settled().await;
}

/// `events` in the timeline of `room` as one sync response to `client`, waiting for nothing:
/// for a bot's handlers that do not receive through the pipeline (the test that pins a bot's
/// behaviour before it moves). Handlers it spawned may still run: [`Homeserver::settle`].
pub async fn sync_timeline(
    server: &MatrixMockServer,
    client: &Client,
    room: &RoomId,
    events: impl IntoIterator<Item = Raw<AnySyncTimelineEvent>>,
) {
    let room = sdk_test::JoinedRoomBuilder::new(room).add_timeline_bulk(events);
    sync_with(server, client, |builder| {
        builder.add_joined_room(room);
    })
    .await;
}

/// What the bot sent ([`Homeserver::sent`]).
#[derive(Clone, Debug)]
pub struct Sent {
    pub room: OwnedRoomId,
    /// The event type (`m.room.message`, `m.reaction`, …; `m.room.redaction` for a redaction).
    pub event_type: String,
    /// The content as sent.
    pub content: Value,
}

impl Sent {
    /// The plain body (of an edit: the `* …` fallback).
    pub fn body(&self) -> &str {
        self.content["body"].as_str().unwrap_or_default()
    }

    /// The body's first line.
    pub fn first_line(&self) -> &str {
        self.body().lines().next().unwrap_or_default()
    }

    /// `m.relates_to.rel_type` (`m.replace` for an edit, `m.annotation`, `m.thread`).
    pub fn rel_type(&self) -> Option<&str> {
        self.content["m.relates_to"]["rel_type"].as_str()
    }

    /// The event it relates to (an edit's or a reaction's target, a thread's root).
    pub fn relates_to(&self) -> Option<&str> {
        self.content["m.relates_to"]["event_id"].as_str()
    }

    /// The event a reply answers.
    pub fn in_reply_to(&self) -> Option<&str> {
        self.content["m.relates_to"]["m.in_reply_to"]["event_id"].as_str()
    }

    /// A reaction's key.
    pub fn key(&self) -> Option<&str> {
        self.content["m.relates_to"]["key"].as_str()
    }

    /// The event a redaction removes.
    pub fn redacts(&self) -> Option<&str> {
        self.content["redacts"].as_str()
    }
}

/// What the mock homeserver made of the bot's sends and redactions, as a homeserver keeps it: a
/// transaction it has seen gets the event it made then; the events it made, and which of them
/// were redacted.
#[derive(Clone, Default)]
struct Made(std::sync::Arc<Mutex<MadeState>>);

#[derive(Default)]
struct MadeState {
    /// Event IDs handed out so far.
    count: u64,
    /// Request path (room, event type or redacted event, transaction) → event ID.
    by_transaction: HashMap<String, String>,
    /// Event ID → (room, event type, content) of each message sent.
    events: HashMap<String, (String, String, Value)>,
    redacted: HashSet<String>,
}

impl wiremock::Respond for Made {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let path = request.url.path().to_owned();
        let mut made = self.0.lock().expect("mock homeserver");
        if let Some(id) = made.by_transaction.get(&path) {
            return ResponseTemplate::new(200).set_body_json(json!({ "event_id": id }));
        }
        made.count += 1;
        let id = format!("$sent-{}", made.count);
        made.by_transaction.insert(path.clone(), id.clone());
        let parts: Vec<String> = path.split('/').map(urlencoding_decode).collect();
        if let Some(rooms) = parts.iter().position(|p| p == "rooms") {
            match (
                parts.get(rooms + 2).map(String::as_str),
                parts.get(rooms + 3),
            ) {
                (Some("send"), Some(event_type)) => {
                    let content = serde_json::from_slice(&request.body).unwrap_or(json!({}));
                    let room = parts[rooms + 1].clone();
                    made.events
                        .insert(id.clone(), (room, event_type.clone(), content));
                }
                (Some("redact"), Some(redacted)) => {
                    made.redacted.insert(redacted.clone());
                }
                _ => {}
            }
        }
        ResponseTemplate::new(200).set_body_json(json!({ "event_id": id }))
    }
}

impl Made {
    /// The event `id` in the request's path, if the bot sent it here.
    fn event_of(&self, request: &wiremock::Request) -> Option<Value> {
        let id = urlencoding_decode(request.url.path().rsplit('/').next()?);
        let made = self.0.lock().expect("mock homeserver");
        let (room, event_type, content) = made.events.get(&id)?;
        let mut event = json!({
            "type": event_type,
            "event_id": id,
            "room_id": room,
            "sender": BOT_USER,
            "origin_server_ts": u64::from(MilliSecondsSinceUnixEpoch::now().0),
            "content": content,
        });
        if made.redacted.contains(&id) {
            event["content"] = json!({});
            event["unsigned"] = json!({"redacted_because": {
                "type": "m.room.redaction",
                "redacts": id,
                "sender": BOT_USER,
                "event_id": format!("{id}-redaction"),
                "origin_server_ts": u64::from(MilliSecondsSinceUnixEpoch::now().0),
                "content": {"redacts": id},
            }});
        }
        Some(event)
    }
}

/// The bot's own events, as [`Made`] has them ([`Homeserver::serves_what_it_made`]).
struct WhatItMade(Made);

impl wiremock::Match for WhatItMade {
    fn matches(&self, request: &wiremock::Request) -> bool {
        self.0.event_of(request).is_some()
    }
}

impl wiremock::Respond for WhatItMade {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        match self.0.event_of(request) {
            Some(event) => ResponseTemplate::new(200).set_body_json(event),
            None => matrix_error(404, "M_NOT_FOUND"),
        }
    }
}

/// The events [`Homeserver::deliver`] delivered, served at `/event` as delivered.
#[derive(Clone, Default)]
struct Delivered(std::sync::Arc<Mutex<HashMap<String, Value>>>);

impl Delivered {
    fn event_of(&self, request: &wiremock::Request) -> Option<Value> {
        let id = urlencoding_decode(request.url.path().rsplit('/').next()?);
        self.0.lock().expect("mock homeserver").get(&id).cloned()
    }
}

impl wiremock::Match for Delivered {
    fn matches(&self, request: &wiremock::Request) -> bool {
        self.event_of(request).is_some()
    }
}

impl wiremock::Respond for Delivered {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        match self.event_of(request) {
            Some(event) => ResponseTemplate::new(200).set_body_json(event),
            None => matrix_error(404, "M_NOT_FOUND"),
        }
    }
}

/// A homeserver that is away for a while: while [`Away::set`] says so, every request this
/// answers gets 503 (`M_UNKNOWN`), as from a homeserver restarting; else an event ID made from
/// the request's transaction ID (`$ev-<txn>`), as a homeserver answers a transaction it has seen
/// with the event it made then. Mounted on the requests it is to answer
/// (`Mock::given(..).respond_with(away.clone())`). A switch: wiremock's scoped mocks do not
/// reliably stop answering when dropped.
#[derive(Clone, Default)]
pub struct Away(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Away {
    /// Away (`true`) or back.
    pub fn set(&self, away: bool) {
        self.0.store(away, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_away(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl wiremock::Respond for Away {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            return matrix_error(503, "M_UNKNOWN");
        }
        let txn = request.url.path().rsplit('/').next().unwrap_or_default();
        ResponseTemplate::new(200).set_body_json(json!({ "event_id": format!("$ev-{txn}") }))
    }
}

impl Homeserver {
    /// From now on every send and redaction succeeds, each with an event ID of its own
    /// (`$sent-1`, `$sent-2`, …; a transaction sent again gets the event it made the first time,
    /// as a homeserver answers), the rooms say they are not encrypted, and their member lists
    /// add nothing to what the syncs said.
    pub async fn accept_sends(&self) {
        let ids = self.made.clone();
        for (verb, path) in [
            ("PUT", r"/send/[^/]+/[^/]+$"),
            ("PUT", r"/redact/[^/]+/[^/]+$"),
        ] {
            Mock::given(method(verb))
                .and(path_regex(path))
                .respond_with(ids.clone())
                .mount(self.server.server())
                .await;
        }
        Mock::given(method("GET"))
            .and(path_regex(r"/state/m\.room\.encryption/?$"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"errcode": "M_NOT_FOUND", "error": "no encryption"})),
            )
            .mount(self.server.server())
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/members$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": []})))
            .mount(self.server.server())
            .await;
    }

    /// [`deliver`], and from then on `/event` of each of `events` answers with it, as a
    /// homeserver serves what it delivered (the original of an edit, the message a command
    /// answers). A test's own answer for the same event wins.
    pub async fn deliver(
        &self,
        client: &Client,
        inbound: &crate::dispatch::Inbound,
        room: &RoomId,
        events: impl IntoIterator<Item = Raw<AnySyncTimelineEvent>>,
    ) {
        let events: Vec<_> = events.into_iter().collect();
        {
            let mut delivered = self.delivered.0.lock().expect("mock homeserver");
            for event in &events {
                let Ok(mut event) = event.deserialize_as_unchecked::<Value>() else {
                    continue;
                };
                event["room_id"] = Value::from(room.as_str());
                if let Some(id) = event["event_id"].as_str() {
                    delivered.insert(id.to_owned(), event.clone());
                }
            }
        }
        deliver(&self.server, client, inbound, room, events).await;
    }

    /// From now on `/event` of a message the bot sent ([`Homeserver::accept_sends`]) answers
    /// with it as sent, or redacted (`unsigned.redacted_because`, the content gone) once the bot
    /// redacted it. A test's own answer for the same event wins.
    pub async fn serves_what_it_made(&self) {
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/[^/]+/event/[^/]+$"))
            .and(WhatItMade(self.made.clone()))
            .respond_with(WhatItMade(self.made.clone()))
            .with_priority(DEFAULT_PRIORITY)
            .mount(self.server.server())
            .await;
    }

    /// What the bot sent and redacted, oldest first.
    pub async fn sent(&self) -> Vec<Sent> {
        self.server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.method.as_str() == "PUT")
            .filter_map(|request| {
                let parts: Vec<&str> = request.url.path().split('/').collect();
                let rooms = parts.iter().position(|p| *p == "rooms")?;
                let room = urlencoding_decode(parts.get(rooms + 1)?);
                let (event_type, mut content) = match *parts.get(rooms + 2)? {
                    "send" => (
                        urlencoding_decode(parts.get(rooms + 3)?),
                        serde_json::from_slice(&request.body).ok()?,
                    ),
                    "redact" => (
                        "m.room.redaction".to_owned(),
                        serde_json::from_slice(&request.body).unwrap_or(json!({})),
                    ),
                    _ => return None,
                };
                if event_type == "m.room.redaction" {
                    content["redacts"] = Value::from(urlencoding_decode(parts.get(rooms + 3)?));
                }
                Some(Sent {
                    room: OwnedRoomId::try_from(room).ok()?,
                    event_type,
                    content,
                })
            })
            .collect()
    }

    /// Wait until the server has had no request for 300 ms (at most 10 s): what a bot's
    /// spawned handlers send is in then.
    pub async fn settle(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = usize::MAX;
        while std::time::Instant::now() < deadline {
            let now = self
                .server
                .server()
                .received_requests()
                .await
                .map_or(0, |r| r.len());
            if now == seen {
                return;
            }
            seen = now;
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    }
}

fn urlencoding_decode(part: &str) -> String {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&part[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `[security]` from TOML, for tests (`allowed_inviters` and `allowed_rooms` default to `[]`).
pub fn security(toml: &str) -> SecurityConfig {
    let mut table: toml::Table = toml::from_str(toml).expect("a [security] table");
    for list in ["allowed_inviters", "allowed_rooms"] {
        table
            .entry(list)
            .or_insert_with(|| toml::Value::Array(Vec::new()));
    }
    table.try_into().expect("a valid [security] table")
}

/// For a test whose homeserver fails on purpose, on the test's thread (a `#[tokio::test]` on
/// its current-thread runtime): a send tries twice by default, not nine times with the SDK's
/// waits of about 92 s in all between them ([`Retry::default`]), and a page of `/relations` is
/// read again after a millisecond, not after 1, 2 and 4 s ([`crate::reaction::collect`]). What
/// is tried, and what follows when it fails, stays the same.
pub fn quick_retries() {
    crate::send::QUICK_RETRIES.with(|quick| quick.set(true));
}

/// A Matrix error answer: `status` with `errcode` (and the SDK's error text).
pub fn matrix_error(status: u16, errcode: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "errcode": errcode,
        "error": format!("{errcode} from the mock homeserver"),
    }))
}

fn whoami(user: &str, device: Option<&str>) -> ResponseTemplate {
    let mut body = json!({"user_id": user, "is_guest": false});
    if let Some(device) = device {
        body["device_id"] = Value::from(device);
    }
    ResponseTemplate::new(200).set_body_json(body)
}

/// The answer to `/keys/query`, as a homeserver gives it: every other user asked about, with
/// the devices it knows of them (none here). A user missing from the answer stays "pending"
/// for the SDK, and each encrypted send waits five seconds for them. The bot's own user only
/// with `ed25519` ([`Homeserver::holds_device_key`]): its device with that key.
struct KeysQuery(Option<String>);

impl wiremock::Respond for KeysQuery {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let asked: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let mut answer = keys_query(self.0.as_deref());
        let others = asked["device_keys"].as_object().into_iter().flatten();
        for (user, _) in others.filter(|(user, _)| user.as_str() != BOT_USER) {
            answer["device_keys"][user] = json!({});
        }
        ResponseTemplate::new(200).set_body_json(answer)
    }
}

fn keys_query(ed25519: Option<&str>) -> Value {
    let device_keys = match ed25519 {
        None => json!({}),
        Some(key) => json!({
            BOT_USER: {
                BOT_DEVICE: {
                    "user_id": BOT_USER,
                    "device_id": BOT_DEVICE,
                    "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
                    "keys": {
                        format!("curve25519:{BOT_DEVICE}"): "nn4xsdoH3UoD5DNCs3Y3pFzbQfW3A5DzqB0ESmBoIEs",
                        format!("ed25519:{BOT_DEVICE}"): key,
                    },
                    "signatures": {
                        BOT_USER: {format!("ed25519:{BOT_DEVICE}"): "not-a-signature"},
                    },
                },
            },
        }),
    };
    json!({
        "device_keys": device_keys,
        "failures": {},
    })
}

// ── FakeChat ────────────────────────────────────────────────────────────────

/// An event [`FakeChat`] took: what a homeserver would have stored.
#[derive(Clone, Debug, PartialEq)]
pub struct FakeEvent {
    pub room: OwnedRoomId,
    /// `$fake-<n>`, in the order the events came.
    pub event_id: OwnedEventId,
    pub txn: OwnedTransactionId,
    /// `m.room.message`, `m.reaction`, `m.room.redaction` or `m.room.pinned_events`.
    pub event_type: String,
    /// The content as it would have been sent (for a message: [`Message::to_json`]).
    pub content: Value,
}

impl FakeEvent {
    /// The plain body of a message (of an edit: the new one).
    pub fn body(&self) -> Option<&str> {
        let content = self.content.get("m.new_content").unwrap_or(&self.content);
        content.get("body").and_then(Value::as_str)
    }

    /// The event this one relates to (`m.relates_to.event_id`: an edit's, a reaction's or a
    /// thread's root) or redacts.
    pub fn relates_to(&self) -> Option<&str> {
        self.content
            .pointer("/m.relates_to/event_id")
            .or_else(|| self.content.get("redacts"))
            .and_then(Value::as_str)
    }

    /// Whether this is an edit (`m.replace`).
    pub fn is_edit(&self) -> bool {
        self.content.pointer("/m.relates_to/rel_type") == Some(&Value::from("m.replace"))
    }

    /// The users its `m.mentions` notifies.
    pub fn mentioned(&self) -> Vec<String> {
        self.content
            .pointer("/m.mentions/user_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// How [`FakeChat`] fails while told to ([`FakeChat::fail`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// As a homeserver that is down: [`crate::send::DeadlinePassed`] (transient).
    Transient,
    /// As a room the bot is not in: [`crate::send::NotInRoom`] (permanent).
    NotInRoom,
}

#[derive(Debug, Default)]
struct FakeState {
    events: Vec<FakeEvent>,
    pins: HashMap<OwnedRoomId, Vec<OwnedEventId>>,
    /// Pinned messages of people (neither the bot's nor gone).
    others: HashSet<OwnedEventId>,
    pins_forbidden: HashSet<OwnedRoomId>,
    admin_rooms: Vec<OwnedRoomId>,
    failing: Option<Failure>,
}

/// [`Chat`] for tests: every operation is recorded as the event a homeserver would store, a
/// repeat of a transaction ID in a room is answered with the first event (as a homeserver
/// does), and it can be told to fail.
#[derive(Debug, Default)]
pub struct FakeChat {
    state: Mutex<FakeState>,
}

impl FakeChat {
    pub fn new() -> Self {
        Self::default()
    }

    /// `rooms` are the bot's direct chats with its admins ([`Chat::tell_admins`]).
    pub fn with_admin_rooms<'a>(rooms: impl IntoIterator<Item = &'a RoomId>) -> Self {
        let chat = Self::new();
        chat.lock().admin_rooms = rooms.into_iter().map(ToOwned::to_owned).collect();
        chat
    }

    /// From now on every operation fails so (none: works again).
    pub fn fail(&self, failure: Option<Failure>) {
        self.lock().failing = failure;
    }

    /// The bot may not change the pins of `room`.
    pub fn forbid_pins(&self, room: &RoomId) {
        self.lock().pins_forbidden.insert(room.to_owned());
    }

    /// Someone pinned `event` (not the bot's) in `room`.
    pub fn pinned_by_someone(&self, room: &RoomId, event: &EventId) {
        let mut state = self.lock();
        state.others.insert(event.to_owned());
        state
            .pins
            .entry(room.to_owned())
            .or_default()
            .push(event.to_owned());
    }

    /// Every event, in order.
    pub fn events(&self) -> Vec<FakeEvent> {
        self.lock().events.clone()
    }

    /// The messages (`m.room.message`, edits included) of `room`, in order.
    pub fn messages_in(&self, room: &RoomId) -> Vec<FakeEvent> {
        (self.lock().events.iter())
            .filter(|e| e.room == room && e.event_type == "m.room.message")
            .cloned()
            .collect()
    }

    /// The plain bodies of all messages that are not edits, in order.
    pub fn bodies(&self) -> Vec<String> {
        (self.lock().events.iter())
            .filter(|e| e.event_type == "m.room.message" && !e.is_edit())
            .filter_map(|e| e.body().map(str::to_owned))
            .collect()
    }

    /// The event `event`.
    pub fn event(&self, event: &EventId) -> Option<FakeEvent> {
        self.lock()
            .events
            .iter()
            .find(|e| e.event_id == event)
            .cloned()
    }

    /// The body message `event` shows now (after its last edit).
    pub fn shown(&self, event: &EventId) -> Option<String> {
        let state = self.lock();
        let edit = state
            .events
            .iter()
            .rev()
            .find(|e| e.is_edit() && e.relates_to() == Some(event.as_str()));
        edit.or_else(|| state.events.iter().find(|e| e.event_id == event))
            .and_then(|e| e.body().map(str::to_owned))
    }

    /// The bot's reactions to `event` that were not taken back, their keys in order.
    pub fn reactions_to(&self, event: &EventId) -> Vec<String> {
        let state = self.lock();
        let redacted: HashSet<&str> = (state.events.iter())
            .filter(|e| e.event_type == "m.room.redaction")
            .filter_map(FakeEvent::relates_to)
            .collect();
        (state.events.iter())
            .filter(|e| {
                e.event_type == "m.reaction"
                    && e.relates_to() == Some(event.as_str())
                    && !redacted.contains(e.event_id.as_str())
            })
            .filter_map(|e| {
                e.content
                    .pointer("/m.relates_to/key")
                    .and_then(Value::as_str)
            })
            .map(str::to_owned)
            .collect()
    }

    /// The events redacted, in order.
    pub fn redacted(&self) -> Vec<String> {
        (self.lock().events.iter())
            .filter(|e| e.event_type == "m.room.redaction")
            .filter_map(|e| e.relates_to().map(str::to_owned))
            .collect()
    }

    /// The pinned events of `room`, in order.
    pub fn pinned(&self, room: &RoomId) -> Vec<OwnedEventId> {
        self.lock().pins.get(room).cloned().unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record an event (or find the one this transaction ID made in `room`).
    fn record(
        &self,
        room: &RoomId,
        txn: OwnedTransactionId,
        event_type: &str,
        content: impl FnOnce(usize) -> Value,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        let mut state = self.lock();
        match state.failing {
            Some(Failure::Transient) => return Err(crate::send::deadline_passed()),
            Some(Failure::NotInRoom) => return Err(crate::send::not_in_room(room)),
            None => {}
        }
        if let Some(sent) = (state.events.iter()).find(|e| e.room == room && e.txn == txn) {
            return Ok(sent.event_id.clone());
        }
        let n = state.events.len();
        let event_id = OwnedEventId::try_from(format!("$fake-{n}")).expect("a valid event ID");
        let content = content(n);
        state.events.push(FakeEvent {
            room: room.to_owned(),
            event_id: event_id.clone(),
            txn,
            event_type: event_type.to_owned(),
            content,
        });
        Ok(event_id)
    }
}

impl Chat for FakeChat {
    async fn post_with(
        &self,
        room: &RoomId,
        message: &Message,
        key: &SendKey,
        _retry: Retry,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        self.record(room, key.txn_in(room), "m.room.message", |n| {
            let source = message
                .attachment()
                .map(|_| MediaSource::Plain(OwnedMxcUri::from(format!("mxc://fake.example/{n}"))));
            message.to_json(source)
        })
    }

    async fn react(
        &self,
        room: &RoomId,
        target: &EventId,
        reaction: &str,
        key: &SendKey,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        self.record(room, key.txn_in(room), "m.reaction", |_| {
            json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": reaction}})
        })
    }

    async fn redact(
        &self,
        room: &RoomId,
        event: &EventId,
        reason: Option<&str>,
        key: &SendKey,
    ) -> Result<OwnedEventId, matrix_sdk::Error> {
        self.record(room, key.txn_in(room), "m.room.redaction", |_| {
            let mut content = json!({"redacts": event});
            if let Some(reason) = reason {
                content["reason"] = Value::from(reason);
            }
            content
        })
    }

    async fn set_pins(
        &self,
        room: &RoomId,
        change: &Pins,
    ) -> Result<PinOutcome, matrix_sdk::Error> {
        let (current, dropped) = {
            let state = self.lock();
            if let Some(failure) = state.failing {
                return Err(match failure {
                    Failure::Transient => crate::send::deadline_passed(),
                    Failure::NotInRoom => crate::send::not_in_room(room),
                });
            }
            let current = state.pins.get(room).cloned().unwrap_or_default();
            // the bot's own: its events; gone: neither its nor someone's
            let dropped: HashSet<OwnedEventId> = current
                .iter()
                .filter(|pin| {
                    let own = state.events.iter().any(|e| &e.event_id == *pin);
                    let someones = state.others.contains(*pin);
                    (change.unpins_own() && own) || (change.unpins_gone() && !own && !someones)
                })
                .cloned()
                .collect();
            (current, dropped)
        };
        let wanted = change.merge(&current, &dropped);
        if wanted == current {
            return Ok(PinOutcome::Unchanged);
        }
        if self.lock().pins_forbidden.contains(room) {
            return Ok(PinOutcome::Forbidden);
        }
        let txn = SendKey::fresh().txn_in(room);
        self.record(
            room,
            txn,
            "m.room.pinned_events",
            |_| json!({"pinned": wanted}),
        )?;
        self.lock().pins.insert(room.to_owned(), wanted.clone());
        Ok(PinOutcome::Changed(wanted))
    }

    async fn tell_admins(
        &self,
        message: &Message,
        key: &SendKey,
    ) -> Result<Vec<(OwnedRoomId, OwnedEventId)>, matrix_sdk::Error> {
        let rooms = self.lock().admin_rooms.clone();
        let mut sent = Vec::new();
        for room in rooms {
            sent.push((room.clone(), self.post(&room, message, key).await?));
        }
        if sent.is_empty() {
            return Err(matrix_sdk::Error::UnknownError(
                "no admin has a direct chat with the bot".into(),
            ));
        }
        Ok(sent)
    }
}
