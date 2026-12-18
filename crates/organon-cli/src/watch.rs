//! `organon watch` and `organon daemon` — filesystem watcher and background daemon management.

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use anyhow::{bail, Context, Result};
use log::{info, warn};
use organon_core::{
    config::{HistoryConfig, OrgConfig},
    graph::Graph,
    ignore::IgnoreSet,
    scanner, LockRecover,
};

use crate::format::format_ts;
use crate::python;
use crate::search::python_env;
use crate::{organon_home, resolve_watch_roots, DaemonCmd};

/// Persisted metadata for a background watch daemon process.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub(crate) struct WatchDaemonMeta {
    pub id: String,
    pub pid: u32,
    pub roots: Vec<PathBuf>,
    pub db_path: PathBuf,
    pub log_path: PathBuf,
    pub pid_path: PathBuf,
    pub started_at: i64,
}

/// Start the filesystem watcher.
///
/// Performs an initial scan, optionally reconciles missed renames, kicks off the Python
/// indexer as a subprocess, and then enters the notify event loop.
pub(crate) fn cmd_watch(
    path: Option<PathBuf>,
    db_path: &Path,
    config: &OrgConfig,
    index_interval: Option<u64>,
    no_index: bool,
    detect_renames: bool,
    daemon: bool,
) -> Result<()> {
    let roots = resolve_watch_roots(path.as_deref(), config)?;
    if daemon {
        return spawn_watch_daemon(
            path.as_deref(),
            db_path,
            &roots,
            index_interval,
            no_index,
            detect_renames,
        );
    }

    let watch_roots: Vec<_> = roots
        .iter()
        .map(|root| {
            organon_core::watcher::WatchRoot::new(
                root.clone(),
                Arc::new(IgnoreSet::load(root, &config.watch.ignore_segments)),
            )
        })
        .collect();
    let index_interval = index_interval.unwrap_or(config.watch.index_interval_secs);

    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let joined_roots = roots
        .iter()
        .map(|root| root.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    info!(
        "organon watch: [{}] | db: {}",
        joined_roots,
        db_path.display()
    );
    let graph = Arc::new(Mutex::new(Graph::open(db_path.to_str().unwrap())?));
    // Drop content stored for sensitive files before a pattern covered them.
    if let Err(e) = graph.lock_recover().purge_sensitive_content() {
        eprintln!("warning: sensitive content purge failed: {e}");
    }

    // Reconcile before the full scan: files moved while no watcher ran are
    // still "new" here and get paired with their old entities by content
    // hash (keeping id, history and relationships); after the scan they
    // would already have fresh entities. It also removes entities for files
    // deleted in the meantime, which the upsert-only scan never does.
    // An empty DB (first start) has nothing to repair; the scan indexes it.
    let has_entities = graph.lock_recover().entity_count().unwrap_or(0) > 0;
    // Reconcile re-reads new, deleted, size/mtime-changed and unhashed files
    // and records newer access times, so after a clean reconcile the scan
    // would only re-hash unchanged files. It is skipped unless:
    // - this version has not fully scanned the root yet (the first start
    //   after an upgrade scans once, which also runs backfills such as text
    //   snapshots for files indexed by older versions);
    // - git timestamps are on (the stored mtime is a commit time, so
    //   reconcile only sees size changes).
    // A same-size edit within the same second as the stored mtime is
    // invisible to reconcile; it is picked up by the next scan or change.
    let mut reconciled = vec![false; watch_roots.len()];
    for (i, root) in watch_roots.iter().enumerate().filter(|_| has_entities) {
        match organon_core::freshness::reconcile(
            &graph,
            &root.path,
            &root.ignore_set,
            config.watch.use_git_timestamps,
        ) {
            Ok(s) => {
                if s.added + s.updated + s.removed + s.renamed > 0 {
                    eprintln!(
                        "reconciled {}: {} added, {} updated, {} renamed, {} removed",
                        root.path.display(),
                        s.added,
                        s.updated,
                        s.renamed,
                        s.removed
                    );
                }
                let root_key = root.path.to_string_lossy();
                let scanned_by_this_version = graph
                    .lock_recover()
                    .scan_mark(&root_key)
                    .ok()
                    .flatten()
                    .is_some_and(|v| v == env!("CARGO_PKG_VERSION"));
                reconciled[i] =
                    s.errors == 0 && !config.watch.use_git_timestamps && scanned_by_this_version;
            }
            Err(e) => eprintln!("warning: reconcile failed for {}: {e}", root.path.display()),
        }
    }
    // Sync sources before the scan so the scan indexes what they bring;
    // later syncs are picked up by the watcher.
    let synced_sources = crate::source_cmd::watched_sources(&config.sources, &roots);
    for source in &synced_sources {
        crate::source_cmd::sync_logged(source);
    }
    let mut stats = organon_core::scanner::ScanStats {
        total: 0,
        indexed: 0,
        skipped: 0,
        errors: 0,
    };
    for (root, _) in watch_roots
        .iter()
        .zip(&reconciled)
        .filter(|(_, done)| !**done)
    {
        let root_stats = scanner::scan(
            root.path.to_string_lossy().as_ref(),
            Arc::clone(&graph),
            &root.ignore_set,
            config.watch.use_git_timestamps,
        )?;
        stats.total += root_stats.total;
        stats.indexed += root_stats.indexed;
        stats.skipped += root_stats.skipped;
        stats.errors += root_stats.errors;
        if let Err(e) = graph
            .lock_recover()
            .set_scan_mark(&root.path.to_string_lossy(), env!("CARGO_PKG_VERSION"))
        {
            eprintln!(
                "warning: could not record the scan of {}: {e}",
                root.path.display()
            );
        }
    }
    let up_to_date = reconciled.iter().filter(|done| **done).count();
    if up_to_date < watch_roots.len() {
        eprintln!(
            "indexed {} files ({} skipped, {} errors)",
            stats.indexed, stats.skipped, stats.errors
        );
    }
    if up_to_date > 0 {
        eprintln!("{up_to_date} root(s) up to date after reconcile; full scan skipped");
    }

    if detect_renames {
        for root in &watch_roots {
            let root_str = root.path.to_string_lossy();
            match scanner::reconcile_renames(&root_str, Arc::clone(&graph)) {
                Ok(n) if n > 0 => eprintln!("reconciled {n} rename(s) in {root_str}"),
                Ok(_) => {}
                Err(e) => eprintln!("warning: rename reconciliation failed: {e}"),
            }
        }
    }

    let _reconcile_handle = (config.watch.reconcile_interval_secs > 0).then(|| {
        organon_core::freshness::schedule_reconcile(
            Arc::clone(&graph),
            watch_roots
                .iter()
                .map(|r| (r.path.clone(), Arc::clone(&r.ignore_set)))
                .collect(),
            Duration::from_secs(config.watch.reconcile_interval_secs),
            config.watch.use_git_timestamps,
        )
    });

    scanner::refresh_lifecycle(Arc::clone(&graph), &config.lifecycle)?;
    archive_history(Arc::clone(&graph), &config.history)?;

    let _refresh_handle =
        scanner::schedule_lifecycle_refresh(Arc::clone(&graph), 6, config.lifecycle.clone());
    let _archive_handle = schedule_history_archive(Arc::clone(&graph), config.history.clone());
    let _source_handles = crate::source_cmd::schedule_source_sync(synced_sources);

    let mut indexer_child = if !no_index {
        let envs = python_env(config);
        match python::spawn_indexer_with_env(db_path, Some(index_interval), &roots, &envs) {
            Ok(child) => {
                eprintln!(
                    "indexer started (every {}s, pid {})",
                    index_interval,
                    child.id()
                );
                Some(child)
            }
            Err(e) => {
                eprintln!(
                    "warning: could not start indexer: {e}\nFix the Python setup above, then run \
                     `organon index --watch {index_interval}`."
                );
                None
            }
        }
    } else {
        eprintln!(
            "indexer disabled (--no-index). Run `organon index --watch {index_interval}` manually."
        );
        None
    };

    let result =
        organon_core::watcher::watch_many(&watch_roots, graph, config.watch.use_git_timestamps);
    if let Some(mut child) = indexer_child.take() {
        // A normal watcher shutdown must not leave a detached Python indexer
        // running against a database that is no longer being refreshed.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn archive_history(graph: Arc<Mutex<Graph>>, config: &HistoryConfig) -> Result<()> {
    let graph = graph
        .lock()
        .map_err(|_| anyhow::anyhow!("graph lock poisoned"))?;
    if config.archive_after_days > 0 {
        let age = config
            .archive_after_days
            .saturating_mul(86_400)
            .min(i64::MAX as u64) as i64;
        let cutoff = unix_now().saturating_sub(age);
        let moved = graph.archive_history_before(cutoff)?;
        if moved > 0 {
            info!("archived {moved} old history entries");
        }
    }
    let stats = graph.history_storage_stats()?;
    let threshold = config.warn_at_mb.saturating_mul(1_048_576);
    if threshold > 0 && (stats.active_bytes >= threshold || stats.archive_bytes >= threshold) {
        warn!("history storage is large: active ~{} MiB ({} entries), archive ~{} MiB ({} entries); consider reviewing retention settings", stats.active_bytes / 1_048_576, stats.active_entries, stats.archive_bytes / 1_048_576, stats.archive_entries);
    }
    Ok(())
}

fn schedule_history_archive(
    graph: Arc<Mutex<Graph>>,
    config: HistoryConfig,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(6 * 3600));
        if let Err(error) = archive_history(Arc::clone(&graph), &config) {
            warn!("history archive refresh failed: {error}");
        }
    })
}

/// Dispatch daemon subcommands.
pub(crate) fn cmd_daemon(action: DaemonCmd) -> Result<()> {
    match action {
        DaemonCmd::Autostart { .. } => unreachable!("autostart is handled by main"),
        DaemonCmd::List => cmd_daemon_list(),
        DaemonCmd::Status { id } => cmd_daemon_status(id.as_deref()),
        DaemonCmd::Stop { id } => cmd_daemon_stop(&id),
        DaemonCmd::Logs { id, lines } => cmd_daemon_logs(&id, lines),
    }
}

fn cmd_daemon_list() -> Result<()> {
    let daemons = load_daemons()?;
    if daemons.is_empty() {
        println!("(no watch daemons)");
        return Ok(());
    }

    println!("{:<18}  {:>7}  {:<8}  ROOTS", "ID", "PID", "STATE");
    println!("{}", "-".repeat(96));
    for meta in daemons {
        let state = if process_alive(meta.pid) {
            "running"
        } else {
            "stale"
        };
        println!(
            "{:<18}  {:>7}  {:<8}  {}",
            meta.id,
            meta.pid,
            state,
            format_roots(&meta.roots)
        );
    }
    Ok(())
}

fn cmd_daemon_status(id: Option<&str>) -> Result<()> {
    let daemons = load_daemons()?;
    if daemons.is_empty() {
        println!("(no watch daemons)");
        return Ok(());
    }

    let selected = if let Some(id) = id {
        vec![resolve_daemon(&daemons, id)?]
    } else {
        daemons.iter().collect()
    };

    for (idx, meta) in selected.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        let state = if process_alive(meta.pid) {
            "running"
        } else {
            "stale"
        };
        println!("id:         {}", meta.id);
        println!("state:      {state}");
        println!("pid:        {}", meta.pid);
        println!("started:    {}", format_ts(meta.started_at));
        println!("db:         {}", meta.db_path.display());
        println!("log:        {}", meta.log_path.display());
        println!("pidfile:    {}", meta.pid_path.display());
        println!("roots:");
        for root in &meta.roots {
            println!("  {}", root.display());
        }
    }
    Ok(())
}

fn cmd_daemon_stop(id: &str) -> Result<()> {
    let daemons = load_daemons()?;
    let meta = resolve_daemon(&daemons, id)?;

    if process_alive(meta.pid) {
        terminate_process(meta.pid)?;
        wait_for_process_exit(meta.pid, Duration::from_secs(2));
        println!("sent SIGTERM to daemon {} (pid {})", meta.id, meta.pid);
    } else {
        println!("daemon {} is not running; removing stale files", meta.id);
    }

    remove_daemon_files(meta)?;
    Ok(())
}

fn cmd_daemon_logs(id: &str, lines: usize) -> Result<()> {
    let daemons = load_daemons()?;
    let meta = resolve_daemon(&daemons, id)?;
    if !meta.log_path.exists() {
        bail!("log not found: {}", meta.log_path.display());
    }
    let content = fs::read_to_string(&meta.log_path)?;
    let tail: Vec<&str> = content.lines().rev().take(lines).collect();
    for line in tail.into_iter().rev() {
        println!("{line}");
    }
    Ok(())
}

/// Spawn `organon watch` as a detached background process.
fn spawn_watch_daemon(
    path: Option<&Path>,
    db_path: &Path,
    roots: &[PathBuf],
    index_interval: Option<u64>,
    no_index: bool,
    detect_renames: bool,
) -> Result<()> {
    if roots.is_empty() {
        bail!("no watch roots resolved");
    }

    let daemon_dir = organon_home().join("daemon");
    std::fs::create_dir_all(&daemon_dir)?;
    let id = watch_roots_id(roots);
    let pid_path = daemon_dir.join(format!("watch-{id}.pid"));
    let log_path = daemon_dir.join(format!("watch-{id}.log"));

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log.try_clone()?;

    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("--db")
        .arg(db_path)
        .arg("watch")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    if let Some(path) = path {
        cmd.arg(path);
    }
    if let Some(secs) = index_interval {
        cmd.arg("--index-interval").arg(secs.to_string());
    }
    if no_index {
        cmd.arg("--no-index");
    }
    if detect_renames {
        cmd.arg("--detect-renames");
    }

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            // Create a new session so the daemon outlives the terminal.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let pid = child.id();
    std::fs::write(&pid_path, format!("{}\n", child.id()))?;
    let meta_path = daemon_meta_path(&daemon_dir, &id);
    let meta = WatchDaemonMeta {
        id: id.clone(),
        pid,
        roots: roots.to_vec(),
        db_path: db_path.to_path_buf(),
        log_path: log_path.clone(),
        pid_path: pid_path.clone(),
        started_at: unix_now(),
    };
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta)?)?;

    let joined_roots = roots
        .iter()
        .map(|root| root.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    println!("watch daemon started");
    println!("  id:   {id}");
    println!("  pid:  {pid}");
    println!("  roots: {joined_roots}");
    println!("  log:  {}", log_path.display());
    println!("  pidfile: {}", pid_path.display());
    println!("  meta: {}", meta_path.display());
    Ok(())
}

fn load_daemons() -> Result<Vec<WatchDaemonMeta>> {
    let daemon_dir = organon_home().join("daemon");
    if !daemon_dir.exists() {
        return Ok(Vec::new());
    }

    let mut daemons = Vec::new();
    for entry in fs::read_dir(&daemon_dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_meta = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("watch-") && name.ends_with(".json"));
        if !is_meta {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        match serde_json::from_str::<WatchDaemonMeta>(&content) {
            Ok(meta) => daemons.push(meta),
            Err(err) => eprintln!(
                "warning: could not read daemon metadata {}: {err}",
                path.display()
            ),
        }
    }
    daemons.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(daemons)
}

fn resolve_daemon<'a>(daemons: &'a [WatchDaemonMeta], id: &str) -> Result<&'a WatchDaemonMeta> {
    let normalized = id.strip_prefix("watch-").unwrap_or(id);
    let matches: Vec<_> = daemons
        .iter()
        .filter(|meta| meta.id == normalized || meta.id.starts_with(normalized))
        .collect();
    match matches.as_slice() {
        [meta] => Ok(meta),
        [] => bail!("daemon not found: {id}"),
        _ => bail!("daemon id is ambiguous: {id}"),
    }
}

fn remove_daemon_files(meta: &WatchDaemonMeta) -> Result<()> {
    let daemon_dir = organon_home().join("daemon");
    for path in [
        meta.pid_path.clone(),
        daemon_meta_path(&daemon_dir, &meta.id),
    ] {
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn daemon_meta_path(daemon_dir: &Path, id: &str) -> PathBuf {
    daemon_dir.join(format!("watch-{id}.json"))
}

fn format_roots(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|root| root.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Stable short ID derived from the sorted set of watch root paths.
fn watch_roots_id(roots: &[PathBuf]) -> String {
    let mut normalized: Vec<String> = roots
        .iter()
        .map(|root| root.to_string_lossy().to_string())
        .collect();
    normalized.sort();
    let mut hasher = DefaultHasher::new();
    normalized.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn terminate_process(pid: u32) -> Result<()> {
    // `spawn_watch_daemon` calls `setsid`, so the daemon PID is also the
    // process-group ID. Terminate the whole group to avoid orphaning the
    // Python indexer spawned by the watcher.
    let rc = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()).context("failed to terminate daemon")?
    }
}

#[cfg(not(unix))]
fn terminate_process(_pid: u32) -> Result<()> {
    bail!("daemon stop is not supported on this platform")
}

fn wait_for_process_exit(pid: u32, timeout: Duration) {
    let started = SystemTime::now();
    while process_alive(pid) {
        if started.elapsed().unwrap_or_default() >= timeout {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
