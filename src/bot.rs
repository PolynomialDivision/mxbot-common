//! One-call startup for the parts every bot shares.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use anyhow::{Context, Result};
use matrix_sdk::{
    ruma::{events::MessageLikeEventContent, OwnedRoomId, OwnedUserId, UserId},
    Client, Room,
};
use tracing::{error, info, warn};

use crate::{
    admin::AdminConsole,
    config::{MatrixConfig, SecurityConfig},
    private::{is_direct_with, Membership, Privacy, Standing},
    rooms::{self, DmAccounts, DynamicRooms, InvitePolicy},
    session,
    settings::SettingsStore,
    sync,
    verify::VerificationService,
};

/// Options for [`Bot::start`].
pub struct BotBuilder {
    name: String,
    version: String,
    store_path: PathBuf,
    matrix_store_path: Option<PathBuf>,
    settings: Option<SettingsStore>,
    admin_help: Option<String>,
    dynamic_rooms: DynamicRooms,
}

impl BotBuilder {
    /// Directory for the bot's own files; defaults to `$STORE_PATH` or `store`.
    pub fn store_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.store_path = path.into();
        self
    }

    /// Where the Matrix SDK keeps its sqlite stores; defaults to the store
    /// directory itself.
    pub fn matrix_store_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.matrix_store_path = Some(path.into());
        self
    }

    /// Runtime settings admins may change with `!admin set`.
    pub fn settings(mut self, settings: SettingsStore) -> Self {
        self.settings = Some(settings);
        self
    }

    /// Rooms the bot may be invited to besides `[security] allowed_rooms`,
    /// changeable while it runs (e.g. rooms admins authorize by command).
    pub fn dynamic_rooms(mut self, rooms: DynamicRooms) -> Self {
        self.dynamic_rooms = rooms;
        self
    }

    /// Bot-specific admin commands, listed by `!admin`.
    pub fn admin_help(mut self, help: impl Into<String>) -> Self {
        self.admin_help = Some(help.into());
        self
    }

    /// Restore the Matrix session, check it and install the shared handlers:
    /// verification, invite handling and the admin console.
    ///
    /// The check ([`session`]) refuses a token the homeserver rejects, a token of another
    /// account or device, and a new store under a device ID the server holds other keys for:
    /// the reason goes into the log and the status file, and the error ends `main` (a
    /// non-zero exit). A homeserver that does not answer is asked again with the sync's
    /// backoff, until it does or the bot is stopped. From then on a token the homeserver
    /// rejects stops the bot ([`Bot::run`] returns the error).
    ///
    /// A store without a sync position (a new device, a lost store) makes its first sync
    /// here, before the shared handlers or the bot's own exist: the history it brings is
    /// handed to no handler ([`crate::dispatch`]).
    pub async fn start(self, matrix: &MatrixConfig, security: &SecurityConfig) -> Result<Bot> {
        // Fail closed: a forgotten allow-list must not open the bot up.
        security.validate()?;
        sync::listen_for_stop();
        crate::status::start(self.name.clone());
        let mut matrix = matrix.clone();
        matrix.apply_env_overrides();
        crate::send::set_cleartext_mentions(crate::send::CleartextMentions::of(&matrix));

        tokio::fs::create_dir_all(&self.store_path)
            .await
            .with_context(|| format!("Creating store directory {}", self.store_path.display()))?;
        let matrix_store = self
            .matrix_store_path
            .unwrap_or_else(|| self.store_path.clone());
        let (client, user_id) =
            session::build_client(&matrix, &matrix_store, security.encryption_strategy.into())
                .await?;
        let device_id = client.device_id().context("no device after the restore")?;
        if let Err(refused) = session::check(
            &client,
            &user_id,
            device_id,
            &sync::Stop::bot(),
            sync::reconnect_backoff(),
        )
        .await
        {
            error!("Refusing to start: {refused}");
            crate::status::fatal(&refused.to_string()).await;
            return Err(refused.into());
        }
        if matrix.recovery_passphrase().is_none() {
            session::bootstrap_cross_signing(&client, &user_id).await;
        }
        session::watch_token(&client);
        // An empty store's first sync, before any handler exists (the shared ones below
        // included): its history reaches none of them.
        sync::sync_empty_store(&client, &sync::Stop::bot(), sync::reconnect_backoff()).await;
        crate::trust::set(security.trust);
        if crate::trust::follows_new_identities() {
            crate::trust::watch(client.clone()).await;
        }

        let admins = Arc::new(security.admins()?);
        if admins.is_empty() {
            warn!("No admin_users configured. Admin commands are disabled");
        } else {
            info!(admins = ?admins, "Admin users configured");
        }
        info!(
            inviters = %security.allowed_inviters.describe(),
            rooms = %security.allowed_rooms.describe(),
            "Invite policy"
        );
        let dm_rooms = Arc::new(security.dm_rooms()?);
        if !dm_rooms.is_empty() {
            info!(
                rooms = dm_rooms.len(),
                "Members of dm_rooms may open private chats"
            );
        }

        let verification = VerificationService::from_config(
            client.clone(),
            &security.verification,
            &security.allowed_inviters,
            &admins,
        );
        verification.install_handlers();
        if verification.allowed_users().is_empty() {
            warn!("No users may verify with the bot without an administrative grant");
        }

        // One list for the invites and the console: admins a bot takes from the directory's
        // groups (AdminConsole::admin_list().follow) may open their direct chat with it too.
        let admin_list = crate::admin::Admins::new((*admins).clone());
        let invites = InvitePolicy {
            inviters: security.allowed_inviters.clone(),
            rooms: security.allowed_rooms.clone(),
            dynamic_rooms: self.dynamic_rooms,
            admins: admin_list.clone(),
            dm_rooms: Arc::clone(&dm_rooms),
            dm_accounts: DmAccounts::default(),
        };
        rooms::install_invite_handler(&client, invites.clone());

        let admin = AdminConsole::new(
            client.clone(),
            self.name.clone(),
            self.version,
            admin_list,
            security.admin_dm.clone(),
            security.trust,
            verification.clone(),
            self.settings,
            self.admin_help,
            crate::private::Verdicts::new(),
        );

        Ok(Bot {
            client,
            user_id,
            store_path: self.store_path,
            inbound: Arc::new(std::sync::OnceLock::new()),
            recovery_key: matrix.recovery_passphrase().map(str::to_owned),
            identity_based: matches!(
                security.encryption_strategy,
                crate::config::EncryptionStrategy::IdentityBased
            ),
            verification,
            admin,
            invites,
            admin_dms_receive_broadcasts: security.admin_dm.receive_broadcasts,
        })
    }
}

/// How [`Bot::run`] ends: the error of a session that is gone ([`crate::status::fatal`]),
/// else `Ok`.
fn session_end() -> anyhow::Result<()> {
    match crate::status::fatal_reason() {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => Ok(()),
    }
}

/// A logged-in bot with the shared handlers installed. Cheap to clone.
#[derive(Clone)]
pub struct Bot {
    pub client: Client,
    pub user_id: OwnedUserId,
    /// The directory of the bot's own files ([`BotBuilder::store_path`]).
    pub store_path: PathBuf,
    /// The inbound pipeline once started ([`Bot::inbound`]): drained at the stop.
    inbound: Arc<std::sync::OnceLock<crate::dispatch::Inbound>>,
    /// Kept with the bot as before; the console holds its own handle.
    #[allow(dead_code)]
    pub(crate) verification: VerificationService,
    pub admin: AdminConsole,
    recovery_key: Option<String>,
    /// `encryption_strategy = "identity_based"`: only a signed device may send encrypted.
    identity_based: bool,
    invites: InvitePolicy,
    admin_dms_receive_broadcasts: bool,
}

impl Bot {
    /// `name` and `version` are shown by `!admin status`.
    pub fn builder(name: impl Into<String>, version: impl Into<String>) -> BotBuilder {
        BotBuilder {
            name: name.into(),
            version: version.into(),
            store_path: crate::config::store_path_from_env(),
            matrix_store_path: None,
            settings: None,
            admin_help: None,
            dynamic_rooms: DynamicRooms::default(),
        }
    }

    pub fn is_admin(&self, user_id: &UserId) -> bool {
        self.admin.is_admin(user_id)
    }

    /// Everyone who is an admin now (the configured ones and, for a bot that follows the
    /// directory's admin groups, theirs).
    pub fn admins(&self) -> HashSet<OwnedUserId> {
        self.admin.admins()
    }

    /// First sync (retried until it succeeds), then pending invites. With
    /// `trust = "cross_signed"`, identities that changed meanwhile are
    /// accepted before anything is sent. With `recovery_key`, the bot's own identity is
    /// stored or recovered first ([`crate::recovery`]). With `identity_based`, a device the
    /// account's identity has not signed is named (it cannot send encrypted).
    pub async fn initial_sync(&self) {
        sync::initial_sync(&self.client).await;
        if sync::stopping() {
            // asked to stop (SIGTERM, or the session is gone): nothing more to set up
            return;
        }
        if let Some(passphrase) = &self.recovery_key {
            crate::recovery::ensure(&self.client, passphrase).await;
        }
        if self.identity_based {
            session::report_own_device(&self.client).await;
        }
        if crate::trust::follows_new_identities() {
            crate::trust::accept_changed_in_rooms(&self.client).await;
        }
        rooms::join_pending_invites(&self.client, &self.invites).await;
    }

    /// Pending invites once more (as [`Bot::initial_sync`] does): for a bot that held
    /// direct-chat invites until its first directory read ([`DmAccounts::wait_for_first_read`]),
    /// right after that read.
    pub async fn process_pending_invites(&self) {
        rooms::join_pending_invites(&self.client, &self.invites).await;
    }

    /// The accounts that may open a direct chat with the bot for a while, besides the admins
    /// and `dm_rooms` (a bot that reads the directory fills it; shared with the invite
    /// handler).
    pub fn dm_accounts(&self) -> &DmAccounts {
        &self.invites.dm_accounts
    }

    /// Whether `user` is in one of `[security] dm_rooms` right now, asked of the server.
    pub async fn is_member(&self, user: &UserId) -> Membership {
        rooms::member_of_any(&self.client, &self.invites.dm_rooms, user).await
    }

    /// Who `user` is in `room`, for what a bot does only for the members of `[security] dm_rooms`
    /// and only in their private chat with it: the room is the bot's own direct chat with them
    /// (its `m.direct`: a group of two is none), just the two are in it, nobody else is invited or
    /// can come in, it is encrypted ([`Verdicts`]), and they are in one of these rooms now. Admins are no
    /// exception. Asked each time: someone who left is a stranger at their next message.
    pub async fn standing(&self, room: &Room, user: &UserId) -> Standing {
        match is_direct_with(room, user).await {
            Some(true) => {}
            Some(false) => return Standing::NotPrivate,
            None => return Standing::Unknown,
        }
        match self.privacy().of(room, user).await {
            Privacy::Private => {}
            Privacy::NotPrivate(_) => return Standing::NotPrivate,
            Privacy::Unknown => return Standing::Unknown,
        }
        match self.is_member(user).await {
            Membership::Joined => Standing::Member,
            Membership::NotJoined => Standing::Stranger,
            Membership::Unknown => Standing::Unknown,
        }
    }

    /// The inbound pipeline once it runs ([`crate::dispatch::InboundBuilder::start`]): for a
    /// handler that hands an event over again ([`crate::dispatch::Inbound::hand_over_again`]).
    pub fn started_inbound(&self) -> Option<crate::dispatch::Inbound> {
        self.inbound.get().cloned()
    }

    /// The inbound pipeline ([`crate::dispatch`]): register the bot's handlers on it, then
    /// `start()` it before [`Bot::initial_sync`]. Its ledger lives in the store directory.
    pub fn inbound(&self) -> crate::dispatch::InboundBuilder {
        crate::dispatch::InboundBuilder::new(
            self.client.clone(),
            &self.store_path,
            Some(self.admin.clone()),
            Some(Arc::clone(&self.inbound)),
        )
    }

    /// Sync until SIGTERM/SIGINT, then return so `main` can exit cleanly
    /// (instead of being killed by `docker stop` after its timeout). Once the homeserver
    /// rejects the bot's token, returns that as the error (`main` exits non-zero).
    pub async fn run(&self) -> anyhow::Result<()> {
        self.run_with(|| {}).await
    }

    /// [`Bot::run`], calling `on_reconnect` whenever the sync loop restarts.
    ///
    /// On SIGTERM the sync stops (between two responses), then the inbound pipeline's queues
    /// are worked off for up to [`sync::STOP_GRACE`]: a handler that runs finishes. What is
    /// still queued then is taken up at the next start (its ledger). A bot without the
    /// pipeline waits as before for the batch its own handlers are on.
    pub async fn run_with(&self, on_reconnect: impl FnMut()) -> anyhow::Result<()> {
        let sync = sync::sync_until_stopped(&self.client, on_reconnect);
        tokio::pin!(sync);
        tokio::select! {
            () = &mut sync => return session_end(),
            () = sync::stop_requested() => {}
        }
        let deadline = tokio::time::Instant::now() + sync::STOP_GRACE;
        if tokio::time::timeout_at(deadline, &mut sync).await.is_ok() {
            info!("Stopped after the last sync batch");
        } else {
            info!("Stopped: no sync batch finished in time (idle, or a handler still busy)");
        }
        if let Some(inbound) = self.inbound.get() {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if inbound.drain(left).await {
                info!("Every event taken was handled");
            } else {
                warn!(
                    left = inbound.backlog(),
                    "Stopping with events not handled yet; the next start takes them up"
                );
            }
        }
        session_end()
    }

    /// The bot's one verdict on its private chats ([`crate::private::Verdicts`]), shared with
    /// its admin console.
    pub fn privacy(&self) -> crate::private::Verdicts {
        self.admin.privacy().clone()
    }

    /// `content` into every room of [`Bot::broadcast_rooms`], each with retries of transient
    /// failures (429, 5xx, network: one transaction ID through the retries), so a busy homeserver
    /// loses no post. Returns the rooms it still failed in; each is logged as a warning.
    pub async fn broadcast<C>(&self, content: C) -> Vec<(OwnedRoomId, matrix_sdk::Error)>
    where
        C: MessageLikeEventContent + Clone,
    {
        let mut failed = Vec::new();
        for room in self.broadcast_rooms() {
            let sent = crate::send::send_content(
                &room,
                &content,
                &matrix_sdk::ruma::TransactionId::new(),
                crate::send::Retry::default(),
            )
            .await;
            if let Err(e) = sent {
                warn!(room = %room.room_id(), "Broadcast failed: {e}");
                failed.push((room.room_id().to_owned(), e));
            }
        }
        failed
    }

    /// [`Self::broadcast`] for a [`crate::format::Message`] under `key` (a transaction ID per
    /// room).
    pub async fn broadcast_message(
        &self,
        message: &crate::format::Message,
        key: &crate::send::SendKey,
    ) -> Vec<(OwnedRoomId, matrix_sdk::Error)> {
        let mut failed = Vec::new();
        for room in self.broadcast_rooms() {
            if let Err(e) = crate::send::post(&room, message, key).await {
                warn!(room = %room.room_id(), "Broadcast failed: {e}");
                failed.push((room.room_id().to_owned(), e));
            }
        }
        failed
    }

    /// Joined rooms for broadcast posts: allowed rooms, without admin
    /// direct chats (unless `[security.admin_dm] receive_broadcasts`).
    pub fn broadcast_rooms(&self) -> Vec<Room> {
        rooms::broadcast_rooms(
            &self.client,
            &self.invites.rooms,
            &self.admins(),
            self.admin_dms_receive_broadcasts,
        )
    }
}
