//! Matrix client construction, session restore and the checks before a bot uses it.
//!
//! The only variation across bots is where the sqlite store lives, which is
//! passed as `store_path`.
//!
//! [`crate::Bot::start`] checks the session before anything is uploaded ([`check`]): the
//! token is the configured account's, for the configured device, and the server holds no
//! other keys for that device than this store has. And it stops the bot once the homeserver
//! rejects the token while it runs ([`watch_token`]). Each refusal is a [`Refused`], named in
//! the log and in the status file ([`crate::status::fatal`]), and the process exits non-zero.

use std::{collections::BTreeMap, path::Path, time::Duration};

use anyhow::{Context, Result};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    config::RequestConfig,
    encryption::{BackupDownloadStrategy, EncryptionSettings},
    ruma::{
        api::{client::keys::get_keys, error::ErrorKind},
        DeviceId, OwnedDeviceId, OwnedUserId, UserId,
    },
    Client, HttpError, SessionChange, SessionMeta, SessionTokens,
};
use matrix_sdk_crypto::CollectStrategy;
use tokio::{sync::broadcast::error::RecvError, time::sleep};
use tracing::{error, info, warn};

use crate::{config::MatrixConfig, retry::Backoff, sync::Stop};

/// Build a Matrix client, restore the token session and bootstrap cross-signing.
///
/// With `recovery_key` set, cross-signing is left to [`crate::recovery::ensure`] after the
/// first sync ([`crate::Bot::initial_sync`] calls it; for a secondary account call it
/// yourself): an empty store must take the account's identity back, not make another one.
///
/// `store_path` is passed directly to the sqlite store: pass exactly what you
/// previously passed to `.sqlite_store(...)`. The directory is created if it
/// does not exist. Returns the ready-to-use client and the resolved OwnedUserId.
///
/// Most bots should use [`crate::Bot::start`], which calls this for the
/// primary account; call it directly for secondary accounts.
pub async fn build_and_restore(
    cfg: &MatrixConfig,
    store_path: &Path,
    encryption: CollectStrategy,
) -> Result<(Client, OwnedUserId)> {
    let (client, user_id) = build_client(cfg, store_path, encryption).await?;
    if cfg.recovery_passphrase().is_none() {
        bootstrap_cross_signing(&client, &user_id).await;
    }
    Ok((client, user_id))
}

/// [`build_and_restore`] without the cross-signing bootstrap: nothing has been sent to the
/// server yet (the bootstrap uploads this store's device keys).
pub(crate) async fn build_client(
    cfg: &MatrixConfig,
    store_path: &Path,
    encryption: CollectStrategy,
) -> Result<(Client, OwnedUserId)> {
    if cfg.access_token.trim().is_empty() {
        anyhow::bail!(
            "No Matrix access token for {}: set [matrix] access_token or MATRIX_ACCESS_TOKEN",
            cfg.user_id
        );
    }
    tokio::fs::create_dir_all(store_path).await?;

    let client = Client::builder()
        .homeserver_url(&cfg.homeserver)
        // `max_retry_time` would only cap a single delay, and the SDK's default is the same
        .request_config(
            RequestConfig::new()
                .timeout(Duration::from_secs(30))
                .retry_limit(3),
        )
        .sqlite_store(store_path, None)
        // No event cache: it would keep every timeline event of every room on disk, decrypted
        // and without expiry, and an error of its own would make the sync skip a batch. Bots
        // read events from the sync and ask the server for older ones.
        .with_event_cache(false)
        .with_room_key_recipient_strategy(encryption)
        // after a recovery the room keys of the backup are fetched once; nothing otherwise
        .with_encryption_settings(EncryptionSettings {
            backup_download_strategy: if cfg.recovery_passphrase().is_some() {
                BackupDownloadStrategy::OneShot
            } else {
                BackupDownloadStrategy::Manual
            },
            ..Default::default()
        })
        .build()
        .await
        .context("Failed to build Matrix client")?;

    let user_id: OwnedUserId = cfg.user_id.parse().context("Invalid user_id in config")?;
    let device_id: OwnedDeviceId = cfg.device_id.as_str().into();

    client
        .restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: user_id.clone(),
                device_id,
            },
            tokens: SessionTokens {
                access_token: cfg.access_token.clone(),
                refresh_token: None,
            },
        })
        .await
        .context("Failed to restore Matrix session")?;

    info!("Session restored as {user_id}");
    Ok((client, user_id))
}

/// Why a bot refuses to go on with its session. The text is the reason in the log and in the
/// status file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The homeserver does not accept the access token (`M_UNKNOWN_TOKEN`): revoked, replaced
    /// or never valid. Only a new token helps.
    UnknownToken,
    /// The token belongs to another account than the configured one.
    OtherAccount {
        configured: OwnedUserId,
        token: OwnedUserId,
    },
    /// The token belongs to another device than the configured one: the bot would upload its
    /// keys under a device nobody encrypts for.
    OtherDevice {
        configured: OwnedDeviceId,
        token: OwnedDeviceId,
    },
    /// The server holds other keys for the configured device than this store has: a new (lost,
    /// replaced) store under an old device ID. Its new keys would replace the old ones, which
    /// clients that knew the device refuse; a new store needs a new device ID.
    NewStoreOldDevice { device: OwnedDeviceId },
    /// The homeserver refused the check for another reason.
    Other(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::UnknownToken => {
                f.write_str("The homeserver rejects the access token (M_UNKNOWN_TOKEN)")
            }
            Refused::OtherAccount { configured, token } => {
                write!(f, "The access token is {token}'s, not {configured}'s")
            }
            Refused::OtherDevice { configured, token } => write!(
                f,
                "The access token is for device {token}, not {configured}"
            ),
            Refused::NewStoreOldDevice { device } => write!(
                f,
                "A new store under device {device}, whose other keys the \
                 server holds; log in under a new device ID (device_generation)"
            ),
            Refused::Other(error) => write!(f, "The homeserver refused the session check: {error}"),
        }
    }
}

impl std::error::Error for Refused {}

/// Check the restored session before the bot sends anything with it: `whoami` names the
/// configured account and device, and the server's keys for that device, if any, are this
/// store's. A failure the server may get over (no answer, 5xx, 429) is retried with `backoff`
/// until it answers or `stop` is set (then `Ok`: the bot is stopping anyway).
pub(crate) async fn check(
    client: &Client,
    user_id: &UserId,
    device_id: &DeviceId,
    stop: &Stop,
    mut backoff: Backoff,
) -> Result<(), Refused> {
    let mut attempt = 1u32;
    loop {
        match check_once(client, user_id, device_id).await {
            Ok(()) => return Ok(()),
            Err(Failure::Refused(refused)) => return Err(refused),
            Err(Failure::Transient(error)) => {
                let delay = backoff.next_delay();
                warn!(attempt, retry_in_secs = delay.as_secs(), %error, "Could not check the Matrix session");
                tokio::select! {
                    () = sleep(delay) => {}
                    () = stop.wait() => return Ok(()),
                }
                attempt += 1;
            }
        }
    }
}

enum Failure {
    Refused(Refused),
    Transient(HttpError),
}

impl From<HttpError> for Failure {
    fn from(error: HttpError) -> Self {
        if matches!(
            error.client_api_error_kind(),
            Some(ErrorKind::UnknownToken { .. })
        ) {
            return Failure::Refused(Refused::UnknownToken);
        }
        match error.as_client_api_error().map(|e| e.status_code.as_u16()) {
            // no Matrix answer at all (a network error, a timeout), an overload or a restart
            None => Failure::Transient(error),
            Some(status) if crate::send::is_transient_status(status) => Failure::Transient(error),
            Some(_) => Failure::Refused(Refused::Other(error.to_string())),
        }
    }
}

async fn check_once(
    client: &Client,
    user_id: &UserId,
    device_id: &DeviceId,
) -> Result<(), Failure> {
    let whoami = client.whoami().await?;
    if whoami.user_id != user_id {
        return Err(Failure::Refused(Refused::OtherAccount {
            configured: user_id.to_owned(),
            token: whoami.user_id,
        }));
    }
    match whoami.device_id {
        Some(token) if token != device_id => {
            return Err(Failure::Refused(Refused::OtherDevice {
                configured: device_id.to_owned(),
                token,
            }))
        }
        Some(_) => {}
        None => warn!("The homeserver does not say which device the access token is for"),
    }

    let mut request = get_keys::v3::Request::new();
    request.device_keys = BTreeMap::from([(user_id.to_owned(), vec![device_id.to_owned()])]);
    let response = client.send(request).await?;
    let on_server = response
        .device_keys
        .get(user_id)
        .and_then(|devices| devices.get(device_id))
        .and_then(|keys| {
            keys.get_field::<BTreeMap<String, String>>("keys")
                .ok()
                .flatten()
        })
        .and_then(|keys| keys.get(&format!("ed25519:{device_id}")).cloned());
    let Some(on_server) = on_server else {
        // a device the server has no keys of (new): this store's keys go up with the first sync
        return Ok(());
    };
    match client.encryption().ed25519_key().await {
        Some(here) if here == on_server => Ok(()),
        Some(_) => Err(Failure::Refused(Refused::NewStoreOldDevice {
            device: device_id.to_owned(),
        })),
        None => {
            warn!("This store has no device keys to compare with the server's");
            Ok(())
        }
    }
}

/// With `encryption_strategy = "identity_based"`, a device the account's cross-signing identity
/// has not signed cannot send into encrypted rooms (the SDK refuses with "your device is not
/// verified"): after a lost store under a new device ID without a recovery key, say. Says so
/// once, after the first sync: one error in the log and the status gauge `own_device_signed`
/// (1 or 0). The bot goes on (unencrypted rooms work, and someone may verify the device). An
/// account without an identity says nothing: no gauge.
pub(crate) async fn report_own_device(client: &Client) {
    let Some(signed) = own_device_signed(client).await else {
        return;
    };
    crate::status::gauge("own_device_signed").set(if signed { 1.0 } else { 0.0 });
    if !signed {
        let device = client
            .device_id()
            .map(ToString::to_string)
            .unwrap_or_default();
        error!(
            "This device ({device}) is not signed by the account's cross-signing identity: with \
             encryption_strategy = \"identity_based\" the bot cannot send into encrypted rooms \
             (unencrypted ones work). Either give it the recovery key ([matrix] recovery_key) \
             to take the identity back at its next start, or verify this device from a session \
             that holds the identity"
        );
    }
}

/// Whether this device carries the signature of the account's identity, as the server has it
/// now; `None` when the server has no identity for the account (keys made in this store but
/// never uploaded do not count), or when that cannot be asked.
async fn own_device_signed(client: &Client) -> Option<bool> {
    let user_id = client.user_id()?.to_owned();
    let mut request = get_keys::v3::Request::new();
    request.device_keys = BTreeMap::from([(user_id.clone(), Vec::new())]);
    let on_server = match client.send(request).await {
        Ok(response) => response.master_keys.contains_key(&user_id),
        Err(error) => {
            warn!(%error, "Could not ask for the account's cross-signing identity");
            return None;
        }
    };
    if !on_server {
        return None;
    }
    let encryption = client.encryption();
    // the store learns the server's identity, which the device's signature is checked against
    if let Err(error) = encryption.request_user_identity(&user_id).await {
        warn!(%error, "Could not ask for the account's cross-signing identity");
        return None;
    }
    let device = encryption.get_own_device().await.ok()??;
    Some(device.is_cross_signed_by_owner())
}

/// From now on, stop the bot once the homeserver rejects its access token (`M_UNKNOWN_TOKEN`
/// on any request): the reason goes into the log and the status file, the bot is asked to stop
/// ([`crate::Bot::run`] then returns the error), and if the process is still there after the
/// stop's grace time it exits with status 1. Without this a bot whose token was revoked
/// reconnects for ever. Errors the server may get over never count as a rejected token.
pub(crate) fn watch_token(client: &Client) {
    let mut changes = client.subscribe_to_session_changes();
    tokio::spawn(async move {
        loop {
            match changes.recv().await {
                Ok(SessionChange::UnknownToken(_)) => break,
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            }
        }
        let reason = Refused::UnknownToken.to_string();
        error!("{reason}; stopping");
        crate::status::fatal(&reason).await;
        crate::sync::request_stop();
        sleep(crate::sync::STOP_GRACE + Duration::from_secs(2)).await;
        error!("{reason}; exiting");
        std::process::exit(1);
    });
}

/// Bootstrap cross-signing keys, skipping if keys are already present.
///
/// Skipping is important: on matrix.org the upload requires UIA (m.oauth)
/// which a headless bot cannot complete. Calling bootstrap when keys are
/// already present triggers a 401 on every startup for no benefit.
///
/// Called internally by `build_and_restore`. Exported so bots that need to
/// call it at a different point in startup can do so.
pub async fn bootstrap_cross_signing(client: &Client, user_id: &OwnedUserId) {
    if let Some(status) = client.encryption().cross_signing_status().await {
        if status.has_master && status.has_self_signing && status.has_user_signing {
            info!(
                user_id = %user_id,
                "Cross-signing already complete. Skipping bootstrap"
            );
            return;
        }
        info!(
            user_id = %user_id,
            has_master         = status.has_master,
            has_self_signing   = status.has_self_signing,
            has_user_signing   = status.has_user_signing,
            "Cross-signing incomplete. Attempting bootstrap"
        );
    }
    match client.encryption().bootstrap_cross_signing(None).await {
        Ok(()) => info!(user_id = %user_id, "Cross-signing bootstrapped"),
        Err(e) => warn!(
            user_id = %user_id,
            error   = %e,
            "Cross-signing bootstrap failed (non-fatal)"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        matrix_error,
        wiremock::{
            matchers::{method, path_regex},
            Mock, ResponseTemplate,
        },
        MatrixMockServer,
    };
    use serde_json::json;

    fn fast() -> Backoff {
        Backoff::new(Duration::from_millis(10), Duration::from_millis(20))
    }

    async fn whoami_requests(server: &MatrixMockServer) -> usize {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/account/whoami"))
            .count()
    }

    /// A client that does not retry by itself, whose server knows no keys of it.
    async fn client(server: &MatrixMockServer) -> Client {
        let client = server.client_builder().build().await;
        Mock::given(method("POST"))
            .and(path_regex(r"/keys/query$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"device_keys": {}})))
            .mount(server.server())
            .await;
        client
    }

    #[tokio::test]
    async fn a_homeserver_that_is_down_at_the_start_is_asked_again() {
        let server = MatrixMockServer::new().await;
        let client = client(&server).await;
        let (user, device) = (client.user_id().unwrap(), client.device_id().unwrap());
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(server.server())
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"user_id": user, "device_id": device})),
            )
            .mount(server.server())
            .await;
        let (_stop, stop) = Stop::own();
        assert_eq!(check(&client, user, device, &stop, fast()).await, Ok(()));
        assert_eq!(whoami_requests(&server).await, 3);
    }

    #[tokio::test]
    async fn a_rejected_token_is_not_asked_again() {
        let server = MatrixMockServer::new().await;
        let client = client(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(matrix_error(401, "M_UNKNOWN_TOKEN"))
            .mount(server.server())
            .await;
        let (_stop, stop) = Stop::own();
        let (user, device) = (client.user_id().unwrap(), client.device_id().unwrap());
        assert_eq!(
            check(&client, user, device, &stop, fast()).await,
            Err(Refused::UnknownToken)
        );
        assert_eq!(whoami_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_for_a_homeserver_that_stays_down() {
        let server = MatrixMockServer::new().await;
        let client = client(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/account/whoami$"))
            .respond_with(ResponseTemplate::new(502))
            .mount(server.server())
            .await;
        let (stop_tx, stop) = Stop::own();
        let (user, device) = (client.user_id().unwrap(), client.device_id().unwrap());
        let slow = Backoff::new(Duration::from_secs(300), Duration::from_secs(300));
        let checking = check(&client, user, device, &stop, slow);
        let stopping = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop_tx.send_replace(true);
        };
        let (checked, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(checking, stopping)
        })
        .await
        .expect("not after the backoff");
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn every_reason_fits_the_status_file() {
        let reasons = [
            Refused::UnknownToken,
            Refused::OtherAccount {
                configured: "@bot:example.org".try_into().unwrap(),
                token: "@a-rather-long-account-name:example.org"
                    .try_into()
                    .unwrap(),
            },
            Refused::OtherDevice {
                configured: "BOTDEVICE".into(),
                token: "ANOTHERDEVICE".into(),
            },
            Refused::NewStoreOldDevice {
                device: "BOTDEVICE".into(),
            },
        ];
        for reason in reasons {
            let text = reason.to_string();
            assert_eq!(crate::status::sanitize_reason(&text), text, "kept whole");
        }
    }
}
