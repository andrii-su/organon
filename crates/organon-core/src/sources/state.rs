//! Per-source sync state: the cursor and what each mirrored object is.

use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::revisions::SourceRevision;

/// Versions of one object kept in the revision log.
pub(crate) const MAX_REVISIONS_PER_KEY: usize = 50;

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
        // MCP reads revisions while a sync writes: wait for locks instead of
        // failing, and let readers work during a write.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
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
             CREATE TABLE IF NOT EXISTS revisions (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 key TEXT NOT NULL,
                 content_hash TEXT NOT NULL,
                 version TEXT NOT NULL,
                 revision TEXT,
                 author TEXT,
                 modified_at INTEGER,
                 synced_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS revisions_key ON revisions (key, id);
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
    /// transaction, so a failed write never loses the old row. The retired
    /// key's revisions move to the new key (a git rename keeps its log).
    pub fn replace(&self, retire: Option<&str>, t: &Tracked) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        replace_in(&tx, retire, t)?;
        tx.commit()?;
        Ok(())
    }

    /// [`State::replace`] plus a revision log entry (the newest
    /// [`MAX_REVISIONS_PER_KEY`] per key are kept), in one transaction: a
    /// version is never stored without its revision row (a later sync sees
    /// the version unchanged and would not log it again).
    pub fn replace_with_revision(
        &self,
        retire: Option<&str>,
        t: &Tracked,
        rev: &SourceRevision,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        replace_in(&tx, retire, t)?;
        add_revision_in(&tx, &t.key, rev)?;
        tx.commit()?;
        Ok(())
    }

    /// Log a version written to the mirror, keeping the newest
    /// [`MAX_REVISIONS_PER_KEY`] per key.
    #[cfg(test)]
    pub fn add_revision(&self, key: &str, rev: &SourceRevision) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        add_revision_in(&tx, key, rev)?;
        tx.commit()?;
        Ok(())
    }

    /// Versions written for `key`, newest first.
    pub fn revisions(&self, key: &str) -> Result<Vec<SourceRevision>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_hash, version, revision, author, modified_at, synced_at
             FROM revisions WHERE key = ?1 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![key], |r| {
            Ok(SourceRevision {
                content_hash: r.get(0)?,
                version: r.get(1)?,
                revision: r.get(2)?,
                author: r.get(3)?,
                modified_at: r.get(4)?,
                synced_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget `key` and its revisions.
    pub fn remove(&self, key: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM objects WHERE key = ?1", params![key])?;
        tx.execute("DELETE FROM revisions WHERE key = ?1", params![key])?;
        tx.commit()?;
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

fn replace_in(conn: &Connection, retire: Option<&str>, t: &Tracked) -> Result<()> {
    if let Some(old) = retire.filter(|k| *k != t.key) {
        conn.execute("DELETE FROM objects WHERE key = ?1", params![old])?;
        conn.execute(
            "UPDATE revisions SET key = ?2 WHERE key = ?1",
            params![old, t.key],
        )?;
    }
    conn.execute(
        "INSERT INTO objects (key, path, version, content_hash) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(key) DO UPDATE SET path = ?2, version = ?3, content_hash = ?4",
        params![t.key, t.path, t.version, t.content_hash],
    )?;
    Ok(())
}

fn add_revision_in(conn: &Connection, key: &str, rev: &SourceRevision) -> Result<()> {
    conn.execute(
        "INSERT INTO revisions
             (key, content_hash, version, revision, author, modified_at, synced_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            key,
            rev.content_hash,
            rev.version,
            rev.revision,
            rev.author,
            rev.modified_at,
            rev.synced_at
        ],
    )?;
    conn.execute(
        "DELETE FROM revisions WHERE key = ?1 AND id NOT IN
             (SELECT id FROM revisions WHERE key = ?1 ORDER BY id DESC LIMIT ?2)",
        params![key, MAX_REVISIONS_PER_KEY as i64],
    )?;
    Ok(())
}

fn row_to_tracked(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tracked> {
    Ok(Tracked {
        key: row.get(0)?,
        path: row.get(1)?,
        version: row.get(2)?,
        content_hash: row.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(hash: &str) -> SourceRevision {
        SourceRevision {
            content_hash: hash.into(),
            version: format!("v-{hash}"),
            revision: None,
            author: None,
            modified_at: None,
            synced_at: 1,
        }
    }

    fn tracked(key: &str, path: &str) -> Tracked {
        Tracked {
            key: key.into(),
            path: path.into(),
            version: "v".into(),
            content_hash: "h".into(),
        }
    }

    #[test]
    fn revision_log_is_pruned_follows_renames_and_goes_with_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let state = State::open(&dir.path().join("state.db")).unwrap();
        state.replace(None, &tracked("a", "a.txt")).unwrap();
        for i in 0..MAX_REVISIONS_PER_KEY + 5 {
            state.add_revision("a", &rev(&i.to_string())).unwrap();
        }
        let revs = state.revisions("a").unwrap();
        assert_eq!(revs.len(), MAX_REVISIONS_PER_KEY);
        let newest = (MAX_REVISIONS_PER_KEY + 4).to_string();
        assert_eq!(revs[0].content_hash, newest, "newest first");

        // A path-keyed rename (git) retires the old key; its log moves.
        state.replace(Some("a"), &tracked("b", "b.txt")).unwrap();
        assert!(state.revisions("a").unwrap().is_empty());
        assert_eq!(state.revisions("b").unwrap()[0].content_hash, newest);

        state.remove("b").unwrap();
        assert!(state.revisions("b").unwrap().is_empty());
    }
}
