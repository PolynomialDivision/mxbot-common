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
