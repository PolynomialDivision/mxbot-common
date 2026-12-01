//! Source → derived: which messages the bot made from a source (a resident's message it
//! translated, a Telegram post or an email it mirrored), where they are, so that what happens
//! to the source later (an edit, a deletion, an answer) reaches them.
//!
//! * A source has a key of the bot's (`"$original"`, `"tg:41"`, `"email-3f…"`). What the bot
//!   made of it is one [`Entry`] per message: its room, its part (`"text"`, `"media"`,
//!   `"post"`, `""` for the only one) and its event.
//! * Where the entries are kept is a [`Store`]: a table of the bot's database
//!   ([`sqlite::Table`], an existing one described by its columns, e.g. a bot's table of its
//!   translations), or the sent rows of the bot's outbox ([`FromOutbox`], [`sqlite::sent_in`]),
//!   which hold the room and the event of every message that went out anyway.
//! * [`Ledger::hold`]: one handling of a source at a time (a retry by hand and a delivery of the
//!   same event, an edit and its original).
//! * [`Ledger::send_key`]: the transaction ID of a derived message, from the source's key, the
//!   part and the room: sent again for the same source (a restart between the send and
//!   [`Ledger::record`]), the homeserver answers with the event it made then. A source whose
//!   message the bot took away and that needs one again (a retry by hand) is sent with
//!   [`Ledger::send_anew`]. Outbox rows of
//!   derived messages: [`Ledger::post`], [`Ledger::later`] (key `"{source}:{part}:{room}"`,
//!   grouped by the source).
//! * Over the outbox ([`FromOutbox`]) a source's messages can also be edited and taken away
//!   by rows of their own ([`Ledger::queue_edits`], [`Ledger::queue_removal`]): kept on disk,
//!   sent in the room's order once the message is out, tried while the homeserver is away and
//!   after a restart. For a bot whose source changes long after it was posted (a mirror).
//! * The ledger sends nothing itself. Posts go through the bot's port or outbox; an edit of the
//!   derived messages goes through [`crate::live`] ([`Ledger::edit`]: the ledger says where they
//!   are, [`crate::live::Live::edit_to`] edits them, in order and not where the text is the
//!   same); [`Ledger::redact`] takes them away and forgets them.
//!
//! The ledger is where a derived message is; [`crate::live`] asks it (through the views
//! [`Ledger::edit`] hands over) and keeps nothing of its own about where.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
};

use anyhow::Result;
use matrix_sdk::{
    ruma::{EventId, OwnedEventId, OwnedRoomId, RoomId},
    Client, Room,
};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::warn;

use crate::{
    format::Message,
    live::{Edited, Given, Live, View, Views},
    outbox::{self, Outbox, Outgoing, State},
    send::{self, Occurrence, SendKey},
};

pub mod sqlite;
#[cfg(test)]
mod tests;

/// One message the bot made from a source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub room: OwnedRoomId,
    /// Which of the source's messages in the room (`""` when there is one).
    pub part: String,
    pub event: OwnedEventId,
}

impl Entry {
    pub fn new(room: &RoomId, part: &str, event: OwnedEventId) -> Self {
        Self {
            room: room.to_owned(),
            part: part.to_owned(),
            event,
        }
    }
}

/// Where a ledger keeps its entries. Calls are short and blocking; [`Ledger`] makes them off
/// the async threads.
pub trait Store: Send + Sync + 'static {
    /// What the bot made of `source`, oldest first.
    fn entries(&self, source: &str) -> Result<Vec<Entry>>;
    /// `source` became `entry` (again: the entry of its room and part is replaced).
    fn record(&self, source: &str, entry: &Entry) -> Result<()>;
    /// Nothing of `source` is kept any more.
    fn forget(&self, source: &str) -> Result<()>;
}

/// The bot's ledger (see the module docs). Cheap to clone.
pub struct Ledger<S: Store> {
    inner: Arc<Inner<S>>,
}

impl<S: Store> Clone for Ledger<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Inner<S> {
    name: String,
    store: S,
    holds: Arc<Holds>,
}

type Holds = StdMutex<HashMap<String, Arc<Mutex<()>>>>;

/// A source being handled ([`Ledger::hold`]); let go when dropped.
pub struct Hold {
    _guard: OwnedMutexGuard<()>,
    source: String,
    holds: Arc<Holds>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut holds = self.holds.lock().expect("ledger holds");
        // the map's and this guard's: nobody else waits for it
        if holds
            .get(&self.source)
            .is_some_and(|lock| Arc::strong_count(lock) <= 2)
        {
            holds.remove(&self.source);
        }
    }
}

impl<S: Store> Ledger<S> {
    /// The ledger `name` (part of every transaction ID it gives: two ledgers of one bot never
    /// share one) over `store`.
    pub fn new(name: impl Into<String>, store: S) -> Self {
        Self {
            inner: Arc::new(Inner {
                name: name.into(),
                store,
                holds: Arc::new(StdMutex::new(HashMap::new())),
            }),
        }
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn store(&self) -> &S {
        &self.inner.store
    }

    /// Wait until nobody else handles `source`, then handle it until the [`Hold`] is dropped.
    pub async fn hold(&self, source: &str) -> Hold {
        let lock = {
            let mut holds = self.inner.holds.lock().expect("ledger holds");
            Arc::clone(holds.entry(source.to_owned()).or_default())
        };
        Hold {
            _guard: lock.lock_owned().await,
            source: source.to_owned(),
            holds: Arc::clone(&self.inner.holds),
        }
    }

    /// The key of the message made from `source` as `part` ([`send_key`]).
    pub fn send_key(&self, source: &str, part: &str) -> SendKey {
        send_key(&self.inner.name, source, part)
    }

    /// Send `message`, made from `source` as `part`, into `room` through the port, for a source
    /// the bot may have taken a message of away before ([`Ledger::redact`], which forgets it).
    /// Sent with [`Ledger::send_key`], the homeserver would answer with the message it made then,
    /// the one taken away: here a message the server says is redacted is sent anew, keyed after
    /// that one, once for each taken away. The keys are the same each time, so a restart between
    /// this and [`Ledger::record`] gives the same message. One read of the message per send.
    pub async fn send_anew(
        &self,
        room: &Room,
        source: &str,
        part: &str,
        message: &Message,
    ) -> Result<OwnedEventId> {
        let mut key = self.send_key(source, part);
        for _ in 0..TAKEN_AWAY_AT_MOST {
            let event = send::post(room, message, &key).await?;
            if !taken_away(room, &event).await {
                return Ok(event);
            }
            key = self.send_key(source, &format!("{part}/after/{event}"));
        }
        anyhow::bail!("more than {TAKEN_AWAY_AT_MOST} messages of {source} were taken away")
    }

    /// The outbox row of `message`, made from `source` as `part`, into `room` ([`post`]).
    pub fn post(&self, source: &str, part: &str, room: &RoomId, message: &Message) -> Outgoing {
        post(&self.inner.name, source, part, room, message)
    }

    /// The outbox row of a message made from `source` as `part`, rendered when it goes out
    /// ([`later`]).
    pub fn later(&self, source: &str, part: &str, room: &RoomId) -> Outgoing {
        later(&self.inner.name, source, part, room)
    }

    /// What the bot made of `source`.
    pub async fn entries(&self, source: &str) -> Result<Vec<Entry>> {
        let (inner, source) = (Arc::clone(&self.inner), source.to_owned());
        tokio::task::spawn_blocking(move || inner.store.entries(&source)).await?
    }

    /// The event the bot made of `source` as `part` in `room`, if it is known.
    pub async fn event(
        &self,
        source: &str,
        part: &str,
        room: &RoomId,
    ) -> Result<Option<OwnedEventId>> {
        Ok(self
            .entries(source)
            .await?
            .into_iter()
            .rev()
            .find(|entry| entry.room == room && entry.part == part)
            .map(|entry| entry.event))
    }

    /// `source` became `event` as `part` in `room`.
    pub async fn record(
        &self,
        source: &str,
        room: &RoomId,
        part: &str,
        event: OwnedEventId,
    ) -> Result<()> {
        let (inner, source) = (Arc::clone(&self.inner), source.to_owned());
        let entry = Entry::new(room, part, event);
        tokio::task::spawn_blocking(move || inner.store.record(&source, &entry)).await?
    }

    /// Forget what the bot made of `source`.
    pub async fn forget(&self, source: &str) -> Result<()> {
        let (inner, source) = (Arc::clone(&self.inner), source.to_owned());
        tokio::task::spawn_blocking(move || inner.store.forget(&source)).await?
    }

    /// Edit what the bot made of `source` to what `view` says for each of its messages (`None`:
    /// that one stays as it is), through `live`: in order, and not where a message shows that
    /// text already. What became of each edit, per room; nothing when there is nothing to edit.
    pub async fn edit<O: outbox::Store>(
        &self,
        live: &Live<Given, O>,
        source: &str,
        view: impl Fn(&Entry) -> Option<View>,
    ) -> Result<Vec<(OwnedRoomId, Edited)>> {
        let mut parts: Vec<(String, Views)> = Vec::new();
        for entry in self.entries(source).await? {
            let Some(view) = view(&entry) else {
                continue;
            };
            let at = (entry.room.clone(), entry.event.clone(), view);
            match parts.iter_mut().find(|(part, _)| *part == entry.part) {
                Some((_, views)) => views.push(at),
                None => parts.push((entry.part.clone(), vec![at])),
            }
        }
        let mut edited = Vec::new();
        // one live message per part: a room may hold several of a source
        for (part, views) in parts {
            // boxed: a handler that edits stays a shallow future (the round's sends are deep
            // enough to overflow the compiler's checks in the bot)
            let id = live_id(source, &part);
            let edit: EditFuture<'_> = Box::pin(live.edit_to(&id, views));
            edited.extend(edit.await?);
        }
        Ok(edited)
    }

    /// Take away what the bot made of `source` that `which` picks (each message once, also when
    /// asked again), with `reason`; once nothing of it is left, the source is forgotten. Whether
    /// all it picked went; a message in a room the bot is not in, or one the server refused,
    /// stays for another try. A bot whose sources are in a room picks that room's only (a
    /// redaction in another room names no message of its).
    pub async fn redact(
        &self,
        client: &Client,
        source: &str,
        reason: Option<&str>,
        which: impl Fn(&Entry) -> bool,
    ) -> Result<bool> {
        let (mut all, mut left) = (true, false);
        for entry in self.entries(source).await? {
            if !which(&entry) {
                left = true;
                continue;
            }
            let Some(room) = client.get_room(&entry.room) else {
                all = false;
                continue;
            };
            let key = self.send_key(source, &format!("{}/redaction", entry.part));
            if let Err(error) = send::redact(&room, &entry.event, reason, &key).await {
                warn!(room_id = %entry.room, event_id = %entry.event, "Ledger: a derived message could not be taken away: {error}");
                all = false;
            }
        }
        if all && !left {
            self.forget(source).await?;
        }
        Ok(all)
    }
}

/// How many messages of one source [`Ledger::send_anew`] steps over.
const TAKEN_AWAY_AT_MOST: usize = 32;

/// Whether the server says `event` in `room` is redacted; a message it cannot read back counts
/// as there.
async fn taken_away(room: &Room, event: &EventId) -> bool {
    match room.event(event, None).await {
        Ok(read) => {
            let raw: Value = read.raw().deserialize_as_unchecked().unwrap_or_default();
            !raw["unsigned"]["redacted_because"].is_null()
        }
        Err(error) => {
            warn!(room_id = %room.room_id(), event_id = %event, "Ledger: could not read a message back, taken as there: {error}");
            false
        }
    }
}

/// The transaction ID of the message the ledger `name` made from `source` as `part`, per room
/// ([`SendKey::txn_in`]): the same source, part and room give the same one.
pub fn send_key(name: &str, source: &str, part: &str) -> SendKey {
    SendKey::new("ledger", Occurrence::id(format!("{name}/{source}"))).part(Occurrence::id(part))
}

/// The outbox key of the message made from `source` as `part` in `room`.
pub fn row_key(source: &str, part: &str, room: &RoomId) -> String {
    format!("{source}:{part}:{room}")
}

/// The outbox row of `message`, made by the ledger `name` from `source` as `part`, into
/// `room`: keyed [`row_key`], in the group `source`, with [`send_key`]'s transaction ID.
pub fn post(name: &str, source: &str, part: &str, room: &RoomId, message: &Message) -> Outgoing {
    Outgoing::new(row_key(source, part, room), room, message)
        .group(source)
        .send_key(&send_key(name, source, part))
}

/// [`post`] of a message the bot renders when it goes out ([`Outgoing::later`]).
pub fn later(name: &str, source: &str, part: &str, room: &RoomId) -> Outgoing {
    Outgoing::later(row_key(source, part, room), room)
        .group(source)
        .send_key(&send_key(name, source, part))
}

/// What became of the edits of one part, per room (boxed in [`Ledger::edit`]).
type EditFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<(OwnedRoomId, Edited)>>> + Send + 'a>>;

/// The name of a source's part as a live message ([`Ledger::edit`]).
fn live_id(source: &str, part: &str) -> String {
    format!("{source}:{part}")
}

/// The entries of an outbox are its sent rows: a row of `source` is one in its group or keyed
/// `"{source}:…"` (also rows queued before the ledger, in either order of part and room).
/// [`Store::record`] has nothing to do (the row holds its event once sent);
/// [`Store::forget`] drops the sent rows of the source.
pub struct FromOutbox<O: outbox::Store>(pub Outbox<O>);

impl<O: outbox::Store> FromOutbox<O> {
    fn sent(&self, source: &str) -> Result<Vec<outbox::Row>> {
        self.rows_of(source, &[State::Sent])
    }

    /// The rows in `states` of the messages made of `source` (not the edits and redactions of
    /// them).
    fn rows_of(&self, source: &str, states: &[State]) -> Result<Vec<outbox::Row>> {
        Ok(self
            .0
            .store()
            .rows(states)?
            .into_iter()
            .filter(|row| of_source(&row.key, row.group.as_deref(), source) && is_message(row))
            .collect())
    }
}

/// A row that posts a message of its own: not an edit or a redaction of another.
fn is_message(row: &outbox::Row) -> bool {
    row.of.is_none() && row.event_type != outbox::REDACTION
}

/// The key of the edit of the message made from `source` as `part` in `room`, as its
/// revision `revision` ([`Ledger::queue_edits`]).
pub fn edit_key(source: &str, part: &str, revision: &str, room: &RoomId) -> String {
    row_key(source, &format!("{part}/edit/{revision}"), room)
}

/// The messages of a source in the outbox, edited and taken away by rows of their own, which
/// wait for the server as posts do and survive a restart (the edits and deletions of a mirror,
/// whose source changes after it was posted).
impl<O: outbox::Store> Ledger<FromOutbox<O>> {
    /// The rows of the messages made of `source` that are or may yet be in their rooms (sent,
    /// or still to go, and not taken away), oldest first.
    pub async fn messages(&self, source: &str) -> Result<Vec<outbox::Row>> {
        let (inner, source) = (Arc::clone(&self.inner), source.to_owned());
        tokio::task::spawn_blocking(move || {
            let taken_away: std::collections::HashSet<String> = inner
                .store
                .0
                .store()
                .rows(&[State::Pending, State::Sending, State::Sent])?
                .into_iter()
                .filter(|row| row.event_type == outbox::REDACTION)
                .filter_map(|row| row.of)
                .collect();
            Ok(inner
                .store
                .rows_of(&source, &[State::Pending, State::Sending, State::Sent])?
                .into_iter()
                .filter(|row| !taken_away.contains(&row.key))
                .collect())
        })
        .await?
    }

    /// Whether `source` has messages and an edit to its revision `revision` is queued (or was
    /// sent) for each of them.
    pub async fn edits_queued(&self, source: &str, revision: &str) -> Result<bool> {
        let messages = self.messages(source).await?;
        if messages.is_empty() {
            return Ok(false);
        }
        let keys: std::collections::HashSet<String> = self
            .inner
            .store
            .0
            .rows()
            .await?
            .into_iter()
            .map(|row| row.key)
            .collect();
        Ok(messages.iter().all(|row| {
            let part = part_of(&row.key, source, &row.room);
            keys.contains(&edit_key(source, &part, revision, &row.room))
        }))
    }

    /// Edit each message of `source` to what `view` says for its part and row (its room, its
    /// file, when it was queued; `None`: it stays as it is), as the source's revision
    /// `revision`: one outbox row per message
    /// ([`Outgoing::edit_of`], keyed [`edit_key`], in the group `source`, a transaction ID from
    /// the ledger), behind the message in its room and aimed at its event, notifying nobody. A
    /// revision queued before is not queued again. How many were queued.
    pub async fn queue_edits(
        &self,
        source: &str,
        revision: &str,
        view: impl Fn(&str, &outbox::Row) -> Option<Message>,
    ) -> Result<usize> {
        let outbox = &self.inner.store.0;
        let mut queued = 0;
        for row in self.messages(source).await? {
            let part = part_of(&row.key, source, &row.room);
            let Some(message) = view(&part, &row) else {
                continue;
            };
            let key = edit_key(source, &part, revision, &row.room);
            let edit = Outgoing::edit_of(
                key,
                &row.room,
                row.key.clone(),
                &message,
                crate::format::Notify::Nobody,
            )
            .group(source)
            .send_key(&self.send_key(source, &format!("{part}/edit/{revision}")));
            if outbox.enqueue(edit).await? {
                queued += 1;
            }
        }
        Ok(queued)
    }

    /// Take away every message of `source`, with `reason`: one not tried yet is not sent at all
    /// (cancelled, and its edits that wait with it); one that is or may be in its room gets a
    /// redaction row ([`Outgoing::redaction_of`], aimed at its event once it has one, tried
    /// until it is gone). How many messages were taken away or will be.
    pub async fn queue_removal(&self, source: &str, reason: Option<&str>) -> Result<usize> {
        let outbox = &self.inner.store.0;
        let all = outbox.rows().await?;
        let of_it: Vec<&outbox::Row> = all
            .iter()
            .filter(|row| of_source(&row.key, row.group.as_deref(), source))
            .collect();
        let mut removed = 0;
        for row in &of_it {
            if row.state.is_open() && row.of.is_some() && row.event_type != outbox::REDACTION {
                // an edit that waits: not needed any more (one on its way goes, harmless)
                outbox.cancel(&row.key).await?;
            }
        }
        for row in of_it.into_iter().filter(|row| is_message(row)) {
            if !matches!(row.state, State::Pending | State::Sending | State::Sent) {
                continue;
            }
            if outbox.cancel(&row.key).await? == outbox::Change::Made {
                removed += 1;
                continue;
            }
            let part = part_of(&row.key, source, &row.room);
            let redaction = Outgoing::redaction_of(
                row_key(source, &format!("{part}/redaction"), &row.room),
                &row.room,
                row.key.clone(),
                reason,
            )
            .group(source)
            .send_key(&self.send_key(source, &format!("{part}/redaction")));
            outbox.enqueue(redaction).await?;
            removed += 1;
        }
        Ok(removed)
    }
}

impl<O: outbox::Store> Store for FromOutbox<O> {
    fn entries(&self, source: &str) -> Result<Vec<Entry>> {
        Ok(self
            .sent(source)?
            .into_iter()
            .filter_map(|row| {
                let event = row.event_id?;
                Some(Entry {
                    part: part_of(&row.key, source, &row.room),
                    room: row.room,
                    event,
                })
            })
            .collect())
    }

    fn record(&self, _source: &str, _entry: &Entry) -> Result<()> {
        Ok(())
    }

    fn forget(&self, source: &str) -> Result<()> {
        let ids: Vec<u64> = self.sent(source)?.iter().map(|row| row.id).collect();
        self.0.store().remove(&ids)
    }
}

/// Whether the outbox row keyed `key` in `group` is one of `source`'s.
fn of_source(key: &str, group: Option<&str>, source: &str) -> bool {
    group == Some(source)
        || key
            .strip_prefix(source)
            .is_some_and(|rest| rest.starts_with(':'))
}

/// The part of `source`'s row keyed `key` in `room`: the key without the source and the room
/// (`"{source}:{part}:{room}"`, and `"{source}:{room}:{part}"` as some bots keyed them before).
pub fn part_of(key: &str, source: &str, room: &RoomId) -> String {
    let rest = key.strip_prefix(source).unwrap_or(key);
    rest.replacen(room.as_str(), "", 1)
        .split(':')
        .filter(|piece| !piece.is_empty())
        .collect::<Vec<_>>()
        .join(":")
}
