//! The inbound ledger: which events the pipeline has taken, and how far each got.
//!
//! One row per event ID, in `inbound.sqlite3` in the bot's store directory (no content: IDs,
//! the room, times, a state). The states:
//!
//! * `queued`: taken, its handler has not finished. A row still `queued` at the next start (a
//!   stop cut the queue off, the process died) is fetched again and handled then, at most
//!   [`MAX_TRIES`] times (a handler that kills the process on one event must not keep the bot
//!   in a crash loop).
//! * `done`: handled, skipped by a guard, or given up. Seen again (a recovery after a gap, a
//!   late decryption racing the live copy, the server sending it twice): skipped.
//! * `retry`: the handler asked to see it again at `due_at` ([`super::Outcome::RetryIn`]).
//! * `undecrypted`: arrived without its room key; `session_id` says which key it waits for.
//!   Taken (`queued`) once it decrypts, `expired` after the late-decryption window.
//! * `expired`: an undecrypted event whose window ran out; skipped if it turns up decrypted
//!   later.
//!
//! Finished rows are kept [`KEEP_FINISHED`] by default (a bot can say less: a recovery never
//! reaches further back), then deleted. A ledger that keeps only IDs ([`Ledger::open`]) blanks a
//! row's room, sending time and key session as soon as it is finished, and overwrites what it
//! deletes (`secure_delete`). `inbound_meta.created_at` is when the ledger was made: what a
//! recovery finds from before that was the business of the image before it (see
//! [`Ledger::created_at`]).

use std::{path::Path, time::Duration};

use anyhow::Result;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId};
use rusqlite::{params, OptionalExtension};

use crate::sqlite::{Db, Migrations, Options};

/// How often a `queued` row is taken up again at a start before it is given up.
pub const MAX_TRIES: i64 = 3;

/// How long finished rows are kept unless the bot says otherwise.
pub const KEEP_FINISHED: Duration = Duration::from_secs(30 * 24 * 3600);

const MIGRATIONS: &Migrations = &[(
    1,
    "CREATE TABLE inbound_events (
         event_id    TEXT PRIMARY KEY,
         room_id     TEXT NOT NULL,
         state       TEXT NOT NULL,
         session_id  TEXT,
         sent_at     INTEGER,
         seen_at     INTEGER NOT NULL,
         tries       INTEGER NOT NULL DEFAULT 0,
         due_at      INTEGER
     );
     CREATE INDEX inbound_events_state ON inbound_events (state, room_id);
     CREATE TABLE inbound_meta (
         key    TEXT PRIMARY KEY,
         value  INTEGER NOT NULL
     );",
)];

/// Why an event reaches the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// In a sync response, as it happened.
    Live,
    /// It arrived undecryptable; its key came later.
    LateDecrypted,
    /// Fetched after a gap in the sync ([`super::Recover`]).
    Recovered,
    /// Taken before the last stop, its handler had not finished; fetched at the start.
    Resumed,
    /// The handler asked to see it again ([`super::Outcome::RetryIn`]).
    Retry,
    /// The bot asked for it once more, whatever it was ([`super::Inbound::hand_over_again`]).
    Requested,
}

/// What [`Ledger::claim`] says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The event is the caller's to handle now.
    Take,
    /// Seen before (or given up): leave it.
    Seen,
}

/// The ledger of one bot.
#[derive(Clone)]
pub(crate) struct Ledger {
    db: Db,
    /// Finished rows keep only the event ID and when it was seen.
    ids_only: bool,
}

/// What a finished row forgets in a ledger that keeps only IDs.
const FORGET_WHERE: &str = "room_id = '', sent_at = NULL, session_id = NULL";

/// A row the pipeline goes back to: a `queued` one at the start, a `retry` that is due, an
/// `undecrypted` one whose key may have come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    pub event_id: OwnedEventId,
    pub room_id: OwnedRoomId,
}

impl Ledger {
    /// `ids_only`: finished rows keep only the event ID and when it was seen, and SQLite
    /// overwrites what is deleted.
    pub(crate) async fn open(path: &Path, ids_only: bool) -> Result<Self> {
        let options = Options {
            secure_delete: ids_only,
        };
        Ok(Self {
            db: Db::open(path, MIGRATIONS, options).await?,
            ids_only,
        })
    }

    /// `UPDATE inbound_events SET <set>` for a row that is finished now: in a ledger that keeps
    /// only IDs, with what it forgets.
    fn finishing(&self, set: &str) -> String {
        if self.ids_only {
            format!("UPDATE inbound_events SET {set}, {FORGET_WHERE}")
        } else {
            format!("UPDATE inbound_events SET {set}")
        }
    }

    /// When this ledger was made (Unix seconds; set by the first call, `now`). A bot handled
    /// what came before through its own handlers, or not at all.
    pub(crate) async fn created_at(&self, now: u64) -> Result<u64> {
        self.db
            .run(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO inbound_meta (key, value) VALUES ('created_at', ?1)",
                    [now as i64],
                )?;
                let at: i64 = conn.query_row(
                    "SELECT value FROM inbound_meta WHERE key = 'created_at'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(at as u64)
            })
            .await
    }

    /// `events` were handled before the ledger knew them (a bot's own register, taken over):
    /// done, whatever way they come again, seen when the register says (`None`: `now`).
    /// Returns how many were new to it.
    pub(crate) async fn handled_before(
        &self,
        events: Vec<(OwnedEventId, Option<u64>)>,
        now: u64,
    ) -> Result<usize> {
        self.db
            .run(move |conn| {
                let tx = conn.transaction()?;
                let mut added = 0;
                for (event, seen) in events {
                    added += tx.execute(
                        "INSERT OR IGNORE INTO inbound_events (event_id, room_id, state, seen_at)
                         VALUES (?1, '', 'done', ?2)",
                        params![event.as_str(), seen.unwrap_or(now) as i64],
                    )?;
                }
                tx.commit()?;
                Ok(added)
            })
            .await
    }

    #[cfg(test)]
    pub(crate) fn memory() -> Self {
        Self {
            db: Db::from_connection(crate::sqlite::memory_connection(MIGRATIONS).unwrap()),
            ids_only: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn memory_ids_only() -> Self {
        Self {
            ids_only: true,
            ..Self::memory()
        }
    }

    /// Whether the caller handles `event` now (see [`Claim`]). `decrypted`: the event is
    /// readable (an `undecrypted` row is then taken).
    pub(crate) async fn claim(
        &self,
        event: &OwnedEventId,
        room: &OwnedRoomId,
        sent_at: Option<u64>,
        origin: Origin,
        now: u64,
    ) -> Result<Claim> {
        let (event, room) = (event.to_string(), room.to_string());
        let give_up = self.finishing("state = 'done'") + " WHERE event_id = ?1";
        self.db
            .run(move |conn| {
                let tx = conn.transaction()?;
                let row: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT state, tries FROM inbound_events WHERE event_id = ?1",
                        [&event],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let claim = match row {
                    None => {
                        tx.execute(
                            "INSERT INTO inbound_events (event_id, room_id, state, sent_at, seen_at)
                             VALUES (?1, ?2, 'queued', ?3, ?4)",
                            params![event, room, sent_at.map(|t| t as i64), now as i64],
                        )?;
                        Claim::Take
                    }
                    Some((state, tries)) => match (state.as_str(), origin) {
                        // asked for again: taken, whatever it was, with its retries anew
                        (_, Origin::Requested) => {
                            tx.execute(
                                "UPDATE inbound_events SET state = 'queued', tries = 0,
                                     due_at = NULL WHERE event_id = ?1",
                                [&event],
                            )?;
                            Claim::Take
                        }
                        ("undecrypted", _) => {
                            tx.execute(
                                "UPDATE inbound_events SET state = 'queued' WHERE event_id = ?1",
                                [&event],
                            )?;
                            Claim::Take
                        }
                        ("queued", Origin::Resumed) if tries < MAX_TRIES => {
                            tx.execute(
                                "UPDATE inbound_events SET tries = tries + 1 WHERE event_id = ?1",
                                [&event],
                            )?;
                            Claim::Take
                        }
                        ("queued", Origin::Resumed) => {
                            tx.execute(&give_up, [&event])?;
                            tracing::warn!(event_id = %event, tries,
                                "Giving up an event whose handler never finished");
                            Claim::Seen
                        }
                        ("retry", Origin::Retry) => {
                            tx.execute(
                                "UPDATE inbound_events SET state = 'queued' WHERE event_id = ?1",
                                [&event],
                            )?;
                            Claim::Take
                        }
                        _ => Claim::Seen,
                    },
                };
                tx.commit()?;
                Ok(claim)
            })
            .await
    }

    /// `event` arrived without its key (`session`): wait for it, unless the event is known.
    /// Returns whether it is newly waiting.
    pub(crate) async fn undecrypted(
        &self,
        event: &OwnedEventId,
        room: &OwnedRoomId,
        session: Option<&str>,
        sent_at: Option<u64>,
        now: u64,
    ) -> Result<bool> {
        let (event, room, session) = (
            event.to_string(),
            room.to_string(),
            session.map(str::to_owned),
        );
        self.db
            .run(move |conn| {
                Ok(conn.execute(
                    "INSERT OR IGNORE INTO inbound_events
                         (event_id, room_id, state, session_id, sent_at, seen_at)
                     VALUES (?1, ?2, 'undecrypted', ?3, ?4, ?5)",
                    params![event, room, session, sent_at.map(|t| t as i64), now as i64],
                )? == 1)
            })
            .await
    }

    /// The handler of `event` finished (or a guard left it).
    pub(crate) async fn done(&self, event: &OwnedEventId) -> Result<()> {
        let event = event.to_string();
        let done = self.finishing("state = 'done', due_at = NULL") + " WHERE event_id = ?1";
        self.db
            .run(move |conn| {
                conn.execute(&done, [&event])?;
                Ok(())
            })
            .await
    }

    /// The handler of `event` wants it again at `due` (Unix seconds); `max` tries in all,
    /// then it is done. Returns whether it will come again.
    pub(crate) async fn retry(&self, event: &OwnedEventId, due: u64, max: i64) -> Result<bool> {
        let event = event.to_string();
        let give_up = self.finishing("state = 'done', due_at = NULL") + " WHERE event_id = ?1";
        self.db
            .run(move |conn| {
                let tx = conn.transaction()?;
                let tries: i64 = tx
                    .query_row(
                        "SELECT tries FROM inbound_events WHERE event_id = ?1",
                        [&event],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                let again = tries + 1 < max;
                if again {
                    tx.execute(
                        "UPDATE inbound_events SET state = 'retry', tries = tries + 1, due_at = ?2
                         WHERE event_id = ?1",
                        params![event, due as i64],
                    )?;
                } else {
                    tx.execute(&give_up, [&event])?;
                }
                tx.commit()?;
                Ok(again)
            })
            .await
    }

    /// When the next retry falls due after `after` (Unix seconds), if one is waiting.
    pub(crate) async fn next_due(&self, after: u64) -> Result<Option<u64>> {
        self.db
            .run(move |conn| {
                let due: Option<i64> = conn.query_row(
                    "SELECT min(due_at) FROM inbound_events WHERE state = 'retry' AND due_at > ?1",
                    [after as i64],
                    |r| r.get(0),
                )?;
                Ok(due.map(|due| due as u64))
            })
            .await
    }

    /// Rows in `state`, oldest first; for `retry` only the ones due by `now`.
    pub(crate) async fn pending(&self, state: &'static str, now: u64) -> Result<Vec<Pending>> {
        self.db
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT event_id, room_id FROM inbound_events
                     WHERE state = ?1 AND (due_at IS NULL OR due_at <= ?2)
                     ORDER BY seen_at, rowid",
                )?;
                let rows = statement
                    .query_map(params![state, now as i64], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows
                    .into_iter()
                    .filter_map(|(event, room)| {
                        Some(Pending {
                            event_id: event.try_into().ok()?,
                            room_id: room.try_into().ok()?,
                        })
                    })
                    .collect())
            })
            .await
    }

    /// Undecrypted rows waiting for `session` in `room`.
    pub(crate) async fn waiting_for(
        &self,
        room: &OwnedRoomId,
        session: &str,
    ) -> Result<Vec<Pending>> {
        let (room, session) = (room.to_string(), session.to_owned());
        self.db
            .run(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT event_id FROM inbound_events
                     WHERE state = 'undecrypted' AND room_id = ?1 AND session_id = ?2
                     ORDER BY seen_at, rowid",
                )?;
                let rows = statement
                    .query_map(params![room, session], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let room: OwnedRoomId = room.try_into()?;
                Ok(rows
                    .into_iter()
                    .filter_map(|event| {
                        Some(Pending {
                            event_id: event.try_into().ok()?,
                            room_id: room.clone(),
                        })
                    })
                    .collect())
            })
            .await
    }

    /// Whether `event` is in the ledger in any state.
    pub(crate) async fn knows(&self, event: &OwnedEventId) -> Result<bool> {
        let event = event.to_string();
        self.db
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM inbound_events WHERE event_id = ?1",
                        [&event],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await
    }

    /// Undecrypted rows seen before `cutoff` expire; finished rows seen before `forget` go.
    /// Returns the undecrypted rows still waiting.
    pub(crate) async fn tidy(&self, cutoff: u64, forget: u64) -> Result<u64> {
        let expire =
            self.finishing("state = 'expired'") + " WHERE state = 'undecrypted' AND seen_at < ?1";
        self.db
            .run(move |conn| {
                let expired = conn.execute(&expire, [cutoff as i64])?;
                if expired > 0 {
                    tracing::info!(expired, "Events that never became readable are given up");
                }
                conn.execute(
                    "DELETE FROM inbound_events
                     WHERE state IN ('done', 'expired') AND seen_at < ?1",
                    [forget as i64],
                )?;
                let waiting: i64 = conn.query_row(
                    "SELECT count(*) FROM inbound_events WHERE state = 'undecrypted'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(waiting as u64)
            })
            .await
    }

    /// The state of `event`, for tests.
    #[cfg(test)]
    pub(crate) async fn state(&self, event: &OwnedEventId) -> Option<String> {
        let event = event.to_string();
        self.db
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT state FROM inbound_events WHERE event_id = ?1",
                        [&event],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await
            .unwrap()
    }

    /// What the row of `event` holds besides its state, for tests: room, sending time, key
    /// session, when it was seen.
    #[cfg(test)]
    pub(crate) async fn row(
        &self,
        event: &OwnedEventId,
    ) -> Option<(String, Option<i64>, Option<String>, i64)> {
        let event = event.to_string();
        self.db
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT room_id, sent_at, session_id, seen_at FROM inbound_events
                         WHERE event_id = ?1",
                        [&event],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?)
            })
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{owned_event_id, owned_room_id};

    #[tokio::test]
    async fn an_event_is_taken_once_whatever_way_it_comes_again() {
        let ledger = Ledger::memory();
        let (event, room) = (owned_event_id!("$a"), owned_room_id!("!r:example.org"));
        assert_eq!(
            ledger
                .claim(&event, &room, None, Origin::Live, 10)
                .await
                .unwrap(),
            Claim::Take
        );
        for origin in [
            Origin::Live,
            Origin::Recovered,
            Origin::LateDecrypted,
            Origin::Retry,
        ] {
            assert_eq!(
                ledger.claim(&event, &room, None, origin, 11).await.unwrap(),
                Claim::Seen,
                "{origin:?} while queued"
            );
        }
        ledger.done(&event).await.unwrap();
        assert_eq!(
            ledger
                .claim(&event, &room, None, Origin::Resumed, 12)
                .await
                .unwrap(),
            Claim::Seen
        );
    }

    #[tokio::test]
    async fn an_unfinished_event_is_resumed_a_few_times_then_given_up() {
        let ledger = Ledger::memory();
        let (event, room) = (owned_event_id!("$a"), owned_room_id!("!r:example.org"));
        ledger
            .claim(&event, &room, None, Origin::Live, 10)
            .await
            .unwrap();
        assert_eq!(ledger.pending("queued", 0).await.unwrap().len(), 1);
        for _ in 0..MAX_TRIES {
            assert_eq!(
                ledger
                    .claim(&event, &room, None, Origin::Resumed, 11)
                    .await
                    .unwrap(),
                Claim::Take
            );
        }
        assert_eq!(
            ledger
                .claim(&event, &room, None, Origin::Resumed, 11)
                .await
                .unwrap(),
            Claim::Seen
        );
        assert_eq!(ledger.state(&event).await.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn an_undecrypted_event_waits_is_taken_when_readable_or_expires() {
        let ledger = Ledger::memory();
        let room = owned_room_id!("!r:example.org");
        let (late, never) = (owned_event_id!("$late"), owned_event_id!("$never"));
        assert!(ledger
            .undecrypted(&late, &room, Some("s1"), None, 100)
            .await
            .unwrap());
        assert!(!ledger
            .undecrypted(&late, &room, Some("s1"), None, 101)
            .await
            .unwrap());
        ledger
            .undecrypted(&never, &room, Some("s2"), None, 100)
            .await
            .unwrap();
        assert_eq!(ledger.waiting_for(&room, "s1").await.unwrap().len(), 1);
        assert_eq!(
            ledger
                .claim(&late, &room, None, Origin::LateDecrypted, 700)
                .await
                .unwrap(),
            Claim::Take
        );
        assert_eq!(ledger.tidy(150, 0).await.unwrap(), 0);
        assert_eq!(ledger.state(&never).await.as_deref(), Some("expired"));
        assert_eq!(
            ledger
                .claim(&never, &room, None, Origin::Recovered, 800)
                .await
                .unwrap(),
            Claim::Seen
        );
    }

    #[tokio::test]
    async fn the_ledger_keeps_its_first_start_and_what_was_handled_before_it() {
        let ledger = Ledger::memory();
        assert_eq!(ledger.created_at(100).await.unwrap(), 100);
        assert_eq!(
            ledger.created_at(200).await.unwrap(),
            100,
            "the first start stays"
        );
        let (old, room) = (owned_event_id!("$old"), owned_room_id!("!r:example.org"));
        assert_eq!(
            ledger
                .handled_before(vec![(old.clone(), None)], 100)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            ledger
                .handled_before(vec![(old.clone(), Some(50))], 101)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            ledger.row(&old).await.unwrap().3,
            100,
            "seen when first taken"
        );
        let dated = owned_event_id!("$dated");
        ledger
            .handled_before(vec![(dated.clone(), Some(40))], 100)
            .await
            .unwrap();
        assert_eq!(
            ledger.row(&dated).await.unwrap().3,
            40,
            "seen when the register says"
        );
        assert_eq!(
            ledger
                .claim(&old, &room, None, Origin::Recovered, 300)
                .await
                .unwrap(),
            Claim::Seen
        );
    }

    #[tokio::test]
    async fn a_retry_comes_when_due_and_ends_after_its_tries() {
        let ledger = Ledger::memory();
        let (event, room) = (owned_event_id!("$a"), owned_room_id!("!r:example.org"));
        ledger
            .claim(&event, &room, None, Origin::Live, 10)
            .await
            .unwrap();
        assert!(ledger.retry(&event, 50, 3).await.unwrap());
        assert_eq!(ledger.next_due(10).await.unwrap(), Some(50));
        assert_eq!(
            ledger.next_due(50).await.unwrap(),
            None,
            "only what is later"
        );
        assert!(ledger.pending("retry", 49).await.unwrap().is_empty());
        assert_eq!(ledger.pending("retry", 50).await.unwrap().len(), 1);
        assert_eq!(
            ledger
                .claim(&event, &room, None, Origin::Retry, 50)
                .await
                .unwrap(),
            Claim::Take
        );
        assert!(ledger.retry(&event, 60, 3).await.unwrap());
        ledger
            .claim(&event, &room, None, Origin::Retry, 60)
            .await
            .unwrap();
        assert!(
            !ledger.retry(&event, 70, 3).await.unwrap(),
            "three tries in all"
        );
        assert_eq!(ledger.state(&event).await.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_ledger_of_ids_forgets_where_and_when_once_an_event_is_finished() {
        let room = owned_room_id!("!r:example.org");
        let (done, given_up, expired) = (
            owned_event_id!("$done"),
            owned_event_id!("$given-up"),
            owned_event_id!("$expired"),
        );
        for (ledger, ids_only) in [(Ledger::memory(), false), (Ledger::memory_ids_only(), true)] {
            for event in [&done, &given_up] {
                ledger
                    .claim(event, &room, Some(5), Origin::Live, 10)
                    .await
                    .unwrap();
            }
            ledger
                .undecrypted(&expired, &room, Some("s1"), Some(5), 10)
                .await
                .unwrap();
            assert_eq!(
                ledger.row(&done).await.unwrap(),
                (room.to_string(), Some(5), None, 10),
                "while it is handled the room is needed"
            );
            ledger.done(&done).await.unwrap();
            assert!(!ledger.retry(&given_up, 50, 1).await.unwrap());
            ledger.tidy(11, 0).await.unwrap();
            assert_eq!(ledger.state(&expired).await.as_deref(), Some("expired"));
            for event in [&done, &given_up, &expired] {
                let (room_id, sent, session, seen) = ledger.row(event).await.unwrap();
                if ids_only {
                    assert_eq!(
                        (room_id.as_str(), sent, session),
                        ("", None, None),
                        "{event}"
                    );
                } else {
                    assert_eq!(room_id, room.as_str(), "{event}");
                    assert_eq!(sent, Some(5), "{event}");
                }
                assert_eq!(seen, 10, "{event}: when it was seen stays");
            }
            assert_eq!(
                ledger
                    .claim(&done, &room, Some(5), Origin::Live, 20)
                    .await
                    .unwrap(),
                Claim::Seen,
                "still known by its ID"
            );
            ledger.tidy(11, 11).await.unwrap();
            assert_eq!(ledger.state(&done).await, None, "gone after its time");
        }
    }
}
