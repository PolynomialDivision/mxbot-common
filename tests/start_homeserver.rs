//! `Bot::start` against a real homeserver: its session check ([`mxbot_common::session`]) as
//! the server answers it, which no mock can say, and that the event cache keeps nothing.
//!
//! Ignored by default. A runner starts a disposable homeserver on this machine and sets:
//!
//! * `MXBOT_IT_HOMESERVER`: `http://127.0.0.1:<port>`, nothing else is accepted
//! * `MXBOT_IT_USER`: the account
//! * `MXBOT_IT_START_SESSIONS`: two `DEVICE_ID=access_token` of that account, separated by a
//!   comma, used by nothing else
//!
//! then `cargo test --features testing --test start_homeserver -- --ignored --nocapture`.

use std::{path::Path, time::Duration};

use mxbot_common::{
    config::MatrixConfig,
    matrix_sdk::ruma::{
        api::client::{keys::get_keys, room::create_room::v3::Request as CreateRoomRequest},
        events::{
            room::{encryption::RoomEncryptionEventContent, message::RoomMessageEventContent},
            InitialStateEvent,
        },
        OwnedUserId,
    },
    session::Refused,
    sync,
    testing::security,
    Bot,
};

struct Homeserver {
    url: String,
    user: OwnedUserId,
    /// (device ID, access token)
    sessions: Vec<(String, String)>,
}

impl Homeserver {
    fn from_env() -> Self {
        let url = std::env::var("MXBOT_IT_HOMESERVER").expect("MXBOT_IT_HOMESERVER");
        assert!(
            url.starts_with("http://127.0.0.1:"),
            "refusing {url}: only a disposable homeserver on this machine"
        );
        let user = std::env::var("MXBOT_IT_USER")
            .expect("MXBOT_IT_USER")
            .parse()
            .expect("a user ID");
        let sessions: Vec<_> = std::env::var("MXBOT_IT_START_SESSIONS")
            .expect("MXBOT_IT_START_SESSIONS")
            .split(',')
            .map(|pair| {
                let (device, token) = pair.split_once('=').expect("DEVICE_ID=token");
                (device.to_owned(), token.to_owned())
            })
            .collect();
        assert_eq!(sessions.len(), 2, "two sessions of the one account");
        Self {
            url,
            user,
            sessions,
        }
    }

    async fn start(&self, session: usize, store: &Path) -> anyhow::Result<Bot> {
        // The account's identity is the recovery test's (it runs first); this device is not
        // signed by it, and `identity_based` refuses to send from an unsigned device of an
        // account that has one (SendingFromUnverifiedDevice). Not what this test is about.
        self.start_with(session, store, "encryption_strategy = \"all_devices\"")
            .await
    }

    async fn start_with(
        &self,
        session: usize,
        store: &Path,
        security_toml: &str,
    ) -> anyhow::Result<Bot> {
        let (device_id, access_token) = self.sessions[session].clone();
        let config = MatrixConfig {
            homeserver: self.url.clone(),
            user_id: self.user.to_string(),
            access_token,
            device_id,
            recovery_key: None,
            cleartext_mentions: true,
            cleartext_mentions_except: Vec::new(),
            working_reaction: true,
        };
        Bot::builder("start-test-bot", "0.0.0")
            .store_path(store)
            .start(&config, &security(security_toml))
            .await
    }
}

/// The events in a store's event cache database, if it has one.
fn cached_events(store: &Path) -> Option<i64> {
    let db = store.join("matrix-sdk-event-cache.sqlite3");
    db.exists().then(|| {
        rusqlite::Connection::open(db)
            .unwrap()
            .query_row("SELECT count(*) FROM events", [], |row| row.get(0))
            .unwrap()
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a disposable homeserver (MXBOT_IT_*)"]
async fn the_session_check_as_the_homeserver_answers_it() {
    let server = Homeserver::from_env();
    let stores = tempfile::tempdir().unwrap();
    let store = stores.path().join("first");
    let device = server.sessions[0].0.clone();

    // (a) a new device: it starts, the first sync uploads its keys
    let bot = server.start(0, &store).await.expect("a new device starts");
    let whoami = bot.client.whoami().await.unwrap();
    println!(
        "whoami: user {}, device {:?}",
        whoami.user_id, whoami.device_id
    );
    assert_eq!(whoami.user_id, server.user);
    assert_eq!(
        whoami.device_id.as_ref().map(|d| d.as_str()),
        Some(device.as_str()),
        "the homeserver names the token's device"
    );
    bot.initial_sync().await;

    // an encrypted room with a message the bot decrypts (its own, back from the sync)
    let mut request = CreateRoomRequest::new();
    request.initial_state = vec![InitialStateEvent::with_empty_state_key(
        RoomEncryptionEventContent::with_recommended_defaults(),
    )
    .to_raw_any()];
    let room_id = bot
        .client
        .create_room(request)
        .await
        .unwrap()
        .room_id()
        .to_owned();
    bot.client.sync_once(sync::sync_settings()).await.unwrap();
    let room = bot.client.get_room(&room_id).expect("the room");
    let sent = room
        .send(RoomMessageEventContent::text_plain(
            "a message the cache would keep",
        ))
        .await
        .unwrap()
        .response
        .event_id;
    bot.client.sync_once(sync::sync_settings()).await.unwrap();
    let event = room.event(&sent, None).await.unwrap();
    assert!(event.encryption_info().is_some(), "decrypted");
    let here = bot.client.encryption().ed25519_key().await.unwrap();
    drop((room, bot));
    let kept = cached_events(&store);
    println!("event cache after a decrypted message: {kept:?} events");
    assert!(matches!(kept, None | Some(0)), "{kept:?} events cached");

    // (a) the same store again: the server's keys for the device are unchanged and its own
    let bot = server
        .start(0, &store)
        .await
        .expect("the same store starts");
    let mut query = get_keys::v3::Request::new();
    query.device_keys = [(server.user.clone(), vec![device.as_str().into()])].into();
    let answer = bot.client.send(query).await.unwrap();
    let keys = answer.device_keys[&server.user][device.as_str()]
        .get_field::<std::collections::BTreeMap<String, String>>("keys")
        .unwrap()
        .unwrap();
    assert_eq!(keys[&format!("ed25519:{device}")], here);
    drop(bot);

    // (b) an empty store under the same device ID: refused, nothing uploaded
    let error = match server.start(0, &stores.path().join("wiped")).await {
        Ok(_) => panic!("a wiped store under the old device ID started"),
        Err(error) => error,
    };
    println!("refused: {error:#}");
    assert!(matches!(
        error.downcast_ref::<Refused>(),
        Some(Refused::NewStoreOldDevice { .. })
    ));
    let bot = server
        .start(0, &store)
        .await
        .expect("the old store still starts");
    drop(bot);

    // (c) an empty store under a new device ID: it starts. The account's identity (the
    // recovery test's) did not sign it: with `identity_based` (the default) the bot says so.
    let bot = server
        .start_with(1, &stores.path().join("new device"), "")
        .await
        .expect("a new device ID with an empty store starts");
    tokio::time::timeout(Duration::from_secs(60), bot.initial_sync())
        .await
        .expect("its first sync");
    let signed = mxbot_common::status::document("start-test-bot", std::time::SystemTime::now())
        .gauges
        .into_iter()
        .find(|gauge| gauge.name == "own_device_signed")
        .map(|gauge| gauge.value);
    println!("own_device_signed after (c): {signed:?}");
    assert_eq!(signed, Some(0.0), "the unsigned device is named");
}
