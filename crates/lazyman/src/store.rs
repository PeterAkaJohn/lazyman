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
             CREATE TABLE IF NOT EXISTS state (id INTEGER PRIMARY KEY CHECK (id = 1), json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS audit (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 ts INTEGER NOT NULL, issue INTEGER NOT NULL,
                 who TEXT NOT NULL, note TEXT NOT NULL);",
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

    /// Text produced by one step that a later step needs: `spec:{n}` from triage,
    /// `pr:{n}` from solve.
    ///
    /// The spec cannot simply stay in the clone between steps: every `refresh()` does a
    /// `git clean -qfdx`, which is deliberate — triage must judge the repo as it is, not
    /// as the last session left it — and that wipes `.lazyman/`. So it is bookkeeping
    /// here, and becomes a reviewable artifact when solve commits it to the branch.
    ///
    /// One kv table rather than one table per kind: the schema stops changing every time
    /// a step needs to hand something forward.
    pub fn put(&self, key: &str, value: &str) -> R<()> {
        self.conn.lock().unwrap().execute(
            "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> R<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut q = conn.prepare("SELECT v FROM kv WHERE k = ?1")?;
        let mut rows = q.query(rusqlite::params![key])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
    }

    /// Who changed what, and when.
    ///
    /// Append-only and never read by the state machine — this exists so that when a
    /// requirement changes under a developer mid-solve, there is a record of who did it
    /// and what it was before. Editing requirements without that is how the argument on
    /// day 40 becomes unresolvable.
    pub fn audit(&self, ts: u64, issue: u64, who: &str, note: &str) -> R<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO audit (ts, issue, who, note) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![ts as i64, issue as i64, who, note],
        )?;
        Ok(())
    }

    pub fn audit_tail(&self, limit: usize) -> R<Vec<serde_json::Value>> {
        let conn = self.conn.lock().unwrap();
        let mut q = conn
            .prepare("SELECT ts, issue, who, note FROM audit ORDER BY id DESC LIMIT ?1")?;
        let rows = q.query_map(rusqlite::params![limit as i64], |r| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?,
                "issue": r.get::<_, i64>(1)?,
                "who": r.get::<_, String>(2)?,
                "note": r.get::<_, String>(3)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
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
