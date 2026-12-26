//! Shared Matrix infrastructure for the mxbot fleet.
//!
//! * [`Bot`]: session restore, verification, invite handling, admin console
//!   and the sync loop in a few calls.
//! * [`format`] / [`send`]: the outbound port. [`format::Message`] says what a message is
//!   (text from pieces, mentions explicit, reply, thread, edit, file); [`send::post`] and the
//!   other operations send it under a [`send::SendKey`] with one retry layer.
//! * [`pins`]: a room's pinned messages, changed from the server's list.
//! * [`live`]: live messages, edited in place as what they show changes (through an outbox,
//!   rendered from the bot's state when they go out, with their reaction buttons).
//! * [`ledger`]: which messages the bot made from a source (a message it translated, a post
//!   it mirrored), where they are, so an edit or a deletion of the source reaches them.
//! * [`media`]: files and images, encrypted in encrypted rooms, uploads retried.
//! * [`admin`]: admin commands in direct chats with configured admins.
//! * [`settings`] / [`persist`]: persisted runtime settings and JSON state.
//! * [`private`]: private 1:1 chats and fresh membership checks.
//! * [`matrix_sdk`]: the fleet's (forked) Matrix SDK; bots use this
//!   re-export instead of depending on the SDK themselves.
//! * [`dispatch`]: the inbound pipeline: typed handlers, guards, per-room queues off the sync
//!   loop, a ledger (each event once), late decryption, gaps filled in, a drained stop.
//! * [`health`]: one verdict for the status file, the heartbeat and `--healthcheck`.
//! * [`heartbeat`]: optional liveness file for container health checks.
//! * [`supervise`]: background loops whose end restarts the bot, and whose
//!   missing rounds stop the heartbeat.
//! * [`status`]: the bot's status file for monitoring (tasks, queues, Matrix sync).
//! * [`trust`]: whose devices count (`[security] trust`).
//! * [`command`] / [`reply`] / [`reaction`]: a bot's command table (parse, help,
//!   who may run what), the replies' status emoji, reactions as buttons (seeded, kept in line,
//!   a tap taken away, a message's reactions read back).
//! * `calendar` (feature `calendar`): iCalendar and CalDAV, for calendar-bot and plenum-bot;
//!   a Nextcloud account's own calendars (make, share, write events), for plenum-bot and
//!   cleaning-bot.
//! * `directory` (feature `directory`): the client of the house directory's contract (people,
//!   their Matrix accounts, groups; the Matrix-link write).
//! * `membership` (feature `directory`): the guard against removing many people at once (the
//!   limit of one round, the digest an admin confirms), shared by plenum-bot (whose own
//!   `membership` plans its rooms) and cleaning-bot.
//! * `clock` / `schedule` (feature `schedule`): the bot's time zone and one DST rule; daily,
//!   weekly and monthly jobs with per-period slots, a ledger, catch-up after a restart and
//!   posts with stable transaction IDs.
//! * `sqlite` (feature `sqlite`): a bot's SQLite store, numbered migrations, a database from a
//!   newer image refused.
//! * `frontends` (feature `frontends`): a link to a social platform as the same content on a
//!   privacy frontend the operator runs, for link-bot and radar-bot.
//! * `share` (feature `share`): share links, a bot's link to a site behind the operator's login
//!   that opens it for a short session (link-bot, radar-bot): made at the operator's share gate,
//!   only in closed rooms named for it, ended with the message.
//! * `testing` (feature `testing`): a mock homeserver a bot starts against, for tests.
//! * `web` (feature `web`): who asks a bot's website through the house's forward auth
//!   (proxy secret, person id, login, groups) and the language of its pages.
//!
//! `calendar` is the crate house-calendar; `directory`, `membership`, `web` and
//! `config::AllowList` are from the crate house-directory: both in this repository's
//! workspace, without the Matrix runtime, re-exported here under the paths they always had.

pub mod admin;
mod bot;
#[cfg(feature = "calendar")]
pub use house_calendar as calendar;
#[cfg(feature = "schedule")]
pub mod clock;
pub mod command;
pub mod config;
#[cfg(feature = "directory")]
pub use house_directory::directory;
pub mod dispatch;
pub mod format;
#[cfg(feature = "frontends")]
pub mod frontends;
pub mod health;
pub mod heartbeat;
pub mod ledger;
pub mod live;
pub mod logging;
pub mod media;
#[cfg(feature = "directory")]
pub use house_directory::membership;
pub mod outbox;
pub mod persist;
pub mod pins;
pub mod private;
pub mod reaction;
pub mod recovery;
pub mod reply;
pub mod retry;
pub mod rooms;
#[cfg(feature = "schedule")]
pub mod schedule;
pub mod send;
pub mod session;
pub mod settings;
#[cfg(feature = "share")]
pub mod share;
pub mod sqlite;
pub mod status;
pub mod supervise;
pub mod sync;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod trust;
pub(crate) mod verify;
pub mod working;
#[cfg(feature = "web")]
pub use house_directory::web;

pub use bot::{Bot, BotBuilder};
pub use matrix_sdk;
