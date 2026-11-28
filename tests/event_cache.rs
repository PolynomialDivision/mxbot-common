//! The event cache stays off (`session.rs`): a bot keeps no copy of the rooms' timelines on
//! disk. A client with the SDK's default (cache on), synced the same way, shows what the test
//! would see otherwise.

use std::path::Path;

use mxbot_common::{
    matrix_sdk::{
        authentication::matrix::MatrixSession,
        ruma::{room_id, user_id},
        Client, SessionMeta, SessionTokens,
    },
    testing::{
        sdk_test::{event_factory::EventFactory, JoinedRoomBuilder},
        security, Homeserver, ACCESS_TOKEN, BOT_DEVICE, BOT_USER,
    },
};

/// Events in the store's event cache database, if there is one.
fn cached_events(store: &Path) -> Option<i64> {
    let db = store.join("matrix-sdk-event-cache.sqlite3");
    if !db.exists() {
        return None;
    }
    let connection = rusqlite::Connection::open(db).unwrap();
    Some(
        connection
            .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
            .unwrap(),
    )
}

#[tokio::test]
async fn a_bot_keeps_no_copy_of_the_timeline_on_disk() {
    let server = Homeserver::new().await;
    let room = room_id!("!room:example.org");
    let f = EventFactory::new()
        .room(room)
        .sender(user_id!("@bot:example.org"));
    server
        .server()
        .mock_sync()
        .ok(|builder| {
            builder.add_joined_room(
                JoinedRoomBuilder::new(room)
                    .add_timeline_event(f.text_msg("a message the cache would keep")),
            );
        })
        .mount()
        .await;

    let dir = tempfile::tempdir().unwrap();
    let bot_store = dir.path().join("bot");
    let bot = server
        .start_bot(&bot_store, &security(""))
        .await
        .expect("the start");
    bot.initial_sync().await;
    assert!(bot.client.get_room(room).is_some(), "the room was synced");
    let kept = cached_events(&bot_store);
    assert!(matches!(kept, None | Some(0)), "{kept:?} events cached");
    drop(bot);

    // the same sync with the SDK's default
    let default_store = dir.path().join("default");
    let client = Client::builder()
        .homeserver_url(server.matrix_config().homeserver)
        .sqlite_store(&default_store, None)
        .build()
        .await
        .unwrap();
    client
        .restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: BOT_USER.try_into().unwrap(),
                device_id: BOT_DEVICE.into(),
            },
            tokens: SessionTokens {
                access_token: ACCESS_TOKEN.to_owned(),
                refresh_token: None,
            },
        })
        .await
        .unwrap();
    client.sync_once(Default::default()).await.unwrap();
    assert!(
        cached_events(&default_store).unwrap_or(0) > 0,
        "with the cache on, the message is on disk"
    );
}
