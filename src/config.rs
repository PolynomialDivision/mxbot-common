//! Shared configuration: the `[matrix]` and `[security]` tables every bot
//! has, allow-lists, and helpers for locating/loading the config file.
//!
//! Secrets (access token, recovery key) live in the config file or in
//! environment variables, never in the runtime settings that admins can
//! change over chat (see [`crate::settings`]).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{bail, Context, Result};
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId};
use matrix_sdk_crypto::CollectStrategy;
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use tracing::warn;

/// Matrix credentials and homeserver: the `[matrix]` table.
///
/// `access_token` and `recovery_key` can be supplied (or overridden) through
/// the `MATRIX_ACCESS_TOKEN` and `MATRIX_RECOVERY_KEY` environment variables
/// so they need not be written into the config file.
#[derive(Deserialize, Clone)]
pub struct MatrixConfig {
    pub homeserver: String,
    pub user_id: String,
    #[serde(default)]
    pub access_token: String,
    pub device_id: String,
    /// The passphrase of the account's secret storage ([`crate::recovery`]): the bot keeps
    /// its cross-signing identity there and takes it back after a lost store. A recovery
    /// key of an existing secret storage works too. Unset: the identity lives in the store
    /// only.
    pub recovery_key: Option<String>,
    /// Put a message's `m.mentions` also into the cleartext of its encrypted event, so the
    /// homeserver's mention push rule wakes a phone in an encrypted room set to mentions only
    /// (downstream, non-standard; see [`crate::send::CleartextMentions`]). Every server in
    /// the room then learns who is mentioned. Default on.
    #[serde(default = "default_true")]
    pub cleartext_mentions: bool,
    /// Rooms (IDs) where that copy is off even with `cleartext_mentions` on.
    #[serde(default)]
    pub cleartext_mentions_except: Vec<OwnedRoomId>,
    /// 👀 on the message of whoever asked while a long job for it runs ([`crate::working`]),
    /// in a bot that has such jobs. Default on.
    #[serde(default = "default_true")]
    pub working_reaction: bool,
}

impl MatrixConfig {
    /// `recovery_key`, unless it is unset or empty.
    pub fn recovery_passphrase(&self) -> Option<&str> {
        self.recovery_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
    }

    /// Apply `MATRIX_ACCESS_TOKEN` / `MATRIX_RECOVERY_KEY` overrides.
    ///
    /// Only applies to the bot's primary account; secondary accounts (e.g.
    /// upload peers) keep what their own config table says.
    pub fn apply_env_overrides(&mut self) {
        if let Some(token) = non_empty_env("MATRIX_ACCESS_TOKEN") {
            self.access_token = token;
        }
        if let Some(key) = non_empty_env("MATRIX_RECOVERY_KEY") {
            self.recovery_key = Some(key);
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Which devices receive room keys (`[security] encryption_strategy`).
#[derive(Deserialize, Default, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionStrategy {
    AllDevices,
    #[default]
    IdentityBased,
    OnlyTrusted,
}

impl From<EncryptionStrategy> for CollectStrategy {
    fn from(s: EncryptionStrategy) -> Self {
        match s {
            EncryptionStrategy::AllDevices => CollectStrategy::AllDevices,
            EncryptionStrategy::IdentityBased => CollectStrategy::IdentityBasedStrategy,
            EncryptionStrategy::OnlyTrusted => CollectStrategy::OnlyTrustedDevices,
        }
    }
}

/// Whose devices count (`[security] trust`), see [`crate::trust`].
#[derive(Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Verified with the bot (`!admin verify`). A new identity (someone
    /// reset their keys) stops everything until they verify again.
    #[default]
    Verified,
    /// Every device a person signed with their current identity. A new
    /// identity is accepted (and logged); a device they never signed still
    /// counts for nothing.
    CrossSigned,
}

/// An allow-list written as either the string `"all"` or a list of IDs (house-directory's
/// [`allow`](house_directory::allow), re-exported here). [`SecurityConfig::validate`] (run by
/// `Bot::start`) refuses an omitted one, so a forgotten entry never opens the bot up.
pub use house_directory::allow::{AllowList, RoomAllowList, UserAllowList};

fn default_verification_flow_timeout_secs() -> u64 {
    300
}

fn default_verification_grant_ttl_secs() -> u64 {
    600
}

fn default_verification_max_concurrent() -> usize {
    8
}

fn default_true() -> bool {
    true
}

/// The `[security]` table shared by all bots.
#[derive(Deserialize, Default, Clone)]
pub struct SecurityConfig {
    /// Users allowed to invite the bot into rooms (`"all"` or a list).
    /// Configured admins may always invite the bot into a direct chat.
    /// Required: an omitted entry stops the bot at startup.
    #[serde(default)]
    pub allowed_inviters: UserAllowList,
    /// Rooms the bot is allowed to join (`"all"` or a list). Direct chats
    /// opened by an admin are always allowed. Required like
    /// `allowed_inviters`.
    #[serde(default)]
    pub allowed_rooms: RoomAllowList,
    /// Rooms whose members may open a private chat with the bot: a direct
    /// chat invite from someone joined to one of these rooms right now is
    /// accepted, and the bot leaves again unless the chat turns out to be
    /// just the two of them, encrypted.
    #[serde(default)]
    pub dm_rooms: Vec<String>,
    /// Users allowed to run administrative commands.
    #[serde(default)]
    pub admin_users: Vec<String>,
    /// Directory groups whose members' house accounts are admins too, for bots that read the
    /// directory and follow it ([`crate::admin::Admins::follow`]); linked accounts never are.
    #[serde(default)]
    pub admin_groups: Vec<String>,
    #[serde(default)]
    pub encryption_strategy: EncryptionStrategy,
    #[serde(default)]
    pub trust: Trust,
    #[serde(default)]
    pub verification: VerificationConfig,
    #[serde(default)]
    pub admin_dm: AdminDmConfig,
}

impl SecurityConfig {
    /// Refuse a configuration that would silently open the bot up: both
    /// allow-lists must be set (to a list or to `"all"`), and `dm_rooms`
    /// must hold valid room IDs.
    pub fn validate(&self) -> Result<()> {
        if !self.allowed_inviters.is_set() {
            bail!(
                "[security] allowed_inviters is not set: list the users who may invite the bot \
                 (admins always may), [] for nobody, or \"all\" for everyone"
            );
        }
        if !self.allowed_rooms.is_set() {
            bail!(
                "[security] allowed_rooms is not set: list the room IDs the bot may join, \
                 [] for none, or \"all\" to allow every room"
            );
        }
        self.dm_rooms()?;
        Ok(())
    }

    /// `dm_rooms`, parsed.
    pub fn dm_rooms(&self) -> Result<Vec<OwnedRoomId>> {
        self.dm_rooms
            .iter()
            .map(|room| {
                room.parse()
                    .with_context(|| format!("Invalid room ID in dm_rooms: {room:?}"))
            })
            .collect()
    }

    /// Parse `admin_users`; invalid entries are an error rather than being
    /// silently dropped, since they gate privileged access.
    pub fn admins(&self) -> Result<HashSet<OwnedUserId>> {
        self.admin_users
            .iter()
            .map(|user| {
                user.parse()
                    .with_context(|| format!("Invalid Matrix user ID in admin_users: {user:?}"))
            })
            .collect()
    }
}

/// Verification policy: `[security.verification]`.
#[derive(Deserialize, Clone, Debug)]
pub struct VerificationConfig {
    /// Matrix users allowed to verify with the bot. Empty falls back to an
    /// explicit `allowed_inviters` list. Admins are always allowed.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Allow first-time TOFU verification for users who currently share at
    /// least one joined room with the bot.
    #[serde(default)]
    pub allow_users_from_joined_rooms: bool,
    /// Maximum lifetime of one verification flow.
    #[serde(default = "default_verification_flow_timeout_secs")]
    pub flow_timeout_secs: u64,
    /// Lifetime of a one-shot administrative re-verification grant.
    #[serde(default = "default_verification_grant_ttl_secs")]
    pub grant_ttl_secs: u64,
    /// Maximum number of verification flows handled at once.
    #[serde(default = "default_verification_max_concurrent")]
    pub max_concurrent: usize,
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            allowed_users: Vec::new(),
            allow_users_from_joined_rooms: false,
            flow_timeout_secs: default_verification_flow_timeout_secs(),
            grant_ttl_secs: default_verification_grant_ttl_secs(),
            max_concurrent: default_verification_max_concurrent(),
        }
    }
}

/// Admin direct-chat policy: `[security.admin_dm]`.
#[derive(Deserialize, Clone, Debug)]
pub struct AdminDmConfig {
    /// Accept admin commands in direct chats with configured admins.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Only accept commands in end-to-end encrypted direct chats.
    #[serde(default = "default_true")]
    pub require_encryption: bool,
    /// Only accept commands sent from a device that counts under
    /// `[security] trust`: cross-signed by an identity the bot verified
    /// (`verified`, after `!admin verify`), or by the admin's current
    /// identity (`cross_signed`).
    #[serde(default)]
    pub require_verified_device: bool,
    /// Also deliver the bot's broadcast posts (digests, reminders, …) into
    /// admin direct chats.
    #[serde(default)]
    pub receive_broadcasts: bool,
}

impl Default for AdminDmConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            require_encryption: true,
            require_verified_device: false,
            receive_broadcasts: false,
        }
    }
}

/// The argument that has a bot check its config file and exit, before it opened a store or a
/// connection ([`load_toml`] answers it): 0 when the file loads, [`EXIT_CONFIG_REFUSED`] when
/// not.
pub const CHECK_CONFIG_FLAG: &str = "--check-config";

/// The exit status of a refused config under [`CHECK_CONFIG_FLAG`] (`EX_CONFIG` of
/// sysexits.h). Nothing else in a bot exits with it, so a deployment can tell it from an image
/// that does not know the flag and starts, or fails, as a bot.
pub const EXIT_CONFIG_REFUSED: i32 = 78;

/// The bot took its path from [`config_path_from_args`], so it leaves [`CHECK_CONFIG_FLAG`] to
/// [`load_toml`]. A bot that reads its arguments itself goes on to its own checks.
static PATH_FROM_ARGS: AtomicBool = AtomicBool::new(false);

/// Config file path: the first `*.toml` argument, else `config.toml`. With
/// [`CHECK_CONFIG_FLAG`] among the arguments, [`load_toml`] then exits instead of returning.
pub fn config_path_from_args() -> PathBuf {
    PATH_FROM_ARGS.store(true, Ordering::Relaxed);
    std::env::args()
        .skip(1)
        .find(|arg| arg.ends_with(".toml"))
        .unwrap_or_else(|| "config.toml".to_owned())
        .into()
}

/// Store directory: `$STORE_PATH`, else `store`.
pub fn store_path_from_env() -> PathBuf {
    std::env::var("STORE_PATH")
        .unwrap_or_else(|_| "store".to_owned())
        .into()
}

/// Environment variable: set (to anything but `0` or empty), [`load_toml`] refuses a config
/// with keys the bot does not know, instead of warning about them.
pub const STRICT_CONFIG_ENV: &str = "MXBOT_STRICT_CONFIG";

/// Read and parse a TOML config file.
///
/// Keys the bot does not know (a typo such as `require_verfied_device`, which would silently
/// keep the default) are logged as warnings, or refused with [`STRICT_CONFIG_ENV`] set.
/// Sections that deny unknown fields still refuse them as before; a section with a
/// `#[serde(flatten)]` field cannot tell its unknown keys apart and says nothing about them.
///
/// Under [`CHECK_CONFIG_FLAG`] a refused config is printed and exits with
/// [`EXIT_CONFIG_REFUSED`]; one that loads exits 0 if the bot uses [`config_path_from_args`],
/// and is returned otherwise. The printed error can quote a line of the file, a secret in it
/// included.
pub fn load_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let loaded = read_toml(path);
    let path_from_args = PATH_FROM_ARGS.load(Ordering::Relaxed);
    let Some(status) = check_exit(std::env::args().skip(1), path_from_args, loaded.is_ok()) else {
        return loaded;
    };
    match loaded {
        Ok(_) => println!("config ok: {}", path.display()),
        Err(error) => eprintln!("config refused: {error:#}"),
    }
    std::process::exit(status)
}

/// What [`CHECK_CONFIG_FLAG`] among `args` makes of a config that loaded or not: the status to
/// exit with, `None` to go on.
fn check_exit(
    mut args: impl Iterator<Item = String>,
    path_from_args: bool,
    loaded: bool,
) -> Option<i32> {
    if !args.any(|arg| arg == CHECK_CONFIG_FLAG) {
        return None;
    }
    match (loaded, path_from_args) {
        (false, _) => Some(EXIT_CONFIG_REFUSED),
        (true, true) => Some(0),
        (true, false) => None,
    }
}

fn read_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Reading config {}", path.display()))?;
    let (value, unknown) =
        parse_toml(&raw).with_context(|| format!("Parsing config {}", path.display()))?;
    if unknown.is_empty() {
        return Ok(value);
    }
    let strict = std::env::var(STRICT_CONFIG_ENV).is_ok_and(|v| !v.is_empty() && v != "0");
    if strict {
        anyhow::bail!(
            "Config {} has unknown keys: {} ({STRICT_CONFIG_ENV} is set)",
            path.display(),
            unknown.join(", ")
        );
    }
    for key in &unknown {
        // Some bots read their config before logging starts: then on stderr.
        if tracing::dispatcher::has_been_set() {
            warn!(config = %path.display(), key, "Unknown config key (a typo?); ignored");
        } else {
            eprintln!(
                "Unknown config key in {} (a typo?), ignored: {key}",
                path.display()
            );
        }
    }
    Ok(value)
}

/// Parse TOML into `T`, with the dotted paths of the keys `T` ignored.
fn parse_toml<T: DeserializeOwned>(raw: &str) -> Result<(T, Vec<String>)> {
    let mut unknown = Vec::new();
    let deserializer = toml::Deserializer::parse(raw)?;
    let value = serde_ignored::deserialize(deserializer, |key| unknown.push(key.to_string()))?;
    Ok((value, unknown))
}

/// Parse a list of user IDs, warning about (and skipping) invalid entries.
pub fn parse_user_ids(field: &str, users: &[String]) -> HashSet<OwnedUserId> {
    users
        .iter()
        .filter_map(|user| match user.parse() {
            Ok(user_id) => Some(user_id),
            Err(error) => {
                warn!(field, configured_user_id = user, %error, "Ignoring invalid Matrix user ID");
                None
            }
        })
        .collect()
}

/// A wall-clock time written as `"HH:MM"` in config and settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimeOfDay {
    pub hour: u32,
    pub minute: u32,
}

impl TimeOfDay {
    pub fn new(hour: u32, minute: u32) -> Self {
        assert!(hour < 24 && minute < 60, "invalid time of day");
        Self { hour, minute }
    }
}

impl FromStr for TimeOfDay {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let (hour, minute) = parse_hh_mm(value)?;
        Ok(Self { hour, minute })
    }
}

impl std::fmt::Display for TimeOfDay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

impl serde::Serialize for TimeOfDay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TimeOfDay {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Parse `HH:MM` (00:00–23:59).
pub fn parse_hh_mm(value: &str) -> Result<(u32, u32)> {
    let Some((hour, minute)) = value.trim().split_once(':') else {
        bail!("invalid time {value:?} (expected HH:MM)");
    };
    let hour: u32 = hour
        .parse()
        .with_context(|| format!("invalid hour in {value:?}"))?;
    let minute: u32 = minute
        .parse()
        .with_context(|| format!("invalid minute in {value:?}"))?;
    if hour > 23 || minute > 59 {
        bail!("invalid time {value:?} (expected 00:00-23:59)");
    }
    Ok((hour, minute))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_empty_recovery_key_is_none() {
        let mut matrix = super::MatrixConfig {
            homeserver: "http://localhost".into(),
            user_id: "@bot:localhost".into(),
            access_token: "token".into(),
            device_id: "DEVICE".into(),
            recovery_key: None,
            cleartext_mentions: true,
            cleartext_mentions_except: Vec::new(),
            working_reaction: true,
        };
        assert_eq!(matrix.recovery_passphrase(), None);
        matrix.recovery_key = Some("  ".into());
        assert_eq!(matrix.recovery_passphrase(), None);
        matrix.recovery_key = Some(" a passphrase\n".into());
        assert_eq!(matrix.recovery_passphrase(), Some("a passphrase"));
    }

    #[test]
    fn check_config_exits_only_when_asked_and_leaves_a_bots_own_check_to_it() {
        let exit = |args: &[&str], path_from_args, loaded| {
            super::check_exit(args.iter().map(|a| a.to_string()), path_from_args, loaded)
        };
        let asked = ["--check-config", "/app/config/config.toml"];
        assert_eq!(exit(&asked, true, true), Some(0));
        assert_eq!(exit(&asked, true, false), Some(78));
        // its own arguments: refused all the same, a config that loads goes on to its checks
        assert_eq!(exit(&asked, false, false), Some(78));
        assert_eq!(exit(&asked, false, true), None);
        // the order does not matter, and without the flag nothing exits
        assert_eq!(
            exit(&["config.toml", "--check-config"], true, true),
            Some(0)
        );
        for started in [&["/app/config/config.toml"][..], &["--test"], &[]] {
            assert_eq!(exit(started, true, false), None);
            assert_eq!(exit(started, true, true), None);
        }
    }

    /// A section with `#[serde(flatten)]` hands its leftovers to the flattened part, so its
    /// unknown keys go unnoticed: no false alarm, but no warning either.
    #[test]
    fn flattened_sections_report_no_known_key() {
        #[derive(serde::Deserialize, Debug)]
        struct Inner {
            allowed: Vec<String>,
        }
        #[derive(serde::Deserialize, Debug)]
        struct Outer {
            #[serde(flatten)]
            inner: Inner,
            own: bool,
        }
        #[derive(serde::Deserialize, Debug)]
        struct Conf {
            security: Outer,
        }
        let (conf, unknown) =
            super::parse_toml::<Conf>("[security]\nallowed = [\"a\"]\nown = true\ntypo = 1\n")
                .unwrap();
        assert!(conf.security.own && conf.security.inner.allowed == ["a"]);
        assert!(unknown.is_empty(), "{unknown:?}");
    }

    #[test]
    fn cleartext_mentions_are_on_unless_switched_off_or_excepted() {
        #[derive(serde::Deserialize)]
        struct Conf {
            matrix: super::MatrixConfig,
        }
        let table = "[matrix]\nhomeserver = \"http://localhost\"\nuser_id = \"@bot:localhost\"\n\
                     device_id = \"DEVICE\"\n";
        let (conf, unknown) = super::parse_toml::<Conf>(table).unwrap();
        assert!(unknown.is_empty(), "{unknown:?}");
        let setting = crate::send::CleartextMentions::of(&conf.matrix);
        assert!(setting.on && setting.except.is_empty());

        let (conf, unknown) = super::parse_toml::<Conf>(&format!(
            "{table}cleartext_mentions = true\ncleartext_mentions_except = [\"!shared:example.org\"]\n"
        ))
        .unwrap();
        assert!(unknown.is_empty(), "known keys: {unknown:?}");
        let setting = crate::send::CleartextMentions::of(&conf.matrix);
        assert!(setting.applies_in(matrix_sdk::ruma::room_id!("!house:example.org")));
        assert!(!setting.applies_in(matrix_sdk::ruma::room_id!("!shared:example.org")));

        let (conf, _) =
            super::parse_toml::<Conf>(&format!("{table}cleartext_mentions = false\n")).unwrap();
        assert!(!crate::send::CleartextMentions::of(&conf.matrix)
            .applies_in(matrix_sdk::ruma::room_id!("!house:example.org")));

        // A room is a room ID: anything else is refused.
        assert!(super::parse_toml::<Conf>(&format!(
            "{table}cleartext_mentions_except = [\"#shared:example.org\"]\n"
        ))
        .is_err());
    }

    #[test]
    fn the_working_reaction_is_on_unless_switched_off() {
        #[derive(serde::Deserialize)]
        struct Conf {
            matrix: super::MatrixConfig,
        }
        let table = "[matrix]\nhomeserver = \"http://localhost\"\nuser_id = \"@bot:localhost\"\n\
                     device_id = \"DEVICE\"\n";
        let (conf, _) = super::parse_toml::<Conf>(table).unwrap();
        assert!(conf.matrix.working_reaction);
        let (conf, unknown) =
            super::parse_toml::<Conf>(&format!("{table}working_reaction = false\n")).unwrap();
        assert!(unknown.is_empty(), "known key: {unknown:?}");
        assert!(!conf.matrix.working_reaction);
    }

    #[test]
    fn unknown_keys_are_named_known_ones_parse() {
        #[derive(serde::Deserialize, Debug)]
        struct Sec {
            #[serde(default)]
            require_verified_device: bool,
        }
        #[derive(serde::Deserialize, Debug)]
        struct Conf {
            name: String,
            security: Sec,
        }
        let (conf, unknown) = super::parse_toml::<Conf>(
            "name = \"x\"\nextra = 1\n[security]\nrequire_verfied_device = true\n",
        )
        .unwrap();
        assert_eq!(conf.name, "x");
        assert!(
            !conf.security.require_verified_device,
            "the typo keeps the default"
        );
        assert_eq!(unknown, vec!["extra", "security.require_verfied_device"]);
    }

    #[test]
    fn omitted_allow_lists_are_unset_and_refused() {
        let unset: SecurityConfig = toml::from_str("").unwrap();
        assert!(!unset.allowed_rooms.is_set() && unset.allowed_rooms.is_none());
        assert!(unset.validate().is_err());
        let one: SecurityConfig = toml::from_str("allowed_inviters = []").unwrap();
        assert!(one
            .validate()
            .unwrap_err()
            .to_string()
            .contains("allowed_rooms"));
        let ok: SecurityConfig =
            toml::from_str("allowed_inviters = []\nallowed_rooms = \"all\"").unwrap();
        assert!(ok.validate().is_ok() && ok.allowed_rooms.is_all());
        let bad_dm: SecurityConfig = toml::from_str(
            "allowed_inviters = []\nallowed_rooms = []\ndm_rooms = [\"not a room\"]",
        )
        .unwrap();
        assert!(bad_dm.validate().is_err());
        let dm: SecurityConfig = toml::from_str(
            "allowed_inviters = []\nallowed_rooms = []\ndm_rooms = [\"!house:example.org\"]",
        )
        .unwrap();
        assert_eq!(dm.dm_rooms().unwrap().len(), 1);
    }

    use super::*;
    use matrix_sdk::ruma::user_id;

    #[derive(Deserialize)]
    struct Wrapper {
        #[serde(default)]
        security: SecurityConfig,
    }

    #[test]
    fn shared_room_verification_is_opt_in() {
        let default: VerificationConfig = toml::from_str("").unwrap();
        assert!(!default.allow_users_from_joined_rooms);

        let enabled: VerificationConfig =
            toml::from_str("allow_users_from_joined_rooms = true").unwrap();
        assert!(enabled.allow_users_from_joined_rooms);
    }

    #[test]
    fn allow_lists_accept_all_keyword_lists_and_omitted_allows_nobody() {
        let omitted: Wrapper = toml::from_str("").unwrap();
        assert!(!omitted.security.allowed_inviters.is_all());
        assert!(!omitted
            .security
            .allowed_inviters
            .allows(user_id!("@alice:example.org")));
        assert!(!omitted.security.allowed_rooms.is_set());

        let all: Wrapper = toml::from_str("[security]\nallowed_inviters = \"all\"").unwrap();
        assert!(all.security.allowed_inviters.is_all());

        let list: Wrapper =
            toml::from_str("[security]\nallowed_inviters = [\"@alice:example.org\"]").unwrap();
        assert!(list
            .security
            .allowed_inviters
            .allows(user_id!("@alice:example.org")));
        assert!(!list
            .security
            .allowed_inviters
            .allows(user_id!("@bob:example.org")));

        let none: Wrapper = toml::from_str("[security]\nallowed_inviters = []").unwrap();
        assert!(none.security.allowed_inviters.is_none());
        assert!(!none
            .security
            .allowed_inviters
            .allows(user_id!("@alice:example.org")));
    }

    #[test]
    fn allow_lists_reject_garbage() {
        assert!(toml::from_str::<Wrapper>("[security]\nallowed_inviters = \"some\"").is_err());
        assert!(toml::from_str::<Wrapper>("[security]\nallowed_rooms = [\"not-a-room\"]").is_err());
    }

    #[test]
    fn trust_stays_verified_unless_cross_signed_is_chosen() {
        let default: SecurityConfig = toml::from_str("").unwrap();
        assert_eq!(default.trust, Trust::Verified);
        let chosen: SecurityConfig = toml::from_str("trust = \"cross_signed\"").unwrap();
        assert_eq!(chosen.trust, Trust::CrossSigned);
        assert!(toml::from_str::<SecurityConfig>("trust = \"anyone\"").is_err());
    }

    #[test]
    fn admin_dm_defaults_are_restrictive() {
        let cfg = AdminDmConfig::default();
        assert!(cfg.enabled);
        assert!(cfg.require_encryption);
        assert!(!cfg.receive_broadcasts);
    }

    #[test]
    fn invalid_admin_ids_are_errors() {
        let cfg: Wrapper = toml::from_str("[security]\nadmin_users = [\"nope\"]").unwrap();
        assert!(cfg.security.admins().is_err());
    }

    #[test]
    fn time_of_day_round_trips_through_serde() {
        let t: TimeOfDay = serde_json::from_str("\"07:30\"").unwrap();
        assert_eq!(t, TimeOfDay::new(7, 30));
        assert_eq!(serde_json::to_string(&t).unwrap(), "\"07:30\"");
        assert!(serde_json::from_str::<TimeOfDay>("\"7pm\"").is_err());
    }

    #[test]
    fn hh_mm_parsing() {
        assert_eq!(parse_hh_mm("07:05").unwrap(), (7, 5));
        assert!(parse_hh_mm("24:00").is_err());
        assert!(parse_hh_mm("7").is_err());
    }
}
