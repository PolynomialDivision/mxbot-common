//! Invites, joining, and room classification.
//!
//! Who may open a direct chat with a bot: the admins ([`crate::admin::Admins`]), the members of
//! `[security] dm_rooms`, and, for a bot that reads the house directory, the accounts in
//! [`DmAccounts`]: every account the directory recognises as an active person's in the groups
//! whose rooms the bot manages while its read may be used (not a guest's, not a former
//! resident's), and each account such a person just asked to link (a link request) for a slot. Such
//! a chat is joined, then kept only while it is the bot and that account alone, encrypted
//! ([`crate::private::is_private_dm`]); what the bot answers there is its own business (plenum-bot:
//! `!link` only).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use matrix_sdk::{
    ruma::{
        events::room::member::StrippedRoomMemberEvent, OwnedRoomId, OwnedServerName, OwnedUserId,
        RoomId, RoomOrAliasId, UserId,
    },
    Client, Room, RoomState,
};
use tokio::time::sleep;
use tracing::{info, warn};

use crate::{
    config::{RoomAllowList, UserAllowList},
    private::Membership,
    retry::Backoff,
};

const JOIN_MAX_ATTEMPTS: u32 = 8;

/// Rooms allowed at runtime on top of `[security] allowed_rooms`: rooms an
/// admin authorized through a bot command, say. A shared handle: the bot
/// updates it, the invite handler reads it. Cheap to clone.
#[derive(Clone, Debug, Default)]
pub struct DynamicRooms(Arc<RwLock<HashSet<OwnedRoomId>>>);

impl DynamicRooms {
    pub fn new(rooms: impl IntoIterator<Item = OwnedRoomId>) -> Self {
        Self(Arc::new(RwLock::new(rooms.into_iter().collect())))
    }

    /// Replace the whole set.
    pub fn set(&self, rooms: impl IntoIterator<Item = OwnedRoomId>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = rooms.into_iter().collect();
    }

    pub fn insert(&self, room_id: OwnedRoomId) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(room_id);
    }

    pub fn remove(&self, room_id: &RoomId) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(room_id);
    }

    pub fn contains(&self, room_id: &RoomId) -> bool {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(room_id)
    }
}

/// Accounts that may open a private direct chat with the bot for a while, besides the admins
/// and `dm_rooms`: a shared handle (the bot's directory loop fills it, the invite handler reads
/// it), cheap to clone. Two parts, each expiring by itself:
/// * `known`: the accounts the directory recognises as active people's in the bot's groups
///   ([`known_accounts`]), until the read is too old ([`DmAccounts::follow`]); a later read
///   replaces them;
/// * `announced`: the account of each fresh link request, until a slot after it was made
///   ([`DmAccounts::announce`]); a later call replaces them.
///
/// A bot that will fill it calls [`DmAccounts::wait_for_first_read`] before its first sync:
/// until the first [`DmAccounts::set_known`], a direct-chat invite nobody else allows is left
/// pending instead of being rejected, and [`crate::Bot::process_pending_invites`] after that
/// read takes it up again. So a resident who wrote while the bot restarted is not turned away
/// because the directory had not been read yet.
#[derive(Clone, Debug, Default)]
pub struct DmAccounts(Arc<RwLock<DmAccountsInner>>);

#[derive(Debug, Default)]
struct DmAccountsInner {
    known: HashSet<OwnedUserId>,
    known_until: Option<SystemTime>,
    announced: HashMap<OwnedUserId, SystemTime>,
    /// Set by `wait_for_first_read`, cleared by the first `set_known`.
    waiting: bool,
}

/// What [`DmAccounts`] says about a direct chat from an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmVerdict {
    /// Known or announced now: join, and keep it if it is private.
    Allowed,
    /// Not known, but the directory has not been read yet: leave the invite pending.
    Wait,
    /// Not known.
    Unknown,
}

impl DmAccounts {
    /// The bot will fill it from the directory: hold direct-chat invites until the first read.
    pub fn wait_for_first_read(&self) {
        self.write().waiting = true;
    }

    /// Whether invites are held for the first read.
    pub fn is_waiting(&self) -> bool {
        self.read().waiting
    }

    /// The accounts of the directory's active people, valid until `until` (the read's time
    /// plus how long it may be used). Replaces the previous ones and ends the wait for the
    /// first read.
    pub fn set_known(&self, accounts: HashSet<OwnedUserId>, until: SystemTime) {
        let mut inner = self.write();
        if inner.known.len() != accounts.len() {
            info!(
                accounts = accounts.len(),
                "Direct chats: accounts the directory knows"
            );
        }
        inner.known = accounts;
        inner.known_until = Some(until);
        inner.waiting = false;
    }

    /// The accounts of fresh link requests, each valid until its own time. Replaces the
    /// previous ones.
    pub fn set_announced(&self, accounts: impl IntoIterator<Item = (OwnedUserId, SystemTime)>) {
        let mut announced: HashMap<OwnedUserId, SystemTime> = HashMap::new();
        for (account, until) in accounts {
            let entry = announced.entry(account).or_insert(until);
            *entry = (*entry).max(until);
        }
        self.write().announced = announced;
    }

    pub fn verdict(&self, account: &UserId) -> DmVerdict {
        self.verdict_at(account, SystemTime::now())
    }

    pub fn verdict_at(&self, account: &UserId, now: SystemTime) -> DmVerdict {
        let inner = self.read();
        let known =
            inner.known_until.is_some_and(|until| now <= until) && inner.known.contains(account);
        let announced = inner
            .announced
            .get(account)
            .is_some_and(|until| now < *until);
        if known || announced {
            DmVerdict::Allowed
        } else if inner.waiting {
            DmVerdict::Wait
        } else {
            DmVerdict::Unknown
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, DmAccountsInner> {
        self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, DmAccountsInner> {
        self.0.write().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(feature = "directory")]
impl DmAccounts {
    /// Follow a directory read: every account it recognises as an active person's in one of
    /// `groups` ([`known_accounts`]), for as long as the read may be used.
    pub fn follow(
        &self,
        snapshot: &crate::directory::Snapshot,
        cfg: &crate::directory::DirectoryConfig,
        groups: &std::collections::BTreeSet<String>,
    ) {
        self.set_known(
            known_accounts(&snapshot.people, groups),
            snapshot.read_at + cfg.stale_after(),
        );
    }

    /// The accounts of the fresh link requests among `requests` ([`announced_accounts`]).
    pub fn announce(
        &self,
        requests: &[crate::directory::LinkRequest],
        house_server: &str,
        now: SystemTime,
    ) {
        self.set_announced(announced_accounts(requests, house_server, now));
    }
}

/// Every account the directory recognises as the person's ([`People::accounts`]: the house
/// account and the links, an account two people claim counts for nobody) of each active person
/// in one of `groups`: the groups whose rooms the bot manages (plenum-bot: its plenums' groups
/// and the groups these require), so only the people the house rooms are for may write to the
/// bot, not a guest or a former resident whose user is still active. Nobody's of deactivated
/// people; an empty `groups`: nobody's.
///
/// [`People::accounts`]: crate::directory::People::accounts
#[cfg(feature = "directory")]
pub fn known_accounts(
    people: &crate::directory::People,
    groups: &std::collections::BTreeSet<String>,
) -> HashSet<OwnedUserId> {
    people
        .active()
        .filter(|p| p.groups.iter().any(|g| groups.contains(g)))
        .flat_map(|p| people.accounts(p))
        .map(UserId::to_owned)
        .collect()
}

/// The account of each fresh link request ([`crate::directory::LinkRequest::is_fresh`]) with
/// how long it counts. An account on the house's server is left out: it needs no link (its
/// person is known through the login, and [`known_accounts`] has it).
#[cfg(feature = "directory")]
pub fn announced_accounts(
    requests: &[crate::directory::LinkRequest],
    house_server: &str,
    now: SystemTime,
) -> Vec<(OwnedUserId, SystemTime)> {
    requests
        .iter()
        .filter(|r| r.is_fresh(now) && r.account.server_name().as_str() != house_server)
        .map(|r| (r.account.clone(), r.until()))
        .collect()
}

/// Who may pull the bot into which rooms.
#[derive(Clone, Debug)]
pub struct InvitePolicy {
    pub inviters: UserAllowList,
    pub rooms: RoomAllowList,
    /// Rooms allowed at runtime, in addition to `rooms`.
    pub dynamic_rooms: DynamicRooms,
    /// Admins may always invite the bot, and their direct chats bypass the
    /// room allow-list (their room IDs cannot be known in advance). The bot's
    /// shared list ([`crate::admin::Admins`]): the configured admins, and those
    /// of the directory's admin groups while their read is fresh.
    pub admins: crate::admin::Admins,
    /// Members of these rooms may open a direct chat with the bot
    /// (`[security] dm_rooms`).
    pub dm_rooms: Arc<Vec<OwnedRoomId>>,
    /// Accounts that may open a direct chat with the bot for a while (from the directory).
    pub dm_accounts: DmAccounts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteDecision {
    Accept,
    RejectInviter,
    RejectRoom,
}

impl InvitePolicy {
    pub fn decide(
        &self,
        inviter: Option<&UserId>,
        room_id: &RoomId,
        is_direct: bool,
    ) -> InviteDecision {
        let is_admin = inviter.is_some_and(|user| self.admins.contains(user));
        if is_admin && is_direct {
            return InviteDecision::Accept;
        }
        let inviter_ok = is_admin
            || match inviter {
                Some(user) => self.inviters.allows(user),
                None => self.inviters.is_all(),
            };
        if !inviter_ok {
            InviteDecision::RejectInviter
        } else if !self.rooms.allows(room_id) && !self.dynamic_rooms.contains(room_id) {
            InviteDecision::RejectRoom
        } else {
            InviteDecision::Accept
        }
    }
}

/// Returns true for Matrix join errors that will not resolve with a retry.
pub fn is_join_terminal(error: &matrix_sdk::Error) -> bool {
    join_failure(error) != JoinFailure::Transient
}

/// What a failed join means, from the server's status and error code (never its text, which
/// a gateway or another server may word as it likes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JoinFailure {
    /// 404: no server knows the room any more (an old invite to a room that is gone, "No
    /// known servers", "Not an active room on this server"); retrying only delays the start
    /// (and the heartbeat) by minutes.
    Gone,
    /// Refused: forbidden, the token rejected, no guest access.
    Refused,
    /// Anything else (no answer, 5xx, 429, another error): it may work later.
    Transient,
}

fn join_failure(error: &matrix_sdk::Error) -> JoinFailure {
    use matrix_sdk::ruma::api::error::ErrorCode;
    let Some(api_error) = error.as_client_api_error() else {
        return JoinFailure::Transient;
    };
    let refused = api_error.error_kind().is_some_and(|kind| {
        matches!(
            kind.errcode(),
            ErrorCode::Forbidden | ErrorCode::UnknownToken | ErrorCode::GuestAccessForbidden
        )
    });
    if refused {
        JoinFailure::Refused
    } else if api_error.status_code.as_u16() == 404 {
        JoinFailure::Gone
    } else {
        JoinFailure::Transient
    }
}

/// How a join ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    Joined,
    /// No server knows the room any more (an old invite to a room that is gone).
    Gone,
    /// Refused, or still failing after the retries.
    Failed,
}

/// Via servers for joining: the inviter's server always knows the room;
/// the room ID's own server covers non-federated rooms. Without them
/// matrix.org answers 404 "No known servers".
fn via_servers(room_id: &RoomId, inviter: Option<&UserId>) -> Vec<OwnedServerName> {
    let mut via: Vec<OwnedServerName> = inviter
        .map(|user| user.server_name().to_owned())
        .into_iter()
        .collect();
    if let Some(server) = room_id.server_name() {
        let server = server.to_owned();
        if !via.contains(&server) {
            via.push(server);
        }
    }
    via
}

/// Join a room, retrying transient failures with exponential backoff.
pub async fn join_with_retry(client: &Client, room_id: &RoomId, inviter: Option<&UserId>) -> bool {
    join_room(client, room_id, inviter).await == JoinOutcome::Joined
}

/// [`join_with_retry`], with how it ended.
pub async fn join_room(client: &Client, room_id: &RoomId, inviter: Option<&UserId>) -> JoinOutcome {
    let via = via_servers(room_id, inviter);
    let room_or_alias: &RoomOrAliasId = room_id.into();
    let mut backoff = Backoff::new(Duration::from_secs(2), Duration::from_secs(300));
    for attempt in 1..=JOIN_MAX_ATTEMPTS {
        match client.join_room_by_id_or_alias(room_or_alias, &via).await {
            Ok(_) => {
                info!(room_id = %room_id, "Joined room");
                return JoinOutcome::Joined;
            }
            Err(ref error) if join_failure(error) == JoinFailure::Gone => {
                warn!(room_id = %room_id, %error, "Join failed: no server knows the room any more");
                return JoinOutcome::Gone;
            }
            Err(ref error) if is_join_terminal(error) => {
                warn!(room_id = %room_id, %error, "Join failed with a non-retryable error");
                return JoinOutcome::Failed;
            }
            Err(error) if attempt == JOIN_MAX_ATTEMPTS => {
                warn!(room_id = %room_id, %error, "Join failed after {JOIN_MAX_ATTEMPTS} attempts");
            }
            Err(error) => {
                let delay = backoff.next_delay();
                warn!(
                    room_id = %room_id,
                    %error,
                    "Join attempt {attempt}/{JOIN_MAX_ATTEMPTS} failed; retry in {}s",
                    delay.as_secs()
                );
                sleep(delay).await;
            }
        }
    }
    JoinOutcome::Failed
}

/// Whether `user` is joined to one of `rooms` right now (asked of the server):
/// [`Membership::Unknown`] when the server could not say for one of them and they are in none
/// it could say for.
pub async fn member_of_any(client: &Client, rooms: &[OwnedRoomId], user: &UserId) -> Membership {
    let mut unknown = false;
    for room in rooms {
        match crate::private::membership_now(client, room, user).await {
            Membership::Joined => return Membership::Joined,
            Membership::Unknown => unknown = true,
            Membership::NotJoined => {}
        }
    }
    if unknown {
        Membership::Unknown
    } else {
        Membership::NotJoined
    }
}

/// Join a direct chat from `user`, then make sure it is really just the two of them,
/// encrypted; otherwise leave again. Only a definite "not private" makes the bot leave: when
/// the server cannot answer (5xx right after the join, say), it stays, and whoever serves the
/// chat asks again when it is used ([`crate::private::is_private_dm`]).
async fn accept_private_dm(client: &Client, room: &Room, user: &UserId) {
    use crate::private::Privacy;
    let room_id = room.room_id();
    if !join_with_retry(client, room_id, Some(user)).await {
        return;
    }
    match crate::private::private_dm_state(client, room_id, user).await {
        Privacy::Private => {}
        Privacy::NotPrivate(_) => {
            warn!(room_id = %room_id, inviter = %user, "Direct chat is not private; leaving");
            if let Err(error) = room.leave().await {
                warn!(room_id = %room_id, %error, "Failed to leave a non-private chat");
            }
        }
        Privacy::Unknown => {
            warn!(room_id = %room_id, inviter = %user,
                "Could not ask the server whether a direct chat is private; staying");
        }
    }
}

/// The steps for an invite, before anything is asked of the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvitePlan {
    /// The lists allow it ([`InvitePolicy::decide`]): join.
    Join,
    /// A direct chat from an account in [`DmAccounts`]: join, keep it only if private.
    PrivateDm,
    /// A direct chat the lists refuse: a private one if the inviter is in a `dm_rooms` room
    /// now (asked of the server), else `wait` (leave it pending) or reject. While the server
    /// cannot say, it stays pending and is asked about again later.
    AskDmRooms {
        wait: bool,
    },
    /// A direct chat held until the directory's first read.
    Wait,
    Reject(InviteDecision),
}

impl InvitePolicy {
    pub fn plan(
        &self,
        inviter: Option<&UserId>,
        room_id: &RoomId,
        is_direct: bool,
        now: SystemTime,
    ) -> InvitePlan {
        let decision = self.decide(inviter, room_id, is_direct);
        if decision == InviteDecision::Accept {
            return InvitePlan::Join;
        }
        let Some(user) = inviter.filter(|_| is_direct) else {
            return InvitePlan::Reject(decision);
        };
        let wait = match self.dm_accounts.verdict_at(user, now) {
            DmVerdict::Allowed => return InvitePlan::PrivateDm,
            DmVerdict::Wait => true,
            DmVerdict::Unknown => false,
        };
        match (self.dm_rooms.is_empty(), wait) {
            (false, wait) => InvitePlan::AskDmRooms { wait },
            (true, true) => InvitePlan::Wait,
            (true, false) => InvitePlan::Reject(decision),
        }
    }
}

/// How long an invite whose inviter the server could not say anything about waits before it
/// is looked at again: [`crate::private::ASK_AGAIN`] at first, doubled each time up to this.
const ASK_INVITER_AGAIN_UP_TO: Duration = Duration::from_secs(10 * 60);
/// How often such an invite is looked at again before it waits for the next start (or
/// [`crate::Bot::process_pending_invites`]): about three quarters of an hour in all.
const ASK_INVITER_AGAIN_TIMES: u32 = 8;

/// What became of an invite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handled {
    Done,
    /// Left pending: the server could not say whether the inviter is in a `dm_rooms` room.
    AskAgain,
}

/// An invite, joined, rejected or left pending as the policy says. While the server cannot say
/// whether a direct chat's inviter is in a `dm_rooms` room, the invite stays pending and is
/// looked at again later (never rejected for that), as long as it is still pending.
async fn handle_invite(
    client: Client,
    room: Room,
    policy: &InvitePolicy,
    inviter: Option<OwnedUserId>,
    is_direct: bool,
) {
    let mut backoff = Backoff::new(crate::private::ASK_AGAIN, ASK_INVITER_AGAIN_UP_TO);
    for _ in 0..ASK_INVITER_AGAIN_TIMES {
        if invite_once(&client, &room, policy, inviter.as_deref(), is_direct).await == Handled::Done
        {
            return;
        }
        sleep(backoff.next_delay()).await;
        if room.state() != RoomState::Invited {
            return;
        }
    }
    if invite_once(&client, &room, policy, inviter.as_deref(), is_direct).await == Handled::AskAgain
    {
        info!(room_id = %room.room_id(), inviter = ?inviter,
            "A direct chat left pending until the next start: the server could not say whether its inviter may open one");
    }
}

async fn invite_once(
    client: &Client,
    room: &Room,
    policy: &InvitePolicy,
    inviter: Option<&UserId>,
    is_direct: bool,
) -> Handled {
    let room_id = room.room_id().to_owned();
    let plan = policy.plan(inviter, &room_id, is_direct, SystemTime::now());
    let rejected = match (plan, inviter) {
        (InvitePlan::Join, _) => {
            info!(room_id = %room_id, inviter = ?inviter, is_direct, "Accepting invite");
            if join_room(client, &room_id, inviter).await == JoinOutcome::Gone {
                // otherwise it stays pending and is tried again at every start
                info!(room_id = %room_id, "Rejecting the invite: the room is gone");
                if let Err(error) = room.leave().await {
                    warn!(room_id = %room_id, %error, "Failed to reject invite");
                }
            }
            return Handled::Done;
        }
        (InvitePlan::PrivateDm, Some(user)) => {
            info!(room_id = %room_id, inviter = %user, "Accepting a direct chat from a known account");
            accept_private_dm(client, room, user).await;
            return Handled::Done;
        }
        (InvitePlan::AskDmRooms { wait }, Some(user)) => {
            match member_of_any(client, &policy.dm_rooms, user).await {
                Membership::Joined => {
                    info!(room_id = %room_id, inviter = %user, "Accepting a direct chat from a member");
                    accept_private_dm(client, room, user).await;
                    return Handled::Done;
                }
                Membership::Unknown => {
                    info!(room_id = %room_id, inviter = %user,
                        "A direct chat left pending: the server could not say whether its inviter is a member; asking again later");
                    return Handled::AskAgain;
                }
                Membership::NotJoined => {}
            }
            if wait {
                None
            } else {
                Some(policy.decide(Some(user), &room_id, is_direct))
            }
        }
        (InvitePlan::Wait, _) => None,
        (InvitePlan::Reject(decision), _) => Some(decision),
        // not planned without an inviter
        (InvitePlan::PrivateDm | InvitePlan::AskDmRooms { .. }, None) => {
            Some(InviteDecision::RejectInviter)
        }
    };
    let Some(decision) = rejected else {
        info!(room_id = %room_id, inviter = ?inviter,
            "A direct chat left pending until the directory's first read");
        return Handled::Done;
    };
    warn!(room_id = %room_id, inviter = ?inviter, ?decision, "Rejecting invite");
    if let Err(error) = room.leave().await {
        warn!(room_id = %room_id, %error, "Failed to reject invite");
    }
    Handled::Done
}

/// Auto-join invites allowed by `policy`; reject the rest.
pub fn install_invite_handler(client: &Client, policy: InvitePolicy) {
    let policy = Arc::new(policy);
    client.add_event_handler(
        move |event: StrippedRoomMemberEvent, room: Room, client: Client| {
            let policy = Arc::clone(&policy);
            async move {
                if client.user_id() != Some(event.state_key.as_ref()) {
                    return;
                }
                if room.state() != RoomState::Invited {
                    return;
                }
                let is_direct = event.content.is_direct.unwrap_or(false);
                tokio::spawn(async move {
                    handle_invite(client, room, &policy, Some(event.sender), is_direct).await;
                });
            }
        },
    );
}

/// Process invites that arrived while the bot was offline.
///
/// `StrippedRoomMemberEvent` only fires for invites received during this
/// session, not for ones already persisted in the store. Each invite is handled in a task
/// of its own, as the runtime handler does: a join that retries for minutes (a server
/// that is down) does not hold up the start, the sync loop or its heartbeat.
pub async fn join_pending_invites(client: &Client, policy: &InvitePolicy) {
    let invited = client.invited_rooms();
    if invited.is_empty() {
        return;
    }
    info!(count = invited.len(), "Processing pending invites");
    let policy = Arc::new(policy.clone());
    for room in invited {
        let (client, policy) = (client.clone(), Arc::clone(&policy));
        tokio::spawn(async move {
            let inviter = match room.invite_details().await {
                Ok(details) => Some(details.inviter_id),
                Err(error) => {
                    warn!(room_id = %room.room_id(), %error, "Could not determine inviter of pending invite");
                    None
                }
            };
            let is_direct = room.is_direct().await.unwrap_or(false);
            handle_invite(client, room, &policy, inviter, is_direct).await;
        });
    }
}

/// If `room` is a direct chat between the bot and exactly one of `admins`,
/// returns that admin.
///
/// Uses the bot's own `m.direct` account data (which only the bot can
/// write) and requires that nobody else is joined or invited.
pub fn admin_dm_partner(room: &Room, admins: &HashSet<OwnedUserId>) -> Option<OwnedUserId> {
    if room.state() != RoomState::Joined || room.active_members_count() > 2 {
        return None;
    }
    let targets = room.direct_targets();
    let mut targets = targets.iter();
    let (Some(target), None) = (targets.next(), targets.next()) else {
        return None;
    };
    let user_id = target.as_user_id()?;
    admins.contains(user_id).then(|| user_id.to_owned())
}

/// Joined rooms that should receive the bot's broadcast posts: those allowed
/// by `rooms`, never a direct chat (members' private chats included), and
/// admin direct chats only with `include_admin_dms`.
pub fn broadcast_rooms(
    client: &Client,
    rooms: &RoomAllowList,
    admins: &HashSet<OwnedUserId>,
    include_admin_dms: bool,
) -> Vec<Room> {
    client
        .joined_rooms()
        .into_iter()
        .filter(|room| rooms.allows(room.room_id()))
        .filter(|room| {
            let direct = room.direct_targets_length() == 1 && room.active_members_count() <= 2;
            !direct || (include_admin_dms && admin_dm_partner(room, admins).is_some())
        })
        .collect()
}

/// Parse a configured room ID with a helpful error.
pub fn parse_room_id(field: &str, value: &str) -> anyhow::Result<OwnedRoomId> {
    value
        .parse()
        .map_err(|error| anyhow::anyhow!("Invalid room ID in {field}: {value:?} ({error})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{room_id, user_id};

    fn policy(inviters: UserAllowList, rooms: RoomAllowList) -> InvitePolicy {
        InvitePolicy {
            inviters,
            rooms,
            dynamic_rooms: DynamicRooms::default(),
            admins: HashSet::from([user_id!("@admin:example.org").to_owned()]).into(),
            dm_rooms: Arc::default(),
            dm_accounts: DmAccounts::default(),
        }
    }

    #[test]
    fn rooms_allowed_at_runtime_join_the_static_list() {
        let p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        let admin = Some(user_id!("@admin:example.org"));
        let room = room_id!("!house:example.org");
        assert_eq!(p.decide(admin, room, false), InviteDecision::RejectRoom);
        p.dynamic_rooms.insert(room.to_owned());
        assert_eq!(p.decide(admin, room, false), InviteDecision::Accept);
        // Still only for allowed inviters.
        assert_eq!(
            p.decide(Some(user_id!("@eve:example.org")), room, false),
            InviteDecision::RejectInviter
        );
        p.dynamic_rooms.remove(room);
        assert_eq!(p.decide(admin, room, false), InviteDecision::RejectRoom);
    }

    #[test]
    fn admin_direct_chats_bypass_both_allow_lists() {
        let p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        let room = room_id!("!dm:example.org");
        assert_eq!(
            p.decide(Some(user_id!("@admin:example.org")), room, true),
            InviteDecision::Accept
        );
        assert_eq!(
            p.decide(Some(user_id!("@admin:example.org")), room, false),
            InviteDecision::RejectRoom
        );
        assert_eq!(
            p.decide(Some(user_id!("@eve:example.org")), room, true),
            InviteDecision::RejectInviter
        );
    }

    #[test]
    fn unknown_inviter_is_only_accepted_when_everyone_may_invite() {
        let room = room_id!("!room:example.org");
        assert_eq!(
            policy(UserAllowList::All, RoomAllowList::All).decide(None, room, false),
            InviteDecision::Accept
        );
        let only = UserAllowList::Only(HashSet::from([user_id!("@alice:example.org").to_owned()]));
        assert_eq!(
            policy(only, RoomAllowList::All).decide(None, room, false),
            InviteDecision::RejectInviter
        );
    }

    #[test]
    fn an_unset_list_allows_nobody() {
        let room = room_id!("!room:example.org");
        let p = policy(UserAllowList::Unset, RoomAllowList::Unset);
        assert_eq!(
            p.decide(Some(user_id!("@alice:example.org")), room, false),
            InviteDecision::RejectInviter
        );
        assert_eq!(p.decide(None, room, false), InviteDecision::RejectInviter);
        // Admins: their direct chats still work, rooms need the list.
        let admin = Some(user_id!("@admin:example.org"));
        assert_eq!(p.decide(admin, room, true), InviteDecision::Accept);
        assert_eq!(p.decide(admin, room, false), InviteDecision::RejectRoom);
    }

    #[test]
    fn admins_from_the_directory_groups_may_open_a_direct_chat_while_fresh() {
        use std::time::{Duration, SystemTime};
        let p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        let derived = Some(user_id!("@anna:example.org"));
        let dm = room_id!("!dm:example.org");
        assert_eq!(p.decide(derived, dm, true), InviteDecision::RejectInviter);
        // The bot's admin list (shared with its console) follows the directory.
        let console_list = p.admins.clone();
        console_list.set_from_groups(
            HashSet::from([user_id!("@anna:example.org").to_owned()]),
            SystemTime::now() + Duration::from_secs(3600),
        );
        assert_eq!(p.decide(derived, dm, true), InviteDecision::Accept);
        assert_eq!(p.decide(derived, dm, false), InviteDecision::RejectRoom);
        // A read too old: back to the configured admins only.
        console_list.set_from_groups(
            HashSet::from([user_id!("@anna:example.org").to_owned()]),
            SystemTime::now() - Duration::from_secs(1),
        );
        assert_eq!(p.decide(derived, dm, true), InviteDecision::RejectInviter);
        assert_eq!(
            p.decide(Some(user_id!("@admin:example.org")), dm, true),
            InviteDecision::Accept,
            "the configured admins stay"
        );
    }

    #[test]
    fn known_and_announced_accounts_may_open_a_direct_chat_until_they_expire() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let dm = DmAccounts::default();
        let anna = user_id!("@anna:matrix.org");
        let ben = user_id!("@ben:example.org");
        assert_eq!(dm.verdict_at(anna, at), DmVerdict::Unknown);
        dm.set_known(
            HashSet::from([anna.to_owned()]),
            at + Duration::from_secs(3600),
        );
        assert_eq!(dm.verdict_at(anna, at), DmVerdict::Allowed);
        assert_eq!(
            dm.verdict_at(anna, at + Duration::from_secs(3600)),
            DmVerdict::Allowed
        );
        // the read is too old: no longer
        assert_eq!(
            dm.verdict_at(anna, at + Duration::from_secs(3601)),
            DmVerdict::Unknown
        );
        // announced (a link request): for its own time, the known part apart
        dm.set_announced([
            (ben.to_owned(), at + Duration::from_secs(600)),
            (ben.to_owned(), at + Duration::from_secs(1800)),
        ]);
        assert_eq!(dm.verdict_at(ben, at), DmVerdict::Allowed);
        assert_eq!(
            dm.verdict_at(ben, at + Duration::from_secs(1799)),
            DmVerdict::Allowed,
            "the later of two times counts"
        );
        assert_eq!(
            dm.verdict_at(ben, at + Duration::from_secs(1800)),
            DmVerdict::Unknown
        );
        // a later call replaces them
        dm.set_announced([]);
        assert_eq!(dm.verdict_at(ben, at), DmVerdict::Unknown);
        dm.set_known(HashSet::new(), at + Duration::from_secs(3600));
        assert_eq!(dm.verdict_at(anna, at), DmVerdict::Unknown);
    }

    #[test]
    fn direct_chats_wait_for_the_first_read_of_the_directory() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let dm = DmAccounts::default();
        let anna = user_id!("@anna:matrix.org");
        assert!(!dm.is_waiting());
        dm.wait_for_first_read();
        // a clone (the invite handler's) sees the same
        let handler = dm.clone();
        assert_eq!(handler.verdict_at(anna, at), DmVerdict::Wait);
        // an announced account is in before the first read
        dm.set_announced([(anna.to_owned(), at + Duration::from_secs(60))]);
        assert_eq!(handler.verdict_at(anna, at), DmVerdict::Allowed);
        dm.set_announced([]);
        // the first read ends the wait: unknown is unknown from then on
        dm.set_known(HashSet::new(), at + Duration::from_secs(3600));
        assert!(!handler.is_waiting());
        assert_eq!(handler.verdict_at(anna, at), DmVerdict::Unknown);
    }

    #[test]
    fn the_policy_shares_the_direct_chat_accounts_and_its_own_decision_stays() {
        let p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        let anna = user_id!("@anna:matrix.org");
        let dm = room_id!("!dm:matrix.org");
        // `decide` covers the static lists only; the direct-chat accounts are asked after it
        assert_eq!(
            p.decide(Some(anna), dm, true),
            InviteDecision::RejectInviter
        );
        assert_eq!(p.dm_accounts.verdict(anna), DmVerdict::Unknown);
        let filled_by_the_bot = p.dm_accounts.clone();
        filled_by_the_bot.set_announced([(
            anna.to_owned(),
            SystemTime::now() + Duration::from_secs(1800),
        )]);
        assert_eq!(p.dm_accounts.verdict(anna), DmVerdict::Allowed);
        assert_eq!(
            p.dm_accounts.verdict(user_id!("@eve:matrix.org")),
            DmVerdict::Unknown
        );
        // a room (not direct) from the same account is still the lists' business
        assert_eq!(
            p.decide(Some(anna), dm, false),
            InviteDecision::RejectInviter
        );
    }

    #[test]
    fn the_plan_for_a_direct_chat_from_an_announced_account_and_from_an_unknown_one() {
        let now = SystemTime::now();
        let mut p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        let anna = Some(user_id!("@anna:matrix.org"));
        let eve = Some(user_id!("@eve:matrix.org"));
        let dm = room_id!("!dm:matrix.org");
        p.dm_accounts.set_announced([(
            user_id!("@anna:matrix.org").to_owned(),
            now + Duration::from_secs(1800),
        )]);
        assert_eq!(p.plan(anna, dm, true, now), InvitePlan::PrivateDm);
        assert_eq!(
            p.plan(eve, dm, true, now),
            InvitePlan::Reject(InviteDecision::RejectInviter)
        );
        // not a direct chat: the lists only
        assert_eq!(
            p.plan(anna, dm, false, now),
            InvitePlan::Reject(InviteDecision::RejectInviter)
        );
        // expired
        assert_eq!(
            p.plan(anna, dm, true, now + Duration::from_secs(1800)),
            InvitePlan::Reject(InviteDecision::RejectInviter)
        );
        // admins as before
        assert_eq!(
            p.plan(Some(user_id!("@admin:example.org")), dm, true, now),
            InvitePlan::Join
        );
        // with dm_rooms: the server is asked about the unknown one, not about the announced one
        p.dm_rooms = Arc::new(vec![room_id!("!house:example.org").to_owned()]);
        assert_eq!(p.plan(anna, dm, true, now), InvitePlan::PrivateDm);
        assert_eq!(
            p.plan(eve, dm, true, now),
            InvitePlan::AskDmRooms { wait: false }
        );
        // before the directory's first read: held, not rejected
        p.dm_accounts.wait_for_first_read();
        assert_eq!(
            p.plan(eve, dm, true, now),
            InvitePlan::AskDmRooms { wait: true }
        );
        p.dm_rooms = Arc::default();
        assert_eq!(p.plan(eve, dm, true, now), InvitePlan::Wait);
        assert_eq!(
            p.plan(eve, dm, false, now),
            InvitePlan::Reject(InviteDecision::RejectInviter),
            "a room is never held"
        );
        assert_eq!(
            p.plan(None, dm, true, now),
            InvitePlan::Reject(InviteDecision::RejectInviter)
        );
    }

    #[cfg(feature = "directory")]
    #[test]
    fn known_accounts_are_active_peoples_of_the_groups_without_conflicts() {
        use crate::directory::{Choice, Link, People, Person};
        let person = |id: &str, active: bool, links: &[&str], groups: &[&str]| {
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
                groups: groups.iter().map(|g| (*g).to_owned()).collect(),
                house: Some(house),
                links,
                choice: Choice::None,
                stay_until: None,
            }
        };
        let people = People::new(vec![
            person(
                "anna",
                true,
                &["@anna:matrix.org", "@shared:matrix.org"],
                &["residents"],
            ),
            person("ben", true, &["@shared:matrix.org"], &["kitchen-floor-1"]),
            person("gone", false, &["@gone:matrix.org"], &[]),
            // active, but the house rooms are not for them
            person("guest", true, &["@guest:matrix.org"], &["guests"]),
            person("former", true, &[], &["former-residents"]),
        ]);
        let managed = ["residents".to_owned(), "kitchen-floor-1".to_owned()].into();
        let mut known: Vec<String> = known_accounts(&people, &managed)
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        known.sort();
        assert_eq!(
            known,
            ["@anna:house.org", "@anna:matrix.org", "@ben:house.org"]
        );
        assert!(known_accounts(&people, &Default::default()).is_empty());
        // the shared set follows the same rule
        let dm = DmAccounts::default();
        let snapshot = crate::directory::Snapshot {
            people,
            groups: managed.clone(),
            read_at: SystemTime::now(),
        };
        let cfg: crate::directory::DirectoryConfig = toml::from_str(
            "provider = \"authentik\"\napi_url = \"https://login.example.org/api/v3\"",
        )
        .unwrap();
        dm.follow(&snapshot, &cfg, &managed);
        assert_eq!(dm.verdict(user_id!("@ben:house.org")), DmVerdict::Allowed);
        assert_eq!(
            dm.verdict(user_id!("@guest:matrix.org")),
            DmVerdict::Unknown
        );
        assert_eq!(
            dm.verdict(user_id!("@former:house.org")),
            DmVerdict::Unknown
        );
    }

    #[cfg(feature = "directory")]
    #[test]
    fn announced_accounts_are_fresh_requests_off_the_house_server() {
        use crate::directory::LinkRequest;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let request = |account: &str, ago: i64| LinkRequest {
            person: account.into(),
            username: "x".into(),
            account: OwnedUserId::try_from(account).unwrap(),
            at: chrono::DateTime::from_timestamp(1_800_000_000 - ago, 0).unwrap(),
            linked: Vec::new(),
        };
        let requests = [
            request("@anna:matrix.org", 60),
            request("@old:matrix.org", 1800),
            request("@ahead:matrix.org", -301),
            request("@house:house.org", 0),
        ];
        let announced = announced_accounts(&requests, "house.org", now);
        assert_eq!(
            announced,
            [(
                user_id!("@anna:matrix.org").to_owned(),
                now + Duration::from_secs(1740)
            )]
        );
        let dm = DmAccounts::default();
        dm.announce(&requests, "house.org", now);
        assert_eq!(
            dm.verdict_at(user_id!("@anna:matrix.org"), now),
            DmVerdict::Allowed
        );
        assert_eq!(
            dm.verdict_at(user_id!("@old:matrix.org"), now),
            DmVerdict::Unknown
        );
    }

    #[test]
    fn via_servers_are_deduplicated() {
        let via = via_servers(room_id!("!r:example.org"), Some(user_id!("@a:example.org")));
        assert_eq!(via.len(), 1);
        let via = via_servers(room_id!("!r:other.org"), Some(user_id!("@a:example.org")));
        assert_eq!(via.len(), 2);
    }

    // ── End to end, against a mock homeserver ────────────────────────────────

    use std::time::Instant;

    use matrix_sdk::ruma::{events::AnyStrippedStateEvent, serde::Raw, OwnedRoomId};
    use serde_json::{json, Value};

    use crate::testing::{
        sdk_test::InvitedRoomBuilder,
        wiremock::{
            matchers::{method, path_regex},
            Mock, ResponseTemplate,
        },
        MatrixMockServer,
    };

    const ROOM: &str = "!room:example.org";
    const ALICE: &str = "@alice:example.org";

    fn stripped_invite(bot: &UserId, from: &str, direct: bool) -> Raw<AnyStrippedStateEvent> {
        Raw::new(&json!({
            "type": "m.room.member",
            "state_key": bot,
            "sender": from,
            "content": {"membership": "invite", "is_direct": direct},
        }))
        .unwrap()
        .cast_unchecked()
    }

    /// A bot client with the invite handler installed, and the server that answers joins.
    async fn invited_bot(policy: InvitePolicy) -> (MatrixMockServer, Client) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        Mock::given(method("POST"))
            .and(path_regex(r"^/_matrix/client/v3/join/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"room_id": ROOM})))
            .mount(server.server())
            .await;
        server
            .mock_room_leave()
            .ok(room_id!("!room:example.org"))
            .mount()
            .await;
        install_invite_handler(&client, policy);
        (server, client)
    }

    async fn invite(server: &MatrixMockServer, client: &Client, from: &str, direct: bool) {
        let bot = client.user_id().unwrap().to_owned();
        server
            .mock_sync()
            .ok_and_run(client, |builder| {
                builder.add_invited_room(
                    InvitedRoomBuilder::new(room_id!("!room:example.org"))
                        .add_state_event(stripped_invite(&bot, from, direct)),
                );
            })
            .await;
    }

    /// The requests of `verb` whose path contains `part`.
    async fn requests(server: &MatrixMockServer, verb: &str, part: &str) -> usize {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method.as_str() == verb && r.url.path().contains(part))
            .count()
    }

    /// Wait until `part` was asked `n` times (the handler runs in a task of its own).
    async fn wait_for(server: &MatrixMockServer, verb: &str, part: &str, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while requests(server, verb, part).await < n {
            assert!(Instant::now() < deadline, "no {verb} {part}");
            sleep(Duration::from_millis(20)).await;
        }
    }

    fn only_alice_into_the_room() -> InvitePolicy {
        policy(
            UserAllowList::Only(HashSet::from([user_id!("@alice:example.org").to_owned()])),
            RoomAllowList::Only(HashSet::from([OwnedRoomId::try_from(ROOM).unwrap()])),
        )
    }

    #[tokio::test]
    async fn an_allowed_invite_is_joined() {
        let (server, client) = invited_bot(only_alice_into_the_room()).await;
        invite(&server, &client, ALICE, false).await;
        wait_for(&server, "POST", "/join/", 1).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(requests(&server, "POST", "/leave").await, 0);
    }

    #[tokio::test]
    async fn an_invite_from_someone_else_is_rejected() {
        let (server, client) = invited_bot(only_alice_into_the_room()).await;
        invite(&server, &client, "@mallory:example.org", false).await;
        wait_for(&server, "POST", "/leave", 1).await;
        assert_eq!(requests(&server, "POST", "/join/").await, 0);
    }

    // ── A direct chat from a member of `dm_rooms` ────────────────────────────

    const HOUSE: &str = "!house:example.org";

    /// The server's answer to "is Alice in the house now", switched by the test: `None` the
    /// server cannot answer (503), else joined or not.
    #[derive(Clone, Default)]
    struct InTheHouse(Arc<std::sync::Mutex<Option<bool>>>);

    impl InTheHouse {
        fn set(&self, answer: Option<bool>) {
            *self.0.lock().unwrap() = answer;
        }
    }

    impl crate::testing::wiremock::Respond for InTheHouse {
        fn respond(&self, _: &crate::testing::wiremock::Request) -> ResponseTemplate {
            match *self.0.lock().unwrap() {
                None => answer(503, "M_UNKNOWN", "Service unavailable"),
                Some(true) => {
                    ResponseTemplate::new(200).set_body_json(json!({"membership": "join"}))
                }
                Some(false) => {
                    ResponseTemplate::new(200).set_body_json(json!({"membership": "leave"}))
                }
            }
        }
    }

    /// The bot, whose house (`dm_rooms`) lets its members open direct chats, invited to one by
    /// Alice while the server answers as `house` says. Its `/state` says the chat is private.
    async fn direct_chat_from_a_member(house: &InTheHouse) -> (MatrixMockServer, Client) {
        let mut p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        p.dm_rooms = Arc::new(vec![OwnedRoomId::try_from(HOUSE).unwrap()]);
        let (server, client) = invited_bot(p).await;
        Mock::given(method("GET"))
            .and(path_regex(
                r"/rooms/!house:example\.org/state/m\.room\.member/",
            ))
            .respond_with(house.clone())
            .mount(server.server())
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/!room:example\.org/state$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                state_event(
                    "m.room.member",
                    "@example:localhost",
                    json!({"membership": "join"})
                ),
                state_event("m.room.member", ALICE, json!({"membership": "join"})),
                state_event(
                    "m.room.encryption",
                    "",
                    json!({"algorithm": "m.megolm.v1.aes-sha2"})
                ),
            ])))
            .mount(server.server())
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/.*/members$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": []})))
            .mount(server.server())
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(r"/account_data/m\.direct$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(server.server())
            .await;
        invite(&server, &client, ALICE, true).await;
        (server, client)
    }

    /// Let `secs` pass for the bot's timers.
    async fn pass(secs: u64) {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(secs)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::resume();
    }

    #[tokio::test]
    async fn a_direct_chat_from_a_member_is_joined_and_one_from_someone_else_rejected() {
        let house = InTheHouse::default();
        house.set(Some(true));
        let (server, _client) = direct_chat_from_a_member(&house).await;
        wait_for(&server, "POST", "/join/", 1).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(requests(&server, "POST", "/leave").await, 0);

        house.set(Some(false));
        let (server, _client) = direct_chat_from_a_member(&house).await;
        wait_for(&server, "POST", "/leave", 1).await;
        assert_eq!(requests(&server, "POST", "/join/").await, 0);
    }

    /// The server cannot say whether the inviter is in the house: the invite stays open (before:
    /// rejected) and is asked about again later.
    #[tokio::test]
    async fn a_direct_chat_whose_inviter_the_server_cannot_say_anything_about_is_asked_about_again()
    {
        let house = InTheHouse::default();
        let (server, client) = direct_chat_from_a_member(&house).await;
        wait_for(&server, "GET", "/state/m.room.member/", 1).await;
        sleep(Duration::from_millis(200)).await;
        assert_eq!(requests(&server, "POST", "/leave").await, 0, "not rejected");
        assert_eq!(requests(&server, "POST", "/join/").await, 0);
        assert_eq!(
            client
                .get_room(room_id!("!room:example.org"))
                .unwrap()
                .state(),
            RoomState::Invited
        );

        house.set(Some(true));
        pass(31).await;
        wait_for(&server, "POST", "/join/", 1).await;
        sleep(Duration::from_millis(100)).await;
        assert_eq!(requests(&server, "POST", "/leave").await, 0);
    }

    // ── How a join ends, by the server's answer ──────────────────────────────

    /// Join with a client that does not retry by itself, against `answers` in order (the last
    /// one for good): the outcome and the join requests made.
    async fn join_answered(answers: Vec<ResponseTemplate>) -> (JoinOutcome, usize) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let last = answers.len() - 1;
        for (i, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("POST"))
                .and(path_regex(r"^/_matrix/client/v3/join/"))
                .respond_with(answer);
            let mock = if i < last {
                mock.up_to_n_times(1)
            } else {
                mock
            };
            mock.mount(server.server()).await;
        }
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            join_room(&client, room_id!("!room:example.org"), None),
        )
        .await
        .expect("no long retries");
        (outcome, requests(&server, "POST", "/join/").await)
    }

    fn answer(status: u16, errcode: &str, message: &str) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(json!({"errcode": errcode, "error": message}))
    }

    fn joined() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"room_id": ROOM}))
    }

    #[tokio::test]
    async fn a_room_no_server_knows_ends_the_join_whatever_the_server_says() {
        for gone in [
            // as matrix.org answered an old invite on 2026-11-26, through the bot's server
            answer(404, "M_NOT_FOUND", "Not an active room on this server"),
            answer(404, "M_UNKNOWN", "No known servers"),
            answer(404, "M_NOT_FOUND", "Room not found"),
        ] {
            assert_eq!(join_answered(vec![gone]).await, (JoinOutcome::Gone, 1));
        }
    }

    #[tokio::test]
    async fn a_refused_join_is_not_retried() {
        for refused in [
            answer(403, "M_FORBIDDEN", "You are not invited to this room"),
            answer(401, "M_UNKNOWN_TOKEN", "Unknown access token"),
            answer(403, "M_GUEST_ACCESS_FORBIDDEN", "Guests may not join"),
        ] {
            assert_eq!(join_answered(vec![refused]).await, (JoinOutcome::Failed, 1));
        }
    }

    #[tokio::test]
    async fn a_join_the_server_may_get_over_is_retried_whatever_its_text_says() {
        // an overloaded gateway whose text names what a terminal answer would
        let busy = answer(
            502,
            "M_UNKNOWN",
            "No known servers answered in time (M_FORBIDDEN)",
        );
        assert_eq!(
            join_answered(vec![busy, joined()]).await,
            (JoinOutcome::Joined, 2)
        );
    }

    // ── A direct chat that turns out not to be private ───────────────────────

    /// The bot, invited to a direct chat by an account it knows, and the server's answer to
    /// the room's `/state` after the join.
    async fn direct_chat_with_state(state: ResponseTemplate) -> MatrixMockServer {
        let p = policy(
            UserAllowList::Only(HashSet::new()),
            RoomAllowList::Only(HashSet::new()),
        );
        p.dm_accounts.set_known(
            HashSet::from([user_id!("@alice:example.org").to_owned()]),
            SystemTime::now() + Duration::from_secs(3600),
        );
        let (server, client) = invited_bot(p).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/.*/state$"))
            .respond_with(state)
            .mount(server.server())
            .await;
        // what the SDK does after joining a direct chat: its members, `m.direct`
        Mock::given(method("GET"))
            .and(path_regex(r"/rooms/.*/members$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"chunk": []})))
            .mount(server.server())
            .await;
        Mock::given(method("PUT"))
            .and(path_regex(r"/account_data/m\.direct$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(server.server())
            .await;
        invite(&server, &client, ALICE, true).await;
        wait_for(&server, "GET", "/state", 1).await;
        sleep(Duration::from_millis(200)).await;
        server
    }

    fn state_event(kind: &str, key: &str, content: Value) -> Value {
        json!({"type": kind, "state_key": key, "sender": ALICE, "event_id": format!("${kind}{key}"),
               "origin_server_ts": 1, "content": content})
    }

    #[tokio::test]
    async fn a_direct_chat_stays_when_the_server_cannot_say_whether_it_is_private() {
        let server = direct_chat_with_state(ResponseTemplate::new(500)).await;
        assert_eq!(requests(&server, "POST", "/join/").await, 1);
        assert_eq!(
            requests(&server, "POST", "/leave").await,
            0,
            "a 5xx is no answer"
        );
    }

    #[tokio::test]
    async fn a_direct_chat_with_someone_else_in_it_is_left() {
        let bot = "@example:localhost";
        let state = json!([
            state_event("m.room.member", bot, json!({"membership": "join"})),
            state_event("m.room.member", ALICE, json!({"membership": "join"})),
            state_event(
                "m.room.member",
                "@mallory:example.org",
                json!({"membership": "join"})
            ),
            state_event(
                "m.room.encryption",
                "",
                json!({"algorithm": "m.megolm.v1.aes-sha2"})
            ),
        ]);
        let server = direct_chat_with_state(ResponseTemplate::new(200).set_body_json(state)).await;
        wait_for(&server, "POST", "/leave", 1).await;
    }
}
