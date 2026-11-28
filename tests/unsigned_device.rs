//! A device the account's cross-signing identity has not signed cannot send into encrypted
//! rooms with `encryption_strategy = "identity_based"`: the bot says so after its first sync
//! (log and status gauge `own_device_signed`), and keeps running.
//!
//! One test, the cases one after another: the status gauges are the process's.

use matrix_sdk_crypto::vodozemac::Ed25519SecretKey;
use mxbot_common::{
    matrix_sdk::ruma::OwnedUserId,
    testing::{
        sdk_test::{ruma_response_to_json, test_json::keys_query_sets::KeyQueryResponseTemplate},
        security,
        wiremock::{
            matchers::{method, path_regex},
            Mock, ResponseTemplate,
        },
        Homeserver, BOT_USER,
    },
};

fn own_device_signed() -> Option<f64> {
    mxbot_common::status::document("test-bot", std::time::SystemTime::now())
        .gauges
        .into_iter()
        .find(|gauge| gauge.name == "own_device_signed")
        .map(|gauge| gauge.value)
}

/// A homeserver on which the bot's account has a cross-signing identity that signed none of
/// the bot's devices (the identity is another device's, the bot's store is new).
async fn account_with_an_identity() -> Homeserver {
    let server = Homeserver::new().await;
    let user: OwnedUserId = BOT_USER.try_into().unwrap();
    let identity = KeyQueryResponseTemplate::new(user).with_cross_signing_keys(
        Ed25519SecretKey::from_slice(b"master12master12master12master12"),
        Ed25519SecretKey::from_slice(b"self1234self1234self1234self1234"),
        Ed25519SecretKey::from_slice(b"user1234user1234user1234user1234"),
    );
    Mock::given(method("POST"))
        .and(path_regex(r"/keys/query$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(ruma_response_to_json(identity.build_response())),
        )
        .mount(server.server().server())
        .await;
    server
}

#[tokio::test]
async fn an_unsigned_device_is_named_and_the_bot_goes_on() {
    let dir = tempfile::tempdir().unwrap();

    // an account without an identity: nothing to say
    let server = Homeserver::new().await;
    let bot = server
        .start_bot(&dir.path().join("a"), &security(""))
        .await
        .unwrap();
    bot.initial_sync().await;
    assert_eq!(own_device_signed(), None);
    drop(bot);

    // an identity, but another strategy: the device need not be signed to send
    let server = account_with_an_identity().await;
    let bot = server
        .start_bot(
            &dir.path().join("b"),
            &security("encryption_strategy = \"all_devices\""),
        )
        .await
        .unwrap();
    bot.initial_sync().await;
    assert_eq!(own_device_signed(), None);
    drop(bot);

    // identity_based (the default) and an identity that did not sign this device
    let server = account_with_an_identity().await;
    let bot = server
        .start_bot(&dir.path().join("c"), &security(""))
        .await
        .expect("a warning, not a refusal");
    bot.initial_sync().await;
    assert_eq!(own_device_signed(), Some(0.0));
}
