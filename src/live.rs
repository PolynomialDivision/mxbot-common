//! Live messages: messages of the bot's that are edited in place as what they show changes (a
//! reminder that says who is done, a task's card, a screen in a private chat).
//!
//! * The bot keeps where each live message is, in its own state and format, and says what
//!   each one shows from that state: its [`Source`]. A live message has a name of the bot's
//!   (`"reminder:2026-12-01"`, `"card:17"`) and is in one room; the same name may be in
//!   several rooms.
//! * [`Live::show`] posts a live message that is not there yet, or edits the one that is;
//!   [`Live::update`] only edits; [`Live::show_anew`] posts it again (and takes the old one
//!   away, if asked). Both queue a row in an outbox ([`crate::outbox`]) and try to
//!   deliver it right away. What a row sends is rendered when it goes out, from the newest
//!   state ([`Source::render`]), not from the state when the change was asked for. A post or
//!   an edit that is due while the homeserver is away goes out when it is back, also after a
//!   restart, and once (each row keeps its transaction ID); in a room one row goes after the
//!   other, so an edit never overtakes the one before it, and an edit asked for while another
//!   still waits is that one.
//! * An edit is not sent when the text is what the message shows already (a digest of the
//!   last text per message, in memory: after a restart the first edit goes out). Edits notify
//!   nobody unless the view says so ([`View::notify`]).
//! * Buttons: a post gets its view's reaction buttons ([`crate::reaction::seed`], keys from
//!   the row, so a restart adds none twice); an edit whose view has other buttons than the
//!   message brings them in line ([`crate::reaction::align`]). What [`Live`] knows of the
//!   buttons is in memory: after a restart it leaves them as they are until it is told
//!   ([`Live::know_buttons`], from a bot that keeps them) or posts the message anew.
//! * [`Live::tracked`]: the live messages of a room that take taps, for the inbound
//!   pipeline's [`crate::dispatch::InboundBuilder::recover_reactions`].
//! * [`Live::reconcile`] (at the start, for a bot that wants it): what each live message shows
//!   on the server (its newest edit) is compared with what it should show, and edited where it
//!   differs; the ones that are gone are returned, the bot decides about them.
//!
//! A bot whose outbox has rows of its own too delivers through one [`Sender`]: its own, which
//! hands the rows [`Live::owns`] to the live messages' (`Live` is a [`Sender`] itself).
//!
//! What is on disk: the outbox's rows, which hold a live message's name and room, never its
//! text (rows are rendered when they go out); a sent row is kept as long as the outbox keeps
//! sent rows ([`crate::outbox::Policy::keep_sent`]).

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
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
    outbox::{json::JsonStore, Outbox, Outgoing, Round, Row, Sender, Sent, State, Store},
    reaction::{self, Buttons},
    send::{self, Retry},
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
}

impl View {
    /// `message`, no buttons, edits notify nobody.
    pub fn new(message: Message) -> Self {
        Self {
            message,
            buttons: Vec::new(),
            notify: Notify::Nobody,
        }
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
}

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
            }),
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
        match self.event_of(id, room).await {
            Some(_) => self.queue_edit(id, room).await?,
            None => self.queue_post(id, room).await?,
        }
        self.deliver().await.map(drop)
    }

    /// Post the live message `id` in `room` anew, as it is now, instead of editing it (the
    /// one there is not where people look any more, or it is gone); with `remove_old`, the
    /// one there now is redacted once the new one is out. Then a round.
    pub async fn show_anew(&self, id: &str, room: &RoomId, remove_old: bool) -> Result<()> {
        let old = match remove_old {
            true => self.event_of(id, room).await,
            false => None,
        };
        let mut meta = meta(id, Purpose::Post);
        meta["anew"] = Value::Bool(true);
        if let Some(old) = &old {
            meta["replaces"] = Value::from(old.to_string());
        }
        let key = format!("{}:again:{}", post_key(id, room), TransactionId::new());
        self.inner
            .outbox
            .enqueue(Outgoing::later(key, room).follow_up().meta(meta))
            .await?;
        self.deliver().await.map(drop)
    }

    /// Edit the live message `id` in `room` to what it shows now, if it is there (a post
    /// still on its way shows the newest state anyway). Then a round.
    pub async fn update(&self, id: &str, room: &RoomId) -> Result<()> {
        self.queue_edit(id, room).await?;
        self.deliver().await.map(drop)
    }

    /// [`Self::update`] of `id` in every room it is shown in that the bot is in.
    pub async fn update_everywhere(&self, id: &str) -> Result<()> {
        for shown in self.inner.source.shown().await {
            // a room the bot left: nothing to edit there
            if shown.id == id && self.joined(&shown.room).is_some() {
                self.queue_edit(id, &shown.room).await?;
            }
        }
        self.deliver().await.map(drop)
    }

    /// One round of the outbox: what is due goes out. A bot runs [`Self::run`] for the rows
    /// that had to wait.
    pub async fn deliver(&self) -> Result<Round> {
        let _one_round = self.inner.delivering.lock().await;
        self.inner
            .outbox
            .deliver_with(&self.inner.client, self)
            .await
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
        let mut gone = Vec::new();
        for shown in self.inner.source.shown().await {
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

    /// Whether `row` is one of the live messages' (for a bot's own [`Sender`]).
    pub fn owns(row: &Row) -> bool {
        row.key.starts_with(PREFIX)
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

    /// An edit of `id` in `room`, unless one waits already (it renders the newest state).
    async fn queue_edit(&self, id: &str, room: &RoomId) -> Result<()> {
        let prefix = format!("{}:edit:", post_key(id, room));
        let waiting = self
            .inner
            .outbox
            .rows()
            .await?
            .into_iter()
            .any(|row| row.state == State::Pending && row.key.starts_with(&prefix));
        if waiting {
            return Ok(());
        }
        let key = format!("{prefix}{}", TransactionId::new());
        self.inner
            .outbox
            .enqueue(Outgoing::later(key, room).meta(meta(id, Purpose::Edit)))
            .await?;
        Ok(())
    }

    /// The post of `id` in `room`. Queued before: waiting, it shows the newest state when it
    /// goes; on its way or just out, an edit follows it; failed, cancelled, or out and done
    /// with but not known to the bot any more, it is posted anew.
    async fn queue_post(&self, id: &str, room: &RoomId) -> Result<()> {
        let key = post_key(id, room);
        let post = |key: String| {
            Outgoing::later(key, room)
                .follow_up()
                .meta(meta(id, Purpose::Post))
        };
        if self.inner.outbox.enqueue(post(key.clone())).await? {
            return Ok(());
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
            Some(row) if row.state == State::Pending => Ok(()),
            Some(row)
                if row.state == State::Sending || (row.state == State::Sent && !row.acked) =>
            {
                self.queue_edit(id, room).await
            }
            _ => {
                let again = format!("{key}:again:{}", TransactionId::new());
                self.inner.outbox.enqueue(post(again)).await.map(drop)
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
        let Some(view) = self
            .inner
            .source
            .render(id, room.room_id(), Purpose::Post)
            .await
        else {
            return Sent::NotNeeded;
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
        let Some(view) = self
            .inner
            .source
            .render(id, room.room_id(), Purpose::Edit)
            .await
        else {
            return Sent::NotNeeded;
        };
        let seen = self.seen(room.room_id(), &event);
        let new = digest(&view.message);
        let same_text = seen.digest == Some(new);
        // unknown (after a restart): left as they are
        let same_buttons = seen.buttons.as_ref().is_none_or(|b| b.are(&view.buttons));
        if same_text && same_buttons {
            return Sent::NotNeeded;
        }
        if !same_text {
            let edit = view.message.clone().edit(&event, view.notify.clone());
            if let Err(error) = send::post_with(room, &edit, &row.send_key(), retry).await {
                return Sent::Error(error);
            }
            self.remember(room.room_id(), &event, |seen| seen.digest = Some(new));
        }
        if !same_buttons {
            let key = row.send_key().part("buttons");
            match reaction::align(room, &event, seen.buttons.as_ref(), &view.buttons, &key).await {
                Some(now) => {
                    self.inner
                        .source
                        .buttons_placed(id, room.room_id(), &event, &now)
                        .await;
                    self.remember(room.room_id(), &event, |seen| seen.buttons = Some(now))
                }
                None => {
                    debug!(room_id = %room.room_id(), %event, "Live messages: buttons left as they are")
                }
            }
        }
        Sent::Delivered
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
