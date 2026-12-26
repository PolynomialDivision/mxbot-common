//! Which shares a bot's messages show, in its database. A row is the gate's ID of a share, the
//! message's key, which content of the message it was made for and when it ends.

use anyhow::Result;
use matrix_sdk::ruma::{EventId, RoomId};
use rusqlite::{params, OptionalExtension};

use crate::sqlite::Db;

/// The tables, for the bot's migrations.
pub const SCHEMA: &str = "
CREATE TABLE mxbot_shares (
    id      TEXT PRIMARY KEY,
    -- the bot's key of the message, and which content of it shows the share
    message TEXT NOT NULL,
    version TEXT NOT NULL,
    -- Unix seconds
    ends    INTEGER NOT NULL,
    -- nothing shows it any more: to be ended at the gate
    ending  INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX mxbot_shares_message ON mxbot_shares (message);
-- where the messages with shares are
CREATE TABLE mxbot_share_events (
    event   TEXT NOT NULL,
    room    TEXT NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY (event, room)
);
";

#[derive(Clone)]
pub(super) struct Register {
    db: Db,
}

impl Register {
    pub fn new(db: &Db) -> Self {
        Self { db: db.clone() }
    }

    /// `shares` (ID and end) are made for `version` of `message`; those it has stay.
    pub async fn add(
        &self,
        message: &str,
        version: &str,
        shares: Vec<(String, i64)>,
    ) -> Result<()> {
        let (message, version) = (message.to_owned(), version.to_owned());
        self.db
            .run(move |conn| {
                let tx = conn.transaction()?;
                for (id, ends) in shares {
                    tx.execute(
                        "INSERT INTO mxbot_shares (id, message, version, ends) VALUES (?1, ?2, ?3, ?4)",
                        params![id, message, version, ends],
                    )?;
                }
                Ok(tx.commit()?)
            })
            .await
    }

    /// `message` is `event` in `room`; not kept for a message without shares.
    pub async fn shown_at(&self, message: &str, room: &RoomId, event: &EventId) -> Result<()> {
        let (message, room, event) = (message.to_owned(), room.to_string(), event.to_string());
        self.db
            .run(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO mxbot_share_events (event, room, message)
                     SELECT ?1, ?2, ?3
                     WHERE EXISTS (SELECT 1 FROM mxbot_shares WHERE message = ?3 AND ending = 0)",
                    params![event, room, message],
                )?;
                Ok(())
            })
            .await
    }

    /// The message that is `event` in `room`.
    pub async fn message_at(&self, room: &RoomId, event: &EventId) -> Result<Option<String>> {
        let (room, event) = (room.to_string(), event.to_string());
        self.db
            .run(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT message FROM mxbot_share_events WHERE event = ?1 AND room = ?2",
                        [event, room],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await
    }

    /// The shares of `message` are shown no more, but for those of the version `but`: marked to
    /// be ended. Their IDs, with those marked before.
    pub async fn not_shown(&self, message: &str, but: Option<&str>) -> Result<Vec<String>> {
        let (message, but) = (message.to_owned(), but.map(str::to_owned));
        self.db
            .run(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "UPDATE mxbot_shares SET ending = 1
                     WHERE message = ?1 AND (?2 IS NULL OR version <> ?2)",
                    params![message, but],
                )?;
                let ids = tx
                    .prepare("SELECT id FROM mxbot_shares WHERE message = ?1 AND ending = 1")?
                    .query_map([&message], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                forget_events(&tx)?;
                tx.commit()?;
                Ok(ids)
            })
            .await
    }

    /// The shares still to be ended, the ones with the longest time left first.
    pub async fn to_end(&self) -> Result<Vec<String>> {
        self.db
            .run(|conn| {
                let ids = conn
                    .prepare("SELECT id FROM mxbot_shares WHERE ending = 1 ORDER BY ends DESC")?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
            .await
    }

    /// The shares `ids` are ended.
    pub async fn forget(&self, ids: Vec<String>) -> Result<()> {
        self.db
            .run(move |conn| {
                for id in ids {
                    conn.execute("DELETE FROM mxbot_shares WHERE id = ?1", [id])?;
                }
                Ok(())
            })
            .await
    }

    /// Forget the shares that ended by themselves before `now` (Unix seconds).
    pub async fn forget_old(&self, now: i64) -> Result<()> {
        self.db
            .run(move |conn| {
                conn.execute("DELETE FROM mxbot_shares WHERE ends <= ?1", [now])?;
                Ok(forget_events(conn)?)
            })
            .await
    }
}

/// Forget where messages are that have no shares (any more).
fn forget_events(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM mxbot_share_events
         WHERE message NOT IN (SELECT message FROM mxbot_shares WHERE ending = 0)",
        [],
    )
    .map(|_| ())
}
