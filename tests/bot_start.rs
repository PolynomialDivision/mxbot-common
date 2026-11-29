//! `Bot::start` and the first sync against a mock homeserver (`mxbot_common::testing`).
//!
//! A test binary of its own: a first sync from an empty store marks history as replayed for
//! the whole process (`events`), which the library's unit tests must not see.

use mxbot_common::testing::{security, Homeserver, BOT_DEVICE, BOT_USER};

#[tokio::test]
async fn a_bot_starts_with_its_session_and_a_restart_resumes_the_sync() {
    let server = Homeserver::new().await;
    let store = tempfile::tempdir().unwrap();

    let bot = server
        .start_bot(store.path(), &security(""))
        .await
        .expect("the start");
    assert_eq!(bot.user_id.as_str(), BOT_USER);
    assert_eq!(bot.client.device_id().unwrap().as_str(), BOT_DEVICE);
    // an empty store makes its first sync inside the start, before any handler exists
    let first = server.requests_to("/sync").await;
    assert_eq!(first.len(), 1);
    assert!(
        !first[0].url.query().unwrap_or_default().contains("since="),
        "an empty store syncs from the start"
    );
    bot.initial_sync().await;
    let syncs = server.requests_to("/sync").await;
    assert_eq!(syncs.len(), 2);
    assert!(syncs[1]
        .url
        .query()
        .unwrap_or_default()
        .contains("since=batch-0"));
    drop(bot);

    // the same store: the session and the sync position are restored, the start syncs nothing
    let bot = server
        .start_bot(store.path(), &security(""))
        .await
        .expect("the restart");
    assert_eq!(server.requests_to("/sync").await.len(), 2);
    bot.initial_sync().await;
    let syncs = server.requests_to("/sync").await;
    assert_eq!(syncs.len(), 3);
    assert!(
        syncs[2]
            .url
            .query()
            .unwrap_or_default()
            .contains("since=batch-0"),
        "the restart goes on from the stored position: {:?}",
        syncs[2].url
    );
}

#[tokio::test]
async fn a_start_refuses_a_security_section_without_allow_lists() {
    let server = Homeserver::new().await;
    let store = tempfile::tempdir().unwrap();
    let mut open = security("");
    open.allowed_inviters = Default::default();
    let error = server.start_bot(store.path(), &open).await.err().unwrap();
    assert!(
        error.to_string().contains("allowed_inviters is not set"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_new_device_id_starts_while_the_old_device_has_keys_on_the_server() {
    use mxbot_common::{matrix_sdk::ruma::device_id, Bot};

    let server = Homeserver::new().await;
    // the old device's keys (BOTDEVICE) are on the server; the bot logs in as a new device
    server.holds_device_key("an old device's key").await;
    server
        .whoami_answers(
            mxbot_common::matrix_sdk::ruma::user_id!("@bot:example.org"),
            Some(device_id!("NEWDEVICE")),
        )
        .await;
    let mut config = server.matrix_config();
    config.device_id = "NEWDEVICE".to_owned();
    let store = tempfile::tempdir().unwrap();
    let bot = Bot::builder("test-bot", "0.0.0")
        .store_path(store.path())
        .start(&config, &security(""))
        .await
        .expect("a new device ID with a new store is fine");
    assert_eq!(bot.client.device_id().unwrap().as_str(), "NEWDEVICE");
}
