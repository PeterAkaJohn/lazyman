//! Daemon bookkeeping. The specs live in the target repo (git is the database for
//! anything a human reviews); this is only what lazyman needs to resume after a restart.
//!
//! Losing this file costs a re-poll, not data.

use std::sync::Mutex;

use lazyman_core::World;
use rusqlite::Connection;

use crate::R;

/// rusqlite is blocking, which makes this the only `spawn_blocking` site in the program
/// (docs/plans/00-architecture.md). Everything else reaches the OS through tokio::process.
pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &str) -> R<Store> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY CHECK (id = 1), json TEXT NOT NULL);",
        )?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    /// ponytail: whole-world snapshot per Persist, single row. Ceiling is low thousands
    /// of issues; switch to per-issue rows when a snapshot stops being a few kilobytes.
    ///
    /// synchronous=FULL above is not negotiable: the crash-recovery guarantee the
    /// simulator verifies assumes a persisted snapshot actually reached the disk.
    pub fn save(&self, w: &World) -> R<()> {
        let json = serde_json::to_string(w)?;
        self.conn
            .lock()
            .unwrap()
            .execute("INSERT OR REPLACE INTO state (id, json) VALUES (1, ?1)", [json])?;
        Ok(())
    }

    pub fn load(&self) -> R<Option<World>> {
        let conn = self.conn.lock().unwrap();
        let mut q = conn.prepare("SELECT json FROM state WHERE id = 1")?;
        let mut rows = q.query([])?;
        match rows.next()? {
            Some(row) => Ok(Some(serde_json::from_str(&row.get::<_, String>(0)?)?)),
            None => Ok(None),
        }
    }
}
