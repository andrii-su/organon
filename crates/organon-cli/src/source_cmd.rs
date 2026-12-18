//! `organon source` — list and sync change sources (`[[sources]]` in config).

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use organon_core::config::{organon_home, OrgConfig};
use organon_core::sources::{SourceConfig, SyncEngine, SyncOptions, SyncReport};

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
        SourceCmd::Sync { name, json } => sync(&config.sources, name.as_deref(), json),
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

fn sync(sources: &[SourceConfig], name: Option<&str>, json: bool) -> Result<()> {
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
    let env = |key: &str| std::env::var(key).ok();
    let mut results = Vec::new();
    let mut failed = 0;
    for cfg in selected {
        let outcome = run_one(cfg, &env);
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

fn run_one(cfg: &SourceConfig, env: &dyn Fn(&str) -> Option<String>) -> Result<SyncReport> {
    let mut source = cfg.open(env)?;
    let mut engine = SyncEngine::open(&cfg.mirror_dir(), &cfg.state_db())?;
    engine.sync(source.as_mut(), &SyncOptions::default())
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
            println!("  mirror: {}", cfg.mirror_dir().display());
        }
    }
}
