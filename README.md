# mxbot-common

Shared Matrix infrastructure for the mxbot fleet (calendar, cleaning, email,
garbage, geoguessr, health, link, quiz, radar, telegram-mirror, transcribe,
translate and tuneguessr bots).

Bots depend on it via git:

```toml
mxbot-common = { git = "https://github.com/PolynomialDivision/mxbot-common" }
```

## Crates

The repository is a cargo workspace with one `Cargo.lock`:

| Crate | Directory | What | Matrix |
|---|---|---|---|
| `mxbot-common` | `.` | the Matrix runtime and everything below | matrix-sdk |
| `house-calendar` | `house-calendar/` | `ics`, `caldav`, `nextcloud` | none |
| `house-directory` | `house-directory/` | `allow` (allow-lists), `directory` (the house directory's client), `membership` (the mass-removal guard; feature `directory`), `web` (feature `web`) | ruma's ID types only, the SDK's ruma version |
| `house-plan` | `house-plan/` | the `house-plan/1` building model (floors, rooms, walls, openings): types, canonical JSON, validation and the `house-plan` command line | none |

mxbot-common re-exports them under the paths they always had, behind the same features:
`mxbot_common::calendar` (feature `calendar`), `mxbot_common::{directory, membership}`
(feature `directory`), `mxbot_common::web` (feature `web`), `mxbot_common::config::AllowList`.
Cargo finds each crate by name in the one git repository, so a bot may also depend on one of
them directly:

```toml
house-calendar = { git = "https://github.com/PolynomialDivision/mxbot-common" }
```

`cargo test -p house-calendar` and `cargo test -p house-directory --all-features` build no
Matrix SDK.

## Matrix SDK

This crate is the single place the fleet's Matrix SDK is declared: matrix-sdk 0.20.0
on a fork with one downstream commit. The commit lets a send put fields into the cleartext
of its encrypted event (`with_cleartext_content`); the port asks for the message's
`m.mentions` there (`[matrix] cleartext_mentions`, on by default; `send::CleartextMentions`)
so the homeserver's mention push rules work in encrypted rooms. That is not standard Matrix
(MSC3952 keeps mentions encrypted) and tells every server in the room who is mentioned; a
room can be left out (`cleartext_mentions_except`). The commit is on the fork branch
`cleartext-content-0.20.0`. The event cache is off (`session.rs`).

Bots do **not** depend on `matrix-sdk` themselves and need
no `[patch.crates-io]` section; they use the re-export:

```rust
use mxbot_common::matrix_sdk::{ruma::OwnedUserId, Room};
```

Tests that need the SDK's mock client enable the `testing` feature in
`[dev-dependencies]`. It also brings `mxbot_common::testing`: a mock homeserver
with what a bot's start asks already answered (`Homeserver::start_bot`), and the
SDK's sync and event builders (`testing::sdk_test`).

## Starting a bot

```rust
mxbot_common::health::check_if_asked();   // `<bot> --healthcheck`: answer and exit
let config: Config = mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;
mxbot_common::logging::init("my_bot");

let bot = Bot::builder("my-bot", env!("CARGO_PKG_VERSION"))
    .settings(settings.store().clone())   // optional runtime settings
    .admin_help("!mycommand: …")         // optional, listed by `!admin`
    .start(&config.matrix, &config.security)
    .await?;                               // session, verification, invites, admin console;
                                           // an empty store's first sync (history: no handler sees it)

bot.inbound()                              // the inbound pipeline (below)
    .commands(COMMANDS)
    .rooms(Rooms::only([room_id]))
    .on_command(|event, command| async move { /* … */ })
    .start()
    .await?;
bot.initial_sync().await;                  // retried; also joins pending invites
bot.run().await                            // sync until SIGTERM/SIGINT, then work off the queues
```

`<bot> --check-config config.toml` loads the config and exits, before the bot opens its store or
connects: 0 when it loads, 78 when it is refused (unreadable, no TOML, a wrong type, a missing
key; with `MXBOT_STRICT_CONFIG` also an unknown one). `load_toml` does that for every bot that
takes the path from `config_path_from_args`; what the bot itself checks afterwards is not covered.
A bot that reads its arguments itself and has a `--check-config` of its own: a refused config
exits 78 there too, one that loads is returned for the bot's own checks. The printed error can
quote a line of the file.

`start` checks the session before it sends anything with it: a token the homeserver rejects,
a token of another account or device, and a new store under a device ID the server holds other
keys for each end the start with an error naming why (also in the status file,
`matrix.fatal_reason`). A homeserver that does not answer is asked again. Once the token is
rejected while the bot runs, `run` returns that error.

## Receiving: the inbound pipeline (`dispatch`)

A bot registers typed handlers instead of calling `Client::add_event_handler`:
`on_message(Event, Said)`, `on_command(Event, Command)` (the text its `Commands` table names),
`on_edit`, `on_reaction`, `on_redaction`, `on_member`, `on_own` (the bot's own events, which
no other handler sees) and `on_undecryptable` (told only; the event comes to its handler once
it can be read). A handler returns `()` or an `Outcome` (`RetryIn(d)`: hand it over again
later, kept across a restart).

An edit counts only by the sender of the message it replaces (the spec ignores another's, the
server refuses none). The pipeline does not know that sender without asking the server, so a
bot that acts on edits of others' messages checks it: against the sender it kept, or with
`edit.original(&event)` (`Room::event`: `Original::BySender(original)`, `NotBySender`, or
`Unsure`, which is `RetryIn(private::ASK_AGAIN)`). A bot that reads another's message as it
reads now takes `dispatch::edits(&room, &original, &sender)`: the edits by the original's
sender, every page of `/relations`, decrypted, the newest first (tried again like
`reaction::collect`; an error means they could not be read whole).

The pipeline does once what every handler did at its top: the room is joined; the bot's own
events go only to `on_own`; the admin console answers its commands and marks what an admin
sends in their console chat (`Event::console`: such a command runs as the admin's, whatever
`rooms` says); `max_age(kind, d)` drops what is older; `require_encryption()` drops a
message sent in the clear into an encrypted room (reactions and redactions count: clients
never encrypt them); `rooms(..)` decides the rest (`All`, `Only`, `Check` per event).

Events of one lane (`Lanes::PerRoom` by default, `One`, `by(key)`) are handled one after
another, lanes side by side, never inside the sync loop. A ledger (`inbound.sqlite3` in the
store directory: IDs and states, no content) hands every event over once, whatever way it
comes again, and takes up at the next start what a stop or a crash cut off. An event that
arrives without its room key waits for it (`late_decryption_window`, an hour by default). After
a gap in the sync, `recover_messages(window)` reads the room's events of the gap back and
`recover_reactions(tracked)` the reactions on the bot's tracked messages (also once at the
start; `tracked` is an async closure asked per room at that moment). `Inbound::caught_up()`
says whether a sync response after the start and what it and that first reading back brought
are handled; a scheduled "nobody did it yet" waits for it (`wait_caught_up`). Tests: `testing::deliver`, `deliver_after_gap`, `events`, `Homeserver::join`,
`admin_dm` and `Inbound::settled`.

A bot that still has its own handlers starts each message handler with the admin console:

```rust
move |ev: OriginalSyncRoomMessageEvent, room: Room, encryption: Option<EncryptionInfo>| async move {
    match bot.admin.handle(&room, &ev, encryption.as_ref()).await {
        Dispatch::Handled => return,          // console command, answered
        Dispatch::AdminDm => { /* bot command from an admin's DM: reply in `room` */ }
        Dispatch::Continue => { /* normal processing */ }
    }
}
```

Broadcasting bots post to `bot.broadcast_rooms()`: joined rooms allowed by
`allowed_rooms`, never into direct chats (admin direct chats only with
`receive_broadcasts`).

## Configuration (`[matrix]` / `[security]`)

| Key | Meaning |
| --- | --- |
| `matrix.cleartext_mentions` | Default `true`: a message's `m.mentions` (when they name someone or `@room`) also go into the cleartext of its encrypted event, so mention push rules fire. Every server in the room then learns who is mentioned. `false`: nowhere. |
| `matrix.cleartext_mentions_except` | Room IDs where that copy is off even with `cleartext_mentions = true`. Default `[]`. |
| `matrix.working_reaction` | Default `true`: 👀 on someone's message while a long job for it runs (`working`, below); `false`: only the job runs. Read only by bots that have such jobs (cleaning-bot, schnaeppchenjaeger-bot). |
| `matrix.access_token`, `matrix.recovery_key` | May instead be set via `MATRIX_ACCESS_TOKEN` / `MATRIX_RECOVERY_KEY`. |
| `matrix.recovery_key` | Optional passphrase. With it the bot keeps its cross-signing identity in its account's secret storage (with a room key backup) and takes it back when it starts from an empty store, so a lost store does not leave the account with an identity nobody holds (`recovery`). A lost store needs a new device ID: clients refuse new keys under an ID they know. `tests/recovery_homeserver.rs` runs this against a real homeserver (ignored by default). |
| `security.allowed_inviters` | **Required.** `"all"` or a list of user IDs; `[]` allows nobody. Omitted = the bot refuses to start. |
| `security.allowed_rooms` | **Required.** `"all"` or a list of room IDs the bot may join and post to; `[]` for none. Omitted = the bot refuses to start. |
| `security.dm_rooms` | Rooms whose current members may open a private chat with the bot (direct invite; the bot leaves unless it is just the two of them, encrypted; while the server cannot say whether the inviter is a member, the invite stays pending and is looked at again later, never rejected for that). Bots keep and check such chats through the register of private chats (`private::Chats`) and the one verdict (`bot.privacy()`), see `private` below. |
| `security.admin_users` | Admins. Invalid IDs are a startup error. |
| `security.encryption_strategy` | `identity_based` (default), `only_trusted`, `all_devices`. |
| `security.trust` | Whose devices count. `verified` (default): an identity verified with the bot (`!admin verify`); if that person resets their keys, nothing reaches them until another admin runs `!reset-trust` and they verify again. `cross_signed`: every device signed with the person's current identity; a new identity is accepted (logged), unsigned devices still get nothing. Goes with `identity_based`. Gives up protection against a full account takeover with a key reset. |
| `security.verification.*` | Who may verify with the bot (admins always may), flow limits. |
| `security.admin_dm.*` | Admin direct-chat policy, see below. |

`STORE_PATH` (default `store`) holds the SDK stores and the bot's own files.

`MXBOT_HEARTBEAT_FILE` (optional) names a file that gets the current Unix
time after every successful sync, for container health checks such as
`f="$MXBOT_HEARTBEAT_FILE"; [ -f "$f" ] && [ $(( $(date +%s) - $(cat "$f") )) -lt 120 ]`.
Unset, nothing is written.

## Admin direct chats

Admins can open a direct chat with any bot and run commands there instead
of in shared rooms:

```
!admin                      help (includes the bot's own admin commands)
!admin status               bot, session and trust status
!admin verify               mutual emoji (SAS) verification with you
!admin settings             runtime settings
!admin set <key> <value>    change a runtime setting (persisted)
!admin unset <key>          revert a setting to the config file value
!reset-trust <user>         allow one re-verification of <user>
!verify-device <user> <dev> verify a specific device
```

A message is accepted only if the sender is an admin, the room is the bot's
direct chat with exactly that admin (the bot's own `m.direct` data) and a private
chat by the one verdict (`bot.privacy()`: the bot and the admin joined, nobody else
joined, invited or knocking, the join rule `invite`, encrypted; while the server
cannot say, the command waits, `Dispatch::Later`, and is answered about 30 s later),
the event was end-to-end encrypted (`require_encryption`, default
on) and (with `require_verified_device = true`) it came from a device that
counts under `security.trust`: verified with the bot, or (`cross_signed`)
signed by the admin's own current identity. Bot-specific commands (e.g.
`!startquiz`) are passed back to the bot as `Dispatch::AdminDm` and
answered in the direct chat.
Elsewhere every console command is refused, `!reset-trust` / `!verify-device`
included; an admin is told to use the direct chat.

## Runtime settings

`settings::Settings<T>` holds non-secret knobs admins may change at runtime.
The config file provides the defaults; overrides are validated against `T`
and stored in `store/settings.json`. Secrets never belong in `T`.

## Commands, replies, reaction buttons

`command` holds a bot's commands as one `const` table: parsing and the help
come from it, the bot keeps its own command enum and handlers.

```rust
use mxbot_common::command::{Commands, Parsed, Spec};

const COMMANDS: Commands = Commands::family(
    "garbage",                                         // `!garbage <verb> …`
    &[
        Spec::new("", "📋", "next per type"),           // `!garbage` alone
        Spec::new("next", "⏭️", "next pickup").aliases(&["n"]),
        Spec::new("refresh", "🔄", "reload").admin(),
        Spec::new("help", "", "this help").aliases(&["?"]).hidden(),
    ],
);

match COMMANDS.parse_as(body, || bot.is_admin(&sender)) {
    Parsed::Run(cmd) => { /* cmd.spec.name, cmd.rest */ }
    Parsed::Refused(_) => { /* reply::NOT_ADMIN or the bot's own text */ }
    Parsed::Unknown(word) => { /* `!garbage <word>`: help or a hint */ }
    Parsed::NotOurs => {}                              // stay silent
}
let help = COMMANDS.help("🗑️ Garbage commands");    // "📋 !garbage: next per type\n⏭️ …"
```

* Families (`!garbage <verb>`) answer unknown verbs (`Parsed::Unknown`); flat
  tables (`Commands::flat`, `!today`) leave unknown heads alone, since bots
  share rooms.
* Who may run a spec: everyone, `.admin()` (others get `Refused`) or
  `.admin_silent()` (others are ignored). `parse` skips the check, for bots
  that check in their handler; `parse_as` asks the hook only when needed.
* Per table: `.case_sensitive()` (default: ASCII case-insensitive),
  `.raw_body()` (keep a reply's quoted fallback, default: stripped),
  `.separator(" · ")` in the help (default `": "`). `admin_help()` lists the
  admin specs for `BotBuilder::admin_help`.

`reply` offers `NOT_ADMIN` and `plain_and_html` (escaped, line breaks as `<br>`).

`reaction::key` / `is_one_of` compare reaction keys without variation
selectors (skin tones still count). Buttons under a message:

* `reaction::seed(&room, &event, &["✅", "❌"], &key)`: the n-th under `key.part(n)`, so
  seeding again after a restart adds nothing; a button the server has already is looked up.
  Returns the bot's `Buttons` (key and reaction event, in order; serialisable).
* `reaction::align(&room, &event, had, &want, &key)`: the common start stays, the rest is
  taken back and the missing ones added; `had: None` reads the bot's own from the server.
* `reaction::consume(&room, &tap, &key)`: take a resident's tap away again, only with the
  power to redact other people's events; the same key for the same tap redacts it once.
* `reaction::collect(&room, &event)`: the reactions a message has on the server, every page,
  decrypted, without the redacted ones, newest first; an error when it could not be read
  whole. `latest_per_sender(|key| ..)` (each person's latest accepted choice, not the
  bot's), `of(&user)`, `own()` (the bot's as `Buttons`), `undecryptable`.

A state of what the bot does with someone's message, as its one reaction on it:

* `reaction::mark(&room, &event, Some("📤"), &key, retry)`: the bot's other reactions on the
  message are taken back first, then the mark is added if it is missing (`None`: no mark).
  Read from the server each time, so the same call after a restart, or again, changes only
  what is not so yet; never two marks at once. `Marked::Shown`, `Gone` (the message was taken
  away or is unknown: nothing set), `Unsure` (try again later with the same key: the server
  was away), `Refused` (for good). `key` names the change (an outbox row's `send_key()`).

* `reaction::mark_among(&room, &event, Some("👀"), &["👀"], &key, retry)`: the same, but only
  the bot's reactions with one of those keys are taken back; its other reactions there stay.

"The bot is working on it" (`working`):

* `Working::open(store.join("working.json"), matrix.working_reaction)` once, `working.tidy(&client)`
  after the start, then `working.on(&room, &event, job).await` around a long job for someone's
  message (a command, a photo): 👀 on that message if the job still runs after 2 s (a quick
  answer does not flicker), gone once the job is over, also when it failed; the bot's other
  reactions there stay, a message taken away gets none. The file names the messages with a 👀,
  so one left by a restart in the middle of a job (or a homeserver that was away) is taken off
  by `tidy`, at the start and before the next job's mark. `[matrix] working_reaction = false`:
  only the job runs. A reaction, not the typing notice: that expires after seconds, needs
  renewing while the job runs, and does not say whose request it is.

## Live messages (`live`)

A message of the bot's that is edited in place as what it shows changes. The bot keeps where
each one is (in its own state and format) and renders what it shows, through `live::Source`;
`Live` queues posts and edits in an outbox (rendered when they go out, so the newest state
goes; in a room one after the other; once, also across a restart), does not send an edit
whose text is what the message shows (a digest in memory), edits notify nobody unless the
view says so, and seeds or aligns the view's buttons.

```rust
struct Cards(House);
impl live::Source for Cards {
    async fn shown(&self) -> Vec<live::Shown> { /* each card: Shown::new(id, room, event).taps() */ }
    async fn render(&self, id: &str, room: &RoomId, purpose: live::Purpose) -> Option<live::View> {
        Some(live::View::new(message).buttons(&["✋", "✅"]))   // .notify(Notify::..) for edits
    }
    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) { /* keep it */ }
}
let live = Live::open("cards", bot.client.clone(), Cards(house), store.join("live-outbox.json")).await?;
supervise("live messages", live.clone().run());   // what had to wait
live.show("card:17", &room).await?;                 // post it, or edit it
live.update("card:17", &room).await?;               // edit it, if it is there
inbound.recover_reactions(move |room| { let live = live.clone(); async move { live.tracked(&room).await } });
```

`live.update_everywhere(id)` says per room what became of the edit (`live::Edited`: out,
waiting, gone, given up), for a bot that does something of its own when a message is gone. A
view's `.edit_key(key)` sends its edit with that transaction ID instead of its row's (a bot
whose edits were keyed by their text keeps its keys, so an edit after a restart is the same
event as before).

A bot that keeps where its messages are itself and says with each change what one is to show
(a countdown, a warning in its database) needs no `Source` of its own:

```rust
let bars = Live::given("countdowns", client);    // in memory, each edit tried once
let edited = bars.edit_to("question", vec![(room_id, event, live::View::new(text))]).await?;
```

`live.show_anew(id, &room, remove_old)` posts a message again instead of editing it (and
redacts the old one once the new one is out, if asked); while a post of it in that room still
waits, that post is the new one (asked twice while the homeserver is away: one post).
`live.reconcile()` (at a start, if
wanted): what each message shows on the server is compared with what it should show, edited
where it differs, and the gone ones are returned; `live.reconcile_where(|shown| ..)` does it
for the ones picked (one request each). What `Live` knows of the buttons under a
message is in memory: after a restart it leaves them as they are until the bot tells it
(`live.know_buttons(..)`, from what `Source::buttons_placed` handed it) or posts anew;
`.reading_buttons_back()` reads them from the server before they are brought in line (on a
`View`, for that view's edits only: a message whose buttons go once it is over). Likewise
the text: `live.know_shown(room, event, &message)` from a bot that keeps what a message shows,
so the same text is no edit after a restart either.

```rust
// a post with the transaction ID of the bot's own outbox row; whether it went out
let out = live.show_as("screen", &room, live::Show::anew(false).keyed(row.send_key())).await?;
```

The bot hears `Source::posted`, `Source::edited` (the edit's event) and
`Source::buttons_placed`, and `Source::showing(.., complete)` once a message shows what it
rendered (`complete`: with all its buttons). `.reposting_refused_edits()` posts a message anew
when the server refuses its edit for good. A source that cannot say yet whether a message may
go out at all (a check against the server got no answer: is that chat still private?) implements
`Source::render_or_wait` and returns `Err(reason)`: the post or edit waits and is tried again,
not dropped. For messages the bot shows again from its own state
after a start, `outbox::memory::MemoryStore` keeps nothing on disk (with `Policy::forget_done`,
nothing of a done row either).

A bot with an outbox of its own shares it with `Live` instead of keeping a second one: its one
`Sender` hands the rows `Live::owns` to `Live` and sends its own, and every round (also the one
a show starts) goes through it; `Live` never sends or gives up a row of the bot's.

```rust
let live = Live::new(client.clone(), Alerts(..), outbox.clone());
live.sent_by(BotSender { live: live.clone(), .. });   // send: Live::owns(row) → live.send(..), after_send likewise
supervise("outbox", live.clone().run());              // the bot's rounds, one at a time with Live's
```

Such a bot may queue a live message's post and its edits itself, in the transaction that
decided them (`outbox::sqlite::enqueue`): `live::post_row(key, id, &room)` under a key of its
own, `live::edit_row(id, &room)` for an edit. They go out as `Live`'s own do; a message posted
so is edited with `edit_row` or `update`, not shown with `show`.

## Messages made from a source (`ledger`)

A bot that makes messages of its own from something else (a translation of a resident's
message, a mirrored Telegram post, an email) keeps, per source, where they are: room, part and
event. `ledger::Ledger` does that over a store, gives each derived message a transaction ID
from the source's key (sent again after a restart: the same event), lets one handling of a
source run at a time, and takes an edit or a deletion of the source to what was made of it:

```rust
// where: a table the bot has (described by its columns), or the sent rows of its outbox
const TRANSLATIONS: ledger::sqlite::Table =
    ledger::sqlite::Table::new("translations", "original_event_id", "room_id", "bot_event_id", "created_at")
        .keep(Duration::from_secs(180 * 24 * 3600));
let ledger = Ledger::new("translate", ledger::sqlite::SqliteStore::on(&db, TRANSLATIONS));
// or: Ledger::new("mirror", ledger::FromOutbox(outbox.clone())), rows from ledger.post(..)/ledger.later(..)

let _hold = ledger.hold(&source).await;                    // nobody else handles this source now
if ledger.entries(&source).await?.is_empty() {
    let event = send::post(&room, &message, &ledger.send_key(&source, "")).await?;
    ledger.record(&source, room.room_id(), "", event).await?;
}
// the source was edited: each derived message edited through live (in order, not to the same
// text); a source in a room picks that room's only, as an edit elsewhere names none of its
let edits = Live::given("translation edits", client.clone());
ledger.edit(&edits, &source, |entry| (entry.room == room_id).then(|| live::View::new(new_message.clone()))).await?;
// the source is gone: what was made of it goes too, and is forgotten
ledger.redact(&client, &source, None, |entry| entry.room == room_id).await?;
// a source whose message was taken away and needs one again (a retry by hand): send_key alone
// would get the redacted one back from the homeserver; send_anew steps over it
let event = ledger.send_anew(&room, &source, "", &message).await?;
```

`ledger::FromOutbox` reads the outbox's sent rows of a source (its group, or keys
`"{source}:…"` as bots keyed them before); `ledger::sqlite::sent_in(conn, source)` does the
same inside a transaction of the bot's. They are kept as long as the outbox keeps sent rows
(`Policy::keep_sent`).

Over the outbox, a source that changes long after it was posted (a mirror) has its messages
edited and taken away by outbox rows of their own: kept on disk, sent once the message is out
(behind it in its room), while the homeserver is away and after a restart, each once:

```rust
let ledger = Ledger::new("mirror", ledger::FromOutbox(outbox.clone()));
// the source's revision 1733000000: each message edited to what the closure says for its part
// and row (room, file, when queued; None: left alone), notifying nobody; the same revision
// again queues nothing
ledger.queue_edits(&source, "1733000000", |part, _row| (part == "text").then(|| message.clone())).await?;
ledger.edits_queued(&source, "1733000000").await?;    // true: nothing to download again
// the source is gone: a message not tried yet is never sent, the others are redacted
ledger.queue_removal(&source, None).await?;
ledger.messages(&source).await?;                      // their rows: sent or still to go
```

An edit or a redaction is not a message of the source (`entries` leaves them out). Edits of
a file message carry the file again (the outbox uploads it, the edit's `m.new_content` points
at it).

## Scheduled posts (feature `schedule`)

`clock::Zone` is a bot's time zone (`timezone` from its config, else `TZ`,
else Europe/Berlin) with one DST rule: a local time in the spring gap runs
at the first valid minute after it, an ambiguous autumn time at the earlier
instant. `schedule` runs daily, weekly and monthly jobs on it:

```rust
use mxbot_common::{clock::Zone, schedule::{self, Delivery, Job, JsonLedger, Outcome, Rule}};

let zone = Zone::or_env(config.timezone)?;   // `timezone: Option<Zone>` in the bot's config
let ledger = JsonLedger::open(store.join("schedule.json")).await?;  // {"report": "2026-W44"}
let job = Job::new("weekly report", zone, Delivery::AtLeastOnce, Duration::from_secs(12 * 3600),
                   move || settings.get().enabled.then(|| Rule::Weekly { day: Weekday::Mon, at: time }))
    .entry("report")
    .wake_on(settings.store().subscribe());          // settings changes apply at once
supervise_ticking("weekly report", job.stall_after(Duration::from_secs(20 * 60)), |alive| {
    schedule::run(job, ledger, alive, move |slot| {
        let bot = bot.clone();
        async move {
            let key = format!("my-bot:report:{}", slot.key());   // job + slot (+ room, added by post)
            let deadline = Instant::now() + Duration::from_secs(600);
            schedule::post(bot.broadcast_rooms(), content, &key, deadline)
                .await
                .outcome(Duration::from_secs(900))           // Done, or RetryIn when a room may still get it
        }
    })
});
```

* A slot stands for its period (`2026-10-30`, `2026-10-30 08:00` with several
  times a day, `2026-W44`, `2026-10`): moving the time after a run does not
  run that period again, and a recorded later period covers earlier ones.
* The runner plans from UTC every round and sleeps at most 15 minutes
  (ticking `alive`). A slot missed while the bot was down runs at the start
  if it is at most the job's catch-up window old.
* `Delivery::AtLeastOnce` records a slot after the work returned `Done` or
  `Skipped`; `RetryIn(d)` tries again after `d` within the window. Sends must
  then use stable transaction IDs (`schedule::post`, or `send::txn_for` with a
  key naming job, slot and room) so a second try returns the first event.
  `Delivery::AtMostOnce` records the slot before the work (games).
* `JsonLedger::open_dated` writes the slot's date instead of its key: the
  shape of calendar-bot's `posted.json`. A bot with a database implements
  `schedule::Ledger` on a table (radar-bot: its `alerts` rows).
* `Runner::round(ledger, now, work)` is one round at a given time, for tests.
* The zone: `Zone::or_env(configured)` for every bot (the config key `timezone`, else `TZ`,
  else Berlin); never `chrono::Local`, nor a default of the bot's own.
* The window of a slot: the catch-up `Duration` of `Job::new`, `until_day_end()` (its
  local day), `within_its_day()` (`Window::ForThatDay`), `until_next()` (`Window::UntilNext`:
  until the next slot of the rule). `wait_while(..)` holds a due slot back while the bot says
  so; `look_again_every(d)` asks a slot that returned `NothingYet` again after `d`.
* `Outcome::NothingYet(d)` is planned waiting, no error (a day without a pickup, a poll that
  has nothing yet): the status file shows the next slot as `next_due`. Only a slot that failed
  and is tried again (`RetryIn`) or waits for the bot stays shown as due, so the monitoring's
  "post missed" alert means a real miss. Something that should be there and is not is `RetryIn`.
* `Runner::poll(ledger, now, work)`: a job fed by a loop of the bot's own (a poll against
  another service): each poll runs what is due.
* `Once::new(name, window)` over a `Book` of the bot's: one-time slots (a game set for
  tonight), each run once within its window and taken off the book before it runs; one missed
  for longer (the bot was down) is dropped.
* `Pending<T>` with `Deliveries` and `Deliver`: one post that must reach several rooms (a
  reminder): progress per room kept in the bot's state, the missing rooms tried again with
  `backoff(attempt)`, given up once `expired` (too late to make sense).
* `Every::new(name, every)` / `Every::run(alive, work)`: work in a fixed beat, no wall clock
  (tidy up, refill a cache), from start to start.
* `drive(rounds, alive)` / `drive_notified`: several jobs in one task (`Rounds`), sleeping
  until the earliest of them; with several runners in one task only one gets `report_to`.
* `SendKey::made(key)`: a key the bot makes at run time (`txn_for("{key}:{room}")`), for a
  bot whose sends were keyed so before.
* What stays in the bot: what a slot does and the state it keeps (its ledger in its own
  format, adapted through `schedule::Ledger` or a `Book`), polls against other services,
  outbox delivery loops and waits inside a game round.

## Other modules

* `format` + `send`: the outbound port, one way to send.

  ```rust
  use mxbot_common::{format::{Message, Notify, Text}, send::{self, SendKey, Occurrence}};

  // the bot's own markup, values shown as they are, mentions explicit
  let text = Text::new()
      .markup("🗑️ **Tomorrow:** ")
      .push(&bin_name)                       // never markup, never a mention
      .line()
      .mention(&user, &name);                // a pill that notifies
  let key = SendKey::new("garbage:reminder", Occurrence::id(&date));   // + room, per room
  let event = send::post(&room, &Message::text(text).notice(), &key).await?;
  send::post(&room, &Message::text("✅ done").edit(&event, Notify::Nobody), &key.part("done")).await?;
  ```

  * `Message`: `text(Text)` (light markup: `**bold**`, `~~strike~~`, `[label](url)`,
    newlines, only in `Text::markup` / `trusted_markup`), `plain`, `html` (made by the bot),
    `markdown` / `markdown_with_breaks` (feature `markdown`; the values escaped in the HTML,
    as they are in the body), `content` (an event the bot built), `file` (an `Attachment`);
    `.notice()`, `.mention(user)`, `.mention_room()`, `.quiet()`, `.notify_only(users)`; `format::literal(value)` for a value put into a markup string (shown as it is), `.reply_to`, `.thread_reply`,
    `.thread_fallback`, `.thread`, `.answer_in_thread(event)` (never a relation child as the
    root), `.edit(target, Notify::…)`, `.field(key, value)`. `m.mentions` is always set:
    nobody is notified who is not named explicitly.
  * `SendKey`: `new(job, occurrence)` gives `txn_for("{job}:{occurrence}:{room}")` in each
    room; an occurrence is a counter, an event, a person or `Occurrence::id(..)`, never a
    string of text; `fresh()` for a one-off answer, `stored(txn)` for an ID the bot keeps,
    `part(..)` for what belongs to a send (its buttons, its edit).
  * One retry layer, the SDK's: the same request (one transaction ID) at most `Retry`'s
    attempts (default 9: about 92 s of waits), inside a deadline (default 2 minutes; `Retry::until(instant)` for
    scheduled posts), and once more after accepting a changed identity
    (`trust = "cross_signed"`). `classify_error` counts a passed deadline as transient.
  * Operations, each with the event ID: `send::post`, `reaction::react` / `unreact` /
    `buttons`, `send::redact`, `pins::apply(Pins::new().pin(..).unpin(..).unpin_own())` (from
    the server's list, people's pins kept), `send::tell_admins`, `Bot::broadcast_message`,
    `schedule::post_message`.
  * `send::thread_root(&event)`: the thread a received message is in (or would start).
  * `send::target(&room, &event)`: a message the bot answers later, as the server has it now:
    `Target::There { thread }` (where an answer in its thread goes), `Gone` (redacted or
    unknown), `Unsure` (ask again later).
  * For tests that compare with what the earlier API sent (feature `testing`):
    `format::mentionify`, `format::mentionify_with_names`, `send::in_thread`.
  * Text that goes into HTML: `format::html_escape` (a message), `format::html_escape_page`
    (a bot's web page: control characters become spaces as well).
  * A `formatted_body` a bot reads: ask `format::html_nests_too_deep(html)` before it goes to
    an HTML parser, and read the plain body instead. A body nested ten thousand deep fits into
    an event, and the parser's tree (dropped level by level) or a reader that recurses
    overflows the stack with it.
* `media`: files and images for a room, encrypted in an encrypted room
  (never `client.media().upload` and a plain `url` there). An `Attachment`
  (file name, MIME type, bytes; `caption`, an image's `dimensions`) uploads
  itself on `upload(&room)`: asks the room's encryption state (an error, not
  a plain upload, when it cannot), encrypts if needed, retries transient
  failures as sends do, and keeps one source per kind for further rooms.
  `content(source)` is `m.image` for `image/*`, `m.file` otherwise (with
  `playable()`, `m.audio` / `m.video` for audio and video), with `info`; the
  caption is the body and the file name `filename` (MSC2530).
  `Message::file(Arc<Attachment>)` sends one with `send::post`. A bot that builds
  its own event takes `media::upload(&room, &mime, bytes)` and puts the
  `MediaSource` into `ImageMessageEventContent::new` / `FileMessageEventContent::new`.

  ```rust
  let map = media::Attachment::new("map.png", mime::IMAGE_PNG, png)
      .caption("🗺️ Guess 2/5")
      .dimensions(w, h);
  send::post(&room, &Message::file(Arc::new(map)), &key).await?;
  ```

  Not the SDK's `Room::send_attachment`: it uploads again on every retry,
  always sends audio and video as `m.audio` / `m.video`, keeps the source to itself
  and fetches the replied-to event for a relation. No thumbnails (no bot
  sends any).
* `private`: encrypted 1:1 chats the bot creates (`create_private_dm`,
  `PREFERRED_ROOM_VERSIONS`; bots open them through the register below), fresh checks asked
  of the server (`is_private_dm`, `is_joined_now`: the
  register's and the verdict's own, no bot calls them), and `membership_now(room, user)`
  (`Joined`, `NotJoined`, `Unknown`): the way to ask "is X in that room now" when something
  follows from the answer (`Unknown` is no "no").
  One definition of a private chat (`judge_state`: the bot and the user joined,
  nobody else joined, invited or knocking, the join rule `invite`, encrypted)
  and one verdict a bot holds on it (`bot.privacy()`, a `Verdicts`, shared with
  the admin console): asked of the server once, then held while the room's
  state as the sync brings it says nothing against it, for at most
  `CONFIRMED_FOR`. A third person joining, invited or knocking, a new join rule
  or the user leaving counts from the sync that brings it on. `Privacy` tells
  "not private" (`NotPrivate(Why)`) from "could not ask" (`Unknown`: ask again,
  `ASK_AGAIN`; never leave or answer elsewhere for it).

  The register of a bot's private chats (`Chats`, over the bot's own `Book`:
  whose chat is which room and whether they joined it, kept where the bot keeps
  it): `find` (the kept chat, with `finding_direct_chats` also their `m.direct`
  chats, each only if private now), `open` (theirs if private, else invite them
  again to the kept one, else `create` a new one; nothing while the server
  cannot say: `Opened::Unsure`), `adopt` (a chat they opened, kept as theirs if
  private), `joined` (a member event: `Joined::Greet` when they joined their
  chat, it is private and the book says greet). A bot that keeps no chats
  takes `NoBook` with `finding_direct_chats`: their private direct chat, else
  one the bot opened that waits for them to join (`Opened::Waiting`: private
  once they do; no second chat beside it), else a new one. Who may write to the bot stays the bot's decision, before it asks
  the register; what it says, too.

  ```rust
  match bot.privacy().of(&room, &user).await {
      Privacy::Private => answer_there(&room).await,
      Privacy::NotPrivate(_) => {}                                  // say nothing there
      Privacy::Unknown => return Outcome::RetryIn(private::ASK_AGAIN),
  }
  ```
  For what only members may do, and only in their private chat (link-bot's links without a
  login): `bot.standing(&room, &user)`, asked at each message. `Standing::Member` is the bot's own
  direct chat with them (its `m.direct`: a group of two is none), private as above, and they are in
  one of `[security] dm_rooms` now (a space counts as a room; one the bot is not in vouches for
  nobody). `Stranger`: private, not a member. `NotPrivate`, and `Unknown` (`ASK_AGAIN`), as above.
  Admins are no exception. `bot.is_member(&user)` is the membership alone.
* `persist`: a bot's JSON state and the one atomic write (temporary file, fsync, rename)
  every file goes through (`write_blocking`; the outbox's JSON store, `JsonLedger`,
  settings, the status file and the heartbeat too).

  ```rust
  // path and format as the bot always had them; a damaged file stops the start (`Fail`) or is
  // put aside as `<name>.corrupt-<unix>` and the bot starts empty (`Quarantine`)
  let state: JsonFile<State> = JsonFile::open(store.join("state.json"), IfDamaged::Quarantine).await?;
  let next = state.read(|s| s.next_id);
  state.change(|s| s.next_id += 1).await.map_err(NotSaved::into_error)?;  // saved under the lock
  ```

  `f` in `change` does not wait (no network inside); what may have changed meanwhile is
  checked again inside it. A failed save keeps the change in memory and says so
  (`NotSaved::logged`). cleaning-bot and plenum-bot keep their own state types and write
  them with `save_json_atomic` (their state is not rewritten). What stays in the bot: its
  state types and what they mean.
* `clock` / `schedule` (feature `schedule`): see above.
* `status`: the status file monitoring reads (`$MXBOT_STATUS_FILE`, every 30 s): tasks,
  queues, `gauge(name).set(f64)` and labelled gauges, a number per set of label values.

  ```rust
  let by_state = status::labelled_gauge("components", ["state"]);
  by_state.set(["current"], 80.0);
  // set anew each round: a component that is gone loses its series
  let per_component = status::labelled_gauge("component", ["stack", "component", "level"]);
  per_component.replace(rows.iter().map(|r| ([r.stack.as_str(), r.key.as_str(), r.level], 1.0)));
  ```

  Exported as `mxbot_labelled_gauge{bot, name, <labels>}`. Label names `[a-z_][a-z0-9_]*`,
  not `bot`, `name`, `job`, `instance`, `le`, `quantile` or `__…`, at most 8; values cut to
  128 characters; at most 64 gauges and 512 series per bot. A gauge over a limit is left out
  whole and counted; no digests, URLs or free text as label values (docs/ARCHITECTURE.md).
* `retry`: `Backoff` with optional jitter.
* `session`: build a client for secondary accounts.
* `calendar` (feature `calendar`): `ics` (parsing, recurrence), `caldav`
  (reading ICS URLs and CalDAV collections; a source's password may come from
  the environment with `password_env` and `Source::resolve_password_env`) and
  `nextcloud`: a Nextcloud account's own calendars, made with a display name
  (`ensure_calendar`), listed and deleted, shared (`share`, `unshare`,
  `shares`, `plan_shares`), and single events written by UID (`put_event`
  with `Precondition::Create` / `Match(etag)` / `Overwrite`, `delete_event`,
  where a missing event is no error) and listed with their ETags
  (`list_events`, one PROPFIND without event data).
* `directory` (feature `directory`): the client of the house directory's
  contract (house-infra `docs/DIRECTORY-CONTRACT.md`): `Directory::snapshot`
  (`GET /v1/snapshot`, the consumer rules applied once in `directory::parse`:
  known schema, complete, younger than `stale_after_minutes`, people in it; no
  redirects) and `Directory::set_matrix` (`PUT /v1/people/{id}/matrix`, the
  link write, plenum-bot only). Config `[directory]`: `url`, `token_env`
  (default `DIRECTORY_TOKEN`), `refresh_minutes`, `stale_after_minutes`.
* `frontends` (feature `frontends`): a link to a social platform as the same content on a
  privacy frontend the operator runs (link-bot, radar-bot). Pure: `recognise(&url)` says what
  the link points at (the platform's own hosts compared whole, every identifier checked, nothing
  copied unread), `Instance::new(platform, frontend, url)` is a checked
  `[links.services.<platform>]`, and `instance.address(&content)` the address there, `None` where
  the frontend has no route for it.

  ```rust
  let instance = Instance::new(Platform::Reddit, Frontend::Redlib, "https://reddit.example.org")?;
  let shown = frontends::recognise(&url).and_then(|content| instance.address(&content));
  ```
* `share` (feature `share`): share links, a bot's link to a site behind the operator's login
  that opens it for a short session, made at the operator's share gate (`POST /v1/shares`,
  `DELETE /v1/shares/<id>`). Only in a message all of whose rooms are named in
  `[links.share] rooms` and closed right now (`private::closed_room`: no public join rule,
  encrypted, no world-readable history); whatever fails, the message shows the plain address.
  The shares are registered in the bot's database (`share::SCHEMA`, one more migration) under
  the bot's key of the message before it is sent: IDs and end times, never a link or the token.
  A share stays while a message that may have arrived shows it, and ends with the message.

  ```toml
  [links.share]
  url = "http://share-gate:8080"
  token = "…"
  rooms = ["!room:example.org"]
  ```

  ```rust
  let shares = Shares::new(config.as_ref().map(ShareConfig::checked).transpose()?, &db);
  shares.keep_sweeping();                    // ends later what the gate was away for

  // the same `key` for each try and edit, another `version` for another content
  let shown = shares.addresses(&rooms, &key, &version, &plain).await;
  let event = send::post(&room, &message_with(&shown), &send_key).await?;
  shares.shown_at(&key, room.room_id(), &event).await?;
  shares.replaced(&key, &version).await?;    // after an edit went out
  shares.end(&key).await?;                   // the message was taken away
  shares.deleted(room_id, &event).await?;    // somebody deleted an event
  ```

  A link somebody asked for, to pass on: `shares.pages(&key, &version, &addresses)`. Each opens
  one page and what it loads, whatever `rooms` says (who may ask is the bot's to decide first,
  with `bot.standing`). `Pages.links` has `None` where there is no such link, never the plain address
  and never a share of the whole site; `Pages.ends` is when the first of them runs out.

  Tests: `testing::ShareGate` is a gate, `Homeserver::room_state` with
  `testing::closed_state()` a room that may have share links, `Homeserver::members` a room whose
  members the test sets.

## Websites behind the house login (feature `web`)

For a bot's website behind the house's reverse proxy with forward auth
(cleaning-bot, schnaeppchenjaeger-bot). Framework-free: it reads an
`http::HeaderMap` (axum's is the same type).

```rust
use mxbot_common::{config::AllowList, web::{self, Access, ForwardAuth, ProxySecret, Visitor}};

// At the start: no secret, or a short one (< 32 bytes), stops the bot.
let secret = ProxySecret::from_env("DEALS_PROXY_SECRET", "x-deals-proxy-secret")?;
let access = Access {
    allowed_groups: AllowList::Only(["residents".to_owned()].into()), // [] = nobody
    admin_groups: vec!["it-admins".into()], // always in; `admin_group` set
    guests: false,                          // no login: a guest instead of 401
};
let auth = ForwardAuth::new(secret, access, "example.org")?; // allowed_groups unset: refused

// Per request:
match auth.identify(&headers) {
    Ok(Visitor::Person(p)) => { /* p.uid, p.login, p.name, p.email, p.groups, p.house_account */ }
    Ok(Visitor::Guest) => { /* only with `guests` */ }
    Err(refusal) => { /* Proxy: 403, NoLogin: 401, NotAllowed: 403, in the page's language */ }
}
let lang = web::lang::pick(&headers, query.as_deref(), web::lang::Lang::De);
```

* The secret is compared in constant time (`subtle`; `web::secret_eq` for
  other bearer checks); only the website's own header counts.
* Groups fail closed like `AllowList`: `[]` lets nobody with a login in,
  `"all"` everybody; a guest is not group-checked.
* The edge contract's headers: `X-House-Uid` and `X-House-User` (both
  required, each once, no control characters, 128 bytes at most),
  `X-House-Groups` (comma separated), `X-House-Name` and `X-House-Email`
  (optional). Matrix IDs are not in them: a website reads a person's other
  accounts from the directory's snapshot by `p.uid`.
* `house_account(login, server)`: `@<login>:<server>`, lowercased, for a
  plain localpart (a–z, 0–9, `._=-/`, up to 64), else `None`. The deals
  website keeps its `@web-<hash>` stand-in for other logins.
* `web::lang`: `Lang` (de, en, uk), `pick` (`?lang=`, the `house_lang`
  cookie, Accept-Language by weight then order, else the website's default),
  and `text` / `fill` over a website's own `(key, de, en, uk)` table.

## SQLite stores (`sqlite`; the feature `sqlite` adds the outbox's SQLite store)

A bot's own database (email-bot, geoguessr-bot, kummerkasten-bot, quiz-bot, radar-bot,
schnaeppchenjaeger-bot, translate-bot; no bot opens or migrates one itself): one
connection behind a mutex, used from `spawn_blocking`, and numbered
migrations applied once each, in order, every one in its own transaction.

```rust
use mxbot_common::sqlite::{Db, Options};

/// Never edit one that has shipped: add the next.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/001_initial.sql")),
    (2, include_str!("../migrations/002_more.sql")),
];

let db = Db::open(&store.join("bot.sqlite"), MIGRATIONS, Options { secure_delete: true }).await?;
let n: i64 = db.run(|c| Ok(c.query_row("SELECT count(*) FROM things", [], |r| r.get(0))?)).await?;
```

* Every database: WAL, foreign keys on, `synchronous = NORMAL`, a busy
  timeout of 5 s; `secure_delete` per bot (an extra measure, not erasure:
  the WAL, the filesystem and backups may still hold old data).
* Applied migrations are rows of `schema_migrations (version, applied_at)`
  (`applied_at` in UTC, `2026-10-30T12:00:00Z`). A failing migration rolls
  back and stops the start; the database stays at the version before.
* A database with a migration newer than the image knows is refused ("The
  database is from a newer version of the bot (migration 7, this one knows up
  to 6) …"): an older image would write what the schema no longer takes.
  Run the newer image again, or restore a backup from before it.
* `sqlite::migrate`, `configure`, `open_connection` and `memory_connection`
  are the same steps without the runtime, for tests; `Db::with` runs on the
  connection synchronously.
* It is the SQLite the SDK's store already links (rusqlite 0.40, re-exported
  as `sqlite::rusqlite`); a bot that compiles SQLite in keeps rusqlite's
  `bundled` in its own `Cargo.toml`.

## Outbox (`outbox`)

Messages that must reach a room across a restart or a homeserver that is away: one row
per logical send under a dedup key, sent through the port with the transaction ID chosen
when it was queued (a send a stop interrupted goes again and is posted once).

```rust
use mxbot_common::outbox::{json::JsonStore, Outbox, Outgoing};

let outbox = Outbox::new("heating posts", JsonStore::open(store.join("outbox.json"))?)
    .with_files(store.join("outbox-files"));           // only for messages with a file
outbox.reconcile().await?;                              // once, after the first sync
outbox.enqueue(Outgoing::new(key, &room_id, &message).meta(json!({ "text": text }))).await?;
let round = outbox.deliver(&bot.client).await?;          // round.sent / failed / waiting
```

A bot with its own table (keyed by the row's `dedup_key`) queues `Outgoing::later(key, &room)`
in the transaction of its decision and sends with `outbox.deliver_with(&client, &sender)`:
its `Sender` renders the row from that table when it goes out and sends it with
`row.send_key()` (`Sent::Event`), says it went out without one event to keep
(`Sent::Delivered`: an edit, a few messages), or answers `Sent::NotNeeded`.

```rust
sqlite::enqueue(&tx, &Outgoing::later(&key, &room_id).group("notice:7").follow_up())?;
match sqlite::replace(&tx, &Outgoing::later(&key, &room_id))? {   // a correction
    Change::Made => { /* change what it is rendered from, in the same transaction */ }
    Change::TooLate(row) => { /* being sent, tried or sent: edit row.event_id later */ }
    Change::NoRow => {}
}
let round = outbox.deliver_with(&bot.client, &sender).await?;   // sender.after_send: the buttons
if outbox.group_done("notice:7").await? { outbox.remove_group("notice:7").await?; }
```

* States `pending` → `sending` → `sent` / `failed` / `cancelled`. Per room in queue order; a row that
  fails for now (5xx, timeout, no network) waits with a doubling pause (30 s up to 1 h),
  and the rows behind it in that room with it. A refusal that stays (403, the bot left or
  was kicked) fails the row once (`Round::failed`), the next one goes. A room not joined
  yet or upgraded holds its rows without counting a try. `Policy`: attempts (12),
  `max_age`, how long sent and failed rows are kept.
* A row never tried can be replaced (`replace`) or cancelled (`cancel`, state `cancelled`,
  not a failure); being sent, tried once (it may be in the room) or done, the answer is
  `Change::TooLate` with the row. A `Sender` answering `Sent::NotNeeded` cancels it too
  (`Round::cancelled`).
* Groups (`Outgoing::group`): `group_done`, then `remove_group` drops its rows at once.
* `Policy::forget_done`: a row that is done is removed at the end of the round (a follow-up
  still to do keeps it), for a bot that keeps nothing of what it sent where.
* A redaction (`Outgoing::redaction(key, &room, &event, reason)`) stands alone: it does not
  wait for its room's rows nor they for it; it is tried again after any failure, a refusal
  too, as long as the policy lets it, and is cancelled when the server says the event is not
  there.
* A row about another row of its room (`Outgoing::edit_of(key, &room, of_key, &message,
  notify)`, `Outgoing::redaction_of(key, &room, of_key, reason)`): aimed at that row's event
  when it goes out (at once when queued after it went out, so the row on disk is whole). An
  edit goes in the room's order, behind that row; a redaction waits for that row's event
  without counting a try. Not needed (cancelled) when that row never went out. The JSON and
  memory stores keep them; the SQLite store refuses them (no column yet).
* Stores: `json::JsonStore` (a file), `sqlite::SqliteStore` (a table of the bot's database),
  `memory::MemoryStore` (nothing on disk; lost with a restart).
* A follow-up (`Outgoing::follow_up`): `Sender::after_send` right after the send, before the
  next row of the room; returning `true` acknowledges it (`ack`). The row keeps its `meta`
  until then; a step a stop cut off is done by the first round after the restart.
* The status file shows the queue (`pending`, `oldest_age_s`).
* On disk: a row's content (the message text, in clear) only until it is sent; sent rows
  keep key, room, event ID and times for 7 days (dedup), at most 1000; failed rows keep
  their content 7 days. A file's bytes wait in the files directory until no open row needs
  them.
* `json::JsonStore` (one file, rewritten atomically on every change) for the small bots;
  `sqlite::SqliteStore` (feature `sqlite`) on the bot's database, its table `SCHEMA` added
  as the bot's next migration, `sqlite::enqueue(&tx, …)` inside the caller's transaction,
  then `outbox.wake()`.

## Developing against a local checkout

Cargo resolves the git dependency from GitHub. To build a bot against local
changes, temporarily add to its `Cargo.toml` (do not commit):

```toml
[patch."https://github.com/PolynomialDivision/mxbot-common"]
mxbot-common = { path = "../mxbot-common" }
```

After pushing a new `mxbot-common` commit, run `cargo update -p mxbot-common`
in each bot so its `Cargo.lock` (used by `--locked` Docker builds) picks it up.
