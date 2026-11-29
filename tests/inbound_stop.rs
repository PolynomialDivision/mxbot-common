//! SIGTERM while a handler of the inbound pipeline runs: `Bot::run` waits for it (a test
//! binary of its own: the signal stops the whole process's bot).

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use mxbot_common::{
    dispatch::{Event, Said},
    matrix_sdk::ruma::{event_id, room_id, user_id},
    testing::{events, sdk_test, security, wiremock, Homeserver},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_lets_the_running_handler_finish() {
    let server = Homeserver::new().await;
    let room = room_id!("!house:example.org");
    // the server's long poll: the room with one message first, then empty answers after a
    // while each, under tokens of their own
    let polled = AtomicU64::new(0);
    let message = sdk_test::SyncResponseBuilder::new()
        .add_joined_room(
            sdk_test::JoinedRoomBuilder::new(room).add_timeline_event(
                events(room, user_id!("@alice:example.org"))
                    .text_msg("a long job")
                    .event_id(event_id!("$long")),
            ),
        )
        .build_json_sync_response();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/sync$"))
        .respond_with(move |_: &wiremock::Request| {
            let n = polled.fetch_add(1, Ordering::SeqCst);
            let mut body = match n {
                // the start's first sync (history), the initial sync
                0 | 1 => serde_json::json!({}),
                2 => message.clone(),
                _ => serde_json::json!({}),
            };
            body["next_batch"] = format!("poll-{n}").into();
            wiremock::ResponseTemplate::new(200)
                .set_body_json(body)
                .set_delay(Duration::from_millis(if n > 2 { 300 } else { 0 }))
        })
        .with_priority(1)
        .mount(server.server().server())
        .await;
    let store = tempfile::tempdir().unwrap();
    let bot = server.start_bot(store.path(), &security("")).await.unwrap();
    let (started, done) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let inbound = bot
        .inbound()
        .on_message({
            let (started, done) = (Arc::clone(&started), Arc::clone(&done));
            move |_: Event, _: Said| {
                let (started, done) = (Arc::clone(&started), Arc::clone(&done));
                async move {
                    started.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    done.store(true, Ordering::SeqCst);
                }
            }
        })
        .start()
        .await
        .unwrap();
    bot.initial_sync().await;

    let running = bot.run();
    let signal = async {
        let at = Instant::now();
        while !started.load(Ordering::SeqCst) {
            assert!(
                at.elapsed() < Duration::from_secs(10),
                "the handler never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        Instant::now()
    };
    let (result, signalled) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(running, signal)
    })
    .await
    .expect("the bot stopped");
    result.unwrap();
    assert!(
        done.load(Ordering::SeqCst),
        "the running handler finished before the bot stopped"
    );
    assert!(
        signalled.elapsed() < Duration::from_secs(8),
        "within the grace"
    );
    assert_eq!(inbound.backlog(), 0);
}
