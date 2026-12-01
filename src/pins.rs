//! A room's pinned messages, changed from the list as the server has it now.
//!
//! `m.room.pinned_events` is one list for everybody: writing a list the bot made up wipes the
//! pins people set. `Room::pin_event` / `unpin_event` of the SDK start from the list the
//! client cached, which sync has not updated between two calls (a loop of them wrote earlier
//! pins back). [`apply`] reads the list from the server, changes only what [`Pins`] names,
//! and writes nothing when the list cannot be read.

use std::collections::HashSet;

use matrix_sdk::{
    ruma::{
        api::{client::state::send_state_event, error::ErrorKind},
        events::{room::pinned_events::RoomPinnedEventsEventContent, EmptyStateKey},
        EventId, OwnedEventId,
    },
    Room,
};

use crate::send::{request, Retry};

/// A change of a room's pins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pins {
    pin: Vec<OwnedEventId>,
    unpin: Vec<OwnedEventId>,
    unpin_own: bool,
    unpin_gone: bool,
}

/// What [`apply`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinOutcome {
    /// The list already was as wanted: nothing sent.
    Unchanged,
    /// The new list was sent.
    Changed(Vec<OwnedEventId>),
    /// The bot may not change the pins in this room.
    Forbidden,
}

impl Pins {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin `event`, after what stays pinned (newest last; pinned again, it moves there).
    pub fn pin(mut self, event: &EventId) -> Self {
        self.pin.push(event.to_owned());
        self
    }

    /// Unpin these events (the bot's own earlier pins it knows of).
    pub fn unpin<'a>(mut self, events: impl IntoIterator<Item = &'a EventId>) -> Self {
        self.unpin.extend(events.into_iter().map(ToOwned::to_owned));
        self
    }

    /// Unpin every other message the bot sent (asked of the server for each pin; one whose
    /// sender cannot be read is somebody else's and stays).
    pub fn unpin_own(mut self) -> Self {
        self.unpin_own = true;
        self
    }

    /// Unpin messages that no longer exist (the server says not found), whoever pinned them.
    pub fn unpin_gone(mut self) -> Self {
        self.unpin_gone = true;
        self
    }

    /// Whether the bot's own other pins go ([`Self::unpin_own`]).
    pub fn unpins_own(&self) -> bool {
        self.unpin_own
    }

    /// Whether pins of messages that are gone go ([`Self::unpin_gone`]).
    pub fn unpins_gone(&self) -> bool {
        self.unpin_gone
    }

    /// Whether the change has to know who sent the pinned messages.
    fn asks_senders(&self) -> bool {
        self.unpin_own || self.unpin_gone
    }

    /// The list after the change: `current` without what is unpinned (`dropped`: the bot's
    /// own or gone ones, as found) and without what is pinned, then what is pinned.
    pub fn merge(
        &self,
        current: &[OwnedEventId],
        dropped: &HashSet<OwnedEventId>,
    ) -> Vec<OwnedEventId> {
        current
            .iter()
            .filter(|e| !self.unpin.contains(e) && !dropped.contains(*e) && !self.pin.contains(e))
            .chain(self.pin.iter())
            .cloned()
            .collect()
    }
}

/// Whether pinned `event` goes with `change`'s `unpin_own` / `unpin_gone`. When unsure (a
/// network error), no.
async fn dropped(room: &Room, change: &Pins, event: &EventId) -> bool {
    match room.event(event, None).await {
        Ok(found) => {
            change.unpin_own
                && found
                    .raw()
                    .get_field::<matrix_sdk::ruma::OwnedUserId>("sender")
                    .ok()
                    .flatten()
                    .is_some_and(|sender| sender == room.own_user_id())
        }
        Err(e) => {
            change.unpin_gone && matches!(e.client_api_error_kind(), Some(ErrorKind::NotFound))
        }
    }
}

/// Change the pins of `room` by `change`, from the list the server has now: one
/// `m.room.pinned_events` event, none when nothing changes. An error when the list cannot be
/// read (nothing is written then).
pub async fn apply(room: &Room, change: &Pins) -> Result<PinOutcome, matrix_sdk::Error> {
    apply_with(room, change, Retry::default()).await
}

/// [`apply`] with `retry` for the state event.
pub async fn apply_with(
    room: &Room,
    change: &Pins,
    retry: Retry,
) -> Result<PinOutcome, matrix_sdk::Error> {
    let current = room.load_pinned_events().await?.unwrap_or_default();
    let mut gone_or_own = HashSet::new();
    if change.asks_senders() {
        for event in &current {
            if !change.pin.contains(event) && dropped(room, change, event).await {
                gone_or_own.insert(event.clone());
            }
        }
    }
    let wanted = change.merge(&current, &gone_or_own);
    if wanted == current {
        return Ok(PinOutcome::Unchanged);
    }
    let content = RoomPinnedEventsEventContent::new(wanted.clone());
    let state =
        send_state_event::v3::Request::new(room.room_id().to_owned(), &EmptyStateKey, &content)?;
    let client = room.client();
    let sent = request(&room.client(), retry, |config| async move {
        client
            .send(state)
            .with_request_config(config)
            .await
            .map(|_| ())
            .map_err(Into::into)
    })
    .await;
    match sent {
        Ok(()) => Ok(PinOutcome::Changed(wanted)),
        Err(e) if matches!(e.client_api_error_kind(), Some(ErrorKind::Forbidden)) => {
            Ok(PinOutcome::Forbidden)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{owned_event_id, room_id};

    use super::*;
    use crate::testing::{security, Homeserver};

    /// The mock homeserver's pins ([`Homeserver::keeps_pins`]): what the bot writes is read back,
    /// people's pins stay, and a bot without the power level is refused and changes nothing.
    #[tokio::test]
    async fn the_mock_homeservers_pins_are_kept_and_may_be_refused() {
        let server = Homeserver::new().await;
        let dir = tempfile::tempdir().unwrap();
        let bot = server
            .start_bot(&dir.path().join("bot"), &security(""))
            .await
            .unwrap();
        let room_id = room_id!("!room:example.org");
        server.join(&bot, room_id).await;
        let board = server.keeps_pins().await;
        let room = bot.client.get_room(room_id).unwrap();
        let (old, new) = (owned_event_id!("$old"), owned_event_id!("$new"));

        assert_eq!(
            apply(&room, &Pins::new().pin(&old)).await.unwrap(),
            PinOutcome::Changed(vec![old.clone()])
        );
        board.set(room_id, &["$people", "$old"]);
        let change = Pins::new().pin(&new).unpin([&*old]);
        assert_eq!(
            apply(&room, &change).await.unwrap(),
            PinOutcome::Changed(vec![owned_event_id!("$people"), new.clone()])
        );
        assert_eq!(board.in_room(room_id), ["$people", "$new"]);
        assert_eq!(apply(&room, &change).await.unwrap(), PinOutcome::Unchanged);

        board.allow(false);
        assert_eq!(
            apply(&room, &Pins::new().pin(&old)).await.unwrap(),
            PinOutcome::Forbidden
        );
        assert_eq!(board.in_room(room_id), ["$people", "$new"]);
    }

    #[test]
    fn a_change_keeps_what_it_does_not_name_and_pins_last() {
        let people = owned_event_id!("$people");
        let old = owned_event_id!("$old");
        let new = owned_event_id!("$new");
        let current = vec![new.clone(), people.clone(), old.clone()];
        let change = Pins::new().pin(&new).unpin([&*old]);
        assert_eq!(
            change.merge(&current, &HashSet::new()),
            vec![people.clone(), new.clone()]
        );
        let own = HashSet::from([old.clone()]);
        assert_eq!(
            Pins::new().pin(&new).merge(&current, &own),
            vec![people, new.clone()]
        );
        assert_eq!(
            Pins::new()
                .unpin([&*new])
                .merge(std::slice::from_ref(&new), &HashSet::new()),
            Vec::<OwnedEventId>::new()
        );
    }
}
