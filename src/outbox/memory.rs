//! The outbox in memory: nothing on disk. What waits goes on going while the bot runs (a
//! homeserver that is away) and is lost with a restart, so it suits sends the bot makes again
//! from its own state after a start (a screen it shows again, a countdown's next tick).

use std::sync::Mutex;

use anyhow::Result;

use super::{Row, State, Store};

/// Rows in memory, in queue order.
#[derive(Debug, Default)]
pub struct MemoryStore {
    rows: Mutex<(u64, Vec<Row>)>,
}

impl MemoryStore {
    fn with<T>(&self, f: impl FnOnce(&mut u64, &mut Vec<Row>) -> T) -> T {
        let mut guard = self.rows.lock().unwrap_or_else(|p| p.into_inner());
        let (next, rows) = &mut *guard;
        f(next, rows)
    }
}

impl Store for MemoryStore {
    fn insert(&self, mut row: Row) -> Result<Option<u64>> {
        Ok(self.with(|next, rows| {
            if rows.iter().any(|r| r.key == row.key) {
                return None;
            }
            *next += 1;
            row.id = *next;
            rows.push(row);
            Some(*next)
        }))
    }

    fn rows(&self, states: &[State]) -> Result<Vec<Row>> {
        Ok(self.with(|_, rows| {
            rows.iter()
                .filter(|r| states.contains(&r.state))
                .cloned()
                .collect()
        }))
    }

    fn update(&self, row: &Row) -> Result<()> {
        self.with(|_, rows| {
            if let Some(existing) = rows.iter_mut().find(|r| r.id == row.id) {
                *existing = row.clone();
            }
        });
        Ok(())
    }

    fn remove(&self, ids: &[u64]) -> Result<()> {
        self.with(|_, rows| rows.retain(|r| !ids.contains(&r.id)));
        Ok(())
    }

    fn modify(&self, key: &str, f: &mut dyn FnMut(&mut Row) -> bool) -> Result<Option<Row>> {
        Ok(self.with(|_, rows| {
            let row = rows.iter_mut().find(|r| r.key == key)?;
            f(row);
            Some(row.clone())
        }))
    }

    fn claim(&self, id: u64) -> Result<Option<Row>> {
        Ok(self.with(|_, rows| {
            let row = rows.iter_mut().find(|r| r.id == id && r.state.is_open())?;
            row.state = State::Sending;
            Some(row.clone())
        }))
    }
}
