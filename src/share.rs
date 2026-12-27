//! Share links: a bot's link to a site behind the operator's login, open for a short session
//! without that login (link-bot's answers, radar-bot's digests).
//!
//! The operator's share gate makes a share for one site and says where it opens; the link is
//! that address with the path the message would link to anyway. A share link opens the site for
//! whoever has it, so it goes only into a message all of whose rooms are named for it
//! (`[links.share] rooms`) and closed right now ([`crate::private::closed_room`]). It is an
//! extra: whatever fails, the message shows the plain address and goes out.
//!
//! [`Shares`] is all a bot needs, over its own database ([`SCHEMA`], one more migration):
//!
//! 1. [`Shares::addresses`] before a message is sent: the addresses it shows. The shares made
//!    for it are registered first, under the bot's key of the message, so none is ever shown
//!    that the bot does not know.
//! 2. [`Shares::shown_at`] once it is sent: the event people may delete.
//! 3. [`Shares::end`] when the message is taken away, [`Shares::deleted`] when somebody deleted
//!    an event, [`Shares::replaced`] when an edit went out: what is not shown any more ends.
//! 4. [`Shares::keep_sweeping`] once at the start: ends later what the gate was away for.
//!
//! A message has a transaction ID of its own and the homeserver keeps the first event sent
//! under it, so after a send that failed nobody knows which try the room shows. Shares of every
//! try of one content (`version`) stay registered side by side, and end together.
//!
//! A message to one person in their private chat with the bot can carry links to share further
//! instead ([`Shares::pages`]): each opens one page, not its site. The bot answers for the chat then,
//! not the list of rooms.
//!
//! Kept are the gate's IDs of the shares and when they end: never a link, never the token.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{ensure, Context, Result};
use futures_util::{future::join_all, StreamExt};
use matrix_sdk::{
    ruma::{EventId, OwnedRoomId, RoomId},
    Room,
};
use reqwest::header::HeaderValue;
use serde::Deserialize;
use tracing::{debug, warn};
use url::Url;

use crate::{outbox::unix_now, private, sqlite::Db, supervise};

mod gate;
mod register;
#[cfg(test)]
mod tests;

use gate::{Gate, Share};
use register::Register;
pub use register::SCHEMA;

/// How long asking the server about a message's rooms may take, all of them together.
const ROOMS_WITHIN: Duration = Duration::from_secs(10);
/// How often the shares the gate could not end are tried again, and old rows go.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

/// `[links.share]` as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShareConfig {
    /// The gate, as the bot reaches it (`http://share-gate:8080`).
    url: String,
    /// The bot's token there.
    token: String,
    /// The rooms (IDs) whose messages may carry share links.
    rooms: Vec<String>,
}

/// `[links.share]`, checked. Its `Debug` shows no token.
#[derive(Clone, Debug)]
pub struct Sharing {
    gate: Gate,
    rooms: HashSet<OwnedRoomId>,
}

impl ShareConfig {
    /// The configuration checked; an error names what is wrong, never the token.
    pub fn checked(&self) -> Result<Sharing> {
        let url = Url::parse(&self.url).context("[links.share] url is no URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.has_host(),
            "[links.share] url must start with http:// or https://"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "[links.share] url must not carry credentials, a query or a fragment"
        );
        let token = self.token.trim();
        ensure!(!token.is_empty(), "[links.share] token is empty");
        let mut token = HeaderValue::from_str(&format!("Bearer {token}"))
            .ok()
            .context("[links.share] token has characters no token has")?;
        token.set_sensitive(true);
        let rooms = self
            .rooms
            .iter()
            .map(|room| {
                RoomId::parse(room.as_str())
                    .with_context(|| format!("[links.share] rooms: {room:?} is no room ID"))
            })
            .collect::<Result<_>>()?;
        Ok(Sharing {
            gate: Gate::new(url, token)?,
            rooms,
        })
    }
}

/// Links that open one page each ([`Shares::pages`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pages {
    /// For every page asked for its link; `None` where the gate gave none.
    pub links: Vec<Option<Url>>,
    /// When the first of them ends (Unix seconds); 0 without any.
    pub ends: i64,
}

/// The share links of a bot's messages: made, registered and ended. Cheap to clone. Without a
/// configuration every address stays plain; shares registered before run out by themselves.
#[derive(Clone)]
pub struct Shares {
    sharing: Option<Arc<Sharing>>,
    register: Register,
}

impl Shares {
    /// Over `db`, whose migrations have [`SCHEMA`].
    pub fn new(sharing: Option<Sharing>, db: &Db) -> Self {
        Self {
            sharing: sharing.map(Arc::new),
            register: Register::new(db),
        }
    }

    /// The addresses a message shows for the `plain` ones (frontend addresses), in their order:
    /// share links if every one of `rooms`, all the rooms the message goes to, may carry them;
    /// one share per site. An address whose site the gate gives no share for stays plain.
    ///
    /// `message` is the bot's own key of the message (the same for each try and each edit),
    /// `version` what it shows (the same for each try of one content, another for an edit).
    pub async fn addresses(
        &self,
        rooms: &[Room],
        message: &str,
        version: &str,
        plain: &[Url],
    ) -> Vec<Url> {
        match self.shared(rooms, message, version, plain).await {
            Ok(Some(addresses)) => addresses,
            Ok(None) => plain.to_vec(),
            Err(error) => {
                warn!("No share links in a message, it shows the plain addresses: {error:#}");
                plain.to_vec()
            }
        }
    }

    /// [`Self::addresses`]; `None`: the plain ones.
    async fn shared(
        &self,
        rooms: &[Room],
        message: &str,
        version: &str,
        plain: &[Url],
    ) -> Result<Option<Vec<Url>>> {
        let Some(sharing) = &self.sharing else {
            return Ok(None);
        };
        let mut sites: Vec<&str> = Vec::new();
        for site in plain.iter().filter_map(Url::host_str) {
            if !sites.contains(&site) {
                sites.push(site);
            }
        }
        if sites.is_empty() || !sharing.may_carry(rooms).await {
            return Ok(None);
        }
        let made = join_all(sites.iter().map(|site| sharing.gate.make(site, None))).await;
        let mut shares = Vec::new();
        for (site, made) in sites.into_iter().zip(made) {
            match made {
                Ok(share) => shares.push((site, share)),
                Err(error) => warn!(site, "The share gate made no share: {error:#}"),
            }
        }
        if shares.is_empty() {
            return Ok(None);
        }
        let made: Vec<&Share> = shares.iter().map(|(_, share)| share).collect();
        self.registered(sharing, message, version, &made).await?;
        Ok(Some(
            plain
                .iter()
                .map(|address| {
                    shares
                        .iter()
                        .find(|(site, _)| address.host_str() == Some(site))
                        .map_or_else(|| address.clone(), |(_, share)| share.link(address))
                })
                .collect(),
        ))
    }

    /// Register the shares made for `message`, before anything shows them.
    async fn registered(
        &self,
        sharing: &Sharing,
        message: &str,
        version: &str,
        shares: &[&Share],
    ) -> Result<()> {
        let rows = shares.iter().map(|s| (s.id.clone(), s.ends)).collect();
        if let Err(error) = self.register.add(message, version, rows).await {
            // not registered, so not shown either; what the gate does not hear now runs out
            join_all(shares.iter().map(|share| sharing.gate.end(&share.id))).await;
            return Err(error.context("registering the shares"));
        }
        Ok(())
    }

    /// A link for each of `pages` (frontend addresses) that opens this page and what it needs, and
    /// nothing else of its site, for whoever has it: for a message to share further. `[links.share]
    /// rooms` does not matter here: the caller made sure who gets the message (a private chat with
    /// someone who may share, [`crate::Bot::standing`]).
    ///
    /// `message` and `version` as for [`Self::addresses`]. An error is the database's.
    pub async fn pages(&self, message: &str, version: &str, pages: &[Url]) -> Result<Pages> {
        let Some(sharing) = &self.sharing else {
            return Ok(Pages {
                links: vec![None; pages.len()],
                ends: 0,
            });
        };
        let made = join_all(pages.iter().map(|page| async move {
            let site = page.host_str()?;
            let path = &page[url::Position::BeforePath..url::Position::AfterQuery];
            match sharing.gate.make(site, Some(path)).await {
                Ok(share) => Some(share),
                Err(error) => {
                    warn!(site, "The share gate made no share of a page: {error:#}");
                    None
                }
            }
        }))
        .await;
        let shares: Vec<&Share> = made.iter().flatten().collect();
        self.registered(sharing, message, version, &shares).await?;
        Ok(Pages {
            ends: shares.iter().map(|share| share.ends).min().unwrap_or(0),
            links: pages
                .iter()
                .zip(&made)
                .map(|(page, share)| Some(share.as_ref()?.link(page)))
                .collect(),
        })
    }

    /// Whether the bot has a gate to make shares at.
    pub fn configured(&self) -> bool {
        self.sharing.is_some()
    }

    /// `message` is the event `event` in `room` (one of several, for a message that goes to
    /// several rooms). Nothing is kept for a message without shares.
    pub async fn shown_at(&self, message: &str, room: &RoomId, event: &EventId) -> Result<()> {
        self.register
            .shown_at(message, room, event)
            .await
            .context("registering where shares are shown")
    }

    /// `message` is gone (deleted, withdrawn): its shares end. An error is the database's: a
    /// share the gate does not end now is ended by the next [`Self::sweep`].
    pub async fn end(&self, message: &str) -> Result<()> {
        let ids = self.register.not_shown(message, None).await;
        self.end_now(ids.context("ending shares")?).await
    }

    /// `message` shows `version` now, an edit with it went out: the shares of what it showed
    /// before end. As [`Self::end`] otherwise.
    pub async fn replaced(&self, message: &str, version: &str) -> Result<()> {
        let ids = self.register.not_shown(message, Some(version)).await;
        self.end_now(ids.context("ending replaced shares")?).await
    }

    /// Somebody deleted `event` in `room`: if it is a message with shares, they end, in its
    /// copies in other rooms too. As [`Self::end`] otherwise.
    pub async fn deleted(&self, room: &RoomId, event: &EventId) -> Result<()> {
        match self.register.message_at(room, event).await? {
            Some(message) => self.end(&message).await,
            None => Ok(()),
        }
    }

    /// Try again to end what the gate did not end, and forget the shares that ran out. How many
    /// are still to end.
    pub async fn sweep(&self) -> Result<usize> {
        self.register.forget_old(unix_now() as i64).await?;
        self.end_now(self.register.to_end().await?).await?;
        Ok(self.register.to_end().await?.len())
    }

    /// [`Self::sweep`] now and every ten minutes, for the rest of the bot's life.
    pub fn keep_sweeping(&self) {
        let shares = self.clone();
        supervise::supervise_ticking("share links", 6 * SWEEP_EVERY, |alive| shares.sweeps(alive));
    }

    async fn sweeps(self, alive: supervise::Alive) {
        loop {
            match self.sweep().await {
                Ok(0) => {}
                Ok(left) => warn!(left, "Shares the gate did not end yet (tried again later)"),
                Err(error) => warn!("The sweep of the shares failed: {error:#}"),
            }
            // a gate that is away makes no bot unhealthy: that it runs is said, not how it went
            alive.tick();
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    }

    /// End `ids` at the gate and forget those it ended.
    async fn end_now(&self, ids: Vec<String>) -> Result<()> {
        let Some(sharing) = &self.sharing else {
            return Ok(());
        };
        let ended: Vec<String> = futures_util::stream::iter(ids)
            .map(|id| async move {
                match sharing.gate.end(&id).await {
                    Ok(()) => Some(id),
                    Err(error) => {
                        warn!("The share gate did not end a share (tried again later): {error:#}");
                        None
                    }
                }
            })
            .buffer_unordered(4)
            .filter_map(|id| async move { id })
            .collect()
            .await;
        self.register.forget(ended).await
    }
}

impl Sharing {
    /// Whether a message to `rooms` may carry share links: every one is named for it and closed
    /// right now. Asked of the server each time; no answer is a no.
    async fn may_carry(&self, rooms: &[Room]) -> bool {
        if rooms.is_empty() || !rooms.iter().all(|room| self.rooms.contains(room.room_id())) {
            return false;
        }
        let closed = join_all(rooms.iter().map(|room| async move {
            let closed = private::closed_room(&room.client(), room.room_id()).await;
            match &closed {
                Ok(()) => debug!(room_id = %room.room_id(), "May carry share links"),
                Err(open) => warn!(room_id = %room.room_id(),
                    "Named in [links.share] rooms, but {open}: no share links there"),
            }
            closed.is_ok()
        }));
        match tokio::time::timeout(ROOMS_WITHIN, closed).await {
            Ok(closed) => closed.into_iter().all(|closed| closed),
            Err(_) => {
                warn!(
                    "The homeserver did not say in time whether a room is closed: no share links"
                );
                false
            }
        }
    }
}
