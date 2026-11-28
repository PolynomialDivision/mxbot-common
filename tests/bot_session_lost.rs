//! A running bot whose token the homeserver rejects stops, names why and fails `run`.
//!
//! A test binary of its own: the stop it triggers is the process's.

use std::time::Duration;

use mxbot_common::testing::{
    matrix_error, security,
    wiremock::{
        matchers::{method, path_regex},
        Mock,
    },
    Homeserver,
};
use serde_json::Value;

#[tokio::test]
async fn a_rejected_token_ends_the_run_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let status_file = dir.path().join("status.json");
    std::env::set_var("MXBOT_STATUS_FILE", &status_file);

    let server = Homeserver::new().await;
    let bot = server
        .start_bot(&dir.path().join("store"), &security(""))
        .await
        .expect("the start");
    bot.initial_sync().await;

    // the token is revoked while the bot runs
    Mock::given(method("GET"))
        .and(path_regex(r"/sync$"))
        .respond_with(matrix_error(401, "M_UNKNOWN_TOKEN"))
        .mount(server.server().server())
        .await;
    let error = tokio::time::timeout(Duration::from_secs(30), bot.run())
        .await
        .expect("run ends instead of reconnecting for ever")
        .expect_err("with the reason as its error");
    assert!(
        format!("{error:#}").contains("M_UNKNOWN_TOKEN"),
        "{error:#}"
    );

    let status: Value =
        serde_json::from_str(&std::fs::read_to_string(&status_file).unwrap()).unwrap();
    let reason = status["matrix"]["fatal_reason"]
        .as_str()
        .unwrap_or_default();
    assert!(reason.contains("M_UNKNOWN_TOKEN"), "{status}");
}
