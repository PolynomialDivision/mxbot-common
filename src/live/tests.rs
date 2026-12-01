//! Live messages and the buttons under them, against the SDK's mock homeserver. A restart is
//! the `Live` dropped and opened again from its outbox file, with the bot's own state kept.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use matrix_sdk::{
    config::RequestConfig,
    ruma::{owned_event_id, OwnedUserId},
};
use matrix_sdk_test::JoinedRoomBuilder;
use serde_json::{json, Value};
use wiremock::{matchers, Mock, Request, Respond, ResponseTemplate};

use super::*;
use crate::{
    outbox::{memory::MemoryStore, Policy},
    reaction::{collect, consume},
    send::SendKey,
    testing::MatrixMockServer,
};

const A: &str = "!a:example.org";
const B: &str = "!b:example.org";

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

fn decode(part: &str) -> String {
    let mut out = Vec::new();
    let bytes = part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&part[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

/// A reaction the fake server holds.
#[derive(Clone, Debug)]
struct Held {
    room: String,
    target: String,
    key: String,
    event: String,
    sender: String,
    ts: u64,
}

/// A send the fake homeserver received: room, event type, transaction ID, content.
type Try = (String, String, String, Value);

/// What the fake homeserver received, how it answers (the same event for the same
/// transaction ID, as a homeserver does), and the reactions it holds.
#[derive(Clone)]
struct Fake {
    bot: String,
    down: Arc<AtomicBool>,
    /// (room, event type, transaction ID, content), every try.
    seen: Arc<Mutex<Vec<Try>>>,
    reactions: Arc<Mutex<Vec<Held>>>,
    clock: Arc<AtomicU64>,
    /// Edits are refused for good (403).
    refuse_edits: Arc<AtomicBool>,
    /// Edits are answered "no such event" (404, `M_NOT_FOUND`).
    edits_gone: Arc<AtomicBool>,
    /// Reactions with this key are refused for good.
    refuse_key: Arc<Mutex<Option<String>>>,
}

impl Fake {
    fn new(bot: &str) -> Self {
        Self {
            bot: bot.to_owned(),
            down: Arc::default(),
            seen: Arc::default(),
            reactions: Arc::default(),
            clock: Arc::new(AtomicU64::new(1_000)),
            refuse_edits: Arc::default(),
            edits_gone: Arc::default(),
            refuse_key: Arc::default(),
        }
    }

    fn down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// Each send the server took (the first try of each transaction ID that it answered),
    /// as (room, type, content), in order.
    fn taken(&self) -> Vec<(String, String, Value)> {
        let mut seen_txns = Vec::new();
        let mut taken = Vec::new();
        for (room, kind, txn, content) in self.seen.lock().unwrap().iter() {
            if content.get("_refused").is_some() || seen_txns.contains(txn) {
                continue;
            }
            seen_txns.push(txn.clone());
            taken.push((room.clone(), kind.clone(), content.clone()));
        }
        taken
    }

    /// The messages the server took that are no edits: their bodies.
    fn posts(&self) -> Vec<String> {
        self.taken()
            .into_iter()
            .filter(|(_, kind, c)| {
                kind == "m.room.message" && c["m.relates_to"]["rel_type"] != "m.replace"
            })
            .map(|(_, _, c)| c["body"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The edits the server took, as (target, new body, mentions).
    fn edits(&self) -> Vec<(String, String, Value)> {
        self.taken()
            .into_iter()
            .filter(|(_, _, c)| c["m.relates_to"]["rel_type"] == "m.replace")
            .map(|(_, _, c)| {
                (
                    c["m.relates_to"]["event_id"].as_str().unwrap().to_owned(),
                    c["m.new_content"]["body"].as_str().unwrap().to_owned(),
                    c["m.new_content"]["m.mentions"].clone(),
                )
            })
            .collect()
    }

    /// The bot's reactions the server took, as (target, key).
    fn buttons(&self) -> Vec<(String, String)> {
        self.taken()
            .into_iter()
            .filter(|(_, kind, _)| kind == "m.reaction")
            .map(|(_, _, c)| {
                (
                    c["m.relates_to"]["event_id"].as_str().unwrap().to_owned(),
                    c["m.relates_to"]["key"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// What the bot redacted.
    fn redacted(&self) -> Vec<String> {
        self.taken()
            .into_iter()
            .filter(|(_, kind, _)| kind == "m.room.redaction")
            .map(|(_, _, c)| c["redacts"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The bot put `key` under `target` before (an earlier image of it).
    fn holds_button(&self, room: &str, target: &str, key: &str) {
        let ts = self.clock.fetch_add(1, Ordering::SeqCst);
        self.reactions.lock().unwrap().push(Held {
            room: room.to_owned(),
            target: target.to_owned(),
            key: key.to_owned(),
            event: format!("$old-{key}-{ts}"),
            sender: self.bot.clone(),
            ts,
        });
    }
}

impl Respond for Fake {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let parts: Vec<String> = request.url.path().split('/').map(decode).collect();
        let at = parts.iter().position(|p| p == "rooms").unwrap();
        let room = parts[at + 1].clone();
        match (request.method.as_str(), parts[at + 2].as_str()) {
            ("PUT", "send") | ("PUT", "redact") => {
                let (kind, txn, mut content) = if parts[at + 2] == "send" {
                    (
                        parts[at + 3].clone(),
                        parts[at + 4].clone(),
                        serde_json::from_slice::<Value>(&request.body).unwrap_or_default(),
                    )
                } else {
                    let mut content = serde_json::from_slice::<Value>(&request.body)
                        .unwrap_or_else(|_| json!({}));
                    content["redacts"] = Value::from(parts[at + 3].clone());
                    (
                        "m.room.redaction".to_owned(),
                        parts[at + 4].clone(),
                        content,
                    )
                };
                let refused = (content["m.relates_to"]["rel_type"] == "m.replace"
                    && self.refuse_edits.load(Ordering::SeqCst))
                    || (kind == "m.reaction"
                        && self.refuse_key.lock().unwrap().as_deref()
                            == content["m.relates_to"]["key"].as_str());
                if refused {
                    content["_refused"] = Value::Bool(true);
                    self.seen.lock().unwrap().push((room, kind, txn, content));
                    return ResponseTemplate::new(403)
                        .set_body_json(json!({"errcode": "M_FORBIDDEN", "error": "no"}));
                }
                if content["m.relates_to"]["rel_type"] == "m.replace"
                    && self.edits_gone.load(Ordering::SeqCst)
                {
                    content["_refused"] = Value::Bool(true);
                    self.seen.lock().unwrap().push((room, kind, txn, content));
                    return ResponseTemplate::new(404).set_body_json(
                        json!({"errcode": "M_NOT_FOUND", "error": "no such event"}),
                    );
                }
                if self.down.load(Ordering::SeqCst) {
                    content["_refused"] = Value::Bool(true);
                    self.seen.lock().unwrap().push((room, kind, txn, content));
                    return ResponseTemplate::new(503)
                        .set_body_json(json!({"errcode": "M_UNKNOWN", "error": "restarting"}));
                }
                let event = format!("$ev-{txn}");
                let first = !self
                    .seen
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, t, c)| *t == txn && c.get("_refused").is_none());
                if first {
                    if kind == "m.reaction" {
                        let ts = self.clock.fetch_add(1, Ordering::SeqCst);
                        self.reactions.lock().unwrap().push(Held {
                            room: room.clone(),
                            target: content["m.relates_to"]["event_id"]
                                .as_str()
                                .unwrap()
                                .to_owned(),
                            key: content["m.relates_to"]["key"].as_str().unwrap().to_owned(),
                            event: event.clone(),
                            sender: self.bot.clone(),
                            ts,
                        });
                    }
                    if kind == "m.room.redaction" {
                        let gone = content["redacts"].as_str().unwrap().to_owned();
                        self.reactions.lock().unwrap().retain(|r| r.event != gone);
                    }
                }
                self.seen.lock().unwrap().push((room, kind, txn, content));
                ResponseTemplate::new(200).set_body_json(json!({ "event_id": event }))
            }
            ("GET", "relations") => {
                let target = parts[at + 3].clone();
                let mut chunk: Vec<Value> = self
                    .reactions
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.room == room && r.target == target)
                    .map(|r| {
                        json!({"type": "m.reaction", "event_id": r.event, "sender": r.sender,
                               "origin_server_ts": r.ts, "room_id": r.room,
                               "content": {"m.relates_to": {"rel_type": "m.annotation",
                                           "event_id": r.target, "key": r.key}}})
                    })
                    .collect();
                chunk.reverse();
                ResponseTemplate::new(200).set_body_json(json!({ "chunk": chunk }))
            }
            _ => ResponseTemplate::new(404)
                .set_body_json(json!({"errcode": "M_UNRECOGNIZED", "error": "not faked"})),
        }
    }
}

/// The test bot's live messages: one text for all, the events it keeps.
#[derive(Clone, Default)]
struct Board {
    text: Arc<Mutex<String>>,
    events: Arc<Mutex<HashMap<(String, OwnedRoomId), OwnedEventId>>>,
    posted: Arc<AtomicU64>,
    /// The buttons it shows (else ✅ ❌).
    keys: Arc<Mutex<Option<Vec<String>>>>,
    /// What it heard: (event, edit).
    edited: Arc<Mutex<Vec<(String, String)>>>,
    /// What it heard: (event, with all its buttons).
    showing: Arc<Mutex<Vec<(String, bool)>>>,
    /// Its views ask for their buttons to be read back ([`View::reading_buttons_back`]).
    read_back: Arc<AtomicBool>,
}

impl Board {
    fn says(&self, text: &str) {
        *self.text.lock().unwrap() = text.to_owned();
    }

    fn event(&self, id: &str, room_id: &str) -> Option<OwnedEventId> {
        self.events
            .lock()
            .unwrap()
            .get(&(id.to_owned(), room(room_id).to_owned()))
            .cloned()
    }

    fn keeps(&self, id: &str, room_id: &str, event: &str) {
        self.events.lock().unwrap().insert(
            (id.to_owned(), room(room_id).to_owned()),
            OwnedEventId::try_from(event).unwrap(),
        );
    }
}

impl Source for Board {
    async fn shown(&self) -> Vec<Shown> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|((id, room), event)| Shown::new(id.clone(), room, event).taps())
            .collect()
    }

    async fn render(&self, _id: &str, _room: &RoomId, purpose: Purpose) -> Option<View> {
        let text = self.text.lock().unwrap().clone();
        let text = match purpose {
            Purpose::Post => format!("new: {text}"),
            Purpose::Edit => text,
        };
        let keys = self
            .keys
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| vec!["✅".to_owned(), "❌".to_owned()]);
        let view = View::new(Message::plain(text)).buttons(&keys);
        Some(match self.read_back.load(Ordering::SeqCst) {
            true => view.reading_buttons_back(),
            false => view,
        })
    }

    async fn edited(&self, _id: &str, _room: &RoomId, event: &EventId, edit: &EventId) {
        self.edited
            .lock()
            .unwrap()
            .push((event.to_string(), edit.to_string()));
    }

    async fn showing(&self, _id: &str, _room: &RoomId, event: &EventId, complete: bool) {
        self.showing
            .lock()
            .unwrap()
            .push((event.to_string(), complete));
    }

    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) {
        self.posted.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap()
            .insert((id.to_owned(), room.to_owned()), event.to_owned());
    }
}

struct Setup {
    server: MatrixMockServer,
    client: Client,
    fake: Fake,
    board: Board,
    dir: tempfile::TempDir,
}

/// One try per round, no pause between rounds.
fn fast() -> Policy {
    Policy {
        retry: Retry::default().attempts(1),
        backoff: Duration::ZERO,
        ..Policy::default()
    }
}

async fn setup() -> Setup {
    let server = MatrixMockServer::new().await;
    let client = server
        .client_builder()
        .on_builder(|b| {
            b.request_config(
                RequestConfig::new()
                    .disable_retry()
                    .timeout(Duration::from_secs(5)),
            )
        })
        .build()
        .await;
    server.mock_room_state_encryption().plain().mount().await;
    for id in [A, B] {
        server.sync_joined_room(&client, room(id)).await;
    }
    let fake = Fake::new(client.user_id().unwrap().as_str());
    Mock::given(matchers::path_regex(
        r"/rooms/[^/]+/(send|redact|relations)/",
    ))
    .respond_with(fake.clone())
    .mount(server.server())
    .await;
    Setup {
        server,
        client,
        fake,
        board: Board::default(),
        dir: tempfile::tempdir().unwrap(),
    }
}

impl Setup {
    /// The live messages as the bot opens them at a start.
    async fn live(&self) -> Live<Board> {
        let outbox = Outbox::new(
            "live",
            JsonStore::open(self.dir.path().join("live.json")).unwrap(),
        )
        .with_policy(fast());
        outbox.reconcile().await.unwrap();
        Live::new(self.client.clone(), self.board.clone(), outbox)
    }
}

#[tokio::test]
async fn a_live_message_is_posted_once_with_its_buttons_and_edited_only_when_its_text_changes() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.posts(), ["new: one"]);
    let event = s
        .board
        .event("card:1", A)
        .expect("the bot keeps where it is");
    let buttons = |fake: &Fake| fake.buttons();
    assert_eq!(
        buttons(&s.fake),
        [
            (event.to_string(), "✅".to_owned()),
            (event.to_string(), "❌".to_owned())
        ]
    );

    // shown again: the message is there, its first edit goes (posts and edits may differ)
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.posts().len(), 1, "posted once");
    assert_eq!(s.fake.edits().len(), 1);
    // the same text again: no edit
    live.show("card:1", room(A)).await.unwrap();
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 1);

    // a new text: one edit, notifying nobody, the buttons left as they are
    s.board.says("two");
    live.update("card:1", room(A)).await.unwrap();
    let edits = s.fake.edits();
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[1], (event.to_string(), "two".to_owned(), json!({})));
    assert_eq!(buttons(&s.fake).len(), 2);
    assert_eq!(s.board.posted.load(Ordering::SeqCst), 1);

    // not in a room where it was not posted
    live.update("card:1", room(B)).await.unwrap();
    assert_eq!(s.fake.taken().iter().filter(|(r, _, _)| r == B).count(), 0);
}

#[tokio::test]
async fn a_post_due_while_the_homeserver_restarts_arrives_once_after_it_also_after_a_restart() {
    let s = setup().await;
    s.fake.down(true);
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    assert!(s.board.event("card:1", A).is_none());
    assert_eq!(s.fake.posts(), Vec::<String>::new());
    // changed while it waits: still the one post, which shows the newest state
    s.board.says("two");
    live.show("card:1", room(A)).await.unwrap();
    let rows = live.outbox().rows().await.unwrap();
    assert_eq!(rows.iter().filter(|r| r.state.is_open()).count(), 1);
    drop(live);

    // the bot restarts, the homeserver is back
    s.fake.down(false);
    let live = s.live().await;
    live.deliver().await.unwrap();
    live.deliver().await.unwrap();
    assert_eq!(s.fake.posts(), ["new: two"]);
    assert_eq!(s.fake.buttons().len(), 2, "its buttons once");
    assert_eq!(s.board.posted.load(Ordering::SeqCst), 1);
    let event = s.board.event("card:1", A).unwrap();
    // every try of the post had the one transaction ID
    let txns: std::collections::HashSet<String> = s
        .fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, kind, _, c)| kind == "m.room.message" && c["m.relates_to"].is_null())
        .map(|(_, _, txn, _)| txn.clone())
        .collect();
    assert_eq!(txns.len(), 1);
    assert_eq!(
        event.as_str(),
        format!("$ev-{}", txns.iter().next().unwrap())
    );
}

#[tokio::test]
async fn a_waiting_post_of_a_message_the_bot_has_meanwhile_is_not_posted_twice() {
    let s = setup().await;
    s.fake.down(true);
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    // an older image (a rollback) posted it meanwhile and keeps it
    s.board.keeps("card:1", A, "$by-the-old-image:example.org");
    s.fake.down(false);
    live.deliver().await.unwrap();
    assert_eq!(s.fake.posts(), Vec::<String>::new());
    // and a room the bot is not in is not edited
    s.board
        .keeps("card:1", "!left:example.org", "$gone:example.org");
    live.update_everywhere("card:1").await.unwrap();
    assert!(s.fake.taken().iter().all(|(r, _, _)| r == A));
    assert!(live
        .outbox()
        .rows()
        .await
        .unwrap()
        .iter()
        .all(|r| r.state != State::Failed));
}

#[tokio::test]
async fn an_edit_never_overtakes_the_one_before_it() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    let event = s.board.event("card:1", A).unwrap();

    s.fake.down(true);
    s.board.says("two");
    live.update("card:1", room(A)).await.unwrap();
    s.board.says("three");
    live.update("card:1", room(A)).await.unwrap();
    // one edit waits, whatever was asked meanwhile
    let open = live
        .outbox()
        .rows()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.state.is_open())
        .count();
    assert_eq!(open, 1);

    s.fake.down(false);
    live.deliver().await.unwrap();
    assert_eq!(
        s.fake.edits(),
        [(event.to_string(), "three".to_owned(), json!({}))]
    );
}

#[tokio::test]
async fn after_a_restart_the_message_the_bot_kept_is_edited_and_its_buttons_are_not_added_again() {
    let s = setup().await;
    // posted by an image before this one, its buttons with it
    s.board.keeps("card:1", A, "$before:example.org");
    s.fake.holds_button(A, "$before:example.org", "✅");
    s.fake.holds_button(A, "$before:example.org", "❌");
    let live = s.live().await;
    s.board.says("two");
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(
        s.fake.edits(),
        [(
            "$before:example.org".to_owned(),
            "two".to_owned(),
            json!({})
        )]
    );
    assert_eq!(s.fake.posts(), Vec::<String>::new());
    assert_eq!(s.fake.buttons(), Vec::<(String, String)>::new());
}

/// A board whose buttons change with its text.
#[derive(Clone, Default)]
struct Steps(Board);

impl Source for Steps {
    async fn shown(&self) -> Vec<Shown> {
        self.0.shown().await
    }
    async fn render(&self, _id: &str, _room: &RoomId, _purpose: Purpose) -> Option<View> {
        let text = self.0.text.lock().unwrap().clone();
        let buttons: Vec<&str> = match text.as_str() {
            "first" => vec!["⬅️", "1️⃣", "2️⃣"],
            _ => vec!["⬅️", "✅"],
        };
        Some(View::new(Message::plain(text)).buttons(&buttons))
    }
    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) {
        self.0.posted(id, room, event).await
    }
}

#[tokio::test]
async fn an_edit_to_other_buttons_keeps_the_common_start_and_replaces_the_rest() {
    let s = setup().await;
    let outbox = Outbox::new(
        "live",
        JsonStore::open(s.dir.path().join("live.json")).unwrap(),
    )
    .with_policy(fast());
    let steps = Steps(s.board.clone());
    let live = Live::new(s.client.clone(), steps, outbox);
    s.board.says("first");
    live.show("screen", room(A)).await.unwrap();
    let event = s.board.event("screen", A).unwrap().to_string();
    s.board.says("second");
    live.update("screen", room(A)).await.unwrap();

    let keys: Vec<String> = s.fake.buttons().into_iter().map(|(_, k)| k).collect();
    assert_eq!(keys, ["⬅️", "1️⃣", "2️⃣", "✅"]);
    assert_eq!(s.fake.redacted().len(), 2, "1️⃣ and 2️⃣ taken back");
    let now = collect(
        &s.client.get_room(room(A)).unwrap(),
        &OwnedEventId::try_from(event).unwrap(),
    )
    .await
    .unwrap()
    .own();
    assert_eq!(now.keys(), ["⬅️", "✅"]);
}

#[tokio::test]
async fn after_a_restart_buttons_are_left_as_they_are_until_the_bot_says_what_they_are() {
    let s = setup().await;
    s.board.keeps("screen", A, "$before:example.org");
    for key in ["⬅️", "1️⃣", "2️⃣"] {
        s.fake.holds_button(A, "$before:example.org", key);
    }
    let outbox = Outbox::new(
        "live",
        JsonStore::open(s.dir.path().join("live.json")).unwrap(),
    )
    .with_policy(fast());
    let live = Live::new(s.client.clone(), Steps(s.board.clone()), outbox);
    s.board.says("second");
    live.update("screen", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 1);
    assert_eq!(s.fake.buttons(), Vec::<(String, String)>::new());
    assert_eq!(s.fake.redacted(), Vec::<String>::new());

    // the bot kept them: the next edit brings them in line
    let a = s.client.get_room(room(A)).unwrap();
    let event = owned_event_id!("$before:example.org");
    let kept = collect(&a, &event).await.unwrap().own();
    live.know_buttons(room(A), &event, kept);
    s.board.says("third");
    live.update("screen", room(A)).await.unwrap();
    let keys: Vec<String> = s.fake.buttons().into_iter().map(|(_, k)| k).collect();
    assert_eq!(keys, ["✅"]);
    assert_eq!(s.fake.redacted().len(), 2);
}

#[tokio::test]
async fn tracked_names_the_messages_of_a_room_that_take_taps() {
    let s = setup().await;
    s.board.keeps("card:1", A, "$one:example.org");
    s.board.keeps("card:2", B, "$two:example.org");
    let live = s.live().await;
    assert_eq!(
        live.tracked(room(A)).await,
        [owned_event_id!("$one:example.org")]
    );
    assert_eq!(
        live.tracked(room(B)).await,
        [owned_event_id!("$two:example.org")]
    );
}

#[tokio::test]
async fn reconcile_edits_what_shows_something_else_and_names_what_is_gone() {
    let s = setup().await;
    s.board.says("now");
    for (id, event) in [
        ("same", "$same:example.org"),
        ("stale", "$stale:example.org"),
        ("gone", "$gone:example.org"),
    ] {
        s.board.keeps(id, A, event);
        s.fake.holds_button(A, event, "✅");
        s.fake.holds_button(A, event, "❌");
    }
    let message = |id: &str, body: &str, edited: Option<&str>| {
        let mut event = json!({"type": "m.room.message", "event_id": id, "sender": s.fake.bot,
                               "origin_server_ts": 1, "room_id": A,
                               "content": {"msgtype": "m.text", "body": body}});
        if let Some(edited) = edited {
            event["unsigned"] = json!({"m.relations": {"m.replace": {
                "type": "m.room.message", "event_id": "$edit", "sender": s.fake.bot,
                "origin_server_ts": 2, "room_id": A,
                "content": {"msgtype": "m.text", "body": format!("* {edited}"),
                            "m.new_content": {"msgtype": "m.text", "body": edited},
                            "m.relates_to": {"rel_type": "m.replace", "event_id": id}}}}});
        }
        ResponseTemplate::new(200).set_body_json(event)
    };
    for (path, answer) in [
        (
            r"/event/\$same",
            message("$same:example.org", "new: before", Some("now")),
        ),
        (
            r"/event/\$stale",
            message("$stale:example.org", "new: before", Some("before")),
        ),
        (
            r"/event/\$gone",
            ResponseTemplate::new(404)
                .set_body_json(json!({"errcode": "M_NOT_FOUND", "error": "gone"})),
        ),
    ] {
        Mock::given(matchers::method("GET"))
            .and(matchers::path_regex(path.replace(r"\$", "(%24|\\$)")))
            .respond_with(answer)
            .mount(s.server.server())
            .await;
    }
    let live = s.live().await;
    let gone = live.reconcile().await.unwrap();
    assert_eq!(
        gone.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
        ["gone"]
    );
    assert_eq!(
        s.fake.edits(),
        [("$stale:example.org".to_owned(), "now".to_owned(), json!({}))]
    );
    assert_eq!(s.fake.buttons(), Vec::<(String, String)>::new());
}

#[tokio::test]
async fn reconcile_where_reads_and_edits_only_the_messages_it_picks() {
    let s = setup().await;
    s.board.says("now");
    for (id, event) in [
        ("picked", "$picked:example.org"),
        ("left", "$left:example.org"),
    ] {
        s.board.keeps(id, A, event);
        Mock::given(matchers::method("GET"))
            .and(matchers::path_regex(format!(r"/event/(%24|\$){id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "m.room.message", "event_id": event, "sender": s.fake.bot,
                "origin_server_ts": 1, "room_id": A,
                "content": {"msgtype": "m.text", "body": "new: before"}})))
            .mount(s.server.server())
            .await;
    }
    let live = s.live().await;
    let gone = live
        .reconcile_where(|shown| shown.id == "picked")
        .await
        .unwrap();
    assert!(gone.is_empty());
    assert_eq!(
        s.fake.edits(),
        [(
            "$picked:example.org".to_owned(),
            "now".to_owned(),
            json!({})
        )]
    );
    let asked: Vec<String> = s
        .server
        .server()
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().contains("/event/"))
        .map(|request| request.url.path().to_owned())
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
}

#[tokio::test]
async fn shown_anew_the_message_is_posted_again_and_the_old_one_taken_away_once_it_is_out() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("screen", room(A)).await.unwrap();
    let old = s.board.event("screen", A).unwrap();
    s.board.says("two");
    live.show_anew("screen", room(A), true).await.unwrap();
    let new = s.board.event("screen", A).unwrap();
    assert_ne!(new, old);
    assert_eq!(s.fake.posts(), ["new: one", "new: two"]);
    assert_eq!(s.fake.redacted(), [old.to_string()]);
    let on_new: Vec<String> = s
        .fake
        .buttons()
        .into_iter()
        .filter(|(target, _)| *target == new.as_str())
        .map(|(_, key)| key)
        .collect();
    assert_eq!(on_new, ["✅", "❌"]);
    // without taking the old one away (it is gone already)
    live.show_anew("screen", room(A), false).await.unwrap();
    assert_eq!(s.fake.posts().len(), 3);
    assert_eq!(s.fake.redacted().len(), 1);
}

#[tokio::test]
async fn shown_anew_while_a_post_of_it_waits_is_that_post() {
    let s = setup().await;
    s.fake.down(true);
    let live = s.live().await;
    s.board.says("one");
    // the bot's post under its own key, then twice anew, while the homeserver is away
    let tick = SendKey::stored("weekly");
    live.show_as("plan", room(A), Show::default().keyed(tick))
        .await
        .unwrap();
    live.show_anew("plan", room(A), false).await.unwrap();
    live.show_anew("plan", room(A), false).await.unwrap();
    // anew in another room is a post of its own
    live.show_anew("plan", room(B), false).await.unwrap();
    let open = |rows: Vec<Row>| {
        rows.iter()
            .filter(|r| r.state.is_open())
            .map(|r| r.room.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(open(live.outbox().rows().await.unwrap()), [A, B]);
    drop(live);

    // a restart, the homeserver is back: one post in each room, the first with its own key
    s.fake.down(false);
    let live = s.live().await;
    live.show_anew("plan", room(A), false).await.unwrap();
    live.deliver().await.unwrap();
    assert_eq!(s.fake.posts(), ["new: one", "new: one"]);
    assert_eq!(s.board.event("plan", A).unwrap().as_str(), "$ev-weekly");
    // once it is out, anew is a post again
    live.show_anew("plan", room(A), false).await.unwrap();
    assert_eq!(s.fake.posts().len(), 3);
}

// ── reaction: collect, consume ──────────────────────────────────────────────

#[tokio::test]
async fn collect_reads_every_page_and_gives_each_persons_latest_choice() {
    let s = setup().await;
    let reaction = |id: &str, sender: &str, key: &str, ts: u64| {
        json!({"type": "m.reaction", "event_id": id, "sender": sender, "origin_server_ts": ts,
               "room_id": A, "content": {"m.relates_to": {"rel_type": "m.annotation",
               "event_id": "$q:example.org", "key": key}}})
    };
    let redacted = json!({"type": "m.reaction", "event_id": "$bob", "sender": "@bob:example.org",
        "origin_server_ts": 5, "room_id": A, "content": {},
        "unsigned": {"redacted_because": {"type": "m.room.redaction", "event_id": "$r",
            "sender": "@bob:example.org", "origin_server_ts": 6, "redacts": "$bob", "content": {}}}});
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .and(matchers::query_param("from", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": [
            reaction("$a1", "@alice:example.org", "🇦", 1),
            reaction("$own", &s.fake.bot, "🇦", 0),
        ]})))
        .with_priority(1)
        .mount(s.server.server())
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": [
            reaction("$a2", "@alice:example.org", "🇧", 4),
            redacted,
            reaction("$c", "@carol:example.org", "🍕", 3),
        ], "next_batch": "page-2"})))
        .with_priority(2)
        .mount(s.server.server())
        .await;
    let collected = collect(
        &s.client.get_room(room(A)).unwrap(),
        &owned_event_id!("$q:example.org"),
    )
    .await
    .unwrap();
    assert_eq!(collected.taps.len(), 4, "the redacted one left out");
    let choices: Vec<(String, String)> = collected
        .latest_per_sender(|key| reaction::is_one_of(key, &["🇦", "🇧"]))
        .into_iter()
        .map(|(who, tap)| (who.to_string(), tap.key.clone()))
        .collect();
    assert_eq!(choices, [("@alice:example.org".to_owned(), "🇧".to_owned())]);
    assert_eq!(collected.own().keys(), ["🇦"]);
    let alice = OwnedUserId::try_from("@alice:example.org").unwrap();
    assert_eq!(
        collected
            .of(&alice)
            .iter()
            .map(|t| t.key.as_str())
            .collect::<Vec<_>>(),
        ["🇦", "🇧"]
    );
}

#[tokio::test]
async fn edits_reads_every_page_and_counts_only_the_senders_newest_first() {
    let s = setup().await;
    let edit = |id: &str, sender: &str, target: &str, body: &str, ts: u64| {
        json!({"type": "m.room.message", "event_id": id, "sender": sender, "origin_server_ts": ts,
               "room_id": A, "content": {"msgtype": "m.text", "body": format!("* {body}"),
               "m.new_content": {"msgtype": "m.text", "body": body},
               "m.relates_to": {"rel_type": "m.replace", "event_id": target}}})
    };
    let (alice, bob) = ("@alice:example.org", "@bob:example.org");
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(
            r"/relations/(%24|\$)notes(%3A|:)example.org/m\.replace",
        ))
        .and(matchers::query_param("from", "page-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": [
            edit("$a1", alice, "$notes:example.org", "first", 1),
        ]})))
        .with_priority(1)
        .mount(s.server.server())
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(
            r"/relations/(%24|\$)notes(%3A|:)example.org/m\.replace",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": [
            edit("$b", bob, "$notes:example.org", "bob's", 9),
            edit("$a3", alice, "$notes:example.org", "third", 3),
            edit("$elsewhere", alice, "$other:example.org", "another message's", 8),
            edit("$a2", alice, "$notes:example.org", "second", 2),
        ], "next_batch": "page-2"})))
        .with_priority(2)
        .mount(s.server.server())
        .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/(%24|\$)hidden"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"errcode": "M_FORBIDDEN", "error": "not for you"})),
        )
        .with_priority(1)
        .mount(s.server.server())
        .await;
    let a = s.client.get_room(room(A)).unwrap();
    let alice = OwnedUserId::try_from(alice).unwrap();
    let read = crate::dispatch::edits(&a, &owned_event_id!("$notes:example.org"), &alice)
        .await
        .unwrap();
    let read: Vec<(&str, &str)> = read
        .iter()
        .map(|e| (e.event.as_str(), e.edit.body.as_str()))
        .collect();
    assert_eq!(
        read,
        [("$a3", "third"), ("$a2", "second"), ("$a1", "first")],
        "the sender's, of this message, from both pages, the newest first"
    );
    assert!(
        crate::dispatch::edits(&a, &owned_event_id!("$hidden:example.org"), &alice)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn consume_takes_a_tap_away_only_with_the_power_to_redact_and_once() {
    let s = setup().await;
    let bot = s.fake.bot.clone();
    let power = |bot_level: i64| {
        let raw: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncStateEvent> =
            serde_json::from_value(json!({"type": "m.room.power_levels", "state_key": "",
                "sender": "@admin:example.org", "event_id": format!("$power-{bot_level}"),
                "origin_server_ts": 1,
                "content": {"users": {"@admin:example.org": 100, bot.clone(): bot_level}, "redact": 50}}))
            .unwrap();
        let create: matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncStateEvent> =
            serde_json::from_value(json!({"type": "m.room.create", "state_key": "",
                "sender": "@admin:example.org", "event_id": "$create", "origin_server_ts": 0,
                "content": {"creator": "@admin:example.org", "room_version": "10"}}))
            .unwrap();
        JoinedRoomBuilder::new(room(A)).add_state_bulk([create, raw])
    };
    let tap = owned_event_id!("$tap:example.org");
    let key = SendKey::new("test:consume", &tap);

    s.server.sync_room(&s.client, power(0)).await;
    let a = s.client.get_room(room(A)).unwrap();
    assert!(!consume(&a, &tap, &key).await);
    assert_eq!(s.fake.redacted(), Vec::<String>::new());

    s.server.sync_room(&s.client, power(50)).await;
    assert!(consume(&a, &tap, &key).await);
    assert!(consume(&a, &tap, &key).await, "handed over again");
    assert_eq!(
        s.fake.redacted(),
        ["$tap:example.org"],
        "one redaction, one transaction"
    );
}

// ── Posting with the bot's own key, hearing what was shown, reading buttons back, a refused
// edit, what the bot says a message shows ────────────────────────────────────────────────

impl Board {
    fn shows_buttons(&self, keys: &[&str]) {
        *self.keys.lock().unwrap() = Some(keys.iter().map(|k| k.to_string()).collect());
    }

    fn heard_showing(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.showing.lock().unwrap())
    }
}

impl Fake {
    /// The transaction IDs of what the server took, by type.
    fn txns(&self, kind: &str) -> Vec<String> {
        let mut txns = Vec::new();
        for (_, k, txn, content) in self.seen.lock().unwrap().iter() {
            if k == kind && content.get("_refused").is_none() && !txns.contains(txn) {
                txns.push(txn.clone());
            }
        }
        txns
    }
}

#[tokio::test]
async fn a_post_goes_with_the_key_it_is_given_and_the_bot_hears_when_it_shows_with_all_its_buttons()
{
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    let key = SendKey::stored("row-txn");
    assert!(live
        .show_as("screen", room(A), Show::default().keyed(key.clone()))
        .await
        .unwrap());
    assert_eq!(s.fake.txns("m.room.message"), ["row-txn"]);
    assert_eq!(
        s.fake.txns("m.reaction"),
        ["row-txn-buttons-0", "row-txn-buttons-1"]
    );
    let event = s.board.event("screen", A).unwrap();
    assert_eq!(s.board.heard_showing(), [(event.to_string(), true)]);

    // the bot's row tried again after a restart that cut it off: the same event, no second
    // post, no second button
    let live = s.live().await;
    assert!(live
        .show_as("screen", room(A), Show::anew(false).keyed(key))
        .await
        .unwrap());
    assert_eq!(s.fake.posts(), ["new: one"]);
    assert_eq!(s.fake.buttons().len(), 2);
    assert_eq!(
        s.board.posted.load(Ordering::SeqCst),
        2,
        "told again: the same event"
    );
    assert_eq!(s.board.event("screen", A).unwrap(), event);
    assert_eq!(s.board.heard_showing(), [(event.to_string(), true)]);

    // a button the server refuses: shown, not with all its buttons
    *s.fake.refuse_key.lock().unwrap() = Some("❌".to_owned());
    assert!(live
        .show_as("other", room(A), Show::default())
        .await
        .unwrap());
    let other = s.board.event("other", A).unwrap();
    assert_eq!(s.board.heard_showing(), [(other.to_string(), false)]);
    // while the server is away it is not out
    s.fake.down(true);
    s.board.says("two");
    assert!(!live
        .show_as("third", room(A), Show::default())
        .await
        .unwrap());
    assert!(s.board.heard_showing().is_empty());
}

#[tokio::test]
async fn an_edit_tells_its_event_and_reads_the_buttons_back_from_the_server_after_a_restart() {
    let s = setup().await;
    let live = s.live().await.reading_buttons_back();
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    let event = s.board.event("card:1", A).unwrap();
    s.board.heard_showing();
    // after a restart: other buttons and text; what is under the message is read back
    let live = s.live().await.reading_buttons_back();
    s.board.says("two");
    s.board.shows_buttons(&["✅", "🔁"]);
    assert!(live
        .show_as("card:1", room(A), Show::default())
        .await
        .unwrap());
    let edits = s.fake.edits();
    assert_eq!(edits.len(), 1);
    let edit = format!("$ev-{}", s.fake.txns("m.room.message")[1]);
    assert_eq!(*s.board.edited.lock().unwrap(), [(event.to_string(), edit)]);
    let buttons: Vec<String> = s
        .fake
        .reactions
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.target == event.as_str())
        .map(|r| r.key.clone())
        .collect();
    assert_eq!(buttons, ["✅", "🔁"], "❌ taken away, 🔁 added after ✅");
    assert_eq!(s.board.heard_showing(), [(event.to_string(), true)]);
    // a new text: the server is asked again, and a button it has that the bot did not know
    // of (a crash kept it from the bot) is taken away
    s.fake.holds_button(A, event.as_str(), "🗑");
    s.board.says("three");
    live.show("card:1", room(A)).await.unwrap();
    let buttons: Vec<String> = s
        .fake
        .reactions
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.target == event.as_str())
        .map(|r| r.key.clone())
        .collect();
    assert_eq!(buttons, ["✅", "🔁"]);
    assert_eq!(s.board.heard_showing(), [(event.to_string(), true)]);
    // the same again: nothing sent, still shown
    let sent = s.fake.seen.lock().unwrap().len();
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.seen.lock().unwrap().len(), sent);
    assert_eq!(s.board.heard_showing(), [(event.to_string(), true)]);
}

/// One view may ask for its buttons to be read back: after a restart, without it, the buttons
/// stay as they are; with it, a button the view no longer has is taken away.
#[tokio::test]
async fn a_view_reading_its_buttons_back_brings_them_in_line_after_a_restart() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    let event = s.board.event("card:1", A).unwrap();
    let buttons = || -> Vec<String> {
        s.fake
            .reactions
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.target == event.as_str())
            .map(|r| r.key.clone())
            .collect()
    };
    assert_eq!(buttons(), ["✅", "❌"]);
    // after a restart, ❌ is no longer wanted: left as it is, the buttons are not known
    let live = s.live().await;
    s.board.says("two");
    s.board.shows_buttons(&["✅"]);
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 1);
    assert_eq!(buttons(), ["✅", "❌"]);
    // after another restart, the view reads them back: ❌ goes, ✅ stays
    let live = s.live().await;
    s.board.read_back.store(true, Ordering::SeqCst);
    s.board.says("three");
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 2);
    assert_eq!(buttons(), ["✅"]);
    assert_eq!(
        s.board.heard_showing().last(),
        Some(&(event.to_string(), true))
    );
}

#[tokio::test]
async fn an_edit_refused_for_good_is_posted_anew() {
    let s = setup().await;
    let live = s.live().await.reposting_refused_edits();
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    let first = s.board.event("card:1", A).unwrap();
    s.fake.refuse_edits.store(true, Ordering::SeqCst);
    s.board.says("two");
    assert!(live
        .show_as("card:1", room(A), Show::default())
        .await
        .unwrap());
    assert_eq!(s.fake.posts(), ["new: one", "new: two"]);
    let second = s.board.event("card:1", A).unwrap();
    assert_ne!(second, first);
    assert_eq!(s.fake.buttons().len(), 4, "the new one has its buttons");
    // without it, the edit is given up
    let s = setup().await;
    let live = s.live().await;
    live.show("card:1", room(A)).await.unwrap();
    s.fake.refuse_edits.store(true, Ordering::SeqCst);
    s.board.says("two");
    assert!(!live
        .show_as("card:1", room(A), Show::default())
        .await
        .unwrap());
    assert_eq!(s.fake.posts().len(), 1);
}

#[tokio::test]
async fn a_message_the_bot_says_it_shows_is_not_edited_to_the_same_text_after_a_restart() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(
        s.fake.edits().len(),
        1,
        "the edit text differs from the post's"
    );
    let event = s.board.event("card:1", A).unwrap();
    // after a restart the bot says what it shows: the same text is no edit
    let live = s.live().await;
    live.know_shown(room(A), &event, &Message::plain("one"));
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 1);
    // without it, the first edit goes
    let live = s.live().await;
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 2);
}

/// A bot's own sender on an outbox it shares with its live messages: its rows say what to post
/// in `meta["says"]`; the live messages' rows go to [`Live`].
#[derive(Clone)]
struct BotSender {
    live: Live<Board>,
}

impl Sender for BotSender {
    async fn send(&self, room: &Room, row: &Row, retry: Retry) -> Sent {
        if Live::<Board>::owns(row) {
            return self.live.send(room, row, retry).await;
        }
        let Some(says) = row.meta["says"].as_str() else {
            return Sent::Failed("not the bot's row".to_owned());
        };
        match send::post_with(room, &Message::plain(says), &row.send_key(), retry).await {
            Ok(event) => Sent::Event(event),
            Err(error) => Sent::Error(error),
        }
    }

    async fn after_send(&self, room: &Room, row: &Row, event: &EventId) -> bool {
        match Live::<Board>::owns(row) {
            true => self.live.after_send(room, row, event).await,
            false => true,
        }
    }
}

#[tokio::test]
async fn a_row_of_the_bots_own_in_the_outbox_it_shares_goes_out_through_its_sender() {
    let s = setup().await;
    let outbox = Outbox::new(
        "bot",
        JsonStore::open(s.dir.path().join("bot.json")).unwrap(),
    )
    .with_policy(fast());
    let live = Live::new(s.client.clone(), s.board.clone(), outbox.clone());
    live.sent_by(BotSender { live: live.clone() });

    // the bot's own rows, ahead of the live message in its room and in another room
    for (key, room_id, says) in [("mine:1", A, "hello"), ("mine:2", B, "elsewhere")] {
        outbox
            .enqueue(Outgoing::later(key, room(room_id)).meta(json!({ "says": says })))
            .await
            .unwrap();
    }
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();

    assert_eq!(s.fake.posts(), ["hello", "new: one", "elsewhere"]);
    let rows = outbox.rows().await.unwrap();
    for key in ["mine:1", "mine:2"] {
        let row = rows.iter().find(|row| row.key == key).unwrap();
        assert_eq!(row.state, State::Sent, "{key}: {:?}", row.last_error);
    }
    assert!(s.board.event("card:1", A).is_some());

    // an edit of the live message: through the bot's sender too, nothing given up
    outbox
        .enqueue(Outgoing::later("mine:3", room(A)).meta(json!({ "says": "again" })))
        .await
        .unwrap();
    s.board.says("two");
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.posts(), ["hello", "new: one", "elsewhere", "again"]);
    assert_eq!(s.fake.edits().len(), 1);
    let rows = outbox.rows().await.unwrap();
    assert!(
        rows.iter().all(|row| row.state != State::Failed),
        "{rows:?}"
    );
}

#[tokio::test]
async fn an_edit_everywhere_says_per_room_whether_it_went_out_waits_or_its_message_is_gone() {
    let s = setup().await;
    let live = s.live().await;
    s.board.keeps("card:1", A, "$a");
    s.board.keeps("card:1", B, "$b");
    s.board.says("one");
    let edited = live.update_everywhere("card:1").await.unwrap();
    assert_eq!(
        sorted(edited),
        [
            (room(A).to_owned(), Edited::Out),
            (room(B).to_owned(), Edited::Out)
        ]
    );
    // the same text: nothing to send, out all the same
    let edited = live.update_everywhere("card:1").await.unwrap();
    assert!(edited.iter().all(|(_, e)| *e == Edited::Out), "{edited:?}");
    assert_eq!(s.fake.edits().len(), 2);

    s.board.says("two");
    s.fake.down(true);
    let edited = live.update_everywhere("card:1").await.unwrap();
    assert!(
        edited.iter().all(|(_, e)| *e == Edited::Waiting),
        "{edited:?}"
    );
    s.fake.down(false);

    // the server says the message is not there: gone, not tried again
    s.fake.edits_gone.store(true, Ordering::SeqCst);
    s.board.says("three");
    let edited = live.update_everywhere("card:1").await.unwrap();
    assert!(edited.iter().all(|(_, e)| *e == Edited::Gone), "{edited:?}");
    s.fake.edits_gone.store(false, Ordering::SeqCst);

    // refused otherwise: given up
    s.fake.refuse_edits.store(true, Ordering::SeqCst);
    s.board.says("four");
    let edited = live.update_everywhere("card:1").await.unwrap();
    assert!(
        edited.iter().all(|(_, e)| *e == Edited::GivenUp),
        "{edited:?}"
    );
}

fn sorted(mut edited: Vec<(OwnedRoomId, Edited)>) -> Vec<(OwnedRoomId, Edited)> {
    edited.sort_by(|a, b| a.0.cmp(&b.0));
    edited
}

/// The test bot's live messages, its edits keyed by their text.
#[derive(Clone, Default)]
struct KeyedByText(Board);

impl Source for KeyedByText {
    async fn shown(&self) -> Vec<Shown> {
        self.0.shown().await
    }
    async fn render(&self, id: &str, room: &RoomId, purpose: Purpose) -> Option<View> {
        let view = self.0.render(id, room, purpose).await?;
        let text = view.message().to_json(None)["body"].as_str()?.to_owned();
        Some(view.edit_key(SendKey::stored(format!("edit-{text}"))))
    }
    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) {
        self.0.posted(id, room, event).await
    }
}

#[tokio::test]
async fn an_edit_goes_with_the_key_its_view_gives() {
    let s = setup().await;
    s.board.keeps("card:1", A, "$a");
    let outbox = Outbox::new("live", MemoryStore::default()).with_policy(fast());
    let live = Live::new(s.client.clone(), KeyedByText(s.board.clone()), outbox);
    s.board.says("one");
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(s.fake.txns("m.room.message"), ["edit-one"]);
    // after a restart the same edit is the same event on the server
    let outbox = Outbox::new("live", MemoryStore::default()).with_policy(fast());
    let live = Live::new(s.client.clone(), KeyedByText(s.board.clone()), outbox);
    live.update("card:1", room(A)).await.unwrap();
    let tries: Vec<String> = s
        .fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|t| t.2.clone())
        .collect();
    assert_eq!(tries, ["edit-one", "edit-one"]);
    assert_eq!(s.fake.edits().len(), 1);
}

#[tokio::test]
async fn a_message_given_its_view_with_each_change_is_edited_to_it_once_per_text() {
    let s = setup().await;
    let live = Live::given("bars", s.client.clone());
    let event = owned_event_id!("$bar");
    let view = |text: &str| View::new(Message::plain(text));
    let at = |text: &str| vec![(room(A).to_owned(), event.clone(), view(text))];

    let edited = live.edit_to("bar", at("⏳ 45s")).await.unwrap();
    assert_eq!(edited, [(room(A).to_owned(), Edited::Out)]);
    live.edit_to("bar", at("⏳ 45s")).await.unwrap();
    live.edit_to("bar", at("⏳ 30s")).await.unwrap();
    let edits: Vec<String> = s.fake.edits().into_iter().map(|e| e.1).collect();
    assert_eq!(edits, ["⏳ 45s", "⏳ 30s"]);
    assert_eq!(s.fake.posts().len(), 0);

    // a failed edit is not tried again: the next change is the retry, nothing waits
    s.fake.refuse_edits.store(true, Ordering::SeqCst);
    let edited = live.edit_to("bar", at("⏳ 15s")).await.unwrap();
    assert_eq!(edited, [(room(A).to_owned(), Edited::GivenUp)]);
    s.fake.refuse_edits.store(false, Ordering::SeqCst);
    live.edit_to("bar", at("⏳ 0s")).await.unwrap();
    let edits: Vec<String> = s.fake.edits().into_iter().map(|e| e.1).collect();
    assert_eq!(edits, ["⏳ 45s", "⏳ 30s", "⏳ 0s"]);
    // what was given is not kept once nothing waits
    assert!(live.source().shown().await.is_empty());
    assert!(live.outbox().rows().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_message_that_is_gone_is_forgotten_whichever_way_its_edit_went() {
    let s = setup().await;
    let live = s.live().await;
    s.board.says("one");
    live.show("card:1", room(A)).await.unwrap();
    let event = s.board.event("card:1", A).unwrap();
    let known = |live: &Live<Board>| {
        let gone = live.inner.gone.lock().unwrap().len();
        let seen = live
            .inner
            .seen
            .lock()
            .unwrap()
            .contains_key(&(room(A).to_owned(), event.clone()));
        (gone, seen)
    };
    assert_eq!(known(&live), (0, true));

    // the message is gone: an edit through update, then one through show
    s.fake.edits_gone.store(true, Ordering::SeqCst);
    s.board.says("two");
    live.update("card:1", room(A)).await.unwrap();
    assert_eq!(known(&live), (0, false), "after update");
    s.board.says("three");
    live.show("card:1", room(A)).await.unwrap();
    assert_eq!(known(&live), (0, false), "after show");
    // and one a round of the bot's own found
    s.board.says("four");
    live.queue_edit("card:1", room(A)).await.unwrap();
    live.deliver().await.unwrap();
    assert_eq!(known(&live), (0, false), "after a round");
    assert_eq!(s.fake.edits().len(), 0, "none of them went out");
}

#[tokio::test]
async fn a_post_and_an_edit_the_bot_queued_itself_go_out_with_its_own_rows_in_one_round() {
    let s = setup().await;
    let outbox = Outbox::new(
        "bot",
        JsonStore::open(s.dir.path().join("bot.json")).unwrap(),
    )
    .with_policy(fast());
    let live = Live::new(s.client.clone(), s.board.clone(), outbox.clone());
    live.sent_by(BotSender { live: live.clone() });

    // the bot queues the live message's post under its own key, then a row of its own
    s.board.says("one");
    outbox
        .enqueue(post_row("mine:card", "card:1", room(A)))
        .await
        .unwrap();
    outbox
        .enqueue(Outgoing::later("mine:1", room(A)).meta(json!({ "says": "hello" })))
        .await
        .unwrap();
    let round = live.deliver().await.unwrap();
    assert!(round.failed.is_empty(), "{:?}", round.failed);
    assert_eq!(s.fake.posts(), ["new: one", "hello"]);
    let event = s
        .board
        .event("card:1", A)
        .expect("the bot heard of its post");
    assert_eq!(
        s.fake.buttons(),
        [
            (event.to_string(), "✅".to_owned()),
            (event.to_string(), "❌".to_owned())
        ]
    );

    // an edit it queued itself and a row of its own; the same edit again is none
    s.board.says("two");
    for row in [
        edit_row("card:1", room(A)),
        Outgoing::later("mine:2", room(A)).meta(json!({ "says": "again" })),
        edit_row("card:1", room(A)),
    ] {
        outbox.enqueue(row).await.unwrap();
    }
    let round = live.deliver().await.unwrap();
    assert!(round.failed.is_empty(), "{:?}", round.failed);
    assert_eq!(s.fake.posts(), ["new: one", "hello", "again"]);
    assert_eq!(
        s.fake.edits(),
        [(event.to_string(), "two".to_owned(), json!({}))]
    );
    assert_eq!(s.fake.buttons().len(), 2, "no buttons again");
    let rows = outbox.rows().await.unwrap();
    assert!(
        rows.iter().all(|row| row.state != State::Failed),
        "{rows:?}"
    );
}

/// A board that cannot say yet whether it may go out (a check against the server that failed)
/// while `unsure` is set.
#[derive(Clone, Default)]
struct NotYet(Board, Arc<std::sync::atomic::AtomicBool>);

impl NotYet {
    fn unsure(&self, unsure: bool) {
        self.1.store(unsure, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Source for NotYet {
    async fn shown(&self) -> Vec<Shown> {
        self.0.shown().await
    }
    async fn render(&self, id: &str, room: &RoomId, purpose: Purpose) -> Option<View> {
        self.0.render(id, room, purpose).await
    }
    async fn render_or_wait(
        &self,
        id: &str,
        room: &RoomId,
        purpose: Purpose,
    ) -> Result<Option<View>, String> {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the server could not say".to_owned());
        }
        Ok(self.render(id, room, purpose).await)
    }
    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) {
        self.0.posted(id, room, event).await
    }
}

#[tokio::test]
async fn a_message_whose_source_cannot_say_yet_waits_and_goes_out_once_it_can() {
    let s = setup().await;
    let outbox = Outbox::new(
        "live",
        JsonStore::open(s.dir.path().join("live.json")).unwrap(),
    )
    .with_policy(fast());
    let source = NotYet(s.board.clone(), Arc::default());
    let live = Live::new(s.client.clone(), source.clone(), outbox);
    s.board.says("first");
    live.show("screen", room(A)).await.unwrap();
    let event = s.board.event("screen", A).unwrap();

    // an edit and a post while the source cannot say: neither goes out, neither is dropped
    source.unsure(true);
    s.board.says("second");
    live.update("screen", room(A)).await.unwrap();
    live.show("other", room(B)).await.unwrap();
    assert_eq!(s.fake.edits().len(), 0);
    assert_eq!(s.fake.posts().len(), 1);

    source.unsure(false);
    live.deliver().await.unwrap();
    let edits = s.fake.edits();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert_eq!(edits[0].0, event.to_string());
    assert_eq!(s.fake.posts().len(), 2);
    assert!(s.board.event("other", B).is_some());
    live.deliver().await.unwrap();
    assert_eq!(s.fake.edits().len(), 1);
    assert_eq!(s.fake.posts().len(), 2);
}
