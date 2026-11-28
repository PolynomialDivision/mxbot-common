//! A bot's cross-signing identity outlives its store.
//!
//! The private cross-signing keys live only in the bot's store. Once that is lost the bot
//! cannot sign a new device, and a homeserver lets nobody replace the keys without
//! interactive auth, which a bot cannot give: the account keeps an identity nobody holds.
//!
//! With `[matrix] recovery_key` set, the keys are also kept in the account's secret storage,
//! encrypted with that passphrase, next to a room key backup. A start from an empty store
//! takes the identity back from there, signs the new device with it and fetches the room
//! keys. Whoever verified the bot has nothing to do.
//!
//! [`ensure`] runs after the first sync ([`crate::Bot::initial_sync`]): only then are the
//! device keys on the server and the account's identity known.

use anyhow::{bail, Context, Result};
use matrix_sdk::{encryption::secret_storage::SecretStorageError, Client};
use tracing::{error, info, warn};

/// What one start has to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The identity is here and in secret storage: check that the passphrase still opens it.
    Check,
    /// The identity is here only: put it into secret storage.
    Store,
    /// The identity is in secret storage only (an empty store): take it back.
    Recover,
    /// There is no identity yet (a new account): make one, then store it.
    Create,
}

pub(crate) fn step(holds_identity: bool, stored_on_server: bool) -> Step {
    match (holds_identity, stored_on_server) {
        (true, true) => Step::Check,
        (true, false) => Step::Store,
        (false, true) => Step::Recover,
        (false, false) => Step::Create,
    }
}

/// What [`ensure`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    /// The identity was in secret storage already and the passphrase opens it.
    Kept,
    /// The passphrase had changed: the keys were stored again under the new one.
    StoredAgain,
    /// The identity was put into secret storage.
    Stored,
    /// A new account: an identity was made and put into secret storage.
    Created,
    /// An empty store: the identity was taken back and this device signed with it.
    Recovered,
}

impl std::fmt::Display for Done {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Done::Kept => "The cross-signing identity is in secret storage",
            Done::StoredAgain => {
                "The cross-signing identity is in secret storage again, under the new passphrase"
            }
            Done::Stored => "The cross-signing identity is now in secret storage",
            Done::Created => "A cross-signing identity was made and is now in secret storage",
            Done::Recovered => {
                "The cross-signing identity was recovered from secret storage; this device is signed"
            }
        })
    }
}

/// Keep the identity recoverable with `passphrase`, or recover it. Never fatal: a bot
/// without a signed device still works, so a failure is logged and the next start tries
/// again.
pub async fn ensure(client: &Client, passphrase: &str) {
    match run(client, passphrase).await {
        Ok(done) => info!("{done}"),
        Err(error) => error!("The cross-signing identity is not recoverable: {error:#}"),
    }
}

/// [`ensure`], telling what happened.
pub async fn run(client: &Client, passphrase: &str) -> Result<Done> {
    let encryption = client.encryption();
    let stored = encryption
        .secret_storage()
        .is_enabled()
        .await
        .context("asking for the account's secret storage")?;
    let holds = holds_identity(client).await?;

    match step(holds, stored) {
        Step::Check => match encryption
            .secret_storage()
            .open_secret_store(passphrase)
            .await
        {
            Ok(_) => Ok(Done::Kept),
            // Another passphrase than the one the storage was made with (it was rotated):
            // this store still holds the keys, so they go in again under the new one.
            Err(SecretStorageError::SecretStorageKey(_)) => {
                warn!("The recovery passphrase does not open the secret storage; storing the keys again");
                encryption
                    .recovery()
                    .reset_key()
                    .with_passphrase(passphrase)
                    .await
                    .context("storing the keys under the new passphrase")?;
                Ok(Done::StoredAgain)
            }
            Err(error) => Err(error).context("opening the secret storage"),
        },
        Step::Store => {
            store(client, passphrase).await?;
            Ok(Done::Stored)
        }
        Step::Recover => {
            encryption.recovery().recover(passphrase).await.context(
                "recovering from secret storage (is the passphrase the one it was stored with?)",
            )?;
            if !holds_identity(client).await? {
                bail!("secret storage was read, but this device is still not signed by the account's identity");
            }
            Ok(Done::Recovered)
        }
        Step::Create => {
            let user_id = client.user_id().context("not logged in")?.to_owned();
            crate::session::bootstrap_cross_signing(client, &user_id).await;
            if !holds_identity(client).await? {
                bail!(
                    "this store does not hold the account's identity and nothing is in secret \
                     storage: the account's cross-signing keys have to be reset on the homeserver"
                );
            }
            store(client, passphrase).await?;
            Ok(Done::Created)
        }
    }
}

async fn store(client: &Client, passphrase: &str) -> Result<()> {
    client
        .encryption()
        .recovery()
        .enable()
        .with_passphrase(passphrase)
        .await
        .context("creating the secret storage and the key backup")?;
    Ok(())
}

/// This store holds the private keys of the identity the server has for the account: all
/// three keys are here, and this device carries that identity's signature. Keys left from a
/// bootstrap the server refused do not count.
async fn holds_identity(client: &Client) -> Result<bool> {
    let encryption = client.encryption();
    let complete = encryption
        .cross_signing_status()
        .await
        .is_some_and(|s| s.has_master && s.has_self_signing && s.has_user_signing);
    if !complete {
        return Ok(false);
    }
    // what the server says now, not what the store remembers
    let user_id = client.user_id().context("not logged in")?;
    encryption
        .request_user_identity(user_id)
        .await
        .context("asking for the account's identity")?;
    Ok(encryption
        .get_own_device()
        .await?
        .is_some_and(|device| device.is_cross_signed_by_owner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_start_has_one_step() {
        assert_eq!(step(true, true), Step::Check);
        assert_eq!(step(true, false), Step::Store);
        // an empty store never makes a new identity while the old one can be taken back
        assert_eq!(step(false, true), Step::Recover);
        assert_eq!(step(false, false), Step::Create);
    }
}
