//! `recovery` against a real homeserver: what no mock can say, because the rules are the
//! server's (who may replace cross-signing keys, what happens to a device whose keys change).
//!
//! Ignored by default. A runner starts a disposable homeserver on this machine, logs one
//! account in three times and sets:
//!
//! * `MXBOT_IT_HOMESERVER`: `http://127.0.0.1:<port>`, nothing else is accepted
//! * `MXBOT_IT_USER`: the account
//! * `MXBOT_IT_SESSIONS`: three `DEVICE_ID=access_token`, separated by commas
//!
//! then `cargo test --test recovery_homeserver -- --ignored --nocapture`.

use std::{path::Path, time::Duration};

use matrix_sdk_crypto::CollectStrategy;
use mxbot_common::{
    config::MatrixConfig,
    matrix_sdk::{
        ruma::{
            api::client::room::create_room::v3::Request as CreateRoomRequest,
            events::{
                room::{
                    encryption::RoomEncryptionEventContent,
                    message::{MessageType, RoomMessageEventContent},
                },
                AnySyncMessageLikeEvent, AnySyncTimelineEvent, InitialStateEvent,
                SyncMessageLikeEvent,
            },
            OwnedDeviceId, OwnedUserId,
        },
        Client,
    },
    recovery::{self, Done},
    session, sync,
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
        let sessions: Vec<_> = std::env::var("MXBOT_IT_SESSIONS")
            .expect("MXBOT_IT_SESSIONS")
            .split(',')
            .map(|pair| {
                let (device, token) = pair.split_once('=').expect("DEVICE_ID=token");
                (device.to_owned(), token.to_owned())
            })
            .collect();
        assert_eq!(sessions.len(), 3, "three sessions of the one account");
        Self {
            url,
            user,
            sessions,
        }
    }

    /// A start of the bot as far as it matters here: session, first sync.
    async fn start(&self, session: usize, store: &Path, passphrase: &str) -> Client {
        let (device_id, access_token) = self.sessions[session].clone();
        let config = MatrixConfig {
            homeserver: self.url.clone(),
            user_id: self.user.to_string(),
            access_token,
            device_id,
            recovery_key: Some(passphrase.to_owned()),
            cleartext_mentions: true,
            cleartext_mentions_except: Vec::new(),
            working_reaction: true,
        };
        let (client, _) = session::build_and_restore(&config, store, CollectStrategy::AllDevices)
            .await
            .expect("the session");
        client
            .sync_once(sync::sync_settings())
            .await
            .expect("the first sync");
        client
    }

    fn device(&self, session: usize) -> OwnedDeviceId {
        self.sessions[session].0.as_str().into()
    }
}

/// This device carries the signature of the account's identity, as the server has it now.
async fn signed(client: &Client) -> bool {
    let user = client.user_id().unwrap();
    client
        .encryption()
        .request_user_identity(user)
        .await
        .unwrap();
    client
        .encryption()
        .get_own_device()
        .await
        .unwrap()
        .is_some_and(|device| device.is_cross_signed_by_owner())
}

/// The account's identity is still the one `client` holds the private keys of.
async fn identity_unchanged(client: &Client) -> bool {
    let user = client.user_id().unwrap();
    client
        .encryption()
        .request_user_identity(user)
        .await
        .unwrap()
        .is_some_and(|identity| identity.is_verified())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a disposable homeserver (MXBOT_IT_*)"]
async fn the_identity_survives_a_lost_store() {
    let server = Homeserver::from_env();
    let stores = tempfile::tempdir().unwrap();
    let first_store = stores.path().join("first");

    // 1. A new account: an identity is made and stored.
    let first = server.start(0, &first_store, "the passphrase").await;
    assert_eq!(
        recovery::run(&first, "the passphrase").await.unwrap(),
        Done::Created
    );
    assert!(
        signed(&first).await,
        "the first device is signed by the new identity"
    );
    assert!(first
        .encryption()
        .secret_storage()
        .is_enabled()
        .await
        .unwrap());
    let first_key = first
        .encryption()
        .get_own_device()
        .await
        .unwrap()
        .unwrap()
        .ed25519_key()
        .unwrap();

    // a message in an encrypted room, its key in the backup
    let mut request = CreateRoomRequest::new();
    request.initial_state = vec![InitialStateEvent::with_empty_state_key(
        RoomEncryptionEventContent::with_recommended_defaults(),
    )
    .to_raw_any()];
    let room_id = first
        .create_room(request)
        .await
        .unwrap()
        .room_id()
        .to_owned();
    first.sync_once(sync::sync_settings()).await.unwrap();
    let room = first.get_room(&room_id).expect("the room after a sync");
    let event_id = room
        .send(RoomMessageEventContent::text_plain(
            "written before the store was lost",
        ))
        .await
        .unwrap()
        .response
        .event_id;
    first
        .encryption()
        .backups()
        .wait_for_steady_state()
        .await
        .expect("the room key in the backup");

    // 2. A restart changes nothing.
    drop(first);
    let first = server.start(0, &first_store, "the passphrase").await;
    assert_eq!(
        recovery::run(&first, "the passphrase").await.unwrap(),
        Done::Kept
    );

    // 3. A rotated passphrase: the keys are stored again under the new one, once.
    assert_eq!(
        recovery::run(&first, "another passphrase").await.unwrap(),
        Done::StoredAgain
    );
    assert_eq!(
        recovery::run(&first, "another passphrase").await.unwrap(),
        Done::Kept
    );

    // 4. The store is lost: a new device with an empty store takes the identity back.
    let second = server
        .start(1, &stores.path().join("second"), "another passphrase")
        .await;
    assert!(
        !signed(&second).await,
        "a new device starts without a signature"
    );
    assert_eq!(
        recovery::run(&second, "another passphrase").await.unwrap(),
        Done::Recovered
    );
    assert!(signed(&second).await);
    // what everyone else sees: the same identity, and the new device signed by it
    assert!(
        identity_unchanged(&first).await,
        "the account's identity did not change"
    );
    let seen = first
        .encryption()
        .get_device(&server.user, &server.device(1))
        .await
        .unwrap()
        .expect("the new device");
    assert!(
        seen.is_cross_signed_by_owner(),
        "the new device is signed by the old identity"
    );

    // the message from before is readable again (its key came from the backup)
    second.sync_once(sync::sync_settings()).await.unwrap();
    let room = second
        .get_room(&room_id)
        .expect("the room on the new device");
    let mut body = None;
    for _ in 0..20 {
        let event = room.event(&event_id, None).await.unwrap();
        if let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(message),
        ))) = event.raw().deserialize()
        {
            if let MessageType::Text(text) = message.content.msgtype {
                body = Some(text.body);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(body.as_deref(), Some("written before the store was lost"));

    // 5. An empty store with the wrong passphrase: an error, and nothing is replaced.
    let third = server
        .start(2, &stores.path().join("third"), "not the passphrase")
        .await;
    let error = recovery::run(&third, "not the passphrase")
        .await
        .unwrap_err();
    println!("wrong passphrase: {error:#}");
    assert!(!signed(&third).await);
    assert!(
        identity_unchanged(&first).await,
        "a failed recovery left the identity alone"
    );
    assert_eq!(
        recovery::run(&first, "another passphrase").await.unwrap(),
        Done::Kept
    );

    // 6. Why a lost store needs a new device ID: the first device's ID again with an empty
    // store. The server takes the new keys, but a client that knew the device keeps the old
    // ones, so it would go on encrypting for a device that is gone.
    drop(first);
    let reused = server
        .start(0, &stores.path().join("reused"), "another passphrase")
        .await;
    let reused_key = reused
        .encryption()
        .get_own_device()
        .await
        .unwrap()
        .unwrap()
        .ed25519_key()
        .unwrap();
    assert_ne!(
        reused_key, first_key,
        "an empty store makes new device keys"
    );
    second
        .encryption()
        .request_user_identity(&server.user)
        .await
        .unwrap();
    let seen = second
        .encryption()
        .get_device(&server.user, &server.device(0))
        .await
        .unwrap()
        .expect("the first device, as the second one knows it");
    assert_eq!(
        seen.ed25519_key().unwrap(),
        first_key,
        "a client now accepts changed keys under a known device ID: \
         a lost store would not need a new device ID any more"
    );
}
