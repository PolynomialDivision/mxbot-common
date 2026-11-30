//! A ledger in the bot's SQLite database: a table of its own or one it has had for this
//! ([`Table`], [`SqliteStore`]), or the sent rows of its outbox ([`sent_in`]). Every function
//! takes the connection, so it works inside the caller's transaction and with whatever
//! wrapper the bot keeps its connection in.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId};
use rusqlite::{params, Connection};

use super::{of_source, part_of, Entry, Store};

/// A table that holds a ledger, by its columns: the source's key, the room, the event, when it
/// was recorded (Unix seconds) and, when a source may have several messages in a room, the part
/// (without: one message per source, the part is `""`). The bot creates it in its migrations,
/// with a unique key on the source (and room and part, with a part column).
#[derive(Clone, Copy, Debug)]
pub struct Table {
    pub name: &'static str,
    pub source: &'static str,
    pub room: &'static str,
    pub event: &'static str,
    pub created: &'static str,
    pub part: Option<&'static str>,
    /// Rows older than this go when one is recorded.
    pub keep: Option<Duration>,
    /// At most this many rows are kept (the newest), checked when one is recorded.
    pub max_rows: Option<usize>,
}

impl Table {
    /// The table `name` with these columns, one message per source, kept for good.
    pub const fn new(
        name: &'static str,
        source: &'static str,
        room: &'static str,
        event: &'static str,
        created: &'static str,
    ) -> Self {
        Self {
            name,
            source,
            room,
            event,
            created,
            part: None,
            keep: None,
            max_rows: None,
        }
    }

    /// Several messages per source and room, told apart by the column `part`.
    pub const fn part(mut self, column: &'static str) -> Self {
        self.part = Some(column);
        self
    }

    /// Rows older than `keep` go.
    pub const fn keep(mut self, keep: Duration) -> Self {
        self.keep = Some(keep);
        self
    }

    /// At most `rows` rows stay.
    pub const fn max_rows(mut self, rows: usize) -> Self {
        self.max_rows = Some(rows);
        self
    }

    /// What `conn` holds for `source`, oldest first.
    pub fn entries(&self, conn: &Connection, source: &str) -> Result<Vec<Entry>> {
        let part = self.part.unwrap_or("''");
        let mut stmt = conn.prepare(&format!(
            "SELECT {room}, {part}, {event} FROM {name} WHERE {source} = ?1 ORDER BY {created}, rowid",
            room = self.room,
            event = self.event,
            name = self.name,
            source = self.source,
            created = self.created,
        ))?;
        let rows = stmt
            .query_map([source], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(room, part, event)| {
                Some(Entry {
                    room: OwnedRoomId::try_from(room).ok()?,
                    part,
                    event: OwnedEventId::try_from(event).ok()?,
                })
            })
            .collect())
    }

    /// Record `entry` for `source` with `conn`, then drop what is past [`Self::keep`] and
    /// [`Self::max_rows`].
    pub fn record(&self, conn: &Connection, source: &str, entry: &Entry) -> Result<()> {
        let now = crate::outbox::unix_now() as i64;
        let Table {
            name,
            source: source_column,
            room,
            event,
            created,
            ..
        } = *self;
        match self.part {
            Some(part) => conn.execute(
                &format!(
                    "INSERT INTO {name} ({source_column}, {room}, {part}, {event}, {created})
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT ({source_column}, {room}, {part}) DO UPDATE SET {event} = excluded.{event}"
                ),
                params![source, entry.room.as_str(), entry.part, entry.event.as_str(), now],
            )?,
            None => conn.execute(
                &format!(
                    "INSERT INTO {name} ({source_column}, {room}, {event}, {created})
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT ({source_column}) DO UPDATE SET {event} = excluded.{event}"
                ),
                params![source, entry.room.as_str(), entry.event.as_str(), now],
            )?,
        };
        if let Some(keep) = self.keep {
            conn.execute(
                &format!("DELETE FROM {name} WHERE {created} < ?1"),
                [now - keep.as_secs() as i64],
            )?;
        }
        if let Some(rows) = self.max_rows {
            conn.execute(
                &format!(
                    "DELETE FROM {name} WHERE rowid NOT IN (
                         SELECT rowid FROM {name} ORDER BY {created} DESC, rowid DESC LIMIT ?1)"
                ),
                [rows as i64],
            )?;
        }
        Ok(())
    }

    /// Forget `source` with `conn`.
    pub fn forget(&self, conn: &Connection, source: &str) -> Result<()> {
        conn.execute(
            &format!("DELETE FROM {} WHERE {} = ?1", self.name, self.source),
            [source],
        )?;
        Ok(())
    }
}

/// A ledger in [`Table`] of the database behind `conn` (the bot's connection, shared with
/// what else the bot does with it).
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    table: Table,
}

impl SqliteStore {
    pub fn new(conn: Arc<Mutex<Connection>>, table: Table) -> Self {
        Self { conn, table }
    }

    /// In `table` of `db`.
    pub fn on(db: &crate::sqlite::Db, table: Table) -> Self {
        Self::new(db.shared(), table)
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        f(&conn)
    }
}

impl Store for SqliteStore {
    fn entries(&self, source: &str) -> Result<Vec<Entry>> {
        self.with(|conn| self.table.entries(conn, source))
    }

    fn record(&self, source: &str, entry: &Entry) -> Result<()> {
        self.with(|conn| self.table.record(conn, source, entry))
    }

    fn forget(&self, source: &str) -> Result<()> {
        self.with(|conn| self.table.forget(conn, source))
    }
}

/// The entries of `source` that the outbox in the database behind `conn` holds
/// ([`crate::outbox::sqlite`]): its sent rows in the group `source` or keyed `"{source}:…"`,
/// newest last. For a bot that looks them up inside a transaction of its own.
pub fn sent_in(conn: &Connection, source: &str) -> Result<Vec<Entry>> {
    // keys from "{source}:" up to "{source};" (':' + 1): the unique index finds them
    let (from, to) = (format!("{source}:"), format!("{source};"));
    let mut stmt = conn.prepare(
        "SELECT dedup_key, grp, room_id, event_id FROM mxbot_outbox
         WHERE state = 'sent' AND event_id IS NOT NULL
           AND (grp = ?1 OR (dedup_key >= ?2 AND dedup_key < ?3))
         ORDER BY done_at, id",
    )?;
    let rows = stmt
        .query_map(params![source, from, to], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(key, group, _, _)| of_source(key, group.as_deref(), source))
        .filter_map(|(key, _, room, event)| {
            let room = OwnedRoomId::try_from(room).ok()?;
            Some(Entry {
                part: part_of(&key, source, &room),
                room,
                event: OwnedEventId::try_from(event).ok()?,
            })
        })
        .collect())
}
