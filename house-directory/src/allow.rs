//! Allow-lists as the bots' configs write them: the string `"all"` or a list. mxbot-common's
//! `[security]` table (`allowed_inviters`, `allowed_rooms`) and the websites' groups (`web`,
//! feature `web`) use them; mxbot-common re-exports them as `mxbot_common::config::AllowList`.

use std::{collections::HashSet, hash::Hash, str::FromStr};

use ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId};
use serde::{Deserialize, Deserializer};

/// An allow-list written as either the string `"all"` or a list of IDs.
///
/// Only an explicit `"all"` allows everything; an empty list (`[]`)
/// allows nothing. An omitted list is [`AllowList::Unset`]: it allows
/// nothing, and mxbot-common's `SecurityConfig::validate` (run by `Bot::start`) refuses
/// it, so a forgotten entry never opens the bot up.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AllowList<T: Eq + Hash> {
    /// Not configured.
    #[default]
    Unset,
    All,
    Only(HashSet<T>),
}

pub type UserAllowList = AllowList<OwnedUserId>;
pub type RoomAllowList = AllowList<OwnedRoomId>;

impl<T: Eq + Hash> AllowList<T> {
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// Allows nobody: an empty list, or not configured.
    pub fn is_none(&self) -> bool {
        matches!(self, Self::Unset) || matches!(self, Self::Only(set) if set.is_empty())
    }

    /// Configured at all (`"all"` or a list, also an empty one).
    pub fn is_set(&self) -> bool {
        !matches!(self, Self::Unset)
    }

    /// The explicit entries, empty for `"all"`.
    pub fn entries(&self) -> impl Iterator<Item = &T> {
        let set = match self {
            Self::Unset | Self::All => None,
            Self::Only(set) => Some(set),
        };
        set.into_iter().flatten()
    }

    pub fn describe(&self) -> String
    where
        T: std::fmt::Display,
    {
        match self {
            Self::Unset => "not set (nobody)".to_owned(),
            Self::All => "everyone".to_owned(),
            Self::Only(set) if set.is_empty() => "nobody".to_owned(),
            Self::Only(set) => {
                let mut entries: Vec<String> = set.iter().map(ToString::to_string).collect();
                entries.sort();
                entries.join(", ")
            }
        }
    }
}

impl UserAllowList {
    pub fn allows(&self, user_id: &UserId) -> bool {
        match self {
            Self::Unset => false,
            Self::All => true,
            Self::Only(set) => set.contains(user_id),
        }
    }
}

impl RoomAllowList {
    pub fn allows(&self, room_id: &RoomId) -> bool {
        match self {
            Self::Unset => false,
            Self::All => true,
            Self::Only(set) => set.contains(room_id),
        }
    }
}

impl<'de, T> Deserialize<'de> for AllowList<T>
where
    T: Eq + Hash + FromStr,
    T::Err: std::fmt::Display,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Keyword(String),
            List(Vec<String>),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Keyword(keyword) if keyword == "all" => Ok(Self::All),
            Raw::Keyword(other) => Err(serde::de::Error::custom(format!(
                "expected \"all\" or a list of Matrix IDs, got {other:?}"
            ))),
            Raw::List(list) => list
                .iter()
                .map(|entry| {
                    entry.parse().map_err(|error| {
                        serde::de::Error::custom(format!("invalid Matrix ID {entry:?}: {error}"))
                    })
                })
                .collect::<Result<HashSet<T>, _>>()
                .map(Self::Only),
        }
    }
}
