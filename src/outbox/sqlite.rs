//! The outbox as a table of the bot's database ([`crate::sqlite`]).
//!
//! The bot adds [`SCHEMA`] as its next numbered migration. [`enqueue`] writes a row with the
//! caller's connection, so inside the transaction that decided the send: the decision and
//! the message are saved together or not at all. After the commit the bot calls
//! [`super::Outbox::wake`]. A message with a file goes through [`super::Outbox::enqueue`].
//! [`replace`], [`cancel`] and [`ack`] work in the caller's transaction too, so a bot changes
//! its own table (keyed by the row's `dedup_key`) and the row together.

use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::{
    ack_in, cancel_in, change_of, replace_in, unix_now, Change, Outgoing, Row, State, Store,
};
use crate::sqlite::Db;

/// The table, for the bot's migrations (named so it does not meet a bot's own `outbox`).
pub const SCHEMA: &str = "
CREATE TABLE mxbot_outbox (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    dedup_key   TEXT NOT NULL UNIQUE,
    room_id     TEXT NOT NULL,
    event_type  TEXT NOT NULL,
    content     TEXT,
    file        TEXT,
    txn_id      TEXT NOT NULL,
    state       TEXT NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    next_try_at INTEGER NOT NULL,
    done_at     INTEGER,
    event_id    TEXT,
    last_error  TEXT,
    meta        TEXT,
    grp         TEXT,
    follow_up   INTEGER NOT NULL DEFAULT 0,
    acked       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX mxbot_outbox_open ON mxbot_outbox (state, id);
CREATE INDEX mxbot_outbox_group ON mxbot_outbox (grp);
";

/// Queue `outgoing` with `conn` (a transaction of the caller's): whether it is new. A file
/// is refused here.
pub fn enqueue(conn: &Connection, outgoing: &Outgoing) -> Result<bool> {
    if outgoing.file.is_some() {
        bail!("a message with a file goes through Outbox::enqueue");
    }
    Ok(insert(conn, &outgoing.row(unix_now(), None))?.is_some())
}

fn insert(conn: &Connection, row: &Row) -> Result<Option<u64>> {
    if row.of.is_some() {
        // the table has no column for it (yet): a bot that needs it uses the JSON store
        bail!("an edit or a redaction of another row is not kept in the SQLite outbox");
    }
    let added = conn.execute(
        "INSERT OR IGNORE INTO mxbot_outbox (dedup_key, room_id, event_type, content, file, txn_id,
             state, attempts, created_at, next_try_at, done_at, event_id, last_error, meta, grp,
             follow_up, acked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            row.key,
            row.room.as_str(),
            row.event_type,
            row.content.as_ref().map(|c| c.to_string()),
            row.file.as_ref().map(serde_json::to_string).transpose()?,
            row.txn.as_str(),
            row.state.as_str(),
            row.attempts,
            row.created_at as i64,
            row.next_try_at as i64,
            row.done_at.map(|t| t as i64),
            row.event_id.as_ref().map(|e| e.as_str()),
            row.last_error,
            (!row.meta.is_null()).then(|| row.meta.to_string()),
            row.group,
            row.follow_up,
            row.acked,
        ],
    )?;
    Ok((added == 1).then(|| conn.last_insert_rowid() as u64))
}

const COLUMNS: &str = "id, dedup_key, room_id, event_type, content, file, txn_id, state, attempts,
    created_at, next_try_at, done_at, event_id, last_error, meta, grp, follow_up, acked";

fn json<T: serde::de::DeserializeOwned>(text: Option<String>) -> Option<T> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    let state: String = r.get(7)?;
    Ok(Row {
        id: r.get::<_, i64>(0)? as u64,
        key: r.get(1)?,
        room: r.get::<_, String>(2)?.try_into().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })?,
        event_type: r.get(3)?,
        content: json(r.get(4)?),
        file: json(r.get(5)?),
        txn: r.get::<_, String>(6)?.into(),
        state: State::parse(&state).unwrap_or(State::Failed),
        attempts: r.get(8)?,
        created_at: r.get::<_, i64>(9)? as u64,
        next_try_at: r.get::<_, i64>(10)? as u64,
        done_at: r.get::<_, Option<i64>>(11)?.map(|t| t as u64),
        event_id: r
            .get::<_, Option<String>>(12)?
            .and_then(|e| e.try_into().ok()),
        last_error: r.get(13)?,
        meta: json(r.get(14)?).unwrap_or_default(),
        group: r.get(15)?,
        follow_up: r.get(16)?,
        acked: r.get(17)?,
        of: None,
    })
}

/// The rows of `conn` in `states`, in ID order.
pub fn rows(conn: &Connection, states: &[State]) -> Result<Vec<Row>> {
    let list: Vec<String> = states.iter().map(|s| format!("'{}'", s.as_str())).collect();
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM mxbot_outbox WHERE state IN ({}) ORDER BY id",
        list.join(", ")
    ))?;
    let rows = stmt.query_map([], row)?.collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The row of `key`, if there is one.
pub fn by_key(conn: &Connection, key: &str) -> Result<Option<Row>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM mxbot_outbox WHERE dedup_key = ?1"),
            [key],
            row,
        )
        .optional()?)
}

fn update(conn: &Connection, row: &Row) -> Result<()> {
    conn.execute(
        "UPDATE mxbot_outbox SET event_type = ?2, content = ?3, file = ?4, state = ?5,
             attempts = ?6, next_try_at = ?7, done_at = ?8, event_id = ?9, last_error = ?10,
             meta = ?11, acked = ?12
         WHERE id = ?1",
        params![
            row.id as i64,
            row.event_type,
            row.content.as_ref().map(|c| c.to_string()),
            row.file.as_ref().map(serde_json::to_string).transpose()?,
            row.state.as_str(),
            row.attempts,
            row.next_try_at as i64,
            row.done_at.map(|t| t as i64),
            row.event_id.as_ref().map(|e| e.as_str()),
            row.last_error,
            (!row.meta.is_null()).then(|| row.meta.to_string()),
            row.acked,
        ],
    )?;
    Ok(())
}

/// The row of `key` changed by `f` when it says so, with `conn`: as it is then.
fn modify(
    conn: &Connection,
    key: &str,
    f: &mut dyn FnMut(&mut Row) -> bool,
) -> Result<Option<Row>> {
    let Some(mut row) = by_key(conn, key)? else {
        return Ok(None);
    };
    if f(&mut row) {
        update(conn, &row)?;
    }
    Ok(Some(row))
}

fn change(conn: &Connection, key: &str, mut f: impl FnMut(&mut Row) -> bool) -> Result<Change> {
    let mut made = false;
    let row = modify(conn, key, &mut |row| {
        made = f(row);
        made
    })?;
    Ok(change_of(row, made))
}

/// [`super::Outbox::replace`] with `conn` (a transaction of the caller's).
pub fn replace(conn: &Connection, with: &Outgoing) -> Result<Change> {
    if with.file.is_some() {
        bail!("a file is not replaced in a waiting row");
    }
    change(conn, &with.key, |row| replace_in(row, with))
}

/// [`super::Outbox::cancel`] with `conn`.
pub fn cancel(conn: &Connection, key: &str) -> Result<Change> {
    change(conn, key, cancel_in)
}

/// [`super::Outbox::ack`] with `conn`: in the transaction that saved what the follow-up did.
pub fn ack(conn: &Connection, key: &str) -> Result<bool> {
    let row = modify(conn, key, &mut ack_in)?;
    Ok(row.is_some_and(|r| r.state == State::Sent && r.follow_up && r.acked))
}

/// The outbox in the bot's database.
#[derive(Clone)]
pub struct SqliteStore(pub Db);

impl Store for SqliteStore {
    fn insert(&self, row: Row) -> Result<Option<u64>> {
        self.0.with(|c| insert(c, &row))
    }

    fn rows(&self, states: &[State]) -> Result<Vec<Row>> {
        self.0.with(|c| rows(c, states))
    }

    fn update(&self, row: &Row) -> Result<()> {
        self.0.with(|c| update(c, row))
    }

    fn remove(&self, ids: &[u64]) -> Result<()> {
        self.0.with(|c| {
            let tx = c.transaction()?;
            for id in ids {
                tx.execute("DELETE FROM mxbot_outbox WHERE id = ?1", [*id as i64])?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    fn modify(&self, key: &str, f: &mut dyn FnMut(&mut Row) -> bool) -> Result<Option<Row>> {
        self.0.with(|c| modify(c, key, f))
    }

    fn claim(&self, id: u64) -> Result<Option<Row>> {
        self.0.with(|c| {
            let claimed = c.execute(
                "UPDATE mxbot_outbox SET state = 'sending'
                 WHERE id = ?1 AND state IN ('pending', 'sending')",
                [id as i64],
            )?;
            if claimed == 0 {
                return Ok(None);
            }
            Ok(c.query_row(
                &format!("SELECT {COLUMNS} FROM mxbot_outbox WHERE id = ?1"),
                [id as i64],
                row,
            )
            .optional()?)
        })
    }
}
