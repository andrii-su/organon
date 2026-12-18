//! Agent-oriented commands: `related-tests` and `plan`.
//!
//! These commands are designed to be called by AI agents (via MCP or CLI) to discover
//! test coverage and build a structured change plan for a task.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use organon_core::config::OrgConfig;
use organon_core::related::{discover_related_tests, TestCandidate};

use crate::graph_cmds::impact_risk_level;
use crate::{open_graph, PlanFormat};

#[derive(Debug, serde::Serialize)]
struct RelatedTestsReport {
    inputs: Vec<String>,
    tests: Vec<TestCandidate>,
    commands: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
struct PlanSearchHit {
    path: String,
    score: f64,
}

#[derive(Debug, serde::Serialize)]
struct PlanImpact {
    path: String,
    risk_level: &'static str,
    dependents: usize,
    direct_dependents: usize,
}

#[derive(Debug, serde::Serialize)]
struct ChangePlan {
    task: String,
    candidate_files: Vec<PlanSearchHit>,
    planned_files: Vec<String>,
    impact: Vec<PlanImpact>,
    related_tests: Vec<TestCandidate>,
    commands: Vec<String>,
    workflow: Vec<String>,
}

/// Discover test files related to the given source files.
///
/// Uses name matching, directory proximity, and import graph edges to rank candidates.
pub(crate) fn cmd_related_tests(
    paths: &[PathBuf],
    limit: usize,
    json: bool,
    db_path: &Path,
) -> Result<()> {
    let graph = open_graph(db_path)?;
    let inputs = normalize_input_paths(paths);
    let tests = discover_related_tests(&graph, &inputs, limit)?;
    let commands = discover_test_commands(paths);
    let report = RelatedTestsReport {
        inputs,
        tests,
        commands,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if report.tests.is_empty() {
        println!("no related tests found");
    } else {
        println!("{:<6}  PATH", "WHY");
        println!("{}", "-".repeat(96));
        for test in &report.tests {
            println!("{:<6}  {}", test.reasons.join(","), test.path);
        }
    }
    if !report.commands.is_empty() {
        println!("\ntest commands:");
        for command in &report.commands {
            println!("  {command}");
        }
    }
    Ok(())
}

/// Build a structured change plan combining search, impact analysis, and test discovery.
pub(crate) fn cmd_plan(
    task: &str,
    files: &[PathBuf],
    limit: usize,
    format: PlanFormat,
    db_path: &Path,
    _config: &OrgConfig,
) -> Result<()> {
    let graph = open_graph(db_path)?;
    let planned_files = normalize_input_paths(files);

    // FTS search to find candidate files related to the task description
    let mut candidate_files = graph
        .fts_search(task, None, limit)
        .unwrap_or_default()
        .into_iter()
        .map(|(path, score)| PlanSearchHit { path, score })
        .collect::<Vec<_>>();
    candidate_files.sort_by(|a, b| {
        a.score
            .partial_cmp(&b.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.path.cmp(&b.path))
    });

    let mut impact = Vec::new();
    for path in &planned_files {
        let entries = graph.reverse_deps(path, 3)?;
        let direct = entries.iter().filter(|entry| entry.depth == 1).count();
        impact.push(PlanImpact {
            path: path.clone(),
            risk_level: impact_risk_level(entries.len()),
            dependents: entries.len(),
            direct_dependents: direct,
        });
    }

    let related_tests = discover_related_tests(&graph, &planned_files, limit)?;
    let commands = discover_test_commands(files);
    let plan = ChangePlan {
        task: task.to_string(),
        candidate_files,
        planned_files,
        impact,
        related_tests,
        commands,
        workflow: vec![
            "review candidate files and current status".to_string(),
            "check impact for each planned edit".to_string(),
            "edit the smallest coherent set of files".to_string(),
            "run related tests first, then broader format/test checks".to_string(),
            "run `organon health` and `organon cleanup --dry-run` before handoff".to_string(),
        ],
    };

    if matches!(format, PlanFormat::Json) {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }

    println!("change plan: {}", plan.task);
    if !plan.candidate_files.is_empty() {
        println!("\ncandidate files:");
        for hit in &plan.candidate_files {
            println!("  {:.3}  {}", hit.score, hit.path);
        }
    }
    if !plan.planned_files.is_empty() {
        println!("\nplanned files:");
        for path in &plan.planned_files {
            println!("  {path}");
        }
    }
    if !plan.impact.is_empty() {
        println!("\nimpact:");
        for item in &plan.impact {
            println!(
                "  {}: {} risk ({} dependent(s), {} direct)",
                item.path, item.risk_level, item.dependents, item.direct_dependents
            );
        }
    }
    if !plan.related_tests.is_empty() {
        println!("\nrelated tests:");
        for test in &plan.related_tests {
            println!("  {}  ({})", test.path, test.reasons.join(", "));
        }
    }
    if !plan.commands.is_empty() {
        println!("\ncommands:");
        for command in &plan.commands {
            println!("  {command}");
        }
    }
    println!("\nworkflow:");
    for (idx, step) in plan.workflow.iter().enumerate() {
        println!("  {}. {step}", idx + 1);
    }
    Ok(())
}

fn normalize_input_paths(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.clone())
                .to_string_lossy()
                .to_string()
        })
        .collect()
}

fn discover_test_commands(paths: &[PathBuf]) -> Vec<String> {
    let mut commands = BTreeSet::new();
    let has_rs = paths
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "rs"));
    let has_py = paths
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "py"));

    if has_rs || Path::new("Cargo.toml").exists() {
        commands.insert("cargo test --workspace --all-targets".to_string());
    }
    if has_py || Path::new("pyproject.toml").exists() {
        commands.insert("uv run --group dev pytest".to_string());
    }
    commands.into_iter().collect()
}
