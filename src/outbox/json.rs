//! The outbox in one JSON file, for bots without a database: every change rewrites the file
//! atomically (temporary file, fsync, rename), so a stop leaves the old or the new version.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::{Row, State, Store};

/// The file's format version.
const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    next_id: u64,
    rows: Vec<Row>,
}

/// The outbox in `path` ([`JsonStore::open`]).
#[derive(Debug)]
pub struct JsonStore {
    path: PathBuf,
    file: Mutex<File>,
}

impl JsonStore {
    /// The store in `path`, empty when there is no file. A file that does not parse, or of a
    /// newer version, is an error: its rows are messages still to go out, not a cache.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let file = match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let file: File = serde_json::from_str(&raw)
                    .with_context(|| format!("Parsing the outbox {}", path.display()))?;
                if file.version > VERSION {
                    bail!(
                        "The outbox {} is of version {}, newer than this bot ({VERSION})",
                        path.display(),
                        file.version
                    );
                }
                file
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File {
                version: VERSION,
                next_id: 1,
                rows: Vec::new(),
            },
            Err(e) => {
                return Err(e).with_context(|| format!("Reading the outbox {}", path.display()))
            }
        };
        Ok(Self {
            path,
            file: Mutex::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn change<T>(&self, f: impl FnOnce(&mut File) -> T) -> Result<T> {
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        let before = serde_json::to_value(&*file)?;
        let result = f(&mut file);
        if serde_json::to_value(&*file)? != before {
            if let Err(e) = crate::persist::save_json_atomic_blocking(&self.path, &*file) {
                // what is on disk stays the truth: undo in memory too
                *file = serde_json::from_value(before)?;
                return Err(e);
            }
        }
        Ok(result)
    }
}

impl Store for JsonStore {
    fn insert(&self, mut row: Row) -> Result<Option<u64>> {
        self.change(|file| {
            if file.rows.iter().any(|r| r.key == row.key) {
                return None;
            }
            row.id = file.next_id.max(1);
            file.next_id = row.id + 1;
            let id = row.id;
            file.rows.push(row);
            Some(id)
        })
    }

    fn rows(&self, states: &[State]) -> Result<Vec<Row>> {
        let file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        Ok(file
            .rows
            .iter()
            .filter(|r| states.contains(&r.state))
            .cloned()
            .collect())
    }

    fn update(&self, row: &Row) -> Result<()> {
        self.change(|file| {
            if let Some(existing) = file.rows.iter_mut().find(|r| r.id == row.id) {
                *existing = row.clone();
            }
        })
    }

    fn remove(&self, ids: &[u64]) -> Result<()> {
        self.change(|file| file.rows.retain(|r| !ids.contains(&r.id)))
    }

    fn modify(&self, key: &str, f: &mut dyn FnMut(&mut Row) -> bool) -> Result<Option<Row>> {
        self.change(|file| {
            let row = file.rows.iter_mut().find(|r| r.key == key)?;
            f(row);
            Some(row.clone())
        })
    }

    fn claim(&self, id: u64) -> Result<Option<Row>> {
        self.change(|file| {
            let row = file
                .rows
                .iter_mut()
                .find(|r| r.id == id && r.state.is_open())?;
            row.state = State::Sending;
            Some(row.clone())
        })
    }
}
