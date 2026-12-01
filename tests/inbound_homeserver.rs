//! The inbound pipeline against a real homeserver with real encryption: a resident's command in
//! an encrypted room is answered through the pipeline, and a ✅ the resident gives while the bot
//! is stopped is counted once after its start (`recover_reactions`, `/relations` as the server
//! answers it). Then three things the library takes for granted of the server, checked nowhere
//! else: a send repeated with its transaction ID after a restart is answered with the event of
//! the first; `/relations` pages with `limit` and `from`; a private chat the bot opens
//! (`private::create_private_dm`) has the join rule `invite` and is private once the resident
//! is in.
//!
//! Ignored by default. A runner starts a disposable homeserver on this machine and sets:
//!
//! * `MXBOT_IT_HOMESERVER`: `http://127.0.0.1:<port>`, nothing else is accepted
//! * `MXBOT_IT_USER` and `MXBOT_IT_INBOUND_SESSION`: the bot's account and one
//!   `DEVICE_ID=access_token` of it, used by nothing else
//! * `MXBOT_IT_RESIDENT` and `MXBOT_IT_RESIDENT_SESSION`: a second account and its session
//!
//! then `cargo test --features testing --test inbound_homeserver -- --ignored --nocapture`.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use matrix_sdk_crypto::CollectStrategy;
use mxbot_common::{
    command::{Commands, Spec},
    config::MatrixConfig,
    dispatch::{Command, Event, Reaction},
    format::Message,
    matrix_sdk::{
        authentication::matrix::MatrixSession,
        config::SyncSettings,
        room::{IncludeRelations, RelationsOptions},
        ruma::{
            api::client::room::create_room::v3::Request as CreateRoomRequest,
            events::{
                reaction::ReactionEventContent,
                relation::{Annotation, RelationType},
                room::{
                    encryption::RoomEncryptionEventContent, join_rules::JoinRule,
                    message::RoomMessageEventContent,
                },
                AnySyncMessageLikeEvent, AnySyncTimelineEvent, InitialStateEvent,
                SyncMessageLikeEvent,
            },
            OwnedEventId, OwnedRoomId, OwnedUserId, UInt,
        },
        Client, RoomState, SessionMeta, SessionTokens,
    },
    private::{self, Privacy},
    reaction,
    send::{self, SendKey},
    testing::security,
    Bot,
};

const COMMANDS: Commands = Commands::flat(&[Spec::new("ping", "🏓", "an answer")]);
/// The transaction ID the bot sends under twice, once before and once after a restart.
const REPEATED: &str = "inbound-it-repeated-send";

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name}"))
}

fn session(name: &str) -> (String, String) {
    let value = var(name);
    let (device, token) = value.split_once('=').expect("DEVICE_ID=token");
    (device.to_owned(), token.to_owned())
}

fn homeserver() -> String {
    let url = var("MXBOT_IT_HOMESERVER");
    assert!(
        url.starts_with("http://127.0.0.1:"),
        "refusing {url}: only a disposable homeserver on this machine"
    );
    url
}

fn quick() -> SyncSettings {
    SyncSettings::default().timeout(Duration::from_millis(500))
}

async fn start_bot(store: &Path) -> Bot {
    let (device_id, access_token) = session("MXBOT_IT_INBOUND_SESSION");
    let config = MatrixConfig {
        homeserver: homeserver(),
        user_id: var("MXBOT_IT_USER"),
        access_token,
        device_id,
        recovery_key: None,
        cleartext_mentions: true,
        cleartext_mentions_except: Vec::new(),
        working_reaction: true,
    };
    // the account's identity is the recovery test's and did not sign this device:
    // `identity_based` would refuse to send from it (see tests/start_homeserver.rs)
    Bot::builder("inbound-test-bot", "0.0.0")
        .store_path(store)
        .start(
            &config,
            &security(
                "encryption_strategy = \"all_devices\"\n\
                 allowed_inviters = \"all\"\nallowed_rooms = \"all\"",
            ),
        )
        .await
        .expect("the bot starts")
}

/// The resident: a plain SDK client of the second account, sharing room keys with every
/// device (the bot's is not signed by its identity).
async fn resident(store: &Path) -> Client {
    let user: OwnedUserId = var("MXBOT_IT_RESIDENT").parse().unwrap();
    let (device_id, access_token) = session("MXBOT_IT_RESIDENT_SESSION");
    let client = Client::builder()
        .homeserver_url(homeserver())
        .sqlite_store(store, None)
        .with_room_key_recipient_strategy(CollectStrategy::AllDevices)
        .build()
        .await
        .unwrap();
    client
        .restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: user,
                device_id: device_id.as_str().into(),
            },
            tokens: SessionTokens {
                access_token,
                refresh_token: None,
            },
        })
        .await
        .unwrap();
    client.sync_once(quick()).await.unwrap();
    client
}

/// `client` syncs until `done` (at most 60 s).
async fn sync_until(client: &Client, what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..120 {
        if done() {
            return;
        }
        client.sync_once(quick()).await.unwrap();
    }
    assert!(done(), "{what} within a minute");
}

/// The bot's pipeline: `!ping` answered with "pong" (the answer tracked for reactions),
/// reactions noted as "<key> <origin>".
async fn pipeline(
    bot: &Bot,
    answers: &Arc<Mutex<Vec<OwnedEventId>>>,
    seen: &Arc<Mutex<Vec<String>>>,
) -> mxbot_common::dispatch::Inbound {
    let tracked = Arc::clone(answers);
    bot.inbound()
        .commands(COMMANDS)
        .recover_reactions(move |_room: OwnedRoomId| {
            let tracked = tracked.lock().unwrap().clone();
            async move { tracked }
        })
        .on_command({
            let answers = Arc::clone(answers);
            move |event: Event, command: Command| {
                let answers = Arc::clone(&answers);
                async move {
                    if command.is("ping") {
                        let sent =
                            send::post(&event.room, &Message::plain("pong"), &SendKey::fresh())
                                .await
                                .expect("the answer is sent");
                        println!("answered {} as {sent} ({:?})", event.event_id, event.origin);
                        answers.lock().unwrap().push(sent);
                    }
                }
            }
        })
        .on_reaction({
            let seen = Arc::clone(seen);
            move |event: Event, reaction: Reaction| {
                let seen = Arc::clone(&seen);
                async move {
                    seen.lock()
                        .unwrap()
                        .push(format!("{} {:?}", reaction.key, event.origin));
                }
            }
        })
        .start()
        .await
        .expect("the pipeline starts")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a disposable homeserver (MXBOT_IT_*)"]
async fn a_command_in_an_encrypted_room_is_answered_and_a_tick_given_meanwhile_is_counted() {
    let dirs = tempfile::tempdir().unwrap();
    let store = dirs.path().join("bot");
    let (answers, seen) = (Arc::default(), Arc::default());
    let bot = start_bot(&store).await;
    let bot_user = bot.client.user_id().unwrap().to_owned();
    let inbound = pipeline(&bot, &answers, &seen).await;
    bot.initial_sync().await;

    // the resident's encrypted room, the bot invited and in
    let alice = resident(&dirs.path().join("resident")).await;
    let mut request = CreateRoomRequest::new();
    request.initial_state = vec![InitialStateEvent::with_empty_state_key(
        RoomEncryptionEventContent::with_recommended_defaults(),
    )
    .to_raw_any()];
    request.invite = vec![bot_user.clone()];
    let room_id = alice
        .create_room(request)
        .await
        .unwrap()
        .room_id()
        .to_owned();
    sync_until(&bot.client, "the bot joins", || {
        bot.client
            .get_room(&room_id)
            .is_some_and(|room| room.state() == RoomState::Joined)
    })
    .await;
    let room = alice.get_room(&room_id).unwrap();
    sync_until(&alice, "the resident sees the bot in", || {
        room.joined_members_count() == 2
    })
    .await;

    // (1) a command, encrypted: answered through the pipeline
    let command = room
        .send(RoomMessageEventContent::text_plain("!ping"))
        .await
        .unwrap()
        .response
        .event_id;
    println!("the resident sent {command}");
    sync_until(&bot.client, "the bot answers", || {
        !answers.lock().unwrap().is_empty()
    })
    .await;
    inbound.settled().await;
    let answer = answers.lock().unwrap()[0].clone();
    alice.sync_once(quick()).await.unwrap();
    let event = room.event(&answer, None).await.unwrap();
    assert!(
        event.encryption_info().is_some(),
        "the answer came encrypted"
    );
    let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
        SyncMessageLikeEvent::Original(message),
    ))) = event.raw().deserialize()
    else {
        panic!("the answer is a message");
    };
    assert_eq!(message.content.body(), "pong");
    let bot_room = bot.client.get_room(&room_id).unwrap();
    let first = send::post(
        &bot_room,
        &Message::plain("once"),
        &SendKey::stored(REPEATED.to_owned()),
    )
    .await
    .expect("the first send under the repeated transaction ID");
    let bot_event = bot
        .client
        .get_room(&room_id)
        .unwrap()
        .event(&command, None)
        .await
        .unwrap();
    assert!(
        bot_event.encryption_info().is_some(),
        "the command reached the bot encrypted"
    );

    // (2) the bot stops; the resident ticks the answer; the bot starts again
    inbound.abort();
    drop((inbound, bot));
    let tick = room
        .send(ReactionEventContent::new(Annotation::new(
            answer.clone(),
            "✅".to_owned(),
        )))
        .await
        .unwrap()
        .response
        .event_id;
    println!("the resident ticked with {tick} while the bot was stopped");
    let bot = start_bot(&store).await;
    let inbound = pipeline(&bot, &answers, &seen).await;
    // what the start reads back (`/relations`), before any sync
    inbound.settled().await;
    let read_back = seen.lock().unwrap().clone();
    println!("read back at the start: {read_back:?}");
    // the sync brings it too: still once
    bot.initial_sync().await;
    bot.client.sync_once(quick()).await.unwrap();
    inbound.settled().await;
    let counted = seen.lock().unwrap().clone();
    assert_eq!(
        counted,
        ["✅ Recovered"],
        "counted once, read back at the start"
    );

    // (3a) the same transaction ID after the restart: the event of the first send, not a second
    let bot_room = bot.client.get_room(&room_id).unwrap();
    let again = send::post(
        &bot_room,
        &Message::plain("once more"),
        &SendKey::stored(REPEATED.to_owned()),
    )
    .await
    .expect("the repeated send is answered");
    println!("sent under {REPEATED}: {first}, after the restart again: {again}");
    assert_eq!(
        again, first,
        "the server answers a repeated transaction ID with its event"
    );

    // (3b) `/relations` pages with `limit` and `from`, and `reaction::collect` reads them all
    for key in ["1️⃣", "2️⃣", "3️⃣"] {
        room.send(ReactionEventContent::new(Annotation::new(
            answer.clone(),
            key.to_owned(),
        )))
        .await
        .unwrap();
    }
    bot.client.sync_once(quick()).await.unwrap();
    let (mut keys, mut pages, mut from) = (Vec::new(), 0, None);
    loop {
        let page = bot_room
            .relations(
                answer.clone(),
                RelationsOptions {
                    from: from.clone(),
                    include_relations: IncludeRelations::RelationsOfType(RelationType::Annotation),
                    limit: Some(UInt::from(2u32)),
                    ..Default::default()
                },
            )
            .await
            .expect("a page of /relations");
        pages += 1;
        assert!(page.chunk.len() <= 2, "a page keeps to its limit");
        for event in &page.chunk {
            if let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Reaction(
                SyncMessageLikeEvent::Original(tap),
            ))) = event.raw().deserialize()
            {
                keys.push(tap.content.relates_to.key);
            }
        }
        match page.next_batch_token {
            Some(next) => from = Some(next),
            None => break,
        }
        assert!(pages < 10, "the pages end");
    }
    keys.sort();
    println!("read in {pages} pages of at most 2: {keys:?}");
    assert_eq!(keys, ["1️⃣", "2️⃣", "3️⃣", "✅"]);
    assert!(pages >= 2, "more than one page");
    let collected = reaction::collect(&bot_room, &answer)
        .await
        .expect("collect reads the reactions");
    let mut collected: Vec<String> = collected.taps.into_iter().map(|tap| tap.key).collect();
    collected.sort();
    assert_eq!(collected, ["1️⃣", "2️⃣", "3️⃣", "✅"]);

    // (3c) a private chat the bot opens: join rule `invite`, private once the resident is in
    let resident_id: OwnedUserId = var("MXBOT_IT_RESIDENT").parse().unwrap();
    let dm = private::create_private_dm(&bot.client, &resident_id, &[])
        .await
        .expect("the bot opens a private chat");
    let dm_id = dm.room_id().to_owned();
    sync_until(&alice, "the resident is invited", || {
        alice
            .get_room(&dm_id)
            .is_some_and(|room| room.state() == RoomState::Invited)
    })
    .await;
    alice.join_room_by_id(&dm_id).await.unwrap();
    sync_until(&bot.client, "the bot sees her in", || {
        bot.client
            .get_room(&dm_id)
            .is_some_and(|room| room.joined_members_count() == 2)
    })
    .await;
    let dm = bot.client.get_room(&dm_id).unwrap();
    println!(
        "private chat {dm_id}: join rule {:?}, version {:?}",
        dm.join_rule(),
        dm.version()
    );
    assert_eq!(dm.join_rule(), Some(JoinRule::Invite));
    assert_eq!(bot.privacy().of(&dm, &resident_id).await, Privacy::Private);
}
