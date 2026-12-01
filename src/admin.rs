//! Admin console: privileged commands in direct chats with configured admins.
//!
//! Admins (`[security] admin_users`) can open a direct chat with any bot and
//! manage it there instead of in shared rooms:
//!
//! ```text
//! !admin                      help
//! !admin status               bot, session and trust status
//! !admin verify               start mutual (SAS) verification with you
//! !admin settings             runtime settings and their values
//! !admin set <key> <value>    change a runtime setting (persisted)
//! !admin unset <key>          revert a setting to the config file value
//! !reset-trust <user>         allow <user> one re-verification
//! !verify-device <user> <dev> verify a specific device of <user>
//! ```
//!
//! Access requires, in this order: the sender is a configured admin; the
//! room is the bot's direct chat with exactly that admin (its `m.direct` names the admin) and
//! a private chat of the two by the bot's one verdict ([`crate::private::Verdicts`]: nobody
//! else in it, invited or knocking, the join rule `invite`, encrypted; with
//! `require_encryption = false` an unencrypted one counts too); the message was
//! end-to-end encrypted (unless `require_encryption = false`); and, if
//! `require_verified_device = true`: it was sent from a device the bot has
//! verified (from an unverified device only `!admin verify` runs, so the
//! admin can get verified). Anywhere else, every console command is refused,
//! `!reset-trust` and `!verify-device` included: an admin is told the commands
//! only work in a direct chat with the bot, anyone else gets no answer.
//!
//! Bot-specific commands sent by an admin in such a chat are reported as
//! [`Dispatch::AdminDm`] so the bot can run them and answer privately. When the server could
//! not say whether the chat is private, the console says [`Dispatch::Later`]: the pipeline
//! hands the message over again a little later.
//!
//! Who is an admin ([`Admins`]): the configured `admin_users`, plus, for a bot that reads the
//! directory, the house accounts of the members of `[security] admin_groups` while its last
//! directory read is fresh ([`Admins::follow`]). A linked account never makes anyone an admin,
//! and a directory the bot could not read for too long leaves only the configured list. The
//! same list decides whose invites the bot always accepts, a direct chat included
//! ([`crate::rooms::InvitePolicy`]): an admin from the groups can open their console chat.

use std::{
    collections::HashSet,
    sync::{Arc, RwLock},
    time::{Instant, SystemTime},
};

use matrix_sdk::{
    deserialized_responses::{EncryptionInfo, VerificationLevel, VerificationState},
    encryption::recovery::RecoveryState,
    ruma::{
        events::room::message::{
            MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
        },
        OwnedDeviceId, OwnedUserId, UserId,
    },
    Client, Room,
};
use tracing::{info, warn};

use crate::{
    command::{Commands, Parsed, Spec},
    config::{AdminDmConfig, Trust},
    private::{Privacy, Verdicts, Why},
    rooms::admin_dm_partner,
    settings::SettingsStore,
    verify::VerificationService,
};

/// Error returned by commands only admins may run. Bots check for it with
/// `error.is::<NotAdmin>()` and answer with their own wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotAdmin;

impl std::fmt::Display for NotAdmin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this command requires admin privileges")
    }
}

impl std::error::Error for NotAdmin {}

/// The bot's admins: the configured list, and those taken from the directory's admin groups
/// until their read is too old. Cheap to clone; clones share the directory's part.
#[derive(Clone, Debug, Default)]
pub struct Admins {
    fixed: Arc<HashSet<OwnedUserId>>,
    from_groups: Arc<RwLock<FromGroups>>,
}

#[derive(Debug, Default)]
struct FromGroups {
    ids: HashSet<OwnedUserId>,
    until: Option<SystemTime>,
}

impl From<HashSet<OwnedUserId>> for Admins {
    fn from(fixed: HashSet<OwnedUserId>) -> Self {
        Self::new(fixed)
    }
}

impl Admins {
    pub fn new(fixed: HashSet<OwnedUserId>) -> Self {
        Self {
            fixed: Arc::new(fixed),
            from_groups: Arc::default(),
        }
    }

    pub fn contains(&self, user_id: &UserId) -> bool {
        self.contains_at(user_id, SystemTime::now())
    }

    fn contains_at(&self, user_id: &UserId, now: SystemTime) -> bool {
        self.fixed.contains(user_id) || {
            let g = self.from_groups.read().unwrap_or_else(|e| e.into_inner());
            g.until.is_some_and(|until| now <= until) && g.ids.contains(user_id)
        }
    }

    /// The configured admins.
    pub fn fixed(&self) -> &HashSet<OwnedUserId> {
        &self.fixed
    }

    /// Everyone who is an admin now.
    pub fn current(&self) -> HashSet<OwnedUserId> {
        self.current_at(SystemTime::now())
    }

    fn current_at(&self, now: SystemTime) -> HashSet<OwnedUserId> {
        let mut out = (*self.fixed).clone();
        let g = self.from_groups.read().unwrap_or_else(|e| e.into_inner());
        if g.until.is_some_and(|until| now <= until) {
            out.extend(g.ids.iter().cloned());
        }
        out
    }

    /// Admins from the directory's groups, valid until `until` (the read's time plus how
    /// long a read may be used); the changes are logged. A later call replaces them.
    pub fn set_from_groups(&self, ids: HashSet<OwnedUserId>, until: SystemTime) {
        let mut g = self.from_groups.write().unwrap_or_else(|e| e.into_inner());
        let mut added: Vec<&OwnedUserId> = ids.difference(&g.ids).collect();
        let mut removed: Vec<&OwnedUserId> = g.ids.difference(&ids).collect();
        if !added.is_empty() || !removed.is_empty() {
            added.sort();
            removed.sort();
            info!(
                ?added,
                ?removed,
                "Admins from the directory's groups changed"
            );
        }
        g.ids = ids;
        g.until = Some(until);
    }

    /// Follow the admin groups of a directory read: the house accounts (never linked ones) of
    /// their active members, for as long as the read may be used.
    #[cfg(feature = "directory")]
    pub fn follow(
        &self,
        snapshot: &crate::directory::Snapshot,
        cfg: &crate::directory::DirectoryConfig,
        groups: &[String],
    ) {
        self.set_from_groups(
            from_groups(&snapshot.people, groups),
            snapshot.read_at + cfg.stale_after(),
        );
    }
}

/// The house accounts of the active members of `groups`; an account another person claims
/// too counts for nobody.
#[cfg(feature = "directory")]
pub fn from_groups(people: &crate::directory::People, groups: &[String]) -> HashSet<OwnedUserId> {
    people
        .active()
        .filter(|p| groups.iter().any(|g| p.groups.contains(g)))
        .filter_map(|p| p.house.as_ref())
        .filter(|house| !people.is_conflict(house))
        .cloned()
        .collect()
}

/// `Ok` if `user_id` is one of `admins`, otherwise [`NotAdmin`].
pub fn require_admin(admins: &HashSet<OwnedUserId>, user_id: &UserId) -> Result<(), NotAdmin> {
    if admins.contains(user_id) {
        Ok(())
    } else {
        Err(NotAdmin)
    }
}

/// What the bot should do with a message after the console saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    /// A console command; it was answered or deliberately ignored.
    Handled,
    /// A `!command` from an authorized admin in their direct chat that the
    /// console does not know: run it as a (bot-specific) admin command and
    /// reply in this room.
    AdminDm,
    /// Not for the console: process normally.
    Continue,
    /// Whether the chat is private could not be asked ([`crate::private::Privacy::Unknown`]):
    /// again later.
    Later,
}

/// Whether a message may use the admin console.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Access {
    /// Not an admin direct chat (or not from its admin).
    None,
    Denied(&'static str),
    /// An admin's encrypted direct chat, but the device isn't verified yet:
    /// only `!admin verify` runs, so the admin can fix exactly that.
    Unverified(&'static str),
    Granted,
    /// Whether the chat is private could not be asked.
    Unsure,
}

const ENCRYPT: &str = "Enable encryption here or start a new encrypted direct chat";

struct Inner {
    client: Client,
    bot_name: String,
    version: String,
    admins: Admins,
    policy: AdminDmConfig,
    trust: Trust,
    verification: VerificationService,
    settings: Option<SettingsStore>,
    help: Option<String>,
    started: Instant,
    privacy: Verdicts,
}

/// Shared admin command handling; cheap to clone.
#[derive(Clone)]
pub struct AdminConsole {
    inner: Arc<Inner>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Status,
    Verify,
    Settings,
    Set(String, String),
    Unset(String),
    ResetTrust(OwnedUserId),
    VerifyDevice(OwnedUserId, OwnedDeviceId),
    Invalid(&'static str),
}

impl AdminConsole {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        client: Client,
        bot_name: String,
        version: String,
        admins: Admins,
        policy: AdminDmConfig,
        trust: Trust,
        verification: VerificationService,
        settings: Option<SettingsStore>,
        help: Option<String>,
        privacy: Verdicts,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                bot_name,
                version,
                admins,
                policy,
                trust,
                verification,
                settings,
                help,
                started: Instant::now(),
                privacy,
            }),
        }
    }

    pub fn is_admin(&self, user_id: &UserId) -> bool {
        self.inner.admins.contains(user_id)
    }

    /// Everyone who is an admin now.
    pub fn admins(&self) -> HashSet<OwnedUserId> {
        self.inner.admins.current()
    }

    /// The admins, to follow the directory's admin groups ([`Admins::follow`]).
    pub fn admin_list(&self) -> &Admins {
        &self.inner.admins
    }

    /// Whether `room` is a direct chat with one of the admins (its `m.direct` says so: where
    /// the console listens; whether it is private, [`AdminConsole::is_console`] asks).
    pub fn is_admin_dm(&self, room: &Room) -> bool {
        admin_dm_partner(room, &self.admins()).is_some()
    }

    /// The bot's verdict on its private chats, the one the console asks.
    pub fn privacy(&self) -> &Verdicts {
        &self.inner.privacy
    }

    /// Whether a message that isn't text (a file, say) passes what a console
    /// command must: an admin, in their direct chat, encrypted, from a
    /// trusted device. For bots that take more than commands there.
    pub async fn is_console(
        &self,
        room: &Room,
        sender: &UserId,
        encryption: Option<&EncryptionInfo>,
    ) -> bool {
        self.console(room, sender, encryption).await == Some(true)
    }

    /// [`AdminConsole::is_console`], `None` when whether the chat is private could not be
    /// asked.
    pub(crate) async fn console(
        &self,
        room: &Room,
        sender: &UserId,
        encryption: Option<&EncryptionInfo>,
    ) -> Option<bool> {
        match self.access(room, sender, encryption).await {
            Access::Granted => Some(true),
            Access::Unsure => None,
            _ => Some(false),
        }
    }

    /// [`AdminConsole::is_console`] for a reaction (a keycap, a ✅ on the bot's question).
    ///
    /// Clients send reactions in the clear, also in encrypted rooms (the spec has no encrypted
    /// reactions): one counts like an encrypted message when it comes from the admin in their
    /// direct chat and that chat is encrypted. It carries no device the bot could check, so
    /// with `require_verified_device` only an encrypted one counts.
    pub async fn is_console_reaction(
        &self,
        room: &Room,
        sender: &UserId,
        encryption: Option<&EncryptionInfo>,
    ) -> bool {
        self.console_reaction(room, sender, encryption).await == Some(true)
    }

    /// [`AdminConsole::is_console_reaction`], `None` when whether the chat is private could
    /// not be asked.
    pub(crate) async fn console_reaction(
        &self,
        room: &Room,
        sender: &UserId,
        encryption: Option<&EncryptionInfo>,
    ) -> Option<bool> {
        if encryption.is_some() {
            return self.console(room, sender, encryption).await;
        }
        let policy = &self.inner.policy;
        if !(policy.enabled
            && !policy.require_verified_device
            && self.is_admin(sender)
            && admin_dm_partner(room, &self.admins()).as_deref() == Some(sender))
        {
            return Some(false);
        }
        match self.private(room, sender).await {
            Access::Granted => {}
            Access::Unsure => return None,
            _ => return Some(false),
        }
        Some(!policy.require_encryption || room.encryption_state().is_encrypted())
    }

    /// The one verdict on `room` as `sender`'s console chat: [`Access::Granted`] when it is
    /// private (or only unencrypted, where encryption is not required).
    async fn private(&self, room: &Room, sender: &UserId) -> Access {
        match self.inner.privacy.of(room, sender).await {
            Privacy::Private => Access::Granted,
            Privacy::NotPrivate(Why::Unencrypted) if !self.inner.policy.require_encryption => {
                Access::Granted
            }
            Privacy::NotPrivate(Why::Unencrypted) => Access::Denied(ENCRYPT),
            Privacy::NotPrivate(_) => Access::None,
            Privacy::Unknown => Access::Unsure,
        }
    }

    async fn access(
        &self,
        room: &Room,
        sender: &UserId,
        encryption: Option<&EncryptionInfo>,
    ) -> Access {
        if !self.inner.policy.enabled || !self.is_admin(sender) {
            return Access::None;
        }
        if admin_dm_partner(room, &self.admins()).as_deref() != Some(sender) {
            return Access::None;
        }
        match self.private(room, sender).await {
            Access::Granted => {}
            other => return other,
        }
        if self.inner.policy.require_encryption
            && (encryption.is_none() || !room.encryption_state().is_encrypted())
        {
            return Access::Denied(ENCRYPT);
        }
        if self.inner.policy.require_verified_device {
            let trust = self.inner.trust;
            match encryption.map(|info| &info.verification_state) {
                Some(VerificationState::Verified) => {}
                Some(VerificationState::Unverified(
                    VerificationLevel::UnverifiedIdentity
                    | VerificationLevel::VerificationViolation,
                )) if self.counts_now(sender, encryption).await => {}
                Some(VerificationState::Unverified(level)) => {
                    return Access::Unverified(unverified_reason(trust, Some(level)))
                }
                None => return Access::Unverified(unverified_reason(trust, None)),
            }
        }
        Access::Granted
    }

    /// Whether the device a message came from counts under `trust` *now*.
    ///
    /// matrix-sdk stores how trusted a room key's sender was when the key
    /// arrived and never re-checks `SenderUnverified` keys
    /// (`SenderData::should_recalculate`). Messages from a session the admin's
    /// client set up before we verified each other keep saying "unverified
    /// identity" until the client rotates it, which can take a week (and
    /// "verification violation" after a new identity was accepted). The key's
    /// sender device is still known for such messages, so ask about it
    /// afresh: cross-signed by its owner, and (`verified`) the owner verified
    /// by us, with no identity change in between.
    async fn counts_now(&self, sender: &UserId, encryption: Option<&EncryptionInfo>) -> bool {
        let Some(device_id) = encryption.and_then(|info| info.sender_device.as_deref()) else {
            return false;
        };
        let encryption = self.inner.client.encryption();
        let device = match encryption.get_device(sender, device_id).await {
            Ok(Some(device)) => device,
            _ => return false,
        };
        match self.inner.trust {
            Trust::CrossSigned => device.is_cross_signed_by_owner(),
            Trust::Verified => {
                let identity_ok = matches!(
                    encryption.get_user_identity(sender).await,
                    Ok(Some(identity)) if identity.is_verified() && !identity.has_verification_violation()
                );
                identity_ok && device.is_verified_with_cross_signing()
            }
        }
    }

    /// Inspect a room message. Call this first in the bot's message handler
    /// and stop when it returns [`Dispatch::Handled`].
    ///
    /// For a bot that receives through [`crate::dispatch`] the pipeline does this itself.
    pub async fn handle(
        &self,
        room: &Room,
        event: &OriginalSyncRoomMessageEvent,
        encryption: Option<&EncryptionInfo>,
    ) -> Dispatch {
        let MessageType::Text(text) = &event.content.msgtype else {
            return Dispatch::Continue;
        };
        if !text.body.trim().starts_with('!')
            || self.inner.client.user_id() == Some(event.sender.as_ref())
        {
            return Dispatch::Continue;
        }
        self.handle_text(room, &event.sender, &text.body, encryption)
            .await
    }

    /// [`Self::handle`] for the text `body` of a message `sender` sent in `room` (the
    /// pipeline's way in: it has guarded the event already).
    pub(crate) async fn handle_text(
        &self,
        room: &Room,
        sender: &UserId,
        body: &str,
        encryption: Option<&EncryptionInfo>,
    ) -> Dispatch {
        let body = body.trim();
        if !body.starts_with('!') || self.inner.client.user_id() == Some(sender) {
            return Dispatch::Continue;
        }
        let command = parse(body);

        match self.access(room, sender, encryption).await {
            Access::Unsure => Dispatch::Later,
            Access::Granted => match command {
                Some(command) => {
                    let reply = self.run(sender, command).await;
                    self.reply(room, reply).await;
                    Dispatch::Handled
                }
                None => Dispatch::AdminDm,
            },
            Access::Unverified(_) if command.as_ref().is_some_and(runs_from_unverified_device) => {
                let reply = self.run(sender, command.expect("checked above")).await;
                self.reply(room, reply).await;
                Dispatch::Handled
            }
            Access::Unverified(reason) => {
                let device = encryption.and_then(|info| info.sender_device.as_deref());
                warn!(user_id = %sender, device_id = ?device, room_id = %room.room_id(), reason, "Refusing admin command");
                self.reply(
                    room,
                    format!("⛔ Admin commands need a verified device.\n🔐 {reason}."),
                )
                .await;
                Dispatch::Handled
            }
            Access::Denied(reason) => {
                warn!(user_id = %sender, room_id = %room.room_id(), reason, "Refusing admin command");
                self.reply(
                    room,
                    format!("⛔ Admin commands need an end-to-end encrypted chat.\n🔐 {reason}."),
                )
                .await;
                Dispatch::Handled
            }
            Access::None => match command {
                None => Dispatch::Continue,
                // `!reset-trust` and `!verify-device` change whose devices the bot trusts:
                // only in the console (an encrypted direct chat), as every admin command.
                // They used to run silently in any room, on the sender's ID alone.
                Some(_) => {
                    if self.is_admin(sender) {
                        self.reply(
                            room,
                            "🔒 Admin commands only work in a direct chat with me.".to_owned(),
                        )
                        .await;
                    }
                    Dispatch::Handled
                }
            },
        }
    }

    async fn reply(&self, room: &Room, text: String) {
        if let Err(error) = crate::send::send_content(
            room,
            &RoomMessageEventContent::notice_plain(text),
            &matrix_sdk::ruma::TransactionId::new(),
            crate::send::Retry::default(),
        )
        .await
        {
            warn!(room_id = %room.room_id(), %error, "Failed to send admin reply");
        }
    }

    async fn run(&self, sender: &UserId, command: Command) -> String {
        let verification = &self.inner.verification;
        match command {
            Command::Help => self.help(),
            Command::Status => self.status(sender).await,
            Command::Verify => match verification.trust_summary(sender).await {
                "verified" => "✅ You and I are already verified.\n🔁 To verify again (e.g. after resetting your identity), run !reset-trust for yourself first.".to_owned(),
                _ => match verification.request_user_verification(sender).await {
                    Ok(()) => "🔐 Verification request sent.\n👉 Accept it in your client and compare the emojis.".to_owned(),
                    Err(error) => format!("❌ Could not start verification: {error}"),
                },
            },
            Command::Settings => match &self.inner.settings {
                Some(settings) => {
                    let described = settings.describe();
                    if described.is_empty() {
                        "🤷 This bot has no runtime settings.".to_owned()
                    } else {
                        format!("⚙️ Runtime settings\n{described}")
                    }
                }
                None => "🤷 This bot has no runtime settings.".to_owned(),
            },
            Command::Set(key, value) => match &self.inner.settings {
                Some(settings) => match settings.set(&key, &value).await {
                    Ok(value) => {
                        info!(admin_user_id = %sender, key, value, "Runtime setting changed");
                        format!("✅ {key} = {value}")
                    }
                    Err(error) => format!("❌ {error}"),
                },
                None => "🤷 This bot has no runtime settings.".to_owned(),
            },
            Command::Unset(key) => match &self.inner.settings {
                Some(settings) => match settings.unset(&key).await {
                    Ok(value) => {
                        info!(admin_user_id = %sender, key, "Runtime setting reset");
                        format!("↩️ {key} is back to the configured value ({value})")
                    }
                    Err(error) => format!("❌ {error}"),
                },
                None => "🤷 This bot has no runtime settings.".to_owned(),
            },
            Command::ResetTrust(user_id) => {
                verification.grant_user(user_id.clone()).await;
                info!(admin_user_id = %sender, target_user_id = %user_id, "Created one-shot verification grant");
                format!("✅ {user_id} may verify with me once in the next few minutes.")
            }
            Command::VerifyDevice(user_id, device_id) => {
                verification.grant_device(user_id.clone(), device_id.clone()).await;
                match verification.request_device_verification(&user_id, &device_id).await {
                    Ok(()) => {
                        info!(admin_user_id = %sender, target_user_id = %user_id, %device_id, "Started administrator-approved verification");
                        format!("🔐 Verification request sent to {user_id} ({device_id}).")
                    }
                    Err(error) => {
                        warn!(admin_user_id = %sender, target_user_id = %user_id, %device_id, %error, "Could not start administrator-approved verification");
                        format!("❌ Could not start verification: {error}")
                    }
                }
            }
            Command::Invalid(reason) => format!("❌ {reason}.\n❔ Send !admin for help."),
        }
    }

    fn help(&self) -> String {
        let mut text = format!(
            "🛠️ {} admin\n\
             \n\
             📊 !admin status: health and trust\n\
             🔐 !admin verify: verify each other\n\
             ⚙️ !admin settings: show settings\n\
             ✏️ !admin set <key> <value>\n\
             ↩️ !admin unset <key>: back to the config\n\
             🔁 !reset-trust <user>: allow one new verification\n\
             📱 !verify-device <user> <device>",
            self.inner.bot_name
        );
        if let Some(help) = &self.inner.help {
            text.push_str("\n\n🤖 Bot commands (also usable here):\n");
            text.push_str(help);
        }
        text
    }

    async fn status(&self, sender: &UserId) -> String {
        let client = &self.inner.client;
        let uptime = self.inner.started.elapsed().as_secs();
        let cross_signing = match client.encryption().cross_signing_status().await {
            Some(s) if s.has_master && s.has_self_signing && s.has_user_signing => "complete",
            Some(_) => "incomplete",
            None => "unknown",
        };
        let own_device_verified = match client.encryption().get_own_device().await {
            Ok(Some(device)) => device.is_cross_signed_by_owner(),
            _ => false,
        };
        // the identity survives a lost store only when it is in secret storage (recovery.rs)
        let recovery = match client.encryption().recovery().state() {
            RecoveryState::Enabled => "holds the identity",
            RecoveryState::Incomplete => "incomplete",
            RecoveryState::Disabled => "none (a lost store loses the identity)",
            RecoveryState::Unknown => "unknown",
        };
        format!(
            "🤖 {} {}\n\
             👤 {}\n\
             📱 Device {}\n\
             ⏱️ Uptime: {}h {:02}m\n\
             🏠 Joined rooms: {}\n\
             ✍️ Cross-signing: {cross_signing}, this device {}\n\
             🗝️ Secret storage: {recovery}\n\
             🔐 You: {}\n\
             👑 Admins: {}\n\
             🔒 Admin chats: encryption {}, trusted device {}\n\
             🤝 Trust: {}",
            self.inner.bot_name,
            self.inner.version,
            client
                .user_id()
                .map(ToString::to_string)
                .unwrap_or_default(),
            client
                .device_id()
                .map(ToString::to_string)
                .unwrap_or_default(),
            uptime / 3600,
            (uptime % 3600) / 60,
            client.joined_rooms().len(),
            if own_device_verified {
                "signed"
            } else {
                "NOT signed"
            },
            self.inner.verification.trust_summary(sender).await,
            self.admins().len(),
            required(self.inner.policy.require_encryption),
            required(self.inner.policy.require_verified_device),
            match self.inner.trust {
                Trust::Verified => "verified with me",
                Trust::CrossSigned => "cross-signed by its owner",
            },
        )
    }
}

fn required(flag: bool) -> &'static str {
    if flag {
        "required"
    } else {
        "optional"
    }
}

/// The console's commands: `!admin <verb>`, and the two trust commands also on their own.
/// Spelled exactly as here (case-sensitive); a reply (its quoted fallback first) is no command.
const CONSOLE: Commands = Commands::family(
    "admin",
    &[
        Spec::new("", "", "help").aliases(&["help"]),
        Spec::new("status", "", "health and trust"),
        Spec::new("verify", "", "verify each other"),
        Spec::new("settings", "", "show settings"),
        Spec::new("set", "", "change a setting"),
        Spec::new("unset", "", "back to the config"),
        Spec::new("reset-trust", "", "allow one new verification"),
        Spec::new("verify-device", "", "verify a device"),
    ],
)
.case_sensitive()
.raw_body();

const TRUST: Commands = Commands::flat(&[
    Spec::new("reset-trust", "", "allow one new verification"),
    Spec::new("verify-device", "", "verify a device"),
])
.case_sensitive()
.raw_body();

/// Parse a console command; `None` when `body` is not one.
fn parse(body: &str) -> Option<Command> {
    let invocation = match CONSOLE.parse(body) {
        Parsed::Run(invocation) => invocation,
        Parsed::Unknown(_) => return Some(Command::Invalid("unknown admin command")),
        Parsed::NotOurs | Parsed::Refused(_) => match TRUST.parse(body) {
            Parsed::Run(invocation) => invocation,
            _ => return None,
        },
    };
    let mut args = invocation.args();
    Some(match invocation.spec.name {
        "" => Command::Help,
        "status" => Command::Status,
        "verify" => Command::Verify,
        "settings" => Command::Settings,
        "set" => match invocation.rest.split_once(char::is_whitespace) {
            Some((key, value)) if !value.trim().is_empty() => {
                Command::Set(key.to_owned(), value.trim().to_owned())
            }
            _ => Command::Invalid("usage: !admin set <key> <value>"),
        },
        "unset" => match (args.next(), args.next()) {
            (Some(key), None) => Command::Unset(key.to_owned()),
            _ => Command::Invalid("usage: !admin unset <key>"),
        },
        "reset-trust" => parse_reset_trust(args),
        "verify-device" => parse_verify_device(args),
        _ => return None,
    })
}

fn parse_reset_trust<'a>(mut parts: impl Iterator<Item = &'a str>) -> Command {
    let (Some(user), None) = (parts.next(), parts.next()) else {
        return Command::Invalid("expected exactly one Matrix user ID");
    };
    match user.parse() {
        Ok(user_id) => Command::ResetTrust(user_id),
        Err(_) => Command::Invalid("invalid Matrix user ID"),
    }
}

/// Why a message doesn't count as coming from a trusted device, and what
/// the admin can do about it.
fn unverified_reason(trust: Trust, level: Option<&VerificationLevel>) -> &'static str {
    if trust == Trust::CrossSigned {
        return match level {
            Some(VerificationLevel::None(_)) => {
                "I don't know the session this came from yet. Send it again in a minute. If that doesn't help, verify this session with your other sessions"
            }
            _ => "You haven't verified this session yet. Verify it with another session or your recovery key (Element: Settings → Sessions)",
        };
    }
    match level {
        Some(VerificationLevel::UnverifiedIdentity) => {
            "You and I aren't verified yet. Run !admin verify"
        }
        Some(VerificationLevel::VerificationViolation) => {
            "Your identity changed since we verified. Another admin can allow a new verification with !reset-trust <you>"
        }
        Some(VerificationLevel::UnsignedDevice) => {
            "You and I are verified, but you haven't verified this session. Verify it with another session or your recovery key (Element: Settings → Sessions)"
        }
        Some(VerificationLevel::None(_)) => {
            "I don't know the session this came from yet. Send it again in a minute. If that doesn't help, verify this session with your other sessions"
        }
        _ => "Verify this session with me (!admin verify) or with your other sessions",
    }
}

/// What an admin may run from a device the bot hasn't verified yet: only
/// starting the verification itself. It changes no trust on its own: the
/// first verification of an admin is trust on first use (as when the admin
/// starts it from their client), and re-verifying needs `!reset-trust`.
fn runs_from_unverified_device(command: &Command) -> bool {
    matches!(command, Command::Verify)
}

fn parse_verify_device<'a>(mut parts: impl Iterator<Item = &'a str>) -> Command {
    let (Some(user), Some(device), None) = (parts.next(), parts.next(), parts.next()) else {
        return Command::Invalid("expected exactly a Matrix user ID and device ID");
    };
    match user.parse() {
        Ok(user_id) => Command::VerifyDevice(user_id, OwnedDeviceId::from(device)),
        Err(_) => Command::Invalid("invalid Matrix user ID"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{device_id, user_id};

    #[test]
    fn require_admin_is_a_typed_error() {
        let admins = HashSet::from([user_id!("@admin:example.org").to_owned()]);
        assert!(require_admin(&admins, user_id!("@admin:example.org")).is_ok());
        let error =
            anyhow::Error::from(require_admin(&admins, user_id!("@eve:example.org")).unwrap_err());
        assert!(error.is::<NotAdmin>());
    }

    #[test]
    fn console_commands_are_parsed_strictly() {
        assert_eq!(parse("!admin"), Some(Command::Help));
        assert_eq!(parse("!admin status"), Some(Command::Status));
        assert_eq!(
            parse("!admin set daily.time 08:00"),
            Some(Command::Set("daily.time".into(), "08:00".into()))
        );
        assert_eq!(
            parse("!admin set language  \"de\" "),
            Some(Command::Set("language".into(), "\"de\"".into()))
        );
        assert!(matches!(parse("!admin set key"), Some(Command::Invalid(_))));
        assert_eq!(
            parse("!admin unset language"),
            Some(Command::Unset("language".into()))
        );
        assert!(matches!(
            parse("!admin frobnicate"),
            Some(Command::Invalid(_))
        ));
        assert_eq!(parse("!health"), None);
        assert_eq!(parse("!set foo"), None);
    }

    #[test]
    fn an_unverified_device_is_told_what_to_do() {
        use matrix_sdk::deserialized_responses::DeviceLinkProblem;
        assert!(unverified_reason(
            Trust::Verified,
            Some(&VerificationLevel::UnverifiedIdentity)
        )
        .contains("!admin verify"));
        assert!(
            unverified_reason(Trust::Verified, Some(&VerificationLevel::UnsignedDevice))
                .contains("you haven't verified this session")
        );
        assert!(unverified_reason(
            Trust::Verified,
            Some(&VerificationLevel::None(DeviceLinkProblem::MissingDevice))
        )
        .contains("Send it again"));
        assert!(unverified_reason(Trust::Verified, None).contains("!admin verify"));
        // Cross-signed trust: only their own sessions matter, never `!admin verify`.
        for level in [
            VerificationLevel::UnverifiedIdentity,
            VerificationLevel::VerificationViolation,
            VerificationLevel::UnsignedDevice,
        ] {
            let reason = unverified_reason(Trust::CrossSigned, Some(&level));
            assert!(reason.contains("another session"), "{level:?}");
            assert!(!reason.contains("!admin verify") && !reason.contains("!reset-trust"));
        }
    }

    #[test]
    fn an_unverified_device_may_only_start_verification() {
        assert!(runs_from_unverified_device(&Command::Verify));
        for body in [
            "!admin",
            "!admin status",
            "!admin settings",
            "!admin set key value",
            "!admin unset key",
            "!admin reset-trust @alice:example.org",
            "!verify-device @alice:example.org DEVICE",
        ] {
            let command = parse(body).unwrap();
            assert!(!runs_from_unverified_device(&command), "{body}");
        }
    }

    #[test]
    fn verification_commands_keep_their_legacy_names() {
        assert_eq!(
            parse("!reset-trust @alice:example.org"),
            Some(Command::ResetTrust(
                user_id!("@alice:example.org").to_owned()
            ))
        );
        assert_eq!(
            parse("!verify-device @alice:example.org DEVICE"),
            Some(Command::VerifyDevice(
                user_id!("@alice:example.org").to_owned(),
                device_id!("DEVICE").to_owned()
            ))
        );
        assert_eq!(
            parse("!admin reset-trust @alice:example.org"),
            Some(Command::ResetTrust(
                user_id!("@alice:example.org").to_owned()
            ))
        );
        assert!(matches!(
            parse("!verify-device @alice:example.org"),
            Some(Command::Invalid(_))
        ));
        assert!(matches!(
            parse("!reset-trust nope"),
            Some(Command::Invalid(_))
        ));
    }

    #[test]
    fn admins_from_groups_last_until_their_read_is_too_old() {
        use std::time::Duration;
        let owner = user_id!("@owner:example.org").to_owned();
        let anna = user_id!("@anna:house.org").to_owned();
        let admins = Admins::new(HashSet::from([owner.clone()]));
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(admins.contains_at(&owner, t0));
        assert!(!admins.contains_at(&anna, t0));

        admins.set_from_groups(
            HashSet::from([anna.clone()]),
            t0 + Duration::from_secs(3600),
        );
        assert!(admins.contains_at(&anna, t0));
        assert_eq!(admins.current_at(t0).len(), 2);
        // the directory could not be read for too long: only the configured ones
        let late = t0 + Duration::from_secs(3601);
        assert!(!admins.contains_at(&anna, late));
        assert!(admins.contains_at(&owner, late));
        assert_eq!(admins.current_at(late), HashSet::from([owner.clone()]));
        // Person G leaves the admin group: gone at the next read; clones share it
        let clone = admins.clone();
        admins.set_from_groups(HashSet::new(), t0 + Duration::from_secs(7200));
        assert!(!clone.contains_at(&anna, t0));
        assert_eq!(admins.fixed(), &HashSet::from([owner]));
    }

    #[cfg(feature = "directory")]
    #[test]
    fn admin_groups_give_house_accounts_only() {
        use crate::directory::{Choice, Link, People, Person};
        let person = |id: &str, groups: &[&str], active: bool, links: &[&str]| {
            let house = OwnedUserId::try_from(format!("@{id}:house.org")).unwrap();
            let links: Vec<Link> = links
                .iter()
                .map(|l| Link {
                    id: OwnedUserId::try_from(*l).unwrap(),
                })
                .collect();
            Person {
                id: id.into(),
                username: id.into(),
                name: String::new(),
                active,
                accounts: std::iter::once(house.clone())
                    .chain(links.iter().map(|l| l.id.clone()))
                    .collect(),
                groups: groups.iter().map(|g| g.to_string()).collect(),
                house: Some(house),
                links,
                choice: Choice::None,
                stay_until: None,
            }
        };
        let people = People::new(vec![
            person("anna", &["it-admins"], true, &["@anna:matrix.org"]),
            person("ben", &["residents"], true, &[]),
            person("gone", &["it-admins"], false, &[]),
            person("cara", &["house-admins"], true, &[]),
        ]);
        let groups = ["it-admins".to_owned(), "house-admins".to_owned()];
        assert_eq!(
            from_groups(&people, &groups),
            HashSet::from([
                user_id!("@anna:house.org").to_owned(),
                user_id!("@cara:house.org").to_owned()
            ])
        );
    }

    // ── The console against a mock homeserver ────────────────────────────────

    use matrix_sdk::ruma::{event_id, room_id, RoomId};
    use serde_json::{json, Value};

    use crate::{
        config::{UserAllowList, VerificationConfig},
        testing::{sdk_test::JoinedRoomBuilder, MatrixMockServer},
    };

    const ADMIN: &str = "@admin:example.org";

    fn member(user: &str) -> Value {
        json!({
            "type": "m.room.member", "state_key": user, "sender": user,
            "event_id": format!("$join-{}", user.trim_start_matches('@')),
            "origin_server_ts": 1, "content": {"membership": "join"},
        })
    }

    /// A console whose admin may use it without encryption (the mock server cannot encrypt),
    /// the bot joined to `room` with `members`; with `direct`, the room is the bot's direct
    /// chat with the admin (`m.direct`).
    async fn console_in(
        room_id: &RoomId,
        members: &[&str],
        direct: bool,
    ) -> (MatrixMockServer, AdminConsole, Room) {
        let policy = AdminDmConfig {
            require_encryption: false,
            ..AdminDmConfig::default()
        };
        console_with(room_id, members, direct, false, policy).await
    }

    /// [`console_in`] with the room's encryption and the console's policy given.
    async fn console_with(
        room_id: &RoomId,
        members: &[&str],
        direct: bool,
        encrypted: bool,
        policy: AdminDmConfig,
    ) -> (MatrixMockServer, AdminConsole, Room) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let bot = client.user_id().unwrap().to_string();
        let mut state: Vec<Value> = vec![member(&bot)];
        state.extend(members.iter().map(|m| member(m)));
        if encrypted {
            state.push(json!({
                "type": "m.room.encryption", "state_key": "", "sender": bot,
                "event_id": "$encryption", "origin_server_ts": 1,
                "content": {"algorithm": "m.megolm.v1.aes-sha2"},
            }));
        }
        let count = members.len() as u32 + 1;
        // the server's `/state`, as the sync has it (the console asks: `private::Verdicts`)
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(state.clone()))
            .mount(server.server())
            .await;
        server
            .mock_sync()
            .ok_and_run(&client, |builder| {
                let mut room = JoinedRoomBuilder::new(room_id).set_joined_members_count(count);
                for event in state {
                    room = room.add_state_event(
                        matrix_sdk::ruma::serde::Raw::new(&event)
                            .unwrap()
                            .cast_unchecked(),
                    );
                }
                builder.add_joined_room(room);
                if direct {
                    builder.add_custom_global_account_data(json!({
                        "type": "m.direct",
                        "content": {ADMIN: [room_id]},
                    }));
                }
            })
            .await;
        if encrypted {
            server
                .mock_room_state_encryption()
                .encrypted()
                .mount()
                .await;
        } else {
            server.mock_room_state_encryption().plain().mount().await;
        }
        server
            .mock_room_send()
            .ok(event_id!("$reply:example.org"))
            .mount()
            .await;
        let admins = HashSet::from([user_id!("@admin:example.org").to_owned()]);
        let verification = VerificationService::from_config(
            client.clone(),
            &VerificationConfig::default(),
            &UserAllowList::Only(HashSet::new()),
            &admins,
        );
        let console = AdminConsole::new(
            client.clone(),
            "test-bot".to_owned(),
            "1.2.3".to_owned(),
            Admins::new(admins),
            policy,
            Trust::Verified,
            verification,
            None,
            None,
            Verdicts::new(),
        );
        let room = client.get_room(room_id).expect("the synced room");
        (server, console, room)
    }

    fn command(body: &str) -> OriginalSyncRoomMessageEvent {
        let now = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        serde_json::from_value(json!({
            "type": "m.room.message", "event_id": "$command:example.org", "sender": ADMIN,
            "origin_server_ts": now, "content": {"msgtype": "m.text", "body": body},
        }))
        .unwrap()
    }

    /// The bodies of the messages the bot sent.
    async fn replies(server: &MatrixMockServer) -> Vec<Value> {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().contains("/send/m.room.message/"))
            .map(|r| r.body_json::<Value>().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn the_console_answers_its_admin_in_their_direct_chat() {
        let (server, console, room) = console_in(room_id!("!dm:example.org"), &[ADMIN], true).await;
        let dispatch = console.handle(&room, &command("!admin status"), None).await;
        assert!(matches!(dispatch, Dispatch::Handled));
        let sent = replies(&server).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["msgtype"], "m.notice");
        let body = sent[0]["body"].as_str().unwrap();
        assert!(body.starts_with("🤖 test-bot 1.2.3\n"), "{body}");

        // a bot command the console does not know goes to the bot, unanswered here
        let dispatch = console.handle(&room, &command("!plan"), None).await;
        assert!(matches!(dispatch, Dispatch::AdminDm));
        assert_eq!(replies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn the_console_refuses_admin_commands_in_a_shared_room() {
        let (server, console, room) = console_in(
            room_id!("!shared:example.org"),
            &[ADMIN, "@resident:example.org"],
            false,
        )
        .await;
        let dispatch = console.handle(&room, &command("!admin status"), None).await;
        assert!(matches!(dispatch, Dispatch::Handled));
        let replies = replies(&server).await;
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(
            replies[0]["body"],
            "🔒 Admin commands only work in a direct chat with me."
        );
    }

    #[tokio::test]
    async fn an_admins_cleartext_reaction_counts_in_their_encrypted_direct_chat() {
        let admin = user_id!("@admin:example.org");
        let dm = room_id!("!dm:example.org");
        // Clients send reactions in the clear, also in encrypted rooms (as the spec has it).
        let (_server, console, room) =
            console_with(dm, &[ADMIN], true, true, AdminDmConfig::default()).await;
        assert!(room.encryption_state().is_encrypted());
        assert!(
            !console.is_console(&room, admin, None).await,
            "a message must be encrypted"
        );
        assert!(console.is_console_reaction(&room, admin, None).await);

        // not in a room that is not encrypted, when the console wants encryption
        let (_server, console, room) =
            console_with(dm, &[ADMIN], true, false, AdminDmConfig::default()).await;
        assert!(!console.is_console_reaction(&room, admin, None).await);

        // not when the console wants a verified device: a cleartext reaction names none
        let verified = AdminDmConfig {
            require_verified_device: true,
            ..AdminDmConfig::default()
        };
        let (_server, console, room) = console_with(dm, &[ADMIN], true, true, verified).await;
        assert!(!console.is_console_reaction(&room, admin, None).await);

        // not from someone else, nor outside the admin's direct chat
        let (_server, console, room) = console_with(
            room_id!("!shared:example.org"),
            &[ADMIN, "@resident:example.org"],
            false,
            true,
            AdminDmConfig::default(),
        )
        .await;
        assert!(!console.is_console_reaction(&room, admin, None).await);
        assert!(
            !console
                .is_console_reaction(&room, user_id!("@resident:example.org"), None)
                .await
        );
    }

    #[tokio::test]
    async fn the_console_hands_a_command_back_when_the_server_cannot_say_whether_its_chat_is_private(
    ) {
        let (server, console, room) = console_in(room_id!("!dm:example.org"), &[ADMIN], true).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(wiremock::ResponseTemplate::new(502))
            .with_priority(1)
            .up_to_n_times(1)
            .mount(server.server())
            .await;
        let dispatch = console.handle(&room, &command("!admin status"), None).await;
        assert!(matches!(dispatch, Dispatch::Later), "{dispatch:?}");
        assert!(replies(&server).await.is_empty());
        // asked again, it answers
        let dispatch = console.handle(&room, &command("!admin status"), None).await;
        assert!(matches!(dispatch, Dispatch::Handled));
        assert_eq!(replies(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_direct_chat_the_server_shows_someone_else_in_is_no_console() {
        let (server, console, room) = console_in(room_id!("!dm:example.org"), &[ADMIN], true).await;
        let bot = room.client().user_id().unwrap().to_string();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path_regex(r"/rooms/[^/]+/state$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([
                member(&bot),
                member(ADMIN),
                {"type": "m.room.member", "state_key": "@eve:example.org", "sender": ADMIN,
                 "event_id": "$invite-eve", "origin_server_ts": 1,
                 "content": {"membership": "invite"}},
            ])))
            .with_priority(1)
            .mount(server.server())
            .await;
        let dispatch = console.handle(&room, &command("!admin status"), None).await;
        assert!(matches!(dispatch, Dispatch::Handled));
        let replies = replies(&server).await;
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(
            replies[0]["body"],
            "🔒 Admin commands only work in a direct chat with me."
        );
    }
}
