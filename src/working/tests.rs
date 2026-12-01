use std::time::Duration;

use matrix_sdk::ruma::{event_id, room_id, EventId};
use serde_json::json;
use wiremock::{matchers, Mock, ResponseTemplate};

use super::*;
use crate::testing::{security, Homeserver, Sent};

const ROOM: &str = "!room:example.org";
const HERS: &str = "$hers:example.org";
const GRACE: Duration = Duration::from_millis(150);

/// Her message, as the server serves it (taken away: redacted).
fn her_message(taken_away: bool) -> serde_json::Value {
    let mut event = json!({
        "type": "m.room.message", "event_id": HERS, "room_id": ROOM,
        "sender": "@alice:example.org", "origin_server_ts": 1,
        "content": {"msgtype": "m.text", "body": "!plan pdf"},
    });
    if taken_away {
        event["content"] = json!({});
        event["unsigned"] = json!({"redacted_because": {"type": "m.room.redaction",
            "event_id": "$gone", "sender": "@alice:example.org", "origin_server_ts": 2,
            "redacts": HERS, "content": {}}});
    }
    event
}

struct Bench {
    server: Homeserver,
    room: Room,
    dir: tempfile::TempDir,
}

/// The bot in `ROOM` on a server that takes its sends and keeps its reactions, Alice's message
/// there (or taken away).
async fn bench(taken_away: bool) -> Bench {
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(&dir.path().join("bot"), &security(""))
        .await
        .unwrap();
    server.join(&bot, room_id!("!room:example.org")).await;
    server.accept_sends().await;
    server.serves_reactions_it_made().await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/rooms/[^/]+/event/(%24|\$)hers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(her_message(taken_away)))
        .with_priority(5)
        .mount(server.server().server())
        .await;
    let room = bot.client.get_room(room_id!("!room:example.org")).unwrap();
    Bench { server, room, dir }
}

impl Bench {
    async fn working(&self, on: bool) -> Working {
        Working::open_after(self.dir.path().join("working.json"), on, GRACE)
            .await
            .unwrap()
    }

    /// The bot's reactions on her message now.
    async fn marks(&self) -> Vec<String> {
        reaction::collect(&self.room, hers())
            .await
            .unwrap()
            .own()
            .keys()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// What the bot sent: reactions and redactions.
    async fn sent(&self) -> Vec<Sent> {
        self.server.sent().await
    }

    /// The messages the file says have the bot's 👀.
    fn kept(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("working.json")).unwrap_or_default()
    }
}

fn hers() -> &'static EventId {
    event_id!("$hers:example.org")
}

#[tokio::test]
async fn eyes_show_after_the_grace_and_go_with_the_answer() {
    let bench = bench(false).await;
    let working = bench.working(true).await;
    let job = async {
        tokio::time::sleep(GRACE * 3).await;
        let during = bench.marks().await;
        (during, "the answer")
    };
    let (during, answer) = working.on(&bench.room, hers(), job).await;
    assert_eq!(answer, "the answer");
    assert_eq!(during, [EYES]);
    assert!(bench.marks().await.is_empty());
    let sent = bench.sent().await;
    let kinds: Vec<&str> = sent.iter().map(|s| s.event_type.as_str()).collect();
    assert_eq!(kinds, ["m.reaction", "m.room.redaction"]);
    assert_eq!(sent[0].key(), Some(EYES));
    assert_eq!(sent[0].relates_to(), Some(HERS));
    assert!(!bench.kept().contains(HERS), "{}", bench.kept());
}

#[tokio::test]
async fn a_quick_answer_gets_no_eyes() {
    let bench = bench(false).await;
    let working = bench.working(true).await;
    let answer = working
        .on(&bench.room, hers(), async {
            tokio::time::sleep(GRACE / 3).await;
            7
        })
        .await;
    assert_eq!(answer, 7);
    tokio::time::sleep(GRACE * 2).await;
    assert!(bench.sent().await.is_empty());
}

#[tokio::test]
async fn a_job_that_fails_loses_its_eyes_too_and_other_marks_stay() {
    let bench = bench(false).await;
    let retry = Retry::default();
    let kept = reaction::mark(&bench.room, hers(), Some("✅"), &SendKey::fresh(), retry).await;
    assert_eq!(kept, Marked::Shown);
    let working = bench.working(true).await;
    let failed: Result<(), &str> = working
        .on(&bench.room, hers(), async {
            tokio::time::sleep(GRACE * 3).await;
            Err("the renderer is broken")
        })
        .await;
    assert_eq!(failed, Err("the renderer is broken"));
    assert_eq!(bench.marks().await, ["✅"]);
}

#[tokio::test]
async fn a_restart_in_the_middle_of_a_job_takes_its_eyes_away() {
    let bench = bench(false).await;
    let working = bench.working(true).await;
    let room = bench.room.clone();
    let stopped = tokio::spawn(async move {
        working
            .on(&room, hers(), tokio::time::sleep(Duration::from_secs(60)))
            .await
    });
    for _ in 0..100 {
        if !bench.marks().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stopped.abort();
    let _ = stopped.await;
    assert_eq!(bench.marks().await, [EYES]);
    assert!(bench.kept().contains(HERS));

    // started again
    let working = bench.working(true).await;
    working.tidy(&bench.room.client()).await;
    assert!(bench.marks().await.is_empty());
    assert!(!bench.kept().contains(HERS), "{}", bench.kept());
}

#[tokio::test]
async fn a_message_taken_away_gets_no_eyes() {
    let bench = bench(true).await;
    let working = bench.working(true).await;
    let answer = working
        .on(&bench.room, hers(), async {
            tokio::time::sleep(GRACE * 3).await;
            "answered"
        })
        .await;
    assert_eq!(answer, "answered");
    assert!(bench.sent().await.is_empty());
    assert!(!bench.kept().contains(HERS), "{}", bench.kept());
}

#[tokio::test]
async fn eyes_the_homeserver_kept_while_away_go_at_the_next_tidy() {
    crate::testing::quick_retries();
    let bench = bench(false).await;
    let away = bench.server.away().await;
    let working = bench.working(true).await;
    working
        .on(&bench.room, hers(), async {
            tokio::time::sleep(GRACE * 3).await;
            away.set(true);
        })
        .await;
    away.set(false);
    assert_eq!(bench.marks().await, [EYES], "left while it was away");
    assert!(bench.kept().contains(HERS));
    working.tidy(&bench.room.client()).await;
    assert!(bench.marks().await.is_empty());
    assert!(!bench.kept().contains(HERS));
}

#[tokio::test]
async fn without_a_file_nothing_shows() {
    let bench = bench(false).await;
    let job = tokio::time::sleep(GRACE * 3);
    Working::off().on(&bench.room, hers(), job).await;
    Working::off().tidy(&bench.room.client()).await;
    assert!(!Working::off().is_on() && !bench.working(false).await.is_on());
    assert!(bench.working(true).await.is_on());
    assert!(bench.sent().await.is_empty());
}

#[tokio::test]
async fn switched_off_nothing_shows() {
    let bench = bench(false).await;
    let working = bench.working(false).await;
    working
        .on(&bench.room, hers(), tokio::time::sleep(GRACE * 3))
        .await;
    assert!(bench.sent().await.is_empty());
    assert!(bench.kept().is_empty() || !bench.kept().contains(HERS));
}
