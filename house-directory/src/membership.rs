//! The guard against removing many people at once, shared by the bots whose rooms or groups
//! follow the directory: plenum-bot (a room's members, its planner `membership`) and
//! cleaning-bot (a cleaning group's departures, `directory::reconcile`). Each bot counts its
//! own people and keeps its own hold; the rule and the fingerprint an admin's confirmation
//! names are here, once.

use std::collections::BTreeSet;

/// A short fingerprint of a set of strings (accounts, departures): the first 8 hex digits of
/// the SHA-256 over them, sorted and deduplicated, one per line. What an admin's confirmation
/// names, so it goes only for the plan they saw.
pub fn digest<I, S>(items: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    use sha2::{Digest, Sha256};
    let sorted: BTreeSet<String> = items.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut hasher = Sha256::new();
    for item in &sorted {
        hasher.update(item.as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize()[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The most removals one room (or departures one group) takes in one round: 20 % of its
/// people, at least 2. plenum-bot counts who is in the room but the bot and the kept accounts,
/// cleaning-bot the group's active people.
pub fn removal_limit(humans: usize) -> usize {
    (humans / 5).max(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_short_stable_and_order_free() {
        let d = digest(["@b:h", "@a:h"]);
        assert_eq!(d.len(), 8);
        assert!(d.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(d, digest(["@a:h", "@b:h", "@a:h"]));
        assert_ne!(d, digest(["@a:h"]));
    }

    #[test]
    fn the_removal_limit_is_a_fifth_and_at_least_two() {
        for (humans, limit) in [
            (0, 2),
            (1, 2),
            (9, 2),
            (10, 2),
            (14, 2),
            (15, 3),
            (25, 5),
            (29, 5),
            (30, 6),
        ] {
            assert_eq!(removal_limit(humans), limit, "{humans}");
        }
    }
}
