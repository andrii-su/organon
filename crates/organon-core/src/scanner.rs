use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::{info, warn};
use rayon::prelude::*;
use walkdir::WalkDir;

use crate::config::LifecycleConfig;
use crate::entity::Entity;
use crate::graph::{snapshot_text, Graph};
use crate::ignore::{is_ignored_default, IgnoreSet};
use crate::LockRecover;

pub const MAX_FILE_SIZE: u64 = 100 * 1024 * 1024; // 100 MB

/// Files written per transaction during a scan.
const WRITE_BATCH: usize = 256;

pub struct ScanStats {
    pub total: usize,
    pub indexed: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// Walk `root`, upsert all files into graph. Parallel via rayon.
/// Uses `ignore_set` for layered ignore logic (built-in + extra + .organonignore).
pub fn scan(
    root: &str,
    graph: Arc<Mutex<Graph>>,
    ignore_set: &IgnoreSet,
    use_git_timestamps: bool,
) -> Result<ScanStats> {
    info!("scanning: {root}");

    let paths: Vec<_> = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter(|e| !ignore_set.is_ignored(e.path()))
        .map(|e| e.path().to_path_buf())
        .collect();

    let total = paths.len();
    info!("found {total} files, indexing...");

    let skipped = std::sync::atomic::AtomicUsize::new(0);
    let mut indexed = 0;
    let mut errors = 0;

    // Files are read and hashed in parallel; one writer stores them in
    // batches, one transaction each, holding the graph lock per batch only.
    let (tx, rx) = std::sync::mpsc::sync_channel::<(String, Result<(Entity, Option<String>)>)>(
        // Bounded so a scan holds at most ~2 batches of snapshot text
        // (≤ 256 KB per file) in memory.
        WRITE_BATCH,
    );
    std::thread::scope(|scope| {
        let skipped = &skipped;
        let paths = &paths;
        scope.spawn(move || {
            paths.par_iter().for_each_with(tx, |tx, path| {
                if let Ok(meta) = std::fs::metadata(path) {
                    if meta.len() > MAX_FILE_SIZE {
                        skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
                let path_str = path.to_string_lossy().to_string();
                let file =
                    Entity::from_path_with_options(&path_str, use_git_timestamps).map(|entity| {
                        let text = snapshot_text(&entity);
                        (entity, text)
                    });
                let _ = tx.send((path_str, file));
            });
        });

        let mut batch = Vec::with_capacity(WRITE_BATCH);
        let mut flush = |batch: &mut Vec<(Entity, Option<String>)>, errors: &mut usize| {
            if batch.is_empty() {
                return;
            }
            match graph.lock_recover().upsert_scanned_batch(batch) {
                Ok(failed) => {
                    for (path, e) in &failed {
                        warn!("upsert error {path}: {e:?}");
                    }
                    *errors += failed.len();
                    indexed += batch.len() - failed.len();
                }
                Err(e) => {
                    warn!("upsert error for {} files: {e:?}", batch.len());
                    *errors += batch.len();
                }
            }
            batch.clear();
        };
        for (path_str, file) in rx {
            match file {
                Ok(file) => {
                    batch.push(file);
                    if batch.len() >= WRITE_BATCH {
                        flush(&mut batch, &mut errors);
                    }
                }
                Err(e) => {
                    warn!("entity error {path_str}: {e:?}");
                    errors += 1;
                }
            }
        }
        flush(&mut batch, &mut errors);
    });

    let stats = ScanStats {
        total,
        indexed,
        skipped: skipped.into_inner(),
        errors,
    };

    info!(
        "scan done: {} indexed, {} skipped, {} errors (total {})",
        stats.indexed, stats.skipped, stats.errors, stats.total
    );

    Ok(stats)
}

/// Recompute lifecycle for all entities already in DB, using configurable thresholds.
pub fn refresh_lifecycle(graph: Arc<Mutex<Graph>>, lc: &LifecycleConfig) -> Result<usize> {
    use crate::lifecycle::compute_state;
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;

    let entities = graph.lock_recover().all()?;
    let mut updated = 0;

    for mut entity in entities {
        let new_state = if Path::new(&entity.path).exists() {
            compute_state(entity.accessed_at, now, lc.dormant_days, lc.archive_days)
        } else {
            crate::entity::LifecycleState::Dead
        };
        if new_state != entity.lifecycle {
            entity.lifecycle = new_state;
            graph.lock_recover().upsert(&entity)?;
            updated += 1;
        }
    }

    info!("lifecycle refresh: {updated} entities updated");
    Ok(updated)
}

/// Spawn a background thread that calls `refresh_lifecycle` every `interval_hours`.
pub fn schedule_lifecycle_refresh(
    graph: Arc<Mutex<Graph>>,
    interval_hours: u64,
    lc: LifecycleConfig,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let interval = std::time::Duration::from_secs(interval_hours * 3600);
        loop {
            std::thread::sleep(interval);
            match refresh_lifecycle(Arc::clone(&graph), &lc) {
                Ok(n) => info!("scheduled lifecycle refresh: {n} entities updated"),
                Err(e) => warn!("scheduled lifecycle refresh error: {e:?}"),
            }
        }
    })
}

/// After a full scan, detect renames the file-watcher may have missed.
///
/// Matches entities present in the DB (within `root`) whose paths are no
/// longer on disk against newly-scanned paths that share the same
/// `content_hash`.  Only performs an unambiguous rename (exactly one
/// on-disk candidate for a given hash that has no entity yet).
///
/// Should be called *after* `scan()` so the DB already holds fresh hashes.
/// Returns the number of renames applied.
pub fn reconcile_renames(root: &str, graph: Arc<Mutex<Graph>>) -> Result<usize> {
    let root_prefix = std::fs::canonicalize(root)
        .unwrap_or_else(|_| std::path::PathBuf::from(root))
        .to_string_lossy()
        .to_string();

    let all = graph.lock_recover().all()?;

    // Group on-disk entities by content_hash (hash → paths that exist on FS).
    let mut hash_to_disk_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in all.iter().filter(|e| e.path.starts_with(&root_prefix)) {
        if std::path::Path::new(&e.path).exists() {
            if let Some(h) = &e.content_hash {
                // Skip size-based pseudo-hashes: equal-size large files collide
                // and would be reconciled as spurious renames.
                if crate::entity::is_pseudo_hash(h) {
                    continue;
                }
                hash_to_disk_paths
                    .entry(h.clone())
                    .or_default()
                    .push(e.path.clone());
            }
        }
    }

    // Entities within root that are missing from disk and not already dead.
    let missing: Vec<_> = all
        .iter()
        .filter(|e| e.path.starts_with(&root_prefix))
        .filter(|e| !Path::new(&e.path).exists())
        .filter(|e| !matches!(e.lifecycle, crate::entity::LifecycleState::Dead))
        .filter(|e| e.content_hash.is_some())
        .collect();

    let mut renames = 0;
    for entity in missing {
        let hash = entity.content_hash.as_deref().unwrap();
        let Some(disk_paths) = hash_to_disk_paths.get(hash) else {
            continue;
        };
        // Only rename if the hash maps to exactly one on-disk path that
        // differs from the entity's current (missing) path.
        let candidates: Vec<_> = disk_paths
            .iter()
            .filter(|p| p.as_str() != entity.path)
            .collect();
        if candidates.len() != 1 {
            continue; // ambiguous or none
        }
        let new_path = candidates[0];
        // Skip if the target already has its own entity (would be a conflict).
        if graph
            .lock_recover()
            .get_by_path(new_path)?
            .map(|e| e.path != entity.path)
            .unwrap_or(false)
        {
            continue;
        }
        match graph.lock_recover().rename_entity(&entity.path, new_path) {
            Ok(_) => {
                info!("scan: rename continuity {} → {}", entity.path, new_path);
                renames += 1;
            }
            Err(e) => warn!("scan: rename continuity error: {e}"),
        }
    }

    if renames > 0 {
        info!("reconcile_renames: {renames} rename(s) applied");
    }
    Ok(renames)
}

/// Legacy convenience — uses default ignore logic (no .organonignore, no config extras).
pub fn is_ignored(path: &std::path::Path) -> bool {
    is_ignored_default(path)
}
