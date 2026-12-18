//! `organon source` — list and sync change sources (`[[sources]]` in config).

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use organon_core::config::{organon_home, OrgConfig};
use organon_core::sources::{SourceConfig, SyncEngine, SyncReport};

use crate::cli_types::SourceCmd;

pub(crate) fn cmd_source(action: SourceCmd) -> Result<()> {
    // Load strictly: a typo in [[sources]] must be reported, not ignored.
    let path = std::env::var_os("ORGANON_CONFIG")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| organon_home().join("config.toml"));
    let config = OrgConfig::load_from(&path)
        .with_context(|| format!("reading sources from {}", path.display()))?;
    match action {
        SourceCmd::List { json } => list(&config.sources, json),
        SourceCmd::Sync {
            name,
            allow_mass_delete,
            json,
        } => sync(&config.sources, name.as_deref(), allow_mass_delete, json),
        SourceCmd::Status { name, json } => status(&config.sources, name.as_deref(), json),
    }
}

fn list(sources: &[SourceConfig], json: bool) -> Result<()> {
    if json {
        let rows: Vec<_> = sources
            .iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "kind": s.kind_name(),
                    "mirror": s.mirror_dir(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if sources.is_empty() {
        println!("(no sources; add [[sources]] to config.toml, see docs/sources.md)");
    }
    for s in sources {
        println!(
            "{:<16} {:<7} {}",
            s.name,
            s.kind_name(),
            s.mirror_dir().display()
        );
    }
    Ok(())
}

/// The sources named `name` (all when `None`); an error when none match.
fn select<'a>(sources: &'a [SourceConfig], name: Option<&str>) -> Result<Vec<&'a SourceConfig>> {
    let selected: Vec<_> = sources
        .iter()
        .filter(|s| name.is_none_or(|n| s.name == n))
        .collect();
    if selected.is_empty() {
        match name {
            Some(n) => bail!("no source named {n:?} in config"),
            None => bail!("no [[sources]] in config"),
        }
    }
    Ok(selected)
}

fn status(sources: &[SourceConfig], name: Option<&str>, json: bool) -> Result<()> {
    let mut rows = Vec::new();
    for cfg in select(sources, name)? {
        let status = SyncEngine::status(&cfg.state_db())?;
        if json {
            rows.push(serde_json::json!({"name": cfg.name, "mirror": cfg.mirror_dir(), "last_sync": status}));
            continue;
        }
        match status {
            None => println!("{}: never synced", cfg.name),
            Some(st) => {
                let ago = unix_now().saturating_sub(st.finished_at);
                match (&st.report, &st.error) {
                    (_, Some(e)) => println!("{}: last sync failed {ago}s ago: {e}", cfg.name),
                    (Some(r), None) => {
                        println!(
                            "{}: last sync {ago}s ago, {} file(s) mirrored",
                            cfg.name, st.tracked
                        );
                        print_held(&cfg.name, r);
                    }
                    (None, None) => println!("{}: last sync {ago}s ago", cfg.name),
                }
            }
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    }
    Ok(())
}

fn sync(
    sources: &[SourceConfig],
    name: Option<&str>,
    allow_mass_delete: bool,
    json: bool,
) -> Result<()> {
    let selected = select(sources, name)?;
    let env = |key: &str| std::env::var(key).ok();
    let mut results = Vec::new();
    let mut failed = 0;
    for cfg in selected {
        let outcome = run_one(cfg, &env, allow_mass_delete);
        if json {
            results.push(match &outcome {
                Ok(r) => {
                    serde_json::json!({"name": cfg.name, "mirror": cfg.mirror_dir(), "report": r})
                }
                Err(e) => serde_json::json!({"name": cfg.name, "error": format!("{e:#}")}),
            });
        } else {
            print_outcome(cfg, &outcome);
        }
        failed += usize::from(outcome.is_err());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&results)?);
    }
    if failed > 0 {
        bail!("{failed} source(s) failed to sync");
    }
    Ok(())
}

/// Sources that `organon watch` over `roots` keeps in sync: those with
/// `sync_interval_secs` and a mirror inside one of the roots, so the watcher
/// indexes what they write. Others are reported and skipped.
pub(crate) fn watched_sources(sources: &[SourceConfig], roots: &[PathBuf]) -> Vec<SourceConfig> {
    let mut out = Vec::new();
    for cfg in sources.iter().filter(|s| s.sync_interval_secs.is_some()) {
        if let Err(e) = cfg.validate() {
            eprintln!("warning: source {} not synced: {e:#}", cfg.name);
        } else if !mirror_is_watched(&cfg.mirror_dir(), roots) {
            eprintln!(
                "source {}: not synced by this watcher (mirror {} is outside the watched roots)",
                cfg.name,
                cfg.mirror_dir().display()
            );
        } else {
            out.push(cfg.clone());
        }
    }
    out
}

/// Sync one source and log the outcome; errors are logged, not returned.
pub(crate) fn sync_logged(cfg: &SourceConfig) {
    let env = |key: &str| std::env::var(key).ok();
    match run_one(cfg, &env, false) {
        Ok(r) => {
            if r.created + r.updated + r.renamed + r.deleted > 0 {
                eprintln!(
                    "source {}: {} created, {} updated, {} renamed, {} deleted",
                    cfg.name, r.created, r.updated, r.renamed, r.deleted
                );
            }
            if let Some(reason) = &r.held_reason {
                eprintln!(
                    "warning: source {}: held back {} delete(s): {reason}; check the source, then run `organon source sync {} --allow-mass-delete`",
                    cfg.name, r.held_deletes, cfg.name
                );
            }
        }
        Err(e) => eprintln!("warning: source {} sync failed: {e:#}", cfg.name),
    }
}

/// One background loop per source: sleep for its interval, then sync.
pub(crate) fn schedule_source_sync(sources: Vec<SourceConfig>) -> Vec<JoinHandle<()>> {
    sources
        .into_iter()
        .filter_map(|cfg| {
            let secs = cfg.sync_interval_secs?;
            eprintln!("source {}: syncing every {secs}s", cfg.name);
            Some(std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(secs));
                sync_logged(&cfg);
            }))
        })
        .collect()
}

/// True when `mirror` is one of `roots` or inside one. The mirror may not
/// exist yet, so paths are compared as written (roots are canonical).
fn mirror_is_watched(mirror: &Path, roots: &[PathBuf]) -> bool {
    let mirror = mirror
        .canonicalize()
        .unwrap_or_else(|_| mirror.to_path_buf());
    roots.iter().any(|root| mirror.starts_with(root))
}

fn run_one(
    cfg: &SourceConfig,
    env: &dyn Fn(&str) -> Option<String>,
    allow_mass_delete: bool,
) -> Result<SyncReport> {
    cfg.validate()?;
    let mut engine = SyncEngine::open(&cfg.mirror_dir(), &cfg.state_db())?;
    match cfg.open(env) {
        Ok(mut source) => engine.sync(source.as_mut(), &cfg.sync_options(allow_mass_delete)),
        Err(e) => {
            let failed = Err(e);
            engine.record(&cfg.name, &failed);
            failed
        }
    }
}

/// Explain held-back deletes and how to apply them.
fn print_held(name: &str, r: &SyncReport) {
    if let Some(reason) = &r.held_reason {
        println!("  ! held back {} delete(s): {reason}", r.held_deletes);
        println!(
            "    check the source config; to apply them: organon source sync {name} --allow-mass-delete"
        );
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn print_outcome(cfg: &SourceConfig, outcome: &Result<SyncReport>) {
    match outcome {
        Err(e) => eprintln!("{}: failed: {e:#}", cfg.name),
        Ok(r) => {
            println!(
                "{}: {} created, {} updated, {} renamed, {} deleted, {} unchanged{}",
                cfg.name,
                r.created,
                r.updated,
                r.renamed,
                r.deleted,
                r.unchanged,
                if r.cursor_reset {
                    " (full listing)"
                } else {
                    ""
                }
            );
            for line in r.conflicts.iter().chain(&r.skipped) {
                println!("  ! {line}");
            }
            print_held(&cfg.name, r);
            println!("  mirror: {}", cfg.mirror_dir().display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_must_be_inside_a_watched_root() {
        let roots = [PathBuf::from("/data/watched")];
        assert!(mirror_is_watched(Path::new("/data/watched"), &roots));
        assert!(mirror_is_watched(
            Path::new("/data/watched/notes/files"),
            &roots
        ));
        assert!(!mirror_is_watched(Path::new("/data/watched-other"), &roots));
        assert!(!mirror_is_watched(Path::new("/elsewhere"), &roots));
    }
}
