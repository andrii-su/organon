//! Per-source sync state: the cursor and what each mirrored object is.

use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

/// What the engine last wrote for one remote object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tracked {
    pub key: String,
    pub path: String,
    pub version: String,
    /// SHA-256 of the bytes written to the mirror; a different hash on disk
    /// means someone edited the mirrored copy.
    pub content_hash: String,
}

/// The `last_sync` row: when the last sync finished, and its JSON report
/// or its error.
pub(crate) struct LastSync {
    pub finished_at: i64,
    pub report: Option<String>,
    pub error: Option<String>,
}

pub(crate) struct State {
    conn: Connection,
}

impl State {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sync_cursor (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 cursor TEXT NOT NULL,
                 synced_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS objects (
                 key TEXT PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE,
                 version TEXT NOT NULL,
                 content_hash TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS last_sync (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 finished_at INTEGER NOT NULL,
                 report TEXT,
                 error TEXT
             );",
        )?;
        Ok(Self { conn })
    }

    /// Record how the last sync ended: a JSON report, or an error.
    pub fn set_last_sync(&self, now: i64, report: Option<&str>, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO last_sync (id, finished_at, report, error) VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET finished_at = ?1, report = ?2, error = ?3",
            params![now, report, error],
        )?;
        Ok(())
    }

    /// How the last sync ended, if any sync has finished.
    pub fn last_sync(&self) -> Result<Option<LastSync>> {
        Ok(self
            .conn
            .query_row(
                "SELECT finished_at, report, error FROM last_sync WHERE id = 1",
                [],
                |r| {
                    Ok(LastSync {
                        finished_at: r.get(0)?,
                        report: r.get(1)?,
                        error: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn cursor(&self) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT cursor FROM sync_cursor WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_cursor(&self, cursor: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sync_cursor (id, cursor, synced_at) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET cursor = ?1, synced_at = ?2",
            params![cursor, now],
        )?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<Tracked>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, path, version, content_hash FROM objects WHERE key = ?1",
                params![key],
                row_to_tracked,
            )
            .optional()?)
    }

    pub fn by_path(&self, path: &str) -> Result<Option<Tracked>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, path, version, content_hash FROM objects WHERE path = ?1",
                params![path],
                row_to_tracked,
            )
            .optional()?)
    }

    /// The object at a path equal to `path` ignoring ASCII case, other than
    /// `path` itself: on a case-insensitive mirror both are one file.
    pub fn by_path_ignoring_case(&self, path: &str) -> Result<Option<Tracked>> {
        Ok(self
            .conn
            .query_row(
                "SELECT key, path, version, content_hash FROM objects
                 WHERE path = ?1 COLLATE NOCASE AND path != ?1 LIMIT 1",
                params![path],
                row_to_tracked,
            )
            .optional()?)
    }

    /// Store `t` and drop the row of `retire` (the key `t` replaces) in one
    /// transaction, so a failed write never loses the old row.
    pub fn replace(&self, retire: Option<&str>, t: &Tracked) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(old) = retire.filter(|k| *k != t.key) {
            tx.execute("DELETE FROM objects WHERE key = ?1", params![old])?;
        }
        tx.execute(
            "INSERT INTO objects (key, path, version, content_hash) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET path = ?2, version = ?3, content_hash = ?4",
            params![t.key, t.path, t.version, t.content_hash],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM objects WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// `key` and every key below it (`key/...`), for path-keyed sources.
    pub fn keys_under(&self, key: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT key FROM objects
             WHERE key = ?1 OR substr(key, 1, length(?1) + 1) = ?1 || '/'
             ORDER BY key",
        )?;
        let keys = stmt.query_map(params![key], |r| r.get(0))?;
        Ok(keys.collect::<rusqlite::Result<_>>()?)
    }

    pub fn keys(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT key FROM objects ORDER BY key")?;
        let keys = stmt.query_map([], |r| r.get(0))?;
        Ok(keys.collect::<rusqlite::Result<_>>()?)
    }
}

fn row_to_tracked(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tracked> {
    Ok(Tracked {
        key: row.get(0)?,
        path: row.get(1)?,
        version: row.get(2)?,
        content_hash: row.get(3)?,
    })
}
