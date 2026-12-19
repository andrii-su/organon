//! `prepare_edit`: what an agent should know before changing one file.
//!
//! Answers the pre-edit questions in one call (see docs/agent-use-cases.md,
//! U2–U5): is the file indexed and live, what depends on it, which tests
//! cover it, and who changed it recently and why. Paths are relative to the
//! session scope to keep the answer short.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use organon_core::{elsewhere, git, related};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::McpService;

/// Depth of the reverse-dependency walk behind `impact`.
const IMPACT_DEPTH: u8 = 3;
/// Commits listed by default.
const DEFAULT_COMMITS: usize = 3;
/// Time for checking other worktrees for uncommitted changes to the file
/// (after the repository-wide git calls; see `changes_elsewhere`).
const ELSEWHERE_BUDGET: Duration = Duration::from_millis(300);
/// Default and maximum length of each path list.
pub const DEFAULT_LIST: usize = 10;
const MAX_LIST: usize = 50;
/// Test signals that hold for most tests in a repository ("test file") or
/// for every test under a shared absolute prefix ("same area"); a test needs
/// a stronger one (name match, import edge) to be listed.
const WEAK_TEST_SIGNALS: [&str; 2] = ["test file", "same area"];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PrepareEditRequest {
    /// File to change: absolute, or relative to the session scope.
    pub path: String,
    /// Longest list of dependents, imports and tests (default 10, max 50).
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PrepareEditResponse {
    /// The file, relative to `root` when it is inside it.
    pub path: String,
    /// Session scope that relative paths start from; absent without a scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// "indexed" | "not_indexed" | "changed_since_index" | "missing_on_disk" | "not_found".
    pub file_status: String,
    /// born | active | dormant | archived | dead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    pub impact: ImpactSummary,
    /// Files this file imports or references.
    pub uses: Vec<String>,
    /// Likely tests, best first, with the signals that matched.
    pub tests: Vec<RelatedTest>,
    /// Newest commits touching the file (empty outside git).
    pub commits: Vec<Commit>,
    /// Other worktrees and unmerged branches changing the same file
    /// (likely merge conflicts), uncommitted ones first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elsewhere: Vec<ElsewhereChange>,

    /// The change source this file is mirrored from, with the newest synced
    /// revision and its author. Edit at the source: a sync replaces local
    /// edits (keeping them as a `.conflict-*` copy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::SourceInfo>,
    /// Reasons the answer may be incomplete. Read before trusting `impact`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImpactSummary {
    /// none | low | medium | high, from the number of dependents.
    pub risk: String,
    /// Files importing this file directly.
    pub direct: usize,
    /// Direct plus transitive dependents (up to 3 hops).
    pub total: usize,
    /// Dependents, direct ones first, up to `limit`.
    pub dependents: Vec<String>,
    /// Dependents left out of `dependents`; `get_impact` lists all.
    #[serde(skip_serializing_if = "is_zero")]
    pub more: usize,
}

/// A commit that touched the file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Commit {
    pub hash: String,
    pub author: String,
    /// YYYY-MM-DD.
    pub date: String,
    pub subject: String,
}

impl From<git::CommitInfo> for Commit {
    fn from(c: git::CommitInfo) -> Self {
        Self {
            hash: c.hash,
            author: c.author,
            date: c.date,
            subject: c.subject,
        }
    }
}

/// Another line of work changing the same file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ElsewhereChange {
    /// Branch, without the remote prefix when a local copy exists.
    pub branch: String,
    /// Worktree where the branch is checked out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// Uncommitted state of the file there: modified, added, deleted, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncommitted: Option<String>,
    /// Minutes since the file was written in that worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes_ago: Option<u64>,
    /// Commits touching the file on the branch and not in ours.
    #[serde(skip_serializing_if = "is_zero")]
    pub commits: usize,
    /// The newest of those commits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<Commit>,
}

impl From<elsewhere::Change> for ElsewhereChange {
    fn from(c: elsewhere::Change) -> Self {
        Self {
            branch: c.branch,
            worktree: c.worktree.map(|w| w.display().to_string()),
            uncommitted: c.uncommitted,
            minutes_ago: c.minutes_ago,
            commits: c.commits,
            last: c.last.map(Commit::from),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RelatedTest {
    pub path: String,
    pub why: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl McpService {
    /// One-call briefing before editing `path`.
    pub fn prepare_edit(&self, path: &str, limit: usize) -> Result<PrepareEditResponse> {
        let limit = limit.clamp(1, MAX_LIST);
        let path = self.resolve_path(path);
        let impact = self.get_impact(&path, IMPACT_DEPTH)?;
        let graph = self.open_graph()?;
        let entity = graph.get_by_path(&path)?;
        let file_status =
            crate::file_status(&path, entity.as_ref(), &self.config, self.scope.as_deref());

        let dependent_paths: Vec<String> = impact
            .entries
            .iter()
            .filter_map(|e| e.get("path").and_then(|p| p.as_str()))
            .map(|p| self.display_path(p))
            .collect();
        let more = dependent_paths.len().saturating_sub(limit);

        let mut uses: Vec<String> = graph
            .get_relations(&path)?
            .into_iter()
            .filter(|(from, to, _)| *from == path && self.path_in_scope(to))
            .map(|(_, to, _)| self.display_path(&to))
            .collect();
        uses.sort();
        uses.dedup();
        uses.truncate(limit);

        let tests = related::discover_related_tests(&graph, std::slice::from_ref(&path), MAX_LIST)?
            .into_iter()
            .filter(|t| self.path_in_scope(&t.path))
            .filter_map(|t| {
                let why: Vec<_> = t
                    .reasons
                    .into_iter()
                    .filter(|r| !WEAK_TEST_SIGNALS.contains(&r.as_str()))
                    .collect();
                (!why.is_empty()).then(|| RelatedTest {
                    path: self.display_path(&t.path),
                    why: why.join(", "),
                })
            })
            .take(limit)
            .collect();

        let found = elsewhere::changes_elsewhere(
            Path::new(&path),
            self.config.agents.elsewhere_window_days,
            ELSEWHERE_BUDGET,
        );
        let source = self
            .mirrored_file(&path)
            .as_ref()
            .and_then(crate::SourceInfo::from_mirrored);
        let mut warnings = impact.warnings;
        warnings.extend(elsewhere::conflict_warning(&found));
        if let Some(source) = &source {
            warnings.push(format!(
                "mirrored from source {} ({}): the next sync replaces local edits, \
                 keeping them as a .conflict copy; change it at the source",
                source.source, source.kind
            ));
        }
        Ok(PrepareEditResponse {
            path: self.display_path(&path),
            root: self.scope.as_ref().map(|s| s.display().to_string()),
            file_status: file_status.to_string(),
            lifecycle: entity.map(|e| e.lifecycle.as_str().to_string()),
            impact: ImpactSummary {
                risk: impact.risk_level,
                direct: impact.direct_dependents,
                total: impact.total,
                dependents: dependent_paths.into_iter().take(limit).collect(),
                more,
            },
            uses,
            tests,
            commits: git::recent_commits(Path::new(&path), DEFAULT_COMMITS)
                .into_iter()
                .map(Commit::from)
                .collect(),
            elsewhere: found
                .changes
                .into_iter()
                .take(limit)
                .map(ElsewhereChange::from)
                .collect(),
            source,
            warnings,
        })
    }

    /// `path` relative to the session scope when inside it, else unchanged.
    pub(crate) fn display_path(&self, path: &str) -> String {
        self.scope
            .as_ref()
            .and_then(|scope| Path::new(path).strip_prefix(scope).ok())
            .filter(|rel| !rel.as_os_str().is_empty())
            .map(|rel| rel.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string())
    }
}
