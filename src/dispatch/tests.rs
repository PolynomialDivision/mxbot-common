//! The pipeline against the mock homeserver.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use matrix_sdk::{
    config::RequestConfig,
    deserialized_responses::TimelineEvent,
    ruma::{
        event_id, events::AnySyncTimelineEvent, owned_event_id, room_id, serde::Raw, user_id,
        EventId, OwnedEventId, RoomId,
    },
    test_utils::mocks::{RoomMessagesResponseTemplate, RoomRelationsResponseTemplate},
    Client,
};
use matrix_sdk_test::{event_factory::EventFactory, JoinedRoomBuilder};

use super::*;
use crate::{
    command::Spec,
    testing::{deliver, deliver_after_gap, MatrixMockServer},
};

struct Setup {
    server: MatrixMockServer,
    client: Client,
    dir: tempfile::TempDir,
}

async fn setup() -> Setup {
    let server = MatrixMockServer::new().await;
    let client = server
        .client_builder()
        .on_builder(|b| b.request_config(RequestConfig::new().disable_retry()))
        .build()
        .await;
    server
        .sync_joined_room(&client, room_id!("!room:example.org"))
        .await;
    server
        .sync_joined_room(&client, room_id!("!other:example.org"))
        .await;
    Setup {
        server,
        client,
        dir: tempfile::tempdir().unwrap(),
    }
}

impl Setup {
    fn builder(&self) -> InboundBuilder {
        InboundBuilder::new(self.client.clone(), self.dir.path(), None, None)
    }

    fn me(&self) -> OwnedUserId {
        self.client.user_id().unwrap().to_owned()
    }

    async fn deliver(
        &self,
        inbound: &Inbound,
        room: &RoomId,
        events: Vec<Raw<AnySyncTimelineEvent>>,
    ) {
        deliver(&self.server, &self.client, inbound, room, events).await;
    }
}

fn from(room: &RoomId, sender: &str) -> EventFactory {
    EventFactory::new()
        .room(room)
        .sender(OwnedUserId::try_from(sender).unwrap())
}

/// What the handlers saw, as lines.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn push(&self, line: impl Into<String>) {
        self.0.lock().unwrap().push(line.into());
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

fn recording(builder: InboundBuilder, seen: &Seen) -> InboundBuilder {
    let (m, e, r, d, b) = (
        seen.clone(),
        seen.clone(),
        seen.clone(),
        seen.clone(),
        seen.clone(),
    );
    builder
        .on_message(move |ev: Event, said: Said| {
            let seen = m.clone();
            async move { seen.push(format!("message {} {}", ev.event_id, said.body)) }
        })
        .on_edit(move |ev: Event, edit: Edit| {
            let seen = e.clone();
            async move {
                seen.push(format!(
                    "edit {} of {} {}",
                    ev.event_id, edit.target, edit.body
                ))
            }
        })
        .on_reaction(move |ev: Event, reaction: Reaction| {
            let seen = r.clone();
            async move {
                seen.push(format!(
                    "reaction {} on {} {}",
                    ev.event_id, reaction.target, reaction.key
                ))
            }
        })
        .on_redaction(move |ev: Event, redaction: Redaction| {
            let seen = d.clone();
            async move {
                seen.push(format!(
                    "redaction {} of {:?}",
                    ev.event_id,
                    redaction.target.map(|t| t.to_string())
                ))
            }
        })
        .on_member(move |ev: Event, member: Member| {
            let seen = b.clone();
            async move {
                seen.push(format!(
                    "member {} {} joined={}",
                    ev.event_id,
                    member.user,
                    member.joined()
                ))
            }
        })
}

#[tokio::test]
async fn what_reaches_the_handlers_and_what_does_not() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .rooms(Rooms::only([room_id!("!room:example.org").to_owned()])),
        &seen,
    )
    .start()
    .await
    .unwrap();
    let me = setup.me();
    let alice = from(room_id!("!room:example.org"), "@alice:example.org");
    let hello = alice
        .text_msg("hello")
        .event_id(event_id!("$hello"))
        .into_raw_sync();
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![
                hello.clone(),
                from(room_id!("!room:example.org"), me.as_str()).text_msg("my own").event_id(event_id!("$own")).into_raw_sync(),
                alice
                    .text_msg("> <@bob:example.org> earlier\n\nan answer")
                    .event_id(event_id!("$answer"))
                    .into_raw_sync(),
                alice
                    .text_msg("* hello!")
                    .edit(event_id!("$hello"), matrix_sdk::ruma::events::room::message::RoomMessageEventContentWithoutRelation::text_plain("hello!"))
                    .event_id(event_id!("$edit"))
                    .into_raw_sync(),
                alice.reaction(event_id!("$hello"), "👍").event_id(event_id!("$tap")).into_raw_sync(),
                alice.redaction(event_id!("$tap")).event_id(event_id!("$untap")).into_raw_sync(),
                alice.member(user_id!("@carol:example.org")).event_id(event_id!("$carol")).into_raw_sync(),
            ],
        )
        .await;
    // the same event once more, and an event of a room the bot does not serve
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![hello])
        .await;
    setup
        .deliver(
            &inbound,
            room_id!("!other:example.org"),
            vec![from(room_id!("!other:example.org"), "@alice:example.org")
                .text_msg("elsewhere")
                .event_id(event_id!("$else"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "message $hello hello",
            "message $answer an answer",
            "edit $edit of $hello hello!",
            "reaction $tap on $hello 👍",
            "redaction $untap of Some(\"$tap\")",
            "member $carol @carol:example.org joined=true",
        ]
    );
}

#[tokio::test]
async fn a_room_check_can_take_messages_from_more_rooms_than_other_kinds() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .rooms(Rooms::check_kind(|event: Event, kind: Kind| async move {
                event.room.room_id() == "!room:example.org" || kind == Kind::Message
            })),
        &seen,
    )
    .start()
    .await
    .unwrap();
    let other = room_id!("!other:example.org");
    let alice = from(other, "@alice:example.org");
    setup
        .deliver(
            &inbound,
            other,
            vec![
                alice
                    .text_msg("hello")
                    .event_id(event_id!("$said"))
                    .into_raw_sync(),
                alice
                    .reaction(event_id!("$said"), "👍")
                    .event_id(event_id!("$tap"))
                    .into_raw_sync(),
                alice
                    .redaction(event_id!("$tap"))
                    .event_id(event_id!("$untap"))
                    .into_raw_sync(),
                alice
                    .member(user_id!("@alice:example.org"))
                    .event_id(event_id!("$left"))
                    .into_raw_sync(),
            ],
        )
        .await;
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![from(room_id!("!room:example.org"), "@alice:example.org")
                .reaction(event_id!("$said"), "✅")
                .event_id(event_id!("$here"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(
        seen.lines(),
        ["message $said hello", "reaction $here on $said ✅"]
    );
}

#[tokio::test]
async fn the_bots_own_events_go_only_to_their_handler() {
    let setup = setup().await;
    let seen = Seen::default();
    let own = seen.clone();
    let inbound = recording(setup.builder(), &seen)
        .on_own(move |ev: Event, what: OwnEvent| {
            let seen = own.clone();
            async move {
                seen.push(format!(
                    "own {} {}",
                    ev.event_id,
                    matches!(what, OwnEvent::Said(_))
                ))
            }
        })
        .start()
        .await
        .unwrap();
    let me = setup.me();
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![from(room_id!("!room:example.org"), me.as_str())
                .text_msg("mine")
                .event_id(event_id!("$mine"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(seen.lines(), ["own $mine true"]);
}

#[tokio::test]
async fn a_cleartext_reaction_counts_in_an_encrypted_room_a_cleartext_message_does_not() {
    let setup = setup().await;
    let encrypted = room_id!("!encrypted:example.org");
    setup
        .server
        .mock_sync()
        .ok_and_run(&setup.client, |builder| {
            builder.add_joined_room(
                JoinedRoomBuilder::new(encrypted).add_state_event(
                    EventFactory::new()
                        .room(encrypted)
                        .sender(user_id!("@alice:example.org"))
                        .room_encryption()
                        .into_raw_sync_state(),
                ),
            );
        })
        .await;
    assert!(setup
        .client
        .get_room(encrypted)
        .unwrap()
        .encryption_state()
        .is_encrypted());
    let seen = Seen::default();
    let inbound = recording(setup.builder().require_encryption(), &seen)
        .start()
        .await
        .unwrap();
    let alice = from(encrypted, "@alice:example.org");
    setup
        .deliver(
            &inbound,
            encrypted,
            vec![
                alice
                    .text_msg("in the clear")
                    .event_id(event_id!("$clear"))
                    .into_raw_sync(),
                alice
                    .reaction(event_id!("$question"), "✅")
                    .event_id(event_id!("$yes"))
                    .into_raw_sync(),
                alice
                    .redaction(event_id!("$yes"))
                    .event_id(event_id!("$no"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "reaction $yes on $question ✅",
            "redaction $no of Some(\"$yes\")"
        ]
    );
}

#[tokio::test]
async fn in_rooms_the_bot_names_a_cleartext_message_is_dropped_whatever_the_store_knows() {
    let setup = setup().await;
    let plain = room_id!("!room:example.org");
    let other = room_id!("!other:example.org");
    // the store knows the room as unencrypted
    assert!(!setup
        .client
        .get_room(plain)
        .unwrap()
        .encryption_state()
        .is_encrypted());
    let events = |room: &RoomId, n: &str| {
        let alice = from(room, "@alice:example.org");
        vec![
            alice
                .text_msg("in the clear")
                .event_id(OwnedEventId::try_from(format!("$clear{n}")).unwrap())
                .into_raw_sync(),
            alice
                .text_msg("* changed")
                .edit(
                    OwnedEventId::try_from(format!("$clear{n}")).unwrap(),
                    matrix_sdk::ruma::events::room::message::RoomMessageEventContentWithoutRelation::text_plain("changed"),
                )
                .event_id(OwnedEventId::try_from(format!("$edit{n}")).unwrap())
                .into_raw_sync(),
            alice
                .reaction(event_id!("$question"), "✅")
                .event_id(OwnedEventId::try_from(format!("$yes{n}")).unwrap())
                .into_raw_sync(),
            alice
                .redaction(OwnedEventId::try_from(format!("$yes{n}")).unwrap())
                .event_id(OwnedEventId::try_from(format!("$no{n}")).unwrap())
                .into_raw_sync(),
        ]
    };

    // the rule so far: the store decides
    let seen = Seen::default();
    let inbound = recording(setup.builder().require_encryption(), &seen)
        .start()
        .await
        .unwrap();
    setup.deliver(&inbound, plain, events(plain, "1")).await;
    assert_eq!(
        seen.lines(),
        [
            "message $clear1 in the clear",
            "edit $edit1 of $clear1 changed",
            "reaction $yes1 on $question ✅",
            "redaction $no1 of Some(\"$yes1\")",
        ]
    );
    inbound.abort();

    // the strict rule, in the rooms the bot names
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .require_encryption()
            .require_encryption_in(Rooms::check(move |event: Event| async move {
                event.room.room_id() == plain
            })),
        &seen,
    )
    .start()
    .await
    .unwrap();
    setup.deliver(&inbound, plain, events(plain, "2")).await;
    setup.deliver(&inbound, other, events(other, "3")).await;
    assert_eq!(
        seen.lines(),
        [
            "reaction $yes2 on $question ✅",
            "redaction $no2 of Some(\"$yes2\")",
            "message $clear3 in the clear",
            "edit $edit3 of $clear3 changed",
            "reaction $yes3 on $question ✅",
            "redaction $no3 of Some(\"$yes3\")",
        ]
    );
}

const TABLE: Commands = Commands::family(
    "bot",
    &[
        Spec::new("status", "", "status"),
        Spec::new("reset", "", "reset").admin(),
    ],
);

#[tokio::test]
async fn a_command_goes_to_its_handler_and_an_old_one_is_dropped_by_its_age() {
    let setup = setup().await;
    let seen = Seen::default();
    let commands = seen.clone();
    let inbound = recording(setup.builder(), &seen)
        .commands(TABLE)
        .max_age(Kind::Command, Duration::from_secs(15 * 60))
        .on_command(move |ev: Event, command: Command| {
            let seen = commands.clone();
            async move {
                let call = match &command.call {
                    Call::Run { spec, rest, .. } => format!("run {} [{rest}]", spec.name),
                    Call::Refused(spec) => format!("refused {}", spec.name),
                    Call::Unknown(word) => format!("unknown {word}"),
                };
                seen.push(format!("command {} {call}", ev.event_id))
            }
        })
        .start()
        .await
        .unwrap();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let alice = from(room_id!("!room:example.org"), "@alice:example.org").server_ts(now);
    let old =
        from(room_id!("!room:example.org"), "@alice:example.org").server_ts(now - 20 * 60 * 1000);
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![
                alice
                    .text_msg("!bot status  now")
                    .event_id(event_id!("$status"))
                    .into_raw_sync(),
                alice
                    .text_msg("!bot reset")
                    .event_id(event_id!("$reset"))
                    .into_raw_sync(),
                alice
                    .text_msg("!bot frob")
                    .event_id(event_id!("$frob"))
                    .into_raw_sync(),
                alice
                    .text_msg("!other")
                    .event_id(event_id!("$other"))
                    .into_raw_sync(),
                old.text_msg("!bot status")
                    .event_id(event_id!("$late"))
                    .into_raw_sync(),
                old.text_msg("minutes from before")
                    .event_id(event_id!("$minutes"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "command $status run status [now]",
            "command $reset refused reset",
            "command $frob unknown frob",
            "message $other !other",
            "message $minutes minutes from before",
        ]
    );
}

#[tokio::test]
async fn a_slow_handler_does_not_hold_up_the_next_sync() {
    let setup = setup().await;
    let started = Arc::new(Notify::new());
    let inbound = setup
        .builder()
        .on_message({
            let started = Arc::clone(&started);
            move |_: Event, _: Said| {
                let started = Arc::clone(&started);
                async move {
                    started.notify_one();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            }
        })
        .start()
        .await
        .unwrap();
    setup
        .server
        .mock_sync()
        .ok(|builder| {
            builder.add_joined_room(
                JoinedRoomBuilder::new(room_id!("!room:example.org")).add_timeline_event(
                    from(room_id!("!room:example.org"), "@alice:example.org")
                        .text_msg("slow")
                        .event_id(event_id!("$slow")),
                ),
            );
        })
        .up_to_n_times(1)
        .mount()
        .await;
    setup.server.mock_sync().ok(|_| {}).mount().await;
    let (stop_tx, stop) = crate::sync::Stop::own();
    let syncing = crate::sync::sync_until(
        &setup.client,
        &stop,
        crate::sync::reconnect_backoff(),
        || {},
    );
    let driver = async {
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the handler started");
        let at = Instant::now();
        loop {
            let syncs = setup
                .server
                .server()
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path().ends_with("/sync"))
                .count();
            // the two of the setup, the one with the event, and one after it
            if syncs >= 4 {
                break;
            }
            assert!(
                at.elapsed() < Duration::from_secs(5),
                "the next sync waited for the handler"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(inbound.backlog(), 1, "the handler still runs");
        stop_tx.send_replace(true);
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(syncing, driver)
    })
    .await
    .expect("the sync ends at the stop");
}

#[tokio::test]
async fn one_rooms_events_go_in_order_two_rooms_side_by_side() {
    let setup = setup().await;
    let seen = Seen::default();
    let other_started = Arc::new(Notify::new());
    let inbound = setup
        .builder()
        .on_message({
            let (seen, other_started) = (seen.clone(), Arc::clone(&other_started));
            move |_: Event, said: Said| {
                let (seen, other_started) = (seen.clone(), Arc::clone(&other_started));
                async move {
                    seen.push(format!("start {}", said.body));
                    match said.body.as_str() {
                        // the first of the room waits for the other room's: they run side by side
                        "a1" => {
                            tokio::time::timeout(Duration::from_secs(5), other_started.notified())
                                .await
                                .expect("the other room went on meanwhile");
                        }
                        "b1" => other_started.notify_one(),
                        _ => {}
                    }
                    seen.push(format!("end {}", said.body));
                }
            }
        })
        .start()
        .await
        .unwrap();
    let a = from(room_id!("!room:example.org"), "@alice:example.org");
    let b = from(room_id!("!other:example.org"), "@bob:example.org");
    setup
        .server
        .mock_sync()
        .ok_and_run(&setup.client, |builder| {
            builder
                .add_joined_room(
                    JoinedRoomBuilder::new(room_id!("!room:example.org")).add_timeline_bulk([
                        a.text_msg("a1").event_id(event_id!("$a1")).into_raw_sync(),
                        a.text_msg("a2").event_id(event_id!("$a2")).into_raw_sync(),
                    ]),
                )
                .add_joined_room(
                    JoinedRoomBuilder::new(room_id!("!other:example.org"))
                        .add_timeline_event(b.text_msg("b1").event_id(event_id!("$b1"))),
                );
        })
        .await;
    inbound.settled().await;
    let lines = seen.lines();
    let at = |line: &str| {
        lines
            .iter()
            .position(|l| l == line)
            .unwrap_or_else(|| panic!("{line} in {lines:?}"))
    };
    assert!(
        at("end a1") < at("start a2"),
        "in order within a room: {lines:?}"
    );
    assert!(
        at("start b1") < at("end a1"),
        "the other room did not wait: {lines:?}"
    );
}

#[tokio::test]
async fn a_stop_lets_a_running_handler_finish_and_the_queue_left_is_taken_up_at_the_next_start() {
    let setup = setup().await;
    let seen = Seen::default();
    let slow = |seen: Seen| {
        move |ev: Event, said: Said| {
            let seen = seen.clone();
            async move {
                seen.push(format!("start {} {:?}", said.body, ev.origin));
                tokio::time::sleep(Duration::from_millis(300)).await;
                seen.push(format!("end {}", said.body));
            }
        }
    };
    let inbound = setup
        .builder()
        .on_message(slow(seen.clone()))
        .start()
        .await
        .unwrap();
    let a = from(room_id!("!room:example.org"), "@alice:example.org");
    let (one, two) = (
        a.text_msg("one")
            .event_id(event_id!("$one"))
            .into_raw_sync(),
        a.text_msg("two")
            .event_id(event_id!("$two"))
            .into_raw_sync(),
    );
    setup
        .server
        .mock_sync()
        .ok_and_run(&setup.client, |builder| {
            builder.add_joined_room(
                JoinedRoomBuilder::new(room_id!("!room:example.org")).add_timeline_bulk([one, two]),
            );
        })
        .await;
    // the stop: a grace that covers the first handler, not the second
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !inbound.drain(Duration::from_millis(350)).await,
        "two did not fit"
    );
    assert_eq!(
        seen.lines()[..2],
        ["start one Live", "end one"],
        "the running handler finished"
    );
    // the process ends here, the queue with it
    inbound.abort();
    let unfinished = inbound.ledger().pending("queued", 0).await.unwrap();
    assert_eq!(unfinished.len(), 1, "two is still taken, not done");
    drop(inbound);

    setup
        .server
        .mock_room_event()
        .match_event_id()
        .ok(TimelineEvent::from_plaintext(
            from(room_id!("!room:example.org"), "@alice:example.org")
                .text_msg("two")
                .event_id(event_id!("$two"))
                .into_raw_sync(),
        ))
        .mount()
        .await;
    let after = Seen::default();
    let restarted = setup
        .builder()
        .on_message(slow(after.clone()))
        .start()
        .await
        .unwrap();
    restarted.settled().await;
    assert!(!seen.lines().contains(&"end two".to_owned()));
    assert_eq!(
        after.lines(),
        ["start two Resumed", "end two"],
        "two, once, after the restart"
    );
}

#[tokio::test]
async fn a_handler_that_asks_again_gets_the_event_again_once_it_is_due() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = setup
        .builder()
        .on_message({
            let seen = seen.clone();
            move |ev: Event, said: Said| {
                let seen = seen.clone();
                async move {
                    seen.push(format!("{} {:?}", said.body, ev.origin));
                    if ev.origin == Origin::Live {
                        Outcome::RetryIn(Duration::ZERO)
                    } else {
                        Outcome::Done
                    }
                }
            }
        })
        .start()
        .await
        .unwrap();
    let event = || {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .text_msg("busy")
            .event_id(event_id!("$busy"))
            .into_raw_sync()
    };
    setup
        .server
        .mock_room_event()
        .match_event_id()
        .ok(TimelineEvent::from_plaintext(event()))
        .mount()
        .await;
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![event()])
        .await;
    inbound.retry_due_now().await;
    inbound.settled().await;
    inbound.retry_due_now().await;
    inbound.settled().await;
    assert_eq!(seen.lines(), ["busy Live", "busy Retry"]);
}

#[tokio::test]
async fn a_panicking_handler_is_counted_and_the_next_event_goes_on() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = setup
        .builder()
        .on_message({
            let seen = seen.clone();
            move |_: Event, said: Said| {
                let seen = seen.clone();
                async move {
                    if said.body == "boom" {
                        panic!("a handler's bug");
                    }
                    seen.push(said.body);
                }
            }
        })
        .start()
        .await
        .unwrap();
    let a = from(room_id!("!room:example.org"), "@alice:example.org");
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![
                a.text_msg("boom")
                    .event_id(event_id!("$boom"))
                    .into_raw_sync(),
                a.text_msg("after")
                    .event_id(event_id!("$after"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(seen.lines(), ["after"]);
    assert_eq!(inbound.core.panics_total.load(Ordering::SeqCst), 1);
    assert_eq!(
        inbound
            .ledger()
            .state(&owned_event_id!("$boom"))
            .await
            .as_deref(),
        Some("done"),
        "not taken up again"
    );
}

#[tokio::test]
async fn a_gap_with_a_reaction_on_a_tracked_message_ends_with_the_reaction_counted() {
    let setup = setup().await;
    let counted = Arc::new(Mutex::new(Vec::<String>::new()));
    let question: OwnedEventId = owned_event_id!("$question");
    let tracked = question.clone();
    let inbound = setup
        .builder()
        .ledger_started(SystemTime::now() - Duration::from_secs(3600))
        .recover_reactions(move |room| {
            let tracked = tracked.clone();
            async move {
                if room == room_id!("!room:example.org") {
                    vec![tracked]
                } else {
                    Vec::new()
                }
            }
        })
        .on_reaction({
            let counted = Arc::clone(&counted);
            move |ev: Event, reaction: Reaction| {
                let counted = Arc::clone(&counted);
                async move {
                    counted
                        .lock()
                        .unwrap()
                        .push(format!("{} {} {:?}", ev.sender, reaction.key, ev.origin));
                }
            }
        })
        .start()
        .await
        .unwrap();
    inbound.settled().await;
    let sent = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let tap = || {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(sent)
            .reaction(&question, "✅")
            .event_id(event_id!("$tap"))
    };
    setup
        .server
        .mock_room_relations()
        .match_target_event(question.clone())
        .ok(RoomRelationsResponseTemplate::default().events(vec![tap().into_raw_timeline()]))
        .mount()
        .await;
    // the sync skipped the tap (limited) and brings only something newer
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room_id!("!room:example.org"),
        "before-the-gap",
        vec![from(room_id!("!room:example.org"), "@bob:example.org")
            .text_msg("later")
            .event_id(event_id!("$later"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(
        *counted.lock().unwrap(),
        ["@alice:example.org ✅ Recovered"]
    );
    // the tap turns up once more (a second gap, a sync that repeats it): not counted again
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![tap().into_raw_sync()],
        )
        .await;
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room_id!("!room:example.org"),
        "again",
        vec![],
    )
    .await;
    assert_eq!(counted.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_tracked_messages_are_asked_for_when_a_gap_comes_from_the_bots_state() {
    let setup = setup().await;
    let counted = Seen::default();
    let question: OwnedEventId = owned_event_id!("$question");
    // the bot's state, behind an async lock: nothing tracked yet at the start
    let state = Arc::new(tokio::sync::Mutex::new(Vec::<OwnedEventId>::new()));
    let inbound = setup
        .builder()
        .ledger_started(SystemTime::now() - Duration::from_secs(3600))
        .recover_reactions({
            let state = Arc::clone(&state);
            move |_| {
                let state = Arc::clone(&state);
                async move { state.lock().await.clone() }
            }
        })
        .on_reaction({
            let counted = counted.clone();
            move |ev: Event, reaction: Reaction| {
                let counted = counted.clone();
                async move { counted.push(format!("{} {}", ev.event_id, reaction.key)) }
            }
        })
        .start()
        .await
        .unwrap();
    inbound.settled().await;
    assert!(
        setup
            .server
            .server()
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| !r.url.path().contains("/relations/")),
        "nothing tracked at the start: nothing asked"
    );
    // the bot posts its question later; its state is busy for a moment when the gap comes
    state.lock().await.push(question.clone());
    setup
        .server
        .mock_room_relations()
        .match_target_event(question.clone())
        .ok(RoomRelationsResponseTemplate::default().events(vec![from(
            room_id!("!room:example.org"),
            "@alice:example.org",
        )
        .server_ts(u64::from(
            matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0,
        ))
        .reaction(&question, "✅")
        .event_id(event_id!("$tap"))
        .into_raw_timeline()]))
        .mount()
        .await;
    let busy = Arc::clone(&state).lock_owned().await;
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(busy);
    });
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room_id!("!room:example.org"),
        "before-the-gap",
        vec![from(room_id!("!room:example.org"), "@bob:example.org")
            .text_msg("later")
            .event_id(event_id!("$later"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(counted.lines(), ["$tap ✅"]);
}

#[tokio::test]
async fn a_tap_read_back_may_be_older_than_the_live_ones_where_the_bot_says_so() {
    for any_age in [false, true] {
        let setup = setup().await;
        let counted = Seen::default();
        let alert: OwnedEventId = owned_event_id!("$alert");
        let tracked = alert.clone();
        let mut builder = setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3 * 3600))
            .max_age(Kind::Reaction, Duration::from_secs(15 * 60));
        if any_age {
            builder = builder.recovered_at_any_age(Kind::Reaction);
        }
        let inbound = builder
            .recover_reactions(move |_| {
                let tracked = tracked.clone();
                async move { vec![tracked] }
            })
            .on_reaction({
                let counted = counted.clone();
                move |ev: Event, reaction: Reaction| {
                    let counted = counted.clone();
                    async move { counted.push(format!("{} {}", ev.event_id, reaction.key)) }
                }
            })
            .start()
            .await
            .unwrap();
        inbound.settled().await;
        let hour_ago = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0) - 3_600_000;
        let tap = |id: &EventId| {
            from(room_id!("!room:example.org"), "@alice:example.org")
                .server_ts(hour_ago)
                .reaction(&alert, "✅")
                .event_id(id)
        };
        setup
            .server
            .mock_room_relations()
            .match_target_event(alert.clone())
            .ok(RoomRelationsResponseTemplate::default()
                .events(vec![tap(event_id!("$tap")).into_raw_timeline()]))
            .mount()
            .await;
        deliver_after_gap(
            &setup.server,
            &setup.client,
            &inbound,
            room_id!("!room:example.org"),
            "before-the-gap",
            vec![],
        )
        .await;
        // the same age live: dropped either way
        setup
            .deliver(
                &inbound,
                room_id!("!room:example.org"),
                vec![tap(event_id!("$live")).into_raw_sync()],
            )
            .await;
        let want: &[&str] = if any_age { &["$tap ✅"] } else { &[] };
        assert_eq!(counted.lines(), want, "recovered_at_any_age: {any_age}");
    }
}

#[tokio::test]
async fn a_gap_is_read_back_within_its_window_oldest_first_before_the_newer_events() {
    let setup = setup().await;
    let seen = Seen::default();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let inbound = recording(
        setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3600))
            .recover_messages(Duration::from_secs(600)),
        &seen,
    )
    .start()
    .await
    .unwrap();
    let at = |minutes_ago: u64| {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(now - minutes_ago * 60_000)
    };
    // newest first, as /messages backwards sends them
    setup
        .server
        .mock_room_messages()
        .match_from("before-the-gap")
        .ok(RoomMessagesResponseTemplate::default().events(vec![
            at(2)
                .text_msg("in the gap 2")
                .event_id(event_id!("$g2"))
                .into_raw_timeline(),
            at(5)
                .text_msg("in the gap 1")
                .event_id(event_id!("$g1"))
                .into_raw_timeline(),
            at(30)
                .text_msg("too old")
                .event_id(event_id!("$old"))
                .into_raw_timeline(),
        ]))
        .mount()
        .await;
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room_id!("!room:example.org"),
        "before-the-gap",
        vec![at(0)
            .text_msg("new")
            .event_id(event_id!("$new"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(
        seen.lines(),
        [
            "message $g1 in the gap 1",
            "message $g2 in the gap 2",
            "message $new new"
        ]
    );
}

/// An encrypted room of alice and the bot (bob), both with their keys on the mock server.
async fn alice_and_the_bot(server: &MatrixMockServer, room: &RoomId) -> (Client, Client) {
    server.mock_crypto_endpoints_preset().await;
    let alice = server
        .client_builder_for_crypto_end_to_end(
            user_id!("@alice:localhost"),
            matrix_sdk::ruma::device_id!("ALICE"),
        )
        .build()
        .await;
    let bot = server
        .client_builder_for_crypto_end_to_end(
            user_id!("@bot:localhost"),
            matrix_sdk::ruma::device_id!("BOT"),
        )
        .build()
        .await;
    server.exchange_e2ee_identities(&alice, &bot).await;
    let factory = EventFactory::new()
        .room(room)
        .sender(user_id!("@alice:localhost"));
    let joined = JoinedRoomBuilder::new(room)
        .add_state_event(factory.create(
            user_id!("@alice:localhost"),
            matrix_sdk::ruma::RoomVersionId::V1,
        ))
        .add_state_event(factory.room_encryption());
    server
        .mock_sync()
        .ok_and_run(&alice, |b| {
            b.add_joined_room(joined.clone());
        })
        .await;
    server
        .mock_sync()
        .ok_and_run(&bot, |b| {
            b.add_joined_room(joined);
        })
        .await;
    let members = EventFactory::new().room(room);
    server
        .mock_get_members()
        .ok(vec![
            members.member(user_id!("@alice:localhost")).into_raw(),
            members.member(user_id!("@bot:localhost")).into_raw(),
        ])
        .mount()
        .await;
    (alice, bot)
}

#[tokio::test]
async fn an_event_whose_key_comes_ten_minutes_later_is_handled_once_then() {
    let server = MatrixMockServer::new().await;
    let room = room_id!("!secret:localhost");
    let (alice, bot) = alice_and_the_bot(&server, room).await;

    // alice sends; the bot gets the event, but not the key yet
    let (sent, mock) = server
        .mock_room_send()
        .ok_with_capture(event_id!("$secret"), user_id!("@alice:localhost"));
    let send_guard = mock.mock_once().mount_as_scoped().await;
    let (key_guard, room_key) = server
        .mock_capture_put_to_device(user_id!("@alice:localhost"))
        .await;
    alice
        .get_room(room)
        .unwrap()
        .send(
            matrix_sdk::ruma::events::room::message::RoomMessageEventContent::text_plain(
                "a secret",
            ),
        )
        .await
        .unwrap();
    let encrypted: Raw<AnySyncTimelineEvent> = sent.await.unwrap();
    let room_key = room_key.await;
    drop((send_guard, key_guard));
    // `/event` answers with the encrypted event (any access token: the crypto clients have
    // their own)
    let mut as_served: serde_json::Value = encrypted.deserialize_as().unwrap();
    as_served["room_id"] = room.as_str().into();
    crate::testing::wiremock::Mock::given(crate::testing::wiremock::matchers::method("GET"))
        .and(crate::testing::wiremock::matchers::path_regex(
            r"/rooms/.*/event/",
        ))
        .respond_with(crate::testing::wiremock::ResponseTemplate::new(200).set_body_json(as_served))
        .mount(server.server())
        .await;

    let clock = Arc::new(Mutex::new(SystemTime::now()));
    let dir = tempfile::tempdir().unwrap();
    let seen = Seen::default();
    let undecryptable = Seen::default();
    let inbound = InboundBuilder::new(bot.clone(), dir.path(), None, None)
        .clock({
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        })
        .on_message({
            let seen = seen.clone();
            move |ev: Event, said: Said| {
                let seen = seen.clone();
                async move {
                    seen.push(format!(
                        "{} {} {:?} encrypted={}",
                        ev.event_id,
                        said.body,
                        ev.origin,
                        ev.encryption.is_some()
                    ))
                }
            }
        })
        .on_undecryptable({
            let undecryptable = undecryptable.clone();
            move |ev: Event, _: Undecryptable| {
                let undecryptable = undecryptable.clone();
                async move { undecryptable.push(ev.event_id.to_string()) }
            }
        })
        .start()
        .await
        .unwrap();
    deliver(&server, &bot, &inbound, room, vec![encrypted.clone()]).await;
    assert!(seen.lines().is_empty());
    assert_eq!(undecryptable.lines(), ["$secret"]);
    assert_eq!(
        inbound
            .ledger()
            .state(&owned_event_id!("$secret"))
            .await
            .as_deref(),
        Some("undecrypted")
    );

    // ten minutes on, the key still missing: it keeps waiting (the window is an hour)
    *clock.lock().unwrap() += Duration::from_secs(600);
    inbound.tidy_now().await;
    inbound.try_undecrypted_now().await;
    inbound.settled().await;
    assert!(seen.lines().is_empty());

    // the key comes
    server
        .mock_sync()
        .ok_and_run(&bot, |builder| {
            builder.add_to_device_event(room_key.deserialize_as().unwrap());
        })
        .await;
    let at = Instant::now();
    while seen.lines().is_empty() && at.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        inbound.settled().await;
    }
    assert_eq!(
        seen.lines(),
        ["$secret a secret LateDecrypted encrypted=true"]
    );

    // whatever brings it again: once
    inbound.try_undecrypted_now().await;
    deliver(&server, &bot, &inbound, room, vec![encrypted]).await;
    assert_eq!(seen.lines().len(), 1);
}

#[tokio::test]
async fn an_event_whose_key_never_comes_is_given_up_after_the_window() {
    let setup = setup().await;
    let clock = Arc::new(Mutex::new(SystemTime::now()));
    let inbound = setup
        .builder()
        .clock({
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        })
        .start()
        .await
        .unwrap();
    let utd = EventFactory::new()
        .room(room_id!("!room:example.org"))
        .sender(user_id!("@alice:example.org"))
        .event(
            matrix_sdk::ruma::events::room::encrypted::RoomEncryptedEventContent::new(
                matrix_sdk::ruma::events::room::encrypted::EncryptedEventScheme::MegolmV1AesSha2(
                    matrix_sdk::ruma::events::room::encrypted::MegolmV1AesSha2ContentInit {
                        ciphertext: "unreadable".to_owned(),
                        sender_key: "key".to_owned(),
                        device_id: "DEVICE".into(),
                        session_id: "session".to_owned(),
                    }
                    .into(),
                ),
                None,
            ),
        )
        .event_id(event_id!("$utd"))
        .into_utd_sync_timeline_event();
    let room = setup
        .client
        .get_room(room_id!("!room:example.org"))
        .unwrap();
    inbound.core.accept(&room, &utd, Origin::Live).await;
    assert_eq!(
        inbound
            .ledger()
            .state(&owned_event_id!("$utd"))
            .await
            .as_deref(),
        Some("undecrypted")
    );
    *clock.lock().unwrap() += LATE_DECRYPTION_WINDOW + Duration::from_secs(1);
    inbound.tidy_now().await;
    assert_eq!(
        inbound
            .ledger()
            .state(&owned_event_id!("$utd"))
            .await
            .as_deref(),
        Some("expired")
    );
}

#[tokio::test]
async fn a_recovery_leaves_alone_what_came_before_the_ledger_or_was_handled_before_it() {
    let setup = setup().await;
    let counted = Seen::default();
    let question: OwnedEventId = owned_event_id!("$question");
    let tracked = question.clone();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let tap = |id: &str, minutes_ago: u64| {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(now - minutes_ago * 60_000)
            .reaction(&question, "✅")
            .event_id(OwnedEventId::try_from(id).unwrap())
            .into_raw_timeline()
    };
    setup
        .server
        .mock_room_relations()
        .match_target_event(question.clone())
        .ok(RoomRelationsResponseTemplate::default().events(vec![
            tap("$before-the-update", 600),
            tap("$in-the-old-register", 30),
            tap("$new", 20),
        ]))
        .mount()
        .await;
    // the ledger made 50 minutes ago, at the move; the bot's own register knew one tap
    let inbound = setup
        .builder()
        .ledger_started(SystemTime::now() - Duration::from_secs(50 * 60))
        .handled_before([owned_event_id!("$in-the-old-register")])
        .recover_reactions(move |_| {
            let tracked = tracked.clone();
            async move { vec![tracked] }
        })
        .on_reaction({
            let counted = counted.clone();
            move |ev: Event, _: Reaction| {
                let counted = counted.clone();
                async move { counted.push(ev.event_id.to_string()) }
            }
        })
        .start()
        .await
        .unwrap();
    inbound.settled().await;
    assert_eq!(counted.lines(), ["$new"]);
}

/// A clock that goes with tokio's, which [`pass`] moves on.
fn tokio_clock() -> impl Fn() -> SystemTime + Clone + Send + Sync + 'static {
    let (base, start) = (SystemTime::now(), tokio::time::Instant::now());
    move || base + start.elapsed()
}

/// Let `secs` seconds pass on tokio's clock at once (paused meanwhile), and the tasks they
/// wake run.
async fn pass(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
}

/// Until `seen` has `n` lines (at most 5 s).
async fn seen_lines(seen: &Seen, n: usize) -> Vec<String> {
    for _ in 0..100 {
        if seen.lines().len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    seen.lines()
}

/// A handler that asks for each live message again after 20 s and notes when (seconds after
/// `start` on `clock`) it saw what.
fn again_in_twenty_seconds(
    builder: InboundBuilder,
    seen: &Seen,
    clock: impl Fn() -> SystemTime + Clone + Send + Sync + 'static,
    start: SystemTime,
) -> InboundBuilder {
    let seen = seen.clone();
    builder
        .clock(clock.clone())
        .on_message(move |ev: Event, said: Said| {
            let (seen, clock) = (seen.clone(), clock.clone());
            async move {
                let at = clock().duration_since(start).unwrap().as_secs();
                seen.push(format!("{} {:?} {at}", said.body, ev.origin));
                if ev.origin == Origin::Live {
                    Outcome::RetryIn(Duration::from_secs(20))
                } else {
                    Outcome::Done
                }
            }
        })
}

async fn serve_busy(setup: &Setup) -> Raw<AnySyncTimelineEvent> {
    let event = from(room_id!("!room:example.org"), "@alice:example.org")
        .text_msg("busy")
        .event_id(event_id!("$busy"))
        .into_raw_sync();
    setup
        .server
        .mock_room_event()
        .match_event_id()
        .ok(TimelineEvent::from_plaintext(event.clone()))
        .mount()
        .await;
    event
}

fn second_of(line: &str) -> u64 {
    line.rsplit(' ').next().unwrap().parse().unwrap()
}

#[tokio::test]
async fn a_retry_comes_when_it_is_due_not_at_the_next_check() {
    let setup = setup().await;
    let (clock, seen) = (tokio_clock(), Seen::default());
    let start = clock();
    let inbound = again_in_twenty_seconds(setup.builder(), &seen, clock, start)
        .start()
        .await
        .unwrap();
    let event = serve_busy(&setup).await;
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![event])
        .await;
    // the timer took the retry in
    tokio::time::sleep(Duration::from_millis(200)).await;
    pass(19).await;
    assert_eq!(seen.lines(), ["busy Live 0"], "not before it is due");
    pass(3).await;
    let lines = seen_lines(&seen, 2).await;
    assert_eq!(lines.len(), 2, "it came: {lines:?}");
    assert!(lines[1].starts_with("busy Retry "), "{lines:?}");
    assert!(
        (20..=22).contains(&second_of(&lines[1])),
        "after 20 s, not at a check every 30 s: {lines:?}"
    );
}

#[tokio::test]
async fn a_retry_asked_for_before_a_restart_comes_on_time_after_it() {
    let setup = setup().await;
    let (clock, seen) = (tokio_clock(), Seen::default());
    let start = clock();
    let inbound = again_in_twenty_seconds(setup.builder(), &seen, clock.clone(), start)
        .start()
        .await
        .unwrap();
    let event = serve_busy(&setup).await;
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![event])
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // the process ends, and starts again 5 s later
    inbound.abort();
    drop(inbound);
    pass(5).await;
    let restarted = again_in_twenty_seconds(setup.builder(), &seen, clock, start)
        .start()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    pass(13).await;
    assert_eq!(seen.lines(), ["busy Live 0"], "not before it is due");
    pass(4).await;
    let lines = seen_lines(&seen, 2).await;
    assert_eq!(lines.len(), 2, "it came: {lines:?}");
    assert!(lines[1].starts_with("busy Retry "), "{lines:?}");
    assert!(
        (20..=22).contains(&second_of(&lines[1])),
        "20 s after it was asked for, across the restart: {lines:?}"
    );
    drop(restarted);
}

#[tokio::test]
async fn the_ledger_keeps_a_handled_event_as_long_as_the_bot_says_and_only_its_id() {
    let setup = setup().await;
    let seen = Seen::default();
    let clock = Arc::new(Mutex::new(SystemTime::now()));
    let question: OwnedEventId = owned_event_id!("$question");
    let tracked = question.clone();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let tap = |id: &str, minutes_ago: u64| {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(now - minutes_ago * 60_000)
            .reaction(&question, "✅")
            .event_id(OwnedEventId::try_from(id).unwrap())
            .into_raw_timeline()
    };
    // what a recovery at the start finds: one tap older than the ledger keeps anything
    setup
        .server
        .mock_room_relations()
        .match_target_event(question.clone())
        .ok(RoomRelationsResponseTemplate::default().events(vec![
            tap("$two-hours-ago", 120),
            tap("$ten-minutes-ago", 10),
        ]))
        .mount()
        .await;
    let inbound = recording(
        setup
            .builder()
            .clock({
                let clock = Arc::clone(&clock);
                move || *clock.lock().unwrap()
            })
            .ledger_started(SystemTime::now() - Duration::from_secs(24 * 3600))
            .keep_handled(Duration::from_secs(3600))
            .keep_ids_only()
            .handled_before_at([(
                owned_event_id!("$in-the-old-register"),
                SystemTime::now() - Duration::from_secs(20 * 60),
            )])
            .recover_reactions(move |_| {
                let tracked = tracked.clone();
                async move { vec![tracked] }
            }),
        &seen,
    )
    .start()
    .await
    .unwrap();
    inbound.settled().await;
    assert_eq!(
        seen.lines(),
        ["reaction $ten-minutes-ago on $question ✅"],
        "a recovery leaves alone what is older than the ledger keeps"
    );

    let hi = || {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .text_msg("hi")
            .event_id(event_id!("$hi"))
            .into_raw_sync()
    };
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![hi()])
        .await;
    let (room, sent, session, _) = inbound.ledger().row(&owned_event_id!("$hi")).await.unwrap();
    assert_eq!(
        (room.as_str(), sent, session),
        ("", None, None),
        "handled: only its ID and when it was seen"
    );
    *clock.lock().unwrap() += Duration::from_secs(30 * 60);
    inbound.tidy_now().await;
    setup
        .deliver(&inbound, room_id!("!room:example.org"), vec![hi()])
        .await;
    assert_eq!(
        seen.lines().len(),
        2,
        "known within its time: {:?}",
        seen.lines()
    );
    assert_eq!(
        inbound
            .ledger()
            .state(&owned_event_id!("$in-the-old-register"))
            .await
            .as_deref(),
        Some("done")
    );
    *clock.lock().unwrap() += Duration::from_secs(31 * 60);
    inbound.tidy_now().await;
    for gone in ["$hi", "$ten-minutes-ago", "$in-the-old-register"] {
        assert_eq!(
            inbound
                .ledger()
                .state(&OwnedEventId::try_from(gone).unwrap())
                .await,
            None,
            "{gone} is forgotten an hour after it was seen"
        );
    }
}

#[tokio::test]
async fn catching_up_takes_what_came_while_away_within_its_window_and_leaves_what_is_older() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3 * 3600))
            .catch_up(Duration::from_secs(30 * 60)),
        &seen,
    )
    .start()
    .await
    .unwrap();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let at = |minutes_ago: u64| {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(now - minutes_ago * 60_000)
    };
    // the first sync after a stop: what came meanwhile, as it happened
    let recent = || {
        at(10)
            .text_msg("ten minutes ago")
            .event_id(event_id!("$recent"))
            .into_raw_sync()
    };
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![
                at(120)
                    .text_msg("two hours ago")
                    .event_id(event_id!("$stale"))
                    .into_raw_sync(),
                at(119)
                    .text_msg("* two hours ago!")
                    .edit(event_id!("$stale"), matrix_sdk::ruma::events::room::message::RoomMessageEventContentWithoutRelation::text_plain("two hours ago!"))
                    .event_id(event_id!("$stale-edit"))
                    .into_raw_sync(),
                at(118)
                    .redaction(event_id!("$earlier"))
                    .event_id(event_id!("$stale-redaction"))
                    .into_raw_sync(),
                recent(),
            ],
        )
        .await;
    // a gap: read back as far as the window
    setup
        .server
        .mock_room_messages()
        .match_from("before-the-gap")
        .ok(RoomMessagesResponseTemplate::default().events(vec![
            at(5)
                .text_msg("in the gap")
                .event_id(event_id!("$gap"))
                .into_raw_timeline(),
            at(40)
                .text_msg("in the gap, too long ago")
                .event_id(event_id!("$gap-old"))
                .into_raw_timeline(),
        ]))
        .mount()
        .await;
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room_id!("!room:example.org"),
        "before-the-gap",
        vec![recent()],
    )
    .await;
    assert_eq!(
        seen.lines(),
        [
            "redaction $stale-redaction of Some(\"$earlier\")",
            "message $recent ten minutes ago",
            "message $gap in the gap",
        ]
    );
}

#[tokio::test]
async fn an_event_handed_over_again_comes_to_its_handler_once_more_whatever_its_age() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = setup
        .builder()
        .max_age(Kind::Message, Duration::from_secs(15 * 60))
        .on_message({
            let seen = seen.clone();
            move |ev: Event, said: Said| {
                let seen = seen.clone();
                async move { seen.push(format!("{} {} {:?}", ev.event_id, said.body, ev.origin)) }
            }
        })
        .start()
        .await
        .unwrap();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let message = |id: &EventId, minutes_ago: u64| {
        from(room_id!("!room:example.org"), "@alice:example.org")
            .server_ts(now - minutes_ago * 60_000)
            .text_msg("hello")
            .event_id(id)
            .into_raw_sync()
    };
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![message(event_id!("$fresh"), 1)],
        )
        .await;
    for (id, minutes_ago) in [(event_id!("$fresh"), 1), (event_id!("$old"), 120)] {
        setup
            .server
            .mock_room_event()
            .match_event_id()
            .room(room_id!("!room:example.org"))
            .ok(TimelineEvent::from_plaintext(message(id, minutes_ago)))
            .mount()
            .await;
    }
    let room = setup
        .client
        .get_room(room_id!("!room:example.org"))
        .unwrap();
    for id in [event_id!("$fresh"), event_id!("$old")] {
        assert_eq!(
            inbound.hand_over_again(&room, id).await.unwrap(),
            HandedOver::Queued(Kind::Message)
        );
    }
    inbound.settled().await;
    // once more each, and no more: the server sending it again is seen before
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![message(event_id!("$fresh"), 1)],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "$fresh hello Live",
            "$fresh hello Requested",
            "$old hello Requested"
        ]
    );
    // the server does not know it
    assert!(inbound
        .hand_over_again(&room, event_id!("$unknown"))
        .await
        .is_err());
}

const FLAT: Commands = Commands::flat(&[
    Spec::new("top", "📌", "a topic"),
    Spec::new("help", "❓", "help"),
    Spec::new("link", "🔗", "a code"),
]);

#[tokio::test]
async fn one_command_may_be_older_than_the_others_and_the_room_check_knows_which_it_is() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = setup
        .builder()
        .commands(FLAT)
        .max_age(Kind::Command, Duration::from_secs(15 * 60))
        .max_age_of("top", Duration::from_secs(6 * 3600))
        // in the other room only `!link`
        .rooms(Rooms::check_command(
            |event: Event, kind: Kind, call: Option<Call>| async move {
                event.room.room_id() == room_id!("!room:example.org")
                    || (kind == Kind::Command
                        && matches!(call, Some(Call::Run { spec, .. }) if spec.name == "link"))
            },
        ))
        .on_command({
            let seen = seen.clone();
            move |ev: Event, command: Command| {
                let seen = seen.clone();
                async move {
                    if let Call::Run { spec, .. } = &command.call {
                        seen.push(format!("{} {}", ev.event_id, spec.name));
                    }
                }
            }
        })
        .start()
        .await
        .unwrap();
    let now = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let at = |room: &RoomId, minutes_ago: u64| {
        from(room, "@alice:example.org").server_ts(now - minutes_ago * 60_000)
    };
    let room = room_id!("!room:example.org");
    setup
        .deliver(
            &inbound,
            room,
            vec![
                at(room, 60)
                    .text_msg("!top bikes")
                    .event_id(event_id!("$top"))
                    .into_raw_sync(),
                at(room, 7 * 60)
                    .text_msg("!top too old")
                    .event_id(event_id!("$top-old"))
                    .into_raw_sync(),
                at(room, 60)
                    .text_msg("!help")
                    .event_id(event_id!("$help-old"))
                    .into_raw_sync(),
                at(room, 1)
                    .text_msg("!help")
                    .event_id(event_id!("$help"))
                    .into_raw_sync(),
            ],
        )
        .await;
    let other = room_id!("!other:example.org");
    setup
        .deliver(
            &inbound,
            other,
            vec![
                at(other, 1)
                    .text_msg("!link anna")
                    .event_id(event_id!("$link"))
                    .into_raw_sync(),
                at(other, 1)
                    .text_msg("!help")
                    .event_id(event_id!("$help-other"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(seen.lines(), ["$top top", "$help help", "$link link"]);
}

#[test]
fn a_fetched_message_reads_as_a_received_one() {
    use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
    let content = |json: serde_json::Value| -> RoomMessageEventContent {
        serde_json::from_value(json).unwrap()
    };
    let Some(Read::Said(said)) = read_message(content(serde_json::json!({
        "msgtype": "m.text",
        "body": "> <@ben:example.org> earlier\n\nan answer",
        "m.relates_to": {"rel_type": "m.thread", "event_id": "$root",
                         "is_falling_back": false, "m.in_reply_to": {"event_id": "$earlier"}},
    }))) else {
        panic!("not said");
    };
    assert_eq!(said.body, "an answer");
    assert_eq!(said.thread_root().unwrap().as_str(), "$root");
    assert_eq!(said.replied_to().unwrap().as_str(), "$earlier");
    let Some(Read::Edit(edit)) = read_message(content(serde_json::json!({
        "msgtype": "m.text",
        "body": "* new",
        "m.new_content": {"msgtype": "m.text", "body": "new"},
        "m.relates_to": {"rel_type": "m.replace", "event_id": "$old"},
    }))) else {
        panic!("not an edit");
    };
    assert_eq!((edit.target.as_str(), edit.body.as_str()), ("$old", "new"));
}

// ── Lanes, the reader behind the sync, pages read back, the sweep ─────────

fn id(event_id: &str) -> OwnedEventId {
    OwnedEventId::try_from(event_id).unwrap()
}

/// Events of `room` from alice, sent now.
fn now_in(room: &RoomId) -> EventFactory {
    from(room, "@alice:example.org").server_ts(u64::from(
        matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0,
    ))
}

/// A handler of messages that notes "<body> <origin>"; `hold` waits for `release`, after
/// telling `started`.
fn holding(
    builder: InboundBuilder,
    seen: &Seen,
    hold: &'static str,
    started: &Arc<Notify>,
    release: &Arc<Notify>,
) -> InboundBuilder {
    let (seen, started, release) = (seen.clone(), Arc::clone(started), Arc::clone(release));
    builder.on_message(move |ev: Event, said: Said| {
        let (seen, started, release) = (seen.clone(), Arc::clone(&started), Arc::clone(&release));
        async move {
            if said.body == hold {
                started.notify_one();
                release.notified().await;
            }
            seen.push(format!("{} {:?}", said.body, ev.origin));
        }
    })
}

#[tokio::test]
async fn a_full_lane_holds_the_reader_and_what_the_sync_moved_on_past_meanwhile_is_read_back() {
    let setup = setup().await;
    let (seen, started, release) = (Seen::default(), Arc::default(), Arc::default());
    let inbound = holding(
        setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3600))
            .lane_capacity(2)
            .recover_messages(Duration::from_secs(600)),
        &seen,
        "e1",
        &started,
        &release,
    )
    .start()
    .await
    .unwrap();
    let (room, other) = (
        room_id!("!room:example.org"),
        room_id!("!other:example.org"),
    );
    let f = |n: u32| {
        now_in(other)
            .text_msg(format!("f{n}"))
            .event_id(id(&format!("$f{n}")))
    };
    // what the server reads back of the other room, newest first
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/_matrix/client/v3/rooms/!other:example\.org/messages$",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "start": "now",
                "chunk": (1..=40).rev().map(|n| f(n).into_raw_timeline()).collect::<Vec<_>>(),
            })),
        )
        .mount(setup.server.server())
        .await;
    // four events for a lane of two: the first runs and waits, two wait in the lane, the
    // reader waits with the fourth
    crate::testing::sync_timeline(
        &setup.server,
        &setup.client,
        room,
        (1..=4).map(|n| {
            now_in(room)
                .text_msg(format!("e{n}"))
                .event_id(id(&format!("$e{n}")))
                .into_raw_sync()
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("the first handler runs");
    // the sync goes on meanwhile, with more answers than the SDK keeps for a reader (32)
    for n in 1..=40 {
        crate::testing::sync_timeline(&setup.server, &setup.client, other, [f(n).into_raw_sync()])
            .await;
    }
    assert_eq!(inbound.backlog(), 4, "the reader waits at the full lane");
    release.notify_one();
    inbound.settled().await;
    let lines = seen.lines();
    let of = |prefix: char| {
        lines
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(of('e'), ["e1 Live", "e2 Live", "e3 Live", "e4 Live"]);
    let want: Vec<String> = (1..=40).map(|n| format!("f{n} Recovered")).collect();
    assert_eq!(
        of('f'),
        want,
        "each once, in order, the ones the reader missed too"
    );
}

/// Handlers that note when each message starts and ends; `a1` waits up to `wait` for `b1`
/// to start and says whether it did.
fn a1_waits_for_b1(builder: InboundBuilder, seen: &Seen, wait: Duration) -> InboundBuilder {
    let (seen, b1) = (seen.clone(), Arc::new(Notify::new()));
    builder.on_message(move |_: Event, said: Said| {
        let (seen, b1) = (seen.clone(), Arc::clone(&b1));
        async move {
            seen.push(format!("start {}", said.body));
            match said.body.as_str() {
                "a1" => {
                    let met = tokio::time::timeout(wait, b1.notified()).await.is_ok();
                    seen.push(format!("end a1, b1 meanwhile: {met}"));
                    return;
                }
                "b1" => b1.notify_one(),
                _ => {}
            }
            seen.push(format!("end {}", said.body));
        }
    })
}

#[tokio::test]
async fn one_lane_for_the_bot_takes_its_rooms_one_after_another() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = a1_waits_for_b1(
        setup.builder().lanes(Lanes::One),
        &seen,
        Duration::from_millis(500),
    )
    .start()
    .await
    .unwrap();
    let (room, other) = (
        room_id!("!room:example.org"),
        room_id!("!other:example.org"),
    );
    let a = from(room, "@alice:example.org");
    crate::testing::sync_timeline(
        &setup.server,
        &setup.client,
        room,
        [
            a.text_msg("a1").event_id(event_id!("$a1")).into_raw_sync(),
            a.text_msg("a2").event_id(event_id!("$a2")).into_raw_sync(),
        ],
    )
    .await;
    setup
        .deliver(
            &inbound,
            other,
            vec![from(other, "@bob:example.org")
                .text_msg("b1")
                .event_id(event_id!("$b1"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(
        seen.lines(),
        [
            "start a1",
            "end a1, b1 meanwhile: false",
            "start a2",
            "end a2",
            "start b1",
            "end b1"
        ]
    );
}

#[tokio::test]
async fn lanes_by_a_key_take_two_senders_of_a_room_side_by_side_each_in_order() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = a1_waits_for_b1(
        setup
            .builder()
            .lanes(Lanes::by(|event| event.sender.to_string())),
        &seen,
        Duration::from_secs(5),
    )
    .start()
    .await
    .unwrap();
    let room = room_id!("!room:example.org");
    let (a, b) = (
        from(room, "@alice:example.org"),
        from(room, "@bob:example.org"),
    );
    setup
        .deliver(
            &inbound,
            room,
            vec![
                a.text_msg("a1").event_id(event_id!("$a1")).into_raw_sync(),
                a.text_msg("a2").event_id(event_id!("$a2")).into_raw_sync(),
                b.text_msg("b1").event_id(event_id!("$b1")).into_raw_sync(),
            ],
        )
        .await;
    let lines = seen.lines();
    let at = |line: &str| {
        lines
            .iter()
            .position(|l| l == line)
            .unwrap_or_else(|| panic!("{line} in {lines:?}"))
    };
    assert!(
        at("start b1") < at("end a1, b1 meanwhile: true"),
        "bob did not wait for alice: {lines:?}"
    );
    assert!(
        at("end a1, b1 meanwhile: true") < at("start a2"),
        "alice's in order: {lines:?}"
    );
}

#[tokio::test]
async fn a_lane_without_an_event_for_a_minute_ends_and_the_next_event_starts_one_again() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(setup.builder(), &seen).start().await.unwrap();
    let room = room_id!("!room:example.org");
    let message = |body: &str| {
        from(room, "@alice:example.org")
            .text_msg(body)
            .event_id(id(&format!("${body}")))
            .into_raw_sync()
    };
    setup.deliver(&inbound, room, vec![message("one")]).await;
    assert_eq!(inbound.lanes_open(), 1);
    pass(58).await;
    assert_eq!(inbound.lanes_open(), 1, "not before a minute");
    pass(3).await;
    assert_eq!(
        inbound.lanes_open(),
        0,
        "ended a minute after its last event"
    );
    setup.deliver(&inbound, room, vec![message("two")]).await;
    assert_eq!(inbound.lanes_open(), 1);
    assert_eq!(seen.lines(), ["message $one one", "message $two two"]);
}

#[tokio::test]
async fn reactions_are_read_back_over_pages_and_a_message_the_server_fails_for_leaves_the_others() {
    let setup = setup().await;
    let counted = Seen::default();
    let room = room_id!("!room:example.org");
    let (q1, q2, q3) = (
        owned_event_id!("$q1"),
        owned_event_id!("$q2"),
        owned_event_id!("$q3"),
    );
    let tap = |tap: &str, target: &EventId| {
        now_in(room)
            .reaction(target, tap.trim_start_matches('$'))
            .event_id(id(tap))
            .into_raw_timeline()
    };
    // q1 on two pages, newest first: the second asked for with the first one's token
    setup
        .server
        .mock_room_relations()
        .match_target_event(q1.clone())
        .match_from("page-2")
        .ok(RoomRelationsResponseTemplate::default().events(vec![tap("$r1", &q1)]))
        .mount()
        .await;
    setup
        .server
        .mock_room_relations()
        .match_target_event(q1.clone())
        .ok(RoomRelationsResponseTemplate::default()
            .events(vec![tap("$r3", &q1), tap("$r2", &q1)])
            .next_batch("page-2"))
        .mount()
        .await;
    // q2: the server fails
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/relations/\$q2/"))
        .respond_with(
            wiremock::ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({"errcode": "M_UNKNOWN", "error": "broken"})),
        )
        .mount(setup.server.server())
        .await;
    setup
        .server
        .mock_room_relations()
        .match_target_event(q3.clone())
        .ok(RoomRelationsResponseTemplate::default().events(vec![tap("$r4", &q3)]))
        .mount()
        .await;
    let tracked = vec![q1.clone(), q2.clone(), q3.clone()];
    let inbound = setup
        .builder()
        .ledger_started(SystemTime::now() - Duration::from_secs(3600))
        .recover_reactions(move |at| {
            let tracked = tracked.clone();
            async move {
                if at == room_id!("!room:example.org") {
                    tracked
                } else {
                    Vec::new()
                }
            }
        })
        .on_reaction({
            let counted = counted.clone();
            move |ev: Event, reaction: Reaction| {
                let counted = counted.clone();
                async move {
                    counted.push(format!(
                        "{} on {} {:?}",
                        reaction.key, reaction.target, ev.origin
                    ))
                }
            }
        })
        .start()
        .await
        .unwrap();
    inbound.settled().await;
    assert_eq!(
        counted.lines(),
        [
            "r1 on $q1 Recovered",
            "r2 on $q1 Recovered",
            "r3 on $q1 Recovered",
            "r4 on $q3 Recovered"
        ]
    );
}

#[tokio::test]
async fn a_gap_is_read_back_over_pages_and_a_page_the_server_fails_for_keeps_what_came_before() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3600))
            .recover_messages(Duration::from_secs(600)),
        &seen,
    )
    .start()
    .await
    .unwrap();
    let room = room_id!("!room:example.org");
    let message = |body: &str| {
        now_in(room)
            .text_msg(body)
            .event_id(id(&format!("${body}")))
    };
    let page = |bodies: &[&str], end: &str| {
        RoomMessagesResponseTemplate::default()
            .events(
                bodies
                    .iter()
                    .map(|b| message(b).into_raw_timeline())
                    .collect(),
            )
            .end_token(end)
    };
    for (from, bodies, end) in [
        ("before-the-gap", &["m4", "m3"][..], "page-2"),
        ("page-2", &["m2", "m1"][..], "page-3"),
    ] {
        setup
            .server
            .mock_room_messages()
            .match_from(from)
            .ok(page(bodies, end))
            .mount()
            .await;
    }
    for broken in ["page-3", "broken-at-once"] {
        setup
            .server
            .mock_room_messages()
            .match_from(broken)
            .error500()
            .mount()
            .await;
    }
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room,
        "before-the-gap",
        vec![message("new").into_raw_sync()],
    )
    .await;
    assert_eq!(
        seen.lines(),
        [
            "message $m1 m1",
            "message $m2 m2",
            "message $m3 m3",
            "message $m4 m4",
            "message $new new"
        ]
    );
    // a gap whose first page fails: nothing read back, the new events still go
    deliver_after_gap(
        &setup.server,
        &setup.client,
        &inbound,
        room,
        "broken-at-once",
        vec![message("newer").into_raw_sync()],
    )
    .await;
    assert_eq!(seen.lines().last().unwrap(), "message $newer newer");
    assert_eq!(seen.lines().len(), 6);
}

/// An encrypted event of alice's for which the bot has no key.
fn unreadable(event_id: &EventId) -> TimelineEvent {
    EventFactory::new()
        .room(room_id!("!room:example.org"))
        .sender(user_id!("@alice:example.org"))
        .event(
            matrix_sdk::ruma::events::room::encrypted::RoomEncryptedEventContent::new(
                matrix_sdk::ruma::events::room::encrypted::EncryptedEventScheme::MegolmV1AesSha2(
                    matrix_sdk::ruma::events::room::encrypted::MegolmV1AesSha2ContentInit {
                        ciphertext: "unreadable".to_owned(),
                        sender_key: "key".to_owned(),
                        device_id: "DEVICE".into(),
                        session_id: "session".to_owned(),
                    }
                    .into(),
                ),
                None,
            ),
        )
        .event_id(event_id)
        .into_utd_sync_timeline_event()
}

/// Until `event`'s state in the ledger is `state` (at most 5 s): what it is then.
async fn state_becomes(inbound: &Inbound, event: &OwnedEventId, state: &str) -> Option<String> {
    for _ in 0..100 {
        if inbound.ledger().state(event).await.as_deref() == Some(state) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    inbound.ledger().state(event).await
}

#[tokio::test]
async fn every_five_minutes_the_sweep_tries_waiting_events_again_and_gives_up_the_old_ones() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = setup
        .builder()
        .clock(tokio_clock())
        .late_decryption_window(Duration::from_secs(400))
        .on_message({
            let seen = seen.clone();
            move |ev: Event, said: Said| {
                let seen = seen.clone();
                async move { seen.push(format!("{} {} {:?}", ev.event_id, said.body, ev.origin)) }
            }
        })
        .start()
        .await
        .unwrap();
    let room = setup
        .client
        .get_room(room_id!("!room:example.org"))
        .unwrap();
    let (backup, never) = (owned_event_id!("$backup"), owned_event_id!("$never"));
    // the server gives one readable by now (its key came from a backup, no notice of it), the
    // other one still not
    setup
        .server
        .mock_room_event()
        .match_event_id()
        .ok(TimelineEvent::from_plaintext(
            from(room_id!("!room:example.org"), "@alice:example.org")
                .text_msg("from the backup")
                .event_id(&backup)
                .into_raw_sync(),
        ))
        .mount()
        .await;
    setup
        .server
        .mock_room_event()
        .match_event_id()
        .ok(unreadable(&never))
        .mount()
        .await;
    for event in [&backup, &never] {
        inbound
            .core
            .accept(&room, &unreadable(event), Origin::Live)
            .await;
    }
    pass(298).await;
    // time for a fetch that should not come
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(seen.lines().is_empty(), "not before five minutes");
    pass(3).await;
    assert_eq!(
        seen_lines(&seen, 1).await,
        ["$backup from the backup LateDecrypted"]
    );
    assert_eq!(
        state_becomes(&inbound, &never, "expired").await.as_deref(),
        Some("undecrypted"),
        "still in its window"
    );
    pass(300).await;
    assert_eq!(
        state_becomes(&inbound, &never, "expired").await.as_deref(),
        Some("expired"),
        "given up at the sweep after its window"
    );
    assert_eq!(seen.lines().len(), 1);
}

/// A scheduled "nobody has done it yet" must not come before what people did while the bot was
/// away: the pipeline has caught up only once a sync response after the start and the taps
/// read back at the start (slow here) are handled.
#[tokio::test]
async fn the_pipeline_has_caught_up_once_a_sync_and_the_taps_read_back_at_the_start_are_handled() {
    use crate::testing::wiremock::{matchers, Mock, ResponseTemplate};
    let setup = setup().await;
    let room = room_id!("!room:example.org");
    let question: OwnedEventId = owned_event_id!("$question");
    let sent = u64::from(matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let tap = from(room, "@alice:example.org")
        .server_ts(sent)
        .reaction(&question, "✅")
        .event_id(event_id!("$tap"))
        .into_raw_timeline();
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"chunk": [tap]}))
                .set_delay(Duration::from_millis(500)),
        )
        .mount(setup.server.server())
        .await;
    let seen = Seen::default();
    let inbound = recording(
        setup
            .builder()
            .ledger_started(SystemTime::now() - Duration::from_secs(3600))
            .recover_reactions(move |r| {
                let tracked = question.clone();
                async move {
                    if r == room_id!("!room:example.org") {
                        vec![tracked]
                    } else {
                        Vec::new()
                    }
                }
            }),
        &seen,
    )
    .start()
    .await
    .unwrap();
    assert!(!inbound.caught_up());
    // the first sync is read while the server still answers the reading back
    setup
        .server
        .mock_sync()
        .ok_and_run(&setup.client, |_| {})
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(seen.lines().is_empty());
    assert!(!inbound.caught_up());
    tokio::time::timeout(Duration::from_secs(5), inbound.wait_caught_up())
        .await
        .expect("caught up");
    assert!(inbound.caught_up());
    assert_eq!(seen.lines(), ["reaction $tap on $question ✅"]);
}

/// Settled is not caught up: without a sync response after the start, the bot has not heard
/// what happened while it was away.
#[tokio::test]
async fn without_a_sync_after_the_start_the_pipeline_has_not_caught_up_however_settled() {
    let setup = setup().await;
    let seen = Seen::default();
    let inbound = recording(setup.builder(), &seen).start().await.unwrap();
    inbound.settled().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!inbound.caught_up());
    setup
        .deliver(
            &inbound,
            room_id!("!room:example.org"),
            vec![from(room_id!("!room:example.org"), "@bob:example.org")
                .text_msg("while away")
                .event_id(event_id!("$away"))
                .into_raw_sync()],
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), inbound.wait_caught_up())
        .await
        .expect("caught up");
    assert_eq!(seen.lines(), ["message $away while away"]);
}

/// The sync does not wait a second between two answers (the SDK's default): a tap that comes
/// while the bot handles the last batch is fetched at once.
#[test]
fn caught_up_sooner_the_sync_loop_is_not_throttled() {
    let settings = format!("{:?}", crate::sync::sync_settings());
    assert!(settings.contains("throttle_sync_loop: false"), "{settings}");
}
