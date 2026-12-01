//! Events as the pipeline hands them to a bot: one header ([`Event`]) and what happened.
//!
//! Made from the SDK's timeline events, the same way whether they came in a sync, after a gap,
//! late decrypted or fetched again ([`normalise`]): an edit's new text from `m.new_content`, a
//! message's body without the reply fallback, its thread root, the target of a redaction in
//! both room-version shapes.

use std::sync::Arc;

use matrix_sdk::{
    deserialized_responses::{EncryptionInfo, TimelineEvent, TimelineEventKind},
    ruma::{
        events::{
            reaction::OriginalSyncReactionEvent,
            relation::RelationType,
            room::{
                member::{MembershipState, OriginalSyncRoomMemberEvent},
                message::{
                    MessageType, OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContent,
                    RoomMessageEventContentWithoutRelation,
                },
                redaction::{OriginalSyncRoomRedactionEvent, SyncRoomRedactionEvent},
            },
            AnySyncMessageLikeEvent, AnySyncStateEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
            SyncStateEvent,
        },
        serde::Raw,
        EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedUserId, UserId,
    },
    Room,
};

pub use super::ledger::Origin;

/// What every event a bot gets carries.
#[derive(Clone, Debug)]
pub struct Event {
    pub room: Room,
    pub event_id: OwnedEventId,
    pub sender: OwnedUserId,
    /// The sender's homeserver's clock.
    pub sent_at: MilliSecondsSinceUnixEpoch,
    /// How it was encrypted; `None`: sent in the clear (reactions and redactions always are).
    pub encryption: Option<Arc<EncryptionInfo>>,
    pub origin: Origin,
    /// Sent by an admin in their direct chat with the bot, and it passed what the admin console
    /// asks there (encrypted, a trusted device if so configured): a command here runs as the
    /// admin's, the answer belongs in this room.
    pub console: bool,
    /// The event as it came (decrypted), for what this type does not carry.
    pub raw: Raw<AnySyncTimelineEvent>,
}

impl Event {
    /// The sender's display name in the room, if the room's member list knows it.
    pub async fn sender_name(&self) -> Option<String> {
        self.room
            .get_member(&self.sender)
            .await
            .ok()
            .flatten()
            .and_then(|member| member.display_name().map(str::to_owned))
    }

    /// Whether the room is encrypted (as the bot's store knows it).
    pub fn room_is_encrypted(&self) -> bool {
        self.room.encryption_state().is_encrypted()
    }
}

/// A message someone sent (not an edit: [`Edit`]).
#[derive(Clone, Debug)]
pub struct Said {
    /// The whole content (media sources, formatted body, mentions, relation).
    pub content: RoomMessageEventContent,
    /// The text: the body of a text, notice or emote, the caption or file name of media; the
    /// quoted reply fallback (`> …` lines at the top) removed.
    pub body: String,
}

impl Said {
    /// The body as sent, the reply fallback included.
    pub fn raw_body(&self) -> &str {
        self.content.body()
    }

    pub fn msgtype(&self) -> &MessageType {
        &self.content.msgtype
    }

    /// A text message (`m.text`), the kind commands come in.
    pub fn is_text(&self) -> bool {
        matches!(self.content.msgtype, MessageType::Text(_))
    }

    /// The thread it is in, if any.
    pub fn thread_root(&self) -> Option<&OwnedEventId> {
        match &self.content.relates_to {
            Some(Relation::Thread(thread)) => Some(&thread.event_id),
            _ => None,
        }
    }

    /// What it answers: a reply's target, or the message it replies to inside a thread (not the
    /// thread's fallback, which only points at the latest message).
    pub fn replied_to(&self) -> Option<&OwnedEventId> {
        match &self.content.relates_to {
            Some(Relation::Reply(reply)) => Some(&reply.in_reply_to.event_id),
            Some(Relation::Thread(thread)) if !thread.is_falling_back => {
                thread.in_reply_to.as_ref().map(|r| &r.event_id)
            }
            _ => None,
        }
    }
}

/// An edit of an earlier message (`m.replace`).
#[derive(Clone, Debug)]
pub struct Edit {
    /// The message edited.
    pub target: OwnedEventId,
    /// Its new content (`m.new_content`), not the `* …` fallback.
    pub new_content: RoomMessageEventContentWithoutRelation,
    /// The new text, as [`Said::body`].
    pub body: String,
}

/// The message an edit replaces, as far as the edit counts. The spec ignores an `m.replace`
/// that is not by the original's sender, and a server does not refuse one: a bot that acts on
/// edits of others' messages acts only on one by the original's sender.
#[derive(Clone, Debug)]
pub enum Original {
    /// By the original's sender: the edit counts. The original as the server has it (decrypted
    /// if the bot can, redacted if it was).
    BySender(Box<TimelineEvent>),
    /// Another's message, or one the server does not show the bot: the edit does not count.
    NotBySender,
    /// The server gave no answer: ask again later ([`crate::private::ASK_AGAIN`]).
    Unsure,
}

impl Edit {
    /// The message this edit (`event`) replaces, asked of the server ([`Original::ask`]), for a
    /// bot that did not keep its sender (one that did compares it with [`Event::sender`]).
    pub async fn original(&self, event: &Event) -> Original {
        Original::ask(&event.room, &self.target, &event.sender).await
    }
}

impl Original {
    /// The message `target` in `room`, asked of the server (`Room::event`), against the edit's
    /// sender `editor`.
    pub async fn ask(room: &Room, target: &EventId, editor: &UserId) -> Self {
        let original = match room.event(target, None).await {
            Ok(original) => original,
            Err(error) if crate::send::classify_error(&error).0 => {
                tracing::warn!(room_id = %room.room_id(), %target,
                    "The message an edit replaces could not be read (asked again later): {error}");
                return Original::Unsure;
            }
            Err(error) => {
                tracing::info!(room_id = %room.room_id(), %target,
                    "The message an edit replaces is not there: the edit does not count ({error})");
                return Original::NotBySender;
            }
        };
        match original.raw().get_field::<OwnedUserId>("sender") {
            Ok(Some(sender)) if sender == editor => Original::BySender(Box::new(original)),
            _ => {
                tracing::info!(room_id = %room.room_id(), %target,
                    "An edit not by the sender of the message it replaces: it does not count");
                Original::NotBySender
            }
        }
    }
}

/// An edit the server has of a message ([`edits`]).
#[derive(Clone, Debug)]
pub struct Edited {
    pub edit: Edit,
    /// The edit's event.
    pub event: OwnedEventId,
    /// When the server received it.
    pub at: MilliSecondsSinceUnixEpoch,
}

/// The edits of `target` that count, as the server has them now: by `sender` (the original's;
/// another's `m.replace` does not count), every page, decrypted where the bot can (one it cannot
/// decrypt is left out), the newest first. For a bot that reads another's message as it reads
/// now. A page that fails in a way the server may get over is tried again, as in
/// [`crate::reaction::collect`]; an error means the edits could not be read whole, and nothing
/// of them is returned.
pub async fn edits(
    room: &Room,
    target: &EventId,
    sender: &UserId,
) -> Result<Vec<Edited>, matrix_sdk::Error> {
    let mut edits = Vec::new();
    let mut from: Option<String> = None;
    for _ in 0..crate::reaction::MAX_PAGES {
        let page =
            crate::reaction::relations_page(room, target, RelationType::Replacement, from).await?;
        for event in &page.chunk {
            let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
                SyncMessageLikeEvent::Original(message),
            ))) = event.raw().deserialize()
            else {
                continue;
            };
            if message.sender != sender {
                continue;
            }
            match read_message(message.content) {
                Some(Read::Edit(edit)) if edit.target == target => edits.push(Edited {
                    edit,
                    event: message.event_id,
                    at: message.origin_server_ts,
                }),
                _ => {}
            }
        }
        match page.next_batch_token {
            Some(next) => from = Some(next),
            None => {
                edits.sort_by_key(|edited| std::cmp::Reverse(edited.at));
                return Ok(edits);
            }
        }
    }
    Err(matrix_sdk::Error::UnknownError(
        "more edits than are read back".into(),
    ))
}

/// A reaction (`m.annotation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    /// The event reacted to.
    pub target: OwnedEventId,
    pub key: String,
}

/// A redaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redaction {
    /// The event redacted (from the content, or the top-level field of older room versions).
    pub target: Option<OwnedEventId>,
    pub reason: Option<String>,
}

/// Someone's membership changed (or their profile, which is a membership event too).
#[derive(Clone, Debug)]
pub struct Member {
    /// Whose membership (the state key); the sender is who changed it.
    pub user: OwnedUserId,
    pub membership: MembershipState,
    /// What it was before, if the server says.
    pub before: Option<MembershipState>,
    pub display_name: Option<String>,
}

impl Member {
    /// A join that was not one before (not a profile change of a member).
    pub fn joined(&self) -> bool {
        self.membership == MembershipState::Join && self.before != Some(MembershipState::Join)
    }

    /// Left, or was removed or banned.
    pub fn gone(&self) -> bool {
        matches!(
            self.membership,
            MembershipState::Leave | MembershipState::Ban
        )
    }
}

/// An event the bot could not read when it arrived (its room key is missing).
#[derive(Clone, Debug)]
pub struct Undecryptable {
    /// The megolm session it waits for.
    pub session_id: Option<String>,
}

/// What happened, for the pipeline.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum What {
    Said(Said),
    Edit(Edit),
    Reaction(Reaction),
    Redaction(Redaction),
    Member(Member),
}

/// The kinds of events, for the guards a bot sets per kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A message that is no command of the bot's table.
    Message,
    /// A command of the bot's table ([`super::Inbound::commands`]).
    Command,
    Edit,
    Reaction,
    Redaction,
    Member,
}

/// A timeline event made readable, or why not.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Normalised {
    Event(Box<Event>, What),
    /// Arrived encrypted without its key.
    Undecryptable {
        event_id: OwnedEventId,
        sender: Option<OwnedUserId>,
        sent_at: Option<MilliSecondsSinceUnixEpoch>,
        session_id: Option<String>,
    },
    /// Nothing for a bot (another type, a redacted event, a verification request, unreadable).
    Ignored,
}

/// `event` in `room` as the pipeline hands it on.
pub(crate) fn normalise(room: &Room, event: &TimelineEvent, origin: Origin) -> Normalised {
    if let TimelineEventKind::UnableToDecrypt { event: raw, .. } = &event.kind {
        let Some(event_id) = event.event_id() else {
            return Normalised::Ignored;
        };
        return Normalised::Undecryptable {
            event_id: event_id.to_owned(),
            sender: event.sender(),
            sent_at: raw.get_field("origin_server_ts").ok().flatten(),
            session_id: event.kind.session_id().map(str::to_owned),
        };
    }
    let raw = event.raw().clone();
    let Ok(parsed) = raw.deserialize() else {
        return Normalised::Ignored;
    };
    let header = |event_id: &OwnedEventId, sender: &UserId, sent_at| {
        Box::new(Event {
            room: room.clone(),
            event_id: event_id.clone(),
            sender: sender.to_owned(),
            sent_at,
            encryption: event.encryption_info().cloned(),
            origin,
            console: false,
            raw: raw.clone(),
        })
    };
    match parsed {
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(message),
        )) => match what_was_said(message.content.clone()) {
            Some(what) => Normalised::Event(
                header(&message.event_id, &message.sender, message.origin_server_ts),
                what,
            ),
            None => Normalised::Ignored,
        },
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Reaction(
            SyncMessageLikeEvent::Original(reaction),
        )) => {
            let OriginalSyncReactionEvent {
                event_id,
                sender,
                origin_server_ts,
                content,
                ..
            } = reaction;
            Normalised::Event(
                header(&event_id, &sender, origin_server_ts),
                What::Reaction(Reaction {
                    target: content.relates_to.event_id,
                    key: content.relates_to.key,
                }),
            )
        }
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomRedaction(
            SyncRoomRedactionEvent::Original(redaction),
        )) => {
            let OriginalSyncRoomRedactionEvent {
                event_id,
                sender,
                origin_server_ts,
                content,
                redacts,
                ..
            } = redaction;
            Normalised::Event(
                header(&event_id, &sender, origin_server_ts),
                What::Redaction(Redaction {
                    target: content.redacts.or(redacts),
                    reason: content.reason,
                }),
            )
        }
        AnySyncTimelineEvent::State(AnySyncStateEvent::RoomMember(SyncStateEvent::Original(
            member,
        ))) => {
            let OriginalSyncRoomMemberEvent {
                event_id,
                sender,
                origin_server_ts,
                content,
                state_key,
                unsigned,
                ..
            } = member;
            Normalised::Event(
                header(&event_id, &sender, origin_server_ts),
                What::Member(Member {
                    user: state_key,
                    membership: content.membership,
                    before: unsigned.prev_content.map(|before| before.membership),
                    display_name: content.displayname,
                }),
            )
        }
        _ => Normalised::Ignored,
    }
}

/// A message's content read the way the pipeline reads what it receives: what was said (the
/// reply fallback removed, its reply target and thread root at hand) or an edit (its new
/// content). For messages a bot fetches itself (`Room::event`, `Room::relations`); `None` for
/// what the pipeline hands to no bot (a verification request).
pub fn read_message(content: RoomMessageEventContent) -> Option<Read> {
    match what_was_said(content)? {
        What::Said(said) => Some(Read::Said(said)),
        What::Edit(edit) => Some(Read::Edit(edit)),
        _ => None,
    }
}

/// A message, as [`read_message`] reads it.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Read {
    Said(Said),
    Edit(Edit),
}

fn what_was_said(content: RoomMessageEventContent) -> Option<What> {
    if matches!(content.msgtype, MessageType::VerificationRequest(_)) {
        // the verification service's (mxbot_common::verify)
        return None;
    }
    if let Some(Relation::Replacement(replacement)) = &content.relates_to {
        let new_content = replacement.new_content.clone();
        return Some(What::Edit(Edit {
            target: replacement.event_id.clone(),
            body: new_content.msgtype.body().to_owned(),
            new_content,
        }));
    }
    let body = crate::format::strip_reply_fallback(content.body()).to_owned();
    Some(What::Said(Said { content, body }))
}

/// The message event itself, for what wants the SDK's type (`format::Message::answer_in_thread`).
impl Event {
    pub fn message_event(&self) -> Option<OriginalSyncRoomMessageEvent> {
        match self.raw.deserialize().ok()? {
            AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
                SyncMessageLikeEvent::Original(message),
            )) => Some(message),
            _ => None,
        }
    }
}
