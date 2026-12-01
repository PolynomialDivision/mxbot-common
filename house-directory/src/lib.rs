//! The house's people for the bots, with Matrix IDs as the only Matrix part (ruma's ID types,
//! no Matrix runtime):
//!
//! * [`allow`]: allow-lists as the bots' configs write them (`"all"` or a list).
//! * `directory` (feature `directory`): the house's directory (people, accounts, groups).
//! * `link` (feature `directory`): link codes that prove a person's other Matrix account.
//! * `membership` (feature `directory`): rooms whose members follow the directory (the plan of
//!   a round, its guards, what is remembered); plenum-bot does the Matrix side.
//! * `web` (feature `web`): who asks a bot's website through the house's forward auth (proxy
//!   secret, login, groups, Matrix accounts) and the language of its pages.
//!
//! mxbot-common re-exports these under its own paths (`mxbot_common::directory`, …, and
//! `mxbot_common::config::AllowList`), behind the same features.

pub mod allow;
#[cfg(feature = "directory")]
pub mod directory;
#[cfg(feature = "directory")]
pub mod link;
#[cfg(feature = "directory")]
pub mod membership;
#[cfg(feature = "web")]
pub mod web;
