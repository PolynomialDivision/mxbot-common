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

/// What the admin's console chat hands the handlers of a bot that serves another room, with
/// and without `console_commands_only`.
async fn from_the_console_chat(commands_only: bool) -> Vec<String> {
    use mxbot_common::matrix_sdk::ruma::events::room::message::RoomMessageEventContentWithoutRelation;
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
    let dm = room_id!("!dm:example.org");
    server.admin_dm(&bot, dm, admin).await;
    server.accept_sends().await;
    let seen = Seen::default();
    let e = seen.clone();
    let mut inbound = recording(&bot, &seen)
        .rooms(Rooms::only([room_id!("!elsewhere:example.org").to_owned()]))
        .on_edit(move |ev: Event, _: mxbot_common::dispatch::Edit| {
            let seen = e.clone();
            async move { seen.push(format!("edit {}", ev.event_id)) }
        });
    if commands_only {
        inbound = inbound.console_commands_only();
    }
    let inbound = inbound.start().await.unwrap();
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
                .text_msg("!other thing")
                .event_id(event_id!("$unknown"))
                .into_raw_sync(),
            in_dm
                .text_msg("plain words")
                .event_id(event_id!("$words"))
                .into_raw_sync(),
            in_dm
                .notice("!bot status")
                .event_id(event_id!("$notice"))
                .into_raw_sync(),
            in_dm
                .text_msg("* better words")
                .edit(
                    event_id!("$words"),
                    RoomMessageEventContentWithoutRelation::text_plain("better words"),
                )
                .event_id(event_id!("$edit"))
                .into_raw_sync(),
            in_dm
                .reaction(event_id!("$bots"), "✅")
                .event_id(event_id!("$tap"))
                .into_raw_sync(),
        ],
    )
    .await;
    let sent = sends(&server).await;
    assert_eq!(sent.len(), 1, "the console's answer: {sent:?}");
    assert!(sent[0]["body"].as_str().unwrap().starts_with("🤖 test-bot"));
    seen.lines()
}

#[tokio::test]
async fn the_console_passes_only_the_admins_commands_where_the_bot_says_so() {
    // by default everything the admin sends in their chat passes the room check
    assert_eq!(
        from_the_console_chat(false).await,
        [
            "command $bots console=true ran=true",
            "message $unknown !other thing",
            "message $words plain words",
            "message $notice !bot status",
            "edit $edit",
            "reaction $tap ✅",
        ]
    );
    // commands only: their `!` text (a command of the table or one it does not know); the
    // rest counts only where the bot's rooms let it, as anyone's
    assert_eq!(
        from_the_console_chat(true).await,
        [
            "command $bots console=true ran=true",
            "message $unknown !other thing",
        ]
    );
}

#[tokio::test]
async fn an_edit_counts_only_by_the_sender_of_the_message_it_replaces() {
    use mxbot_common::{
        dispatch::{Edit, Original},
        matrix_sdk::ruma::events::room::message::RoomMessageEventContentWithoutRelation,
        testing::matrix_error,
    };
    let server = Homeserver::new().await;
    let room = room_id!("!house:example.org");
    let store = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(store.path(), &security("allowed_rooms = \"all\""))
        .await
        .unwrap();
    server.join(&bot, room).await;
    let seen = Seen::default();
    let s = seen.clone();
    let inbound = bot
        .inbound()
        .on_edit(move |ev: Event, edit: Edit| {
            let seen = s.clone();
            async move {
                let asked = match edit.original(&ev).await {
                    Original::BySender(original) => {
                        format!("by its sender {}", original.event_id().unwrap())
                    }
                    Original::NotBySender => "not by its sender".to_owned(),
                    Original::Unsure => "unsure".to_owned(),
                };
                seen.push(format!("{} {asked}", ev.event_id));
            }
        })
        .start()
        .await
        .unwrap();
    for (id, status, errcode) in [("gone", 404, "M_NOT_FOUND"), ("busy", 503, "M_UNKNOWN")] {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(format!(
                r"/event/(%24|\$){id}$"
            )))
            .respond_with(matrix_error(status, errcode))
            .mount(server.server().server())
            .await;
    }
    let edit = |sender, target, id| {
        events(room, sender)
            .text_msg("* new")
            .edit(
                target,
                RoomMessageEventContentWithoutRelation::text_plain("new"),
            )
            .event_id(id)
            .into_raw_sync()
    };
    let (alice, bob) = (user_id!("@alice:example.org"), user_id!("@bob:example.org"));
    server
        .deliver(
            &bot.client,
            &inbound,
            room,
            [events(room, alice)
                .text_msg("old")
                .event_id(event_id!("$a"))
                .into_raw_sync()],
        )
        .await;
    server
        .deliver(
            &bot.client,
            &inbound,
            room,
            [
                edit(alice, event_id!("$a"), event_id!("$by-alice")),
                edit(bob, event_id!("$a"), event_id!("$by-bob")),
                edit(alice, event_id!("$gone"), event_id!("$of-gone")),
                edit(alice, event_id!("$busy"), event_id!("$of-busy")),
            ],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "$by-alice by its sender $a",
            "$by-bob not by its sender",
            "$of-gone not by its sender",
            "$of-busy unsure",
        ]
    );
}

/// What `on_command` gets of a message for `table`: each command's call and text.
async fn commands_of(table: Commands, body: &str) -> Vec<String> {
    let server = Homeserver::new().await;
    let store = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(store.path(), &security("allowed_rooms = \"all\""))
        .await
        .unwrap();
    let room = room_id!("!house:example.org");
    server.join(&bot, room).await;
    let seen = Seen::default();
    let (c, m) = (seen.clone(), seen.clone());
    let inbound = bot
        .inbound()
        .commands(table)
        .on_command(move |_: Event, command: Command| {
            let seen = c.clone();
            async move {
                for (call, text) in command.all() {
                    let call = match call {
                        Call::Run { spec, rest, .. } => format!("run {} {rest:?}", spec.name),
                        Call::Refused(spec) => format!("refused {}", spec.name),
                        Call::Unknown(word) => format!("unknown {word:?}"),
                    };
                    seen.push(format!("{call} from {text:?}"));
                }
            }
        })
        .on_message(move |_: Event, said: Said| {
            let seen = m.clone();
            async move { seen.push(format!("message {:?}", said.body)) }
        })
        .start()
        .await
        .unwrap();
    deliver(
        server.server(),
        &bot.client,
        &inbound,
        room,
        [events(room, user_id!("@alice:example.org"))
            .text_msg(body)
            .event_id(event_id!("$said"))
            .into_raw_sync()],
    )
    .await;
    seen.lines()
}

#[tokio::test]
async fn a_message_of_several_commands_comes_as_one_with_each_of_them() {
    // one per message: the first, as written
    assert_eq!(
        commands_of(TABLE, "  !bot status  now\n!bot status").await,
        ["run status \"now\\n!bot status\" from \"!bot status  now\\n!bot status\""]
    );
    // each `!` line
    const LINES: Commands = Commands::flat(&[Spec::new("status", "", "")])
        .unknown_heads()
        .each_line();
    let lines = LINES;
    assert_eq!(
        commands_of(lines, "Hi\n !status a\n!nope\nbye").await,
        [
            "run status \"a\" from \"!status a\"",
            "unknown \"nope\" from \"!nope\""
        ]
    );
    assert_eq!(
        commands_of(lines, "no command here").await,
        ["message \"no command here\""]
    );
    // continued lines
    let continued = TABLE.continued_lines();
    assert_eq!(
        commands_of(continued, "!bot status a\nb\n!BOT what").await,
        [
            "run status \"a b\" from \"!bot status a b\"",
            "unknown \"what\" from \"!BOT what\""
        ]
    );
    // a message that does not start with a command is none
    assert_eq!(
        commands_of(continued, "hello\n!bot status").await,
        ["message \"hello\\n!bot status\""]
    );
}
