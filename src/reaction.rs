//! Reactions as buttons: what a reaction's key means, and seeding the buttons
//! under a message.
//!
//! Clients send the same emoji with or without a variation selector (`✅` and
//! `✅` + U+FE0F), so keys are compared without them. Skin tones and ZWJ
//! sequences stay part of the key: a bot that accepts `🙋🏽` for `🙋` says so
//! itself.

use matrix_sdk::{
    ruma::{
        events::{reaction::ReactionEventContent, relation::Annotation},
        EventId, OwnedEventId, OwnedTransactionId, TransactionId,
    },
    Room,
};
use tracing::warn;

use crate::send::{send_content, Retry, SendKey};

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
