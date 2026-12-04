# mxbot-common: architecture and migration plan

Status: plan of 2026-10-30, from five read-only analyses of mxbot-common and the 14 deployed
bots (identity, scheduling, messaging, commands and i18n, observability and release); carried
out 2026-10-30/31 (uncommitted at the time of writing), reviewed independently and the
review's findings fixed. "Result" sums it up; the work packages and notes below have the
detail.

## Result (2026-10-31)

### What mxbot-common is now

One library, no runtime: each bot is still its own process, account, store and container.
New modules (features in brackets; everything else is always built):

| Module | For | Replaces |
|---|---|---|
| `supervise` | background loops: an ending/failing/panicking loop ends the bot (Docker restarts it); `Alive::tick` for hangs, `ok`/`failed` for loops that fail every round | plain `tokio::spawn`, email's `spawn_task` |
| `heartbeat` (extended) | withheld while a loop is unhealthy; `<file>.reason` names it, the house-infra healthcheck prints it | sync-only liveness |
| `events` (removed 2026-11-29: `Bot::start` makes an empty store's first sync, `dispatch`) | `is_replayed`: history from the first sync of an empty store is not a command | old commands run again after a store restore |
| `send` (extended) | `txn_for(key)` stable transaction IDs, `send_until(deadline)` (since 2026-12 only `Retry::until`) | ten-plus ad-hoc transaction-ID formats, 4 attempts and lost |
| `media` | files/images encrypted in encrypted rooms, uploads retried, re-checked before the send | plaintext uploads in email, geoguessr, quiz |
| `persist` (extended) | unique temp file, flush + fsync, `load_json_or_quarantine` (removed 2026-12: `JsonFile` with `IfDamaged::Quarantine`) | a race and silent truncation |
| `config` (extended) | unknown keys named (warning; refused with `MXBOT_STRICT_CONFIG`) | silent typos |
| `retry` (extended) | `Backoff::delay_for(attempt)` (removed 2026-12, no user) | hand-rolled formulas |
| `clock` [schedule] | one zone (config, `$TZ`, Berlin) and one DST rule | naive local sleeps in calendar and radar |
| `schedule` [schedule] | rules, per-period slots, a ledger (reads the old files), a runner (at-most-once / at-least-once explicit), `post` with stable IDs | seven scheduler designs |
| `web` [web] | forward-auth identity (secret ≥ 32 bytes, constant-time, fail-closed groups, one login rule), website language pick and text tables | three drifted copies |
| `sqlite` [sqlite] | numbered migrations, newer schema refused, pragmas, async bridge | two identical `db.rs` |
| `command`, `reply`, `reaction` | spec table → parse + help, status emoji (removed 2026-12, no user; `NOT_ADMIN` and `plain_and_html` stay), one emoji key, reaction buttons | 11 parsers, 8 normalisers, 7 button helpers (where migrated) |

### Bots migrated

| Bot | Uses now |
|---|---|
| calendar-bot | `schedule`, `clock`, `supervise` |
| radar-bot | `schedule`, `clock`, `supervise`, stable alert keys (`alert_post_keys`) |
| cleaning-bot | `web`, `reaction`, `supervise` |
| schnaeppchenjaeger-bot | `web`, `sqlite`, `reaction`, `supervise` |
| kummerkasten-bot | `sqlite`, `reaction`, `supervise` |
| garbage-bot | `command`, `reply`, `reaction`, `supervise` |
| health-bot | `command`, `supervise` |
| email-bot | `media`, `supervise` with `ok`/`failed`, mail seen only after posting |
| geoguessr-bot, quiz-bot | `media`, `supervise` |
| heating, plenum, telegram-mirror, translate | `supervise` (and every core fix by `cargo update`) |

Every bot gets the core fixes (`persist`, `events`, console-only trust commands, config
warnings) by `cargo update -p mxbot-common`.

### Duplicates removed

About 360 lines of forward-auth and website i18n (cleaning, deals), about 150 of SQLite
plumbing (kummerkasten, deals), garbage's parser/help/normaliser/seed block (about 45 lines),
four reaction normalisers, email's `spawn_task`, kummerkasten's per-tick task, the radar and
calendar sleep-until-next-run loops. Where a migration added lines (health's `Sub` enum, the
pinning tests), it bought one table for parse and help that cannot drift.

### Problems fixed

- Lost posts in a homeserver outage, and posts recorded as done after failing (calendar,
  radar weather and digest); DST an hour off in March and October (calendar, radar, with a
  second October digest); the `posted.json` race between two loops.
- Mail lost by email-bot (seen before posting, M_TOO_LARGE dropped); plaintext media in
  encrypted rooms (email, geoguessr, quiz); the Mapillary token in geoguessr's logs; unescaped
  HTML in translate's formatted body.
- Old commands (admin commands too) run again after a store restore; `!reset-trust` /
  `!verify-device` accepted in any room on the sender ID alone.
- Website auth: a hand-rolled compare, empty `allowed_groups` = everyone, a Unicode lookalike
  login mapping to another account; deals without a newer-schema guard.
- A recurring weather warning swallowed by an old transaction ID (radar); background loops
  dying silently; loops failing every round looking healthy.
- Release: tests, clippy and advisories gated nothing; locks committed untested; mxbot-common
  pushed unchecked; images built from unchecked trees.
- The house guide's wrong help commands for plenum and kummerkasten (house-infra).

### Tests (2026-10-31, against the local mxbot-common)

mxbot-common 172 (all features; clippy clean with all features and each alone; fmt clean).
Bots: calendar 33, cleaning 336, email 61, garbage 82, geoguessr 137, health 31, heating 20,
kummerkasten 170, plenum 92, quiz 106, radar 79, schnaeppchenjaeger 261, telegram-mirror 15,
translate 99: 1,522 tests, 0 failures, clippy -D warnings and fmt clean in all. Every bot's
tests from before pass unchanged (where an expectation changed, it is a named fix). house-infra:
update-bots tests 33, validate 0 errors, yamllint; shellcheck on the four scripts.
Not tested: against a real homeserver (MTX-11: stop tuwunel for a minute at a post time and
expect exactly one post), and the SQLite migration against the production databases (tested
against databases the old code built).

### Rollout (owner)

1. Commit mxbot-common, push it. 2. In every bot `cargo update -p mxbot-common`, then
`./check-bots.sh` (all must pass), commit, `./push-bots.sh` (health and heating have no
remote). 3. house-infra: commit (`docs`, `matrix.yml` help commands, the healthcheck in
`stacks/matrix-bots/compose.yaml.j2`, `update_bots.py`), then `make update-bots`.
On the first start: radar records the latest digest slot as done (no repeat), creates the
`alert_post_keys` table; calendar reads `posted.json` as before; kummerkasten and deals open
their databases unchanged. A rollback reads the same files (radar ignores the new table).

### Easy next steps

A new bot: `Bot::builder`, `supervise`/`supervise_ticking`, `schedule::Job` for posts, a
`command` table for its commands, `web` for a website, `sqlite` for a store: the plumbing is
in the library. (The schedulers and private chats named here as next steps moved in
2026-12; see "Tracked messages, private chats, schedules and state" below.) Still open:
`command` tables for calendar, radar and translate, a `[security] room_admin_commands`
setting on `parse_as`, metrics from `supervise`/`send` once the network question is decided.

## The inbound pipeline (`dispatch`)

How every bot receives. No bot calls `add_event_handler`; the library keeps three of its own
(invitations, verification to-device and in rooms), which are no bot events.

**Start.** `Bot::inbound()` gives an `InboundBuilder`; `.start().await` (before
`bot.initial_sync()`) gives the running `Inbound`, which reads every sync response through
`Client::subscribe_to_all_room_updates`, whoever drives the sync. The sync loop only hands
over; it waits for no handler. A store's first sync runs inside `Bot::start`, before any
handler exists, so no handler of any kind sees an empty store's history.
`Bot::started_inbound()` gives handlers the running pipeline. `Inbound::caught_up()` (and
`wait_caught_up`) is true once a sync response after the start and what it and the start's
reading back brought are handled: a scheduled "nobody has done it yet" waits for it.

**Handlers**, one per kind, returning `()` or `Outcome`: `on_message(Event, Said)`,
`on_command(Event, Command)` (text the table of `.commands(..)` knows: `Call::Run`, `Refused`,
`Unknown`), `on_edit` (the new text from `m.new_content`), `on_reaction`, `on_redaction` (the
target in both room-version shapes), `on_member` (`joined()`, `gone()`), `on_own` (the bot's
own events, which no other handler sees), `on_undecryptable` (a notice; the event itself comes
to its handler once readable). `Event` carries room, ID, sender, time, encryption, `origin`
(`Live`, `LateDecrypted`, `Recovered`, `Resumed`, `Retry`, `Requested`) and `console`.
**Commands** (`command::Commands`, the table of `.commands(..)`): one per message, from its
first word, unless the table reads `.each_line()` (every line that starts with `!`) or
`.continued_lines()` (each line that starts with the family word begins the next command, the
lines between continue it). `Command` carries the first (`call`, and `text` as written) and the
others in `more` (`all()` gives each). A table may have `.family_aliases(..)`, compare
`.unicode_case()` (an alias with an umlaut in any case) and, flat, take `.unknown_heads()` (a
`!` word it does not know comes as `Unknown`). Commands without `!` (a bot's private chat) are
the bot's to read, with the same table: `parse_unprefixed_as` (a family's verb alone; a
`Spec::prefixed` only with `!`).
`dispatch::read_message(content)` reads a message a bot fetched itself (`Room::event`,
`Room::relations`) the same way: reply fallback removed, reply target, thread root, an edit's
new content.

**Guards, once, in this order:** the room is joined; the bot's own events only to `on_own`;
the admin console answers its commands, and an admin's unknown `!` command in their chat (and
what `is_console` / `is_console_reaction` let through there) comes with `console = true` past
the room check (`.console(false)` turns that off; `.console_commands_only()` lets only the
admin's `!` text past it, for a bot that takes nothing else from that chat: their other
messages, edits and reactions there count only where the rooms let them, as anyone's); age: `max_age(kind, d)`, `max_age_of(name,
d)` for one command of the table, not for `Requested`, nor for `Recovered` of a kind named in
`recovered_at_any_age`; encryption: `require_encryption()` drops a message, command or edit in
the clear where the store knows the room as encrypted, `require_encryption_in(rooms)` drops it
in those rooms whatever the store knows; reactions and redactions count either way (clients
send them in the clear); rooms: `Rooms::All`, `only`, `check`, `check_kind`, `check_command`
(asked per event, with its kind and the command read).

**Lanes:** `Lanes::PerRoom` (the default), `Lanes::One`, `Lanes::by(key)`. One event after
another within a lane, lanes side by side. A lane holds 1000 events, then the reader waits; if
that puts it behind the SDK's broadcast (32 responses), it fills in every room as after a gap
(only what the bot recovers comes back). A lane ends after 60 s without an event. A panicking
handler is counted (`inbound_panics`) and the lane goes on. `Outcome::RetryIn(d)`: the same
event again after `d`, on time and across a restart, `retries(n)` times in all (default 3).

**Ledger** `inbound.sqlite3` in the store directory: event ID, room, sent and seen time,
state, tries, due time, key session; no content. Every event is handed over once, whichever
way it comes again.

| State | Kept until |
|---|---|
| `queued` | its handler is done; one a stop or crash cut off is fetched again at the next start (`Resumed`), at most 3 times |
| `retry` | it is due |
| `undecrypted` | its key comes (`LateDecrypted`) or the late-decryption window ends (`late_decryption_window`, default 1 h): then `expired` |
| `done`, `expired` | 30 days after it was seen (`keep_handled`), deleted at the next tidy (every 5 minutes) |

`keep_ids_only()` blanks room, times and session as soon as a row is finished
(`secure_delete` on). `handled_before(ids)` and `handled_before_at((id, seen))` take a bot's
own earlier register over as done. `inbound_meta.created_at` is the ledger's first start: a
recovery hands over nothing sent before it, nor older than `keep_handled`.

**Late decryption:** an event without its room key waits in the ledger. A task on
`Encryption::room_keys_received_stream()` fetches the events of a session when its key comes
(`Room::event` decrypts) and hands them on; every 5 minutes the sweep tries all waiting ones
(a key from a backup, a notice missed).

**Catching up**, chosen per bot:

- `recover_messages(window)`: after a sync with `limited`, `/messages` backwards from
  `prev_batch` until the window, a known event or 20 pages of 50, handed over oldest first,
  before the newer events (`Recovered`).
- `catch_up(window)`: the same, and messages, edits and undecryptable events that first reach
  the bot more than `window` after they were sent are left alone.
- `recover_reactions(|room| async { tracked })`: `/relations` (`m.reaction`) of the tracked
  messages, at start and after each gap.
- A page the server fails for ends the reading back; what came before it is handed over.
- `Inbound::hand_over_again(room, id)`: one event once more, on request (`Requested`).

**Stop:** `Bot::run` stops syncing at SIGTERM and works off the lanes for up to `STOP_GRACE`
(8 s, `Inbound::drain`); what is left stays `queued` for the next start.

**Health:** `health` is one verdict (the session not given up, a sync within 120 s, no
background loop unhealthy) for the status file (`health`, `"healthcheck": true`, queue
`inbound`, gauges `inbound_panics` and `inbound_undecrypted`), the heartbeat (written by the
status writer every 30 s while healthy) and `<bot> --healthcheck`: `health::check_if_asked()`
first in `main` answers from the status file (exit 0 or 1, the reason on stdout; a status file
older than 120 s counts as frozen), without one from the heartbeat.

**Tests** (feature `testing`, against `MatrixMockServer`): `deliver` and `deliver_after_gap`
(a sync response, then wait until the handlers are through), `sync_timeline`, `events`,
`Homeserver::{join, admin_dm, accept_sends, serves_what_it_made, serves_reactions_it_made, keeps_pins, away, sent, settle}`,
`Inbound::{settled, backlog, abort}`, `InboundBuilder::clock`.

## Tracked messages, private chats, schedules and state (2026-12-01)

What several bots did each in their own way now has one building block each. The rule: a bot
does not keep a variant of its own because moving is work or a risk; a block that cannot do
what a bot needs learns it. What a bot keeps is its business logic and its state in its own
format: the blocks read and write that state through a small trait of the bot (`Source`,
`Book`, `schedule::Ledger`, `private::Book`, a ledger store over the bot's table), so nothing
on disk changed form when the bots moved.

| Block | What it is for | What stays in the bot |
|---|---|---|
| `live` | A message of the bot's edited in place (a card, a reminder, a plan, a screen, a countdown): posts and edits through the outbox (once, in order per room, across a restart and a homeserver that is away), no edit to the text the message shows, quiet edits, buttons seeded or aligned, `reconcile` at a start. `Live::given` for bots that say with each change what a message shows; `Live::sent_by` when the bot's own outbox carries the rows too; `post_row`/`edit_row` for a post decided in the bot's own transaction. `reading_buttons_back` (on `Live`, or on one `View` for its edits only) reads the buttons under a message from the server before they are brought in line, so a button the bot no longer knows of after a restart, or one an earlier image placed, goes too. | Where its messages are (event IDs in its own state), what they show (`Source::render`), which taps count (`Shown::taps`), and when to post anew instead of editing. |
| `reaction` | Buttons: `seed` (once per key, also after a restart), `align`, `consume` (take a tap away, once), `collect` (the reactions a message has on the server: every page, decrypted, tried again; whole or an error). `mark`: the bot's one reaction on someone's message as a state (the old one taken back first; none on a message taken away; the same after a restart); `mark_among` takes back only the bot's reactions with the keys it names, its others stay. `send::target` says whether a message the bot answers later is still there and in which thread an answer goes (`There { thread }`, `Gone`, `Unsure`). | What a key means, who may tap, what a tap does; which state a message is in. |
| `ledger` | Messages made from a source (a translation, a mirrored post, an email): source → the bot's events per room, a transaction ID from the source's key, one handling of a source at a time, edits and deletions of the source taken to what was made of it, `send_anew` once a derived message was taken away. Stores: a table the bot has (`ledger::sqlite::Table`) or the sent rows of its outbox (`FromOutbox`). Over the outbox also edits and deletions as rows of their own (`queue_edits`, `queue_removal`, built on the outbox's `Outgoing::edit_of` and `Outgoing::redaction_of`: on disk, behind the message in its room, aimed at its event when they go out; the SQLite outbox store refuses such rows, it has no column for them). Which way: an edit that has to outlive a homeserver outage and a restart goes as such a row; `live` stays for messages whose view the bot can render again at any time. | What is made of a source and when; email-bot's thread structure (`thread_map`) and its route back (`message_routes`). |
| `working` | 👀 on someone's message while a long job for it runs (`Working::on(room, event, job)`): shown after 2 s, gone when the job is over (also when it failed), the bot's other reactions left alone; `working.json` names the messages with a 👀 so `tidy` takes off what a restart or an outage left. `[matrix] working_reaction` (default on). | Which jobs are long (cleaning-bot: `!plan pdf`, reading a paper plan; schnaeppchenjaeger-bot: reading a photo). |
| `private` | The one verdict "is this a private chat of the bot and X" (`judge_state`; `bot.privacy()`, held at most ten minutes, read from the store at each call; the admin console asks it too) and the one register of private chats (`Chats` over the bot's `Book`, or `NoBook`): find, open, invite again, adopt, greet on joining. "Could not ask" (`Privacy::Unknown`, `Found/Opened/Joined::Unsure`) never leaves, rejects or drops: it is `Outcome::RetryIn(ASK_AGAIN)`. `membership_now` for "is X in that room now" when an action follows; `rooms::handle_invite` leaves an invitation open while the server cannot say. | Who may write to the bot and what it says; where it keeps whose chat is which (`residents`, `private_chats`, `state.json`). |
| `schedule` | Wall-clock jobs: `Runner` (daily, weekly, monthly rules, a ledger, catch-up within a window, `Window::UntilNext`/`ForThatDay`, `wait_while`, `look_again_every`), `Runner::poll` (a job fed by the bot's poll loop), `Once` (one-time slots), `Pending`/`Deliveries` (one post to several rooms with progress and expiry), `Every` (a fixed beat), `drive`/`drive_notified` (several jobs in one task). Every planner reports `scheduled` to the status file; `next_due` is the next slot unless a slot failed and is tried again. | What a slot does, its ledger in the bot's format, polls against other services (IMAP, Telegram, calendars, directory, radar's sources, health's alarms), outbox delivery loops, waits inside a game round; heating-bot's expiry branch in its event loop. |
| `clock::Zone` | One zone rule for the fleet: `Zone::or_env` (config `timezone`, else `TZ`, else Berlin) and one DST rule (`Zone::at`). | Nothing; no default of its own. Since 2026-12 radar-bot shows the times in its warnings, its weather post and its article dates in its zone too (before: `chrono::Local`, the container's zone). |
| `sqlite` | A bot's database: one connection, pragmas, numbered migrations in order, each in a transaction (with `schema_migrations` in the first one's), a newer database refused. Migration 1 (email: 0) of each moved bot is the schema the image before left, so moving changed no database. | Its schema and queries. |
| `persist` | `JsonFile<T>`: load, change and save under one lock, a damaged file `Fail` or `Quarantine`; one atomic write (`write_blocking`) for every file the library and the bots write. | Its state types. cleaning-bot and plenum-bot write their own state with `save_json_atomic` (their state is not rewritten). |
| `dispatch::edits`, `edit.original` | Reading another's message as it reads now: the edits by the original's sender, every page, decrypted (`edits`); whether an edit counts at all (`Original::ask`: by the original's sender, `NotBySender`, `Unsure`). | What the edit means to the bot. |

What is still in a bot on purpose, each with its reason: heating-bot posts a new message and redacts the old
one (a `live` form would need a new state file, would not retry a failed redaction across a
restart, and would merge two reports of one place); cleaning-bot posts its menus itself
(their content is in no state before the post; edits go through `live`); email-bot keeps
`thread_map`; schnaeppchenjaeger-bot delivers its operator notices through its own outbox in
the transaction that decides them; cleaning-bot's fallback of an admin notice into the
cleaning room.

## Principles

- **A library, not a runtime.** Every bot stays its own process with its own account, store
  and container. Nothing central whose failure stops all bots; no new service.
- **Opt-in modules.** Bots use what they need; heavier parts sit behind cargo features (as
  `calendar` and `directory` do today). A new module must remove code from at least two bots
  or fix a bug in at least two, or it stays in the bot.
- **Compatible by default.** Existing functions keep their signatures and behaviour. Changes
  in behaviour are bug or security fixes, named in the changelog of the commit.
- **Business logic stays in the bot.** Plenum's meeting engine, cleaning's rotation,
  kummerkasten's screens, game input, the deals chat: bespoke on purpose. (Their outboxes
  moved onto the shared `outbox` module later; what they send stays theirs, in a `Sender`.)
- **Configuration stays declarative** in house-infra (matrix.yml → rendered `config.toml`).
- **No new heavy crates.** rusqlite (already in every bot through the SDK), chrono/chrono-tz,
  `subtle` (already through vodozemac) are reused. Rejected: tokio-cron-scheduler, apalis,
  fluent, rust-i18n, clap, figment, the SDK's `send_queue` (no idempotency key, one failure
  blocks a room).

## Layers

| Layer | Modules | Who |
|---|---|---|
| Start and run | `Bot`, `session`, `recovery`, `sync`, `config`, `logging`, `heartbeat`, `supervise` | every bot |
| Sending | `send` (idempotent retries, stable transaction IDs), `format`, `outbox`, `media`, `rooms` | every bot |
| Tracked messages | `live` (messages edited in place), `reaction` (buttons, taps, reading reactions back), `ledger` (messages made from a source) | bots that edit, take taps or derive messages |
| Private chats | `private` (the verdict, the register, `membership_now`) and the admin console on the same verdict | bots that talk to people one to one |
| Time | `clock` (zone, DST rule), `schedule` (rules, slots, ledger, runner, `Once`, `Pending`, `Every`, `drive`) | posting bots |
| State | `persist` (`JsonFile`, the one atomic write), `sqlite` (migrations) | bots with stores |
| People | `admin`, `trust`, `verify` (inside the crate since 2026-12), `directory`, `web` (forward-auth identity) | per bot |
| Surface | `command` (spec table, parse, help), `reply`, `reaction`, `i18n` | per bot |

## Crates (2026-12)

One repository, a cargo workspace, one `Cargo.lock`: `mxbot-common` at the root (the Matrix
runtime; the only crate that names the SDK), `house-calendar` (`calendar/*`: no Matrix at all)
and `house-directory` (allow-lists, `directory`, `link`, the mass-removal guard `membership`,
`web`: ruma's ID types only, in the SDK's ruma version). The dependency points one way: mxbot-common uses both (the
allow-lists of `[security]` are house-directory's `AllowList`), neither uses mxbot-common.
mxbot-common re-exports them under their old paths and features, so a bot sees no difference;
their tests run without building the SDK. Tests that need the runtime and a moved module
together (the admin console's and `rooms`' directory tests, the `[security]` allow-list tests)
stay in mxbot-common.

## Work packages

| # | Package | Fixes | Pilot, then | Status |
|---|---|---|---|---|
| 0 | Release gate: `check-bots.sh` (fmt, clippy -D warnings, `cargo test --locked`, `cargo audit` with a reviewed ignore list), `--locked` in Dockerfiles, `update-crates.sh` and update-bots gated | MTX-3, locks committed untested | all bots | done (uncommitted): `check-bots.sh`, `deny.toml` (cargo-deny, reviewed ignore list), `build-bots.sh`/`update-crates.sh`/`update-sdk-fork.sh`/update-bots gated, `--locked` in the 14 Dockerfiles. See notes below |
| 1 | Core fixes (no bot change needed): `persist` race and fsync, stale-event filter in the admin console, trust commands only in the console, `send` with stable transaction IDs and deadlines, `Backoff::delay_for` (removed 2026-12), warnings for unknown config keys | persist race, replayed admin commands, MTX-5 groundwork | every bot by `cargo update` | done: `config::load_toml` names unknown keys (warning; refused with `MXBOT_STRICT_CONFIG`; not inside sections with `#[serde(flatten)]`), `persist` (unique temp file, fsync, `load_json_or_quarantine`), `events::is_replayed` (first sync of an empty store) used by the admin console, `!reset-trust`/`!verify-device` only in the console, `send::txn_for` + `send_until`, `Backoff::delay_for` (`events`, `load_json_or_quarantine`, `send_until` and `delay_for` removed since: see the table above) |
| 2 | `clock` + `schedule`: one DST rule, per-period slots, a ledger that reads the old files, a runner that re-plans from UTC and ticks `supervise` | DST in calendar and radar, posts recorded as done after failing (MTX-5) | calendar-bot, then radar-bot | done in the working trees (2026-10-30), not committed; see note 2 |
| 3 | `web`: forward-auth identity (secret required, constant-time compare, fail-closed groups, one login → Matrix ID rule) and the website language pick | three drifted copies, empty groups = everyone | cleaning-bot, then schnaeppchenjaeger-bot | done (uncommitted): `web` (feature `web`) with tests; cleaning-bot and schnaeppchenjaeger-bot migrated, their tests unchanged and green. See notes below |
| 4 | `command` + `reply` + `reaction`: a spec table per bot, parse, help generated, one refusal text, one emoji normaliser and button helper | 11 parsers, 8 emoji normalisers, 7 button helpers | garbage-bot, then small bots | done (uncommitted): modules with tests; garbage-bot and health-bot migrated with pinned replies; heating-bot left (one exact admin-room command, nothing to gain). See notes below |
| 5 | `sqlite`: numbered migrations, refuses a newer schema | identical db.rs in kummerkasten and deals | kummerkasten-bot, schnaeppchenjaeger-bot | done (uncommitted): `sqlite` (feature `sqlite`) with tests; kummerkasten-bot and schnaeppchenjaeger-bot migrated (schema, `schema_migrations` and pragmas unchanged, tested against databases built by the old code); reaction keys in cleaning, kummerkasten and deals' text answers through `reaction`. See notes below |
| 6 | Bot fixes found on the way: email marks mail seen before posting it, a token in geoguessr's logs, unescaped HTML in translate, radar alert transaction IDs, the guide's wrong help commands (house-infra) | lost mail, secret in logs, injection | per bot | done (uncommitted) except radar's transaction IDs (radar-bot is migrated in package 2): email, geoguessr, translate fixed with tests; the guide says `!plenum help` and `!kummerkasten`. See notes below |
| 7 | Health reasons: `Alive::ok`/`failed` (a loop failing every round turns unhealthy after its time, not only a hung one), `supervise::unhealthy()`, `<heartbeat>.reason` printed by the house-infra healthcheck (State.Health.Log) | a loop that fails every round looked healthy (email IMAP with a wrong password) | email-bot | mxbot-common and the healthcheck done; bots adopt `ok`/`failed` per loop |
| 8 | `media`: files and images encrypted in encrypted rooms (`Attachment`, `upload`, `send`/`send_txn`; since 2026-12 `send::post` with `Message::file`), uploads retried; email-bot adopts `Alive::ok`/`failed` (package 7) | plaintext media in E2EE rooms (messaging #7/#10), uploads not retried | email-bot, geoguessr-bot, quiz-bot | done (uncommitted): module with tests, the three bots migrated with content tests, their tests unchanged and green. See notes below |

### Notes on package 0

- `~/matrixbots/check-bots.sh [-f] [-v] [bot …]`: per bot `cargo fetch --locked`, `cargo fmt
  --check` (enforcing: every bot was formatted), `cargo clippy --locked --all-targets -- -D
  warnings`, `cargo test --locked`, `cargo deny check advisories sources` (mxbot-common, when
  named: `--all-features`). A pass is recorded in `.build-logs/<bot>.checked` keyed by the git
  tree ID of the tracked files (the commit's tree when clean, so committing exactly the checked
  lock keeps it valid), the rustc version and a check version; an unchanged bot only gets the
  advisory check again. `-v` only verifies (build-bots.sh uses it). `SKIPCHECKS=1` skips the
  gate everywhere, loudly.
- cargo-deny, not cargo-audit: one `~/matrixbots/deny.toml` for every crate, `unmaintained =
  "all"` so every new notice is decided there, sources limited to crates.io and the two
  PolynomialDivision forks. Ignored (a reason per entry in the file): RUSTSEC-2026-0187 (lopdf
  0.26 parser, unreachable: plenum only writes PDFs, genpdf/printpdf never call lopdf's reader),
  plenum's other PDF-stack crates (encoding, lzw, rusttype, stb_truetype), anymap2 (inside
  matrix-sdk 0.19), ttf-parser (geoguessr, only its compiled-in fonts). derivative
  (RUSTSEC-2024-0388) is not in any bot's Linux graph.
- `update-sdk-fork.sh` derives the bots from the directories (plenum-bot was missing), runs
  `cargo test --locked` instead of `cargo check`, and commits each bot's lock only after
  `check-bots.sh` passed. `update-crates.sh` reverts a lock that fails. house-infra
  `update_bots.py` checks a new mxbot-common lock before committing it and checks every bot it
  builds.
- Not done: `rust-toolchain.toml` pinned to the image's Rust (the local rustc 1.97.1 lints, the
  image builds with 1.99.1; a pin touches every repository), `--locked` on `cargo chef cook`,
  `ARG MXBOT_BUILD`, kummerkasten's `.dockerignore`, the `--check-config` step (needs package 1's
  strict config in the bots), checking mxbot-common before `push-bots.sh` in update-bots.

### Notes on package 6

- email-bot: the IMAP side hands each email to the send loop and waits for the outcome; the UID
  is marked seen (and `last_uid` moves) only when the email was posted, put into the retry
  queue, or deliberately not posted (not from the list, bridge echo, unparseable). A failed post
  that cannot be queued stays unseen and is fetched again next cycle (`UidCursor` as for a
  failed fetch). Reposting after a restart is harmless (transaction IDs from the email). Text +
  HTML above 32 KB (Matrix events: 65,535 bytes after encryption and JSON escapes) are cut at a
  line end with "✂️ [Shortened: the full email is too long for Matrix]" and HTML made from the
  kept text (it used to fail with M_TOO_LARGE ten times and be dropped). Fetch and post now run
  one email at a time instead of pipelined.
- geoguessr-bot: the Mapillary token goes in `Authorization: OAuth <token>` (sensitive header
  value), no longer in the URL that reqwest errors, the warnings and the returned error carried.
  Mapillary answers a fake token in the header exactly as in `access_token` (checked
  2026-10-30). A test captures the log events of a network and a decode error.
- translate-bot: the translation of a plain-text message is HTML-escaped in `formatted_body`
  (`build_text_line`); the plain body is unchanged. HTML-mode translations (of a formatted
  source) are unchanged.
- house-infra `matrix.yml`: `help_command` of plenum-bot `!plenum help` (it ignores `!help`),
  kummerkasten-bot `!kummerkasten` (opens its private chat, where `!help` works).
- Open: radar alert transaction IDs (recurring NINA/DWD keys), with radar's package 2 migration.

### Notes on package 5

- `sqlite` is kummerkasten's `db.rs` moved up: `Db` (`open`, `from_connection`, `run` on
  `spawn_blocking`, `with`), `migrate`/`configure`/`open_connection`/`memory_connection`,
  `Options { secure_delete }`, migrations a `&[(i64, &str)]` slice. rusqlite 0.40 without
  default features (the SDK's, system SQLite in mxbot-common's own tests); the bots keep their
  `bundled`. `applied_at` is written by SQLite (`strftime`), in the bots' `time::to_text` shape.
- The one difference between the two copies: deals had no newer-database guard and no
  `secure_delete`. Deals now refuses a database from a newer image like kummerkasten (a rollback
  fix, pinned in its tests); `secure_delete` stays per bot (on for kummerkasten, deals keeps
  SQLite's default).
- Each bot's `db.rs` keeps `MIGRATIONS`, its `Options` and `open`; its tests are unchanged and
  call the same `migrate`/`configure`/`memory_connection`. A new test per bot builds databases
  with a frozen copy of the old code (fresh, and at every older version with data) and checks
  that the new code leaves the same `sqlite_master`, `schema_migrations` history and
  `user_version` (0).
- Not done: `ensure_column` and `Fn` migrations (no migrated bot needs them; they come with
  radar, translate, quiz, geoguessr and email), a `time` helper.
- Reaction keys: cleaning (help board, onboarding numbers, trades) and kummerkasten
  (`screens::same_key`) use `reaction::is_one_of`, deals' typed answers (`commands::answer`)
  `reaction::key`. Newly ignored: U+FE00..FE0E, and in deals' answers a U+FE0F inside the text
  (none of its answer words has one). Deals' reaction handler (chat.rs, the trailing U+FE0F trim)
  is kept: a keycap (1️⃣) carries U+FE0F before U+20E3, and stripping it would newly accept a
  keycap sent without it.

### Notes on package 4

- `command` is a parsing and help toolkit, not a dispatcher: `Commands::family` / `flat`, a
  `const` table of `Spec`s, `parse` (access left to the bot) or `parse_as` with an admin hook,
  `help`, `admin_help`. Per table: case (default insensitive), reply-fallback stripping (default
  on), help separator (default `": "`). Migrated bots set `.raw_body()` (and health
  `.case_sensitive()`) to keep today's behaviour; the open owner decisions (capitalised heads, one
  refusal text, help layout) stay open.
- The one input that changed in garbage-bot: a tab or line break after `!garbage` now separates
  the verb like a space (it used to make the message no command). Pinned in its tests.
- `reply::NOT_ADMIN` is garbage's and quiz's wording. Bots with another wording keep theirs.
- `reaction::key` strips U+FE00..FE0F (garbage's rule, the widest of the copies); skin tones stay
  part of the key (only cleaning's 🙋 accepts them, bespoke). `add_buttons` took an optional
  transaction-ID base (removed 2026-12: `reaction::seed` with a `SendKey`); garbage keeps its
  `<reminder txn>-seed` ID.
- Not done: the quote-aware tokenizer, `Renamed` hints and "did you mean" (`closest`) from the
  analysis. No migrated bot uses them; they belong with the cleaning and deals migrations.
- `admin.rs` is unchanged: `.admin_help(COMMANDS.admin_help())` works with the existing builder.

### Notes on package 3

- `web` is a module of mxbot-common behind feature `web` (deps `http`, `subtle`; no axum), not a
  separate crate: simpler for the fleet; tv-pilot would need the split (below).
- Security fixes: an empty `allowed_groups` now lets nobody with a login in (was everyone); both
  production templates render `identity_access.<service>.access`, non-empty, so production is
  unchanged. `ForwardAuth::new` refuses an unset `AllowList` and warns on an empty one. The
  secret compare uses `subtle` instead of a hand-rolled fold. Both bots already refused to start
  without the secret (house-infra renders it from the vault for both).
- Kept as it was: the bots' `[web] allowed_groups` stay plain lists (no `"all"`), `Settings`
  keeps its shape so the tests did not change. Deals keeps `@web-<hash>` for logins that are no
  plain localpart (changing it would change who those people are in its audit log and limits)
  and `acting_account` (editors/admins), CSRF and Origin checks.
- The one login → Matrix ID rule (`web::house_account`) is the websites' strict one. The
  directory (`accounts_of`) still uses `matrix_localpart` and `UserId::parse`; the forward-auth
  headers carry no localpart, so a renamed resident is a different person on the websites than in
  chat. Closing it needs a provider-side header (house-infra: scope mapping + Caddy), then
  `identify` can prefer it; not done here (it changes who someone is).
- Language: `web::lang::pick` is cleaning's rule. Deals passes no query (no `?lang=` switcher) and
  now reads every Accept-Language line (was the first) and ignores a malformed `q` (was: the item
  dropped); browsers send neither. Defaults stay German on both websites; texts unchanged.
- tv-pilot (not migrated): axum 0.8 has the same `http::HeaderMap`, but mxbot-common pulls the
  Matrix SDK, so it needs `web` as a matrix-free crate first. Then: make `TV_PROXY_SECRET`
  required (`ProxySecret`), keep its `trusted_proxies` peer check and time-bucketed CSRF locally,
  map `resident`/`admin` to `allowed_groups`/`admin_groups`, and decide its stricter user rule
  (≤ 64, no whitespace or `|`, ASCII `to_str`) and its 400 for a bad user.

### Notes on package 8

- `media::Attachment::upload(&room)` asks the room's encryption state (`latest_encryption_state`,
  an error rather than a plain upload when it cannot be had), then `upload_encrypted_file`
  (event `file`, key inside the encrypted event) or a plain upload (`url`). The upload is
  retried with `send`'s attempts and classification (`send::retry_request`, the private
  `retry_send_limited` made generic over the result); one source per kind is kept, so email's
  attachment for two plain rooms is uploaded once, as before.
- Not `Room::send_attachment`: it re-uploads on every retry, sends `audio/*`/`video/*` as
  `m.audio`/`m.video` (email sends them as `m.file`), keeps the source to itself and fetches the
  replied-to event for a relation (quiz's thread without fallback). The SDK's
  `AttachmentConfig::txn_id` exists; here the transaction ID comes from the `SendKey` of
  `send::post` (`send_with_retry_txn` until 2026-12).
- Unencrypted rooms get the same events as before: the bots keep their own builders (email: image
  with `mimetype`/`size`, everything else a bare `m.file`; geoguessr: label as body, sanitized
  `filename`, `w`/`h`/`size`; quiz: answer as body, the server's content type, thread without
  fallback) and only take a `MediaSource` instead of an mxc URI; tests pin the JSON.
  `Attachment::content` (m.image/m.file with `info`, MSC2530 caption) is for new callers.
- Small differences: email uploads per room kind inside the room loop (an upload failure now
  skips that room only, and nothing is uploaded when no room is joined); geoguessr's result map is
  not uploaded when the main room is unknown. No thumbnails (no bot sends any).
- email-bot health (package 7): `Alive::ok()` after a poll cycle without errors,
  `Alive::failed(reason)` when connect, TLS, LOGIN, SELECT, SEARCH or a FETCH fails. The reason
  is our own step description plus, from the cause, only the IMAP NO/BAD text (first line, at most
  200 characters), the I/O error kind or the TLS library's message; an unreadable server answer
  is named, never shown (async-imap's `DataNotUtf8` carries raw bytes), and the password is cut
  out should a server echo it. LOGIN's error keeps the server's answer as its source (the log's
  `error` no longer repeats it; `error_chain` does). A message that cannot be fetched cycle after
  cycle turns the container unhealthy after the loop's time (45 min up to a 300 s poll interval).

## Not planned (and why)

- **A fleet-wide persistent outbox** (since built after all: the `outbox` module, one per
  bot that needs it, not a central one). Scheduled posts get at-least-once delivery from the
  schedule ledger plus stable transaction IDs (tuwunel remembers them per device), without a
  second store per bot. Live replies (commands, translations, games) are not worth queuing.
- **Per-user language in chat**, case-insensitive commands, one refusal wording everywhere,
  always setting `m.mentions`: they change what residents see; owner decisions.
- **Admin commands only from verified devices in rooms** (identity analysis, finding 1: nine
  places accept room admin commands by sender ID alone): not done. `command::Commands::parse_as`
  has the admin hook a `[security] room_admin_commands = any | trusted_device | console_only`
  setting would plug into; turning it on stops admins in the unencrypted game rooms, so it is an
  owner decision. `!reset-trust` and `!verify-device` (mxbot-common's own) are console-only now.
- **Metrics endpoint and collector**: needs a network decision (who may reach Prometheus).
- **One `App::start` for every main.rs**: churn in 14 bots for little gain; new bots can use it
  once it exists.
- **Room reconciliation beyond plenum** (INT-2/3): needs a decision on each room's audience.

## Notes

2. Package 2 (2026-10-30). `clock::Zone` and `schedule` (`Rule`, `Period`/`Slot`, `Outcome`,
   `Delivery`, `Ledger`/`JsonLedger`, `Job`, `Runner`, `run`, `post`) behind the feature
   `schedule`. calendar-bot keeps `store/posted.json` in its old shape (`open_dated`), so a
   rollback still reads it; radar-bot records its slots as `alerts` rows (`weather:<date>` as
   before, `digest:<date> <time>`). radar's alert transaction IDs now name the occurrence
   (DWD: the warning's end, a repost: the messages it replaces; NINA: the version's key),
   kept from the first attempt until every room has it (`alert_post_keys`), so a retry after
   DWD moved the end or NINA sent a new version posts no second copy. Behaviour changes: none
   intended for calendar-bot: a dated ledger counts a slot as handled only on its own date,
   as before (moving the time within the day posts nothing more, moving the weekly or
   monthly day posts on the new day, also within the same week; an overlap, never a gap),
   and its transaction keys name that date. radar's digest: the first start of this version
   records the latest digest slot as done instead of catching it up (the old version wrote
   no `digest:` rows, and had posted it). Not done: `Bot::broadcast_once` (bot.rs is shared; `schedule::post` covers it), calendar's
   catch-up after midnight rendering the new day (B10, it changes what residents see).

## Status file for monitoring (2026-10-31)

The heartbeat says only "healthy or not" and lives in the store, which monitoring must never
mount. `status` adds a file of its own, independent of Matrix:

- `$MXBOT_STATUS_FILE` (house-infra: `/app/status/status.json`, a directory of its own, not in
  the store), written by `Bot::builder(..).start(..)` at start and every 30 s, atomically (a
  temporary file made 0644, then renamed; never fsynced: it only describes the running
  process, a file lost to a power loss costs nothing). No variable, no file. Schema version 1
  in `src/status.rs`.
- Tasks: every `supervise` (`supervised`), `supervise_ticking` (`ticking`), `schedule::run`
  job (`scheduled`) and `supervise::report(name)` (`reported`: rounds counted, never affects
  the heartbeat). Per task: last tick, last ok (`ok` or `idle`), last error with a reason
  (`status::sanitize_reason`: one line, ≤ 160 characters, URL user info/query, the value of
  any secret-ish key with `:` or `=` (JSON, headers, query), Bearer/Basic credentials and
  token-like words removed), failures in a row, totals ok/idle/failed/gave_up, the last
  give-up's time, last outcome, expected interval, next due.
- `Alive`: `tick`, `ok`, `failed` as before; new `idle()` (nothing to do: healthy),
  `gave_up(reason)` (counted as failed too), `unavailable(reason)` (another service is down:
  failed and counted as unavailable in the status file, but for the heartbeat it neither
  starts nor ends a run of failures, so an outage alone never makes a task unhealthy and a
  real failure before it still does after its time), `expect_every(Duration)` (status only;
  the heartbeat still follows `within`), `next_due(Option<SystemTime>)`. `unavailable` is for
  outages only: `directory::is_outage` tells a directory that is down (connect error, timeout,
  a body broken off, 5xx, 429) from one that refuses the token (401/403), a wrong URL or API
  (400/404) or an answer the bot cannot read, which stay `failed`.
- `schedule::run`: Done → ok, Skipped → idle, RetryIn → failed, a slot past its catch-up window
  or an at-most-once slot that failed → gave_up, ledger errors → failed; the rule's interval
  (a day, a week, 31 days) as the expected one, the next due slot (the pending one while it is
  retried). `Runner::report_to(alive)` for tests and hand-driven runners.
- Matrix: `status::sync_ok()` at every sync response, `sync_failed()` per failed first sync or
  reconnect (`sync.rs`): "Matrix down" (all bots' `last_sync_ok` old) is told apart from "a
  task broken".
- `status::queue(name).set(pending, oldest_age)` / `set_since(pending, oldest)` for outboxes,
  `status::gauge(name).set(f64)` for a bot's own numbers.

The house-infra exporter (`house-exporters bot-status`) reads only this file per bot.

### Labelled gauges (2026-12-05)

A dashboard of an update monitor needs numbers per state, per source and per component; a
`gauge` has only a name. `status::labelled_gauge(name, [labels; N])` is a named number with a
fixed set of labels: `set([values; N], f64)`, `remove`, `clear`, and `replace(series)` for a
family set anew each round, so a series that is gone disappears from the file and from
Prometheus.

- **A field of its own** (`labelled_gauges`, `labelled_gauges_omitted`), not entries of
  `gauges`, and still version 1: an exporter from before ignores unknown fields and exports
  exactly what it did; one that knows them reads a file without them as having none. Putting
  them into `gauges` would have made an old exporter export each as `mxbot_gauge{name}`, the
  series of a family colliding under one name.
- **Bounded twice.** The exporter does not trust the file, so it checks again what the library
  checks: label names `[a-z_][a-z0-9_]*`, not `bot`, `name`, `job`, `instance`, `le`,
  `quantile` or `__…`, each once, at most 8; values cut to 128 characters, control characters
  made spaces; at most 64 families and 512 series per bot (a series per component of 150, and
  the counts beside them), the file at most 256 KiB (the exporter's limit: a larger file would
  cost the bot all its metrics). A family that breaks a limit is left out whole and its series
  counted in `labelled_gauges_omitted`; a family is never exported in part, which would make a
  table of components silently short.
- **The arity is the type's** (`LabelledGauge<N>`): a series with the wrong number of values
  does not compile. A name the exporter would refuse, or one already taken with other labels,
  gives a gauge that is logged once and never written; a bot does not stop for a metric.
- **No new module and no new crate:** an extension of `status`. The rule for new modules (two
  bots shed code) is not asked; the update monitor is the first user, radar-bot (per source),
  plenum-bot, cleaning-bot and email-bot could use it for what they count per room or source.

The exporter exports them as `mxbot_labelled_gauge{bot, name, <labels>}` and the omitted
series as `mxbot_labelled_gauge_omitted{bot, stage}` (`stage` `bot` from this field,
`exporter` its own).

## The house directory: people, links, rooms, admins (2026-10-31)

The design is house-infra's docs/HOUSE-DIRECTORY.md; here what lives in this crate (feature
`directory`):

- `directory`: `People` (a person keyed by the provider's uuid; house account, links
  (`matrix_ids`: entered by an admin or proved with a code, the same), their chosen account), `Contact` (chosen, unchosen, invalid;
  the house account is never chosen for anyone), conflicts (an account two active people claim
  counts for nobody), `Snapshot` (one read, its age, `is_stale`). A read is all or nothing.
- Groups (2026-10-31): the directory says who is in which group, the bots' configs what a
  group means. The house's model: `residents` are the full members (house plenum, finance,
  shared passwords); `subtenants` live here for a while with a kitchen of their own (its group:
  its room, plenum, calendar and cleaning plan) and nothing of the house plenum. "Lives here"
  is in either: cleaning-bot's `[directory] residents_group` takes a list (any of them; one
  name still works), plenum-bot's `[members] subtenant_groups` lets them into the kitchens'
  rooms, whose `membership::Rule::require` (plenum-bot) is therefore a list (in any of them; empty: no
  rule; every group named must be known, else `Skip::UnknownGroup`). "Full member" is
  `residents` alone: the house plenum's room, private plenums (finance). Link requests and
  direct chats (`rooms::known_accounts`) follow the managed groups, so a subtenant in a
  kitchen's group may link accounts and write to plenum-bot like a resident.
- `Person::stay_until` (2026-10-31, `[directory] stay_until_attribute`, default `stay_until`):
  the last day of a person's stay, "YYYY-MM-DD" (or a timestamp starting with that date, as a
  YAML editor may store it), read for everyone (deactivated people too: the consumer skips
  them); unset, empty or unreadable is None with a debug log, never a failed read. Nothing in
  this crate acts on it: plenum-bot reminds the admins before it, on the day and when overdue
  (its `stay` module); nobody is locked or removed for it.
- `link`: the link code a person gets from the directory bot for `!link <username>` and enters
  in the provider's flow; the provider computes the same code (shared test vectors).
- `membership` (house-directory): the guard against removing many at once, shared by
  plenum-bot and cleaning-bot: `removal_limit` (20 % of the room's or group's people, at least
  2; decision of 2026-11-28: unchanged) and `digest` (the fingerprint an admin's confirmation
  names). Each bot counts its own people and keeps its own hold.
- The planner of a room that follows directory groups lives in plenum-bot (`src/membership.rs`,
  since 2026-12; the only bot that used it): the pure plan of a round, its guards (stale or
  failed read, empty house group, unknown group, mass-removal hold confirmed by digest, over
  the shared `removal_limit`) and what is remembered between rounds; plenum-bot does the Matrix
  side too. cleaning-bot keeps its own reconcile for the plan (same ideas, the same shared
  limit and digest).
  One account per person and room: a wanted person who chose keeps only the chosen account;
  their other recognised accounts in the room (house account, links, an older choice) are
  outgoing and stay for a handover (`Handover`, `Grace`): until 7 days after the bot first
  saw the chosen account *joined* there, at most 30 days after it first saw the choice there
  (an invitation never accepted does not keep the old account for good). Then they are
  removed like any other account (kick with the chosen account named, counted against the
  mass-removal limit, held and confirmed the same way), but only while the chosen account is
  in the room (joined or invited): a handover never removes a person's last account there.
  While another account of the person is in the room and the chosen one is not, the chosen
  one is invited once more per handover (`Handover::invited`), even if it was invited before
  (declined, joined and left, an older image's invitation), still at most once a day after a
  failed invitation; if it is still not there (failed, declined again) the outgoing accounts
  stay, and `Handover::presence` (joined, invited, absent) says why in `!members` and in the
  person's notice (an invitation waiting, or not in the room). A room admin (power level 100)
  and the keep list still never go, a claimed account stays frozen. Who has not chosen (or chose
  something unusable) keeps every account: there is nothing to hand over to. `Remembered`
  keeps each wanted chooser's handover per room (`handover`, written only when non-empty, so
  an older image reads the file and ignores it); a new choice starts a new one, and an
  account given up is forgotten as invited once it is gone, so choosing it again invites it
  again. The first round after the upgrade starts every handover then: nobody is removed
  before the grace. `Notices::handover` remembers whom the bot told (once per choice).
- `admin::Admins`: the configured admins plus, with `[security] admin_groups`, the house
  accounts of those groups' members while the last read is fresh. Shared by the admin console
  and the invite policy; a linked account is never an admin.
- Link requests (`directory::LinkRequest`, `[directory] link_request_attribute`, default
  `matrix_link_request`): the flow `house-matrix-accounts` writes `{"id": "@x:server", "at":
  <unix s>}` on a logged-in person who named an account without a code (one per person,
  removed when the link succeeds). `Directory::link_requests(groups)` reads only them, and
  only of the active people in one of `groups` (the groups whose rooms the bot manages;
  plenum-bot: its plenums' `group` and `require_group`, so a guest or a former resident whose
  user is still active asks for nothing): active users with their groups, with Authentik's
  `attributes={"matrix_link_request__isnull": false}` filter (verified on 2026.8.5;
  `LINK_REQUEST_FILTER` switches it off, an attribute name a Django lookup cannot carry goes
  without it, a 400 falls back to every active user, remembered for the life of the process
  with one warning). The requests are picked out of the answer either way, a malformed value
  is no request, and the read is no part of a `Snapshot` (not all or nothing; it decides
  nothing about rooms or rights). Fresh: younger than a slot, at most 5 minutes ahead
  (`LinkRequest::is_fresh`). A request carries the person's login, not their shown name: the
  bot writes to an account anyone may name, and a name the person edits would carry their
  text into that message.
- `rooms::DmAccounts` (in `InvitePolicy`, `Bot::dm_accounts`): accounts that may open a
  private direct chat besides the admins and `dm_rooms`, like `Admins`' part from the groups
  an expiring shared set: every account the directory recognises as an active person's in
  one of the bot's groups (`known_accounts(people, groups)`: `People::accounts`, conflicts,
  deactivated people and people outside those groups out), until the read's time plus
  `stale_after` (`follow(snapshot, cfg, groups)`), and the account of each fresh link request
  (of those people, as read) off the house's server, until its time plus a slot (`announce`). Such an invite is joined and
  kept only if `is_private_dm` (as with `dm_rooms`). `InvitePolicy::plan` is the pure
  decision. A bot that fills the set calls `wait_for_first_read` before its first sync:
  until the first `set_known`, a direct-chat invite nobody else allows stays pending instead
  of being rejected, and `Bot::process_pending_invites` after that read takes it up (also
  the ones from before the start). plenum-bot fills it and sends the codes (its
  `link_delivery`, which names only the asking login, as code, and writes to one account at
  most 3 times a day whoever asks); what a non-admin may do in such a chat is the bot's
  business (plenum-bot: `!link` only; its own room, where `!plenum` gives the overview, is
  known by the room ID its homeserver resolves the bot's alias to, never by the
  `m.room.canonical_alias` a room names itself).
