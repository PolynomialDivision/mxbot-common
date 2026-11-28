//! A mock homeserver for tests (feature `testing`): a bot started against it as in production.
//!
//! [`Homeserver`] is matrix-sdk's [`MatrixMockServer`] with what [`crate::Bot::start`] and the
//! first sync ask of a server already answered: the server's versions, whose session the token
//! is (`whoami`), the device keys, the key backup, an empty sync. These answers have a low
//! priority, so a test overrides any of them by mounting its own on [`Homeserver::server`]
//! (the SDK's `mock_*` endpoints, or [`wiremock`] directly). The bot's account, device and token
//! are [`BOT_USER`], [`BOT_DEVICE`] and [`ACCESS_TOKEN`]; [`Homeserver::matrix_config`] is its
//! `[matrix]` table.
//!
//! The SDK's builders for sync responses and events are [`sdk_test`] (`JoinedRoomBuilder`,
//! `event_factory::EventFactory`, …).

use std::path::Path;

use matrix_sdk::ruma::{DeviceId, UserId};
use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path_regex},
    Mock, ResponseTemplate,
};

pub use matrix_sdk::test_utils::mocks::MatrixMockServer;
pub use matrix_sdk_test as sdk_test;
pub use wiremock;

use crate::{
    config::{MatrixConfig, SecurityConfig},
    Bot,
};

/// The bot's account on the mock homeserver.
pub const BOT_USER: &str = "@bot:example.org";
/// The bot's device.
pub const BOT_DEVICE: &str = "BOTDEVICE";
/// The bot's access token.
pub const ACCESS_TOKEN: &str = "bot-access-token";

/// The priority of the default answers: below wiremock's default (5), so a test's own mock of
/// the same endpoint wins.
const DEFAULT_PRIORITY: u8 = 10;

/// A mock homeserver that a bot can start against (see the module docs).
pub struct Homeserver {
    server: MatrixMockServer,
}

impl Homeserver {
    /// A homeserver where the token is the bot's, for its device, and which holds no keys of
    /// that device yet.
    pub async fn new() -> Self {
        let homeserver = Self {
            server: MatrixMockServer::new().await,
        };
        homeserver
            .default_answer(
                "GET",
                r"^/_matrix/client/versions$",
                ResponseTemplate::new(200).set_body_json(json!({
                    "versions": ["v1.1", "v1.2", "v1.3", "v1.4", "v1.5", "v1.6", "v1.7", "v1.8",
                                 "v1.9", "v1.10", "v1.11"],
                })),
            )
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/account/whoami$",
                whoami(BOT_USER, Some(BOT_DEVICE)),
            )
            .await;
        homeserver
            .default_answer(
                "POST",
                r"/keys/upload$",
                ResponseTemplate::new(200).set_body_json(json!({
                    "one_time_key_counts": {"signed_curve25519": 50},
                })),
            )
            .await;
        homeserver
            .default_answer("POST", r"/keys/query$", keys_query(None))
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/room_keys/version$",
                ResponseTemplate::new(404).set_body_json(json!({
                    "errcode": "M_NOT_FOUND",
                    "error": "No current backup version",
                })),
            )
            .await;
        homeserver
            .default_answer(
                "GET",
                r"/sync$",
                ResponseTemplate::new(200).set_body_json(json!({"next_batch": "batch-0"})),
            )
            .await;
        homeserver
    }

    /// The SDK's mock server, for the test's own answers.
    pub fn server(&self) -> &MatrixMockServer {
        &self.server
    }

    /// The bot's `[matrix]` table for this server.
    pub fn matrix_config(&self) -> MatrixConfig {
        MatrixConfig {
            homeserver: self.server.uri(),
            user_id: BOT_USER.to_owned(),
            access_token: ACCESS_TOKEN.to_owned(),
            device_id: BOT_DEVICE.to_owned(),
            recovery_key: None,
        }
    }

    /// Start the bot ([`crate::Bot::start`]) with its Matrix store in `store`.
    pub async fn start_bot(&self, store: &Path, security: &SecurityConfig) -> anyhow::Result<Bot> {
        Bot::builder("test-bot", "0.0.0")
            .store_path(store)
            .start(&self.matrix_config(), security)
            .await
    }

    /// From now on `whoami` says the token is `user`'s, for `device` (none: the server does
    /// not say).
    pub async fn whoami_answers(&self, user: &UserId, device: Option<&DeviceId>) {
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(whoami(user.as_str(), device.map(DeviceId::as_str)))
            .mount(self.server.server())
            .await;
    }

    /// From now on the server holds device keys for the bot's device, with this Ed25519 key
    /// (`/keys/query`).
    pub async fn holds_device_key(&self, ed25519: &str) {
        Mock::given(method("POST"))
            .and(path_regex(r"/keys/query$"))
            .respond_with(keys_query(Some(ed25519)))
            .mount(self.server.server())
            .await;
    }

    /// The requests the server received whose path contains `part`, oldest first.
    pub async fn requests_to(&self, part: &str) -> Vec<wiremock::Request> {
        self.server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|request| request.url.path().contains(part))
            .collect()
    }

    async fn default_answer(&self, verb: &str, path: &str, response: ResponseTemplate) {
        Mock::given(method(verb))
            .and(path_regex(path))
            .respond_with(response)
            .with_priority(DEFAULT_PRIORITY)
            .mount(self.server.server())
            .await;
    }
}

/// `[security]` from TOML, for tests (`allowed_inviters` and `allowed_rooms` default to `[]`).
pub fn security(toml: &str) -> SecurityConfig {
    let mut table: toml::Table = toml::from_str(toml).expect("a [security] table");
    for list in ["allowed_inviters", "allowed_rooms"] {
        table
            .entry(list)
            .or_insert_with(|| toml::Value::Array(Vec::new()));
    }
    table.try_into().expect("a valid [security] table")
}

/// A Matrix error answer: `status` with `errcode` (and the SDK's error text).
pub fn matrix_error(status: u16, errcode: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "errcode": errcode,
        "error": format!("{errcode} from the mock homeserver"),
    }))
}

fn whoami(user: &str, device: Option<&str>) -> ResponseTemplate {
    let mut body = json!({"user_id": user, "is_guest": false});
    if let Some(device) = device {
        body["device_id"] = Value::from(device);
    }
    ResponseTemplate::new(200).set_body_json(body)
}

fn keys_query(ed25519: Option<&str>) -> ResponseTemplate {
    let device_keys = match ed25519 {
        None => json!({}),
        Some(key) => json!({
            BOT_USER: {
                BOT_DEVICE: {
                    "user_id": BOT_USER,
                    "device_id": BOT_DEVICE,
                    "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
                    "keys": {
                        format!("curve25519:{BOT_DEVICE}"): "nn4xsdoH3UoD5DNCs3Y3pFzbQfW3A5DzqB0ESmBoIEs",
                        format!("ed25519:{BOT_DEVICE}"): key,
                    },
                    "signatures": {
                        BOT_USER: {format!("ed25519:{BOT_DEVICE}"): "not-a-signature"},
                    },
                },
            },
        }),
    };
    ResponseTemplate::new(200).set_body_json(json!({
        "device_keys": device_keys,
        "failures": {},
    }))
}
