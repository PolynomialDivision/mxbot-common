//! The outbound port against the SDK's mock homeserver (the real adapter, request bodies and
//! counts), and the same script against [`FakeChat`].

use std::{collections::HashSet, sync::Arc, time::Duration};

use matrix_sdk::{
    config::RequestConfig,
    ruma::{event_id, room_id, user_id, OwnedEventId},
};
use matrix_sdk_crypto::{OlmError, SessionRecipientCollectionError};
use matrix_sdk_test::JoinedRoomBuilder;
use serde_json::{json, Value};

use super::*;
use crate::{
    format::{Notify, Text},
    media::Attachment,
    testing::{matrix_error, wiremock::ResponseTemplate, FakeChat, MatrixMockServer},
};

const ROOM: &str = "!room:example.org";

/// A joined, unencrypted room on a mock server, with a client that does not retry by itself
/// (the SDK's test default): what is retried here is this module's doing.
async fn joined_room(server: &MatrixMockServer, timeout: Option<Duration>) -> Room {
    let mut config = RequestConfig::new().disable_retry();
    if let Some(timeout) = timeout {
        config = config.timeout(timeout);
    }
    room_with(server, config).await
}

async fn room_with(server: &MatrixMockServer, config: RequestConfig) -> Room {
    let client = server
        .client_builder()
        .on_builder(|builder| builder.request_config(config))
        .build()
        .await;
    server.mock_room_state_encryption().plain().mount().await;
    server
        .sync_joined_room(&client, room_id!("!room:example.org"))
        .await
}

/// The requests the server received whose path contains `part`.
async fn requests(server: &MatrixMockServer, part: &str) -> Vec<wiremock::Request> {
    server
        .server()
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path().contains(part))
        .collect()
}

/// The paths of the message sends the server received.
async fn sends(server: &MatrixMockServer) -> Vec<String> {
    requests(server, "/send/m.room.message/")
        .await
        .iter()
        .map(|r| r.url.path().to_owned())
        .collect()
}

/// The bodies of the message sends.
async fn bodies(server: &MatrixMockServer) -> Vec<Value> {
    requests(server, "/send/m.room.message/")
        .await
        .iter()
        .map(|r| r.body_json::<Value>().unwrap())
        .collect()
}

fn text() -> RoomMessageEventContent {
    RoomMessageEventContent::text_plain("hello")
}

fn rate_limited(retry_after_ms: u64) -> ResponseTemplate {
    ResponseTemplate::new(429).set_body_json(json!({
        "errcode": "M_LIMIT_EXCEEDED",
        "error": "Too many requests",
        "retry_after_ms": retry_after_ms,
    }))
}

// ── Keys and transaction IDs ────────────────────────────────────────────────

#[test]
fn the_same_key_gives_the_same_transaction_id() {
    let a = txn_for("calendar:daily:2026-10-30:!room:house.org");
    assert_eq!(a, txn_for("calendar:daily:2026-10-30:!room:house.org"));
    assert_ne!(a, txn_for("calendar:daily:2026-10-31:!room:house.org"));
    assert!(
        a.as_str().starts_with("mxbot-") && a.as_str().len() == 38,
        "{a}"
    );
    assert!(a
        .as_str()
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-'));
}

#[test]
fn a_send_key_names_job_occurrence_and_room() {
    let one = room_id!("!one:house.org");
    let two = room_id!("!two:house.org");
    let key = SendKey::new("calendar:daily", Occurrence::id("2026-10-30"));
    // the scheme bots used with txn_for, so a key keeps its ID across the move to the port
    assert_eq!(
        key.txn_in(one),
        txn_for("calendar:daily:2026-10-30:!one:house.org")
    );
    assert_ne!(key.txn_in(one), key.txn_in(two));
    assert_eq!(key.txn_in(one), key.clone().txn_in(one));
    assert_ne!(key.part(0).txn_in(one), key.txn_in(one));
    assert_ne!(key.part(0).txn_in(one), key.part(1).txn_in(one));
    assert_ne!(
        SendKey::new("notice", 1u64).txn_in(one),
        SendKey::new("notice", 2u64).txn_in(one)
    );
    let fresh = SendKey::fresh();
    assert_eq!(fresh.txn_in(one), fresh.txn_in(one));
    assert_ne!(fresh.txn_in(one), fresh.txn_in(two));
    assert_ne!(fresh.txn_in(one), SendKey::fresh().txn_in(one));
    let stored = SendKey::stored("deals-outbox-17");
    assert_eq!(stored.txn_in(one).as_str(), "deals-outbox-17");
    assert_eq!(stored.part(2).txn_in(two).as_str(), "deals-outbox-17-2");
    // a key the bot made at run time: its name and the room, as `txn_for` gave it before
    let made = SendKey::made("members-hold:!r:1");
    assert_eq!(
        made.txn_in(one),
        txn_for("members-hold:!r:1:!one:house.org")
    );
    assert_ne!(made.txn_in(one), made.txn_in(two));
}

/// The SDK's waits between `attempts` attempts (`http_client/native.rs`: doubling from
/// 0.5 s, no jitter, each capped by `max_retry_time`, here [`MAX_DELAY`]).
fn sdk_waits(attempts: usize) -> Vec<Duration> {
    let mut wait = Duration::from_millis(500);
    let mut waits = Vec::new();
    for _ in 1..attempts {
        waits.push(wait.min(MAX_DELAY));
        wait = (wait * 2).min(MAX_DELAY);
    }
    waits
}

#[test]
fn the_default_attempts_wait_through_most_of_the_deadline() {
    let waits = sdk_waits(ATTEMPTS);
    let secs: Vec<f32> = waits.iter().map(Duration::as_secs_f32).collect();
    assert_eq!(secs, vec![0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0]);
    let total: Duration = waits.iter().sum();
    assert_eq!(total, Duration::from_millis(91_500));
    // most of the deadline, and room left for the requests themselves
    assert!(total >= DEADLINE * 3 / 4 && total + Duration::from_secs(20) <= DEADLINE);
}

#[tokio::test]
async fn the_sdk_waits_as_the_model_says() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .respond_with(ResponseTemplate::new(500))
        .mount()
        .await;
    let started = Instant::now();
    post_with(
        &room,
        &Message::plain("x"),
        &SendKey::fresh(),
        Retry::default().attempts(4),
    )
    .await
    .unwrap_err();
    let took = started.elapsed();
    let model: Duration = sdk_waits(4).iter().sum();
    assert_eq!(sends(&server).await.len(), 4);
    assert!(
        took >= model && took < model + Duration::from_secs(2),
        "{took:?} against {model:?}"
    );
}

#[test]
fn a_deadline_that_has_passed_leaves_one_attempt() {
    assert_eq!(Retry::default().limit(), ATTEMPTS);
    let (attempts, at) = Retry::default().attempts(3).plan();
    assert_eq!(attempts, 3);
    assert!(at.is_some_and(|at| at > Instant::now() + DEADLINE - Duration::from_secs(1)));
    let (attempts, at) = Retry::until(Instant::now() + Duration::from_secs(60)).plan();
    assert!(attempts > ATTEMPTS && at.is_some());
    let (attempts, at) = Retry::until(Instant::now()).plan();
    assert_eq!((attempts, at), (1, None));
}

#[test]
fn a_send_past_its_deadline_is_transient_and_one_outside_the_room_is_not() {
    assert_eq!(classify_error(&deadline_passed()), (true, None));
    assert!(is_deadline(&deadline_passed()));
    assert_eq!(
        classify_error(&not_in_room(room_id!("!gone:example.org"))),
        (false, None)
    );
}

// ── The retry layer ─────────────────────────────────────────────────────────

#[tokio::test]
async fn a_rate_limited_send_waits_and_succeeds_with_the_same_transaction_id() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .respond_with(rate_limited(20))
        .up_to_n_times(1)
        .mount()
        .await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;

    let txn = txn_for("rate limited");
    let event = send_with_retry_txn(&room, text(), &txn).await.unwrap();
    assert_eq!(event, event_id!("$sent:example.org"));
    let sends = sends(&server).await;
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert!(
        sends.iter().all(|path| path.ends_with(txn.as_str())),
        "one transaction ID: {sends:?}"
    );
}

#[tokio::test]
async fn a_refused_send_is_not_retried() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .respond_with(matrix_error(403, "M_FORBIDDEN"))
        .mount()
        .await;

    let error = send_with_retry(&room, text()).await.unwrap_err();
    assert_eq!(
        error.as_client_api_error().map(|e| e.status_code.as_u16()),
        Some(403),
        "{error}"
    );
    assert_eq!(sends(&server).await.len(), 1);
}

#[tokio::test]
async fn a_send_makes_at_most_its_attempts_in_requests() {
    // A client set up as the bots' is (`session.rs`: three attempts per request), and a
    // server that keeps asking to wait a moment: the SDK's attempts are the only ones, not
    // three inside each of the wrapper's four (twelve).
    let server = MatrixMockServer::new().await;
    let room = room_with(
        &server,
        RequestConfig::new()
            .timeout(Duration::from_secs(30))
            .retry_limit(3),
    )
    .await;
    server
        .mock_room_send()
        .respond_with(rate_limited(10))
        .mount()
        .await;

    let error = send_with_retry(&room, text()).await.unwrap_err();
    assert!(classify_error(&error).0, "{error}");
    let made = sends(&server).await;
    assert!(made.len() <= ATTEMPTS, "{} requests", made.len());
    assert_eq!(made.len(), ATTEMPTS);
    assert_eq!(
        made.iter().collect::<HashSet<_>>().len(),
        1,
        "one transaction ID"
    );

    let key = SendKey::new("test", 1u64);
    let message = Message::plain("hello");
    post_with(&room, &message, &key, Retry::default().attempts(3))
        .await
        .unwrap_err();
    assert_eq!(sends(&server).await.len(), ATTEMPTS + 3);
}

#[tokio::test]
async fn a_server_that_asks_to_wait_too_long_ends_the_send_at_its_deadline() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    // ten minutes: the SDK would wait that long, uncapped
    server
        .mock_room_send()
        .respond_with(rate_limited(600_000))
        .mount()
        .await;

    let started = Instant::now();
    let retry = Retry::default().within(Duration::from_millis(500));
    let error = post_with(&room, &Message::plain("hi"), &SendKey::fresh(), retry)
        .await
        .unwrap_err();
    assert!(is_deadline(&error), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(sends(&server).await.len(), 1);
}

#[tokio::test]
async fn a_network_error_is_retried_until_the_attempts_are_used_up() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, Some(Duration::from_millis(200))).await;
    // no answer in time: the client gives up on each request (a network error)
    server
        .mock_room_send()
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
        .mount()
        .await;

    let key = SendKey::new("network down", 1u64);
    let error = post_with(
        &room,
        &Message::plain("hello"),
        &key,
        Retry::default().attempts(3),
    )
    .await
    .unwrap_err();
    assert!(error.as_client_api_error().is_none(), "{error}");
    assert!(classify_error(&error).0);
    let sends = sends(&server).await;
    assert_eq!(sends.len(), 3, "{sends:?}");
    let txn = key.txn_in(room.room_id());
    assert!(sends.iter().all(|path| path.ends_with(txn.as_str())));
}

#[tokio::test]
async fn a_changed_identity_nobody_can_accept_ends_the_send() {
    // The identity-change path: the error names someone whose identity the bot knows no
    // violation of (here: no identity at all), so there is nothing to accept and the send
    // is not repeated. (Accepting a real changed identity needs two cross-signed clients.)
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    let error = matrix_sdk::Error::from(OlmError::SessionRecipientCollectionError(
        SessionRecipientCollectionError::VerifiedUserChangedIdentity(vec![user_id!(
            "@someone:example.org"
        )
        .to_owned()]),
    ));
    assert!(crate::trust::changed_identities(&error).is_some());
    assert!(!accepted_changed_identity(&room, &error).await);
}

#[tokio::test]
async fn only_the_statuses_a_server_gets_over_are_retried() {
    for (status, sent) in [(408, 2), (520, 2), (501, 1), (505, 1)] {
        let server = MatrixMockServer::new().await;
        let room = joined_room(&server, None).await;
        server
            .mock_room_send()
            .respond_with(ResponseTemplate::new(status))
            .up_to_n_times(1)
            .mount()
            .await;
        server
            .mock_room_send()
            .ok(event_id!("$sent:example.org"))
            .mount()
            .await;
        let result = post(&room, &Message::plain("hello"), &SendKey::fresh()).await;
        assert_eq!(sends(&server).await.len(), sent, "status {status}");
        assert_eq!(result.is_ok(), sent == 2, "status {status}");
    }
}

#[tokio::test]
async fn one_transaction_id_across_attempts_and_a_repeat_after_a_restart() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount()
        .await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;

    let key = SendKey::new("report", Occurrence::id("2026-11-28"));
    let message = Message::plain("the report");
    assert_eq!(
        post(&room, &message, &key).await.unwrap(),
        event_id!("$sent:example.org")
    );
    // the same send again (the bot restarted before it noted the event)
    post(&room, &message, &key).await.unwrap();
    let sends = sends(&server).await;
    assert_eq!(sends.len(), 3, "{sends:?}");
    let txn = key.txn_in(room.room_id());
    assert!(
        sends
            .iter()
            .all(|path| path.ends_with(&format!("/send/m.room.message/{txn}"))),
        "{sends:?}"
    );
}

// ── What goes out ───────────────────────────────────────────────────────────

#[tokio::test]
async fn interpolated_text_is_shown_as_it_is_and_mentions_nobody() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;

    // a value from outside (an MQTT payload, a title, a name)
    let payload = "@eve:evil.org **now** [click](https://evil.example) at @12:30";
    let plain = Message::text(Text::new().markup("🔥 Heating: ").push(payload));
    let marked = Message::text(Text::new().markup("🔥 **Heating** ").push(payload));
    post(&room, &plain, &SendKey::fresh()).await.unwrap();
    post(&room, &marked, &SendKey::fresh()).await.unwrap();

    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["body"], format!("🔥 Heating: {payload}"));
    assert!(sent[0].get("formatted_body").is_none(), "{}", sent[0]);
    assert_eq!(sent[0]["m.mentions"], json!({}), "{}", sent[0]);
    assert_eq!(sent[1]["body"], format!("🔥 Heating {payload}"));
    let html = sent[1]["formatted_body"].as_str().unwrap();
    assert_eq!(
        html,
        "🔥 <strong>Heating</strong> @eve:evil.org **now** [click](https://evil.example) at @12:30"
    );
    assert!(!html.contains("<a "), "{html}");
    assert_eq!(sent[1]["m.mentions"], json!({}), "{}", sent[1]);
}

#[cfg(feature = "markdown")]
#[tokio::test]
async fn interpolated_text_in_markdown_is_shown_as_it_is_and_mentions_nobody() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;

    let topic = "@eve:evil.org **now** [click](https://evil.example) <b>x</b> &amp;";
    let message = Message::markdown(Text::new().markup("## Topics\n- ").push(topic));
    post(&room, &message, &SendKey::fresh()).await.unwrap();

    let sent = &bodies(&server).await[0];
    // the plain body as before: the Markdown with the value as it is
    assert_eq!(sent["body"], format!("## Topics\n- {topic}"));
    let html = sent["formatted_body"].as_str().unwrap();
    assert_eq!(
        html,
        "<h2>Topics</h2>\n<ul>\n<li>@eve:evil.org **now** [click](https://evil.example) \
         &lt;b&gt;x&lt;/b&gt; &amp;amp;</li>\n</ul>"
    );
    assert_eq!(sent["m.mentions"], json!({}));
}

#[tokio::test]
async fn only_explicit_mentions_notify() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;

    let alice = user_id!("@alice:example.org");
    let bob = user_id!("@bob:example.org");
    let message = Message::text(
        Text::new()
            .mention(alice, "Alice")
            .push(" and ")
            .pill(bob, "Bob"),
    )
    .mention(user_id!("@carol:example.org"));
    post(&room, &message, &SendKey::fresh()).await.unwrap();

    let sent = &bodies(&server).await[0];
    assert_eq!(sent["body"], "Alice and Bob");
    assert_eq!(
        sent["formatted_body"],
        r#"<a href="https://matrix.to/#/@alice:example.org">Alice</a> and <a href="https://matrix.to/#/@bob:example.org">Bob</a>"#
    );
    assert_eq!(
        sent["m.mentions"],
        json!({"user_ids": ["@alice:example.org", "@carol:example.org"]})
    );
}

#[tokio::test]
async fn a_reaction_and_its_redaction_go_out_with_their_keys() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$reaction:example.org"))
        .mount()
        .await;
    server
        .mock_room_redact()
        .ok(event_id!("$redaction:example.org"))
        .mount()
        .await;

    let target = event_id!("$plan:example.org");
    let key = SendKey::new("buttons", target);
    let sent = crate::reaction::buttons(&room, target, &["✅", "🆘"], &key).await;
    assert!(sent.iter().all(Result::is_ok));
    let reactions = requests(&server, "/send/m.reaction/").await;
    assert_eq!(reactions.len(), 2);
    assert!(reactions[0]
        .url
        .path()
        .ends_with(key.part(0).txn_in(room.room_id()).as_str()));
    assert_eq!(
        reactions[1].body_json::<Value>().unwrap(),
        json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": "🆘"}})
    );

    let reaction = event_id!("$reaction:example.org");
    let undo = SendKey::new("unreact", reaction);
    let redaction = crate::reaction::unreact(&room, reaction, &undo)
        .await
        .unwrap();
    assert_eq!(redaction, event_id!("$redaction:example.org"));
    let redactions = requests(&server, "/redact/").await;
    assert_eq!(redactions.len(), 1);
    assert!(redactions[0].url.path().ends_with(&format!(
        "/redact/{reaction}/{}",
        undo.txn_in(room.room_id())
    )));
}

#[tokio::test]
async fn a_file_is_uploaded_once_and_sent_with_its_relation() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_authenticated_media_config()
        .ok_default()
        .mount()
        .await;
    server
        .mock_upload()
        .ok(matrix_sdk::ruma::mxc_uri!("mxc://example.org/pdf"))
        .expect(1)
        .mount()
        .await;
    server
        .mock_room_send()
        .ok(event_id!("$file:example.org"))
        .mount()
        .await;

    let file = Arc::new(Attachment::new(
        "plan.pdf",
        mime::APPLICATION_PDF,
        b"%PDF".to_vec(),
    ));
    let answer = event_id!("$command:example.org");
    let message = Message::file(file).reply_to(answer);
    post(&room, &message, &SendKey::fresh()).await.unwrap();

    let sent = &bodies(&server).await[0];
    assert_eq!(sent["msgtype"], "m.file");
    assert_eq!(sent["url"], "mxc://example.org/pdf");
    assert_eq!(sent["body"], "plan.pdf");
    assert_eq!(
        sent["m.relates_to"]["m.in_reply_to"]["event_id"],
        answer.as_str()
    );
    assert_eq!(sent["m.mentions"], json!({}));
}

#[tokio::test]
async fn pins_change_from_the_servers_list_and_keep_peoples_pins() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    let people = event_id!("$people:example.org");
    let old = event_id!("$old:example.org");
    let new = event_id!("$new:example.org");
    let bot = room.own_user_id().to_owned();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"/state/m\.room\.pinned_events/?$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"pinned": [old, people]})))
        .mount(server.server())
        .await;
    for (event, sender) in [(old, bot.as_str()), (people, "@someone:example.org")] {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(format!(
                "/event/.*{}",
                event.localpart()
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "m.room.message", "event_id": event, "sender": sender,
                "origin_server_ts": 1, "room_id": ROOM,
                "content": {"msgtype": "m.text", "body": "x"},
            })))
            .mount(server.server())
            .await;
    }
    server
        .mock_room_send_state()
        .ok(event_id!("$pins:example.org"))
        .mount()
        .await;

    let outcome = crate::pins::apply(&room, &Pins::new().pin(new).unpin_own())
        .await
        .unwrap();
    assert_eq!(
        outcome,
        PinOutcome::Changed(vec![people.to_owned(), new.to_owned()])
    );
    let writes = requests(&server, "/state/m.room.pinned_events").await;
    let puts: Vec<_> = writes
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .collect();
    assert_eq!(puts.len(), 1);
    assert_eq!(
        puts[0].body_json::<Value>().unwrap(),
        json!({"pinned": [people, new]})
    );
}

#[tokio::test]
async fn pins_are_not_written_when_the_list_cannot_be_read() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"/state/m\.room\.pinned_events/?$",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(server.server())
        .await;

    let change = Pins::new().pin(event_id!("$new:example.org"));
    assert!(crate::pins::apply(&room, &change).await.is_err());
    let writes = requests(&server, "/state/m.room.pinned_events").await;
    assert!(writes.iter().all(|r| r.method.as_str() == "GET"));
}

#[tokio::test]
async fn the_admins_are_told_in_each_of_their_direct_chats() {
    let server = MatrixMockServer::new().await;
    let client = server.client_builder().build().await;
    let bot = client.user_id().unwrap().to_string();
    let admin = "@admin:example.org";
    let member = |user: &str| {
        json!({
            "type": "m.room.member", "state_key": user, "sender": user,
            "event_id": format!("$join-{user}"), "origin_server_ts": 1,
            "content": {"membership": "join"},
        })
    };
    let dm = room_id!("!dm:example.org");
    let shared = room_id!("!shared:example.org");
    server
        .mock_sync()
        .ok_and_run(&client, |builder| {
            for (room, count) in [(dm, 2), (shared, 5)] {
                let mut joined = JoinedRoomBuilder::new(room).set_joined_members_count(count);
                for event in [member(&bot), member(admin)] {
                    joined = joined.add_state_event(
                        matrix_sdk::ruma::serde::Raw::new(&event)
                            .unwrap()
                            .cast_unchecked(),
                    );
                }
                builder.add_joined_room(joined);
            }
            builder.add_custom_global_account_data(json!({
                "type": "m.direct", "content": {admin: [dm]},
            }));
        })
        .await;
    server.mock_room_state_encryption().plain().mount().await;
    server
        .mock_room_send()
        .ok(event_id!("$notice:example.org"))
        .mount()
        .await;

    let admins = HashSet::from([user_id!("@admin:example.org").to_owned()]);
    let chat = MatrixChat::new(client.clone(), Admins::new(admins));
    let key = SendKey::new("alert", 3u64);
    let sent = chat
        .tell_admins(&Message::plain("⚠️ Disk full").notice(), &key)
        .await
        .unwrap();
    assert_eq!(
        sent,
        vec![(dm.to_owned(), event_id!("$notice:example.org").to_owned())]
    );
    let sends = sends(&server).await;
    assert_eq!(sends.len(), 1);
    assert!(sends[0].contains(dm.as_str()) && sends[0].ends_with(key.txn_in(dm).as_str()));
    assert!(chat
        .post(
            room_id!("!elsewhere:example.org"),
            &Message::plain("x"),
            &key
        )
        .await
        .is_err_and(|e| classify_error(&e) == (false, None)));
}

// ── The fake does what the homeserver does ──────────────────────────────────

/// One bot flow against any [`Chat`]: post, the same post again, an edit, two buttons, one
/// taken back, a pin.
async fn script(chat: &impl Chat, room: &RoomId) -> Vec<OwnedEventId> {
    let key = SendKey::new("menu", 1u64);
    let menu = Message::text(Text::new().markup("**Menu** for ").push("Floor *1*"));
    let first = chat.post(room, &menu, &key).await.unwrap();
    let again = chat.post(room, &menu, &key).await.unwrap();
    let edit = Message::text("Menu (closed)").edit(&first, Notify::Nobody);
    let edited = chat.post(room, &edit, &key.part("closed")).await.unwrap();
    let buttons = chat.buttons(room, &first, &["1️⃣", "2️⃣"], &key).await;
    let two = buttons[1].as_ref().unwrap().clone();
    let undone = chat.unreact(room, &two, &key.part("undo")).await.unwrap();
    vec![first, again, edited, two, undone]
}

#[tokio::test]
async fn the_fake_answers_as_the_homeserver_does() {
    let fake = FakeChat::new();
    let room = room_id!("!room:example.org");
    let ids = script(&fake, room).await;
    assert_eq!(ids[0], ids[1], "a repeat is answered with the first event");
    assert_eq!(fake.bodies(), vec!["Menu for Floor *1*".to_owned()]);
    assert_eq!(fake.shown(&ids[0]).as_deref(), Some("Menu (closed)"));
    assert_eq!(fake.reactions_to(&ids[0]), vec!["1️⃣".to_owned()]);
    assert_eq!(fake.redacted(), vec![ids[3].to_string()]);

    // the same flow on the mock homeserver: the same requests, the same contents
    let server = MatrixMockServer::new().await;
    let matrix_room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;
    server
        .mock_room_redact()
        .ok(event_id!("$redaction:example.org"))
        .mount()
        .await;
    let chat = MatrixChat::new(matrix_room.client(), Admins::default());
    script(&chat, room).await;
    let mut sent = Vec::new();
    for request in server.server().received_requests().await.unwrap() {
        let path = request.url.path().to_owned();
        if path.contains("/send/") || path.contains("/redact/") {
            let txn = path.rsplit('/').next().unwrap().to_owned();
            sent.push((txn, request.body_json::<Value>().unwrap()));
        }
    }
    // the fake keeps one event per transaction ID, the server got the repeat as well
    let homeserver: Vec<_> = sent
        .iter()
        .enumerate()
        .filter(|(i, (txn, _))| !sent[..*i].iter().any(|(t, _)| t == txn))
        .map(|(_, (txn, body))| (txn.clone(), body.clone()))
        .collect();
    let fake_events: Vec<_> = fake
        .events()
        .into_iter()
        .map(|e| (e.txn.to_string(), e.content))
        .collect();
    assert_eq!(fake_events.len(), homeserver.len());
    for ((fake_txn, fake_body), (txn, body)) in fake_events.iter().zip(&homeserver) {
        assert_eq!(fake_txn, txn);
        if body.get("redacts").is_some() || fake_body.get("redacts").is_some() {
            // the redaction's target is in the path, not in the body
            continue;
        }
        // the event IDs differ ($fake-n, $sent): compare what does not name one
        let strip = |mut v: Value| {
            if let Some(rel) = v.get_mut("m.relates_to") {
                rel.as_object_mut().unwrap().remove("event_id");
            }
            v
        };
        assert_eq!(strip(fake_body.clone()), strip(body.clone()));
    }
}

#[tokio::test]
async fn the_fake_fails_when_told_and_keeps_peoples_pins() {
    use crate::testing::Failure;
    let room = room_id!("!room:example.org");
    let dm = room_id!("!dm:example.org");
    let fake = FakeChat::with_admin_rooms([dm]);
    let key = SendKey::new("game", 1u64);
    let first = fake
        .post(room, &Message::plain("round 1"), &key)
        .await
        .unwrap();
    fake.pinned_by_someone(room, event_id!("$people:example.org"));
    fake.pin(room, &first).await.unwrap();
    let second = fake
        .post(room, &Message::plain("round 2"), &key.part(2))
        .await
        .unwrap();
    let outcome = fake
        .set_pins(room, &Pins::new().pin(&second).unpin_own())
        .await
        .unwrap();
    assert_eq!(
        outcome,
        PinOutcome::Changed(vec![
            event_id!("$people:example.org").to_owned(),
            second.clone()
        ])
    );
    assert_eq!(fake.pinned(room).len(), 2);

    fake.fail(Some(Failure::Transient));
    let error = fake
        .post(room, &Message::plain("x"), &SendKey::fresh())
        .await
        .unwrap_err();
    assert!(classify_error(&error).0);
    fake.fail(None);
    let told = fake
        .tell_admins(&Message::plain("hi"), &SendKey::new("hello", 1u64))
        .await
        .unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].0, dm);
}

#[cfg(feature = "schedule")]
#[tokio::test]
async fn a_scheduled_message_keeps_the_transaction_ids_of_scheduled_posts() {
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server
        .mock_room_send()
        .ok(event_id!("$sent:example.org"))
        .mount()
        .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let key = "calendar:daily:2026-10-30";
    let delivered =
        crate::schedule::post_message([room.clone()], &Message::plain("today"), key, deadline)
            .await;
    assert_eq!(delivered.sent.len(), 1);
    let sends = sends(&server).await;
    assert!(sends[0].ends_with(txn_for(&format!("{key}:{ROOM}")).as_str()));
}

// ── Cleartext mentions ──────────────────────────────────────────────────────

/// The setting is the process's: the tests that change it take turns.
static SETTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const BOB: &str = "@bob:example.org";
const E2E: &str = "!e2e:example.org";
const EXCEPT: &str = "!except:example.org";

/// Two encrypted rooms on a mock server with crypto, the bot alone in them.
async fn encrypted_rooms(server: &MatrixMockServer) -> (Room, Room) {
    use matrix_sdk::ruma::{RoomVersionId, UserId};
    use matrix_sdk_test::{event_factory::EventFactory, TestDevice, User};
    server.mock_crypto_endpoints_preset().await;
    server
        .mock_room_state_encryption()
        .encrypted()
        .mount()
        .await;
    let alice: &UserId = User::Alice.into();
    let client = server
        .client_builder_for_crypto_end_to_end(alice, TestDevice::Default.into())
        .on_builder(|builder| builder.request_config(RequestConfig::new().disable_retry()))
        .build()
        .await;
    let mut rooms = Vec::new();
    for id in [E2E, EXCEPT] {
        let room_id = matrix_sdk::ruma::RoomId::parse(id).unwrap();
        let f = EventFactory::new().sender(alice).room(&room_id);
        rooms.push(
            server
                .sync_room(
                    &client,
                    JoinedRoomBuilder::new(&room_id)
                        .add_state_event(f.create(alice, RoomVersionId::V1))
                        .add_state_event(f.room_encryption()),
                )
                .await,
        );
    }
    server
        .mock_get_members()
        .ok(vec![EventFactory::new()
            .sender(alice)
            .room(room_id!("!e2e:example.org"))
            .member(alice)
            .into_raw()])
        .mount()
        .await;
    server.mock_room_send().ok(event_id!("$sent")).mount().await;
    let except = rooms.pop().unwrap();
    (rooms.pop().unwrap(), except)
}

/// What the server received as sends since the last call, as (event type, room, body).
async fn sent_bodies(server: &MatrixMockServer, seen: &mut usize) -> Vec<(String, String, Value)> {
    let all = requests(server, "/send/").await;
    let new = all[*seen..]
        .iter()
        .map(|r| {
            let parts: Vec<&str> = r.url.path().split('/').collect();
            let at = parts.iter().position(|p| *p == "send").unwrap();
            let room = urlencoding_decode(parts[at - 1]);
            (
                parts[at + 1].to_owned(),
                room,
                serde_json::from_slice(&r.body).unwrap(),
            )
        })
        .collect();
    *seen = all.len();
    new
}

fn urlencoding_decode(part: &str) -> String {
    part.replace("%21", "!").replace("%3A", ":")
}

/// The cleartext `m.mentions` of the one encrypted send in `sent`.
fn cleartext(sent: &[(String, String, Value)]) -> Option<Value> {
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (kind, _, body) = &sent[0];
    assert_eq!(kind, "m.room.encrypted", "{body}");
    assert!(body["ciphertext"].is_string(), "{body}");
    body.get("m.mentions").cloned()
}

fn to_bob() -> Message {
    Message::text(
        Text::new()
            .markup("hi ")
            .mention(user_id!("@bob:example.org"), "Bob"),
    )
}

#[tokio::test]
async fn mentions_go_into_the_cleartext_of_encrypted_events_where_the_setting_says() {
    let _turn = SETTING.lock().await;
    let server = MatrixMockServer::new().await;
    let (room, except) = encrypted_rooms(&server).await;
    let key = || SendKey::fresh();
    let mut seen = 0;
    let bob = json!({ "user_ids": [BOB] });
    set_cleartext_mentions(CleartextMentions {
        on: true,
        except: HashSet::from([except.room_id().to_owned()]),
    });

    // a message naming someone: copied; one naming nobody (`{}`): not
    post(&room, &to_bob(), &key()).await.unwrap();
    assert_eq!(
        cleartext(&sent_bodies(&server, &mut seen).await),
        Some(bob.clone())
    );
    post(&room, &Message::plain("hi all"), &key())
        .await
        .unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
    post(&room, &Message::plain("hi all").mention_room(), &key())
        .await
        .unwrap();
    assert_eq!(
        cleartext(&sent_bodies(&server, &mut seen).await),
        Some(json!({ "room": true }))
    );
    // a room excepted: never
    post(&except, &to_bob(), &key()).await.unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);

    // edits: the edit's own mentions (who it notifies), none for a quiet one
    let target = event_id!("$plan:example.org");
    post(&room, &to_bob().edit(target, Notify::Everyone), &key())
        .await
        .unwrap();
    assert_eq!(
        cleartext(&sent_bodies(&server, &mut seen).await),
        Some(bob.clone())
    );
    post(&room, &to_bob().edit(target, Notify::Nobody), &key())
        .await
        .unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
    post(
        &room,
        &to_bob().edit(
            target,
            Notify::only_new([user_id!("@bob:example.org").to_owned()]),
        ),
        &key(),
    )
    .await
    .unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);

    // a file: its mentions like a message's
    server
        .mock_authenticated_media_config()
        .ok_default()
        .mount()
        .await;
    server
        .mock_upload()
        .ok(matrix_sdk::ruma::mxc_uri!("mxc://example.org/file"))
        .mount()
        .await;
    let file = Arc::new(Attachment::new(
        "plan.pdf",
        mime::APPLICATION_PDF,
        b"%PDF".to_vec(),
    ));
    post(
        &room,
        &Message::file(file.clone()).mention(user_id!("@bob:example.org")),
        &key(),
    )
    .await
    .unwrap();
    assert_eq!(
        cleartext(&sent_bodies(&server, &mut seen).await),
        Some(bob.clone())
    );
    post(&room, &Message::file(file.clone()), &key())
        .await
        .unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);

    // a reaction goes out unencrypted and carries none
    crate::reaction::react(&room, target, "✅", &key())
        .await
        .unwrap();
    let sent = sent_bodies(&server, &mut seen).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "m.reaction");
    assert!(sent[0].2.get("m.mentions").is_none(), "{:?}", sent[0].2);

    // the old wrappers go the same way
    #[allow(deprecated)]
    {
        let content = RoomMessageEventContent::text_plain("hi bob").add_mentions(
            matrix_sdk::ruma::events::Mentions::with_user_ids([
                user_id!("@bob:example.org").to_owned()
            ]),
        );
        send_with_retry(&room, content.clone()).await.unwrap();
        assert_eq!(
            cleartext(&sent_bodies(&server, &mut seen).await),
            Some(bob.clone())
        );
        send_with_retry(&except, content).await.unwrap();
        assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
        send_raw_with_retry_txn(
            &room,
            "m.room.message",
            to_bob().to_json(None),
            &TransactionId::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            cleartext(&sent_bodies(&server, &mut seen).await),
            Some(bob.clone())
        );
        crate::media::send(&room, &file).await.unwrap();
        assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
    }

    // switched off: nowhere
    set_cleartext_mentions(CleartextMentions {
        on: false,
        except: HashSet::new(),
    });
    post(&room, &to_bob(), &key()).await.unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
    post(&room, &to_bob().edit(target, Notify::Everyone), &key())
        .await
        .unwrap();
    assert_eq!(cleartext(&sent_bodies(&server, &mut seen).await), None);
    set_cleartext_mentions(CleartextMentions::default());
}

#[tokio::test]
async fn an_unencrypted_room_gets_the_message_as_it_is_whatever_the_setting() {
    let _turn = SETTING.lock().await;
    let server = MatrixMockServer::new().await;
    let room = joined_room(&server, None).await;
    server.mock_room_send().ok(event_id!("$sent")).mount().await;
    let mut seen = 0;
    for on in [true, false] {
        set_cleartext_mentions(CleartextMentions {
            on,
            except: HashSet::new(),
        });
        post(&room, &to_bob(), &SendKey::fresh()).await.unwrap();
        let sent = sent_bodies(&server, &mut seen).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "m.room.message");
        assert_eq!(sent[0].2, to_bob().to_json(None));
    }
    set_cleartext_mentions(CleartextMentions::default());
}

#[tokio::test]
async fn the_bot_takes_the_setting_from_its_matrix_table() {
    let _turn = SETTING.lock().await;
    let homeserver = crate::testing::Homeserver::new().await;
    let store = tempfile::tempdir().unwrap();
    let mut matrix = homeserver.matrix_config();
    matrix.cleartext_mentions_except = vec![room_id!("!quiet:example.org").to_owned()];
    set_cleartext_mentions(CleartextMentions {
        on: false,
        except: HashSet::new(),
    });
    let _bot = crate::Bot::builder("test-bot", "0.0.0")
        .store_path(store.path())
        .start(&matrix, &crate::testing::security(""))
        .await
        .unwrap();
    let setting = cleartext_mentions();
    assert!(setting.applies_in(room_id!("!room:example.org")));
    assert!(!setting.applies_in(room_id!("!quiet:example.org")));
    set_cleartext_mentions(CleartextMentions::default());
}

#[test]
fn quick_retries_are_for_the_test_thread_that_asks() {
    let default = Retry::default();
    assert_eq!(default, Retry::default().attempts(ATTEMPTS));
    std::thread::spawn(|| {
        crate::testing::quick_retries();
        assert_eq!(Retry::default(), Retry::default().attempts(2));
    })
    .join()
    .unwrap();
    assert_eq!(
        Retry::default(),
        default,
        "another thread's ask is not this one's"
    );
}
