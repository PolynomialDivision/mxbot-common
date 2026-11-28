//! A store written by an older build of this crate (an older matrix-sdk) opens with this one,
//! and the bot goes on with it: same device keys, the sync from its stored position.
//!
//! Two steps, each ignored by default, run by two builds against one directory
//! (`MXBOT_IT_STORE`): `write_a_store` with the old build, then `reopen_the_store` with the new
//! one. Both talk only to a mock homeserver in this process.

use std::path::PathBuf;

use mxbot_common::testing::{security, Homeserver};
use serde_json::{json, Value};

fn dir() -> PathBuf {
    PathBuf::from(std::env::var("MXBOT_IT_STORE").expect("MXBOT_IT_STORE: the store's directory"))
}

#[tokio::test]
#[ignore = "step 1 of 2, with the old build (MXBOT_IT_STORE)"]
async fn write_a_store() {
    let dir = dir();
    let server = Homeserver::new().await;
    let bot = server
        .start_bot(&dir.join("store"), &security(""))
        .await
        .expect("the start");
    bot.initial_sync().await;
    let key = bot.client.encryption().ed25519_key().await.unwrap();
    std::fs::write(
        dir.join("written.json"),
        serde_json::to_vec(&json!({"ed25519": key})).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
#[ignore = "step 2 of 2, with the new build (MXBOT_IT_STORE)"]
async fn reopen_the_store() {
    let dir = dir();
    let written: Value =
        serde_json::from_slice(&std::fs::read(dir.join("written.json")).unwrap()).unwrap();
    let key = written["ed25519"].as_str().unwrap();

    // the server knows this store's device keys: a store that came back fresh would be refused
    let server = Homeserver::new().await;
    server.holds_device_key(key).await;
    let bot = server
        .start_bot(&dir.join("store"), &security(""))
        .await
        .expect("the old store is this device's");
    assert_eq!(
        bot.client.encryption().ed25519_key().await.as_deref(),
        Some(key)
    );
    bot.initial_sync().await;
    let syncs = server.requests_to("/sync").await;
    assert!(
        syncs[0]
            .url
            .query()
            .unwrap_or_default()
            .contains("since=batch-0"),
        "the sync goes on from the old store's position: {:?}",
        syncs[0].url
    );
}
