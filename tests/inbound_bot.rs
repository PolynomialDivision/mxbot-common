//! The inbound pipeline of a started bot (`Bot::inbound`): a fresh store's history, the admin
//! console inside the pipeline.

use std::sync::{Arc, Mutex};

use mxbot_common::{
    command::{Commands, Spec},
    dispatch::{Call, Command, Event, Member, Reaction, Rooms, Said},
    matrix_sdk::ruma::{event_id, room_id, user_id},
    testing::{deliver, events, sdk_test::JoinedRoomBuilder, security, wiremock, Homeserver},
};

const TABLE: Commands = Commands::family("bot", &[Spec::new("status", "", "status")]);

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn push(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn recording(bot: &mxbot_common::Bot, seen: &Seen) -> mxbot_common::dispatch::InboundBuilder {
    let (m, c, r, b) = (seen.clone(), seen.clone(), seen.clone(), seen.clone());
    bot.inbound()
        .commands(TABLE)
        .on_message(move |ev: Event, said: Said| {
            let seen = m.clone();
            async move { seen.push(format!("message {} {}", ev.event_id, said.body)) }
        })
        .on_command(move |ev: Event, command: Command| {
            let seen = c.clone();
            async move {
                let ran = matches!(command.call, Call::Run { .. });
                seen.push(format!(
                    "command {} console={} ran={ran}",
                    ev.event_id, ev.console
                ))
            }
        })
        .on_reaction(move |ev: Event, reaction: Reaction| {
            let seen = r.clone();
            async move { seen.push(format!("reaction {} {}", ev.event_id, reaction.key)) }
        })
        .on_member(move |ev: Event, member: Member| {
            let seen = b.clone();
            async move { seen.push(format!("member {} {}", ev.event_id, member.user)) }
        })
}

async fn sends(server: &Homeserver) -> Vec<serde_json::Value> {
    server
        .requests_to("/send/m.room.message/")
        .await
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn on_a_fresh_store_no_handler_sees_an_old_event() {
    let server = Homeserver::new().await;
    let room = room_id!("!house:example.org");
    let admin = user_id!("@admin:example.org");
    let alice = events(room, user_id!("@alice:example.org"));
    let by_admin = events(room, admin);
    // the store's first sync: the room's recent history, commands of every kind in it
    let history = mxbot_common::testing::sdk_test::SyncResponseBuilder::new()
        .add_joined_room(
            JoinedRoomBuilder::new(room).add_timeline_bulk([
                alice
                    .text_msg("!bot status")
                    .event_id(event_id!("$old-command"))
                    .into_raw_sync(),
                alice
                    .text_msg("old words")
                    .event_id(event_id!("$old-message"))
                    .into_raw_sync(),
                alice
                    .reaction(event_id!("$old-command"), "✅")
                    .event_id(event_id!("$old-tap"))
                    .into_raw_sync(),
                alice
                    .member(user_id!("@carol:example.org"))
                    .event_id(event_id!("$old-join"))
                    .into_raw_sync(),
                by_admin
                    .text_msg("!admin status")
                    .event_id(event_id!("$old-admin"))
                    .into_raw_sync(),
            ]),
        )
        .build_json_sync_response();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/sync$"))
        .and(wiremock::matchers::query_param_is_missing("since"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .up_to_n_times(1)
        .mount(server.server().server())
        .await;
    let store = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(
            store.path(),
            &security(r#"admin_users = ["@admin:example.org"]"#),
        )
        .await
        .unwrap();
    let seen = Seen::default();
    let inbound = recording(&bot, &seen).start().await.unwrap();
    bot.initial_sync().await;
    inbound.settled().await;
    assert!(
        seen.lines().is_empty(),
        "history reached a handler: {:?}",
        seen.lines()
    );

    deliver(
        server.server(),
        &bot.client,
        &inbound,
        room,
        [alice
            .text_msg("!bot status")
            .event_id(event_id!("$new"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(seen.lines(), ["command $new console=false ran=true"]);
    assert!(
        sends(&server).await.is_empty(),
        "the console answered nothing from the history"
    );
}

#[tokio::test]
async fn the_console_answers_its_commands_and_passes_the_bots_from_its_admin() {
    let server = Homeserver::new().await;
    let store = tempfile::tempdir().unwrap();
    let admin = user_id!("@admin:example.org");
    let bot = server
        .start_bot(
            store.path(),
            &security(
                "admin_users = [\"@admin:example.org\"]\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    let (house, dm) = (room_id!("!house:example.org"), room_id!("!dm:example.org"));
    server.join(&bot, house).await;
    server.admin_dm(&bot, dm, admin).await;
    server
        .server()
        .mock_room_state_encryption()
        .expect_any_access_token()
        .plain()
        .mount()
        .await;
    server
        .server()
        .mock_room_send()
        .expect_any_access_token()
        .ok(event_id!("$answer"))
        .mount()
        .await;
    let seen = Seen::default();
    // the bot serves another room: only what the console passes counts in the admin's chat
    let inbound = recording(&bot, &seen)
        .rooms(Rooms::only([room_id!("!elsewhere:example.org").to_owned()]))
        .start()
        .await
        .unwrap();
    let in_dm = events(dm, admin);
    deliver(
        server.server(),
        &bot.client,
        &inbound,
        dm,
        [
            in_dm
                .text_msg("!admin status")
                .event_id(event_id!("$console"))
                .into_raw_sync(),
            in_dm
                .text_msg("!bot status")
                .event_id(event_id!("$bots"))
                .into_raw_sync(),
            in_dm
                .text_msg("plain words")
                .event_id(event_id!("$words"))
                .into_raw_sync(),
        ],
    )
    .await;
    deliver(
        server.server(),
        &bot.client,
        &inbound,
        house,
        [events(house, user_id!("@alice:example.org"))
            .text_msg("!bot status")
            .event_id(event_id!("$house"))
            .into_raw_sync()],
    )
    .await;
    let dm_room = bot.client.get_room(dm).unwrap();
    assert!(
        bot.admin.is_admin_dm(&dm_room),
        "the admin's chat: targets {:?}, members {}, sent {:?}",
        dm_room.direct_targets(),
        dm_room.active_members_count(),
        sends(&server).await
    );
    assert_eq!(
        seen.lines(),
        [
            "command $bots console=true ran=true",
            "message $words plain words"
        ]
    );
    let sent = sends(&server).await;
    assert_eq!(sent.len(), 1, "the console's answer: {sent:?}");
    assert!(sent[0]["body"].as_str().unwrap().starts_with("🤖 test-bot"));
}
