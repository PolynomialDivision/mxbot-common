//! `Bot::start` refuses a session it must not use: named in the error and in the status file.
//!
//! One test, the cases one after another: the status file and its reason are the process's.

use std::path::Path;

use mxbot_common::{
    matrix_sdk::ruma::{device_id, user_id},
    testing::{
        matrix_error, security,
        wiremock::{
            matchers::{method, path_regex},
            Mock,
        },
        Homeserver,
    },
};
use serde_json::Value;

fn fatal_reason(status_file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(status_file).ok()?;
    let status: Value = serde_json::from_str(&text).ok()?;
    status["matrix"]["fatal_reason"].as_str().map(str::to_owned)
}

/// Start against `server` with `store`: the error, and the reason in the status file.
async fn refused(server: &Homeserver, store: &Path, status_file: &Path) -> (String, String) {
    let error = match server.start_bot(store, &security("")).await {
        Ok(_) => panic!("the bot started"),
        Err(error) => format!("{error:#}"),
    };
    let reason = fatal_reason(status_file).expect("a reason in the status file");
    (error, reason)
}

#[tokio::test]
async fn a_session_the_bot_must_not_use_ends_the_start_with_a_named_reason() {
    let dir = tempfile::tempdir().unwrap();
    let status_file = dir.path().join("status.json");
    std::env::set_var("MXBOT_STATUS_FILE", &status_file);

    // the token is another device's
    let server = Homeserver::new().await;
    server
        .whoami_answers(
            user_id!("@bot:example.org"),
            Some(device_id!("OTHERDEVICE")),
        )
        .await;
    let (error, reason) = refused(&server, &dir.path().join("a"), &status_file).await;
    assert!(
        error.contains("for device OTHERDEVICE, not BOTDEVICE"),
        "{error}"
    );
    assert!(reason.contains("OTHERDEVICE"), "{reason}");

    // the token is another account's
    let server = Homeserver::new().await;
    server
        .whoami_answers(user_id!("@someone:example.org"), None)
        .await;
    let (error, reason) = refused(&server, &dir.path().join("b"), &status_file).await;
    assert!(
        error.contains("@someone:example.org's, not @bot:example.org's"),
        "{error}"
    );
    assert!(reason.contains("@someone:example.org"), "{reason}");

    // the homeserver rejects the token
    let server = Homeserver::new().await;
    Mock::given(method("GET"))
        .and(path_regex(r"/account/whoami$"))
        .respond_with(matrix_error(401, "M_UNKNOWN_TOKEN"))
        .mount(server.server().server())
        .await;
    let (error, reason) = refused(&server, &dir.path().join("c"), &status_file).await;
    assert!(error.contains("M_UNKNOWN_TOKEN"), "{error}");
    assert!(reason.contains("M_UNKNOWN_TOKEN"), "{reason}");

    // a wiped store under a device ID whose keys the server holds
    let server = Homeserver::new().await;
    let store = dir.path().join("d");
    let bot = server
        .start_bot(&store, &security(""))
        .await
        .expect("a new device");
    let key = bot.client.encryption().ed25519_key().await.unwrap();
    drop(bot);
    server.holds_device_key(&key).await;
    let bot = server
        .start_bot(&store, &security(""))
        .await
        .expect("the same store: the server's keys are its own");
    drop(bot);
    let uploads = server.requests_to("/keys/").await.len();
    let (error, reason) = refused(&server, &dir.path().join("d-wiped"), &status_file).await;
    assert!(
        error.contains("A new store under device BOTDEVICE"),
        "{error}"
    );
    assert!(reason.contains("device_generation"), "{reason}");
    let after: Vec<_> = server.requests_to("/keys/").await;
    assert!(
        after[uploads..]
            .iter()
            .all(|r| r.url.path().ends_with("/keys/query")),
        "nothing uploaded with the wiped store: {:?}",
        after[uploads..]
            .iter()
            .map(|r| r.url.path())
            .collect::<Vec<_>>()
    );
}
