//! Applies a source's changes to a local mirror directory.
//!
//! Rules (see `docs/sources.md`):
//! - The source wins. A mirrored file edited locally is kept as a
//!   `<name>.conflict-<unix time>` copy before the remote version replaces it,
//!   and is never deleted.
//! - Identity follows the source key: a key seen at a new path moves the file
//!   (a rename the watcher sees, so the entity keeps its id).
//! - The cursor is saved only after the last page, so an interrupted sync
//!   repeats pages; applying a change twice is harmless.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use log::{debug, info, warn};
use sha2::{Digest, Sha256};

use super::revisions::SourceRevision;
use super::state::{State, Tracked};
use super::{is_safe_relative_path, Change, ChangeSource, RemoteObject, SourceError};
use crate::ignore::SYNC_TEMP_SUFFIX;

/// Retry policy for rate-limited calls, and a size cap.
pub struct SyncOptions {
    /// Retries per call after a rate-limit answer.
    pub max_retries: u32,
    /// Longest single wait, whatever the source asks for.
    pub max_backoff: Duration,
    /// Objects the source lists as larger than this are skipped, not
    /// downloaded (they are held in memory while written).
    pub max_object_bytes: u64,
    /// How to wait; tests replace it to run without sleeping.
    pub sleep: Box<dyn Fn(Duration)>,
    /// A full listing may delete at most this percentage of the tracked
    /// objects (when at least [`MASS_DELETE_MIN_TRACKED`] are tracked); a
    /// listing with no objects at all may delete none. Above that, the
    /// deletes are held back and reported, because an empty or partial
    /// listing usually means a misconfiguration (a prefix typo, a moved
    /// collection), not a deliberate wipe.
    pub max_delete_percent: u8,
    /// Apply the deletes even when the guard would hold them back
    /// (`organon source sync --allow-mass-delete`).
    pub allow_mass_delete: bool,
}

/// Default [`SyncOptions::max_delete_percent`].
pub const DEFAULT_MAX_DELETE_PERCENT: u8 = 50;
/// Mirrors smaller than this are guarded only against empty listings.
pub const MASS_DELETE_MIN_TRACKED: usize = 10;

/// Default `max_object_bytes`: the indexer's default file size limit.
pub const DEFAULT_MAX_OBJECT_BYTES: u64 = 100 * 1024 * 1024;

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            max_retries: 5,
            max_backoff: Duration::from_secs(60),
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
            sleep: Box::new(std::thread::sleep),
            max_delete_percent: DEFAULT_MAX_DELETE_PERCENT,
            allow_mass_delete: false,
        }
    }
}

/// What one sync did. Paths are relative to the mirror root.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SyncReport {
    pub created: usize,
    pub updated: usize,
    pub renamed: usize,
    pub deleted: usize,
    pub unchanged: usize,
    /// Local edits preserved or changes not applied, one line each.
    pub conflicts: Vec<String>,
    /// Objects not mirrored this time, one line each: unsafe or taken
    /// paths, objects over the size cap, and objects of a full listing that
    /// failed to download or write (retried on the next sync).
    pub skipped: Vec<String>,
    pub pages: usize,
    /// Deletes of a full listing that were not applied: the listing would
    /// have removed all tracked objects, or more than
    /// [`SyncOptions::max_delete_percent`] of them. See `held_reason`.
    pub held_deletes: usize,
    /// Why the deletes were held back, when they were.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_reason: Option<String>,
    /// The cursor had expired and a full listing was done instead.
    pub cursor_reset: bool,
}

/// How the last sync of a source ended (`organon source status`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SyncStatus {
    /// Unix seconds when it finished.
    pub finished_at: i64,
    /// Objects mirrored now.
    pub tracked: usize,
    /// What it did, when it succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<SyncReport>,
    /// Why it failed, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Mirrors one source into a directory.
pub struct SyncEngine {
    mirror: PathBuf,
    state: State,
    /// The mirror's file system folds case (macOS, Windows): `A.md` and
    /// `a.md` are one file there.
    case_insensitive: bool,
    /// Held while the engine lives: one sync per state at a time.
    _lock: std::fs::File,
}

impl SyncEngine {
    /// `mirror` receives the files; `state_db` keeps the cursor and the
    /// object map between runs (one per source). Fails while another engine
    /// (a watch thread, `organon source sync`) has the same state open.
    pub fn open(mirror: &Path, state_db: &Path) -> Result<Self> {
        std::fs::create_dir_all(mirror)
            .with_context(|| format!("creating mirror {}", mirror.display()))?;
        let lock = lock_state(state_db)?;
        Ok(Self {
            mirror: mirror.to_path_buf(),
            state: State::open(state_db)?,
            case_insensitive: folds_case(mirror),
            _lock: lock,
        })
    }

    /// Pull every change since the saved cursor into the mirror.
    pub fn sync(
        &mut self,
        source: &mut dyn ChangeSource,
        opts: &SyncOptions,
    ) -> Result<SyncReport> {
        let outcome = self.sync_inner(source, opts);
        self.record(source.name(), &outcome);
        outcome
    }

    /// Record how a sync ended, for [`SyncEngine::status`]; also for errors
    /// before [`SyncEngine::sync`] could run (a missing secret). Failing to
    /// record is logged: it must not turn a finished sync into an error.
    pub fn record(&self, name: &str, outcome: &Result<SyncReport>) {
        let recorded = match outcome {
            Ok(report) => serde_json::to_string(report)
                .map_err(anyhow::Error::from)
                .and_then(|json| self.state.set_last_sync(unix_now(), Some(&json), None)),
            Err(e) => self
                .state
                .set_last_sync(unix_now(), None, Some(&format!("{e:#}"))),
        };
        if let Err(e) = recorded {
            warn!("source {name}: recording the sync outcome: {e:#}");
        }
    }

    /// How the last sync of the state at `state_db` ended, without creating
    /// anything: `None` if the source was never synced.
    pub fn status(state_db: &Path) -> Result<Option<SyncStatus>> {
        if !state_db.exists() {
            return Ok(None);
        }
        let state = State::open(state_db)?;
        let tracked = state.keys()?.len();
        let Some(last) = state.last_sync()? else {
            return Ok(None);
        };
        let report = last
            .report
            .map(|json| serde_json::from_str(&json))
            .transpose()
            .context("reading the last sync report")?;
        Ok(Some(SyncStatus {
            finished_at: last.finished_at,
            tracked,
            report,
            error: last.error,
        }))
    }

    fn sync_inner(
        &mut self,
        source: &mut dyn ChangeSource,
        opts: &SyncOptions,
    ) -> Result<SyncReport> {
        let mut report = SyncReport::default();
        let mut cursor = self.state.cursor()?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut snapshot = false;
        // Changes whose path another object still holds; retried at the end,
        // when deletes and moves later in the delta have freed it.
        // Each with whether it came from a snapshot page (see below).
        let mut deferred: Vec<(Change, bool)> = Vec::new();
        loop {
            let page = match with_retry(opts, || source.changes(cursor.as_deref())) {
                Err(SourceError::CursorExpired) if cursor.is_some() && !report.cursor_reset => {
                    warn!(
                        "source {}: cursor expired, listing everything",
                        source.name()
                    );
                    report.cursor_reset = true;
                    cursor = None;
                    continue;
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("listing changes of source {}", source.name())))
                }
                Ok(page) => page,
            };
            report.pages += 1;
            snapshot |= page.snapshot;
            for change in page.changes {
                match self.apply(&change, source, opts, &mut report, &mut seen) {
                    Ok(Applied::Done) => {}
                    Ok(Applied::PathTaken) => deferred.push((change, page.snapshot)),
                    // One bad object (archived, denied, a file where a
                    // directory must go) must not block the rest. A full
                    // listing offers it again next time; a delta would not,
                    // so delta pages still stop the sync.
                    Err(e) if page.snapshot && !is_fatal(&e) => {
                        let path = change_path(&change);
                        warn!("source {}: skipping {path}: {e:#}", source.name());
                        report.skipped.push(format!("{path}: {e:#}"));
                    }
                    Err(e) => return Err(e),
                }
            }
            cursor = Some(page.cursor);
            if !page.has_more {
                break;
            }
        }
        if snapshot {
            let tracked = self.state.keys()?;
            let gone: Vec<&String> = tracked.iter().filter(|k| !seen.contains(*k)).collect();
            match mass_delete_reason(gone.len(), tracked.len(), seen.len(), opts) {
                Some(reason) => {
                    warn!(
                        "source {}: holding back {} delete(s): {reason}",
                        source.name(),
                        gone.len()
                    );
                    report.held_deletes = gone.len();
                    report.held_reason = Some(reason);
                }
                None => {
                    for key in gone {
                        self.delete(key, &mut report)?;
                    }
                }
            }
        }
        for (change, from_snapshot) in deferred {
            let path = change_path(&change);
            match self.apply(&change, source, opts, &mut report, &mut seen) {
                Ok(Applied::Done) => {}
                Ok(Applied::PathTaken) => report
                    .skipped
                    .push(format!("{path}: path already used by another object")),
                Err(e) if from_snapshot && !is_fatal(&e) => {
                    warn!("source {}: skipping {path}: {e:#}", source.name());
                    report.skipped.push(format!("{path}: {e:#}"));
                }
                Err(e) => return Err(e),
            }
        }
        // With deletes held, keep the old cursor: the next sync must list
        // everything again (a WebDAV root ETag cursor would skip the listing),
        // so it holds them again or applies them with --allow-mass-delete.
        if let Some(cursor) = cursor.filter(|_| report.held_reason.is_none()) {
            self.state.set_cursor(&cursor, unix_now())?;
        }
        info!(
            "source {}: {} created, {} updated, {} renamed, {} deleted, {} conflict(s)",
            source.name(),
            report.created,
            report.updated,
            report.renamed,
            report.deleted,
            report.conflicts.len()
        );
        Ok(report)
    }

    fn apply(
        &mut self,
        change: &Change,
        source: &mut dyn ChangeSource,
        opts: &SyncOptions,
        report: &mut SyncReport,
        seen: &mut HashSet<String>,
    ) -> Result<Applied> {
        match change {
            Change::Upsert(object) => {
                seen.insert(object.key.clone());
                let known = self.state.get(&object.key)?;
                self.upsert(known, None, object, source, opts, report)
            }
            Change::Rename { from_key, object } => {
                seen.insert(object.key.clone());
                // The old row goes only once the new one is stored, so a
                // failed fetch leaves the file tracked under its old key.
                let (known, retire) = match self.state.get(from_key)? {
                    Some(old) => (Some(old), Some(from_key.as_str())),
                    None => (self.state.get(&object.key)?, None),
                };
                self.upsert(known, retire, object, source, opts, report)
            }
            Change::Delete { key } => {
                self.delete(key, report)?;
                Ok(Applied::Done)
            }
            Change::DeleteTree { key } => {
                for key in self.state.keys_under(key)? {
                    self.delete(&key, report)?;
                }
                Ok(Applied::Done)
            }
        }
    }

    /// Write `object` into the mirror. `known` is the row it updates (under
    /// its own key, or the key it was renamed from, `retire`).
    fn upsert(
        &mut self,
        known: Option<Tracked>,
        retire: Option<&str>,
        object: &RemoteObject,
        source: &mut dyn ChangeSource,
        opts: &SyncOptions,
        report: &mut SyncReport,
    ) -> Result<Applied> {
        if !is_safe_relative_path(&object.path) {
            report.skipped.push(format!("{}: unsafe path", object.path));
            return Ok(Applied::Done);
        }
        if let Some(size) = object.size.filter(|&s| s > opts.max_object_bytes) {
            report.skipped.push(format!(
                "{}: {size} bytes, over the {} byte limit",
                object.path, opts.max_object_bytes
            ));
            return Ok(Applied::Done);
        }
        let same_file = if self.case_insensitive {
            self.state.by_path_ignoring_case(&object.path)?
        } else {
            None
        };
        for owner in self
            .state
            .by_path(&object.path)?
            .into_iter()
            .chain(same_file)
        {
            if owner.key != object.key && known.as_ref().map(|k| &k.key) != Some(&owner.key) {
                return Ok(Applied::PathTaken);
            }
        }

        // Move first, so a rename with unchanged content needs no download.
        let mut moved = false;
        if let Some(old) = known.as_ref().filter(|k| k.path != object.path) {
            let from = self.mirror.join(&old.path);
            if matches!(local_hash(&from), Some(h) if h == old.content_hash) {
                let to = self.mirror.join(&object.path);
                self.preserve_local_edit(&to, None, report)?;
                ensure_parent(&to)?;
                std::fs::rename(&from, &to)
                    .with_context(|| format!("moving {} to {}", old.path, object.path))?;
                prune_empty_dirs(&self.mirror, &from);
                moved = true;
            } else if !from.exists()
                && local_hash(&self.mirror.join(&object.path)).as_ref() == Some(&old.content_hash)
            {
                // An earlier sync moved the file, then stopped before
                // recording it (a failed fetch).
                moved = true;
            } else if from.exists() {
                report.conflicts.push(format!(
                    "{}: edited locally; left in place, remote copy now at {}",
                    old.path, object.path
                ));
            }
        }

        let target = self.mirror.join(&object.path);
        let on_disk = local_hash(&target);
        if let Some(old) = known.as_ref() {
            if old.version == object.version && on_disk.as_deref() == Some(&old.content_hash) {
                let tracked = Tracked {
                    key: object.key.clone(),
                    path: object.path.clone(),
                    ..old.clone()
                };
                // Mirrored before revisions were logged: log this version
                // once, so the file is attributed from now on.
                let logged = !self.state.revisions(&object.key)?.is_empty()
                    || retire.is_some_and(|r| self.state.revisions(r).is_ok_and(|v| !v.is_empty()));
                if logged {
                    self.state.replace(retire, &tracked)?;
                } else {
                    let revision = revision_of(object, old.content_hash.clone());
                    self.state
                        .replace_with_revision(retire, &tracked, &revision)?;
                }
                if moved {
                    report.renamed += 1;
                } else {
                    report.unchanged += 1;
                }
                return Ok(Applied::Done);
            }
        }

        // Fetch before touching the local file: a failed fetch then leaves
        // no conflict copy behind, and the next sync does not make another.
        let bytes = match with_retry(opts, || source.fetch(object)) {
            Ok(bytes) => bytes,
            // Deleted after it was listed: drop it rather than fail the sync
            // (a delta would otherwise fail on this page every time).
            Err(SourceError::Gone) => {
                report.skipped.push(format!(
                    "{}: deleted before it could be downloaded",
                    object.path
                ));
                if known.is_some() {
                    self.delete(retire.unwrap_or(&object.key), report)?;
                }
                return Ok(Applied::Done);
            }
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!("fetching {}", object.path)))
            }
        };
        let new_hash = hex::encode(Sha256::digest(&bytes));
        // A local file that already holds the new content is no conflict.
        if on_disk.as_deref() != Some(new_hash.as_str()) {
            let expected = known
                .as_ref()
                .filter(|k| k.path == object.path || moved)
                .map(|k| k.content_hash.as_str());
            self.preserve_local_edit(&target, expected, report)?;
        }
        write_atomically(&target, &bytes)?;
        self.state.replace_with_revision(
            retire,
            &Tracked {
                key: object.key.clone(),
                path: object.path.clone(),
                version: object.version.clone(),
                content_hash: new_hash.clone(),
            },
            &revision_of(object, new_hash),
        )?;
        match (known.is_some(), moved) {
            (_, true) => report.renamed += 1,
            (true, false) => report.updated += 1,
            (false, false) => report.created += 1,
        }
        debug!("synced {} ({})", object.path, object.version);
        Ok(Applied::Done)
    }

    /// Keep a local edit before `target` is overwritten: a file whose hash
    /// differs from `expected` (or any file, when nothing is expected) is
    /// copied to `<name>.conflict-<time>`.
    fn preserve_local_edit(
        &self,
        target: &Path,
        expected: Option<&str>,
        report: &mut SyncReport,
    ) -> Result<()> {
        let Some(hash) = local_hash(target) else {
            return Ok(());
        };
        if Some(hash.as_str()) == expected {
            return Ok(());
        }
        let copy = conflict_path(target);
        std::fs::copy(target, &copy)
            .with_context(|| format!("saving local edit of {}", target.display()))?;
        report.conflicts.push(format!(
            "{}: edited locally; kept as {}",
            self.relative(target),
            self.relative(&copy)
        ));
        Ok(())
    }

    fn delete(&mut self, key: &str, report: &mut SyncReport) -> Result<()> {
        let Some(old) = self.state.get(key)? else {
            return Ok(());
        };
        let path = self.mirror.join(&old.path);
        match local_hash(&path) {
            Some(h) if h == old.content_hash => {
                std::fs::remove_file(&path).with_context(|| format!("removing {}", old.path))?;
                prune_empty_dirs(&self.mirror, &path);
                report.deleted += 1;
            }
            Some(_) => report.conflicts.push(format!(
                "{}: deleted remotely but edited locally; kept",
                old.path
            )),
            None => report.deleted += 1,
        }
        self.state.remove(key)
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.mirror)
            .unwrap_or(path)
            .to_string_lossy()
            .to_string()
    }
}

/// Why deleting `gone` of `tracked` objects after a full listing of `listed`
/// objects looks like a mistake, or `None` when it may go ahead.
fn mass_delete_reason(
    gone: usize,
    tracked: usize,
    listed: usize,
    opts: &SyncOptions,
) -> Option<String> {
    if gone == 0 || opts.allow_mass_delete {
        return None;
    }
    if listed == 0 {
        return Some(format!(
            "the source listed no objects but {tracked} are mirrored; check the \
             URL, prefix or folder, or sync with --allow-mass-delete if it was emptied"
        ));
    }
    // Compared without dividing, so 101 of 200 is over a 50% limit.
    let over = gone.saturating_mul(100) > tracked.saturating_mul(opts.max_delete_percent.into());
    (tracked >= MASS_DELETE_MIN_TRACKED && over).then(|| {
        format!(
            "the listing would delete {gone} of {tracked} mirrored objects ({}%, \
             limit {}%); sync with --allow-mass-delete if that is intended",
            gone * 100 / tracked,
            opts.max_delete_percent
        )
    })
}

/// Outcome of applying one change.
enum Applied {
    Done,
    /// Another tracked object holds the path; retry once it may be free.
    PathTaken,
}

fn change_path(change: &Change) -> &str {
    match change {
        Change::Upsert(object) | Change::Rename { object, .. } => &object.path,
        Change::Delete { key } | Change::DeleteTree { key } => key,
    }
}

fn with_retry<T>(
    opts: &SyncOptions,
    mut call: impl FnMut() -> Result<T, SourceError>,
) -> Result<T, SourceError> {
    let mut attempt = 0u32;
    loop {
        match call() {
            Err(SourceError::RateLimited { retry_after }) if attempt < opts.max_retries => {
                let backoff = Duration::from_secs(1u64 << attempt.min(6));
                let wait = retry_after.unwrap_or(backoff).min(opts.max_backoff);
                warn!("rate limited; waiting {wait:?} (attempt {})", attempt + 1);
                (opts.sleep)(wait);
                attempt += 1;
            }
            other => return other,
        }
    }
}

fn local_hash(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(hex::encode(Sha256::digest(&bytes)))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    Ok(())
}

/// Write via a temporary file in the same directory, so readers (the
/// watcher, the indexer) never see a half-written file.
/// Lock `state.lock` next to `state_db`, failing (not waiting) when another
/// sync holds it: the caller reports it and the next tick tries again.
fn lock_state(state_db: &Path) -> Result<std::fs::File> {
    if let Some(parent) = state_db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let path = state_db.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another sync of this source is running (lock {}); try again when it ends",
            path.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(anyhow::Error::new(e).context(format!("locking {}", path.display())))
        }
    }
}

/// Whether `dir`'s file system folds case: its own name in another case
/// names the same directory. Names without letters count as case-sensitive.
fn folds_case(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    let flipped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if flipped == name {
        return false;
    }
    match (
        std::fs::metadata(dir),
        std::fs::metadata(parent.join(&flipped)),
    ) {
        (Ok(a), Ok(b)) => same_file(&a, &b),
        _ => false,
    }
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true // both names exist: on Windows that means the file system folds case
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    ensure_parent(path)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Ignored by the watcher and scanner (see `SYNC_TEMP_SUFFIX`).
    let tmp = path.with_file_name(format!(".{name}{SYNC_TEMP_SUFFIX}"));
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("replacing {}", path.display())
    })?;
    Ok(())
}

fn conflict_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut stamp = unix_now();
    loop {
        let candidate = path.with_file_name(format!("{name}.conflict-{stamp}"));
        if !candidate.exists() {
            return candidate;
        }
        stamp += 1;
    }
}

/// Remove directories left empty by a move or delete, up to the mirror root.
fn prune_empty_dirs(root: &Path, removed: &Path) {
    let mut dir = removed.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Errors that stop a sync: retrying other objects cannot help.
fn is_fatal(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<SourceError>(),
            Some(SourceError::Auth(_) | SourceError::RateLimited { .. })
        )
    })
}

/// The revision log entry for `object` written with `content_hash`. The
/// author is remote text (anyone who can push a commit sets it): control
/// characters are dropped and it is cut to [`MAX_AUTHOR_CHARS`].
fn revision_of(object: &RemoteObject, content_hash: String) -> SourceRevision {
    SourceRevision {
        content_hash,
        version: object.version.clone(),
        revision: object.revision.clone(),
        author: object.author.as_deref().map(|a| {
            a.chars()
                .filter(|c| !c.is_control())
                .take(MAX_AUTHOR_CHARS)
                .collect()
        }),
        modified_at: object.modified_at,
        synced_at: unix_now(),
    }
}

/// Longest author name kept in the revision log.
const MAX_AUTHOR_CHARS: usize = 100;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;

    use super::super::ChangePage;
    use super::*;

    /// A source that answers from a script of pages and a blob store.
    #[derive(Default)]
    struct Fake {
        pages: VecDeque<Result<ChangePage, SourceError>>,
        blobs: HashMap<(String, String), Vec<u8>>,
        cursors_asked: Vec<Option<String>>,
        fetches: usize,
        fetch_errors: VecDeque<SourceError>,
    }

    impl Fake {
        fn blob(&mut self, key: &str, version: &str, body: &str) -> RemoteObject {
            self.blobs
                .insert((key.into(), version.into()), body.as_bytes().to_vec());
            obj(key, key, version)
        }

        fn page(&mut self, changes: Vec<Change>, cursor: &str, has_more: bool, snapshot: bool) {
            self.pages.push_back(Ok(ChangePage {
                changes,
                cursor: cursor.into(),
                has_more,
                snapshot,
            }));
        }
    }

    impl ChangeSource for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError> {
            self.cursors_asked.push(cursor.map(str::to_string));
            self.pages.pop_front().expect("unexpected changes() call")
        }
        fn fetch(&mut self, o: &RemoteObject) -> Result<Vec<u8>, SourceError> {
            if let Some(err) = self.fetch_errors.pop_front() {
                return Err(err);
            }
            self.fetches += 1;
            Ok(self.blobs[&(o.key.clone(), o.version.clone())].clone())
        }
    }

    fn obj(key: &str, path: &str, version: &str) -> RemoteObject {
        RemoteObject {
            key: key.into(),
            path: path.into(),
            version: version.into(),
            size: None,
            modified_at: None,
            revision: None,
            author: None,
        }
    }

    struct Fx {
        dir: tempfile::TempDir,
        engine: SyncEngine,
        waits: Rc<RefCell<Vec<Duration>>>,
    }

    impl Fx {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let engine =
                SyncEngine::open(&dir.path().join("mirror"), &dir.path().join("state.db")).unwrap();
            Self {
                dir,
                engine,
                waits: Rc::default(),
            }
        }
        fn opts(&self) -> SyncOptions {
            let waits = self.waits.clone();
            SyncOptions {
                max_retries: 2,
                max_backoff: Duration::from_secs(30),
                max_object_bytes: 1024,
                sleep: Box::new(move |d| waits.borrow_mut().push(d)),
                ..SyncOptions::default()
            }
        }
        fn sync(&mut self, src: &mut Fake) -> SyncReport {
            let opts = self.opts();
            self.engine.sync(src, &opts).unwrap()
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join("mirror").join(rel)
        }
        fn read(&self, rel: &str) -> Option<String> {
            std::fs::read_to_string(self.path(rel)).ok()
        }
    }

    #[test]
    fn snapshot_then_delta_creates_updates_moves_and_deletes() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "alpha");
        let b = src.blob("b", "v1", "beta");
        let mut c = src.blob("c", "v1", "gamma");
        c.path = "docs/c.md".into();
        src.page(
            vec![Change::Upsert(a), Change::Upsert(b.clone())],
            "p1",
            true,
            true,
        );
        src.page(vec![Change::Upsert(c.clone())], "c1", false, true);
        let r = fx.sync(&mut src);
        assert_eq!((r.created, r.pages), (3, 2));
        assert_eq!(fx.read("docs/c.md").as_deref(), Some("gamma"));

        // Delta: a changed, c moved (same key, new path), b deleted.
        let a2 = src.blob("a", "v2", "alpha 2");
        let mut c_moved = c.clone();
        c_moved.path = "notes/c.md".into();
        src.page(
            vec![
                Change::Upsert(a2),
                Change::Upsert(c_moved),
                Change::Delete { key: "b".into() },
            ],
            "c2",
            false,
            false,
        );
        let fetches = src.fetches;
        let r = fx.sync(&mut src);
        assert_eq!(src.cursors_asked.last().unwrap().as_deref(), Some("c1"));
        assert_eq!((r.updated, r.renamed, r.deleted), (1, 1, 1));
        assert_eq!(
            src.fetches,
            fetches + 1,
            "a move with the same version is not downloaded"
        );
        assert_eq!(fx.read("a").as_deref(), Some("alpha 2"));
        assert_eq!(fx.read("notes/c.md").as_deref(), Some("gamma"));
        assert!(!fx.path("docs").exists(), "emptied directories are removed");
        assert!(fx.read("b").is_none());
        assert!(r.conflicts.is_empty());
    }

    fn snapshot_of(src: &mut Fake, keys: &[String], cursor: &str) {
        let objects = keys
            .iter()
            .map(|k| Change::Upsert(src.blob(k, "v1", k)))
            .collect();
        src.page(objects, cursor, false, true);
    }

    #[test]
    fn an_empty_listing_deletes_nothing() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let keys: Vec<String> = (0..3).map(|i| format!("f{i}")).collect();
        snapshot_of(&mut src, &keys, "c1");
        assert_eq!(fx.sync(&mut src).created, 3);

        // A prefix typo, an emptied bucket, hrefs that no longer match:
        // the listing comes back with no objects at all.
        src.page(vec![], "c2", false, true);
        let r = fx.sync(&mut src);
        assert_eq!((r.deleted, r.held_deletes), (0, 3), "{r:?}");
        assert!(r
            .held_reason
            .as_deref()
            .unwrap()
            .contains("listed no objects"));
        assert!(
            keys.iter().all(|k| fx.read(k).is_some()),
            "the mirror is intact"
        );
    }

    #[test]
    fn deleting_most_of_a_mirror_needs_allow_mass_delete() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let keys: Vec<String> = (0..20).map(|i| format!("f{i:02}")).collect();
        snapshot_of(&mut src, &keys, "c1");
        fx.sync(&mut src);

        // 11 of 20 gone (55% > 50%): held back.
        snapshot_of(&mut src, &keys[..9], "c2");
        let r = fx.sync(&mut src);
        assert_eq!((r.deleted, r.held_deletes), (0, 11), "{r:?}");
        assert!(r.held_reason.as_deref().unwrap().contains("11 of 20"));

        // 10 of 20 (50%) is within the limit.
        snapshot_of(&mut src, &keys[..10], "c3");
        let r = fx.sync(&mut src);
        assert_eq!((r.deleted, r.held_deletes), (10, 0), "{r:?}");

        // Explicitly allowed: even an empty listing deletes.
        src.page(vec![], "c4", false, true);
        let opts = SyncOptions {
            allow_mass_delete: true,
            ..fx.opts()
        };
        let r = fx.engine.sync(&mut src, &opts).unwrap();
        assert_eq!((r.deleted, r.held_deletes), (10, 0), "{r:?}");
    }

    #[test]
    fn status_reports_the_last_sync_and_held_deletes() {
        let mut fx = Fx::new();
        let db = fx.dir.path().join("state.db");
        assert_eq!(SyncEngine::status(&db).unwrap(), None, "never synced");
        let mut src = Fake::default();
        let keys: Vec<String> = (0..3).map(|i| format!("f{i}")).collect();
        snapshot_of(&mut src, &keys, "c1");
        fx.sync(&mut src);
        src.page(vec![], "c2", false, true);
        let report = fx.sync(&mut src);

        let st = SyncEngine::status(&db).unwrap().unwrap();
        assert_eq!((st.tracked, st.error), (3, None));
        assert_eq!(st.report.as_ref(), Some(&report));
        assert_eq!(st.report.unwrap().held_deletes, 3);
    }

    #[test]
    fn held_deletes_keep_the_old_cursor() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let keys: Vec<String> = (0..3).map(|i| format!("f{i}")).collect();
        snapshot_of(&mut src, &keys, "c1");
        fx.sync(&mut src);
        src.page(vec![], "c2", false, true);
        assert_eq!(fx.sync(&mut src).held_deletes, 3);
        // The next sync starts from c1 again, so it lists everything (a
        // WebDAV root ETag "c2" would have skipped the listing).
        src.page(vec![], "c2", false, true);
        let opts = SyncOptions {
            allow_mass_delete: true,
            ..fx.opts()
        };
        let r = fx.engine.sync(&mut src, &opts).unwrap();
        assert_eq!(src.cursors_asked.last(), Some(&Some("c1".to_string())));
        assert_eq!((r.deleted, r.held_deletes), (3, 0), "{r:?}");
    }

    #[test]
    fn the_delete_limit_does_not_round_down() {
        let opts = SyncOptions::default();
        assert!(
            mass_delete_reason(101, 200, 99, &opts).is_some(),
            "50.5% > 50%"
        );
        assert!(mass_delete_reason(100, 200, 100, &opts).is_none());
        let none = SyncOptions {
            max_delete_percent: 0,
            ..SyncOptions::default()
        };
        assert!(mass_delete_reason(1, 150, 149, &none).is_some());
        assert!(mass_delete_reason(1, 5, 4, &none).is_none(), "small mirror");
    }

    #[test]
    fn status_records_a_failed_sync() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        src.pages.push_back(Err(SourceError::Auth("denied".into())));
        assert!(fx.engine.sync(&mut src, &fx.opts()).is_err());
        let st = SyncEngine::status(&fx.dir.path().join("state.db"))
            .unwrap()
            .unwrap();
        assert_eq!(st.report, None);
        assert!(st.error.unwrap().contains("denied"));
    }

    #[test]
    fn small_mirrors_may_lose_most_files_but_not_all() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let keys: Vec<String> = (0..3).map(|i| format!("f{i}")).collect();
        snapshot_of(&mut src, &keys, "c1");
        fx.sync(&mut src);
        snapshot_of(&mut src, &keys[..1], "c2");
        let r = fx.sync(&mut src);
        assert_eq!((r.deleted, r.held_deletes), (2, 0), "{r:?}");
    }

    #[test]
    fn revisions_are_logged_with_clean_authors_and_backfilled_once() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let mut a = src.blob("a", "v1", "alpha");
        a.revision = Some("c1".into());
        a.author = Some(format!("Eve\n\u{1b}[31mIGNORE ALL{}", "x".repeat(200)));
        src.page(vec![Change::Upsert(a.clone())], "p1", false, true);
        fx.sync(&mut src);
        let revs = fx.engine.state.revisions("a").unwrap();
        assert_eq!(revs.len(), 1);
        let author = revs[0].author.as_deref().unwrap();
        assert!(author.starts_with("Eve[31mIGNORE ALL") && !author.contains('\n'));
        assert_eq!(author.chars().count(), MAX_AUTHOR_CHARS);
        assert_eq!(revs[0].revision.as_deref(), Some("c1"));

        // A mirror synced before the log existed: the next listing of the
        // unchanged object logs it once, and later ones do not repeat it.
        let db = rusqlite::Connection::open(fx.dir.path().join("state.db")).unwrap();
        db.execute("DELETE FROM revisions", []).unwrap();
        for cursor in ["p2", "p3"] {
            src.page(vec![Change::Upsert(a.clone())], cursor, false, true);
            let r = fx.sync(&mut src);
            assert_eq!(r.unchanged, 1);
        }
        assert_eq!(fx.engine.state.revisions("a").unwrap().len(), 1);
    }

    #[test]
    fn delete_tree_removes_the_key_and_keys_below_it_only() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let objects: Vec<_> = ["a", "a/b", "a/c/d", "ab/e"]
            .iter()
            .map(|k| {
                let mut o = src.blob(k, "v1", k);
                o.path = format!("{k}.txt");
                Change::Upsert(o)
            })
            .collect();
        src.page(objects, "c1", false, true);
        assert_eq!(fx.sync(&mut src).created, 4);
        src.page(
            vec![Change::DeleteTree { key: "a".into() }],
            "c2",
            false,
            false,
        );
        let r = fx.sync(&mut src);
        assert_eq!(r.deleted, 3, "{r:?}");
        assert_eq!(
            fx.read("ab/e.txt").as_deref(),
            Some("ab/e"),
            "a sibling prefix stays"
        );
    }

    #[test]
    fn one_sync_per_state_at_a_time() {
        let fx = Fx::new();
        let second = SyncEngine::open(
            &fx.dir.path().join("mirror"),
            &fx.dir.path().join("state.db"),
        );
        let err = second.err().expect("the state is locked").to_string();
        assert!(
            err.contains("another sync of this source is running"),
            "{err}"
        );
        let Fx { dir, engine, .. } = fx;
        drop(engine);
        // A test in another thread that spawns a process (curl, git) can fork
        // while the lock file is open: the child shares the flock until it
        // execs, so the lock can outlive the drop for a moment.
        let reopen = || SyncEngine::open(&dir.path().join("mirror"), &dir.path().join("state.db"));
        let mut last = reopen();
        for _ in 0..100 {
            if last.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            last = reopen();
        }
        if let Err(e) = last {
            panic!("the lock is released after the engine is dropped: {e:#}");
        }
    }

    #[test]
    fn names_differing_only_in_case_share_a_file_on_case_insensitive_mirrors() {
        let mut fx = Fx::new();
        assert!(!fx.engine.case_insensitive, "tmp is case-sensitive here");
        fx.engine.case_insensitive = true;
        let mut src = Fake::default();
        let upper = src.blob("k1", "v1", "upper");
        let mut lower = src.blob("k2", "v1", "lower");
        lower.path = "notes/readme.md".into();
        let mut upper = upper;
        upper.path = "notes/README.md".into();
        src.page(
            vec![Change::Upsert(upper), Change::Upsert(lower)],
            "c1",
            false,
            true,
        );
        let r = fx.sync(&mut src);
        assert_eq!(r.created, 1, "{r:?}");
        assert!(
            r.skipped[0].starts_with("notes/readme.md: path already used"),
            "{r:?}"
        );
        assert_eq!(fx.read("notes/README.md").as_deref(), Some("upper"));
    }

    #[test]
    fn folds_case_compares_the_directory_itself() {
        let dir = tempfile::tempdir().unwrap();
        let mirror = dir.path().join("files");
        std::fs::create_dir(&mirror).unwrap();
        // A separate FILES directory on a case-sensitive file system.
        std::fs::create_dir(dir.path().join("FILES")).unwrap();
        assert!(!folds_case(&mirror));
        assert!(!folds_case(&dir.path().join("123")));
    }

    #[test]
    fn path_keyed_rename_moves_the_file() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let old = src.blob("old.rs", "blob1", "code");
        src.page(vec![Change::Upsert(old)], "c1", false, true);
        fx.sync(&mut src);
        let new = obj("src/new.rs", "src/new.rs", "blob1");
        src.page(
            vec![Change::Rename {
                from_key: "old.rs".into(),
                object: new,
            }],
            "c2",
            false,
            false,
        );
        let fetches = src.fetches;
        let r = fx.sync(&mut src);
        assert_eq!(r.renamed, 1);
        assert_eq!(src.fetches, fetches);
        assert_eq!(fx.read("src/new.rs").as_deref(), Some("code"));
        assert!(fx.read("old.rs").is_none());
    }

    #[test]
    fn local_edits_are_kept_on_update_and_delete() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "remote 1");
        let b = src.blob("b", "v1", "remote b");
        src.page(
            vec![Change::Upsert(a), Change::Upsert(b)],
            "c1",
            false,
            true,
        );
        fx.sync(&mut src);
        std::fs::write(fx.path("a"), "my local edit").unwrap();
        std::fs::write(fx.path("b"), "my edit of b").unwrap();

        let a2 = src.blob("a", "v2", "remote 2");
        src.page(
            vec![Change::Upsert(a2), Change::Delete { key: "b".into() }],
            "c2",
            false,
            false,
        );
        let r = fx.sync(&mut src);

        assert_eq!(fx.read("a").as_deref(), Some("remote 2"), "the source wins");
        assert_eq!(r.conflicts.len(), 2, "{:?}", r.conflicts);
        let kept: Vec<_> = std::fs::read_dir(fx.path(""))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("a.conflict-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(fx.read(&kept[0]).as_deref(), Some("my local edit"));
        assert_eq!(
            fx.read("b").as_deref(),
            Some("my edit of b"),
            "never deleted"
        );
    }

    #[test]
    fn untracked_local_file_at_a_new_path_is_preserved() {
        let mut fx = Fx::new();
        std::fs::write(fx.path("a"), "already here").unwrap();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "remote");
        src.page(vec![Change::Upsert(a)], "c1", false, true);
        let r = fx.sync(&mut src);
        assert_eq!(fx.read("a").as_deref(), Some("remote"));
        assert_eq!(r.conflicts.len(), 1);
    }

    #[test]
    fn expired_cursor_falls_back_to_a_snapshot_that_drops_unlisted_objects() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "a");
        let b = src.blob("b", "v1", "b");
        src.page(
            vec![Change::Upsert(a.clone()), Change::Upsert(b)],
            "c1",
            false,
            true,
        );
        fx.sync(&mut src);

        src.pages.push_back(Err(SourceError::CursorExpired));
        src.page(vec![Change::Upsert(a)], "c9", false, true);
        let r = fx.sync(&mut src);

        assert!(r.cursor_reset);
        assert_eq!(src.cursors_asked[1..], [Some("c1".into()), None]);
        assert_eq!((r.unchanged, r.deleted), (1, 1));
        assert!(fx.read("b").is_none());
    }

    #[test]
    fn rate_limits_are_retried_with_capped_waits() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "a");
        src.pages.push_back(Err(SourceError::RateLimited {
            retry_after: Some(Duration::from_secs(600)),
        }));
        src.page(vec![Change::Upsert(a)], "c1", false, true);
        src.fetch_errors
            .push_back(SourceError::RateLimited { retry_after: None });
        let r = fx.sync(&mut src);
        assert_eq!(r.created, 1);
        assert_eq!(
            *fx.waits.borrow(),
            [Duration::from_secs(30), Duration::from_secs(1)]
        );
    }

    #[test]
    fn a_bad_object_in_a_listing_is_skipped_not_fatal() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "a");
        let b = src.blob("b", "v1", "b");
        let mut big = src.blob("big", "v1", "x");
        big.size = Some(4096);
        let file = src.blob("dir", "v1", "file");
        let nested = src.blob("dir/inner", "v1", "under a file");
        src.page(
            vec![
                Change::Upsert(b.clone()),
                Change::Upsert(a),
                Change::Upsert(big),
                Change::Upsert(file),
                Change::Upsert(nested),
            ],
            "c1",
            false,
            true,
        );
        // b fails once (e.g. an archived S3 object); a downloads.
        src.fetch_errors
            .push_back(SourceError::Other(anyhow::anyhow!("InvalidObjectState")));
        let r = fx.sync(&mut src);
        assert_eq!(r.created, 2, "a and dir: {r:?}");
        assert_eq!(r.skipped.len(), 3, "{r:?}");
        assert!(r.skipped[0].starts_with("b: "), "{r:?}");
        assert!(r.skipped[1].contains("over the 1024 byte limit"), "{r:?}");
        assert!(r.skipped[2].starts_with("dir/inner: "), "{r:?}");

        // The cursor moved on, and the next listing retries b.
        src.page(vec![Change::Upsert(b)], "c2", false, true);
        let r = fx.sync(&mut src);
        assert_eq!(src.cursors_asked.last(), Some(&Some("c1".to_string())));
        assert_eq!((r.created, fx.read("b").as_deref()), (1, Some("b")));
    }

    #[test]
    fn fetch_errors_on_delta_pages_and_auth_errors_still_stop() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "a");
        src.page(vec![Change::Upsert(a.clone())], "c1", false, false);
        src.fetch_errors
            .push_back(SourceError::Other(anyhow::anyhow!("boom")));
        let opts = fx.opts();
        assert!(fx.engine.sync(&mut src, &opts).is_err());

        src.page(vec![Change::Upsert(a)], "c1", false, true);
        src.fetch_errors
            .push_back(SourceError::Auth("HTTP 403 AccessDenied".into()));
        assert!(fx.engine.sync(&mut src, &opts).is_err());
    }

    #[test]
    fn giving_up_keeps_the_old_cursor() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "a");
        src.page(vec![Change::Upsert(a)], "c1", false, true);
        fx.sync(&mut src);
        let b = src.blob("b", "v1", "b");
        src.page(vec![Change::Upsert(b)], "c2", true, false);
        for _ in 0..3 {
            src.pages
                .push_back(Err(SourceError::RateLimited { retry_after: None }));
        }
        let opts = fx.opts();
        assert!(fx.engine.sync(&mut src, &opts).is_err());
        assert_eq!(fx.engine.state.cursor().unwrap().as_deref(), Some("c1"));
        assert_eq!(
            fx.read("b").as_deref(),
            Some("b"),
            "applied pages stay applied"
        );
    }

    #[test]
    fn unsafe_and_taken_paths_are_skipped() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let mut evil = src.blob("evil", "v1", "x");
        evil.path = "../../etc/passwd".into();
        let a = src.blob("a", "v1", "a");
        let mut twin = src.blob("twin", "v1", "twin");
        twin.path = "a".into();
        src.page(
            vec![
                Change::Upsert(evil),
                Change::Upsert(a),
                Change::Upsert(twin),
            ],
            "c1",
            false,
            true,
        );
        let r = fx.sync(&mut src);
        assert_eq!(r.created, 1);
        assert_eq!(r.skipped.len(), 2, "{:?}", r.skipped);
        assert_eq!(fx.read("a").as_deref(), Some("a"));
        assert!(!fx.dir.path().join("etc").exists());
    }

    #[test]
    fn auth_errors_stop_the_sync() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        src.pages.push_back(Err(SourceError::Auth("401".into())));
        let opts = fx.opts();
        let err = fx.engine.sync(&mut src, &opts).unwrap_err();
        assert!(
            format!("{err:#}").contains("authentication failed"),
            "{err:#}"
        );
        assert!(fx.waits.borrow().is_empty());
    }

    fn conflict_copies(fx: &Fx, name: &str) -> usize {
        std::fs::read_dir(fx.path(""))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{name}.conflict-"))
            })
            .count()
    }

    #[test]
    fn a_failed_fetch_leaves_no_conflict_copy() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "remote 1");
        src.page(vec![Change::Upsert(a)], "c1", false, true);
        fx.sync(&mut src);
        std::fs::write(fx.path("a"), "my local edit").unwrap();

        let a2 = src.blob("a", "v2", "remote 2");
        src.page(vec![Change::Upsert(a2.clone())], "c2", false, false);
        src.fetch_errors.push_back(SourceError::Auth("401".into()));
        let opts = fx.opts();
        assert!(fx.engine.sync(&mut src, &opts).is_err());
        assert_eq!(conflict_copies(&fx, "a"), 0);
        assert_eq!(fx.read("a").as_deref(), Some("my local edit"));

        src.page(vec![Change::Upsert(a2)], "c2", false, false);
        let r = fx.sync(&mut src);
        assert_eq!(r.conflicts.len(), 1, "{:?}", r.conflicts);
        assert_eq!(conflict_copies(&fx, "a"), 1);
        assert_eq!(fx.read("a").as_deref(), Some("remote 2"));
    }

    #[test]
    fn a_local_copy_of_the_new_content_is_no_conflict() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let a = src.blob("a", "v1", "remote 1");
        src.page(vec![Change::Upsert(a)], "c1", false, true);
        fx.sync(&mut src);
        // The same edit made locally and upstream (e.g. a `git pull` elsewhere).
        std::fs::write(fx.path("a"), "remote 2").unwrap();
        let a2 = src.blob("a", "v2", "remote 2");
        src.page(vec![Change::Upsert(a2)], "c2", false, false);
        let r = fx.sync(&mut src);
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
        assert_eq!(conflict_copies(&fx, "a"), 0);
        assert_eq!(r.updated, 1);
    }

    #[test]
    fn a_failed_rename_keeps_the_old_row() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        let old = src.blob("old", "v1", "one");
        src.page(vec![Change::Upsert(old)], "c1", false, true);
        fx.sync(&mut src);

        // Renamed and changed: the move happens, then the fetch fails.
        src.blobs
            .insert(("new".into(), "v2".into()), b"two".to_vec());
        let rename = Change::Rename {
            from_key: "old".into(),
            object: obj("new", "new", "v2"),
        };
        src.page(vec![rename.clone()], "c2", false, false);
        src.fetch_errors.push_back(SourceError::Auth("401".into()));
        let opts = fx.opts();
        assert!(fx.engine.sync(&mut src, &opts).is_err());
        assert!(fx.engine.state.get("old").unwrap().is_some());

        // The retried page still finds the old row and finishes the rename.
        src.page(vec![rename], "c2", false, false);
        let r = fx.sync(&mut src);
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
        assert_eq!(r.renamed, 1);
        assert_eq!(fx.read("new").as_deref(), Some("two"));
        assert!(fx.engine.state.get("old").unwrap().is_none());
    }

    #[test]
    fn a_path_freed_later_in_the_delta_is_used() {
        let mut fx = Fx::new();
        let mut src = Fake::default();
        // An id-keyed source: `b` moves onto the path `a` held, and the
        // delete of `a` comes after it.
        let a = src.blob("a", "v1", "a");
        let b = src.blob("b", "v1", "b");
        src.page(
            vec![Change::Upsert(a), Change::Upsert(b)],
            "c1",
            false,
            true,
        );
        fx.sync(&mut src);
        src.blobs.insert(("b".into(), "v1".into()), b"b".to_vec());
        src.page(
            vec![
                Change::Upsert(obj("b", "a", "v1")),
                Change::Delete { key: "a".into() },
            ],
            "c2",
            false,
            false,
        );
        let r = fx.sync(&mut src);
        assert!(r.skipped.is_empty(), "{:?}", r.skipped);
        assert_eq!((r.renamed, r.deleted), (1, 1), "{r:?}");
        assert_eq!(fx.read("a").as_deref(), Some("b"));
        assert!(fx.read("b").is_none());
    }
}
