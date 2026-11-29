//! Initial sync, the long-running sync loop and shutdown handling.

use std::{
    sync::OnceLock,
    time::{Duration, Instant, SystemTime},
};

use matrix_sdk::{
    config::SyncSettings, ruma::api::client::filter::FilterDefinition, store::StateStoreDataKey,
    Client, LoopCtrl,
};
use tokio::{sync::watch, time::sleep};
use tracing::{info, warn};

use crate::retry::Backoff;

const RETRY_INITIAL: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);
/// A sync session that ran this long counts as healthy and resets backoff.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);
/// After SIGTERM: how long a sync batch being handled may take to finish.
/// Under Docker's default 10 s before it kills the process.
pub const STOP_GRACE: Duration = Duration::from_secs(8);

/// Set once SIGTERM or SIGINT arrived (see [`listen_for_stop`]).
static STOP: OnceLock<watch::Sender<bool>> = OnceLock::new();

fn stop_flag() -> &'static watch::Sender<bool> {
    STOP.get_or_init(|| watch::channel(false).0)
}

/// Start listening for SIGTERM / SIGINT. [`crate::Bot`] does this right at
/// start, so a stop during startup is noticed too (a process without a
/// handler ignores SIGTERM as PID 1 and is killed after Docker's timeout).
pub fn listen_for_stop() {
    static LISTENING: OnceLock<()> = OnceLock::new();
    LISTENING.get_or_init(|| {
        tokio::spawn(async {
            shutdown_signal().await;
            stop_flag().send_replace(true);
        });
    });
}

/// Ask the bot to stop, as SIGTERM does (its session is gone: [`crate::session`]).
pub(crate) fn request_stop() {
    stop_flag().send_replace(true);
}

/// Whether the bot was asked to stop.
pub fn stopping() -> bool {
    *stop_flag().borrow()
}

/// Resolves once the bot was asked to stop.
pub async fn stop_requested() {
    Stop::bot().wait().await;
}

/// What ends the loops here: the bot's stop ([`listen_for_stop`]), or a test's own.
#[derive(Clone)]
pub(crate) struct Stop(watch::Receiver<bool>);

impl Stop {
    /// The bot's stop: SIGTERM or SIGINT.
    pub(crate) fn bot() -> Self {
        Self(stop_flag().subscribe())
    }

    /// A stop of its own, set through the sender (tests).
    #[cfg(test)]
    pub(crate) fn own() -> (watch::Sender<bool>, Self) {
        let (sender, receiver) = watch::channel(false);
        (sender, Self(receiver))
    }

    pub(crate) fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the stop is set.
    pub(crate) async fn wait(&self) {
        let mut rx = self.0.clone();
        let _ = rx.wait_for(|stop| *stop).await;
    }
}

/// The backoff of the first sync and of reconnects.
pub(crate) fn reconnect_backoff() -> Backoff {
    Backoff::new(RETRY_INITIAL, RETRY_MAX)
}

/// Sync settings with lazy-loaded members, used by all bots. The sync loop does not wait a
/// second between two answers (the SDK's default throttle): a tap or a command that arrives
/// while the bot handles the previous batch is picked up at once.
pub fn sync_settings() -> SyncSettings {
    SyncSettings::default()
        .filter(FilterDefinition::with_lazy_loading().into())
        .throttle_sync_loop(false)
}

/// Run the first sync, retrying with backoff until it succeeds.
///
/// Never gives up: background tasks (schedulers, pollers) keep running
/// while the homeserver is unreachable, and the bot catches up once it is
/// back.
///
/// [`crate::BotBuilder::start`] has made an empty store's first sync already
/// ([`sync_empty_store`]), so this one brings only what happened since.
pub async fn initial_sync(client: &Client) {
    initial_sync_until(client, &Stop::bot(), reconnect_backoff()).await;
}

async fn has_sync_position(client: &Client) -> bool {
    !matches!(
        client
            .state_store()
            .get_kv_data(StateStoreDataKey::SyncToken)
            .await,
        Ok(None)
    )
}

/// An empty store's first sync (none: the store has a sync position), retried until it
/// succeeds or the stop: what it brings is history, and nothing hands it to a handler. Made
/// by [`crate::BotBuilder::start`] before the bot registers any.
pub(crate) async fn sync_empty_store(client: &Client, stop: &Stop, backoff: Backoff) {
    if has_sync_position(client).await {
        return;
    }
    info!("Starting from an empty store: its first sync is history, no handler sees it");
    sync_once_until(client, stop, backoff, "First sync of an empty store").await;
}

/// [`initial_sync`] with the stop and backoff given.
pub(crate) async fn initial_sync_until(client: &Client, stop: &Stop, backoff: Backoff) {
    if !has_sync_position(client).await {
        // not after `Bot::start` (which made this sync): history may reach handlers here
        crate::events::starting_from_empty_store(SystemTime::now());
        info!("Starting from an empty store: messages sent before now are history, not commands");
    }
    sync_once_until(client, stop, backoff, "Initial Matrix sync").await;
}

async fn sync_once_until(client: &Client, stop: &Stop, mut backoff: Backoff, what: &str) {
    let mut attempt = 1u32;
    loop {
        match client.sync_once(sync_settings()).await {
            Ok(_) => {
                info!(attempt, "{what} completed");
                crate::status::sync_ok();
                return;
            }
            Err(error) => {
                crate::status::sync_failed();
                let delay = backoff.next_delay();
                warn!(attempt, retry_in_secs = delay.as_secs(), %error, "{what} failed");
                tokio::select! {
                    () = sleep(delay) => {}
                    () = stop.wait() => return,
                }
                attempt += 1;
            }
        }
    }
}

/// Sync forever, reconnecting with backoff that resets after a healthy run.
///
/// The SDK tries a failed sync request a few times itself (the client's
/// `retry_limit`, [`crate::session`]) before the sync returns its error, so a
/// homeserver restart is enough to end it here: the loop then reconnects with
/// its own backoff.
///
/// `on_reconnect` is called each time the loop restarts. Every successful
/// sync response refreshes the optional [`crate::heartbeat`] file and the
/// last sync in [`crate::status`]; a reconnect counts as a failed attempt.
pub async fn sync_forever_with(client: &Client, mut on_reconnect: impl FnMut()) -> ! {
    let mut backoff = Backoff::new(RETRY_INITIAL, RETRY_MAX);
    loop {
        let started = Instant::now();
        let result = client
            .sync_with_callback(sync_settings(), |_| async {
                crate::status::sync_ok();
                LoopCtrl::Continue
            })
            .await;
        crate::status::sync_failed();
        match result {
            Ok(()) => warn!("Matrix sync loop exited cleanly; reconnecting"),
            Err(error) => warn!(%error, "Matrix sync loop failed; reconnecting"),
        }
        on_reconnect();
        if started.elapsed() >= HEALTHY_AFTER {
            backoff.reset();
        }
        let delay = backoff.next_delay();
        warn!(
            retry_in_secs = delay.as_secs(),
            "Waiting before Matrix sync reconnect"
        );
        sleep(delay).await;
    }
}

/// [`sync_forever_with`], but ends once the bot is asked to stop, always
/// between two sync batches. The SDK saves the sync position *before* event
/// handlers run: a bot's own `add_event_handler` handler cut off is never
/// handed its event again, while the inbound pipeline ([`crate::dispatch`])
/// keeps what it took in its ledger and takes it up at the next start. See
/// [`crate::Bot::run_with`] for the time limit.
pub async fn sync_until_stopped(client: &Client, on_reconnect: impl FnMut()) {
    sync_until(client, &Stop::bot(), reconnect_backoff(), on_reconnect).await;
}

/// [`sync_until_stopped`] with the stop and backoff given.
pub(crate) async fn sync_until(
    client: &Client,
    stop: &Stop,
    mut backoff: Backoff,
    mut on_reconnect: impl FnMut(),
) {
    while !stop.is_set() {
        let started = Instant::now();
        let result = client
            .sync_with_callback(sync_settings(), |_| async {
                crate::status::sync_ok();
                if stop.is_set() {
                    LoopCtrl::Break
                } else {
                    LoopCtrl::Continue
                }
            })
            .await;
        if stop.is_set() {
            return;
        }
        crate::status::sync_failed();
        match result {
            Ok(()) => warn!("Matrix sync loop exited cleanly; reconnecting"),
            Err(error) => warn!(%error, "Matrix sync loop failed; reconnecting"),
        }
        on_reconnect();
        if started.elapsed() >= HEALTHY_AFTER {
            backoff.reset();
        }
        let delay = backoff.next_delay();
        warn!(
            retry_in_secs = delay.as_secs(),
            "Waiting before Matrix sync reconnect"
        );
        tokio::select! {
            () = sleep(delay) => {}
            () = stop.wait() => return,
        }
    }
}

/// Resolves on SIGTERM (what `docker stop` sends) or SIGINT (Ctrl-C).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!(%error, "Failed to listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                warn!(%error, "Failed to listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received SIGINT. Shutting down"),
        _ = terminate => info!("Received SIGTERM. Shutting down"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_reaches_everyone_waiting_and_later_checks() {
        let waiting = tokio::spawn(stop_requested());
        assert!(!stopping());
        stop_flag().send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("woken")
            .unwrap();
        assert!(stopping());
        // Asked after the fact: resolves at once.
        tokio::time::timeout(Duration::from_secs(1), stop_requested())
            .await
            .expect("already stopping");
    }

    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::testing::{wiremock::ResponseTemplate, MatrixMockServer};

    fn fast_backoff() -> Backoff {
        Backoff::new(Duration::from_millis(10), Duration::from_millis(50))
    }

    async fn sync_requests(server: &MatrixMockServer) -> usize {
        server
            .server()
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path().ends_with("/sync"))
            .count()
    }

    #[tokio::test]
    async fn the_sync_loop_reconnects_after_a_failure_and_ends_at_the_stop() {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        server
            .mock_sync()
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount()
            .await;
        server.mock_sync().ok(|_| {}).mount().await;

        let (stop_tx, stop) = Stop::own();
        let reconnects = AtomicU32::new(0);
        let syncing = sync_until(&client, &stop, fast_backoff(), || {
            reconnects.fetch_add(1, Ordering::SeqCst);
        });
        let driver = async {
            // the failed request, then two batches of the restarted loop
            let deadline = Instant::now() + Duration::from_secs(10);
            while sync_requests(&server).await < 3 {
                assert!(Instant::now() < deadline, "the loop did not sync again");
                sleep(Duration::from_millis(20)).await;
            }
            stop_tx.send_replace(true);
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(syncing, driver)
        })
        .await
        .expect("the loop ends between two batches");
        assert_eq!(reconnects.load(Ordering::SeqCst), 1, "one reconnect");
    }

    #[tokio::test]
    async fn a_stop_ends_the_wait_before_a_reconnect() {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        server
            .mock_sync()
            .respond_with(ResponseTemplate::new(500))
            .mount()
            .await;

        let (stop_tx, stop) = Stop::own();
        let slow = Backoff::new(Duration::from_secs(300), Duration::from_secs(300));
        let syncing = sync_until(&client, &stop, slow, || {});
        let driver = async {
            let deadline = Instant::now() + Duration::from_secs(10);
            while sync_requests(&server).await < 1 {
                assert!(Instant::now() < deadline, "no sync request");
                sleep(Duration::from_millis(20)).await;
            }
            sleep(Duration::from_millis(100)).await;
            stop_tx.send_replace(true);
        };
        tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(syncing, driver)
        })
        .await
        .expect("not after the 300 s backoff");
        assert_eq!(
            sync_requests(&server).await,
            1,
            "no reconnect after the stop"
        );
    }

    #[tokio::test]
    async fn the_first_sync_is_retried_until_it_succeeds() {
        let server = MatrixMockServer::new().await;
        let client = server.client_builder().build().await;
        // a store with a sync position: an empty one would mark history as replayed for every
        // test of this binary (`events`)
        server.mock_sync().ok_and_run(&client, |_| {}).await;
        server
            .mock_sync()
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(2)
            .mount()
            .await;
        server.mock_sync().ok(|_| {}).mount().await;
        let (_stop_tx, stop) = Stop::own();
        tokio::time::timeout(
            Duration::from_secs(10),
            initial_sync_until(&client, &stop, fast_backoff()),
        )
        .await
        .expect("done after the third attempt");
        assert_eq!(sync_requests(&server).await, 1 + 3);
    }
}
