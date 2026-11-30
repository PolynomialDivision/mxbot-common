//! Private 1:1 rooms between the bot and one user, and membership checks
//! that ask the homeserver instead of trusting the local store.
//!
//! Authorization never relies on names or on `m.direct` hints (anyone can
//! mark any room as direct). Everything here fails closed: an error, an
//! extra member, a pending invite or a missing encryption event all mean
//! "not private" / "not a member".

use std::time::Duration;

use anyhow::{Context, Result};
use matrix_sdk::{
    ruma::{
        api::client::{
            discovery::get_capabilities::v3::{RoomVersionStability, RoomVersionsCapability},
            room::create_room::{self, RoomPowerLevelsContentOverride},
            state::{get_state_event_for_key, get_state_events},
        },
        assign,
        events::{room::encryption::RoomEncryptionEventContent, InitialStateEvent, StateEventType},
        int,
        serde::Raw,
        RoomId, RoomVersionId, UserId,
    },
    Client, Room,
};
use serde_json::Value;

/// Room versions the fleet has tested for new private chats, best first.
pub const PREFERRED_ROOM_VERSIONS: [RoomVersionId; 3] =
    [RoomVersionId::V12, RoomVersionId::V11, RoomVersionId::V10];

/// The room version for a new room: the first of `preferred` the server
/// supports as *stable*, else `None` (= the server's default). Room
/// version IDs are opaque strings, so "newest" is never computed: the
/// caller lists the versions it has intentionally tested, best first.
pub fn choose_room_version(
    capability: &RoomVersionsCapability,
    preferred: &[RoomVersionId],
) -> Option<RoomVersionId> {
    preferred
        .iter()
        .find(|version| {
            matches!(
                capability.available.get(*version),
                Some(RoomVersionStability::Stable)
            )
        })
        .cloned()
}

/// The request [`create_private_dm`] sends: an encrypted direct chat
/// inviting only `user`, where only the bot may change state, invite,
/// kick or ban. The bot stays the room's creator (with the highest power
/// level in every room version); `user` keeps the default level 0, which
/// still allows sending messages and reactions and redacting their own.
pub fn private_dm_request(
    user: &UserId,
    version: Option<RoomVersionId>,
) -> create_room::v3::Request {
    let initial_state = vec![InitialStateEvent::with_empty_state_key(
        RoomEncryptionEventContent::with_recommended_defaults(),
    )
    .to_raw_any()];
    // No `users` map: it would replace the server's (which seats the
    // creator at 100 in room versions before 12, and must not list the
    // creator from 12 on).
    let power_levels = assign!(RoomPowerLevelsContentOverride::default(), {
        users_default: Some(int!(0)),
        events_default: Some(int!(0)),
        state_default: Some(int!(100)),
        invite: Some(int!(100)),
        kick: Some(int!(100)),
        ban: Some(int!(100)),
        redact: Some(int!(100)),
    });
    assign!(create_room::v3::Request::new(), {
        invite: vec![user.to_owned()],
        is_direct: true,
        preset: Some(create_room::v3::RoomPreset::PrivateChat),
        initial_state,
        room_version: version,
        power_level_content_override: Raw::new(&power_levels).ok(),
    })
}

/// Create an encrypted private chat with `user` (see [`private_dm_request`])
/// in the first of `preferred` room versions the server supports as stable,
/// else in its default version.
pub async fn create_private_dm(
    client: &Client,
    user: &UserId,
    preferred: &[RoomVersionId],
) -> Result<Room> {
    let version = match client.homeserver_capabilities().room_versions().await {
        Ok(capability) => choose_room_version(&capability, preferred),
        Err(error) => {
            tracing::warn!(%error, "Could not read the server's room versions; using its default");
            None
        }
    };
    tracing::info!(version = ?version.as_ref().map(|v| v.as_str()), "Creating a private chat");
    create_room_rate_limited(
        client,
        || private_dm_request(user, version.clone()),
        RATE_LIMIT_WAIT,
    )
    .await
    .context("Creating a private chat")
}

/// The first wait after a rate limit that names none; doubled for each further one.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(2);
/// The longest wait for a rate limit, whatever the server says.
const RATE_LIMIT_MAX: Duration = Duration::from_secs(30);
const CREATE_ATTEMPTS: u32 = 4;

/// Create a room, again after a rate limit (`M_LIMIT_EXCEEDED`: the server created nothing)
/// and only then. Any other failure may have left a room behind on the server (a timeout, a
/// 5xx after the room was made), so a second request could make a second room.
async fn create_room_rate_limited(
    client: &Client,
    request: impl Fn() -> create_room::v3::Request,
    first_wait: Duration,
) -> matrix_sdk::Result<Room> {
    use matrix_sdk::ruma::api::error::{ErrorKind, RetryAfter};
    let mut backoff = crate::retry::Backoff::new(first_wait, RATE_LIMIT_MAX);
    let mut attempt = 1;
    loop {
        let error = match client.create_room(request()).await {
            Ok(room) => return Ok(room),
            Err(error) => error,
        };
        let Some(ErrorKind::LimitExceeded(limit)) = error.client_api_error_kind() else {
            return Err(error);
        };
        if attempt >= CREATE_ATTEMPTS {
            return Err(error);
        }
        let wait = match &limit.retry_after {
            Some(RetryAfter::Delay(delay)) => *delay,
            Some(RetryAfter::DateTime(at)) => at
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default(),
            None => backoff.next_delay(),
        }
        .min(RATE_LIMIT_MAX);
        tracing::warn!(
            attempt,
            "Creating a room was rate limited; again in {wait:?}"
        );
        tokio::time::sleep(wait).await;
        attempt += 1;
    }
}

/// Whether the room state `events` (as served by `/state`) describe a private chat of exactly
/// `bot` and `user` ([`judge_state`]).
pub fn is_private_state(events: &[Value], bot: &str, user: &str) -> bool {
    judge_state(events, bot, user).is_ok()
}

/// Why a chat is not private ([`judge_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Someone besides the bot and the user is joined, invited or knocking, or the bot itself
    /// is not joined.
    Others,
    /// The user is not joined (only invited, gone, never there).
    NotJoined,
    /// Someone could come in without the bot's invitation: the join rule is not `invite`.
    JoinRule,
    /// Not end-to-end encrypted.
    Unencrypted,
    /// The server would not show the room's state.
    Refused,
}

/// The one definition of a private chat, for the room state `events` (as served by
/// `/state`): `bot` and `user` are both joined, nobody else is joined, invited or knocking,
/// the join rule is `invite` (no `m.room.join_rules` event means `invite`, as in the
/// server's auth rules), and the room is encrypted with Megolm. The first thing that is
/// not so, in this order.
pub fn judge_state(events: &[Value], bot: &str, user: &str) -> Result<(), Why> {
    let active: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "m.room.member")
        .filter(|e| {
            matches!(
                e["content"]["membership"].as_str(),
                Some("join" | "invite" | "knock")
            )
        })
        .collect();
    let joined = |id: &str| {
        active
            .iter()
            .any(|e| e["state_key"] == *id && e["content"]["membership"] == "join")
    };
    if bot == user
        || active
            .iter()
            .any(|e| e["state_key"] != *bot && e["state_key"] != *user)
        || !joined(bot)
    {
        return Err(Why::Others);
    }
    if !joined(user) {
        return Err(Why::NotJoined);
    }
    let rule = events
        .iter()
        .find(|e| e["type"] == "m.room.join_rules" && e["state_key"] == "")
        .map(|e| e["content"]["join_rule"].as_str());
    if !matches!(rule, None | Some(Some("invite"))) {
        return Err(Why::JoinRule);
    }
    if !events
        .iter()
        .any(|e| e["type"] == "m.room.encryption" && e["content"]["algorithm"] == MEGOLM)
    {
        return Err(Why::Unencrypted);
    }
    Ok(())
}

const MEGOLM: &str = "m.megolm.v1.aes-sha2";

/// What the server says about a chat that should be private ([`private_dm_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Privacy {
    /// Private ([`judge_state`]).
    Private,
    /// The server answered, and it is not (or refused to show its state).
    NotPrivate(Why),
    /// No answer it could not get over (none at all, 429, a 5xx of an overload): ask again later.
    Unknown,
}

impl Privacy {
    pub fn is_private(self) -> bool {
        self == Privacy::Private
    }
}

/// [`judge_state`] for `room_id`, from the server's current state, telling "not private"
/// apart from "the server did not answer".
pub async fn private_dm_state(client: &Client, room_id: &RoomId, user: &UserId) -> Privacy {
    let Some(bot) = client.user_id() else {
        return Privacy::Unknown;
    };
    let response = match client
        .send(get_state_events::v3::Request::new(room_id.to_owned()))
        .await
    {
        Ok(response) => response,
        Err(error) if no_answer(&error) => return Privacy::Unknown,
        Err(_) => return Privacy::NotPrivate(Why::Refused),
    };
    let events: Vec<Value> = response
        .room_state
        .iter()
        .filter_map(|e| e.deserialize_as::<Value>().ok())
        .collect();
    match judge_state(&events, bot.as_str(), user.as_str()) {
        Ok(()) => Privacy::Private,
        Err(why) => Privacy::NotPrivate(why),
    }
}

/// No answer a client can act on: a network error, or a status the server may get over
/// ([`crate::send::classify_error`]).
fn no_answer(error: &matrix_sdk::HttpError) -> bool {
    match error.as_client_api_error() {
        None => true,
        Some(api_error) => crate::send::is_transient_status(api_error.status_code.as_u16()),
    }
}

/// [`is_private_state`] for `room_id`, from the server's current state.
/// `false` on any error (fail closed: for deciding what to answer there).
pub async fn is_private_dm(client: &Client, room_id: &RoomId, user: &UserId) -> bool {
    private_dm_state(client, room_id, user).await == Privacy::Private
}

/// Whether `chat_room` may be used as `user`'s private chat with the bot
/// right now: `user` is joined to `trusted_room` (the bot's main room)
/// and `chat_room` is still exactly the bot and `user`, joined and
/// encrypted ([`is_private_dm`]). Both asked of the server; any error
/// means no.
pub async fn is_private_chat_of_member(
    client: &Client,
    chat_room: &RoomId,
    trusted_room: &RoomId,
    user: &UserId,
) -> bool {
    chat_room != trusted_room
        && matches!(is_joined_now(client, trusted_room, user).await, Ok(true))
        && is_private_dm(client, chat_room, user).await
}

/// Whether `user` is joined to `room_id` right now, asked of the server
/// (the bot must be in the room to see it). `Ok(false)` when they have no
/// membership there at all; an error for anything the server wouldn't
/// answer: callers treat that as "no".
pub async fn is_joined_now(client: &Client, room_id: &RoomId, user: &UserId) -> Result<bool> {
    let request = get_state_event_for_key::v3::Request::new(
        room_id.to_owned(),
        StateEventType::RoomMember,
        user.as_str().to_owned(),
    );
    match client.send(request).await {
        Ok(response) => {
            let content: Value = serde_json::from_str(response.event_or_content.get())
                .context("Reading a membership event")?;
            Ok(content["membership"] == "join")
        }
        Err(error)
            if error
                .as_client_api_error()
                .is_some_and(|e| e.status_code.as_u16() == 404) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("Asking the server for a membership"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::user_id;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn member(id: &str, membership: &str) -> Value {
        json!({"type":"m.room.member", "state_key":id, "content":{"membership":membership}})
    }

    #[test]
    fn only_two_joined_members_and_encryption_are_private() {
        let mut events = vec![
            member("@bot:x", "join"),
            member("@a:x", "join"),
            json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}),
        ];
        assert!(is_private_state(&events, "@bot:x", "@a:x"));
        assert!(!is_private_state(&events, "@bot:x", "@other:x"));
        assert!(!is_private_state(&events, "@bot:x", "@bot:x"));
        for membership in ["invite", "join", "knock"] {
            events.push(member("@third:x", membership));
            assert!(!is_private_state(&events, "@bot:x", "@a:x"));
            events.pop();
        }
        // Someone who left doesn't count.
        events.push(member("@third:x", "leave"));
        assert!(is_private_state(&events, "@bot:x", "@a:x"));
        events.pop();
        // The user only invited, not joined yet.
        events[1] = member("@a:x", "invite");
        assert!(!is_private_state(&events, "@bot:x", "@a:x"));
        events[1] = member("@a:x", "join");
        // No encryption.
        events.pop();
        assert!(!is_private_state(&events, "@bot:x", "@a:x"));
    }

    fn join_rule(rule: &str) -> Value {
        json!({"type":"m.room.join_rules", "state_key":"", "content":{"join_rule":rule}})
    }

    #[test]
    fn a_chat_anyone_may_come_into_without_an_invite_is_not_private() {
        let events = |rule: Option<&str>| {
            let mut events = vec![
                member("@bot:x", "join"),
                member("@a:x", "join"),
                json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}),
            ];
            events.extend(rule.map(join_rule));
            events
        };
        // no join rule is `invite` (the server's auth rules say so)
        assert!(is_private_state(&events(None), "@bot:x", "@a:x"));
        assert!(is_private_state(&events(Some("invite")), "@bot:x", "@a:x"));
        for rule in ["public", "knock", "restricted", "knock_restricted", "private", "x"] {
            assert!(
                !is_private_state(&events(Some(rule)), "@bot:x", "@a:x"),
                "{rule}"
            );
        }
    }

    #[test]
    fn why_a_chat_is_not_private() {
        let enc = json!({"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}});
        let two = vec![member("@bot:x", "join"), member("@a:x", "join")];
        assert_eq!(judge_state(&two, "@bot:x", "@a:x"), Err(Why::Unencrypted));
        let mut chat = two.clone();
        chat.push(enc.clone());
        assert_eq!(judge_state(&chat, "@bot:x", "@a:x"), Ok(()));
        chat.push(join_rule("public"));
        assert_eq!(judge_state(&chat, "@bot:x", "@a:x"), Err(Why::JoinRule));
        // someone else outweighs the rest
        let mut crowded = vec![member("@third:x", "invite"), member("@bot:x", "join")];
        crowded.push(member("@a:x", "invite"));
        assert_eq!(judge_state(&crowded, "@bot:x", "@a:x"), Err(Why::Others));
        let invited = vec![member("@bot:x", "join"), member("@a:x", "invite"), enc.clone()];
        assert_eq!(judge_state(&invited, "@bot:x", "@a:x"), Err(Why::NotJoined));
        let without_bot = vec![member("@bot:x", "leave"), member("@a:x", "join"), enc];
        assert_eq!(judge_state(&without_bot, "@bot:x", "@a:x"), Err(Why::Others));
    }

    fn capability(available: &[(&str, RoomVersionStability)]) -> RoomVersionsCapability {
        RoomVersionsCapability::new(
            RoomVersionId::V10,
            available
                .iter()
                .map(|(v, s)| (RoomVersionId::try_from(*v).unwrap(), s.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    #[test]
    fn room_version_is_the_first_preferred_stable_one_never_a_numeric_max() {
        use RoomVersionStability::*;
        let preferred = [RoomVersionId::V12, RoomVersionId::V11];
        let cap = capability(&[("10", Stable), ("11", Stable), ("12", Stable)]);
        assert_eq!(
            choose_room_version(&cap, &preferred),
            Some(RoomVersionId::V12)
        );
        // 12 only unstable: the next preferred one.
        let cap = capability(&[("10", Stable), ("11", Stable), ("12", Unstable)]);
        assert_eq!(
            choose_room_version(&cap, &preferred),
            Some(RoomVersionId::V11)
        );
        // A "bigger" unknown version is never picked by itself.
        let cap = capability(&[("10", Stable), ("99", Stable)]);
        assert_eq!(choose_room_version(&cap, &preferred), None);
    }

    #[test]
    fn the_private_dm_is_encrypted_direct_and_only_the_bot_rules_it() {
        let request = private_dm_request(user_id!("@a:x"), Some(RoomVersionId::V12));
        assert_eq!(request.invite, [user_id!("@a:x").to_owned()]);
        assert!(request.is_direct);
        assert_eq!(request.room_version, Some(RoomVersionId::V12));
        assert_eq!(
            request.preset,
            Some(create_room::v3::RoomPreset::PrivateChat)
        );
        let state: Vec<Value> = request
            .initial_state
            .iter()
            .map(|e| e.deserialize_as::<Value>().unwrap())
            .collect();
        assert!(state.iter().any(|e| e["type"] == "m.room.encryption"
            && e["content"]["algorithm"] == "m.megolm.v1.aes-sha2"));
        let levels: Value = request
            .power_level_content_override
            .unwrap()
            .deserialize_as()
            .unwrap();
        assert_eq!(levels["invite"], 100);
        assert_eq!(levels["state_default"], 100);
        assert_eq!(levels["users_default"], 0);
        assert!(levels.get("users").is_none());
    }

    // ── Creating the room against a mock homeserver ──────────────────────────

    use crate::testing::{
        matrix_error,
        wiremock::{
            matchers::{method, path_regex},
            Mock, ResponseTemplate,
        },
        MatrixMockServer,
    };

    async fn create_with(answers: Vec<ResponseTemplate>) -> (matrix_sdk::Result<Room>, usize) {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        let last = answers.len() - 1;
        for (i, answer) in answers.into_iter().enumerate() {
            let mock = Mock::given(method("POST"))
                .and(path_regex(r"/createRoom$"))
                .respond_with(answer);
            let mock = if i < last {
                mock.up_to_n_times(1)
            } else {
                mock
            };
            mock.mount(server.server()).await;
        }
        let result = create_room_rate_limited(
            &client,
            || private_dm_request(user_id!("@a:example.org"), None),
            Duration::from_millis(10),
        )
        .await;
        let requests = server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/createRoom"))
            .count();
        (result, requests)
    }

    fn created() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"room_id": "!new:example.org"}))
    }

    #[tokio::test]
    async fn a_rate_limited_room_creation_is_asked_again() {
        let limited = ResponseTemplate::new(429).set_body_json(json!({
            "errcode": "M_LIMIT_EXCEEDED", "error": "Too many requests", "retry_after_ms": 20,
        }));
        let (result, requests) = create_with(vec![limited, created()]).await;
        assert_eq!(result.unwrap().room_id(), "!new:example.org");
        assert_eq!(requests, 2);
    }

    #[tokio::test]
    async fn a_room_creation_that_may_have_worked_is_not_repeated() {
        for answer in [ResponseTemplate::new(502), matrix_error(500, "M_UNKNOWN")] {
            let (result, requests) = create_with(vec![answer, created()]).await;
            assert!(result.is_err());
            assert_eq!(requests, 1, "no second room");
        }
    }
}
