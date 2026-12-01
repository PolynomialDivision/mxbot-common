//! The outbox against the SDK's mock homeserver; a restart is the store dropped and opened
//! again from its file.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use matrix_sdk::{
    config::RequestConfig,
    ruma::{events::room::MediaSource, mxc_uri, room_id, OwnedMxcUri, RoomId},
};
use serde_json::{json, Value};
use wiremock::{matchers, Mock, Request, Respond, ResponseTemplate};

use super::{json::JsonStore, *};
use crate::{
    format::{Message, Text},
    testing::MatrixMockServer,
};

const A: &str = "!a:example.org";
const B: &str = "!b:example.org";

/// How the fake homeserver answers a message send.
#[derive(Clone, Debug)]
enum Answer {
    Ok,
    Status(u16, &'static str),
    /// Answer only after this long (a request that never comes back).
    Hang(Duration),
}

/// What it received, and how it answers: the same event for the same transaction ID, as a
/// homeserver does.
#[derive(Clone, Default)]
struct Fake {
    answer: Arc<Mutex<Option<Answer>>>,
    /// Bodies containing this text are refused for good (403).
    refuse: Arc<Mutex<Option<String>>>,
    /// Rooms that answer 503.
    down_rooms: Arc<Mutex<Vec<String>>>,
    seen: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl Fake {
    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = Some(answer);
    }
    fn seen(&self) -> Vec<(String, String, Value)> {
        self.seen.lock().unwrap().clone()
    }
    fn bodies(&self) -> Vec<String> {
        self.seen()
            .iter()
            .map(|(_, _, v)| v["body"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

impl Respond for Fake {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let parts: Vec<&str> = request.url.path().split('/').collect();
        let at = parts.iter().position(|p| *p == "send").unwrap();
        let room = parts[at - 1].replace("%21", "!").replace("%3A", ":");
        let txn = parts[at + 2].to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .push((room.clone(), txn.clone(), body.clone()));
        let event = json!({ "event_id": format!("$ev-{txn}") });
        if let Some(refused) = &*self.refuse.lock().unwrap() {
            if body.to_string().contains(refused.as_str()) {
                return ResponseTemplate::new(403)
                    .set_body_json(json!({ "errcode": "M_FORBIDDEN", "error": "no" }));
            }
        }
        if self.down_rooms.lock().unwrap().contains(&room) {
            return ResponseTemplate::new(503)
                .set_body_json(json!({ "errcode": "M_UNKNOWN", "error": "restarting" }));
        }
        match self.answer.lock().unwrap().clone().unwrap_or(Answer::Ok) {
            Answer::Ok => ResponseTemplate::new(200).set_body_json(event),
            Answer::Status(status, errcode) => ResponseTemplate::new(status)
                .set_body_json(json!({ "errcode": errcode, "error": "no" })),
            Answer::Hang(delay) => ResponseTemplate::new(200)
                .set_body_json(event)
                .set_delay(delay),
        }
    }
}

struct Setup {
    server: MatrixMockServer,
    client: Client,
    fake: Fake,
    dir: tempfile::TempDir,
}

/// A mock homeserver with the bot joined to the unencrypted rooms A and B, its sends
/// answered by [`Fake`]; requests time out after `timeout`.
async fn setup(timeout: Duration) -> Setup {
    let server = MatrixMockServer::new().await;
    let client = server
        .client_builder()
        .on_builder(move |b| {
            b.request_config(RequestConfig::new().disable_retry().timeout(timeout))
        })
        .build()
        .await;
    server.mock_room_state_encryption().plain().mount().await;
    for room in [A, B] {
        server
            .sync_joined_room(&client, &RoomId::parse(room).unwrap())
            .await;
    }
    let fake = Fake::default();
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(r"/send/m\.room\.message/"))
        .respond_with(fake.clone())
        .mount(server.server())
        .await;
    Setup {
        server,
        client,
        fake,
        dir: tempfile::tempdir().unwrap(),
    }
}

/// One try per round, no pause between rounds.
fn fast() -> Policy {
    Policy {
        retry: Retry::default().attempts(1),
        backoff: Duration::ZERO,
        ..Policy::default()
    }
}

impl Setup {
    fn path(&self) -> PathBuf {
        self.dir.path().join("outbox.json")
    }
    fn outbox(&self) -> Outbox<JsonStore> {
        Outbox::new("test outbox", JsonStore::open(self.path()).unwrap())
            .with_policy(fast())
            .with_files(self.dir.path().join("files"))
    }
}

fn text(body: &str) -> Message {
    Message::text(Text::new().push(body))
}

fn out(key: &str, room: &str, body: &str) -> Outgoing {
    Outgoing::new(key, &RoomId::parse(room).unwrap(), &text(body))
}

#[tokio::test]
async fn a_send_a_stop_interrupted_goes_again_with_its_transaction_id() {
    let s = setup(Duration::from_secs(30)).await;
    let outbox = s.outbox();
    assert!(outbox.enqueue(out("k", A, "hello")).await.unwrap());
    // the homeserver has the request, the answer never comes: the bot stops meanwhile
    s.fake.answer(Answer::Hang(Duration::from_secs(20)));
    let stopped = tokio::time::timeout(Duration::from_millis(500), outbox.deliver(&s.client)).await;
    assert!(stopped.is_err(), "the round was cut off");
    drop(outbox);

    let again = s.outbox();
    assert_eq!(again.rows().await.unwrap()[0].state, State::Sending);
    assert_eq!(again.reconcile().await.unwrap(), 1);
    s.fake.answer(Answer::Ok);
    let round = again.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);

    let seen = s.fake.seen();
    assert_eq!(seen.len(), 2, "two attempts");
    assert_eq!(
        seen[0].1, seen[1].1,
        "one transaction ID across both: one event"
    );
    assert_eq!(
        round.sent[0].1.as_str(),
        format!("$ev-{}", seen[0].1),
        "the event the homeserver has for it"
    );
    let row = &again.rows().await.unwrap()[0];
    assert_eq!(row.state, State::Sent);
    assert!(row.content.is_none(), "the text is not kept once sent");
    let on_disk = std::fs::read_to_string(s.path()).unwrap();
    assert!(!on_disk.contains("hello"), "{on_disk}");
    assert!(again.deliver(&s.client).await.unwrap().sent.is_empty());
    assert_eq!(s.fake.seen().len(), 2);
}

#[tokio::test]
async fn rows_wait_while_the_server_is_away_and_go_out_in_queue_order_per_room() {
    let s = setup(Duration::from_millis(300)).await;
    let outbox = s.outbox();
    for (key, body) in [("1", "one"), ("2", "two"), ("3", "three")] {
        outbox.enqueue(out(key, A, body)).await.unwrap();
    }
    outbox.enqueue(out("4", B, "four")).await.unwrap();

    // a homeserver restart: the head of each room is tried, the rest waits behind it
    s.fake.answer(Answer::Status(503, "M_UNKNOWN"));
    let round = outbox.deliver(&s.client).await.unwrap();
    assert!(round.sent.is_empty() && round.failed.is_empty());
    assert_eq!(round.waiting, 4);
    assert_eq!(s.fake.bodies(), ["one", "four"]);
    // no network (requests time out): the same
    s.fake.answer(Answer::Hang(Duration::from_secs(5)));
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.waiting, 4);
    assert!(round.error.is_some());
    let rows = outbox.rows().await.unwrap();
    assert_eq!(rows[0].attempts, 2);
    assert_eq!(rows[1].attempts, 0, "rows behind the head are not tried");

    s.fake.answer(Answer::Ok);
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 4);
    assert_eq!(round.waiting, 0);
    let after: Vec<String> = s.fake.bodies()[4..].to_vec();
    let in_a: Vec<&String> = after.iter().filter(|b| *b != "four").collect();
    assert_eq!(in_a, ["one", "two", "three"], "queue order in room A");
    // the waits survived a restart of the store too (the rows were on disk all along)
    assert_eq!(s.outbox().backlog().await.unwrap().0, 0);
}

#[tokio::test]
async fn a_row_waits_after_a_restart_while_the_server_is_away() {
    let s = setup(Duration::from_millis(300)).await;
    let outbox = s.outbox();
    outbox.enqueue(out("k", A, "late")).await.unwrap();
    s.fake.answer(Answer::Status(502, "M_UNKNOWN"));
    outbox.deliver(&s.client).await.unwrap();
    drop(outbox);
    let again = s.outbox();
    again.reconcile().await.unwrap();
    s.fake.answer(Answer::Ok);
    let round = again.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    let seen = s.fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].1, seen[1].1);
}

#[tokio::test]
async fn a_refusal_ends_as_failed_once_and_does_not_block_the_next_row() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    *s.fake.refuse.lock().unwrap() = Some("refused".into());
    outbox.enqueue(out("1", A, "refused")).await.unwrap();
    outbox.enqueue(out("2", A, "next")).await.unwrap();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.failed.len(), 1);
    assert_eq!(round.failed[0].key, "1");
    assert!(round.failed[0]
        .last_error
        .as_deref()
        .unwrap()
        .contains("403"));
    assert_eq!(round.sent.len(), 1);
    assert_eq!(round.sent[0].0.key, "2");
    // reported once: the next round neither tries nor reports it
    let round = outbox.deliver(&s.client).await.unwrap();
    assert!(round.failed.is_empty() && round.sent.is_empty());
    assert_eq!(s.fake.seen().len(), 2);
    let failed = &outbox.rows().await.unwrap()[0];
    assert_eq!(failed.state, State::Failed);
    assert!(failed.content.is_some(), "kept for a look, for keep_failed");
}

#[tokio::test]
async fn a_room_the_bot_left_fails_its_rows_and_an_unknown_room_holds_them() {
    let s = setup(Duration::from_secs(5)).await;
    s.server
        .sync_room(
            &s.client,
            matrix_sdk_test::LeftRoomBuilder::new(room_id!("!gone:example.org")),
        )
        .await;
    let outbox = s.outbox();
    outbox
        .enqueue(out("gone", "!gone:example.org", "x"))
        .await
        .unwrap();
    outbox
        .enqueue(out("later", "!later:example.org", "y"))
        .await
        .unwrap();
    outbox.enqueue(out("here", A, "z")).await.unwrap();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.failed.len(), 1);
    assert_eq!(round.failed[0].key, "gone");
    assert_eq!(round.sent.len(), 1);
    assert_eq!(round.waiting, 1);
    let later = outbox
        .rows()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.key == "later")
        .unwrap();
    assert_eq!(
        (later.state, later.attempts),
        (State::Pending, 0),
        "waiting is not a try"
    );
}

#[tokio::test]
async fn one_dedup_key_is_one_event() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    assert!(outbox.enqueue(out("same", A, "first")).await.unwrap());
    assert!(!outbox.enqueue(out("same", A, "second")).await.unwrap());
    outbox.deliver(&s.client).await.unwrap();
    // after it was sent, and after a restart, too
    assert!(!s.outbox().enqueue(out("same", A, "third")).await.unwrap());
    s.outbox().deliver(&s.client).await.unwrap();
    assert_eq!(s.fake.bodies(), ["first"]);
}

#[tokio::test]
async fn the_backlog_and_the_oldest_rows_age_are_in_the_status_file() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = Outbox::new("outbox status test", JsonStore::open(s.path()).unwrap());
    outbox.enqueue(out("1", A, "a")).await.unwrap();
    outbox.enqueue(out("2", B, "b")).await.unwrap();
    let file = s.dir.path().join("status.json");
    crate::status::write(&file, "test-bot").await.unwrap();
    let status: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let queue = status["queues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == "outbox status test")
        .cloned()
        .unwrap();
    assert_eq!(queue["pending"], 2);
    assert!(queue["oldest_age_s"].as_u64().is_some(), "{queue}");
    outbox.deliver(&s.client).await.unwrap();
    crate::status::write(&file, "test-bot").await.unwrap();
    let status: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let queue = status["queues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == "outbox status test")
        .cloned()
        .unwrap();
    assert_eq!(queue["pending"], 0);
    assert!(queue["oldest_age_s"].is_null());
}

#[tokio::test]
async fn a_file_waits_next_to_the_store_and_is_uploaded_when_its_row_goes() {
    let s = setup(Duration::from_secs(5)).await;
    s.server
        .mock_authenticated_media_config()
        .ok_default()
        .mount()
        .await;
    s.server
        .mock_upload()
        .ok(mxc_uri!("mxc://example.org/plan"))
        .mount()
        .await;
    let outbox = s.outbox();
    let attachment = Arc::new(Attachment::new(
        "plan.pdf",
        mime::APPLICATION_PDF,
        b"%PDF-1.7".to_vec(),
    ));
    let file = Message::file(Arc::clone(&attachment));
    outbox
        .enqueue(Outgoing::new("plan", room_id!("!a:example.org"), &file))
        .await
        .unwrap();
    let files = s.dir.path().join("files");
    assert_eq!(std::fs::read_dir(&files).unwrap().count(), 1);
    drop(outbox);
    let round = s.outbox().deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    let sent = &s.fake.seen()[0].2;
    let uri: OwnedMxcUri = mxc_uri!("mxc://example.org/plan").to_owned();
    assert_eq!(*sent, file.to_json(Some(MediaSource::Plain(uri))));
    assert_eq!(
        std::fs::read_dir(&files).unwrap().count(),
        0,
        "the bytes go once sent"
    );
    // what they were is still known
    let kept = s.outbox().rows().await.unwrap()[0].file.clone().unwrap();
    assert!(kept.holds(b"%PDF-1.7"));
    assert!(!kept.holds(b"%PDF-1.6"));
}

#[tokio::test]
async fn sent_rows_do_not_pile_up() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox =
        Outbox::new("test outbox", JsonStore::open(s.path()).unwrap()).with_policy(Policy {
            max_sent: 2,
            ..fast()
        });
    for n in 0..5 {
        outbox.enqueue(out(&n.to_string(), A, "x")).await.unwrap();
        outbox.deliver(&s.client).await.unwrap();
    }
    let rows = outbox.rows().await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r.state == State::Sent));
}

#[tokio::test]
async fn a_newer_or_broken_file_is_refused_not_emptied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("outbox.json");
    std::fs::write(&path, r#"{"version": 2, "next_id": 1, "rows": []}"#).unwrap();
    assert!(JsonStore::open(&path).is_err());
    std::fs::write(&path, "{").unwrap();
    assert!(JsonStore::open(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_writes_in_the_callers_transaction_and_survives_a_restart() {
    use super::sqlite::{self, SqliteStore};
    static MIGRATIONS: &crate::sqlite::Migrations = &[(1, sqlite::SCHEMA)];
    let s = setup(Duration::from_secs(5)).await;
    let path = s.dir.path().join("bot.sqlite3");
    let db = crate::sqlite::Db::open(&path, MIGRATIONS, Default::default())
        .await
        .unwrap();
    db.with(|c| {
        // a decision that is rolled back takes its message with it
        let tx = c.transaction()?;
        sqlite::enqueue(&tx, &out("undone", A, "never"))?;
        drop(tx);
        let tx = c.transaction()?;
        assert!(sqlite::enqueue(&tx, &out("done", A, "decided"))?);
        assert!(!sqlite::enqueue(&tx, &out("done", A, "again"))?);
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    drop(db);
    let db = crate::sqlite::Db::open(&path, MIGRATIONS, Default::default())
        .await
        .unwrap();
    let outbox = Outbox::new("test outbox", SqliteStore(db.clone())).with_policy(fast());
    assert_eq!(outbox.backlog().await.unwrap().0, 1);
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    assert_eq!(s.fake.bodies(), ["decided"]);
    let row = db.with(|c| sqlite::by_key(c, "done")).unwrap().unwrap();
    assert_eq!(row.state, State::Sent);
    assert!(row.content.is_none());
}

#[tokio::test]
async fn a_row_older_than_max_age_is_given_up_not_posted() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox =
        Outbox::new("test outbox", JsonStore::open(s.path()).unwrap()).with_policy(Policy {
            max_age: Some(Duration::from_secs(3600)),
            ..fast()
        });
    outbox.enqueue(out("old", A, "stale")).await.unwrap();
    outbox
        .enqueue(out("waits", "!later:example.org", "stale too"))
        .await
        .unwrap();
    for mut row in outbox.rows().await.unwrap() {
        row.created_at -= 7200;
        outbox.store().update(&row).unwrap();
    }
    outbox.enqueue(out("new", A, "fresh")).await.unwrap();
    let round = outbox.deliver(&s.client).await.unwrap();
    let failed: Vec<&str> = round.failed.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(failed, ["old", "waits"]);
    assert_eq!(s.fake.bodies(), ["fresh"]);
}

#[test]
fn the_pause_doubles_up_to_its_cap() {
    let policy = Policy::default();
    assert_eq!(policy.pause(1), Duration::from_secs(30));
    assert_eq!(policy.pause(2), Duration::from_secs(60));
    assert_eq!(policy.pause(30), Duration::from_secs(3600));
}

// ── Changing a waiting row, cancelling it, groups, rows made when they go out, follow-ups ──

/// A [`Sender`] for rows made when they go out: renders `meta.body`, or answers as `answer`
/// says; what it was asked for is in `asked`.
#[derive(Default)]
struct Render {
    asked: Mutex<Vec<String>>,
    /// The follow-ups done: (key, event, meta); the next one fails while `steps_fail`.
    steps: Mutex<Vec<(String, String, Value)>>,
    steps_fail: Mutex<bool>,
    /// Per key: not needed, a reason that may pass, or one that stays.
    answer: Mutex<HashMap<String, &'static str>>,
    /// Cancel this key while sending (another task does, while the round runs).
    cancels: Mutex<Option<(Outbox<JsonStore>, String)>>,
}

impl Sender for Render {
    async fn send(&self, room: &Room, row: &Row, retry: Retry) -> Sent {
        self.asked.lock().unwrap().push(row.key.clone());
        let cancels = self.cancels.lock().unwrap().take();
        if let Some((outbox, key)) = cancels {
            assert_eq!(outbox.cancel(&key).await.unwrap(), Change::Made);
        }
        let answer = self.answer.lock().unwrap().get(&row.key).copied();
        match answer {
            Some("not needed") => return Sent::NotNeeded,
            Some("delivered") => return Sent::Delivered,
            Some("later") => return Sent::Later("the bot's database is busy".into()),
            Some("gone") => return Sent::Failed("what it says is gone".into()),
            _ => {}
        }
        let body = row.meta["body"].as_str().unwrap_or_default().to_owned();
        match crate::send::post_with(room, &text(&body), &row.send_key(), retry).await {
            Ok(event_id) => Sent::Event(event_id),
            Err(e) => Sent::Error(e),
        }
    }

    async fn after_send(&self, _room: &Room, row: &Row, event_id: &EventId) -> bool {
        self.asked
            .lock()
            .unwrap()
            .push(format!("after {}", row.key));
        if *self.steps_fail.lock().unwrap() {
            return false;
        }
        self.steps
            .lock()
            .unwrap()
            .push((row.key.clone(), event_id.to_string(), row.meta.clone()));
        true
    }
}

fn later(key: &str, room: &str, body: &str) -> Outgoing {
    Outgoing::later(key, &RoomId::parse(room).unwrap()).meta(json!({ "body": body }))
}

#[tokio::test]
async fn a_waiting_row_is_replaced_until_it_was_tried_then_the_answer_says_why_not() {
    let s = setup(Duration::from_millis(300)).await;
    let outbox = s.outbox();
    outbox.enqueue(out("k", A, "first")).await.unwrap();
    assert_eq!(
        outbox.replace(out("k", A, "corrected")).await.unwrap(),
        Change::Made
    );
    assert_eq!(
        outbox.replace(out("none", A, "x")).await.unwrap(),
        Change::NoRow
    );
    // tried once and timed out: it may be in the room already, so it is not changed
    s.fake.answer(Answer::Hang(Duration::from_secs(5)));
    outbox.deliver(&s.client).await.unwrap();
    let Change::TooLate(row) = outbox.replace(out("k", A, "again")).await.unwrap() else {
        panic!("a tried row was replaced");
    };
    assert_eq!((row.state, row.attempts), (State::Pending, 1));
    s.fake.answer(Answer::Ok);
    outbox.deliver(&s.client).await.unwrap();
    assert_eq!(s.fake.bodies(), ["corrected", "corrected"]);
    // sent: the answer has its event, to edit instead
    let Change::TooLate(row) = outbox.replace(out("k", A, "late")).await.unwrap() else {
        panic!("a sent row was replaced");
    };
    assert_eq!(row.state, State::Sent);
    assert_eq!(
        row.event_id.unwrap().as_str(),
        format!("$ev-{}", s.fake.seen()[1].1)
    );
    assert_eq!(s.fake.bodies().len(), 2, "nothing more went out");
}

#[tokio::test]
async fn a_row_being_sent_is_not_replaced_or_cancelled() {
    let s = setup(Duration::from_secs(30)).await;
    let outbox = s.outbox();
    outbox.enqueue(out("k", A, "hello")).await.unwrap();
    s.fake.answer(Answer::Hang(Duration::from_secs(20)));
    let round = outbox.deliver(&s.client);
    let other = outbox.clone();
    let check = async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let replaced = other.replace(out("k", A, "changed")).await.unwrap();
        let cancelled = other.cancel("k").await.unwrap();
        (replaced, cancelled)
    };
    let (_, (replaced, cancelled)) = tokio::join!(
        tokio::time::timeout(Duration::from_millis(600), round),
        check
    );
    for change in [replaced, cancelled] {
        let Change::TooLate(row) = change else {
            panic!("a row being sent was changed: {change:?}");
        };
        assert_eq!(row.state, State::Sending);
    }
}

#[tokio::test]
async fn a_cancelled_row_is_not_sent_not_a_failure_and_its_key_stays_taken() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    outbox.enqueue(out("k", A, "never")).await.unwrap();
    outbox.enqueue(out("next", A, "after")).await.unwrap();
    assert_eq!(outbox.cancel("k").await.unwrap(), Change::Made);
    assert_eq!(outbox.backlog().await.unwrap().0, 1);
    let round = outbox.deliver(&s.client).await.unwrap();
    assert!(round.failed.is_empty() && round.cancelled.is_empty());
    assert_eq!(s.fake.bodies(), ["after"]);
    let row = outbox.rows().await.unwrap().remove(0);
    assert_eq!(row.state, State::Cancelled);
    assert!(row.content.is_none(), "the text goes with it");
    assert!(!outbox.enqueue(out("k", A, "again")).await.unwrap());
    assert!(matches!(
        outbox.cancel("k").await.unwrap(),
        Change::TooLate(_)
    ));
}

#[tokio::test]
async fn a_row_cancelled_while_the_round_runs_is_not_sent() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    outbox.enqueue(later("first", A, "one")).await.unwrap();
    outbox.enqueue(out("second", A, "two")).await.unwrap();
    let render = Render::default();
    *render.cancels.lock().unwrap() = Some((outbox.clone(), "second".into()));
    let round = outbox.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    assert_eq!(s.fake.bodies(), ["one"], "the round had read it before");
}

#[tokio::test]
async fn a_row_made_when_it_goes_out_asks_the_sender_with_its_transaction_id() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    for (key, body) in [("a", "made late"), ("b", "x"), ("c", "y"), ("d", "z")] {
        outbox.enqueue(later(key, B, body)).await.unwrap();
    }
    let render = Render::default();
    render.answer.lock().unwrap().extend([
        ("b".to_owned(), "not needed"),
        ("c".to_owned(), "gone"),
        ("d".to_owned(), "delivered"),
    ]);
    let round = outbox.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(s.fake.bodies(), ["made late"]);
    let txn = &outbox.rows().await.unwrap()[0].txn;
    assert_eq!(s.fake.seen()[0].1, txn.as_str(), "sent under the row's ID");
    let keys = |rows: &[Row]| rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&round.cancelled), ["b"]);
    assert_eq!(keys(&round.failed), ["c"]);
    assert_eq!(
        keys(&round.delivered),
        ["d"],
        "it sent itself, no event to keep"
    );
    assert_eq!(round.sent.len(), 1);
    let states: Vec<State> = outbox
        .rows()
        .await
        .unwrap()
        .iter()
        .map(|r| r.state)
        .collect();
    assert_eq!(
        states,
        [State::Sent, State::Cancelled, State::Failed, State::Sent]
    );
    assert!(outbox.rows().await.unwrap()[3].event_id.is_none());

    // a reason of the bot's that may pass: a try counted, the room waits behind it
    outbox.enqueue(later("e", A, "e")).await.unwrap();
    outbox.enqueue(later("f", A, "f")).await.unwrap();
    render
        .answer
        .lock()
        .unwrap()
        .insert("e".to_owned(), "later");
    let round = outbox.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(round.waiting, 2);
    assert!(round.error.unwrap().contains("busy"));
    let e = outbox
        .rows()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.key == "e")
        .unwrap();
    assert_eq!((e.state, e.attempts), (State::Pending, 1));

    // without a sender such a row cannot go out (e and f were due again, too)
    outbox.enqueue(later("g", B, "g")).await.unwrap();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(keys(&round.failed), ["e", "f", "g"]);
    assert_eq!(s.fake.bodies().len(), 1, "f never went");
}

#[tokio::test]
async fn a_group_is_done_once_every_row_is_and_then_goes_as_a_whole() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    for (key, room) in [("n1", A), ("n2", B)] {
        outbox
            .enqueue(out(key, room, key).group("notice:7"))
            .await
            .unwrap();
    }
    outbox.enqueue(out("other", A, "o")).await.unwrap();
    assert!(!outbox.group_done("notice:7").await.unwrap());
    assert!(!outbox.remove_group("notice:7").await.unwrap());
    s.fake.down_rooms.lock().unwrap().push(B.to_owned());
    outbox.deliver(&s.client).await.unwrap();
    assert!(!outbox.group_done("notice:7").await.unwrap(), "n2 waits");
    s.fake.down_rooms.lock().unwrap().clear();
    outbox.deliver(&s.client).await.unwrap();
    assert!(outbox.group_done("notice:7").await.unwrap());
    assert!(outbox.remove_group("notice:7").await.unwrap());
    let left: Vec<String> = outbox
        .rows()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(left, ["other"]);
    assert!(outbox.group_done("no such group").await.unwrap());
}

#[tokio::test]
async fn a_follow_up_comes_right_after_its_send_and_again_after_a_restart_until_done() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = s.outbox();
    let buttons = json!({ "body": "question", "buttons": ["✅", "❌"] });
    outbox
        .enqueue(later("q", A, "question").follow_up().meta(buttons.clone()))
        .await
        .unwrap();
    outbox.enqueue(later("next", A, "next")).await.unwrap();
    let render = Render::default();
    // the step fails (or the bot stops before it is done)
    *render.steps_fail.lock().unwrap() = true;
    let round = outbox.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(round.sent.len(), 2);
    assert_eq!(
        *render.asked.lock().unwrap(),
        ["q", "after q", "next"],
        "the step before the next row of the room"
    );
    drop(outbox);

    let again = s.outbox();
    again.reconcile().await.unwrap();
    *render.steps_fail.lock().unwrap() = false;
    let round = again.deliver_with(&s.client, &render).await.unwrap();
    assert!(round.sent.is_empty(), "nothing sent again");
    let steps = render.steps.lock().unwrap().clone();
    assert_eq!(steps.len(), 1);
    assert_eq!((steps[0].0.as_str(), &steps[0].2), ("q", &buttons));
    assert_eq!(steps[0].1, format!("$ev-{}", s.fake.seen()[0].1));
    assert_eq!(s.fake.bodies().len(), 2);
    // done: once per start, and not after the next one (nor by another outbox on the store)
    again.deliver_with(&s.client, &render).await.unwrap();
    s.outbox().deliver_with(&s.client, &render).await.unwrap();
    drop(again);
    let third = s.outbox();
    third.reconcile().await.unwrap();
    third.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(render.steps.lock().unwrap().len(), 1);
    let row = third.rows().await.unwrap().remove(0);
    assert!(row.acked && row.meta.is_null());
    assert!(third.ack("q").await.unwrap(), "done before counts");
    assert!(!third.ack("next").await.unwrap(), "no step to acknowledge");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_replaces_cancels_and_acknowledges_in_the_callers_transaction() {
    use super::sqlite::{self, SqliteStore};
    static MIGRATIONS: &crate::sqlite::Migrations = &[(1, sqlite::SCHEMA)];
    let s = setup(Duration::from_secs(5)).await;
    let db = crate::sqlite::Db::open(
        &s.dir.path().join("bot.sqlite3"),
        MIGRATIONS,
        Default::default(),
    )
    .await
    .unwrap();
    db.with(|c| {
        let tx = c.transaction()?;
        sqlite::enqueue(&tx, &later("deal", A, "3,99 €").group("g").follow_up())?;
        sqlite::enqueue(&tx, &out("drop", A, "never"))?;
        tx.commit()?;
        // a change rolled back changes nothing
        let tx = c.transaction()?;
        assert_eq!(sqlite::cancel(&tx, "drop")?, Change::Made);
        drop(tx);
        let tx = c.transaction()?;
        assert_eq!(
            sqlite::replace(&tx, &later("deal", A, "2,99 €"))?,
            Change::Made
        );
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    let outbox = Outbox::new("test outbox", SqliteStore(db.clone())).with_policy(fast());
    let render = Render::default();
    let round = outbox.deliver_with(&s.client, &render).await.unwrap();
    assert_eq!(s.fake.bodies(), ["2,99 €", "never"]);
    let row = &round.sent[0].0;
    assert_eq!((row.group.as_deref(), row.follow_up), (Some("g"), true));
    assert_eq!(render.steps.lock().unwrap().len(), 1, "its step was done");
    // as if it were not: acknowledged in the caller's transaction
    db.with(|c| {
        c.execute(
            "UPDATE mxbot_outbox SET acked = 0 WHERE dedup_key = 'deal'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    db.with(|c| {
        assert!(matches!(
            sqlite::replace(c, &later("deal", A, "1,99 €"))?,
            Change::TooLate(row) if row.state == State::Sent
        ));
        assert_eq!(sqlite::cancel(c, "none")?, Change::NoRow);
        let tx = c.transaction()?;
        assert!(sqlite::ack(&tx, "deal")?);
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    let row = db.with(|c| sqlite::by_key(c, "deal")).unwrap().unwrap();
    assert!(row.acked && row.meta.is_null());
    assert!(outbox.group_done("g").await.unwrap());
}

// ── Redactions; keeping nothing once done ───────────────────────────────────

/// How the fake homeserver answers redactions: per event, the answers to give in turn (then
/// 200); every try as (room, event, transaction ID, reason).
#[derive(Clone, Default)]
struct Redactions {
    answers: Arc<Mutex<std::collections::HashMap<String, Vec<Refusal>>>>,
    seen: Arc<Mutex<Vec<RedactionTry>>>,
}

/// A status and an error code.
type Refusal = (u16, &'static str);
/// (room, event, transaction ID, reason).
type RedactionTry = (String, String, String, Value);

impl Respond for Redactions {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let parts: Vec<&str> = request.url.path().split('/').collect();
        let at = parts.iter().position(|p| *p == "redact").unwrap();
        let room = parts[at - 1].replace("%21", "!").replace("%3A", ":");
        let event = parts[at + 1].replace("%24", "$").replace("%3A", ":");
        let txn = parts[at + 2].to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .push((room, event.clone(), txn.clone(), body["reason"].clone()));
        let mut answers = self.answers.lock().unwrap();
        match answers.get_mut(&event).filter(|a| !a.is_empty()) {
            Some(queue) => {
                let (status, errcode) = queue.remove(0);
                ResponseTemplate::new(status)
                    .set_body_json(json!({ "errcode": errcode, "error": "no" }))
            }
            None => ResponseTemplate::new(200)
                .set_body_json(json!({ "event_id": format!("$redaction-{txn}") })),
        }
    }
}

fn memory(policy: Policy) -> Outbox<memory::MemoryStore> {
    Outbox::new("test outbox", memory::MemoryStore::default()).with_policy(policy)
}

fn redaction(key: &str, room: &str, event: &str) -> Outgoing {
    Outgoing::redaction(
        key,
        &RoomId::parse(room).unwrap(),
        &OwnedEventId::try_from(event).unwrap(),
        Some("tidied"),
    )
}

#[tokio::test]
async fn a_redaction_stands_alone_is_tried_again_after_a_refusal_and_is_done_when_the_event_is_gone(
) {
    let s = setup(Duration::from_secs(5)).await;
    let redactions = Redactions::default();
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(r"/redact/"))
        .respond_with(redactions.clone())
        .mount(s.server.server())
        .await;
    redactions.answers.lock().unwrap().extend([
        ("$refused:x".to_owned(), vec![(403, "M_FORBIDDEN")]),
        ("$gone:x".to_owned(), vec![(404, "M_NOT_FOUND")]),
    ]);
    // a message that waits for a room that is away, and three redactions behind it
    s.fake.down_rooms.lock().unwrap().push(A.to_owned());
    let outbox = memory(Policy {
        max_attempts: None,
        ..fast()
    });
    outbox.enqueue(out("message", A, "hello")).await.unwrap();
    for (key, event) in [("r1", "$refused:x"), ("r2", "$fine:x"), ("r3", "$gone:x")] {
        assert!(outbox.enqueue(redaction(key, A, event)).await.unwrap());
    }
    assert!(!outbox.enqueue(redaction("r2", A, "$fine:x")).await.unwrap());

    let round = outbox.deliver(&s.client).await.unwrap();
    let tried: Vec<String> = redactions
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, e, _, _)| e.clone())
        .collect();
    assert_eq!(
        tried,
        ["$refused:x", "$fine:x", "$gone:x"],
        "none waits for the message, nor for the refused one"
    );
    assert_eq!(round.sent.len(), 1);
    assert_eq!(round.cancelled.len(), 1, "not there: nothing to take away");
    assert!(round.failed.is_empty(), "a refusal is tried again");
    assert_eq!(round.waiting, 2);

    // again: the refused one goes now; the message still waits
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    assert_eq!(round.waiting, 1);
    let seen = redactions.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[3].1, "$refused:x");
    assert_eq!(
        seen[0].2, seen[3].2,
        "both tries with the row's transaction ID"
    );
    assert!(seen
        .iter()
        .all(|(room, _, _, reason)| room == A && reason == "tidied"));
    // nothing more to do
    outbox.deliver(&s.client).await.unwrap();
    assert_eq!(redactions.seen.lock().unwrap().len(), 4);
}

/// Sends a row's follow-up only on the second go.
struct NotYet(std::sync::atomic::AtomicBool);

impl Sender for NotYet {
    async fn send(&self, _room: &Room, _row: &Row, _retry: Retry) -> Sent {
        Sent::Failed("not made when it goes out".to_owned())
    }

    async fn after_send(&self, _room: &Room, _row: &Row, _event_id: &EventId) -> bool {
        self.0.swap(true, std::sync::atomic::Ordering::SeqCst)
    }
}

#[tokio::test]
async fn forget_done_keeps_nothing_of_a_row_once_it_is_done_but_a_follow_up_still_to_do() {
    let s = setup(Duration::from_secs(5)).await;
    *s.fake.refuse.lock().unwrap() = Some("refused".to_owned());
    let path = s.dir.path().join("forgetting.json");
    let outbox = Outbox::new("test outbox", JsonStore::open(&path).unwrap()).with_policy(Policy {
        forget_done: true,
        ..fast()
    });
    outbox.enqueue(out("sent", A, "hello")).await.unwrap();
    outbox
        .enqueue(out("failed", B, "refused for good"))
        .await
        .unwrap();
    outbox.enqueue(out("cancelled", B, "never")).await.unwrap();
    outbox.cancel("cancelled").await.unwrap();
    outbox
        .enqueue(out("step", A, "with a step").follow_up())
        .await
        .unwrap();
    let not_yet = NotYet(Default::default());
    let round = outbox.deliver_with(&s.client, &not_yet).await.unwrap();
    assert_eq!(round.sent.len(), 2);
    assert_eq!(round.failed.len(), 1);
    let left: Vec<String> = outbox
        .rows()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.key)
        .collect();
    assert_eq!(left, ["step"], "only the row whose step is still to do");
    let on_disk = std::fs::read_to_string(&path).unwrap();
    for gone in [
        "\"key\": \"sent\"",
        "\"failed\"",
        "\"cancelled\"",
        "refused",
    ] {
        assert!(!on_disk.contains(gone), "{on_disk}");
    }
    // after a restart its step is done, and then nothing is kept
    let outbox = Outbox::new("test outbox", JsonStore::open(&path).unwrap()).with_policy(Policy {
        forget_done: true,
        ..fast()
    });
    outbox.deliver_with(&s.client, &not_yet).await.unwrap();
    assert!(outbox.rows().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_memory_store_is_an_outbox_like_the_others() {
    let s = setup(Duration::from_secs(5)).await;
    let outbox = memory(fast());
    assert!(outbox.enqueue(out("k", A, "hello")).await.unwrap());
    assert!(!outbox.enqueue(out("k", A, "again")).await.unwrap());
    s.fake.down_rooms.lock().unwrap().push(A.to_owned());
    assert_eq!(outbox.deliver(&s.client).await.unwrap().waiting, 1);
    s.fake.down_rooms.lock().unwrap().clear();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 1);
    assert_eq!(s.fake.bodies(), ["hello", "hello"]);
    assert_eq!(s.fake.seen()[0].1, s.fake.seen()[1].1, "one transaction ID");
    assert_eq!(outbox.rows().await.unwrap()[0].state, State::Sent);
}

// ── Rows about another row: edits and redactions of what it posted ─────────────

fn edit_of(key: &str, room: &str, of: &str, body: &str) -> Outgoing {
    Outgoing::edit_of(
        key,
        &RoomId::parse(room).unwrap(),
        of,
        &text(body),
        crate::format::Notify::Nobody,
    )
}

fn redaction_of(key: &str, room: &str, of: &str) -> Outgoing {
    Outgoing::redaction_of(key, &RoomId::parse(room).unwrap(), of, Some("gone"))
}

/// The row `key` as it is in the JSON file.
fn on_disk(s: &Setup, key: &str) -> Value {
    let file: Value = serde_json::from_str(&std::fs::read_to_string(s.path()).unwrap()).unwrap();
    file["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == key)
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn an_edit_of_a_row_goes_behind_it_aimed_at_its_event_also_after_a_restart() {
    let s = setup(Duration::from_millis(300)).await;
    s.fake.down_rooms.lock().unwrap().push(A.to_owned());
    let outbox = s.outbox();
    outbox.enqueue(out("post", A, "hello")).await.unwrap();
    assert_eq!(outbox.deliver(&s.client).await.unwrap().waiting, 1);
    // the edit comes while the post still waits: it waits behind it, not aimed yet
    assert!(outbox
        .enqueue(edit_of("post:edit:1", A, "post", "hello again"))
        .await
        .unwrap());
    assert!(!outbox
        .enqueue(edit_of("post:edit:1", A, "post", "hello again"))
        .await
        .unwrap());
    let row = on_disk(&s, "post:edit:1");
    assert_eq!(row["of"], "post");
    assert_eq!(
        row["content"]["m.relates_to"]["event_id"],
        "$unaimed:localhost"
    );
    assert!(
        on_disk(&s, "post").get("of").is_none(),
        "a plain row as before"
    );
    assert_eq!(outbox.deliver(&s.client).await.unwrap().waiting, 2);
    drop(outbox);

    // a restart, the room is back
    let again = s.outbox();
    again.reconcile().await.unwrap();
    s.fake.down_rooms.lock().unwrap().clear();
    let round = again.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 2);
    let seen = s.fake.seen();
    let post = format!("$ev-{}", seen[0].1);
    let (_, edit_txn, edit) = seen.last().unwrap().clone();
    assert_eq!(seen[0].2["body"], "hello");
    assert_eq!(edit["body"], "* hello again");
    assert_eq!(edit["m.new_content"]["body"], "hello again");
    assert_eq!(
        edit["m.relates_to"],
        json!({ "rel_type": "m.replace", "event_id": post })
    );
    assert_eq!(edit["m.mentions"], json!({}));
    assert_eq!(edit["m.new_content"]["m.mentions"], json!({}));
    assert_eq!(
        round.sent[1].0.txn.as_str(),
        edit_txn,
        "with the transaction ID it was queued with"
    );

    // queued after the post went out: aimed at once, so the file holds a whole edit
    again
        .enqueue(edit_of("post:edit:2", A, "post", "hello at last"))
        .await
        .unwrap();
    assert_eq!(
        on_disk(&s, "post:edit:2")["content"]["m.relates_to"]["event_id"],
        post.as_str()
    );
    again.deliver(&s.client).await.unwrap();
    let last = s.fake.seen().last().unwrap().2.clone();
    assert_eq!(last["m.relates_to"]["event_id"], post.as_str());
    assert_eq!(last["m.new_content"]["body"], "hello at last");
    assert!(again.deliver(&s.client).await.unwrap().sent.is_empty());
}

#[tokio::test]
async fn an_edit_or_a_redaction_of_a_row_that_never_went_out_is_not_needed() {
    let s = setup(Duration::from_secs(5)).await;
    *s.fake.refuse.lock().unwrap() = Some("doomed".to_owned());
    let outbox = s.outbox();
    outbox.enqueue(out("doomed", A, "doomed")).await.unwrap();
    outbox
        .enqueue(edit_of("doomed:edit", A, "doomed", "fine"))
        .await
        .unwrap();
    outbox
        .enqueue(redaction_of("doomed:redaction", A, "doomed"))
        .await
        .unwrap();
    outbox.enqueue(out("cancelled", B, "never")).await.unwrap();
    outbox.cancel("cancelled").await.unwrap();
    outbox
        .enqueue(edit_of("cancelled:edit", B, "cancelled", "never either"))
        .await
        .unwrap();
    outbox
        .enqueue(edit_of("nothing:edit", B, "no such row", "nothing"))
        .await
        .unwrap();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.failed.len(), 1, "the post that was refused");
    let mut cancelled: Vec<String> = round.cancelled.iter().map(|r| r.key.clone()).collect();
    cancelled.sort();
    assert_eq!(
        cancelled,
        [
            "cancelled:edit",
            "doomed:edit",
            "doomed:redaction",
            "nothing:edit"
        ]
    );
    assert_eq!(
        s.fake.bodies(),
        ["doomed"],
        "only the refused post was tried"
    );
}

#[tokio::test]
async fn a_redaction_of_a_row_waits_for_its_event_without_counting_tries() {
    let s = setup(Duration::from_millis(300)).await;
    let redactions = Redactions::default();
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(r"/redact/"))
        .respond_with(redactions.clone())
        .mount(s.server.server())
        .await;
    s.fake.down_rooms.lock().unwrap().push(A.to_owned());
    let outbox =
        Outbox::new("test outbox", JsonStore::open(s.path()).unwrap()).with_policy(Policy {
            max_attempts: Some(3),
            room_wait: Duration::ZERO,
            ..fast()
        });
    outbox.enqueue(out("post", A, "hello")).await.unwrap();
    outbox
        .enqueue(redaction_of("post:redaction", A, "post"))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(outbox.deliver(&s.client).await.unwrap().waiting, 2);
    }
    assert!(redactions.seen.lock().unwrap().is_empty());
    let row = on_disk(&s, "post:redaction");
    assert_eq!(row["attempts"], 0, "waiting for the event is not a try");
    assert_eq!(row["state"], "pending");
    assert!(row["content"].get("redacts").is_none());

    s.fake.down_rooms.lock().unwrap().clear();
    let round = outbox.deliver(&s.client).await.unwrap();
    assert_eq!(round.sent.len(), 2);
    let post = format!("$ev-{}", s.fake.seen().last().unwrap().1);
    let seen = redactions.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, post, "the post's event");
    assert_eq!(seen[0].2, round.sent[1].0.txn.as_str());
    assert_eq!(seen[0].3, "gone");
}

#[tokio::test]
async fn an_edit_to_a_file_has_the_upload_in_its_new_content_too() {
    let s = setup(Duration::from_secs(5)).await;
    s.server
        .mock_authenticated_media_config()
        .ok_default()
        .mount()
        .await;
    s.server
        .mock_upload()
        .ok(mxc_uri!("mxc://example.org/new"))
        .mount()
        .await;
    let outbox = s.outbox();
    let picture = |caption: &str| {
        Message::file(Arc::new(
            Attachment::new("photo.jpg", mime::IMAGE_JPEG, b"jpeg".to_vec())
                .caption_html(caption, format!("<em>{caption}</em>")),
        ))
    };
    outbox
        .enqueue(Outgoing::new(
            "post",
            room_id!("!a:example.org"),
            &picture("old"),
        ))
        .await
        .unwrap();
    outbox.deliver(&s.client).await.unwrap();
    outbox
        .enqueue(Outgoing::edit_of(
            "post:edit",
            room_id!("!a:example.org"),
            "post",
            &picture("new"),
            crate::format::Notify::Nobody,
        ))
        .await
        .unwrap();
    outbox.deliver(&s.client).await.unwrap();
    let seen = s.fake.seen();
    let edit = &seen[1].2;
    assert_eq!(edit["url"], "mxc://example.org/new");
    assert_eq!(edit["m.new_content"]["url"], "mxc://example.org/new");
    assert_eq!(edit["m.new_content"]["msgtype"], "m.image");
    assert_eq!(edit["m.new_content"]["body"], "new");
    assert_eq!(edit["m.new_content"]["formatted_body"], "<em>new</em>");
    assert_eq!(edit["m.new_content"]["filename"], "photo.jpg");
    assert_eq!(
        edit["m.relates_to"]["event_id"],
        format!("$ev-{}", seen[0].1).as_str()
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_sqlite_store_refuses_a_row_about_another_row() {
    use super::sqlite::{self, SqliteStore};
    static MIGRATIONS: &crate::sqlite::Migrations = &[(1, sqlite::SCHEMA)];
    let dir = tempfile::tempdir().unwrap();
    let db = crate::sqlite::Db::open(
        &dir.path().join("bot.sqlite3"),
        MIGRATIONS,
        Default::default(),
    )
    .await
    .unwrap();
    let outbox = Outbox::new("test outbox", SqliteStore(db.clone()));
    assert!(outbox.enqueue(edit_of("e", A, "post", "x")).await.is_err());
    assert!(outbox.enqueue(redaction_of("r", A, "post")).await.is_err());
    assert!(db
        .with(|c| sqlite::enqueue(c, &edit_of("e", A, "post", "x")))
        .is_err());
    assert!(outbox.rows().await.unwrap().is_empty());
}
