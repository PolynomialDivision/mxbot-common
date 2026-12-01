//! Reactions as buttons: what a reaction's key means, putting buttons under a message and
//! keeping them in line ([`seed`], [`align`], the bot's [`Buttons`]), taking a resident's tap
//! away again ([`consume`]) and reading the reactions a message has on the server ([`collect`]).
//! A state of what the bot does with someone's message, as its one reaction on it ([`mark`]).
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
        EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedUserId, UInt, UserId,
    },
    Room,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::send::{classify_error, send_content, Occurrence, Retry, SendKey, Target};

/// A reaction `reaction` to `target` under `key`; the reaction's event ID (to take it back:
/// [`unreact`]). Reactions go out unencrypted, also in encrypted rooms (the SDK does not
/// encrypt them).
pub async fn react(
    room: &Room,
    target: &EventId,
    reaction: &str,
    key: &SendKey,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    react_with(room, target, reaction, key, Retry::default()).await
}

/// [`react`] with `retry`.
async fn react_with(
    room: &Room,
    target: &EventId,
    reaction: &str,
    key: &SendKey,
    retry: Retry,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    let content =
        ReactionEventContent::new(Annotation::new(target.to_owned(), reaction.to_owned()));
    send_content(room, &content, &key.txn_in(room.room_id()), retry).await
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

// ── The bot's one mark on someone's message ────────────────────────────────

/// What became of a [`mark`].
#[derive(Debug, PartialEq, Eq)]
pub enum Marked {
    /// The message carries the mark now as the bot's only reaction (none, when none was asked
    /// for).
    Shown,
    /// The message is not there any more (taken away, or the server does not know it):
    /// nothing was changed on it.
    Gone,
    /// The server could not be asked, or did not take a change, in a way it may get over:
    /// mark again later, with the same key. A mark taken back before the new one could be set
    /// stays taken back until then, so two never show at once.
    Unsure(String),
    /// The server refused a change for good (the bot may not react or redact there).
    Refused(String),
}

/// Show `mark` as the bot's one reaction on `target`, someone's message (a state of what the
/// bot does with it: 📤, later ✅), or none: the bot's other reactions on it are taken back
/// first, then the mark is added if it is missing. Read from the server each time, so the
/// same call after a restart, or again, changes only what is not so yet; a message taken
/// away gets no mark. `key` names this change (each change its own, e.g. an outbox row's
/// [`crate::outbox::Row::send_key`]): its parts name the redactions and the reaction, so a try
/// repeated after a restart is answered with what the first one did. At most `retry`'s
/// attempts per request.
pub async fn mark(
    room: &Room,
    target: &EventId,
    mark: Option<&str>,
    key: &SendKey,
    retry: Retry,
) -> Marked {
    mark_scoped(room, target, mark, None, key, retry).await
}

/// [`mark`] among `among` only: the bot's reactions on `target` with one of those keys are
/// taken back (but the one asked for), its other reactions stay. For a mark that comes and goes
/// beside others the bot keeps there (👀 while it works, [`crate::working`]).
pub async fn mark_among(
    room: &Room,
    target: &EventId,
    mark: Option<&str>,
    among: &[&str],
    key: &SendKey,
    retry: Retry,
) -> Marked {
    mark_scoped(room, target, mark, Some(among), key, retry).await
}

async fn mark_scoped(
    room: &Room,
    target: &EventId,
    mark: Option<&str>,
    among: Option<&[&str]>,
    key: &SendKey,
    retry: Retry,
) -> Marked {
    match crate::send::target(room, target).await {
        Target::There { .. } => {}
        Target::Gone => return Marked::Gone,
        Target::Unsure(error) => return Marked::Unsure(format!("reading the message: {error}")),
    }
    let collected = match collect(room, target).await {
        Ok(collected) => collected,
        Err(error) => return failed("reading its reactions", &error),
    };
    let Some(own) = collected.own.clone() else {
        return Marked::Unsure("the bot's own user is not known".to_owned());
    };
    let mut shown = false;
    for tap in collected.of(&own) {
        if mark.is_some_and(|mark| is_one_of(&tap.key, &[mark])) && !shown {
            shown = true;
            continue;
        }
        if among.is_some_and(|among| !is_one_of(&tap.key, among)) {
            continue;
        }
        let off = key.part(Occurrence::id(format!("off:{}", tap.event)));
        match crate::send::redact_with(room, &tap.event, None, &off, retry).await {
            Ok(_) => {}
            Err(error) if matches!(error.client_api_error_kind(), Some(ErrorKind::NotFound)) => {}
            Err(error) => return failed("taking a mark back", &error),
        }
    }
    let Some(mark) = mark.filter(|_| !shown) else {
        return Marked::Shown;
    };
    match react_with(room, target, mark, &key.part("on"), retry).await {
        Ok(_) => Marked::Shown,
        Err(error) if is_duplicate(&error) => Marked::Shown,
        Err(error) => failed("setting the mark", &error),
    }
}

/// [`Marked`] for a request that failed while `doing`.
fn failed(doing: &str, error: &matrix_sdk::Error) -> Marked {
    if classify_error(error).0 {
        Marked::Unsure(format!("{doing}: {error}"))
    } else {
        Marked::Refused(format!("{doing}: {error}"))
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        send::{target, Target},
        testing::{
            matrix_error, quick_retries, security,
            wiremock::{matchers, Mock, ResponseTemplate},
            Homeserver,
        },
    };
    use matrix_sdk::ruma::{event_id, room_id, RoomId};
    use serde_json::json;

    const ROOM: &str = "!room:example.org";
    const HERS: &str = "$hers:example.org";

    /// A message of Alice's in the room, as the server serves it at `/event` (`thread`: in
    /// that thread; `taken_away`: redacted).
    fn her_message(thread: Option<&str>, taken_away: bool) -> serde_json::Value {
        let mut event = json!({
            "type": "m.room.message", "event_id": HERS, "room_id": ROOM,
            "sender": "@alice:example.org", "origin_server_ts": 1,
            "content": {"msgtype": "m.text", "body": "to the list"},
        });
        if let Some(root) = thread {
            event["content"]["m.relates_to"] = json!({"rel_type": "m.thread", "event_id": root,
                "is_falling_back": true, "m.in_reply_to": {"event_id": root}});
        }
        if taken_away {
            event["content"] = json!({});
            event["unsigned"] = json!({"redacted_because": {"type": "m.room.redaction",
                "event_id": "$gone", "sender": "@alice:example.org", "origin_server_ts": 2,
                "redacts": HERS, "content": {}}});
        }
        event
    }

    /// The bot in `ROOM` on a server that takes its sends and keeps its reactions; Alice's
    /// message served as `answer` gives it (priority `priority`: lower wins).
    async fn bench() -> (Homeserver, Room, tempfile::TempDir) {
        let server = Homeserver::new().await;
        let dir = tempfile::tempdir().unwrap();
        let bot = server
            .start_bot(&dir.path().join("bot"), &security(""))
            .await
            .unwrap();
        server.join(&bot, room_id!("!room:example.org")).await;
        server.accept_sends().await;
        server.serves_reactions_it_made().await;
        serve(&server, her_message(None, false), 5).await;
        let room = bot
            .client
            .get_room(<&RoomId>::try_from(ROOM).unwrap())
            .unwrap();
        (server, room, dir)
    }

    async fn serve(server: &Homeserver, answer: serde_json::Value, priority: u8) {
        Mock::given(matchers::method("GET"))
            .and(matchers::path_regex(r"/rooms/[^/]+/event/(%24|\$)hers"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .with_priority(priority)
            .mount(server.server().server())
            .await;
    }

    /// The bot's reactions on Alice's message, as the server holds them.
    async fn marks(room: &Room) -> Vec<String> {
        collect(room, event_id!("$hers:example.org"))
            .await
            .unwrap()
            .own()
            .keys()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn change(n: u32) -> SendKey {
        SendKey::stored(format!("row-{n}"))
    }

    #[tokio::test]
    async fn a_mark_among_some_leaves_the_bots_other_reactions_alone() {
        let (_server, room, _dir) = bench().await;
        let hers = event_id!("$hers:example.org");
        let retry = Retry::default();
        assert_eq!(
            mark(&room, hers, Some("📤"), &change(1), retry).await,
            Marked::Shown
        );
        let eyes = mark_among(&room, hers, Some("👀"), &["👀"], &change(2), retry).await;
        assert_eq!(eyes, Marked::Shown);
        assert_eq!(marks(&room).await, ["📤", "👀"]);
        let off = mark_among(&room, hers, None, &["👀"], &change(3), retry).await;
        assert_eq!(off, Marked::Shown);
        assert_eq!(marks(&room).await, ["📤"]);
    }

    #[tokio::test]
    async fn a_mark_takes_the_place_of_the_one_before_and_the_same_again_changes_nothing() {
        let (server, room, _dir) = bench().await;
        let hers = event_id!("$hers:example.org");
        let at = |marked| (marked, Marked::Shown);
        let (a, b) = at(mark(&room, hers, Some("📤"), &change(1), Retry::default()).await);
        assert_eq!(a, b);
        assert_eq!(marks(&room).await, ["📤"]);
        let (a, b) = at(mark(
            &room,
            hers,
            Some("✅\u{fe0f}"),
            &change(2),
            Retry::default(),
        )
        .await);
        assert_eq!(a, b);
        assert_eq!(marks(&room).await, ["✅\u{fe0f}"]);
        let puts = server.sent().await.len();
        // the same change again (a restart after it), and an older one coming late
        for (n, key) in [(2, "✅"), (2, "✅\u{fe0f}")] {
            let (a, b) = at(mark(&room, hers, Some(key), &change(n), Retry::default()).await);
            assert_eq!(a, b);
        }
        assert_eq!(server.sent().await.len(), puts, "nothing sent again");
        let kinds: Vec<_> = server
            .sent()
            .await
            .into_iter()
            .map(|sent| {
                let what = sent.key().or(sent.redacts()).map(str::to_owned);
                (sent.event_type, what)
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ("m.reaction".to_owned(), Some("📤".to_owned())),
                ("m.room.redaction".to_owned(), Some("$sent-1".to_owned())),
                ("m.reaction".to_owned(), Some("✅\u{fe0f}".to_owned())),
            ],
            "taken back before the new one is set"
        );
        // no mark at all
        let (a, b) = at(mark(&room, hers, None, &change(3), Retry::default()).await);
        assert_eq!(a, b);
        assert!(marks(&room).await.is_empty());
    }

    #[tokio::test]
    async fn a_message_taken_away_gets_no_mark_and_one_the_server_does_not_know_neither() {
        let (server, room, _dir) = bench().await;
        let hers = event_id!("$hers:example.org");
        serve(&server, her_message(None, true), 1).await;
        assert_eq!(
            mark(&room, hers, Some("📤"), &change(1), Retry::default()).await,
            Marked::Gone
        );
        let unknown = event_id!("$unknown:example.org");
        Mock::given(matchers::method("GET"))
            .and(matchers::path_regex(r"/event/(%24|\$)unknown"))
            .respond_with(matrix_error(404, "M_NOT_FOUND"))
            .mount(server.server().server())
            .await;
        assert_eq!(
            mark(&room, unknown, Some("📤"), &change(2), Retry::default()).await,
            Marked::Gone
        );
        assert!(server.sent().await.is_empty());
    }

    #[tokio::test]
    async fn a_mark_while_the_homeserver_is_away_waits_and_never_shows_two() {
        quick_retries();
        let (server, room, _dir) = bench().await;
        let hers = event_id!("$hers:example.org");
        mark(&room, hers, Some("📤"), &change(1), Retry::default()).await;
        let away = server.away().await;
        away.set(true);
        assert!(matches!(
            mark(&room, hers, Some("✅"), &change(2), Retry::default()).await,
            Marked::Unsure(_)
        ));
        away.set(false);
        // the redaction went through, then the server went away before the new mark
        Mock::given(matchers::method("PUT"))
            .and(matchers::path_regex(r"/send/m\.reaction/"))
            .respond_with(matrix_error(503, "M_UNKNOWN"))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(server.server().server())
            .await;
        assert!(matches!(
            mark(&room, hers, Some("✅"), &change(2), Retry::default()).await,
            Marked::Unsure(_)
        ));
        assert!(
            marks(&room).await.is_empty(),
            "the old one gone, no two at once"
        );
        assert_eq!(
            mark(&room, hers, Some("✅"), &change(2), Retry::default()).await,
            Marked::Shown
        );
        assert_eq!(marks(&room).await, ["✅"]);
        let reactions: Vec<_> = server
            .sent()
            .await
            .into_iter()
            .filter(|sent| sent.event_type == "m.reaction")
            .map(|sent| sent.key().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            reactions,
            ["📤", "✅", "✅", "✅"],
            "one ✅ tried three times"
        );
    }

    #[tokio::test]
    async fn a_mark_the_server_refuses_for_good_is_refused() {
        let (server, room, _dir) = bench().await;
        Mock::given(matchers::method("PUT"))
            .and(matchers::path_regex(r"/send/m\.reaction/"))
            .respond_with(matrix_error(403, "M_FORBIDDEN"))
            .with_priority(1)
            .mount(server.server().server())
            .await;
        let marked = mark(
            &room,
            event_id!("$hers:example.org"),
            Some("📤"),
            &change(1),
            Retry::default(),
        )
        .await;
        assert!(matches!(marked, Marked::Refused(_)), "{marked:?}");
    }

    #[tokio::test]
    async fn target_says_where_an_answer_goes_and_whether_the_message_is_gone() {
        quick_retries();
        let (server, room, _dir) = bench().await;
        let hers = event_id!("$hers:example.org");
        let thread_of = |found: Target| match found {
            Target::There { thread } => thread.to_string(),
            other => format!("{other:?}"),
        };
        assert_eq!(thread_of(target(&room, hers).await), HERS);
        serve(&server, her_message(Some("$root:example.org"), false), 4).await;
        assert_eq!(thread_of(target(&room, hers).await), "$root:example.org");
        let away = server.away().await;
        away.set(true);
        assert!(matches!(target(&room, hers).await, Target::Unsure(_)));
        away.set(false);
        serve(&server, her_message(Some("$root:example.org"), true), 3).await;
        assert!(matches!(target(&room, hers).await, Target::Gone));
    }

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
