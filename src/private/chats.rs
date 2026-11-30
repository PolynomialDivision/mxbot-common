//! The register of a bot's private chats: one chat per person, found, checked, opened,
//! invited to again and greeted on joining the same way in every bot.
//!
//! The register keeps nothing itself: where a bot keeps whose chat is which (a table, its
//! state file) stays the bot's, behind [`Book`]. Who may write to the bot (its groups, its
//! allowed inviters, the house) the bot decides before it asks the register; whether a chat is
//! private, the bot's one verdict ([`Verdicts`]) says. What the bot says in a chat (its
//! greeting, its menu) is its own; the register says when.
//!
//! ```ignore
//! let chats = private::Chats::new(bot.client.clone(), bot.privacy(), MyBook(db));
//! match chats.open(&user).await? {
//!     Opened::Existing(room) => say_hello(&room).await,   // their chat, private now
//!     Opened::Reinvited(_) | Opened::Created(_) => {}      // greeted when they join
//!     Opened::Unsure => return Outcome::RetryIn(private::ASK_AGAIN),
//! }
//! // a member event in one of the bot's rooms:
//! if chats.joined(&room, &member).await? == Joined::Greet { greet(&room).await }
//! ```

use std::future::Future;

use anyhow::Result;
use matrix_sdk::{
    ruma::{OwnedRoomId, OwnedUserId, RoomId, RoomVersionId, UserId},
    Client, Room, RoomState,
};

use super::{create_private_dm, Privacy, Verdicts, PREFERRED_ROOM_VERSIONS};
use crate::dispatch::Member;

/// Where a bot keeps its private chats: whose chat is which room, and whether its person has
/// joined it. The bot's own storage, as it is; the register only reads and writes through
/// this.
pub trait Book: Send + Sync {
    /// The chat the bot keeps for `user`, if any.
    fn chat_of(&self, user: &UserId) -> impl Future<Output = Result<Option<Kept>>> + Send;
    /// Whose chat `room` is, if it is one the bot keeps.
    fn owner_of(&self, room: &RoomId) -> impl Future<Output = Result<Option<OwnedUserId>>> + Send;
    /// `room` is `user`'s chat from now on (one the register opened for them, or one it took
    /// up as theirs: [`Chats::adopt`]).
    fn keep(&self, user: &UserId, room: &RoomId) -> impl Future<Output = Result<()>> + Send;
    /// `user` joined their chat `room` and it is private: note it, and say whether the bot
    /// greets them now (`false`: it did already, or it never greets).
    fn joined(&self, user: &UserId, room: &RoomId) -> impl Future<Output = Result<bool>> + Send;
    /// Whether the book keeps the bot's chats (`true`, the default): then the chat a person is
    /// invited to is the one the book keeps ([`Chats::open`] invites them again), never another.
    fn keeps_chats(&self) -> bool {
        true
    }
}

/// The book of a bot that keeps no chats: it finds them among the person's direct chats
/// ([`Chats::finding_direct_chats`]) and opens a new one where none is private.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoBook;

impl Book for NoBook {
    async fn chat_of(&self, _: &UserId) -> Result<Option<Kept>> {
        Ok(None)
    }
    async fn owner_of(&self, _: &RoomId) -> Result<Option<OwnedUserId>> {
        Ok(None)
    }
    async fn keep(&self, _: &UserId, _: &RoomId) -> Result<()> {
        Ok(())
    }
    async fn joined(&self, _: &UserId, _: &RoomId) -> Result<bool> {
        Ok(false)
    }
    fn keeps_chats(&self) -> bool {
        false
    }
}

/// A chat a bot keeps for someone ([`Book::chat_of`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub room: OwnedRoomId,
    /// Whether they have joined it, as the bot keeps it: `Some(false)` until they did (the
    /// chat is not theirs to talk in yet; opening it invites them again), `Some(true)` after
    /// (opening a chat that is no longer private makes a new one), `None` for a bot that does
    /// not keep it (opening a chat that is not private invites them again, else a new one).
    pub joined: Option<bool>,
}

/// What [`Chats::find`] found.
#[derive(Clone, Debug)]
pub enum Found {
    /// Their chat, private now.
    Private(Room),
    /// The server could not say whether their chat is private: ask again later, and open no
    /// other one meanwhile.
    Unsure,
    None,
}

/// What [`Chats::open`] did.
#[derive(Clone, Debug)]
pub enum Opened {
    /// Their chat was there and is private now.
    Existing(Room),
    /// Invited again to the chat the bot keeps for them.
    Reinvited(Room),
    /// A new chat, they are invited ([`Chats::create`]).
    Created(Room),
    /// Their direct chat with the bot that waits for them: they are invited and have not joined
    /// yet, and it is private once they do ([`super::judge_waiting_state`]). Only for a book that
    /// keeps no chats ([`Book::keeps_chats`]), with [`Chats::finding_direct_chats`]: what the
    /// bot writes there waits for them, and no new chat is opened beside it.
    Waiting(Room),
    /// The server could not say whether their chat is private: nothing done, ask again later.
    Unsure,
}

/// What [`Chats::joined`] says about a member event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joined {
    /// Its person joined their chat, it is private, and the bot greets them now.
    Greet,
    /// Its person joined their chat, but the server could not say whether it is private: ask
    /// again later.
    Unsure,
    /// Nothing to do.
    Nothing,
}

/// The register ([`self`]), cheap to clone when the book is.
#[derive(Clone)]
pub struct Chats<B> {
    client: Client,
    privacy: Verdicts,
    book: B,
    direct: bool,
    versions: Vec<RoomVersionId>,
}

impl<B: Book> Chats<B> {
    /// The register over `book`, judging with `privacy` (the bot's: [`crate::Bot::privacy`]).
    pub fn new(client: Client, privacy: Verdicts, book: B) -> Self {
        Self {
            client,
            privacy,
            book,
            direct: false,
            versions: PREFERRED_ROOM_VERSIONS.to_vec(),
        }
    }

    /// Also take the person's direct chats with the bot (`m.direct`) that are private, when the
    /// one the bot keeps is not: for a bot that answers wherever someone opened a chat with it.
    pub fn finding_direct_chats(mut self) -> Self {
        self.direct = true;
        self
    }

    pub fn book(&self) -> &B {
        &self.book
    }

    pub fn privacy(&self) -> &Verdicts {
        &self.privacy
    }

    /// Whether `room` is a private chat of the bot and `user` now (the one verdict).
    pub async fn check(&self, room: &Room, user: &UserId) -> Privacy {
        self.privacy.of(room, user).await
    }

    /// Whose chat `room` is, as the bot keeps it.
    pub async fn owner(&self, room: &RoomId) -> Result<Option<OwnedUserId>> {
        self.book.owner_of(room).await
    }

    /// `user`'s private chat: the one the bot keeps (once they joined it), else, with
    /// [`Chats::finding_direct_chats`], a direct chat of theirs with the bot; each only if it
    /// is private now.
    pub async fn find(&self, user: &UserId) -> Result<Found> {
        let kept = self.book.chat_of(user).await?;
        if let Some(room) = kept
            .as_ref()
            .filter(|k| k.joined != Some(false))
            .and_then(|k| self.joined_room(&k.room))
        {
            match self.privacy.of(&room, user).await {
                Privacy::Private => return Ok(Found::Private(room)),
                Privacy::Unknown => return Ok(Found::Unsure),
                Privacy::NotPrivate(_) => {}
            }
        }
        if !self.direct {
            return Ok(Found::None);
        }
        let mut unsure = false;
        for room in self.client.get_dm_rooms(user) {
            if kept.as_ref().is_some_and(|k| k.room == room.room_id()) {
                continue;
            }
            match self.privacy.of(&room, user).await {
                Privacy::Private => return Ok(Found::Private(room)),
                Privacy::Unknown => unsure = true,
                Privacy::NotPrivate(_) => {}
            }
        }
        Ok(if unsure { Found::Unsure } else { Found::None })
    }

    /// Open `user`'s chat: theirs if it is private ([`Chats::find`]); else invite them again to
    /// the one the bot keeps (until they joined it, see [`Kept::joined`]); for a bot that keeps
    /// none, a direct chat that waits for them ([`Opened::Waiting`]); else a new one. Never a
    /// second chat while the server cannot say whether theirs is private.
    pub async fn open(&self, user: &UserId) -> Result<Opened> {
        match self.find(user).await? {
            Found::Private(room) => return Ok(Opened::Existing(room)),
            Found::Unsure => return Ok(Opened::Unsure),
            Found::None => {}
        }
        if self.direct && !self.book.keeps_chats() {
            let mut unsure = false;
            for room in self.client.get_dm_rooms(user) {
                match super::waiting_dm_state(&self.client, room.room_id(), user).await {
                    Privacy::Private => return Ok(Opened::Waiting(room)),
                    Privacy::Unknown => unsure = true,
                    Privacy::NotPrivate(_) => {}
                }
            }
            if unsure {
                return Ok(Opened::Unsure);
            }
        }
        if let Some(room) = self
            .book
            .chat_of(user)
            .await?
            .filter(|k| k.joined != Some(true))
            .and_then(|k| self.joined_room(&k.room))
        {
            if room.invite_user_by_id(user).await.is_ok() {
                return Ok(Opened::Reinvited(room));
            }
        }
        Ok(Opened::Created(self.create(user).await?))
    }

    /// A new encrypted private chat with `user`, who is invited ([`create_private_dm`]), kept
    /// as theirs.
    pub async fn create(&self, user: &UserId) -> Result<Room> {
        let room = create_private_dm(&self.client, user, &self.versions).await?;
        self.book.keep(user, room.room_id()).await?;
        Ok(room)
    }

    /// `room`, a chat the bot does not keep for `user` (one they opened themselves), checked;
    /// kept as theirs if it is private. Whether they may have a chat with the bot at all the
    /// bot has decided before.
    pub async fn adopt(&self, room: &Room, user: &UserId) -> Result<Privacy> {
        let privacy = self.privacy.of(room, user).await;
        if privacy.is_private()
            && self.book.owner_of(room.room_id()).await?.as_deref() != Some(user)
        {
            self.book.keep(user, room.room_id()).await?;
        }
        Ok(privacy)
    }

    /// A member event in `room`: whether its person just joined their chat and the bot greets
    /// them now (only in a chat that is private, as far as the book says once).
    pub async fn joined(&self, room: &Room, member: &Member) -> Result<Joined> {
        if !member.joined()
            || self.book.owner_of(room.room_id()).await?.as_deref() != Some(&*member.user)
        {
            return Ok(Joined::Nothing);
        }
        Ok(match self.privacy.of(room, &member.user).await {
            Privacy::Unknown => Joined::Unsure,
            Privacy::NotPrivate(_) => Joined::Nothing,
            Privacy::Private if self.book.joined(&member.user, room.room_id()).await? => {
                Joined::Greet
            }
            Privacy::Private => Joined::Nothing,
        })
    }

    fn joined_room(&self, room: &RoomId) -> Option<Room> {
        self.client
            .get_room(room)
            .filter(|r| r.state() == RoomState::Joined)
    }
}
