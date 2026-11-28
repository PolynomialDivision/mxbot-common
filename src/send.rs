//! Sending messages: idempotent retries and thread replies.

use std::time::{Duration, Instant, SystemTime};

use matrix_sdk::{
    ruma::{
        api::error::{ErrorKind, RetryAfter},
        events::{
            relation::Thread,
            room::message::{OriginalSyncRoomMessageEvent, Relation, RoomMessageEventContent},
            MessageLikeEventContent,
        },
        OwnedEventId, OwnedTransactionId, TransactionId,
    },
    Room,
};
use tokio::time::sleep;
use tracing::warn;

use crate::retry::Backoff;

const MAX_ATTEMPTS: u32 = 4;
const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Classify a failed request as retryable (408, 429 / `M_LIMIT_EXCEEDED`, 500, 502, 503, 504,
/// 507, 520, network), with any server-suggested delay (`retry_after`). Also for requests
/// other than sends: creating a room, inviting.
pub fn classify_error(error: &matrix_sdk::Error) -> (bool, Option<Duration>) {
    classify_send_error(error)
}

/// Classify a send failure as retryable, with any server-suggested delay
/// (`M_LIMIT_EXCEEDED`'s `retry_after`).
fn classify_send_error(error: &matrix_sdk::Error) -> (bool, Option<Duration>) {
    let matrix_sdk::Error::Http(http_error) = error else {
        // Serialization, crypto or store errors are not known to be transient.
        return (false, None);
    };
    let Some(api_error) = http_error.as_client_api_error() else {
        // No Matrix error body (connection reset, timeout, …): transient.
        return (true, None);
    };
    let retry_after = api_error.error_kind().and_then(|kind| match kind {
        ErrorKind::LimitExceeded(data) => data.retry_after.as_ref().and_then(|r| match r {
            RetryAfter::Delay(delay) => Some(*delay),
            RetryAfter::DateTime(at) => at.duration_since(SystemTime::now()).ok(),
        }),
        _ => None,
    });
    (
        is_transient_status(api_error.status_code.as_u16()),
        retry_after,
    )
}

/// The statuses a server may get over, as the SDK counts them: a timeout, a rate limit, and
/// the 5xx of an overload or a restart. Any other status is an answer that stays.
pub(crate) fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 507 | 520)
}

/// Send `content`, retrying transient failures ([`classify_error`]).
///
/// Every attempt reuses one transaction ID: `PUT /send/{type}/{txnId}` is
/// idempotent, so a retry after a lost *response* returns the original event
/// instead of posting a duplicate.
pub async fn send_with_retry<C>(room: &Room, content: C) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    send_with_retry_txn(room, content, &TransactionId::new()).await
}

/// A transaction ID derived from `key`: the same key gives the same ID, so a
/// message sent again after a crash or a restart (a scheduled post the bot's
/// ledger runs again) is answered with the first event instead of a second
/// post. tuwunel remembers transaction IDs per device for good, so the key
/// must name the occurrence (job, date or slot, room), never only the
/// content: a key that comes back later swallows the new message.
pub fn txn_for(key: &str) -> OwnedTransactionId {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    OwnedTransactionId::from(format!("mxbot-{hex}"))
}

/// [`send_with_retry_txn`] that keeps retrying transient failures (a
/// homeserver restart, a network outage) until `deadline` instead of four
/// attempts, with the same transaction ID throughout. For posts that must
/// not get lost in a short outage; the deadline keeps a late post from
/// arriving when it no longer makes sense. The first attempt is always made,
/// even past the deadline: callers decide beforehand whether to send at all.
pub async fn send_until<C>(
    room: &Room,
    content: C,
    txn_id: &TransactionId,
    deadline: Instant,
) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    retry_send_limited(room, Limit::Until(deadline), || async {
        room.send(content.clone())
            .with_transaction_id(txn_id.to_owned())
            .await
            .map(|response| response.response.event_id)
    })
    .await
}

/// [`send_with_retry`] with a transaction ID chosen (and stored) by the
/// caller: a bot that records the ID before sending can retry the same
/// logical message after a restart without posting it twice, as long as
/// the homeserver still remembers the ID. Never reuse an ID for a
/// different message.
pub async fn send_with_retry_txn<C>(
    room: &Room,
    content: C,
    txn_id: &TransactionId,
) -> Result<OwnedEventId, matrix_sdk::Error>
where
    C: MessageLikeEventContent + Clone,
{
    retry_send(room, || async {
        room.send(content.clone())
            .with_transaction_id(txn_id.to_owned())
            .await
            .map(|response| response.response.event_id)
    })
    .await
}

/// [`send_with_retry_txn`] for raw JSON content, e.g. a message that
/// carries an extra field of the bot's own.
pub async fn send_raw_with_retry_txn(
    room: &Room,
    event_type: &str,
    content: serde_json::Value,
    txn_id: &TransactionId,
) -> Result<OwnedEventId, matrix_sdk::Error> {
    retry_send(room, || async {
        room.send_raw(event_type, content.clone())
            .with_transaction_id(txn_id)
            .await
            .map(|response| response.response.event_id)
    })
    .await
}

/// How long [`retry_send_limited`] keeps trying.
#[derive(Clone, Copy, Debug)]
enum Limit {
    Attempts(u32),
    Until(Instant),
}

impl Limit {
    /// Whether another attempt may start after waiting `delay` (attempts so far: `attempt`).
    fn allows(self, attempt: u32, delay: Duration) -> bool {
        match self {
            Limit::Attempts(max) => attempt < max,
            Limit::Until(deadline) => Instant::now() + delay < deadline,
        }
    }
}

/// Run one send attempt after another until it succeeds, fails
/// permanently, or [`MAX_ATTEMPTS`] are used up.
async fn retry_send<F, Fut>(room: &Room, attempt_send: F) -> Result<OwnedEventId, matrix_sdk::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<OwnedEventId, matrix_sdk::Error>>,
{
    retry_send_limited(room, Limit::Attempts(MAX_ATTEMPTS), attempt_send).await
}

/// [`retry_send`] for another request on the room's behalf (a media upload): the same
/// attempts, backoff and classification of errors.
pub(crate) async fn retry_request<T, F, Fut>(
    room: &Room,
    attempt: F,
) -> Result<T, matrix_sdk::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, matrix_sdk::Error>>,
{
    retry_send_limited(room, Limit::Attempts(MAX_ATTEMPTS), attempt).await
}

/// [`retry_send`] with the limit given.
async fn retry_send_limited<T, F, Fut>(
    room: &Room,
    limit: Limit,
    attempt_send: F,
) -> Result<T, matrix_sdk::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, matrix_sdk::Error>>,
{
    retry_with_backoff(
        room,
        limit,
        Backoff::new(INITIAL_BACKOFF, MAX_BACKOFF),
        attempt_send,
    )
    .await
}

/// [`retry_send_limited`] with the backoff given.
async fn retry_with_backoff<T, F, Fut>(
    room: &Room,
    limit: Limit,
    mut backoff: Backoff,
    mut attempt_send: F,
) -> Result<T, matrix_sdk::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, matrix_sdk::Error>>,
{
    let mut attempt = 1;
    let mut accepted = false;
    loop {
        match attempt_send().await {
            Ok(done) => return Ok(done),
            Err(error) => {
                // `trust = "cross_signed"`: someone's identity changed and the
                // watcher hasn't caught up yet. Accept it, then once more.
                if let Some(users) = crate::trust::changed_identities(&error) {
                    if !accepted
                        && crate::trust::follows_new_identities()
                        && crate::trust::accept_new_identities(&room.client(), users).await
                    {
                        accepted = true;
                        continue;
                    }
                }
                let (retryable, retry_after) = classify_send_error(&error);
                let delay = retry_after
                    .unwrap_or_else(|| backoff.next_delay())
                    .min(MAX_BACKOFF);
                if !retryable || !limit.allows(attempt, delay) {
                    return Err(error);
                }
                warn!(
                    room_id = %room.room_id(),
                    attempt,
                    %error,
                    "Matrix send failed transiently; retrying in {delay:?}"
                );
                sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

/// The thread root to answer `event` in: its own thread root, or itself.
pub fn thread_root(event: &OriginalSyncRoomMessageEvent) -> OwnedEventId {
    match &event.content.relates_to {
        Some(Relation::Thread(thread)) => thread.event_id.clone(),
        _ => event.event_id.clone(),
    }
}

/// Make `content` a thread reply quoting `reply_to` under `root`.
pub fn in_thread(
    mut content: RoomMessageEventContent,
    root: OwnedEventId,
    reply_to: OwnedEventId,
) -> RoomMessageEventContent {
    content.relates_to = Some(Relation::Thread(Thread::reply(root, reply_to)));
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_key_gives_the_same_transaction_id() {
        let a = txn_for("calendar:daily:2026-10-30:!room:house.org");
        assert_eq!(a, txn_for("calendar:daily:2026-10-30:!room:house.org"));
        assert_ne!(a, txn_for("calendar:daily:2026-10-31:!room:house.org"));
        assert!(
            a.as_str().starts_with("mxbot-") && a.as_str().len() == 38,
            "{a}"
        );
        assert!(a
            .as_str()
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn a_limit_by_attempts_or_by_deadline() {
        assert!(Limit::Attempts(4).allows(3, Duration::from_secs(30)));
        assert!(!Limit::Attempts(4).allows(4, Duration::ZERO));
        let soon = Instant::now() + Duration::from_secs(10);
        assert!(Limit::Until(soon).allows(99, Duration::from_secs(1)));
        assert!(!Limit::Until(soon).allows(1, Duration::from_secs(30)));
    }

    use std::sync::atomic::{AtomicU32, Ordering};

    use matrix_sdk::{
        config::RequestConfig,
        ruma::{event_id, room_id, user_id},
    };
    use matrix_sdk_crypto::{OlmError, SessionRecipientCollectionError};
    use serde_json::json;

    use crate::testing::{matrix_error, wiremock::ResponseTemplate, MatrixMockServer};

    /// A joined, unencrypted room on a mock server, with a client that does not retry by itself:
    /// what is retried here is this module's doing.
    async fn joined_room(server: &MatrixMockServer, timeout: Option<Duration>) -> Room {
        let mut config = RequestConfig::new().disable_retry();
        if let Some(timeout) = timeout {
            config = config.timeout(timeout);
        }
        let client = server
            .client_builder()
            .on_builder(|builder| builder.request_config(config))
            .build()
            .await;
        server.mock_room_state_encryption().plain().mount().await;
        server
            .sync_joined_room(&client, room_id!("!room:example.org"))
            .await
    }

    /// The paths of the message sends the server received.
    async fn sends(server: &MatrixMockServer) -> Vec<String> {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| r.url.path().to_owned())
            .filter(|path| path.contains("/send/m.room.message/"))
            .collect()
    }

    fn text() -> RoomMessageEventContent {
        RoomMessageEventContent::text_plain("hello")
    }

    #[tokio::test]
    async fn a_rate_limited_send_waits_and_succeeds_with_the_same_transaction_id() {
        let server = MatrixMockServer::new().await;
        let room = joined_room(&server, None).await;
        server
            .mock_room_send()
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "errcode": "M_LIMIT_EXCEEDED",
                "error": "Too many requests",
                "retry_after_ms": 20,
            })))
            .up_to_n_times(1)
            .mount()
            .await;
        server
            .mock_room_send()
            .ok(event_id!("$sent:example.org"))
            .mount()
            .await;

        let txn = txn_for("rate limited");
        let event = send_with_retry_txn(&room, text(), &txn).await.unwrap();
        assert_eq!(event, event_id!("$sent:example.org"));
        let sends = sends(&server).await;
        assert_eq!(sends.len(), 2, "{sends:?}");
        assert!(
            sends.iter().all(|path| path.ends_with(txn.as_str())),
            "one transaction ID: {sends:?}"
        );
    }

    #[tokio::test]
    async fn a_refused_send_is_not_retried() {
        let server = MatrixMockServer::new().await;
        let room = joined_room(&server, None).await;
        server
            .mock_room_send()
            .respond_with(matrix_error(403, "M_FORBIDDEN"))
            .mount()
            .await;

        let error = send_with_retry(&room, text()).await.unwrap_err();
        assert_eq!(
            error.as_client_api_error().map(|e| e.status_code.as_u16()),
            Some(403),
            "{error}"
        );
        assert_eq!(sends(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_network_error_is_retried_until_the_attempts_are_used_up() {
        let server = MatrixMockServer::new().await;
        let room = joined_room(&server, Some(Duration::from_millis(200))).await;
        // no answer in time: the client gives up on each request (a network error)
        server
            .mock_room_send()
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount()
            .await;

        let txn = txn_for("network down");
        let fast = Backoff::new(Duration::from_millis(10), Duration::from_millis(20));
        let error = retry_with_backoff(&room, Limit::Attempts(MAX_ATTEMPTS), fast, || async {
            room.send(text())
                .with_transaction_id(txn.clone())
                .await
                .map(|response| response.response.event_id)
        })
        .await
        .unwrap_err();
        assert!(error.as_client_api_error().is_none(), "{error}");
        let sends = sends(&server).await;
        assert_eq!(sends.len(), MAX_ATTEMPTS as usize, "{sends:?}");
        assert!(sends.iter().all(|path| path.ends_with(txn.as_str())));
    }

    #[tokio::test]
    async fn a_changed_identity_nobody_can_accept_ends_the_send() {
        // The identity-change path: the error names someone whose identity the bot knows no
        // violation of (here: no identity at all), so there is nothing to accept and the send
        // is not repeated. (Accepting a real changed identity needs two cross-signed clients.)
        let server = MatrixMockServer::new().await;
        let room = joined_room(&server, None).await;
        let attempts = AtomicU32::new(0);
        let error = retry_with_backoff(
            &room,
            Limit::Attempts(MAX_ATTEMPTS),
            Backoff::new(Duration::from_millis(10), Duration::from_millis(20)),
            || async {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err::<OwnedEventId, _>(matrix_sdk::Error::from(
                    OlmError::SessionRecipientCollectionError(
                        SessionRecipientCollectionError::VerifiedUserChangedIdentity(vec![
                            user_id!("@someone:example.org").to_owned(),
                        ]),
                    ),
                ))
            },
        )
        .await
        .unwrap_err();
        assert!(crate::trust::changed_identities(&error).is_some());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn only_the_statuses_a_server_gets_over_are_retried() {
        for (status, sent) in [(408, 2), (520, 2), (501, 1), (505, 1)] {
            let server = MatrixMockServer::new().await;
            let room = joined_room(&server, None).await;
            server
                .mock_room_send()
                .respond_with(ResponseTemplate::new(status))
                .up_to_n_times(1)
                .mount()
                .await;
            server
                .mock_room_send()
                .ok(event_id!("$sent:example.org"))
                .mount()
                .await;
            let fast = Backoff::new(Duration::from_millis(10), Duration::from_millis(20));
            let txn = txn_for("status");
            let result = retry_with_backoff(&room, Limit::Attempts(MAX_ATTEMPTS), fast, || async {
                room.send(text())
                    .with_transaction_id(txn.clone())
                    .await
                    .map(|response| response.response.event_id)
            })
            .await;
            assert_eq!(sends(&server).await.len(), sent, "status {status}");
            assert_eq!(result.is_ok(), sent == 2, "status {status}");
        }
    }
}
