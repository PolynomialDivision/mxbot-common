//! The inbound pipeline: how a bot receives events.
//!
//! A bot registers typed handlers on [`crate::Bot::inbound`] instead of calling
//! `Client::add_event_handler`, and the pipeline does what every bot did at the top of its
//! handlers, once:
//!
//! * **Normalise** ([`Event`] plus [`Said`], [`Edit`], [`Reaction`], [`Redaction`], [`Member`]):
//!   the same way for an event from a sync, after a gap, decrypted late or fetched again.
//! * **Guard**, in this order: the room is joined; the bot's own events go only to
//!   [`InboundBuilder::on_own`]; the admin console answers its commands and marks what an
//!   admin sends in their console chat ([`Event::console`]); events older than a kind's
//!   [`InboundBuilder::max_age`] are dropped; with [`InboundBuilder::require_encryption`] a
//!   message sent in the clear into an encrypted room is dropped, and with
//!   [`InboundBuilder::require_encryption_in`] in the rooms a bot names whatever its store
//!   knows (reactions and redactions are never encrypted by clients: they count); the bot's [`Rooms`] decide the rest (what
//!   the console passed always counts).
//! * **Queue per lane** ([`Lanes`], per room by default): the sync loop never waits for a
//!   handler. Events of one lane are handled one after another, in order; lanes run side by
//!   side. A panicking handler is counted (`inbound_panics` in the status file) and the next
//!   event goes on.
//! * **Ledger** (`inbound.sqlite3` in the bot's store directory, `ledger.rs`): every event is
//!   handled once, whichever way it comes again. One whose handler a stop or a crash cut off
//!   is fetched and handled at the next start; a handler can ask to see an event again later
//!   ([`Outcome::RetryIn`]), on time, and that survives a restart too. Handled events are kept
//!   [`InboundBuilder::keep_handled`] (30 days unless the bot says less), with their room only
//!   while they are handled if the bot asks ([`InboundBuilder::keep_ids_only`]).
//! * **Late decryption**: an event that arrives without its room key waits in the ledger;
//!   when the key comes (or at a sweep every few minutes) it is fetched again and handled
//!   like any other, once ([`InboundBuilder::late_decryption_window`]).
//! * **Gaps**: a sync that skipped events in a room (`limited`) is filled in for a bot that
//!   asked ([`InboundBuilder::recover_messages`], [`InboundBuilder::recover_reactions`]),
//!   before the newer events of that room, through the same guards and ledger.
//! * **Stop**: [`crate::Bot::run`] stops syncing at SIGTERM, then waits up to
//!   [`crate::sync::STOP_GRACE`] for the queues ([`Inbound::drain`]); what is left is taken up
//!   at the next start.
//!
//! The pipeline reads every sync response (`Client::subscribe_to_all_room_updates`), whoever
//! drives the sync. A store's first sync is made inside [`crate::BotBuilder::start`], before
//! the pipeline exists: no handler ever sees the history an empty store brings along.

mod event;
mod ledger;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    panic::AssertUnwindSafe,
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use futures_util::{FutureExt, StreamExt};
use matrix_sdk::{
    deserialized_responses::TimelineEvent,
    room::{IncludeRelations, MessagesOptions, RelationsOptions},
    ruma::{
        api::error::ErrorKind,
        events::{relation::RelationType, TimelineEventType},
        EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, UInt,
    },
    sync::RoomUpdates,
    Client, Room, RoomState,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};
use tracing::{debug, error, info, warn};

pub use event::{
    edits, read_message, Edit, Edited, Event, Kind, Member, Origin, Original, Reaction, Read,
    Redaction, Said, Undecryptable,
};
use event::{normalise, Normalised, What};
use ledger::{Claim, Ledger};

use crate::{
    admin::{AdminConsole, Dispatch},
    command::{Commands, Parsed, Spec},
};

/// What a handler says when it is done with an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Hand it over again after this long (fetched from the server then; kept across a
    /// restart), up to [`InboundBuilder::retries`] times in all.
    RetryIn(Duration),
}

impl From<()> for Outcome {
    fn from((): ()) -> Self {
        Outcome::Done
    }
}

/// A command of the bot's table ([`InboundBuilder::commands`]) and the message it came in.
#[derive(Clone, Debug)]
pub struct Command {
    pub call: Call,
    pub said: Said,
    /// The command as written: the text the table read ([`Commands::split`]), trimmed.
    pub text: String,
    /// The message's further commands, in order, where the table reads more than one
    /// ([`Commands::each_line`], [`Commands::continued_lines`]).
    pub more: Vec<Part>,
}

/// One more command of a message ([`Command::more`]).
#[derive(Clone, Debug)]
pub struct Part {
    pub call: Call,
    /// As written.
    pub text: String,
}

/// What the table made of a command.
#[derive(Clone, Debug)]
pub enum Call {
    /// A command the sender may run: its spec, the word as written (an alias, other case) and
    /// what follows it (trimmed).
    Run {
        spec: &'static Spec,
        word: String,
        rest: String,
    },
    /// A command for admins from someone else (the bot answers in its own words).
    Refused(&'static Spec),
    /// The bot's family with a verb it does not know (`""`: the family word alone).
    Unknown(String),
}

impl Command {
    /// Whether this runs the spec named `name`.
    pub fn is(&self, name: &str) -> bool {
        matches!(&self.call, Call::Run { spec, .. } if spec.name == name)
    }

    /// What follows the command (empty unless it runs).
    pub fn rest(&self) -> &str {
        match &self.call {
            Call::Run { rest, .. } => rest,
            _ => "",
        }
    }

    /// Every command of the message, in order: this one, then [`Self::more`].
    pub fn all(&self) -> impl Iterator<Item = (&Call, &str)> {
        std::iter::once((&self.call, self.text.as_str())).chain(
            self.more
                .iter()
                .map(|part| (&part.call, part.text.as_str())),
        )
    }
}

/// Which events go to one queue (handled in order, one after another).
#[derive(Clone)]
pub enum Lanes {
    /// One queue per room: rooms side by side.
    PerRoom,
    /// One queue for the whole bot (its state is one, across rooms).
    One,
    /// A queue per key (per room and sender, say).
    By(Arc<dyn Fn(&Event) -> String + Send + Sync>),
}

impl Lanes {
    pub fn by(key: impl Fn(&Event) -> String + Send + Sync + 'static) -> Self {
        Lanes::By(Arc::new(key))
    }

    fn key(&self, event: &Event) -> String {
        match self {
            Lanes::PerRoom => event.room.room_id().to_string(),
            Lanes::One => String::new(),
            Lanes::By(key) => key(event),
        }
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Which events a bot's handlers get (besides what the admin console passed).
#[derive(Clone)]
pub enum Rooms {
    /// Every joined room.
    All,
    /// These rooms.
    Only(HashSet<OwnedRoomId>),
    /// The bot decides, per event, its kind and, for a command, what the table read (a
    /// configured room, or a resident's private chat the server confirms).
    Check(Arc<dyn Fn(Event, Kind, Option<Call>) -> BoxFuture<bool> + Send + Sync>),
}

impl Rooms {
    pub fn only(rooms: impl IntoIterator<Item = OwnedRoomId>) -> Self {
        Rooms::Only(rooms.into_iter().collect())
    }

    pub fn check<F, Fut>(check: F) -> Self
    where
        F: Fn(Event) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        Rooms::Check(Arc::new(move |event, _, _| Box::pin(check(event))))
    }

    /// [`Self::check`] that also gets the event's kind: where a bot takes messages from more
    /// rooms than reactions or member events, say.
    pub fn check_kind<F, Fut>(check: F) -> Self
    where
        F: Fn(Event, Kind) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        Rooms::Check(Arc::new(move |event, kind, _| Box::pin(check(event, kind))))
    }

    /// [`Self::check_kind`] that also gets, for a command ([`Kind::Command`]), what the table
    /// read: where one command counts in more rooms than the others.
    pub fn check_command<F, Fut>(check: F) -> Self
    where
        F: Fn(Event, Kind, Option<Call>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        Rooms::Check(Arc::new(move |event, kind, call| {
            Box::pin(check(event, kind, call))
        }))
    }

    async fn allow(&self, event: &Event, kind: Kind, call: Option<&Call>) -> bool {
        match self {
            Rooms::All => true,
            Rooms::Only(rooms) => rooms.contains(event.room.room_id()),
            Rooms::Check(check) => check(event.clone(), kind, call.cloned()).await,
        }
    }
}

/// The events a bot follows after a gap: for each room, the bot's messages whose reactions
/// count (its buttons, its questions). Asked when it is needed (at the start, after a gap),
/// so it may wait for the bot's state.
pub type Tracked = Arc<dyn Fn(OwnedRoomId) -> BoxFuture<Vec<OwnedEventId>> + Send + Sync>;

type Handler<T> = Arc<dyn Fn(Event, T) -> BoxFuture<Outcome> + Send + Sync>;

fn handler<T, F, Fut, O>(f: F) -> Handler<T>
where
    F: Fn(Event, T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = O> + Send + 'static,
    O: Into<Outcome>,
    T: 'static,
{
    Arc::new(move |event, what| {
        let fut = f(event, what);
        Box::pin(async move { fut.await.into() })
    })
}

#[derive(Clone, Default)]
struct Handlers {
    message: Option<Handler<Said>>,
    command: Option<Handler<Command>>,
    edit: Option<Handler<Edit>>,
    reaction: Option<Handler<Reaction>>,
    redaction: Option<Handler<Redaction>>,
    member: Option<Handler<Member>>,
    own: Option<Handler<OwnEvent>>,
    undecryptable: Option<Handler<Undecryptable>>,
}

/// One of the bot's own events ([`InboundBuilder::on_own`]).
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum OwnEvent {
    Said(Said),
    Edit(Edit),
    Reaction(Reaction),
    Redaction(Redaction),
    Member(Member),
}

impl From<What> for OwnEvent {
    fn from(what: What) -> Self {
        match what {
            What::Said(x) => OwnEvent::Said(x),
            What::Edit(x) => OwnEvent::Edit(x),
            What::Reaction(x) => OwnEvent::Reaction(x),
            What::Redaction(x) => OwnEvent::Redaction(x),
            What::Member(x) => OwnEvent::Member(x),
        }
    }
}

/// How long an undecryptable event waits for its key by default.
pub const LATE_DECRYPTION_WINDOW: Duration = Duration::from_secs(3600);
/// How often undecryptable events are tried again without a key arriving, and old rows go.
const SWEEP_EVERY: Duration = Duration::from_secs(300);
/// The longest the retry timer sleeps before it looks at the ledger again (a retry it was not
/// told of, a fetch that failed, a clock that jumped).
const RETRY_CHECK: Duration = Duration::from_secs(30);
/// Events one lane holds before the reader waits for it.
const LANE_CAPACITY: usize = 1000;
/// A lane without an event for this long ends (a new event starts it again).
const LANE_IDLE: Duration = Duration::from_secs(60);
/// A request of a gap's fill or a fetch gives up after this long.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Pages of `/messages` read back at most in one gap.
const MAX_PAGES: usize = 20;

struct Options {
    commands: Option<Commands>,
    rooms: Rooms,
    lanes: Lanes,
    require_encryption: bool,
    /// Rooms where a message without encryption is dropped whatever the store knows.
    always_encrypted: Option<Rooms>,
    max_age: HashMap<Kind, Duration>,
    /// Commands of the table, by name, with an age of their own.
    max_age_of: HashMap<&'static str, Duration>,
    /// Kinds whose events a recovery read back are not held to their age.
    recovered_at_any_age: HashSet<Kind>,
    console: bool,
    /// Only an admin's `!` text passes the console ([`InboundBuilder::console_commands_only`]).
    console_commands_only: bool,
    recover_messages: Option<Duration>,
    /// Messages and edits that first reach the bot later than this after they were sent are
    /// left alone ([`InboundBuilder::catch_up`]).
    catch_up: Option<Duration>,
    recover_reactions: Option<Tracked>,
    late_window: Duration,
    retries: i64,
    keep_handled: Duration,
    ids_only: bool,
    /// With when the bot's register saw them (Unix seconds), if it says.
    handled_before: Vec<(OwnedEventId, Option<u64>)>,
    /// Events one lane holds ([`LANE_CAPACITY`]; tests take fewer).
    lane_capacity: usize,
    /// Tests: the ledger's first start, as if it were made then.
    #[cfg(test)]
    ledger_started: Option<SystemTime>,
}

/// The pipeline of one bot, before it starts ([`crate::Bot::inbound`]).
pub struct InboundBuilder {
    client: Client,
    store: std::path::PathBuf,
    admin: Option<AdminConsole>,
    slot: Option<Arc<std::sync::OnceLock<Inbound>>>,
    handlers: Handlers,
    options: Options,
    clock: Clock,
}

type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

impl InboundBuilder {
    pub(crate) fn new(
        client: Client,
        store: &Path,
        admin: Option<AdminConsole>,
        slot: Option<Arc<std::sync::OnceLock<Inbound>>>,
    ) -> Self {
        Self {
            client,
            store: store.to_owned(),
            admin,
            slot,
            handlers: Handlers::default(),
            options: Options {
                commands: None,
                rooms: Rooms::All,
                lanes: Lanes::PerRoom,
                require_encryption: false,
                always_encrypted: None,
                max_age: HashMap::new(),
                max_age_of: HashMap::new(),
                recovered_at_any_age: HashSet::new(),
                console: true,
                console_commands_only: false,
                recover_messages: None,
                catch_up: None,
                recover_reactions: None,
                late_window: LATE_DECRYPTION_WINDOW,
                retries: 3,
                keep_handled: ledger::KEEP_FINISHED,
                ids_only: false,
                handled_before: Vec::new(),
                lane_capacity: LANE_CAPACITY,
                #[cfg(test)]
                ledger_started: None,
            },
            clock: Arc::new(SystemTime::now),
        }
    }

    /// The bot's command table: a text message it names goes to [`Self::on_command`], the
    /// rest to [`Self::on_message`]. Who may run an admin command: the bot's admins, and
    /// anyone the console passed.
    pub fn commands(mut self, commands: Commands) -> Self {
        self.options.commands = Some(commands);
        self
    }

    /// Which events the handlers get; [`Rooms::All`] by default.
    pub fn rooms(mut self, rooms: Rooms) -> Self {
        self.options.rooms = rooms;
        self
    }

    /// Which events wait for each other; [`Lanes::PerRoom`] by default.
    pub fn lanes(mut self, lanes: Lanes) -> Self {
        self.options.lanes = lanes;
        self
    }

    /// A message, command or edit sent in the clear into an encrypted room is dropped.
    /// "Encrypted" is what the bot's store knows of the room.
    pub fn require_encryption(mut self) -> Self {
        self.options.require_encryption = true;
        self
    }

    /// The strict form of [`Self::require_encryption`]: in the rooms `rooms` lets through
    /// (asked per event), a message, command or edit without encryption is always dropped,
    /// whatever the store knows of the room. Reactions and redactions count, as there.
    pub fn require_encryption_in(mut self, rooms: Rooms) -> Self {
        self.options.always_encrypted = Some(rooms);
        self
    }

    /// Events of `kind` sent longer ago than `age` are dropped (commands sent while the bot
    /// was down that are stale by now); not one the bot asked for
    /// ([`Inbound::hand_over_again`]).
    pub fn max_age(mut self, kind: Kind, age: Duration) -> Self {
        self.options.max_age.insert(kind, age);
        self
    }

    /// The command of the table named `name` may be `age` old, instead of what
    /// [`Self::max_age`] says for [`Kind::Command`] (one command worth answering late, sent
    /// while the bot was away).
    pub fn max_age_of(mut self, name: &'static str, age: Duration) -> Self {
        self.options.max_age_of.insert(name, age);
        self
    }

    /// Events of `kind` that a recovery reads back ([`Origin::Recovered`]) count at any age;
    /// [`Self::max_age`] holds for the rest. For taps on messages the bot tracks
    /// ([`Self::recover_reactions`]): their buttons still count, however long the bot was away.
    pub fn recovered_at_any_age(mut self, kind: Kind) -> Self {
        self.options.recovered_at_any_age.insert(kind);
        self
    }

    /// Whether what passed the admin console in an admin's direct chat reaches the handlers
    /// (marked [`Event::console`]) whatever [`Rooms`] says; on by default. Off: such events
    /// count only where [`Rooms`] lets them; the console's own commands are answered either
    /// way.
    pub fn console(mut self, on: bool) -> Self {
        self.options.console = on;
        self
    }

    /// The console passes only an admin's `!` text from their direct chat (a command of the
    /// table, or one it does not know) past [`Rooms`]: their other messages, edits and
    /// reactions there count only where [`Rooms`] lets them, as anyone's. For a bot that takes
    /// nothing but commands from that chat.
    pub fn console_commands_only(mut self) -> Self {
        self.options.console_commands_only = true;
        self
    }

    /// After a gap in a room's sync, read the room's events of the gap back (`/messages`) up
    /// to `window` old and hand them on (messages and the reactions, redactions and member
    /// events among them), oldest first, before the newer ones.
    pub fn recover_messages(mut self, window: Duration) -> Self {
        self.options.recover_messages = Some(window);
        self
    }

    /// Catch up on the messages sent while the bot was away, up to `window` back: a message or
    /// edit that first reaches the bot (in a sync, a sync's gap read back with
    /// [`Self::recover_messages`], which this sets to `window`) more than `window` after it was
    /// sent is left alone, and so is an undecryptable event then. Measured when the event first
    /// arrives: a key that comes later, a retry or a restart do not make it older. Reactions,
    /// redactions and member events are not bounded by it.
    pub fn catch_up(mut self, window: Duration) -> Self {
        self.options.catch_up = Some(window);
        self.recover_messages(window)
    }

    /// After a gap in a room's sync, and once at the start, read the reactions on the bot's
    /// `tracked` messages there (`/relations`) and hand on the ones not handled yet. `tracked`
    /// is asked for each room then, from the bot's state as it is at that moment; it should
    /// name only the messages whose reactions the bot still waits for, one request each.
    pub fn recover_reactions<F, Fut>(mut self, tracked: F) -> Self
    where
        F: Fn(OwnedRoomId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Vec<OwnedEventId>> + Send + 'static,
    {
        self.options.recover_reactions = Some(Arc::new(move |room| Box::pin(tracked(room))));
        self
    }

    /// How long an undecryptable event waits for its key; an hour by default.
    pub fn late_decryption_window(mut self, window: Duration) -> Self {
        self.options.late_window = window;
        self
    }

    /// How often a handler sees one event in all when it keeps asking again
    /// ([`Outcome::RetryIn`]); 3 by default.
    pub fn retries(mut self, tries: u32) -> Self {
        self.options.retries = i64::from(tries.max(1));
        self
    }

    /// Events the bot handled before it received through the pipeline (its own register of
    /// seen events, taken over at its move): the ledger counts them as done, so a recovery
    /// after a gap or at the start never hands them over again. Events older than the
    /// ledger's first start are never handed over by a recovery either.
    pub fn handled_before(mut self, events: impl IntoIterator<Item = OwnedEventId>) -> Self {
        self.options
            .handled_before
            .extend(events.into_iter().map(|event| (event, None)));
        self
    }

    /// [`Self::handled_before`] with when the bot's register saw each one: the ledger keeps
    /// them from then ([`Self::keep_handled`]), not from the move.
    pub fn handled_before_at(
        mut self,
        events: impl IntoIterator<Item = (OwnedEventId, SystemTime)>,
    ) -> Self {
        self.options.handled_before.extend(
            events
                .into_iter()
                .map(|(event, seen)| (event, Some(unix(seen)))),
        );
        self
    }

    /// How long the ledger keeps a handled event (seen once more within it, it is left alone);
    /// 30 days by default. A bot that holds its own records of events for less, or promises
    /// to, says so here. A recovery after a gap hands over nothing older than this either.
    pub fn keep_handled(mut self, keep: Duration) -> Self {
        self.options.keep_handled = keep;
        self
    }

    /// Handled events keep nothing but their ID and when they were seen: the room, the time
    /// they were sent and the key session are blanked once an event is finished, and the
    /// ledger overwrites what it deletes (`secure_delete`). For a bot whose events must not
    /// tell who did what when (a chat is a person). While an event is queued, waits for its
    /// key or for a retry, its row holds the room, to fetch it again.
    pub fn keep_ids_only(mut self) -> Self {
        self.options.ids_only = true;
        self
    }

    /// Messages (and, with a table, the text that is none of its commands).
    pub fn on_message<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Said) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.message = Some(handler(f));
        self
    }

    /// The commands of the table ([`Self::commands`]).
    pub fn on_command<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Command) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.command = Some(handler(f));
        self
    }

    pub fn on_edit<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Edit) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.edit = Some(handler(f));
        self
    }

    pub fn on_reaction<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Reaction) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.reaction = Some(handler(f));
        self
    }

    pub fn on_redaction<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Redaction) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.redaction = Some(handler(f));
        self
    }

    /// Membership changes of others (joins, leaves, invites, profile changes).
    pub fn on_member<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Member) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.member = Some(handler(f));
        self
    }

    /// The bot's own events as the server echoes them (its messages' event IDs, its edits).
    /// No other handler sees them.
    pub fn on_own<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, OwnEvent) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.own = Some(handler(f));
        self
    }

    /// Told when an event arrives that cannot be read yet (for the bot's numbers); the event
    /// itself comes to its handler once it can be read. [`Event::raw`] is the encrypted event.
    pub fn on_undecryptable<F, Fut, O>(mut self, f: F) -> Self
    where
        F: Fn(Event, Undecryptable) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: Into<Outcome>,
    {
        self.handlers.undecryptable = Some(handler(f));
        self
    }

    /// The clock the guards and the ledger go by (tests).
    #[cfg(any(test, feature = "testing"))]
    pub fn clock(mut self, clock: impl Fn() -> SystemTime + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Open the ledger and start: from now on every sync response is read, and what the last
    /// run left unfinished is taken up. Call before [`crate::Bot::initial_sync`].
    pub async fn start(self) -> Result<Inbound> {
        let ledger =
            Ledger::open(&self.store.join("inbound.sqlite3"), self.options.ids_only).await?;
        self.start_with(ledger).await
    }

    async fn start_with(mut self, ledger: Ledger) -> Result<Inbound> {
        let own = self
            .client
            .user_id()
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow::anyhow!("the pipeline needs a logged-in client"))?;
        let now = unix((self.clock)());
        #[cfg(test)]
        let created_at = ledger
            .created_at(self.options.ledger_started.map_or(now, unix))
            .await?;
        #[cfg(not(test))]
        let created_at = ledger.created_at(now).await?;
        let before = std::mem::take(&mut self.options.handled_before);
        if !before.is_empty() {
            let added = ledger.handled_before(before, now).await?;
            if added > 0 {
                info!(added, "Took over the events the bot had handled before");
            }
        }
        let updates = self.client.subscribe_to_all_room_updates();
        let (flush_tx, flush_rx) = mpsc::channel(8);
        let core = Arc::new(Core {
            client: self.client,
            own,
            admin: self.admin,
            handlers: self.handlers,
            options: self.options,
            ledger,
            created_at,
            lanes: Mutex::new(HashMap::new()),
            work: Work::default(),
            clock: self.clock,
            backlog: crate::status::queue("inbound"),
            panics: crate::status::gauge("inbound_panics"),
            panics_total: AtomicU64::new(0),
            waiting: crate::status::gauge("inbound_undecrypted"),
            flush: flush_tx,
            retry_wake: Notify::new(),
            tasks: Mutex::new(Vec::new()),
            synced: watch::Sender::new(false),
            caught_up: watch::Sender::new(false),
        });
        core.spawn(Arc::clone(&core).read(updates, flush_rx));
        core.spawn(Arc::clone(&core).catch_up_at_start());
        let started = unix(core.now());
        core.take_up_unfinished(started).await;
        Arc::clone(&core).watch_keys().await;
        core.spawn(Arc::clone(&core).sweep());
        core.spawn(Arc::clone(&core).retry_timer(started));
        if core.options.recover_reactions.is_some() {
            let core = Arc::clone(&core);
            let work = core.start();
            core.clone().spawn(async move {
                let _work = work;
                for room in core.client.joined_rooms() {
                    core.recover_reactions(&room).await;
                }
            });
        }
        let inbound = Inbound { core };
        if let Some(slot) = self.slot {
            if slot.set(inbound.clone()).is_err() {
                warn!("A second inbound pipeline started; the bot's stop drains only the first");
            }
        }
        Ok(inbound)
    }
}

/// A running pipeline. Cheap to clone.
#[derive(Clone)]
pub struct Inbound {
    core: Arc<Core>,
}

impl Inbound {
    /// Resolves once everything read so far is handled (the queues are empty, no handler
    /// runs, no fetch is under way).
    pub async fn settled(&self) {
        self.core.flush().await;
        self.core.work.idle().await;
    }

    /// Whether the pipeline has caught up since its start: a sync response was read after it,
    /// and everything that response and the start's reading back ([`InboundBuilder::recover_reactions`])
    /// brought has been handled. Before that, what people did while the bot was away may not
    /// have reached it yet: a scheduled message that depends on it ("nobody has confirmed
    /// yet") waits until this is true.
    pub fn caught_up(&self) -> bool {
        *self.core.caught_up.borrow()
    }

    /// Resolves once [`Self::caught_up`] is true.
    pub async fn wait_caught_up(&self) {
        let _ = self.core.caught_up.subscribe().wait_for(|done| *done).await;
    }

    /// [`Self::settled`], waiting at most `grace`: whether it got there. Events left are
    /// handled at the next start.
    pub async fn drain(&self, grace: Duration) -> bool {
        tokio::time::timeout(grace, self.settled()).await.is_ok()
    }

    /// Hand `event_id` of `room` to its handler once more, whatever became of it before (an
    /// admin's retry by hand): fetched from the server now (decrypted with the keys there are
    /// now), then queued in its lane as [`Origin::Requested`] through the guards, except
    /// [`InboundBuilder::max_age`], with its retries anew. Returns once it is queued, not
    /// handled: a handler that asks for an event of its own lane must not wait for it.
    pub async fn hand_over_again(&self, room: &Room, event_id: &EventId) -> Result<HandedOver> {
        let core = &self.core;
        let event = tokio::time::timeout(FETCH_TIMEOUT, room.event(event_id, None))
            .await
            .map_err(|_| anyhow::anyhow!("fetching it timed out"))??;
        let (event, what) = match normalise(room, &event, Origin::Requested) {
            Normalised::Ignored => return Ok(HandedOver::NotHandled),
            Normalised::Undecryptable { .. } => return Ok(HandedOver::Undecryptable),
            Normalised::Event(event, what) => (event, what),
        };
        if event.sender == core.own && core.handlers.own.is_none() {
            return Ok(HandedOver::NotHandled);
        }
        let kind = match &what {
            What::Said(_) => Kind::Message,
            What::Edit(_) => Kind::Edit,
            What::Reaction(_) => Kind::Reaction,
            What::Redaction(_) => Kind::Redaction,
            What::Member(_) => Kind::Member,
        };
        let sent = u64::from(event.sent_at.0) / 1000;
        let now = unix(core.now());
        let room_id = room.room_id().to_owned();
        // always the caller's (`Claim::Take`): queued again, so a stop does not lose it
        core.ledger
            .claim(
                &event.event_id,
                &room_id,
                Some(sent),
                Origin::Requested,
                now,
            )
            .await?;
        let key = core.options.lanes.key(&event);
        let work = core.start();
        core.enqueue(key, Job::Event(event, what, work)).await;
        Ok(HandedOver::Queued(kind))
    }

    /// Events taken and not handled yet.
    pub fn backlog(&self) -> usize {
        self.core.work.count()
    }

    /// End the pipeline's tasks now, a running handler included, as the end of the process
    /// would (tests: a restart over the same ledger).
    pub fn abort(&self) {
        let tasks = std::mem::take(&mut *self.core.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            task.abort();
        }
    }
}

/// What [`Inbound::hand_over_again`] did with an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandedOver {
    /// On its way to its handler, in its lane (a message: [`Kind::Message`], whether or not it
    /// is a command).
    Queued(Kind),
    /// It still cannot be read: there is no key for it.
    Undecryptable,
    /// Nothing the pipeline hands on (another type, a redacted event, the bot's own without
    /// [`InboundBuilder::on_own`]).
    NotHandled,
}

/// Work in flight (queued events, running handlers, fetches): counted, so a stop can wait.
#[derive(Default)]
struct Work {
    count: AtomicUsize,
    idle: Notify,
}

struct WorkGuard(Arc<Core>);

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if self.0.work.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.work.idle.notify_waiters();
        }
        self.0.report_backlog();
    }
}

impl Work {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    async fn idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count() == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Core {
    /// Count one piece of work until the guard drops.
    fn start(self: &Arc<Self>) -> WorkGuard {
        self.work.count.fetch_add(1, Ordering::SeqCst);
        self.report_backlog();
        WorkGuard(Arc::clone(self))
    }
}

#[allow(clippy::large_enum_variant)]
enum Job {
    Event(Box<Event>, What, WorkGuard),
    Undecryptable(Box<Event>, Undecryptable, WorkGuard),
}

struct Core {
    client: Client,
    own: OwnedUserId,
    admin: Option<AdminConsole>,
    handlers: Handlers,
    options: Options,
    ledger: Ledger,
    /// The ledger's first start (Unix seconds): a recovery leaves what is older alone.
    created_at: u64,
    lanes: Mutex<HashMap<String, mpsc::Sender<Job>>>,
    work: Work,
    clock: Clock,
    backlog: crate::status::Queue,
    panics: crate::status::Gauge,
    panics_total: AtomicU64,
    waiting: crate::status::Gauge,
    flush: mpsc::Sender<oneshot::Sender<()>>,
    /// A handler asked for a retry: the retry timer looks at the ledger again.
    retry_wake: Notify,
    /// The pipeline's tasks, to end them together ([`Inbound::abort`]).
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// A sync response was read since the start.
    synced: watch::Sender<bool>,
    /// [`Inbound::caught_up`].
    caught_up: watch::Sender<bool>,
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// [`unix`] rounded up: a time not to be early for.
fn unix_ceil(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() + u64::from(d.subsec_nanos() > 0))
}

impl Core {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let handle = tokio::spawn(task).abort_handle();
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    fn now(&self) -> SystemTime {
        (self.clock)()
    }

    fn report_backlog(&self) {
        self.backlog.set(self.work.count() as u64, None);
    }

    /// The reader: every sync response, in order, into the lanes.
    async fn read(
        self: Arc<Self>,
        mut updates: broadcast::Receiver<RoomUpdates>,
        mut flush: mpsc::Receiver<oneshot::Sender<()>>,
    ) {
        loop {
            tokio::select! {
                biased;
                update = updates.recv() => {
                    match update {
                        Ok(update) => self.accept_updates(update).await,
                        Err(broadcast::error::RecvError::Lagged(missed)) => {
                            error!(missed, "The inbound pipeline fell behind the sync: filling in every room");
                            for room in self.client.joined_rooms() {
                                self.fill_gap(&room, None).await;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                    self.synced.send_if_modified(|synced| !std::mem::replace(synced, true));
                }
                Some(done) = flush.recv() => {
                    // what the sync handed over before the flush was asked for
                    while let Ok(update) = updates.try_recv() {
                        self.accept_updates(update).await;
                    }
                    let _ = done.send(());
                }
            }
        }
    }

    /// Once a sync response is read and everything before it is handled (with what the start
    /// read back): [`Inbound::caught_up`].
    async fn catch_up_at_start(self: Arc<Self>) {
        let _ = self.synced.subscribe().wait_for(|synced| *synced).await;
        self.flush().await;
        self.work.idle().await;
        self.caught_up.send_replace(true);
        debug!("The inbound pipeline caught up with what happened while the bot was away");
    }

    async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.flush.send(tx).await.is_ok() {
            let _ = rx.await;
        }
    }

    async fn accept_updates(self: &Arc<Self>, updates: RoomUpdates) {
        for (room_id, update) in updates.joined {
            let Some(room) = self.client.get_room(&room_id) else {
                continue;
            };
            if update.timeline.limited {
                self.fill_gap(&room, update.timeline.prev_batch.clone())
                    .await;
            }
            for event in &update.timeline.events {
                self.accept(&room, event, Origin::Live).await;
            }
        }
    }

    /// One timeline event, from wherever: into the ledger and its lane, or waiting for its key.
    async fn accept(self: &Arc<Self>, room: &Room, event: &TimelineEvent, origin: Origin) {
        let now = unix(self.now());
        match normalise(room, event, origin) {
            Normalised::Ignored => {}
            Normalised::Undecryptable {
                event_id,
                sender,
                sent_at,
                session_id,
            } => {
                if sender.as_deref() == Some(&*self.own)
                    || !matches!(origin, Origin::Live | Origin::Recovered)
                {
                    // still unreadable when fetched again: it keeps waiting
                    return;
                }
                if sent_at.is_some_and(|t| self.too_late(t, origin)) {
                    debug!(%event_id, "Sent longer ago than the bot catches up: left alone");
                    return;
                }
                let room_id = room.room_id().to_owned();
                let sent = sent_at.map(|t| u64::from(t.0) / 1000);
                match self
                    .ledger
                    .undecrypted(&event_id, &room_id, session_id.as_deref(), sent, now)
                    .await
                {
                    Ok(true) => {
                        info!(room_id = %room_id, %event_id, "An event arrived that cannot be read yet; waiting for its key");
                        if self.handlers.undecryptable.is_some() {
                            if let (Some(sender), Some(sent_at)) = (sender, sent_at) {
                                let header = Event {
                                    room: room.clone(),
                                    event_id,
                                    sender,
                                    sent_at,
                                    encryption: None,
                                    origin,
                                    console: false,
                                    raw: event.raw().clone(),
                                };
                                let key = self.options.lanes.key(&header);
                                let work = self.start();
                                self.enqueue(
                                    key,
                                    Job::Undecryptable(
                                        Box::new(header),
                                        Undecryptable { session_id },
                                        work,
                                    ),
                                )
                                .await;
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(e) => error!(%event_id, "The inbound ledger could not be written: {e:#}"),
                }
            }
            Normalised::Event(event, what) => {
                if event.sender == self.own && self.handlers.own.is_none() {
                    return;
                }
                let room_id = room.room_id().to_owned();
                let sent = u64::from(event.sent_at.0) / 1000;
                if origin == Origin::Recovered && sent < self.created_at {
                    // the image before the pipeline's business (handled, or not, then)
                    debug!(event_id = %event.event_id, "Older than the ledger: left alone");
                    return;
                }
                if origin == Origin::Recovered
                    && sent.saturating_add(self.options.keep_handled.as_secs()) < now
                {
                    // the ledger may have forgotten it: handled or not, too old by now
                    debug!(event_id = %event.event_id, "Older than the ledger keeps: left alone");
                    return;
                }
                if matches!(what, What::Said(_) | What::Edit(_))
                    && self.too_late(event.sent_at, origin)
                {
                    debug!(event_id = %event.event_id, "Sent longer ago than the bot catches up: left alone");
                    return;
                }
                match self
                    .ledger
                    .claim(&event.event_id, &room_id, Some(sent), origin, now)
                    .await
                {
                    Ok(Claim::Take) => {
                        let key = self.options.lanes.key(&event);
                        let work = self.start();
                        self.enqueue(key, Job::Event(event, what, work)).await;
                    }
                    Ok(Claim::Seen) => {
                        debug!(event_id = %event.event_id, ?origin, "Seen before");
                    }
                    Err(e) => {
                        // without the ledger, at most once is the safe side (as the sync was)
                        error!(event_id = %event.event_id, "The inbound ledger could not be read: {e:#}");
                    }
                }
            }
        }
    }

    /// Whether an event sent at `sent` and arriving now as `origin` is later than the bot
    /// catches up ([`InboundBuilder::catch_up`]): only on its first arrival.
    fn too_late(&self, sent: MilliSecondsSinceUnixEpoch, origin: Origin) -> bool {
        let Some(window) = self.options.catch_up else {
            return false;
        };
        let sent = sent.to_system_time().unwrap_or(UNIX_EPOCH);
        matches!(origin, Origin::Live | Origin::Recovered)
            && self.now().duration_since(sent).unwrap_or_default() > window
    }

    async fn enqueue(self: &Arc<Self>, key: String, mut job: Job) {
        loop {
            let sender = {
                let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
                lanes
                    .entry(key.clone())
                    .or_insert_with(|| {
                        let (tx, rx) = mpsc::channel(self.options.lane_capacity);
                        self.spawn(Arc::clone(self).lane(key.clone(), rx));
                        tx
                    })
                    .clone()
            };
            match sender.send(job).await {
                Ok(()) => return,
                // the lane just ended: a new one
                Err(mpsc::error::SendError(back)) => {
                    let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
                    if lanes.get(&key).is_some_and(|s| s.same_channel(&sender)) {
                        lanes.remove(&key);
                    }
                    job = back;
                }
            }
        }
    }

    async fn lane(self: Arc<Self>, key: String, mut rx: mpsc::Receiver<Job>) {
        loop {
            match tokio::time::timeout(LANE_IDLE, rx.recv()).await {
                Ok(Some(job)) => self.run(job).await,
                Ok(None) => return,
                Err(_) => {
                    {
                        let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
                        if !rx.is_empty() {
                            continue;
                        }
                        lanes.remove(&key);
                    }
                    // a send that got its sender before the removal still lands here
                    rx.close();
                    while let Some(job) = rx.recv().await {
                        self.run(job).await;
                    }
                    return;
                }
            }
        }
    }

    async fn run(self: &Arc<Self>, job: Job) {
        match job {
            Job::Event(event, what, _work) => {
                let event_id = event.event_id.clone();
                let outcome = self.caught(self.guarded(*event, what)).await;
                self.finish(&event_id, outcome).await;
            }
            Job::Undecryptable(event, what, _work) => {
                if let Some(handler) = &self.handlers.undecryptable {
                    self.caught(handler(*event, what)).await;
                }
            }
        }
    }

    /// A handler's future, a panic in it counted instead of ending the lane.
    async fn caught(&self, fut: impl Future<Output = Outcome>) -> Outcome {
        match AssertUnwindSafe(fut).catch_unwind().await {
            Ok(outcome) => outcome,
            Err(_) => {
                let total = self.panics_total.fetch_add(1, Ordering::SeqCst) + 1;
                self.panics.set(total as f64);
                error!("An event handler panicked; going on with the next event");
                Outcome::Done
            }
        }
    }

    async fn finish(&self, event_id: &OwnedEventId, outcome: Outcome) {
        let written = match outcome {
            Outcome::Done => self.ledger.done(event_id).await,
            Outcome::RetryIn(after) => {
                // never early: rounded up to the ledger's second (at once stays at once)
                let now = self.now();
                let due = if after.is_zero() {
                    unix(now)
                } else {
                    unix_ceil(now + after)
                };
                match self.ledger.retry(event_id, due, self.options.retries).await {
                    Ok(true) => {
                        self.retry_wake.notify_one();
                        Ok(())
                    }
                    Ok(false) => {
                        warn!(%event_id, "A handler asked for an event again too often; giving it up");
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
        };
        if let Err(e) = written {
            error!(%event_id, "The inbound ledger could not be written: {e:#}");
        }
    }

    /// The guards, then the bot's handler.
    async fn guarded(self: &Arc<Self>, mut event: Event, what: What) -> Outcome {
        if event.room.state() != RoomState::Joined {
            return Outcome::Done;
        }
        if event.sender == self.own {
            return match &self.handlers.own {
                Some(own) => own(event, what.into()).await,
                None => Outcome::Done,
            };
        }
        if let Some(admin) = &self.admin {
            let everything = !self.options.console_commands_only;
            match &what {
                What::Said(said) if said.is_text() && said.raw_body().trim().starts_with('!') => {
                    match admin
                        .handle_text(
                            &event.room,
                            &event.sender,
                            said.raw_body(),
                            event.encryption.as_deref(),
                        )
                        .await
                    {
                        Dispatch::Handled => return Outcome::Done,
                        Dispatch::AdminDm => event.console = true,
                        Dispatch::Continue => {}
                        Dispatch::Later => return Outcome::RetryIn(crate::private::ASK_AGAIN),
                    }
                }
                What::Said(_) | What::Edit(_) if everything && admin.is_admin_dm(&event.room) => {
                    match admin
                        .console(&event.room, &event.sender, event.encryption.as_deref())
                        .await
                    {
                        Some(console) => event.console = console,
                        None => return Outcome::RetryIn(crate::private::ASK_AGAIN),
                    }
                }
                What::Reaction(_) if everything && admin.is_admin_dm(&event.room) => {
                    match admin
                        .console_reaction(&event.room, &event.sender, event.encryption.as_deref())
                        .await
                    {
                        Some(console) => event.console = console,
                        None => return Outcome::RetryIn(crate::private::ASK_AGAIN),
                    }
                }
                _ => {}
            }
        }
        if !self.options.console {
            event.console = false;
        }

        let (kind, what) = self.classify(&event, what);
        let own_age = match &what {
            Classified::Command(Command {
                call: Call::Run { spec, .. },
                ..
            }) => self.options.max_age_of.get(spec.name),
            _ => None,
        };
        if let Some(max) = own_age
            .or_else(|| self.options.max_age.get(&kind))
            .filter(|_| event.origin != Origin::Requested)
            .filter(|_| {
                !(event.origin == Origin::Recovered
                    && self.options.recovered_at_any_age.contains(&kind))
            })
        {
            let sent = event.sent_at.to_system_time().unwrap_or(UNIX_EPOCH);
            if self.now().duration_since(sent).unwrap_or_default() > *max {
                info!(room_id = %event.room.room_id(), event_id = %event.event_id, ?kind,
                    "Ignoring an event older than its kind may be");
                return Outcome::Done;
            }
        }
        if matches!(kind, Kind::Message | Kind::Command | Kind::Edit)
            && event.encryption.is_none()
            && ((self.options.require_encryption && event.room_is_encrypted())
                || match &self.options.always_encrypted {
                    Some(rooms) => rooms.allow(&event, kind, call_of(&what)).await,
                    None => false,
                })
        {
            info!(room_id = %event.room.room_id(), event_id = %event.event_id,
                "Ignoring an unencrypted message where encryption is required");
            return Outcome::Done;
        }
        if !event.console && !self.options.rooms.allow(&event, kind, call_of(&what)).await {
            return Outcome::Done;
        }

        let handlers = &self.handlers;
        match what {
            Classified::Command(command) => match &handlers.command {
                Some(h) => h(event, command).await,
                None => Outcome::Done,
            },
            Classified::What(What::Said(said)) => match &handlers.message {
                Some(h) => h(event, said).await,
                None => Outcome::Done,
            },
            Classified::What(What::Edit(edit)) => match &handlers.edit {
                Some(h) => h(event, edit).await,
                None => Outcome::Done,
            },
            Classified::What(What::Reaction(reaction)) => match &handlers.reaction {
                Some(h) => h(event, reaction).await,
                None => Outcome::Done,
            },
            Classified::What(What::Redaction(redaction)) => match &handlers.redaction {
                Some(h) => h(event, redaction).await,
                None => Outcome::Done,
            },
            Classified::What(What::Member(member)) => match &handlers.member {
                Some(h) => h(event, member).await,
                None => Outcome::Done,
            },
        }
    }

    fn classify(&self, event: &Event, what: What) -> (Kind, Classified) {
        match what {
            What::Said(said) => {
                if let (Some(table), true) = (&self.options.commands, said.is_text()) {
                    let is_admin = || {
                        event.console
                            || self
                                .admin
                                .as_ref()
                                .is_some_and(|admin| admin.is_admin(&event.sender))
                    };
                    let mut parts = Vec::new();
                    for (n, text) in table.split(said.raw_body()).into_iter().enumerate() {
                        let call = match table.read_as(&text, is_admin) {
                            Parsed::Run(invocation) => Call::Run {
                                spec: invocation.spec,
                                word: invocation.word.to_owned(),
                                rest: invocation.rest.to_owned(),
                            },
                            Parsed::Refused(spec) => Call::Refused(spec),
                            Parsed::Unknown(word) => Call::Unknown(word.to_owned()),
                            Parsed::NotOurs if n == 0 && table.first_decides() => break,
                            Parsed::NotOurs => continue,
                        };
                        parts.push(Part {
                            call,
                            text: text.into_owned(),
                        });
                    }
                    let mut parts = parts.into_iter();
                    if let Some(Part { call, text }) = parts.next() {
                        let more = parts.collect();
                        return (
                            Kind::Command,
                            Classified::Command(Command {
                                call,
                                said,
                                text,
                                more,
                            }),
                        );
                    }
                }
                (Kind::Message, Classified::What(What::Said(said)))
            }
            What::Edit(x) => (Kind::Edit, Classified::What(What::Edit(x))),
            What::Reaction(x) => (Kind::Reaction, Classified::What(What::Reaction(x))),
            What::Redaction(x) => (Kind::Redaction, Classified::What(What::Redaction(x))),
            What::Member(x) => (Kind::Member, Classified::What(What::Member(x))),
        }
    }

    // ── Gaps ──────────────────────────────────────────────────────────────────

    /// A gap in `room` before `prev_batch` (none: the newest events): what the bot asked for.
    async fn fill_gap(self: &Arc<Self>, room: &Room, prev_batch: Option<String>) {
        if let Some(window) = self.options.recover_messages {
            info!(room_id = %room.room_id(), "A gap in the sync: reading the room's newest events back");
            let cutoff = self.now() - window;
            let mut found = Vec::new();
            let mut from = prev_batch;
            'pages: for _ in 0..MAX_PAGES {
                let mut options = MessagesOptions::backward().from(from.as_deref());
                options.limit = UInt::from(50u32);
                let page = match tokio::time::timeout(FETCH_TIMEOUT, room.messages(options)).await {
                    Ok(Ok(page)) => page,
                    Ok(Err(e)) => {
                        warn!(room_id = %room.room_id(), "Could not read the gap back: {e}");
                        break;
                    }
                    Err(_) => {
                        warn!(room_id = %room.room_id(), "Reading the gap back timed out");
                        break;
                    }
                };
                for event in page.chunk {
                    let sent = event
                        .timestamp()
                        .and_then(|t| t.to_system_time())
                        .unwrap_or(UNIX_EPOCH);
                    if sent < cutoff {
                        break 'pages;
                    }
                    if let Some(id) = event.event_id() {
                        if self.ledger.knows(&id.to_owned()).await.unwrap_or(false) {
                            break 'pages;
                        }
                    }
                    found.push(event);
                }
                match page.end {
                    Some(end) => from = Some(end),
                    None => break,
                }
            }
            for event in found.iter().rev() {
                self.accept(room, event, Origin::Recovered).await;
            }
        }
        self.recover_reactions(room).await;
    }

    /// The reactions on the bot's tracked messages in `room`, from the server.
    async fn recover_reactions(self: &Arc<Self>, room: &Room) {
        let Some(tracked) = &self.options.recover_reactions else {
            return;
        };
        for target in tracked(room.room_id().to_owned()).await {
            let mut from = None;
            let mut found = Vec::new();
            for _ in 0..MAX_PAGES {
                let options = RelationsOptions {
                    from: from.clone(),
                    include_relations: IncludeRelations::RelationsOfTypeAndEventType(
                        RelationType::Annotation,
                        TimelineEventType::Reaction,
                    ),
                    limit: Some(UInt::from(50u32)),
                    ..Default::default()
                };
                let page = match tokio::time::timeout(
                    FETCH_TIMEOUT,
                    room.relations(target.clone(), options),
                )
                .await
                {
                    Ok(Ok(page)) => page,
                    // a tracked message somebody deleted since: nothing to read back, and
                    // nothing to warn about at every start
                    Ok(Err(e))
                        if matches!(e.client_api_error_kind(), Some(ErrorKind::NotFound)) =>
                    {
                        debug!(room_id = %room.room_id(), event_id = %target, "No reactions to read back: the message is gone");
                        break;
                    }
                    Ok(Err(e)) => {
                        warn!(room_id = %room.room_id(), event_id = %target, "Could not read the reactions back: {e}");
                        break;
                    }
                    Err(_) => {
                        warn!(room_id = %room.room_id(), event_id = %target, "Reading the reactions back timed out");
                        break;
                    }
                };
                found.extend(page.chunk);
                match page.next_batch_token {
                    Some(next) => from = Some(next),
                    None => break,
                }
            }
            // the server sends the newest first
            for event in found.iter().rev() {
                self.accept(room, event, Origin::Recovered).await;
            }
        }
    }

    // ── Fetched again: unfinished, late decrypted, retried ────────────────────

    /// Fetch `event_id` in `room` and hand it on as `origin`, in a task of its own.
    fn refetch(self: &Arc<Self>, room_id: OwnedRoomId, event_id: OwnedEventId, origin: Origin) {
        let core = Arc::clone(self);
        let work = self.start();
        self.spawn(async move {
            let _work = work;
            let Some(room) = core.client.get_room(&room_id) else {
                return;
            };
            match tokio::time::timeout(FETCH_TIMEOUT, room.event(&event_id, None)).await {
                Ok(Ok(event)) => core.accept(&room, &event, origin).await,
                Ok(Err(e)) => {
                    warn!(%room_id, %event_id, ?origin, "Could not fetch an event again: {e}")
                }
                Err(_) => warn!(%room_id, %event_id, ?origin, "Fetching an event again timed out"),
            }
        });
    }

    /// What the last run took and did not finish, and the retries that are due by `now`.
    async fn take_up_unfinished(self: &Arc<Self>, now: u64) {
        match self.ledger.pending("queued", 0).await {
            Ok(rows) => {
                if !rows.is_empty() {
                    info!(
                        count = rows.len(),
                        "Taking up the events the last run did not finish"
                    );
                }
                for row in rows {
                    self.refetch(row.room_id, row.event_id, Origin::Resumed);
                }
            }
            Err(e) => error!("The inbound ledger could not be read: {e:#}"),
        }
        self.due_retries(now).await;
    }

    /// The retries due by `now` (Unix seconds), fetched again.
    async fn due_retries(self: &Arc<Self>, now: u64) {
        match self.ledger.pending("retry", now).await {
            Ok(rows) => {
                for row in rows {
                    self.refetch(row.room_id, row.event_id, Origin::Retry);
                }
            }
            Err(e) => error!("The inbound ledger could not be read: {e:#}"),
        }
    }

    /// Room keys as they arrive: the events that waited for them.
    async fn watch_keys(self: Arc<Self>) {
        let Some(keys) = self.client.encryption().room_keys_received_stream().await else {
            return;
        };
        let core = Arc::clone(&self);
        core.spawn(async move {
            tokio::pin!(keys);
            while let Some(update) = keys.next().await {
                match update {
                    Ok(infos) => {
                        for info in infos {
                            match self
                                .ledger
                                .waiting_for(&info.room_id, &info.session_id)
                                .await
                            {
                                Ok(rows) => {
                                    for row in rows {
                                        self.refetch(
                                            row.room_id,
                                            row.event_id,
                                            Origin::LateDecrypted,
                                        );
                                    }
                                }
                                Err(e) => error!("The inbound ledger could not be read: {e:#}"),
                            }
                        }
                    }
                    // missed some: try every waiting event
                    Err(_) => self.try_undecrypted().await,
                }
            }
        });
    }

    async fn try_undecrypted(self: &Arc<Self>) {
        if let Ok(rows) = self.ledger.pending("undecrypted", 0).await {
            for row in rows {
                self.refetch(row.room_id, row.event_id, Origin::LateDecrypted);
            }
        }
    }

    /// Every few minutes: undecryptable events tried again (a key from a backup, a missed
    /// notice), expired ones and old rows tidied.
    async fn sweep(self: Arc<Self>) {
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            self.tidy().await;
            self.try_undecrypted().await;
        }
    }

    /// Retries when they fall due: asleep until the next one the ledger holds (across a
    /// restart too), woken when a handler asks for one, and every [`RETRY_CHECK`] at the
    /// latest. `fired`: up to when retries were taken already.
    async fn retry_timer(self: Arc<Self>, mut fired: u64) {
        loop {
            let wait = match self.ledger.next_due(fired).await {
                Ok(Some(due)) => (UNIX_EPOCH + Duration::from_secs(due))
                    .duration_since(self.now())
                    .unwrap_or_default()
                    .min(RETRY_CHECK),
                Ok(None) => RETRY_CHECK,
                Err(e) => {
                    error!("The inbound ledger could not be read: {e:#}");
                    RETRY_CHECK
                }
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.retry_wake.notified() => {}
            }
            fired = unix(self.now());
            self.due_retries(fired).await;
        }
    }

    async fn tidy(&self) {
        let now = self.now();
        match self
            .ledger
            .tidy(
                unix(now - self.options.late_window),
                now.checked_sub(self.options.keep_handled).map_or(0, unix),
            )
            .await
        {
            Ok(waiting) => self.waiting.set(waiting as f64),
            Err(e) => error!("The inbound ledger could not be tidied: {e:#}"),
        }
    }
}

enum Classified {
    Command(Command),
    What(What),
}

fn call_of(what: &Classified) -> Option<&Call> {
    match what {
        Classified::Command(command) => Some(&command.call),
        Classified::What(_) => None,
    }
}

#[cfg(test)]
impl InboundBuilder {
    pub(crate) fn ledger_started(mut self, at: SystemTime) -> Self {
        self.options.ledger_started = Some(at);
        self
    }

    pub(crate) fn lane_capacity(mut self, events: usize) -> Self {
        self.options.lane_capacity = events;
        self
    }
}

#[cfg(test)]
impl Inbound {
    pub(crate) fn ledger(&self) -> &Ledger {
        &self.core.ledger
    }

    /// The lanes open now.
    pub(crate) fn lanes_open(&self) -> usize {
        self.core
            .lanes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub(crate) async fn tidy_now(&self) {
        self.core.tidy().await;
    }

    pub(crate) async fn retry_due_now(&self) {
        self.core.due_retries(unix(self.core.now())).await;
    }

    pub(crate) async fn try_undecrypted_now(&self) {
        self.core.try_undecrypted().await;
    }
}
