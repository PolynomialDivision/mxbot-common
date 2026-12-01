//! Live messages: messages of the bot's that are edited in place as what they show changes (a
//! reminder that says who is done, a task's card, a screen in a private chat).
//!
//! * The bot keeps where each live message is, in its own state and format, and says what
//!   each one shows from that state: its [`Source`]. A live message has a name of the bot's
//!   (`"reminder:2026-12-01"`, `"card:17"`) and is in one room; the same name may be in
//!   several rooms.
//! * [`Live::show`] posts a live message that is not there yet, or edits the one that is;
//!   [`Live::update`] only edits; [`Live::show_anew`] posts it again (and takes the old one
//!   away, if asked); [`Live::show_as`] does either as [`Show`] says (a post with the
//!   transaction ID of the bot's own outbox row) and says whether it went out. Both queue a row in an outbox ([`crate::outbox`]) and try to
//!   deliver it right away. What a row sends is rendered when it goes out, from the newest
//!   state ([`Source::render`]), not from the state when the change was asked for. A post or
//!   an edit that is due while the homeserver is away goes out when it is back, also after a
//!   restart, and once (each row keeps its transaction ID); in a room one row goes after the
//!   other, so an edit never overtakes the one before it, and an edit asked for while another
//!   still waits is that one.
//! * An edit is not sent when the text is what the message shows already (a digest of the
//!   last text per message, in memory: after a restart the first edit goes out, unless the
//!   bot says what the message shows, [`Live::know_shown`]). Edits notify nobody unless the
//!   view says so ([`View::notify`]).
//! * Buttons: a post gets its view's reaction buttons ([`crate::reaction::seed`], keys from
//!   the row, so a restart adds none twice); an edit whose view has other buttons than the
//!   message brings them in line ([`crate::reaction::align`]). What [`Live`] knows of the
//!   buttons is in memory: after a restart it leaves them as they are until it is told
//!   ([`Live::know_buttons`], from a bot that keeps them) or posts the message anew. With
//!   [`Live::reading_buttons_back`] the buttons are read from the server before they are
//!   brought in line (what it knows is the fallback); [`View::reading_buttons_back`] does it
//!   for the edits of one view only.
//! * The bot hears what was sent ([`Source::posted`], [`Source::edited`],
//!   [`Source::buttons_placed`], to keep the events, e.g. to take them away later) and when a
//!   message shows what it rendered, and whether with all its buttons ([`Source::showing`]).
//! * An edit the server refuses for good: with [`Live::reposting_refused_edits`] the message
//!   is posted anew instead.
//! * [`Given`] with [`Live::given`] and [`Live::edit_to`]: for a bot that says with each change
//!   what a message it keeps is to show (a countdown, a warning), no [`Source`] of its own.
//! * [`Live::tracked`]: the live messages of a room that take taps, for the inbound
//!   pipeline's [`crate::dispatch::InboundBuilder::recover_reactions`].
//! * [`Live::reconcile`] (at the start, for a bot that wants it): what each live message shows
//!   on the server (its newest edit) is compared with what it should show, and edited where it
//!   differs; the ones that are gone are returned, the bot decides about them.
//!   [`Live::reconcile_where`] does that for the ones the bot picks.
//!
//! A bot whose outbox has rows of its own too shares it: [`Live::new`] on that outbox, and
//! [`Live::sent_by`] the bot's one [`Sender`], which hands the rows [`Live::owns`] to [`Live`]
//! (a [`Sender`] itself) and sends its own. Every round, also the one a show starts, then goes
//! through the bot's sender: [`Live`] never sends or gives up a row of the bot's. Such a bot
//! may queue a live message's post ([`post_row`], under a key of its own) and its edits
//! ([`edit_row`]) itself, in the transaction that decided them.
//!
//! What is on disk: the outbox's rows, which hold a live message's name and room, never its
//! text (rows are rendered when they go out); a sent row is kept as long as the outbox keeps
//! sent rows ([`crate::outbox::Policy::keep_sent`], or not at all:
//! [`crate::outbox::Policy::forget_done`]). With [`crate::outbox::memory::MemoryStore`]
//! nothing is on disk.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::Duration,
};

use anyhow::Result;
use matrix_sdk::{
    ruma::{api::error::ErrorKind, EventId, OwnedEventId, OwnedRoomId, RoomId, TransactionId},
    Client, Room, RoomState,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::{
    format::{Message, Notify},
    outbox::{
        json::JsonStore, memory::MemoryStore, Outbox, Outgoing, Policy, Round, Row, Sender, Sent,
        State, Store,
    },
    reaction::{self, Buttons},
    send::{self, classify_error, Retry, SendKey},
};

#[cfg(test)]
mod tests;

/// What a live message goes out as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Posted as a new message.
    Post,
    /// An edit of the message that is there.
    Edit,
}

/// How [`Live::show_as`] shows a live message.
#[derive(Clone, Debug, Default)]
pub struct Show {
    anew: bool,
    remove_old: bool,
    key: Option<SendKey>,
}

impl Show {
    /// Posted anew instead of edited ([`Live::show_anew`]); with `remove_old` the one there now
    /// is redacted once the new one is out.
    pub fn anew(remove_old: bool) -> Self {
        Self {
            anew: true,
            remove_old,
            key: None,
        }
    }

    /// A post goes with `key`'s transaction ID (the bot's own outbox row's, so a retry of that
    /// row after a restart is the same event); its buttons with parts of it. An edit has its
    /// own.
    pub fn keyed(mut self, key: SendKey) -> Self {
        self.key = Some(key);
        self
    }
}

/// A live message that is there: its name, room and event, as the bot keeps them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub id: String,
    pub room: OwnedRoomId,
    pub event: OwnedEventId,
    /// Whether people's reactions on it count (it has buttons that work): read back after a
    /// gap ([`Live::tracked`]).
    pub taps: bool,
}

impl Shown {
    pub fn new(id: impl Into<String>, room: &RoomId, event: &EventId) -> Self {
        Self {
            id: id.into(),
            room: room.to_owned(),
            event: event.to_owned(),
            taps: false,
        }
    }

    /// People's reactions on it count.
    pub fn taps(mut self) -> Self {
        self.taps = true;
        self
    }
}

/// What a live message shows: its message (without relation; the edit is made by
/// [`Live`]), its reaction buttons, and whom an edit notifies.
#[derive(Clone, Debug)]
pub struct View {
    message: Message,
    buttons: Vec<String>,
    notify: Notify,
    edit_key: Option<SendKey>,
    read_back: bool,
}

impl View {
    /// `message`, no buttons, edits notify nobody.
    pub fn new(message: Message) -> Self {
        Self {
            message,
            buttons: Vec::new(),
            notify: Notify::Nobody,
            edit_key: None,
            read_back: false,
        }
    }

    /// An edit to this view reads the buttons under the message from the server first, as
    /// [`Live::reading_buttons_back`] does for every edit: for a view whose buttons differ
    /// from the message's and must come in line also after a restart (a message whose buttons
    /// go once what they are for is over).
    pub fn reading_buttons_back(mut self) -> Self {
        self.read_back = true;
        self
    }

    /// Reaction buttons under it, in this order.
    pub fn buttons<K: AsRef<str>>(mut self, keys: &[K]) -> Self {
        self.buttons = keys.iter().map(|k| k.as_ref().to_owned()).collect();
        self
    }

    /// Whom an edit to this view notifies ([`Notify::Nobody`] unless set).
    pub fn notify(mut self, notify: Notify) -> Self {
        self.notify = notify;
        self
    }

    pub fn message(&self) -> &Message {
        &self.message
    }

    /// An edit to this view goes with `key`'s transaction ID instead of its row's: for a bot
    /// whose edits were keyed by their text, so that the same edit after a restart is the same
    /// event on the server, as before.
    pub fn edit_key(mut self, key: SendKey) -> Self {
        self.edit_key = Some(key);
        self
    }
}

/// What became of a live message's edit in a room ([`Live::update_everywhere`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edited {
    /// It went out, or the message showed it already.
    Out,
    /// It waits for the server (or for the room).
    Waiting,
    /// The server says the message is not there (`M_NOT_FOUND`): given up.
    Gone,
    /// Given up for another reason.
    GivenUp,
}

/// The bot's side of its live messages: where they are and what they show, from its own
/// state. Called while a row goes out, so it must not wait for something that waits for
/// [`Live`] (the bot does not hold its own state's lock while it calls [`Live::show`]).
pub trait Source: Send + Sync + 'static {
    /// The live messages that are there now.
    fn shown(&self) -> impl Future<Output = Vec<Shown>> + Send;

    /// What the live message `id` in `room` shows now, as a post or as an edit; `None`: it is
    /// not shown any more (not posted, not edited).
    fn render(
        &self,
        id: &str,
        room: &RoomId,
        purpose: Purpose,
    ) -> impl Future<Output = Option<View>> + Send;

    /// [`Self::render`], or not yet: `Err(reason)` when the bot cannot say now whether the
    /// message may go out at all (a check it makes against the server got no answer). The post
    /// or edit then waits and is tried again later, as a send the server may get over
    /// ([`crate::outbox::Sent::Later`]); it is not dropped. By default what [`Self::render`]
    /// says.
    fn render_or_wait(
        &self,
        id: &str,
        room: &RoomId,
        purpose: Purpose,
    ) -> impl Future<Output = Result<Option<View>, String>> + Send {
        async move { Ok(self.render(id, room, purpose).await) }
    }

    /// `id` was posted into `room` as `event`: keep it (from now on [`Self::shown`] names
    /// it). After a restart that cut this off it is called again for the same event.
    fn posted(&self, id: &str, room: &RoomId, event: &EventId) -> impl Future<Output = ()> + Send;

    /// The bot's buttons under `event` (the live message `id` in `room`) are `buttons` now,
    /// after a post or an edit to other buttons: for a bot that keeps them (to take them back
    /// itself, or to tell [`Live::know_buttons`] after a restart). Nothing by default.
    fn buttons_placed(
        &self,
        id: &str,
        room: &RoomId,
        event: &EventId,
        buttons: &Buttons,
    ) -> impl Future<Output = ()> + Send {
        let _ = (id, room, event, buttons);
        async {}
    }

    /// `event` (the live message `id` in `room`) was edited by the event `edit`: for a bot that
    /// keeps every event it sent (to take them away later). Nothing by default.
    fn edited(
        &self,
        id: &str,
        room: &RoomId,
        event: &EventId,
        edit: &EventId,
    ) -> impl Future<Output = ()> + Send {
        let _ = (id, room, event, edit);
        async {}
    }

    /// `event` (the live message `id` in `room`) shows what [`Self::render`] gave last, posted
    /// or edited (or it showed it already); `complete`: with all of the view's buttons. Not
    /// called when it could not be shown. Nothing by default.
    fn showing(
        &self,
        id: &str,
        room: &RoomId,
        event: &EventId,
        complete: bool,
    ) -> impl Future<Output = ()> + Send {
        let _ = (id, room, event, complete);
        async {}
    }
}

/// A [`Source`] for a bot that says with each change what its message is to show, where
/// ([`Live::edit_to`]): it keeps where its messages are itself (a countdown in a round, a warning
/// in its database), and the view here only until its edit is out or given up. Posting stays
/// with the bot. In memory.
#[derive(Clone, Default)]
pub struct Given(Arc<StdMutex<GivenViews>>);

/// Each room's event of a live message and its view there.
pub type Views = Vec<(OwnedRoomId, OwnedEventId, View)>;

#[derive(Default)]
struct GivenViews {
    /// id → (when it was given, its views)
    views: HashMap<String, (u64, Views)>,
    given: u64,
}

impl Given {
    fn set(&self, id: &str, views: Views) -> u64 {
        let mut given = self.0.lock().expect("live given");
        given.given += 1;
        let at = given.given;
        given.views.insert(id.to_owned(), (at, views));
        at
    }

    /// Forget `id`'s views if they are still the ones given at `at`.
    fn forget(&self, id: &str, at: u64) {
        let mut given = self.0.lock().expect("live given");
        if given.views.get(id).is_some_and(|(set, _)| *set == at) {
            given.views.remove(id);
        }
    }
}

impl Source for Given {
    async fn shown(&self) -> Vec<Shown> {
        let given = self.0.lock().expect("live given");
        given
            .views
            .iter()
            .flat_map(|(id, (_, views))| {
                views
                    .iter()
                    .map(|(room, event, _)| Shown::new(id.clone(), room, event))
            })
            .collect()
    }

    async fn render(&self, id: &str, room: &RoomId, purpose: Purpose) -> Option<View> {
        if purpose == Purpose::Post {
            return None;
        }
        let given = self.0.lock().expect("live given");
        let (_, views) = given.views.get(id)?;
        let (_, _, view) = views.iter().find(|(r, _, _)| r == room)?;
        Some(view.clone())
    }

    async fn posted(&self, _id: &str, _room: &RoomId, _event: &EventId) {}
}

impl Live<Given, MemoryStore> {
    /// Messages the bot edits by handing over what they show ([`Self::edit_to`]): nothing on
    /// disk, each edit tried once (with the port's retries), since the bot's next change is
    /// the next try. The queue `name` in the status file.
    pub fn given(name: &str, client: Client) -> Self {
        let policy = Policy {
            max_attempts: Some(1),
            forget_done: true,
            ..Policy::default()
        };
        let outbox = Outbox::new(name, MemoryStore::default()).with_policy(policy);
        Self::new(client, Given::default(), outbox)
    }
}

impl<S: Store> Live<Given, S> {
    /// The live message `id` is to show each view in its room, under its event: edited (in
    /// order, not at all where it shows that text already), and what became of each edit
    /// ([`Self::update_everywhere`]). A room the bot is not in is left out.
    pub async fn edit_to(&self, id: &str, views: Views) -> Result<Vec<(OwnedRoomId, Edited)>> {
        let at = self.inner.source.set(id, views);
        let edited = self.update_everywhere(id).await;
        let waits = match &edited {
            Ok(edited) => edited.iter().any(|(_, e)| *e == Edited::Waiting),
            Err(_) => false,
        };
        if !waits {
            self.inner.source.forget(id, at);
        }
        edited
    }
}

/// What [`Live`] knows of a message it posted or edited (in memory only).
#[derive(Clone, Debug, Default)]
struct Seen {
    /// The digest of what it shows.
    digest: Option<[u8; 32]>,
    /// The bot's buttons under it.
    buttons: Option<Buttons>,
}

/// The bot's live messages (see the module docs). Cheap to clone.
pub struct Live<R: Source, S: Store = JsonStore> {
    inner: Arc<Inner<R, S>>,
}

impl<R: Source, S: Store> Clone for Live<R, S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Inner<R, S: Store> {
    client: Client,
    source: R,
    outbox: Outbox<S>,
    /// One round of the outbox at a time.
    delivering: Mutex<()>,
    seen: StdMutex<HashMap<(OwnedRoomId, OwnedEventId), Seen>>,
    /// What a post that went out showed, until its follow-up (the buttons, [`Source::posted`]).
    posting: StdMutex<HashMap<String, Posted>>,
    /// Buttons are read from the server before they are brought in line.
    read_back: AtomicBool,
    /// An edit refused for good is posted anew.
    repost_refused: AtomicBool,
    /// A row was queued during a round: another round follows.
    again: AtomicBool,
    /// The row of an edit refused for good → the row of the post instead.
    reposts: StdMutex<HashMap<String, String>>,
    /// The bot's rounds of the outbox it shares ([`Live::sent_by`]).
    rounds: OnceLock<Rounds>,
    /// The rows of edits in the round under way whose message the server said was not there
    /// (emptied after each round).
    gone: StdMutex<HashSet<String>>,
}

/// A round of a shared outbox through the bot's sender.
type Rounds = Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Round>> + Send>> + Send + Sync>;

/// What a post showed: its digest and its buttons.
type Posted = (Option<[u8; 32]>, Vec<String>);

/// The prefix of the outbox keys of live messages.
const PREFIX: &str = "live:";

impl<R: Source> Live<R, JsonStore> {
    /// Live messages with their own outbox in the JSON file `path` (shown in the status file
    /// as the queue `name`); rows a stop interrupted go again ([`Outbox::reconcile`]).
    pub async fn open(
        name: &str,
        client: Client,
        source: R,
        path: impl Into<PathBuf>,
    ) -> Result<Self> {
        let outbox = Outbox::new(name, JsonStore::open(path)?);
        outbox.reconcile().await?;
        Ok(Self::new(client, source, outbox))
    }
}

impl<R: Source, S: Store> Live<R, S> {
    /// Live messages that go out through `outbox` (a bot that delivers it itself hands the
    /// rows [`Self::owns`] to this [`Sender`]).
    pub fn new(client: Client, source: R, outbox: Outbox<S>) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                source,
                outbox,
                delivering: Mutex::new(()),
                seen: StdMutex::new(HashMap::new()),
                posting: StdMutex::new(HashMap::new()),
                read_back: AtomicBool::new(false),
                repost_refused: AtomicBool::new(false),
                again: AtomicBool::new(false),
                reposts: StdMutex::new(HashMap::new()),
                rounds: OnceLock::new(),
                gone: StdMutex::new(HashSet::new()),
            }),
        }
    }

    /// With every edit, and before the buttons under a message are brought in line, they are
    /// read from the server ([`reaction::collect`]): a button whose redaction is still
    /// waiting, or one a crash kept from the bot, is seen and dealt with instead of fought
    /// with. What [`Live`] knows is the fallback when the server cannot say.
    pub fn reading_buttons_back(self) -> Self {
        self.inner.read_back.store(true, Ordering::SeqCst);
        self
    }

    /// An edit the server refuses for good (the message is gone, the bot may not edit it) is
    /// not given up: the message is posted anew ([`Source::posted`] tells the bot of the new
    /// event), so nobody is left with a dead one.
    pub fn reposting_refused_edits(self) -> Self {
        self.inner.repost_refused.store(true, Ordering::SeqCst);
        self
    }

    /// The outbox is the bot's, shared with its own rows: every round of [`Live`] goes through
    /// the bot's `sender`, which hands the rows [`Self::owns`] to [`Live`] (its
    /// [`Sender::send`] and [`Sender::after_send`]) and sends its own; [`Live`] never sends or
    /// gives up a row of the bot's. Once, before the first show; a second one is ignored. The
    /// bot then delivers through [`Self::deliver`] or [`Self::run`], so its rounds go one at a
    /// time with those of [`Live`] (two rounds at once could send a room's rows out of order).
    pub fn sent_by<T: Sender + Send + Sync + 'static>(&self, sender: T) {
        let sender = Arc::new(sender);
        let outbox = self.inner.outbox.clone();
        let client = self.inner.client.clone();
        let rounds: Rounds = Box::new(move || {
            let (sender, outbox, client) = (Arc::clone(&sender), outbox.clone(), client.clone());
            Box::pin(async move { outbox.deliver_with(&client, &*sender).await })
        });
        if self.inner.rounds.set(rounds).is_err() {
            warn!("Live messages: a second sender for the shared outbox is ignored");
        }
    }

    pub fn source(&self) -> &R {
        &self.inner.source
    }

    pub fn outbox(&self) -> &Outbox<S> {
        &self.inner.outbox
    }

    /// Show the live message `id` in `room` as it is now: post it if it is not there (once:
    /// asked again while the post waits, it is the same post), else edit it. Then a round.
    pub async fn show(&self, id: &str, room: &RoomId) -> Result<()> {
        self.show_as(id, room, Show::default()).await.map(drop)
    }

    /// Post the live message `id` in `room` anew, as it is now, instead of editing it (the
    /// one there is not where people look any more, or it is gone); with `remove_old`, the
    /// one there now is redacted once the new one is out. While a post of it in `room` still
    /// waits, that post is the new one (asked twice while the homeserver is away: one post).
    /// Then a round.
    pub async fn show_anew(&self, id: &str, room: &RoomId, remove_old: bool) -> Result<()> {
        self.show_as(id, room, Show::anew(remove_old))
            .await
            .map(drop)
    }

    /// [`Self::show`] or [`Self::show_anew`] as `how` says, then a round: whether what was
    /// asked went out in it (or was not needed); `false` while it waits for the server, or
    /// when it was given up.
    pub async fn show_as(&self, id: &str, room: &RoomId, how: Show) -> Result<bool> {
        let key = if how.anew {
            self.queue_anew(id, room, how.remove_old, how.key.as_ref())
                .await?
        } else {
            match self.event_of(id, room).await {
                Some(_) => self.queue_edit(id, room).await?,
                None => self.queue_post(id, room, how.key.as_ref()).await?,
            }
        };
        // boxed: a handler that shows something stays a shallow future (the round's sends and
        // reads are deep enough to overflow the compiler's checks in the bot)
        let round: Pin<Box<dyn Future<Output = Result<Round>> + Send + '_>> =
            Box::pin(self.deliver());
        let round = round.await?;
        self.is_out(key, &round).await
    }

    /// The post of `id` in `room` anew (see [`Self::show_anew`]); its row's key.
    async fn queue_anew(
        &self,
        id: &str,
        room: &RoomId,
        remove_old: bool,
        key: Option<&SendKey>,
    ) -> Result<String> {
        // a post of it still waits (or is on its way): that is the new one, not a second
        let waiting = self.inner.outbox.rows().await?.into_iter().find(|row| {
            row.state.is_open()
                && row.room == room
                && row.meta["live"].as_str() == Some(id)
                && purpose_of(&row.meta) == Some(Purpose::Post)
        });
        if let Some(row) = waiting {
            return Ok(row.key);
        }
        let old = match remove_old {
            true => self.event_of(id, room).await,
            false => None,
        };
        let mut meta = meta(id, Purpose::Post);
        meta["anew"] = Value::Bool(true);
        if let Some(old) = &old {
            meta["replaces"] = Value::from(old.to_string());
        }
        let row_key = format!("{}:again:{}", post_key(id, room), TransactionId::new());
        let mut post = Outgoing::later(row_key.clone(), room)
            .follow_up()
            .meta(meta);
        if let Some(key) = key {
            post = post.send_key(key);
        }
        self.inner.outbox.enqueue(post).await?;
        Ok(row_key)
    }

    /// Whether the row of `key` is out after `round` (an edit refused for good: its post
    /// instead).
    async fn is_out(&self, mut key: String, round: &Round) -> Result<bool> {
        loop {
            let reposted = self
                .inner
                .reposts
                .lock()
                .expect("live reposts")
                .remove(&key);
            if round.failed.iter().any(|row| row.key == key) {
                match reposted {
                    Some(post) => key = post,
                    None => return Ok(false),
                }
                continue;
            }
            let rows = self.inner.outbox.rows().await?;
            return Ok(!rows.iter().any(|row| row.key == key && row.state.is_open()));
        }
    }

    /// Edit the live message `id` in `room` to what it shows now, if it is there (a post
    /// still on its way shows the newest state anyway). Then a round.
    pub async fn update(&self, id: &str, room: &RoomId) -> Result<()> {
        self.queue_edit(id, room).await?;
        self.deliver().await.map(drop)
    }

    /// [`Self::update`] of `id` in every room it is shown in that the bot is in: what became
    /// of the edit in each of them in this round.
    pub async fn update_everywhere(&self, id: &str) -> Result<Vec<(OwnedRoomId, Edited)>> {
        let mut edits = Vec::new();
        for shown in self.inner.source.shown().await {
            // a room the bot left: nothing to edit there
            if shown.id == id && self.joined(&shown.room).is_some() {
                let key = self.queue_edit(id, &shown.room).await?;
                edits.push((shown.room, key));
            }
        }
        let (round, gone) = self.deliver_noting_gone().await?;
        let rows = self.inner.outbox.rows().await?;
        Ok(edits
            .into_iter()
            .map(|(room, key)| {
                let edited = if round.failed.iter().any(|row| row.key == key) {
                    match gone.contains(&key) {
                        true => Edited::Gone,
                        false => Edited::GivenUp,
                    }
                } else if rows.iter().any(|row| row.key == key && row.state.is_open()) {
                    Edited::Waiting
                } else {
                    Edited::Out
                };
                (room, edited)
            })
            .collect())
    }

    /// One round of the outbox: what is due goes out. A bot runs [`Self::run`] for the rows
    /// that had to wait.
    pub async fn deliver(&self) -> Result<Round> {
        self.deliver_noting_gone().await.map(|(round, _)| round)
    }

    /// [`Self::deliver`], and the rows of the round whose edit found its message gone. What
    /// [`Live`] noted of them is let go here, after every round, whoever started it.
    async fn deliver_noting_gone(&self) -> Result<(Round, HashSet<String>)> {
        let _one_round = self.inner.delivering.lock().await;
        let round = self.rounds_now().await;
        let gone = std::mem::take(&mut *self.inner.gone.lock().expect("live gone"));
        Ok((round?, gone))
    }

    /// A round, and a second one for a post queued during it (an edit refused for good).
    async fn rounds_now(&self) -> Result<Round> {
        let mut round = self.round().await?;
        if self.inner.again.swap(false, Ordering::SeqCst) {
            let more = self.round().await?;
            round.sent.extend(more.sent);
            round.failed.extend(more.failed);
            round.delivered.extend(more.delivered);
            round.cancelled.extend(more.cancelled);
            round.waiting = more.waiting;
            round.error = more.error.or(round.error);
        }
        Ok(round)
    }

    /// One round of the outbox: through the bot's sender when it shares it, else with
    /// [`Live`] as the sender of all its rows.
    async fn round(&self) -> Result<Round> {
        match self.inner.rounds.get() {
            Some(rounds) => rounds().await,
            None => {
                self.inner
                    .outbox
                    .deliver_with(&self.inner.client, self)
                    .await
            }
        }
    }

    /// Deliver what had to wait, for the rest of the bot's life: a round when something was
    /// queued, at the latest every 30 s. For [`crate::supervise::supervise`].
    pub async fn run(self) -> Result<()> {
        loop {
            if let Err(error) = self.deliver().await {
                warn!("Live messages: a round failed: {error:#}");
            }
            self.inner.outbox.wait(Duration::from_secs(30)).await;
        }
    }

    /// The live messages in `room` whose reactions count: for `recover_reactions`.
    pub async fn tracked(&self, room: &RoomId) -> Vec<OwnedEventId> {
        self.inner
            .source
            .shown()
            .await
            .into_iter()
            .filter(|shown| shown.taps && shown.room == room)
            .map(|shown| shown.event)
            .collect()
    }

    /// Compare what each live message shows on the server (its newest edit) with what it
    /// should show, and edit those that differ (buttons as [`Self::know_buttons`] says). The
    /// ones the server does not have any more (gone, redacted) are returned; one that could
    /// not be read is left as it is.
    pub async fn reconcile(&self) -> Result<Vec<Shown>> {
        self.reconcile_where(|_| true).await
    }

    /// [`Self::reconcile`] of the live messages `which` picks only (a bot that checks some of
    /// them at the start: one request each); the others are left as they are.
    pub async fn reconcile_where(&self, which: impl Fn(&Shown) -> bool) -> Result<Vec<Shown>> {
        let mut gone = Vec::new();
        for shown in self
            .inner
            .source
            .shown()
            .await
            .into_iter()
            .filter(|s| which(s))
        {
            let Some(room) = self.joined(&shown.room) else {
                continue;
            };
            let on_server = match room.event(&shown.event, None).await {
                Ok(event) => {
                    let raw: Value = event.raw().deserialize_as_unchecked().unwrap_or_default();
                    showing(&raw)
                }
                Err(error)
                    if matches!(error.client_api_error_kind(), Some(ErrorKind::NotFound)) =>
                {
                    None
                }
                Err(error) => {
                    warn!(room_id = %shown.room, event_id = %shown.event, "Live messages: could not read a message back, left as it is: {error}");
                    continue;
                }
            };
            let Some((body, html)) = on_server else {
                gone.push(shown);
                continue;
            };
            self.remember(&shown.room, &shown.event, |seen| {
                seen.digest = Some(digest_of(&body, &html));
            });
            self.queue_edit(&shown.id, &shown.room).await?;
        }
        self.deliver().await?;
        Ok(gone)
    }

    /// Forget what is known of `event` in `room` (a live message that is not live any more).
    pub fn forget(&self, room: &RoomId, event: &EventId) {
        self.inner
            .seen
            .lock()
            .expect("live cache")
            .remove(&(room.to_owned(), event.to_owned()));
    }

    /// The bot's buttons under `event` in `room` are `buttons` (kept by the bot, e.g. across a
    /// restart): an edit to other buttons brings them in line from there.
    pub fn know_buttons(&self, room: &RoomId, event: &EventId, buttons: Buttons) {
        self.remember(room, event, |seen| seen.buttons = Some(buttons));
    }

    /// `event` in `room` shows `message` (the bot keeps what it showed, e.g. across a
    /// restart): an edit to the same text is not sent.
    pub fn know_shown(&self, room: &RoomId, event: &EventId, message: &Message) {
        let shown = digest(message);
        self.remember(room, event, |seen| seen.digest = Some(shown));
    }

    /// Whether `row` is one of the live messages' (for a bot's own [`Sender`]): queued by
    /// [`Live`], or by the bot itself ([`post_row`], [`edit_row`]).
    pub fn owns(row: &Row) -> bool {
        row.key.starts_with(PREFIX)
            || (row.meta["live"].is_string() && purpose_of(&row.meta).is_some())
    }

    fn joined(&self, room: &RoomId) -> Option<Room> {
        self.inner
            .client
            .get_room(room)
            .filter(|room| room.state() == RoomState::Joined)
    }

    async fn event_of(&self, id: &str, room: &RoomId) -> Option<OwnedEventId> {
        self.inner
            .source
            .shown()
            .await
            .into_iter()
            .find(|shown| shown.id == id && shown.room == room)
            .map(|shown| shown.event)
    }

    fn remember(&self, room: &RoomId, event: &EventId, change: impl FnOnce(&mut Seen)) {
        let mut seen = self.inner.seen.lock().expect("live cache");
        change(seen.entry((room.to_owned(), event.to_owned())).or_default());
    }

    fn seen(&self, room: &RoomId, event: &EventId) -> Seen {
        self.inner
            .seen
            .lock()
            .expect("live cache")
            .get(&(room.to_owned(), event.to_owned()))
            .cloned()
            .unwrap_or_default()
    }

    /// An edit of `id` in `room`, unless one waits already (it renders the newest state); the
    /// key of the row that carries it.
    async fn queue_edit(&self, id: &str, room: &RoomId) -> Result<String> {
        let prefix = format!("{}:edit:", post_key(id, room));
        let waiting = self
            .inner
            .outbox
            .rows()
            .await?
            .into_iter()
            .find(|row| row.state == State::Pending && row.key.starts_with(&prefix));
        if let Some(row) = waiting {
            return Ok(row.key);
        }
        let edit = edit_row(id, room);
        let key = edit.key().to_owned();
        self.inner.outbox.enqueue(edit).await?;
        Ok(key)
    }

    /// The post of `id` in `room`. Queued before: waiting, it shows the newest state when it
    /// goes; on its way or just out, an edit follows it; failed, cancelled, or out and done
    /// with but not known to the bot any more, it is posted anew.
    async fn queue_post(&self, id: &str, room: &RoomId, with: Option<&SendKey>) -> Result<String> {
        let key = post_key(id, room);
        let post = |key: String| {
            let post = Outgoing::later(key, room)
                .follow_up()
                .meta(meta(id, Purpose::Post));
            match with {
                Some(with) => post.send_key(with),
                None => post,
            }
        };
        if self.inner.outbox.enqueue(post(key.clone())).await? {
            return Ok(key);
        }
        let newest = self
            .inner
            .outbox
            .rows()
            .await?
            .into_iter()
            .filter(|row| row.key == key || row.key.starts_with(&format!("{key}:again:")))
            .max_by_key(|row| row.id);
        match newest {
            Some(row) if row.state == State::Pending => Ok(row.key),
            Some(row)
                if row.state == State::Sending || (row.state == State::Sent && !row.acked) =>
            {
                self.queue_edit(id, room).await
            }
            _ => {
                let again = format!("{key}:again:{}", TransactionId::new());
                self.inner.outbox.enqueue(post(again.clone())).await?;
                Ok(again)
            }
        }
    }

    async fn send_post(&self, room: &Room, row: &Row, id: &str, retry: Retry) -> Sent {
        // the bot has it already (posted by an earlier image while this row waited): edited,
        // not posted twice; posted anew on purpose only by show_anew
        if row.meta["anew"] != Value::Bool(true)
            && self.event_of(id, room.room_id()).await.is_some()
        {
            return Sent::NotNeeded;
        }
        let view = match self
            .inner
            .source
            .render_or_wait(id, room.room_id(), Purpose::Post)
            .await
        {
            Ok(Some(view)) => view,
            Ok(None) => return Sent::NotNeeded,
            Err(reason) => return Sent::Later(reason),
        };
        match send::post_with(room, &view.message, &row.send_key(), retry).await {
            Ok(event) => {
                self.inner
                    .posting
                    .lock()
                    .expect("live posts")
                    .insert(row.key.clone(), (Some(digest(&view.message)), view.buttons));
                Sent::Event(event)
            }
            Err(error) => Sent::Error(error),
        }
    }

    async fn send_edit(&self, room: &Room, row: &Row, id: &str, retry: Retry) -> Sent {
        let Some(event) = self.event_of(id, room.room_id()).await else {
            return Sent::NotNeeded;
        };
        let view = match self
            .inner
            .source
            .render_or_wait(id, room.room_id(), Purpose::Edit)
            .await
        {
            Ok(Some(view)) => view,
            Ok(None) => return Sent::NotNeeded,
            Err(reason) => return Sent::Later(reason),
        };
        let read_back = self.inner.read_back.load(Ordering::SeqCst) || view.read_back;
        let seen = self.seen(room.room_id(), &event);
        let new = digest(&view.message);
        let same_text = seen.digest == Some(new);
        // unknown (after a restart): left as they are, unless they are read back
        let same_buttons = match &seen.buttons {
            Some(buttons) => buttons.are(&view.buttons),
            None => !read_back,
        };
        if same_text && same_buttons {
            self.inner
                .source
                .showing(id, room.room_id(), &event, true)
                .await;
            return Sent::NotNeeded;
        }
        if !same_text {
            let edit = view.message.clone().edit(&event, view.notify.clone());
            let key = view.edit_key.clone().unwrap_or_else(|| row.send_key());
            match send::post_with(room, &edit, &key, retry).await {
                Ok(edit) => {
                    self.remember(room.room_id(), &event, |seen| seen.digest = Some(new));
                    self.inner
                        .source
                        .edited(id, room.room_id(), &event, &edit)
                        .await;
                }
                Err(error) => {
                    if matches!(error.client_api_error_kind(), Some(ErrorKind::NotFound)) {
                        // the message is gone: nothing of it is kept
                        self.forget(room.room_id(), &event);
                        self.inner
                            .gone
                            .lock()
                            .expect("live gone")
                            .insert(row.key.clone());
                    }
                    if !classify_error(&error).0 && self.inner.repost_refused.load(Ordering::SeqCst)
                    {
                        self.repost(id, room.room_id(), &row.key).await;
                    }
                    return Sent::Error(error);
                }
            }
        }
        // with read-back, every edit asks the server what is under the message
        let complete = if same_buttons && !(read_back && !same_text) {
            true
        } else {
            let key = row.send_key().part("buttons");
            let had = match read_back {
                true => match reaction::collect(room, &event).await {
                    Ok(collected) => Some(collected.own()),
                    Err(error) => {
                        debug!(room_id = %room.room_id(), %event, "Live messages: could not read the buttons back, going by what is known: {error}");
                        seen.buttons.clone()
                    }
                },
                false => seen.buttons.clone(),
            };
            match reaction::align(room, &event, had.as_ref(), &view.buttons, &key).await {
                Some(now) => {
                    self.inner
                        .source
                        .buttons_placed(id, room.room_id(), &event, &now)
                        .await;
                    let complete = now.are(&view.buttons);
                    self.remember(room.room_id(), &event, |seen| seen.buttons = Some(now));
                    complete
                }
                None => {
                    debug!(room_id = %room.room_id(), %event, "Live messages: buttons left as they are");
                    false
                }
            }
        };
        self.inner
            .source
            .showing(id, room.room_id(), &event, complete)
            .await;
        Sent::Delivered
    }

    /// The edit in the row `edit` was refused for good: `id` in `room` is posted anew, in the
    /// round that follows.
    async fn repost(&self, id: &str, room: &RoomId, edit: &str) {
        match self.queue_anew(id, room, false, None).await {
            Ok(post) => {
                self.inner
                    .reposts
                    .lock()
                    .expect("live reposts")
                    .insert(edit.to_owned(), post);
                self.inner.again.store(true, Ordering::SeqCst);
            }
            Err(error) => {
                warn!(room_id = %room, "Live messages: a refused edit's message could not be posted anew: {error:#}")
            }
        }
    }
}

impl<R: Source, S: Store> Sender for Live<R, S> {
    async fn send(&self, room: &Room, row: &Row, retry: Retry) -> Sent {
        let (Some(id), Some(purpose)) = (row.meta["live"].as_str(), purpose_of(&row.meta)) else {
            return Sent::Failed("not a live message's row".to_owned());
        };
        match purpose {
            Purpose::Post => self.send_post(room, row, id, retry).await,
            Purpose::Edit => self.send_edit(room, row, id, retry).await,
        }
    }

    async fn after_send(&self, room: &Room, row: &Row, event: &EventId) -> bool {
        let Some(id) = row.meta["live"].as_str() else {
            return true;
        };
        let stashed = self
            .inner
            .posting
            .lock()
            .expect("live posts")
            .remove(&row.key);
        let (digest, buttons) = match stashed {
            Some(stashed) => stashed,
            // a restart came between the post and this: the buttons as they are to be now
            None => match self
                .inner
                .source
                .render(id, room.room_id(), Purpose::Post)
                .await
            {
                Some(view) => (None, view.buttons),
                None => (None, Vec::new()),
            },
        };
        // known before its buttons come: a tap on one is matched
        self.inner.source.posted(id, room.room_id(), event).await;
        let placed = reaction::seed(room, event, &buttons, &row.send_key().part("buttons")).await;
        self.inner
            .source
            .buttons_placed(id, room.room_id(), event, &placed)
            .await;
        self.inner
            .source
            .showing(id, room.room_id(), event, placed.are(&buttons))
            .await;
        self.remember(room.room_id(), event, |seen| {
            seen.digest = digest;
            seen.buttons = Some(placed);
        });
        let replaced = row.meta["replaces"]
            .as_str()
            .and_then(|old| OwnedEventId::try_from(old).ok())
            .filter(|old| old != event);
        if let Some(old) = replaced {
            let key = row.send_key().part("replaced");
            if let Err(error) = send::redact(room, &old, None, &key).await {
                warn!(room_id = %room.room_id(), event_id = %old, "Live messages: the message a new one replaced is still there: {error}");
            }
            self.forget(room.room_id(), &old);
        }
        true
    }
}

/// The outbox key of `id`'s post in `room`; its edits are `"{key}:edit:{random}"`.
fn post_key(id: &str, room: &RoomId) -> String {
    format!("{PREFIX}{id}:{room}")
}

/// The row of a post of the live message `id` in `room`, under the bot's own outbox key
/// `key`: for a bot that shares its outbox with [`Live`] ([`Live::sent_by`]) and queues the
/// post itself, in the transaction that decided it ([`crate::outbox::sqlite::enqueue`]).
/// [`Live`] sends it as it sends its own posts (rendered when it goes out, its buttons,
/// [`Source::posted`]); [`Live::owns`] knows it by its `meta`. Such a message is edited with
/// [`edit_row`] or [`Live::update`], not shown with [`Live::show`]: that looks for a post
/// under its own key, and while the bot's waits it would queue a second one.
pub fn post_row(key: impl Into<String>, id: &str, room: &RoomId) -> Outgoing {
    Outgoing::later(key, room)
        .follow_up()
        .meta(meta(id, Purpose::Post))
}

/// The row of an edit of the live message `id` in `room`, as [`Live::update`] queues it: for
/// a bot that queues it itself, in its own transaction. It renders what the message shows
/// when it goes out, and is not sent where that is the text shown already.
pub fn edit_row(id: &str, room: &RoomId) -> Outgoing {
    let key = format!("{}:edit:{}", post_key(id, room), TransactionId::new());
    Outgoing::later(key, room).meta(meta(id, Purpose::Edit))
}

fn meta(id: &str, purpose: Purpose) -> Value {
    json!({
        "live": id,
        "purpose": match purpose {
            Purpose::Post => "post",
            Purpose::Edit => "edit",
        },
    })
}

fn purpose_of(meta: &Value) -> Option<Purpose> {
    match meta["purpose"].as_str()? {
        "post" => Some(Purpose::Post),
        "edit" => Some(Purpose::Edit),
        _ => None,
    }
}

/// The digest of what `message` shows: its text and its formatted text.
fn digest(message: &Message) -> [u8; 32] {
    let content = message.to_json(None);
    digest_of(
        content["body"].as_str().unwrap_or_default(),
        content["formatted_body"].as_str().unwrap_or_default(),
    )
}

fn digest_of(body: &str, html: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update([0]);
    hasher.update(html.as_bytes());
    hasher.finalize().into()
}

/// What a message event (as JSON) shows: the new content of its newest edit if the server
/// bundled one, else its own; `None` without a body (redacted). An edit the server bundled
/// encrypted is not read: then the original counts (and an edit goes out).
fn showing(event: &Value) -> Option<(String, String)> {
    let edited = &event["unsigned"]["m.relations"]["m.replace"]["content"]["m.new_content"];
    let content = if edited["body"].is_string() {
        edited
    } else {
        &event["content"]
    };
    let body = content["body"].as_str()?;
    let html = content["formatted_body"].as_str().unwrap_or_default();
    Some((body.to_owned(), html.to_owned()))
}
