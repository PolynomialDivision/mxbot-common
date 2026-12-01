//! Reactions as buttons: what a reaction's key means, putting buttons under a message and
//! keeping them in line ([`seed`], [`align`], the bot's [`Buttons`]), taking a resident's tap
//! away again ([`consume`]) and reading the reactions a message has on the server ([`collect`]).
//!
//! Clients send the same emoji with or without a variation selector (`✅` and
//! `✅` + U+FE0F), so keys are compared without them. Skin tones and ZWJ
//! sequences stay part of the key: a bot that accepts `🙋🏽` for `🙋` says so
//! itself.

use std::{collections::BTreeMap, time::Duration};

use matrix_sdk::{
    room::{IncludeRelations, RelationsOptions},
    ruma::{
        api::error::ErrorKind,
        events::{
            reaction::{ReactionEventContent, SyncReactionEvent},
            relation::{Annotation, RelationType},
            AnySyncMessageLikeEvent, AnySyncTimelineEvent,
        },
        EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedTransactionId, OwnedUserId,
        TransactionId, UInt, UserId,
    },
    Room,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::send::{classify_error, send_content, Occurrence, Retry, SendKey};

/// A reaction `reaction` to `target` under `key`; the reaction's event ID (to take it back:
/// [`unreact`]). Reactions go out unencrypted, also in encrypted rooms (the SDK does not
/// encrypt them).
pub async fn react(
    room: &Room,
    target: &EventId,
    reaction: &str,
    key: &SendKey,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    let content =
        ReactionEventContent::new(Annotation::new(target.to_owned(), reaction.to_owned()));
    send_content(
        room,
        &content,
        &key.txn_in(room.room_id()),
        Retry::default(),
    )
    .await
}

/// Take back the bot's reaction `reaction` (its event ID) under `key`: a redaction.
pub async fn unreact(
    room: &Room,
    reaction: &EventId,
    key: &SendKey,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    crate::send::redact(room, reaction, None, key).await
}

/// Reaction buttons `keys` under `target`, one after the other, the n-th under `key.part(n)`;
/// each one's result. Best effort: a button that fails does not stop the next.
pub async fn buttons<K: AsRef<str>>(
    room: &Room,
    target: &EventId,
    keys: &[K],
    key: &SendKey,
) -> Vec<Result<OwnedEventId, matrix_sdk::Error>> {
    let mut sent = Vec::with_capacity(keys.len());
    for (n, button) in keys.iter().enumerate() {
        sent.push(react(room, target, button.as_ref(), &key.part(n)).await);
    }
    sent
}

// ── The bot's buttons under a message ───────────────────────────────────────

/// The bot's own reactions under one message, in the order they were put there: each one's
/// key and event. What [`seed`] and [`align`] leave there; a bot may keep it (it is
/// serialisable) to take the buttons back later, or hand it to [`align`] next time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Buttons(pub Vec<(String, OwnedEventId)>);

impl Buttons {
    /// The keys, in order.
    pub fn keys(&self) -> Vec<&str> {
        self.0.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Whether these are `want`, in that order (variation selectors aside).
    pub fn are<K: AsRef<str>>(&self, want: &[K]) -> bool {
        self.0.len() == want.len() && kept(self, want) == want.len()
    }

    /// The reaction event of the button `key`.
    pub fn event_of(&self, key: &str) -> Option<&OwnedEventId> {
        self.0
            .iter()
            .find(|(had, _)| is_one_of(had, &[key]))
            .map(|(_, event)| event)
    }
}

/// How many of `had`'s buttons stay when `want` is to be shown: those that already fit, a
/// common start. (A client orders a message's reactions by when each key first came, so a
/// button can only be added after the ones that stay.)
fn kept<K: AsRef<str>>(had: &Buttons, want: &[K]) -> usize {
    had.0
        .iter()
        .zip(want)
        .take_while(|((key, _), want)| is_one_of(key, &[want.as_ref()]))
        .count()
}

/// Put the buttons `keys` under `target`, one after the other, the n-th under `key.part(n)`
/// (so the same seeding after a restart is answered with the reactions already there). A
/// button the server says is there already (the bot reacted with it before, under another
/// key) is looked up and counted. Best effort: one that cannot be added is logged and
/// missing from the result.
pub async fn seed<K: AsRef<str>>(
    room: &Room,
    target: &EventId,
    keys: &[K],
    key: &SendKey,
) -> Buttons {
    let mut placed = Buttons::default();
    add(room, target, keys, key, 0, &mut placed).await;
    placed
}

/// Add `keys` under `target` to `placed`, the n-th under `key.part(first + n)`.
async fn add<K: AsRef<str>>(
    room: &Room,
    target: &EventId,
    keys: &[K],
    key: &SendKey,
    first: usize,
    placed: &mut Buttons,
) {
    let mut on_server: Option<Buttons> = None;
    for (n, button) in keys.iter().enumerate() {
        let button = button.as_ref();
        let event = match react(room, target, button, &key.part(first + n)).await {
            Ok(event) => Some(event),
            Err(error) if is_duplicate(&error) => {
                if on_server.is_none() {
                    on_server = collect(room, target).await.ok().map(|c| c.own());
                }
                on_server
                    .as_ref()
                    .and_then(|own| own.event_of(button).cloned())
            }
            Err(error) => {
                warn!(room_id = %room.room_id(), event_id = %target, button, "Could not add a reaction button: {error}");
                None
            }
        };
        if let Some(event) = event {
            placed.0.push((button.to_owned(), event));
        }
    }
}

/// Bring the bot's buttons under `target` in line with `want`: those that already fit (a
/// common start) stay, the rest are taken back and the missing ones added after them, so
/// every button shown works and they keep `want`'s order. `had`: the buttons the bot knows
/// are there; `None` reads them from the server ([`collect`]), and when that fails nothing is
/// changed. `key` names this change (each change its own, e.g. the edit's): its parts are the
/// redactions and the new reactions. Returns the buttons there now.
pub async fn align<K: AsRef<str>>(
    room: &Room,
    target: &EventId,
    had: Option<&Buttons>,
    want: &[K],
    key: &SendKey,
) -> Option<Buttons> {
    let had = match had {
        Some(had) => had.clone(),
        None => match collect(room, target).await {
            Ok(collected) => collected.own(),
            Err(error) => {
                debug!(room_id = %room.room_id(), event_id = %target, "Could not read the buttons back: {error}");
                return None;
            }
        },
    };
    let keep = kept(&had, want);
    let mut now = Buttons(had.0[..keep].to_vec());
    if keep == had.0.len() && keep == want.len() {
        return Some(now);
    }
    for (n, (button, event)) in had.0[keep..].iter().enumerate() {
        if let Err(error) = unreact(room, event, &key.part(Occurrence::id(format!("off{n}")))).await
        {
            // still there, and still working: counted, so it is taken back next time
            warn!(room_id = %room.room_id(), event_id = %target, button, "Could not take a reaction button back: {error}");
            now.0.push((button.clone(), event.clone()));
        }
    }
    if now.0.len() > keep {
        // a button that would not go: the new ones are not added behind it
        return Some(now);
    }
    add(room, target, &want[keep..], key, keep, &mut now).await;
    Some(now)
}

/// The homeserver refused a reaction because the same one is already there.
fn is_duplicate(error: &matrix_sdk::Error) -> bool {
    matches!(
        error,
        matrix_sdk::Error::Http(http)
            if matches!(http.client_api_error_kind(), Some(ErrorKind::DuplicateAnnotation))
    )
}

/// Take a resident's tap `tap` away again, so the same button can be pressed next time: a
/// redaction under `key`, if the bot may redact other people's events in `room` (its power
/// levels as the client knows them); whether it went. Without that power the tap stays and
/// nothing is sent. The same `key` for the same tap: handed over twice, it is redacted once.
pub async fn consume(room: &Room, tap: &EventId, key: &SendKey) -> bool {
    let Some(bot) = room.client().user_id().map(ToOwned::to_owned) else {
        return false;
    };
    let allowed = room
        .power_levels()
        .await
        .is_ok_and(|levels| levels.user_can_redact_event_of_other(&bot));
    if !allowed {
        debug!(room_id = %room.room_id(), "No power to take taps away; leaving them");
        return false;
    }
    match crate::send::redact(room, tap, None, key).await {
        Ok(_) => true,
        Err(error) => {
            debug!(room_id = %room.room_id(), "Could not take a tap away: {error}");
            false
        }
    }
}

// ── Reading the reactions back ──────────────────────────────────────────────

/// One reaction on a message, as the server has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tap {
    pub sender: OwnedUserId,
    /// The key as sent (compare with [`is_one_of`]).
    pub key: String,
    pub event: OwnedEventId,
    /// When the server received it.
    pub at: MilliSecondsSinceUnixEpoch,
}

/// The reactions a message has on the server ([`collect`]): all of them, the newest first,
/// without the ones taken back (redacted).
#[derive(Clone, Debug, Default)]
pub struct Collected {
    /// The bot's own user.
    pub own: Option<OwnedUserId>,
    pub taps: Vec<Tap>,
    /// Reactions that could not be decrypted (encrypted by a client, no key): not in `taps`.
    pub undecryptable: usize,
}

impl Collected {
    /// Each person's latest reaction among those `counts` accepts (by key), not the bot's own:
    /// what someone chose, if their client did not take an earlier choice back.
    pub fn latest_per_sender(&self, counts: impl Fn(&str) -> bool) -> BTreeMap<OwnedUserId, &Tap> {
        let mut latest = BTreeMap::new();
        for tap in &self.taps {
            if Some(&tap.sender) == self.own.as_ref() || !counts(&tap.key) {
                continue;
            }
            latest.entry(tap.sender.clone()).or_insert(tap);
        }
        latest
    }

    /// `user`'s reactions, the oldest first.
    pub fn of(&self, user: &UserId) -> Vec<&Tap> {
        self.taps
            .iter()
            .rev()
            .filter(|t| t.sender == user)
            .collect()
    }

    /// The bot's own reactions as buttons, the oldest first, one per key (the first).
    pub fn own(&self) -> Buttons {
        let mut buttons = Buttons::default();
        let Some(own) = &self.own else {
            return buttons;
        };
        for tap in self.of(own) {
            if buttons.event_of(&tap.key).is_none() {
                buttons.0.push((tap.key.clone(), tap.event.clone()));
            }
        }
        buttons
    }
}

/// Events per page of `/relations`.
const PAGE: u32 = 100;
/// Pages read at most: a message with more reactions (or edits) is not read whole (an error).
pub(crate) const MAX_PAGES: usize = 50;
/// How long one page may take.
const PAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Pauses before the second, third and fourth try of a page that failed in a way the server
/// may get over.
const PAGE_PAUSES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// The reactions on `target` as the server has them now, every page, decrypted where they
/// came encrypted (filtered by relation, not by event type: an encrypted reaction is an
/// `m.room.encrypted` event on the wire). A page that fails in a way the server may get over
/// is tried again (four tries); an error means the server's view could not be read whole,
/// and nothing of it is returned.
pub async fn collect(room: &Room, target: &EventId) -> Result<Collected, matrix_sdk::Error> {
    let mut collected = Collected {
        own: room.client().user_id().map(ToOwned::to_owned),
        ..Collected::default()
    };
    let mut from: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = relations_page(room, target, RelationType::Annotation, from.clone()).await?;
        for event in &page.chunk {
            if event.kind.is_utd() {
                collected.undecryptable += 1;
                continue;
            }
            let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Reaction(
                SyncReactionEvent::Original(reaction),
            ))) = event.raw().deserialize()
            else {
                continue;
            };
            collected.taps.push(Tap {
                sender: reaction.sender,
                key: reaction.content.relates_to.key,
                event: reaction.event_id,
                at: reaction.origin_server_ts,
            });
        }
        match page.next_batch_token {
            Some(next) => from = Some(next),
            None => {
                // newest first; the server's order where two came in the same millisecond
                collected.taps.sort_by_key(|tap| std::cmp::Reverse(tap.at));
                return Ok(collected);
            }
        }
    }
    Err(matrix_sdk::Error::UnknownError(
        "more reactions than are read back".into(),
    ))
}

/// One page of the events relating to `target` by `relation`, tried again (four tries) when it
/// fails in a way the server may get over.
pub(crate) async fn relations_page(
    room: &Room,
    target: &EventId,
    relation: RelationType,
    from: Option<String>,
) -> Result<matrix_sdk::room::Relations, matrix_sdk::Error> {
    let mut pauses = PAGE_PAUSES.iter();
    loop {
        let options = RelationsOptions {
            from: from.clone(),
            include_relations: IncludeRelations::RelationsOfType(relation.clone()),
            limit: Some(UInt::from(PAGE)),
            ..Default::default()
        };
        let error =
            match tokio::time::timeout(PAGE_TIMEOUT, room.relations(target.to_owned(), options))
                .await
            {
                Ok(Ok(page)) => return Ok(page),
                Ok(Err(error)) => error,
                Err(_) => crate::send::deadline_passed(),
            };
        match (classify_error(&error).0, pauses.next()) {
            (true, Some(_)) if crate::send::quick_retries() => {
                tokio::time::sleep(Duration::from_millis(1)).await
            }
            (true, Some(pause)) => tokio::time::sleep(*pause).await,
            _ => return Err(error),
        }
    }
}

/// A reaction key without variation selectors (U+FE00 to U+FE0F).
pub fn key(raw: &str) -> String {
    raw.chars()
        .filter(|c| !('\u{FE00}'..='\u{FE0F}').contains(c))
        .collect()
}

/// Whether a reaction key is one of `keys`, variation selectors aside.
pub fn is_one_of(raw: &str, keys: &[&str]) -> bool {
    let raw = key(raw);
    keys.iter().any(|candidate| key(candidate) == raw)
}

/// React to `event_id` with each of `keys`, so people have buttons to tap.
/// Best effort: a button that cannot be sent (after retries) is logged.
///
/// With `txn`, the buttons have stable transaction IDs (the first `txn`
/// itself, the next ones `txn-1`, `txn-2`, …): seeding again after a restart
/// returns the buttons already there instead of reacting twice.
///
/// Deprecated (kept for one phase): [`buttons`] with a [`SendKey`].
pub async fn add_buttons<K: AsRef<str>>(
    room: &Room,
    event_id: &EventId,
    keys: &[K],
    txn: Option<&str>,
) {
    for (index, button) in keys.iter().enumerate() {
        let button = button.as_ref();
        let reaction =
            ReactionEventContent::new(Annotation::new(event_id.to_owned(), button.to_owned()));
        let txn: OwnedTransactionId = match (txn, index) {
            (None, _) => TransactionId::new(),
            (Some(txn), 0) => txn.into(),
            (Some(txn), _) => format!("{txn}-{index}").into(),
        };
        if let Err(e) = send_content(room, &reaction, &txn, Retry::default()).await {
            warn!(room_id = %room.room_id(), %event_id, button, "Could not add a reaction button: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variation_selectors_do_not_count() {
        assert_eq!(key("✅\u{fe0f}"), "✅");
        assert_eq!(key("✔\u{fe0e}"), "✔");
        assert_eq!(key("🙋🏽"), "🙋🏽");
        assert!(is_one_of("☑\u{fe0f}", &["✅", "☑"]));
        assert!(is_one_of("↩", &["↩️"]));
        assert!(!is_one_of("✅✅", &["✅"]));
        assert!(!is_one_of("🙋🏽", &["🙋"]));
        assert!(!is_one_of("", &["✅"]));
    }
}
