//! The ledger: keys and transaction IDs, the hold on a source, its two stores, and an edit and
//! a redaction of what was made of a source against the mock homeserver.

use std::time::Duration;

use matrix_sdk::ruma::EventId;
use rusqlite::Connection;

use super::{sqlite::SqliteStore, *};
use crate::{
    outbox::{json::JsonStore, memory::MemoryStore, Row, Store as _},
    testing::{security, Homeserver},
};

const A: &str = "!a:example.org";
const B: &str = "!b:example.org";
const C: &str = "!c:example.org";

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

fn event(id: &str) -> OwnedEventId {
    <&EventId>::try_from(id).unwrap().to_owned()
}

/// A table of one message per source, as a bot has kept its translations.
const SINGLE: sqlite::Table = sqlite::Table::new(
    "translations",
    "original_event_id",
    "room_id",
    "bot_event_id",
    "created_at",
)
.keep(Duration::from_secs(24 * 3600))
.max_rows(2);

/// A table of several messages per source and room.
const PARTS: sqlite::Table =
    sqlite::Table::new("derived", "source", "room", "event", "created").part("part");

fn database() -> Arc<std::sync::Mutex<Connection>> {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE translations (
             original_event_id TEXT PRIMARY KEY,
             bot_event_id      TEXT NOT NULL,
             room_id           TEXT NOT NULL,
             created_at        INTEGER NOT NULL
         );
         CREATE TABLE derived (
             source TEXT NOT NULL, room TEXT NOT NULL, part TEXT NOT NULL,
             event TEXT NOT NULL, created INTEGER NOT NULL,
             UNIQUE (source, room, part)
         );",
    )
    .unwrap();
    Arc::new(std::sync::Mutex::new(conn))
}

#[tokio::test]
async fn a_derived_message_has_one_transaction_id_per_source_part_and_room() {
    let txn = |name: &str, source: &str, part: &str, at: &str| {
        send_key(name, source, part).txn_in(room(at))
    };
    assert_eq!(
        txn("mirror", "tg:5", "text", A),
        txn("mirror", "tg:5", "text", A)
    );
    for other in [
        txn("mirror", "tg:5", "text", B),
        txn("mirror", "tg:5", "media", A),
        txn("mirror", "tg:6", "text", A),
        txn("other", "tg:5", "text", A),
    ] {
        assert_ne!(other, txn("mirror", "tg:5", "text", A));
    }

    // its outbox row: keyed by source, part and room, in the source's group, with that ID
    let outbox = Outbox::new("test", MemoryStore::default());
    outbox
        .enqueue(later("mirror", "tg:5", "text", room(A)))
        .await
        .unwrap();
    outbox
        .enqueue(post(
            "mirror",
            "tg:5",
            "media",
            room(A),
            &Message::plain("x"),
        ))
        .await
        .unwrap();
    let rows = outbox.rows().await.unwrap();
    let described: Vec<(&str, Option<&str>, String)> = rows
        .iter()
        .map(|row| (row.key.as_str(), row.group.as_deref(), row.txn.to_string()))
        .collect();
    assert_eq!(
        described,
        [
            (
                "tg:5:text:!a:example.org",
                Some("tg:5"),
                txn("mirror", "tg:5", "text", A).to_string()
            ),
            (
                "tg:5:media:!a:example.org",
                Some("tg:5"),
                txn("mirror", "tg:5", "media", A).to_string()
            ),
        ]
    );
}

#[tokio::test]
async fn a_source_is_handled_by_one_at_a_time() {
    let ledger = Ledger::new("test", SqliteStore::new(database(), SINGLE));
    let first = ledger.hold("$a").await;
    // another source is not held up
    let other = tokio::time::timeout(Duration::from_millis(200), ledger.hold("$b"))
        .await
        .expect("another source goes at once");
    let waiting = {
        let ledger = ledger.clone();
        tokio::spawn(async move {
            let _hold = ledger.hold("$a").await;
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished(), "the same source waits");
    drop(first);
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .expect("it goes once the first let go")
        .unwrap();
    drop(other);
    assert!(ledger.inner.holds.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_table_keeps_where_each_source_went_prunes_and_forgets() {
    let conn = database();
    let ledger = Ledger::new("test", SqliteStore::new(Arc::clone(&conn), SINGLE));
    ledger
        .record("$a", room(A), "", event("$one"))
        .await
        .unwrap();
    // again: the same source's message is replaced
    ledger
        .record("$a", room(A), "", event("$two"))
        .await
        .unwrap();
    assert_eq!(
        ledger.entries("$a").await.unwrap(),
        [Entry::new(room(A), "", event("$two"))]
    );
    assert_eq!(
        ledger.event("$a", "", room(A)).await.unwrap(),
        Some(event("$two"))
    );
    assert_eq!(ledger.event("$a", "", room(B)).await.unwrap(), None);

    // past `keep`: gone with the next record
    conn.lock()
        .unwrap()
        .execute(
            "UPDATE translations SET created_at = created_at - 2 * 24 * 3600",
            [],
        )
        .unwrap();
    ledger
        .record("$b", room(A), "", event("$b1"))
        .await
        .unwrap();
    assert!(ledger.entries("$a").await.unwrap().is_empty());
    // beyond `max_rows`: the oldest go
    ledger
        .record("$c", room(A), "", event("$c1"))
        .await
        .unwrap();
    ledger
        .record("$d", room(A), "", event("$d1"))
        .await
        .unwrap();
    assert!(ledger.entries("$b").await.unwrap().is_empty());
    assert_eq!(ledger.entries("$c").await.unwrap().len(), 1);
    ledger.forget("$c").await.unwrap();
    assert!(ledger.entries("$c").await.unwrap().is_empty());
    assert_eq!(ledger.entries("$d").await.unwrap().len(), 1);

    // several parts in a room
    let parts = Ledger::new("test", SqliteStore::new(conn, PARTS));
    parts
        .record("tg:5", room(A), "media", event("$m"))
        .await
        .unwrap();
    parts
        .record("tg:5", room(A), "text", event("$t"))
        .await
        .unwrap();
    parts
        .record("tg:5", room(B), "text", event("$tb"))
        .await
        .unwrap();
    parts
        .record("tg:5", room(A), "text", event("$t2"))
        .await
        .unwrap();
    assert_eq!(
        parts.entries("tg:5").await.unwrap(),
        [
            Entry::new(room(A), "media", event("$m")),
            Entry::new(room(A), "text", event("$t2")),
            Entry::new(room(B), "text", event("$tb")),
        ]
    );
}

/// `row` as sent, as `event`.
fn as_sent(mut row: Row, event: &str) -> Row {
    row.state = State::Sent;
    row.event_id = Some(self::event(event));
    row.done_at = Some(1);
    row
}

#[tokio::test]
async fn the_sent_rows_of_an_outbox_are_its_entries() {
    let dir = tempfile::tempdir().unwrap();
    let outbox = Outbox::new(
        "test",
        JsonStore::open(dir.path().join("outbox.json")).unwrap(),
    );
    let message = Message::plain("x");
    // as bots keyed them before the ledger: no group, or the room before the part
    let queued = [
        (
            Outgoing::new(format!("tg:5:text:{A}"), room(A), &message),
            Some("$t5"),
        ),
        (
            Outgoing::new(format!("tg:5:media:{A}"), room(A), &message),
            Some("$m5"),
        ),
        (
            Outgoing::new(format!("tg:50:text:{A}"), room(A), &message),
            Some("$t50"),
        ),
        (
            Outgoing::later(format!("email-a:{A}:post"), room(A)).group("email-a"),
            Some("$post"),
        ),
        (
            Outgoing::later(format!("email-a:{B}:post"), room(B)).group("email-a"),
            None,
        ),
        (
            later("mail", "email-a", "attachment-0", room(A)),
            Some("$file"),
        ),
    ];
    for (row, _) in &queued {
        outbox.enqueue(row.clone()).await.unwrap();
    }
    let store = outbox.store();
    for (row, (_, sent)) in store
        .rows(&[State::Pending])
        .unwrap()
        .into_iter()
        .zip(&queued)
    {
        if let Some(sent) = sent {
            store.update(&as_sent(row, sent)).unwrap();
        }
    }
    let ledger = Ledger::new("mail", FromOutbox(outbox.clone()));
    assert_eq!(
        ledger.entries("tg:5").await.unwrap(),
        [
            Entry::new(room(A), "text", event("$t5")),
            Entry::new(room(A), "media", event("$m5")),
        ]
    );
    assert_eq!(
        ledger.entries("email-a").await.unwrap(),
        [
            Entry::new(room(A), "post", event("$post")),
            Entry::new(room(A), "attachment-0", event("$file")),
        ]
    );
    assert_eq!(
        ledger.event("email-a", "post", room(A)).await.unwrap(),
        Some(event("$post"))
    );
    ledger.forget("tg:5").await.unwrap();
    assert!(ledger.entries("tg:5").await.unwrap().is_empty());
    assert_eq!(ledger.entries("tg:50").await.unwrap().len(), 1);
    // what still waits is not touched
    assert_eq!(store.rows(&[State::Pending]).unwrap().len(), 1);
}

#[cfg(feature = "sqlite")]
#[test]
fn the_sent_rows_of_an_outbox_in_a_bots_database_are_its_entries() {
    let message = Message::plain("x");
    let queued = [
        (
            Outgoing::new(format!("tg:5:text:{A}"), room(A), &message),
            Some("$t5"),
        ),
        (
            Outgoing::new(format!("tg:5:media:{A}"), room(A), &message),
            Some("$m5"),
        ),
        (
            Outgoing::new(format!("tg:50:text:{A}"), room(A), &message),
            Some("$t50"),
        ),
        (
            Outgoing::later(format!("email-a:{A}:post"), room(A)).group("email-a"),
            Some("$post"),
        ),
        (
            Outgoing::later(format!("email-a:{B}:post"), room(B)).group("email-a"),
            None,
        ),
        (
            later("mail", "email-a", "attachment-0", room(A)),
            Some("$file"),
        ),
    ];
    // inside a transaction of the bot's
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(crate::outbox::sqlite::SCHEMA).unwrap();
    let tx = conn.transaction().unwrap();
    for (row, sent) in &queued {
        crate::outbox::sqlite::enqueue(&tx, row).unwrap();
        if let Some(sent) = sent {
            tx.execute(
                "UPDATE mxbot_outbox SET state = 'sent', event_id = ?2, done_at = 1
                 WHERE dedup_key = ?1",
                rusqlite::params![row.key(), sent],
            )
            .unwrap();
        }
    }
    assert_eq!(
        sqlite::sent_in(&tx, "email-a").unwrap(),
        [
            Entry::new(room(A), "post", event("$post")),
            Entry::new(room(A), "attachment-0", event("$file")),
        ]
    );
    assert_eq!(sqlite::sent_in(&tx, "tg:5").unwrap().len(), 2);
    assert_eq!(sqlite::sent_in(&tx, "tg:50").unwrap().len(), 1);
}

#[tokio::test]
async fn an_edit_and_a_redaction_reach_every_message_made_of_a_source() {
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(&dir.path().join("bot"), &security(""))
        .await
        .unwrap();
    server.join(&bot, room(A)).await;
    server.join(&bot, room(B)).await;
    server.accept_sends().await;
    let ledger = Ledger::new("test", SqliteStore::new(database(), PARTS));
    for (at, part, ev) in [
        (A, "text", "$a-text"),
        (A, "media", "$a-media"),
        (B, "text", "$b-text"),
    ] {
        ledger
            .record("$src", room(at), part, event(ev))
            .await
            .unwrap();
    }
    let live = Live::given("edits", bot.client.clone());
    let text = |entry: &Entry| {
        (entry.part == "text").then(|| View::new(Message::plain(format!("new in {}", entry.room))))
    };

    let edited = ledger.edit(&live, "$src", text).await.unwrap();
    assert_eq!(
        edited,
        [
            (room(A).to_owned(), Edited::Out),
            (room(B).to_owned(), Edited::Out)
        ]
    );
    // the same text again is no edit
    ledger.edit(&live, "$src", text).await.unwrap();
    let sent = server.sent().await;
    let edits: Vec<(&str, &str, Option<&str>)> = sent
        .iter()
        .map(|s| (s.room.as_str(), s.body(), s.relates_to()))
        .collect();
    assert_eq!(
        edits,
        [
            (A, "* new in !a:example.org", Some("$a-text")),
            (B, "* new in !b:example.org", Some("$b-text")),
        ]
    );
    assert!(sent.iter().all(|s| s.rel_type() == Some("m.replace")));
    // a source with nothing made of it: nothing to edit
    assert!(ledger.edit(&live, "$none", text).await.unwrap().is_empty());

    // what is picked goes; with something left, nothing is forgotten
    let in_a = |entry: &Entry| entry.room == room(A);
    assert!(ledger
        .redact(&bot.client, "$src", Some("gone"), in_a)
        .await
        .unwrap());
    assert_eq!(ledger.entries("$src").await.unwrap().len(), 3);
    // all of it (the ones in A again, under the same keys), then forgotten
    assert!(ledger
        .redact(&bot.client, "$src", Some("gone"), |_| true)
        .await
        .unwrap());
    assert!(ledger.entries("$src").await.unwrap().is_empty());
    assert!(ledger
        .redact(&bot.client, "$src", Some("gone"), |_| true)
        .await
        .unwrap());
    let redacted: Vec<(String, String)> = server.sent().await[2..]
        .iter()
        .map(|s| {
            (
                s.event_type.clone(),
                s.redacts().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        redacted,
        [
            ("m.room.redaction".to_owned(), "$a-text".to_owned()),
            ("m.room.redaction".to_owned(), "$a-media".to_owned()),
            ("m.room.redaction".to_owned(), "$a-text".to_owned()),
            ("m.room.redaction".to_owned(), "$a-media".to_owned()),
            ("m.room.redaction".to_owned(), "$b-text".to_owned()),
        ]
    );

    // in a room the bot is not in: kept for another try
    ledger
        .record("$far", room(C), "text", event("$c"))
        .await
        .unwrap();
    assert!(!ledger
        .redact(&bot.client, "$far", None, |_| true)
        .await
        .unwrap());
    assert_eq!(ledger.entries("$far").await.unwrap().len(), 1);
    assert_eq!(server.sent().await.len(), 7);
}

#[tokio::test]
async fn a_source_whose_message_was_taken_away_gets_a_new_one_and_a_restart_no_second() {
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(&dir.path().join("bot"), &security(""))
        .await
        .unwrap();
    server.join(&bot, room(A)).await;
    server.accept_sends().await;
    server.serves_what_it_made().await;
    let a = bot.client.get_room(room(A)).unwrap();
    let ledger = Ledger::new("test", SqliteStore::new(database(), SINGLE));
    let message = Message::plain("made of $src");
    let send = || ledger.send_anew(&a, "$src", "", &message);

    let first = send().await.unwrap();
    // sent again before it was kept (a restart): the same message
    assert_eq!(send().await.unwrap(), first);
    ledger
        .record("$src", room(A), "", first.clone())
        .await
        .unwrap();
    assert!(ledger
        .redact(&bot.client, "$src", None, |_| true)
        .await
        .unwrap());

    // taken away: a new one, the same again after a restart
    let second = send().await.unwrap();
    assert_ne!(second, first);
    assert_eq!(send().await.unwrap(), second);
    // what send_key alone gives is the one taken away
    let plain = send::post(&a, &message, &ledger.send_key("$src", ""))
        .await
        .unwrap();
    assert_eq!(plain, first);

    // taken away once more: a third
    ledger
        .record("$src", room(A), "", second.clone())
        .await
        .unwrap();
    assert!(ledger
        .redact(&bot.client, "$src", None, |_| true)
        .await
        .unwrap());
    let third = send().await.unwrap();
    assert!(third != first && third != second, "{third}");
    assert_eq!(send().await.unwrap(), third);
}

#[tokio::test]
async fn a_sources_messages_in_the_outbox_are_edited_and_taken_away_by_rows_of_their_own() {
    use crate::testing::{
        wiremock::{matchers, Mock},
        Away,
    };
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(&dir.path().join("bot"), &security(""))
        .await
        .unwrap();
    server.join(&bot, room(A)).await;
    server.join(&bot, room(B)).await;
    // room B's sends and redactions fail while it is away
    let b_away = Away::default();
    b_away.set(true);
    Mock::given(matchers::method("PUT"))
        .and(matchers::path_regex(
            r"/rooms/[^/]*b(%3A|:)example\.org/(send|redact)/",
        ))
        .respond_with(b_away.clone())
        .with_priority(1)
        .mount(server.server().server())
        .await;
    server.accept_sends().await;
    let path = dir.path().join("outbox.json");
    let open = || {
        Outbox::new("test", JsonStore::open(&path).unwrap()).with_policy(outbox::Policy {
            retry: crate::send::Retry::default().attempts(1),
            backoff: Duration::ZERO,
            room_wait: Duration::ZERO,
            max_attempts: None,
            ..outbox::Policy::default()
        })
    };
    let outbox = open();
    let ledger = Ledger::new("tg", FromOutbox(outbox.clone()));
    for at in [A, B] {
        outbox
            .enqueue(ledger.post("tg:5", "text", room(at), &Message::plain("five")))
            .await
            .unwrap();
    }
    outbox.deliver(&bot.client).await.unwrap();
    assert_eq!(
        ledger.messages("tg:5").await.unwrap().len(),
        2,
        "sent or tried"
    );
    assert!(!ledger.edits_queued("tg:5", "100").await.unwrap());

    let edited =
        |part: &str, _: &outbox::Row| (part == "text").then(|| Message::plain("five, edited"));
    assert_eq!(ledger.queue_edits("tg:5", "100", edited).await.unwrap(), 2);
    assert_eq!(
        ledger.queue_edits("tg:5", "100", edited).await.unwrap(),
        0,
        "once"
    );
    assert!(ledger.edits_queued("tg:5", "100").await.unwrap());
    assert_eq!(
        ledger.queue_edits("tg:none", "100", edited).await.unwrap(),
        0
    );
    outbox.deliver(&bot.client).await.unwrap();
    let sent = server.sent().await;
    let a_post = sent
        .iter()
        .find(|s| s.room == A && s.body() == "five")
        .map(|s| s.content.clone())
        .unwrap();
    let entries = ledger.entries("tg:5").await.unwrap();
    assert_eq!(entries.len(), 1, "an edit is not a message of its own");
    let a_event = entries[0].event.clone();
    let a_edit = sent
        .iter()
        .find(|s| s.rel_type() == Some("m.replace"))
        .unwrap();
    assert_eq!(a_edit.room, A);
    assert_eq!(a_edit.relates_to(), Some(a_event.as_str()));
    assert_eq!(a_edit.content["m.new_content"]["body"], "five, edited");
    assert_eq!(a_edit.content["m.mentions"], serde_json::json!({}));
    assert_eq!(a_post["body"], "five");

    // a message not tried yet is never sent when its source goes
    outbox
        .enqueue(ledger.post("tg:6", "text", room(A), &Message::plain("six")))
        .await
        .unwrap();
    assert_eq!(ledger.queue_removal("tg:6", None).await.unwrap(), 1);

    // a restart; the source goes: in A the message is taken away, in B the post tried before
    // goes once B is back, then it is taken away; its edit that waited is not needed
    drop((outbox, ledger));
    let outbox = open();
    outbox.reconcile().await.unwrap();
    let ledger = Ledger::new("tg", FromOutbox(outbox.clone()));
    assert_eq!(ledger.queue_removal("tg:5", Some("gone")).await.unwrap(), 2);
    assert!(
        ledger.messages("tg:5").await.unwrap().is_empty(),
        "taken away"
    );
    assert_eq!(ledger.queue_edits("tg:5", "101", edited).await.unwrap(), 0);
    let before = server.sent().await.len();
    b_away.set(false);
    outbox.deliver(&bot.client).await.unwrap();
    outbox.deliver(&bot.client).await.unwrap();
    let mut after: Vec<(String, String, String)> = server.sent().await[before..]
        .iter()
        .map(|s| {
            (
                s.room.to_string(),
                s.event_type.clone(),
                s.redacts().unwrap_or(s.body()).to_owned(),
            )
        })
        .collect();
    after.sort(); // the rooms in any order, each room's in its own
    let b_event = ledger
        .entries("tg:5")
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.room == B)
        .unwrap()
        .event;
    assert_eq!(
        after,
        [
            (
                A.to_owned(),
                "m.room.redaction".to_owned(),
                a_event.to_string()
            ),
            (B.to_owned(), "m.room.message".to_owned(), "five".to_owned()),
            (
                B.to_owned(),
                "m.room.redaction".to_owned(),
                b_event.to_string()
            ),
        ]
    );
    assert!(server.sent().await.iter().all(|s| s.body() != "six"));
}
