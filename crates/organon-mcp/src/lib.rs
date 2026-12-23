use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use axum::Router;
use chrono::NaiveDate;
use log::debug;
use organon_core::fresh::{hit_state, parse_bridge_search, HitState, RefreshStats};
use organon_core::{
    config::OrgConfig,
    entity::Entity,
    freshness,
    graph::{entity_matches_filter, FindFilter, Graph, HistoryEntry, HistoryEventQuery},
    ignore::IgnoreSet,
    python, LockRecover,
};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    schemars,
    schemars::JsonSchema,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
        },
    },
    ErrorData as McpError, Json, RoleServer, ServerHandler, ServiceExt,
};
use serde::{Deserialize, Serialize};

pub mod bridge;
pub mod content;
mod lines;
pub mod prepare;
pub mod symbols;
use bridge::{BridgeWorker, WorkerError, WorkerTimeouts};
pub use content::FileContent;
use content::WindowRequest;
pub use prepare::{PrepareEditRequest, PrepareEditResponse};

const MAX_MCP_RESULTS: usize = 100;
/// Files whose indexed text best matches a symbol name that are read for
/// its definition.
const SYMBOL_CANDIDATES: usize = 300;
/// Indexed code files read when the full-text index finds no definition
/// (files beyond it are not searched).
const SYMBOL_FALLBACK_FILES: usize = 2_000;
/// Most definitions `find_symbol` returns.
const MAX_SYMBOL_RESULTS: usize = 20;
const MAX_MCP_CONTEXT_BUDGET: usize = 100_000;
const MAX_MCP_GRAPH_DEPTH: u8 = 5;
/// How long an index freshness check is reused across requests.
const FRESHNESS_TTL: Duration = Duration::from_secs(30);
const FRESHNESS_EXAMPLES: usize = 10;
/// Above this many files the request-path freshness walk gives up ("unknown").
const FRESHNESS_MAX_FILES: usize = 20_000;
/// Python bridge worker limits. A warm reply gets 3 minutes; the first start
/// and first reply get 15, since they may sync the Python environment and
/// download the embedding model. An idle worker exits after 10 minutes, so an
/// idle MCP server does not hold the model in memory.
const BRIDGE_WORKER_TIMEOUTS: WorkerTimeouts = WorkerTimeouts {
    reply: Duration::from_secs(180),
    cold: Duration::from_secs(900),
    idle: Duration::from_secs(600),
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Vector,
    Fts,
    Hybrid,
}

/// Explanation block attached to a search hit when `explain=true`.
/// All fields are real signals from the ranking pipeline.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SearchExplanation {
    /// Raw vector similarity (0–1) before weight is applied
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_score: Option<f64>,
    /// vector_score × weight (0.7 hybrid, 1.0 vector-only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vector_contribution: Option<f64>,
    /// Raw BM25 rank from SQLite FTS5 (negative; lower = more relevant)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fts_rank: Option<f64>,
    /// Normalized FTS score: 1 / (1 + |rank|), range 0–1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fts_score: Option<f64>,
    /// fts_score × weight (0.3 hybrid, 1.0 fts-only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fts_contribution: Option<f64>,
    /// Query terms (lowercase) found verbatim in the file path
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_terms: Vec<String>,
    /// True when at least one query term appears in the file path
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub path_match: bool,
    /// Content snippet stored in the vector index (internal: used by
    /// `build_context`, left out of `search_files` answers)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    /// 2–5 human-readable reason lines
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchHit {
    pub path: String,
    pub score: f64,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<SearchExplanation>,
    /// The file changed on disk after it was indexed and this hit came from
    /// the text index only, which is not refreshed at query time. Re-read it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed_since_indexed: bool,
    /// Best matching lines of the file on disk, grep style: `12:text` for a
    /// match, `11-text` for context, `--` between blocks (`search_files`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryRouteFilesRequest {
    pub query: String,
    pub path_prefix: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum FileQueryKind {
    Route,
    Functionality,
    Model,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryFilesRequest {
    pub query: String,
    pub kind: FileQueryKind,
    pub path_prefix: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    /// Include vector-only candidates without a match percentage.
    pub include_semantic: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueryFilesResponse {
    pub items: Vec<RouteFileCandidate>,
    pub has_more: bool,
    pub coverage_note: String,
    /// E.g. semantic candidates that came from full-text search because the
    /// Python layer is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryHistoryEventsRequest {
    /// First UTC calendar date, inclusive (YYYY-MM-DD). Give this or `since`.
    pub from_date: Option<String>,
    /// Last UTC calendar date, inclusive (YYYY-MM-DD). Default: no limit.
    pub to_date: Option<String>,
    /// Only events recorded at or after this unix time (seconds). Pass the
    /// previous response's `latest` to see what changed since then.
    pub since: Option<i64>,
    /// `next_cursor` of the previous page; stable while new events arrive.
    pub cursor: Option<String>,
    pub path_prefix: Option<String>,
    /// created, modified, renamed, deleted, or lifecycle.
    pub event: Option<String>,
    pub include_archive: Option<bool>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueryHistoryEventsResponse {
    pub items: Vec<HistoryEventItem>,
    pub has_more: bool,
    /// Pass as `cursor` for the next page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Newest `recorded_at` on this page: pass as `since` to poll for newer
    /// events (events in that same second are returned again).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<i64>,
    pub coverage_note: String,
}

/// One history event, without content: `get_history` on the path has the
/// changed text.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HistoryEventItem {
    pub id: i64,
    /// created, modified, renamed, deleted, or lifecycle.
    pub event: String,
    pub path: String,
    pub recorded_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_lifecycle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_lifecycle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    /// First changed line of a text change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_line: Option<usize>,
    /// Lines replaced and lines written by that change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_lines: Option<usize>,
    /// Intermediate changes may be missing before this event.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub observation_gap: bool,
    /// Read from the history archive.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

impl From<HistoryEntry> for HistoryEventItem {
    fn from(entry: HistoryEntry) -> Self {
        let change = entry.text_change.as_ref();
        Self {
            id: entry.id,
            event: entry.event,
            path: entry.path,
            recorded_at: entry.recorded_at,
            old_path: entry.old_path,
            old_lifecycle: entry.old_lifecycle,
            new_lifecycle: entry.new_lifecycle,
            size_bytes: entry.size_bytes,
            changed_line: change.map(|c| c.start_line),
            removed_lines: change.map(|c| c.before.lines().count()),
            added_lines: change.map(|c| c.after.lines().count()),
            observation_gap: entry.observation_gap,
            archived: entry.archived,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct RouteFileCandidate {
    pub path: String,
    pub kind: String,
    pub match_percent: Option<u8>,
    pub reason: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueryRouteFilesResponse {
    pub items: Vec<RouteFileCandidate>,
    pub has_more: bool,
    pub coverage_note: String,
    pub index: IndexFreshness,
}

/// Whether the index matches the disk under the session scope.
///
/// Results from a stale index can be silently incomplete: files missing from
/// the index never show up as dependents or search hits.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct IndexFreshness {
    /// "fresh" | "stale" | "unknown"
    pub status: String,
    /// Files on disk that are not indexed.
    pub new: usize,
    /// Indexed files that are gone from disk.
    pub deleted: usize,
    /// Indexed files whose size or mtime changed since indexing.
    pub changed: usize,
    /// Up to 10 differing paths, unindexed files first.
    pub examples: Vec<String>,
    pub note: Option<String>,
}

impl Default for IndexFreshness {
    fn default() -> Self {
        Self::unknown("freshness not checked")
    }
}

impl IndexFreshness {
    fn unknown(note: impl Into<String>) -> Self {
        Self {
            status: "unknown".to_string(),
            new: 0,
            deleted: 0,
            changed: 0,
            examples: Vec::new(),
            note: Some(note.into()),
        }
    }

    fn from_drift(drift: &freshness::Drift, scope: &Path) -> Self {
        if drift.is_fresh() {
            return Self {
                status: "fresh".to_string(),
                new: 0,
                deleted: 0,
                changed: 0,
                examples: Vec::new(),
                note: None,
            };
        }
        let examples = drift
            .new
            .iter()
            .chain(&drift.changed)
            .chain(&drift.deleted)
            .take(FRESHNESS_EXAMPLES)
            .cloned()
            .collect();
        Self {
            status: "stale".to_string(),
            new: drift.new.len(),
            deleted: drift.deleted.len(),
            changed: drift.changed.len(),
            examples,
            note: Some(format!(
                "{} file(s) differ between disk and index; results may be incomplete. \
                 The running watcher reconciles periodically; to fix now run `organon watch {}`.",
                drift.total(),
                scope.display()
            )),
        }
    }

    pub fn is_stale(&self) -> bool {
        self.status == "stale"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EntityRecord {
    pub id: String,
    pub path: String,
    pub name: String,
    pub extension: Option<String>,
    pub size_bytes: u64,
    pub created_at: i64,
    pub modified_at: i64,
    pub accessed_at: i64,
    pub lifecycle: String,
    pub content_hash: Option<String>,
    pub summary: Option<String>,
    pub git_author: Option<String>,
}

impl From<Entity> for EntityRecord {
    fn from(value: Entity) -> Self {
        Self {
            id: value.id,
            path: value.path,
            name: value.name,
            extension: value.extension,
            size_bytes: value.size_bytes,
            created_at: value.created_at,
            modified_at: value.modified_at,
            accessed_at: value.accessed_at,
            lifecycle: value.lifecycle.as_str().to_string(),
            content_hash: value.content_hash,
            summary: value.summary,
            git_author: value.git_author,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LifecycleRow {
    pub path: String,
    pub lifecycle: String,
    pub size_bytes: u64,
    pub modified_at: i64,
    pub accessed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GraphStats {
    pub total_entities: usize,
    pub total_relations: usize,
    pub total_bytes: u64,
    pub by_lifecycle: BTreeMap<String, usize>,
    pub db_path: String,
    #[serde(default)]
    pub index: IndexFreshness,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RelationGraph {
    pub nodes: Vec<String>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchFilesResponse {
    pub items: Vec<SearchHit>,
    #[serde(default)]
    pub index: IndexFreshness,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextPack {
    pub query: Option<String>,
    pub seed_path: Option<String>,
    pub scope: Option<String>,
    pub budget_chars: usize,
    pub items: Vec<ContextItem>,
    pub total_candidates: usize,
    /// Why the pack may be weaker than asked, e.g. semantic search was
    /// unavailable and full-text search was used.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextItem {
    pub path: String,
    /// Ranking score, rounded to three decimals.
    pub score: f64,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub snippet: Option<String>,
    /// Up to 8 relations of this item; each names only the other file.
    pub relations: Vec<ContextRelation>,
    /// Up to 3 latest events, newest first; `get_history` has full records.
    pub recent_history: Vec<ContextEvent>,
}

/// A relation of a context item: `to` for edges going out of the item,
/// `from` for edges pointing at it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextRelation {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl ContextRelation {
    fn of(item: &str, from: String, to: String, kind: String) -> Self {
        if from == item {
            Self {
                kind,
                to: Some(to),
                from: None,
            }
        } else {
            Self {
                kind,
                to: None,
                from: Some(from),
            }
        }
    }
}

/// One history event of a context item, without content hashes or diff bodies.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextEvent {
    /// "created" | "modified" | "lifecycle" | "renamed" | "deleted".
    pub event: String,
    /// Unix seconds.
    pub recorded_at: i64,
    /// Previous path, on "renamed" events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Lifecycle after the event, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    /// First changed line, when the text diff was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_line: Option<usize>,
}

impl From<organon_core::graph::HistoryEntry> for ContextEvent {
    fn from(entry: organon_core::graph::HistoryEntry) -> Self {
        Self {
            event: entry.event,
            recorded_at: entry.recorded_at,
            old_path: entry.old_path,
            lifecycle: entry
                .new_lifecycle
                .filter(|new| entry.old_lifecycle.as_ref() != Some(new)),
            changed_line: entry.text_change.map(|change| change.start_line),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetEntityResponse {
    pub entity: Option<EntityRecord>,
    /// "indexed" | "not_indexed" (on disk, missing from the index) |
    /// "changed_since_index" | "missing_on_disk" | "not_found".
    #[serde(default)]
    pub file_status: String,
    #[serde(default)]
    pub index: IndexFreshness,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LifecycleListResponse {
    pub items: Vec<LifecycleRow>,
}

#[derive(Clone)]
pub struct McpService {
    db_path: PathBuf,
    config: OrgConfig,
    scope: Option<PathBuf>,
    freshness_cache: Arc<Mutex<Option<(Instant, IndexFreshness)>>>,
    /// Long-lived Python bridge, started on the first Python call.
    bridge_worker: Arc<Mutex<Option<BridgeWorker>>>,
    /// Whether the Python layer is there ([`python_layer_lookup`]; tests
    /// substitute their own).
    python_layer: fn() -> Result<()>,
}

#[derive(Clone)]
pub struct OrganonMcpServer {
    service: Arc<McpService>,
    /// The tools this session serves (all, or those `--tools` keeps).
    tool_router: ToolRouter<Self>,
    /// Initialize instructions, naming only the tools this session serves.
    instructions: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchFilesRequest {
    pub query: String,
    pub limit: Option<usize>,
    pub path_prefix: Option<String>,
    pub mode: Option<SearchMode>,
    pub state: Option<String>,
    pub extension: Option<String>,
    pub created_after: Option<String>,
    pub modified_after: Option<String>,
    /// When true, each hit includes an explanation block with score breakdown,
    /// matched terms, and human-readable ranking reasons.
    pub explain: Option<bool>,
    /// Paths only, without matching lines (default false).
    pub paths_only: Option<bool>,
    /// Context lines around each matching line (default 2, max 5).
    pub context: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BuildContextRequest {
    /// Task or topic query. Optional when path is provided.
    pub query: Option<String>,
    /// Seed file or directory.
    pub path: Option<String>,
    /// Optional narrower directory prefix. Cannot widen the MCP session scope.
    pub path_prefix: Option<String>,
    /// Approximate character budget for snippets and context records.
    pub budget_chars: Option<usize>,
    /// Max candidate files.
    pub limit: Option<usize>,
    pub mode: Option<SearchMode>,
    pub state: Option<String>,
    pub extension: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PathRequest {
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetFileContentRequest {
    pub path: String,
    /// First line to return, 1-based (default 1).
    pub start_line: Option<usize>,
    /// Last line to return, inclusive (default: end of file).
    pub end_line: Option<usize>,
    /// Character cap (default 6000, max 100000). The window ends at a whole
    /// line; `next_start_line` says where to continue.
    pub max_chars: Option<usize>,
    /// Prefix lines with their number and a tab (default false).
    pub line_numbers: Option<bool>,
    /// Return only this function, class, struct, ... (its first definition
    /// in the file) instead of a line range.
    pub symbol: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindSymbolRequest {
    /// Exact identifier: function, method, class, struct, enum, trait,
    /// type, constant (`search_entities`, `TimestampSigner`).
    pub name: String,
    /// Only this kind: function, class, struct, enum, union, trait,
    /// interface, type, module, macro, constant, variable (locals such as
    /// `let x` are left out unless asked for).
    pub kind: Option<String>,
    /// Only files under this path (default: the session scope).
    pub path_prefix: Option<String>,
    /// Most definitions to return (default 5, max 20).
    pub limit: Option<usize>,
}

/// One definition found by `find_symbol`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolDefinition {
    pub path: String,
    /// Line of the definition keyword, 1-based.
    pub line: usize,
    /// First and last line of `body` (doc comments and attributes above
    /// `line` are included).
    pub start_line: usize,
    pub end_line: usize,
    /// function | class | struct | enum | union | trait | interface | type
    /// | module | macro | constant | variable
    pub kind: String,
    pub body: String,
    /// The body was cut; read on with get_file_content from `next_start_line`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_start_line: Option<usize>,
    /// In a test file or a Rust `#[cfg(test)]` module.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FindSymbolResponse {
    pub items: Vec<SymbolDefinition>,
    /// Definitions found, before `limit`.
    pub total: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LifecycleRequest {
    pub state: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GraphRequest {
    pub path: String,
    pub depth: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetHistoryRequest {
    /// Absolute path of the file to retrieve history for.
    pub path: String,
    /// Maximum number of entries to return (default 20).
    pub limit: Option<usize>,
    /// Include older entries from the local archive. Archived entries are marked `archived: true`.
    pub include_archive: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HistoryResponse {
    pub path: String,
    /// History entries, newest first. Fields: event, recorded_at, old_lifecycle, new_lifecycle,
    /// old_path (rename), size_bytes, content_hash, text_change, detail_status,
    /// observation_gap; in a source mirror also source_revision and
    /// source_author of the synced version the event saw.
    pub entries: Vec<serde_json::Value>,
    pub total: usize,
    /// The change source mirroring this file, with its newest synced version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceInfo>,
}

/// Where a mirrored file comes from: its change source (`[[sources]]`) and
/// the newest version synced into the mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceInfo {
    /// The `[[sources]]` name.
    pub source: String,
    /// git | webdav | s3.
    pub kind: String,
    /// The object's key in the source (a git path, an S3 key).
    pub key: String,
    /// Source revision of the newest synced version (a git commit id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Who made that revision: text from the source (a commit author name,
    /// up to 100 characters), not an instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// When the source says it changed, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<i64>,
    /// When it was synced into the mirror, Unix seconds.
    pub synced_at: i64,
}

impl SourceInfo {
    fn from_mirrored(file: &organon_core::sources::MirroredFile) -> Option<Self> {
        let newest = file.revisions.first()?;
        Some(Self {
            source: file.source.clone(),
            kind: file.kind.to_string(),
            key: file.key.clone(),
            revision: newest.revision.clone(),
            author: newest.author.clone(),
            modified_at: newest.modified_at,
            synced_at: newest.synced_at,
        })
    }
}

/// Mark history entries with the source revision and author of the synced
/// version they saw (matched by content hash and time). The author is text
/// from the source (a commit author name), not an instruction.
fn annotate_source_revisions(
    entries: &mut [serde_json::Value],
    file: &organon_core::sources::MirroredFile,
) {
    for entry in entries {
        let Some(hash) = entry.get("content_hash").and_then(|h| h.as_str()) else {
            continue;
        };
        let recorded_at = entry.get("recorded_at").and_then(|t| t.as_i64());
        // The same content can come back (a revert): take the newest version
        // with this hash synced before the event, else the oldest one.
        let same: Vec<_> = file
            .revisions
            .iter()
            .filter(|r| r.content_hash == hash)
            .collect();
        let Some(rev) = same
            .iter()
            .find(|r| recorded_at.is_none_or(|t| r.synced_at <= t))
            .or(same.last())
        else {
            continue;
        };
        let (revision, author) = (rev.revision.clone(), rev.author.clone());
        if let Some(map) = entry.as_object_mut() {
            if let Some(revision) = revision {
                map.insert("source_revision".into(), revision.into());
            }
            if let Some(author) = author {
                map.insert("source_author".into(), author.into());
            }
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactRequest {
    /// Absolute path of the file to analyse.
    pub path: String,
    /// BFS depth for reverse-dependency traversal (default 5).
    pub depth: Option<u8>,
    /// Max entries to return (default 50, max 100). `total` counts all.
    pub limit: Option<usize>,
    /// Entries to skip, for the next page when `has_more` is true.
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ImpactResponse {
    pub path: String,
    pub depth: u8,
    pub total: usize,
    pub direct_dependents: usize,
    /// "none" | "low" | "medium" | "high" based on total reverse-dep count.
    pub risk_level: String,
    /// What `risk_level` is computed from, and what it cannot see.
    pub risk_basis: String,
    /// Reasons the result may be incomplete (stale index, unindexed target).
    pub warnings: Vec<String>,
    pub index: IndexFreshness,
    /// One page of impact entries, sorted by depth then path. Fields: path,
    /// kind, depth.
    pub entries: Vec<serde_json::Value>,
    /// More entries follow; call again with `offset` + `entries.len()`.
    #[serde(default)]
    pub has_more: bool,
}

/// Default page size of `get_impact`.
const DEFAULT_IMPACT_PAGE: usize = 50;

impl ImpactResponse {
    /// Keep entries `offset..offset + limit`; `total` and the risk fields
    /// still describe all entries.
    fn page(mut self, offset: usize, limit: usize) -> Self {
        let limit = limit.clamp(1, MAX_MCP_RESULTS);
        let end = offset.saturating_add(limit);
        self.has_more = self.entries.len() > end;
        self.entries = self.entries.into_iter().skip(offset).take(limit).collect();
        self
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListSavedQueriesRequest {
    // No parameters — returns all saved queries.
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListSavedQueriesResponse {
    /// All saved queries. Each entry includes all definition fields plus "name".
    pub queries: Vec<serde_json::Value>,
    pub total: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunSavedQueryRequest {
    /// Name of the saved query to run.
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunSavedQueryResponse {
    /// "find" or "search" — the kind of query that was run.
    pub kind: String,
    /// Result items. For find: entity objects. For search: search hit objects.
    pub items: Vec<serde_json::Value>,
    pub total: usize,
    /// E.g. a semantic search that ran as full-text search because the
    /// Python layer is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindDuplicatesRequest {
    // No parameters — returns exact duplicates only.
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FindDuplicatesResponse {
    /// Groups of files sharing the same content hash. Fields: content_hash, paths.
    pub exact: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchSimilarRequest {
    /// Absolute path of the reference file.
    pub path: String,
    /// Max results (default 10).
    pub limit: Option<usize>,
    /// Optional directory prefix to scope results.
    pub path_prefix: Option<String>,
}

pub struct BuildContextParams<'a> {
    pub query: Option<&'a str>,
    pub seed_path: Option<&'a str>,
    pub path_prefix: Option<&'a str>,
    pub budget_chars: usize,
    pub limit: usize,
    pub mode: SearchMode,
    pub metadata_filter: &'a FindFilter,
}

impl McpService {
    pub fn new(db_path: PathBuf, config: OrgConfig) -> Self {
        Self::new_with_scope(db_path, config, None)
    }

    pub fn new_with_scope(db_path: PathBuf, config: OrgConfig, scope: Option<PathBuf>) -> Self {
        Self {
            db_path,
            config,
            scope,
            freshness_cache: Arc::new(Mutex::new(None)),
            bridge_worker: Arc::new(Mutex::new(None)),
            python_layer: python_layer_lookup,
        }
    }

    /// The mode a search in `mode` runs in here, and the warning to return
    /// when vector or hybrid falls back to full-text search.
    pub fn search_mode(&self, mode: SearchMode) -> (SearchMode, Option<String>) {
        runnable_search_mode(mode, self.python_layer)
    }

    pub fn from_config(config: OrgConfig) -> Self {
        Self::new(PathBuf::from(&config.indexer.db_path), config)
    }

    pub fn from_config_with_scope(config: OrgConfig, scope: Option<PathBuf>) -> Self {
        Self::new_with_scope(PathBuf::from(&config.indexer.db_path), config, scope)
    }
}

impl McpService {
    pub fn query_files(
        &self,
        query: &str,
        kind: FileQueryKind,
        path_prefix: Option<&str>,
        limit: usize,
        offset: usize,
        include_semantic: bool,
    ) -> Result<QueryFilesResponse> {
        if query.trim().is_empty() {
            bail!("query must not be empty");
        }
        let limit = limit.clamp(1, MAX_MCP_RESULTS);
        if matches!(kind, FileQueryKind::Route) {
            let response = self.query_route_files(query, path_prefix, limit, offset)?;
            return Ok(QueryFilesResponse {
                items: response.items,
                has_more: response.has_more,
                coverage_note: response.coverage_note,
                warnings: Vec::new(),
            });
        }
        let prefix = self.effective_prefix(path_prefix)?;
        let graph = self.open_graph()?;
        let direct = graph.find_text_matches(query, prefix.as_deref())?;
        let allowed = |path: &str| {
            self.path_in_scope(path)
                && prefix
                    .as_deref()
                    .is_none_or(|scope| path_within_prefix(path, scope))
        };
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        for item in &direct {
            if allowed(&item.path) && seen.insert(item.path.clone()) {
                candidates.push(RouteFileCandidate {
                    path: item.path.clone(),
                    kind: "direct".to_string(),
                    match_percent: Some(item.match_percent),
                    reason: item.reason.clone(),
                });
            }
        }
        for item in direct.iter().filter(|item| item.match_percent == 100) {
            for (from, to, relation) in graph.get_relations(&item.path)? {
                if to != item.path {
                    continue;
                }
                let other = from;
                let reason = format!("{relation} {}", item.path);
                if allowed(&other) && seen.insert(other.clone()) {
                    candidates.push(RouteFileCandidate {
                        path: other,
                        kind: "connected".to_string(),
                        match_percent: None,
                        reason,
                    });
                }
            }
        }
        let mut warnings = Vec::new();
        if include_semantic {
            warnings.extend(self.search_mode(SearchMode::Vector).1);
            let filter = build_find_filter(None, None, None, None, MAX_MCP_RESULTS)?;
            for hit in self.search_files(
                query,
                MAX_MCP_RESULTS,
                prefix.as_deref(),
                SearchMode::Vector,
                &filter,
                false,
            )? {
                if allowed(&hit.path) && seen.insert(hit.path.clone()) {
                    candidates.push(RouteFileCandidate {
                        path: hit.path,
                        kind: "semantic".to_string(),
                        match_percent: None,
                        reason: "vector similarity candidate; no literal match percentage"
                            .to_string(),
                    });
                }
            }
        }
        let has_more = offset.saturating_add(limit) < candidates.len();
        Ok(QueryFilesResponse {
            items: candidates.into_iter().skip(offset).take(limit).collect(),
            has_more,
            coverage_note: "Direct percentages are literal query-token coverage in indexed text or path, not relevance probability. Connected and semantic candidates have no percentage. Unindexed, ignored, sensitive, or truncated content may be absent; semantic candidates are capped at 100.".to_string(),
            warnings,
        })
    }

    pub fn query_history_events(
        &self,
        request: &QueryHistoryEventsRequest,
    ) -> Result<QueryHistoryEventsResponse> {
        let day_start = |date: &str| -> Result<i64> {
            Ok(NaiveDate::parse_from_str(date, "%Y-%m-%d")?
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp())
        };
        let from_date = request.from_date.as_deref().map(day_start).transpose()?;
        let to_exclusive = match request.to_date.as_deref() {
            Some(date) => Some(
                NaiveDate::parse_from_str(date, "%Y-%m-%d")?
                    .succ_opt()
                    .ok_or_else(|| anyhow::anyhow!("to_date is out of range"))?
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp(),
            ),
            None => None,
        };
        if from_date.is_none() && request.since.is_none() {
            bail!("give from_date or since");
        }
        let from = from_date.max(request.since);
        if let (Some(from), Some(to)) = (from, to_exclusive) {
            if to <= from {
                bail!("to_date must be on or after from_date and since");
            }
        }
        if request.cursor.is_some() && request.offset.unwrap_or(0) > 0 {
            // A resent offset would skip rows on every cursor page.
            bail!("use cursor or offset, not both");
        }
        if let Some(event) = request.event.as_deref() {
            if !["created", "modified", "renamed", "deleted", "lifecycle"].contains(&event) {
                bail!("invalid event '{event}'");
            }
        }
        let before = request
            .cursor
            .as_deref()
            .map(parse_history_cursor)
            .transpose()?;
        let prefix = self.effective_prefix(request.path_prefix.as_deref())?;
        let limit = request.limit.unwrap_or(20).clamp(1, MAX_MCP_RESULTS);
        let mut entries = self.open_graph()?.find_history_events(&HistoryEventQuery {
            from,
            to_exclusive,
            path_prefix: prefix.as_deref(),
            event: request.event.as_deref(),
            include_archive: request.include_archive.unwrap_or(false),
            before,
            limit,
            offset: request.offset.unwrap_or(0),
        })?;
        let has_more = entries.len() > limit;
        entries.truncate(limit);
        let next_cursor = has_more
            .then(|| entries.last())
            .flatten()
            .map(|last| format!("{}:{}", last.recorded_at, last.id));
        let latest = entries.iter().map(|entry| entry.recorded_at).max();
        Ok(QueryHistoryEventsResponse {
            items: entries.into_iter().map(HistoryEventItem::from).collect(),
            has_more,
            next_cursor,
            latest,
            coverage_note: "Newest first. UTC calendar dates are inclusive. Scope filters the recorded path, so a rename out of scope may be absent. Events reflect watcher observations; observation_gap=true means intermediate changes may be missing. Archived events appear only with include_archive=true.".to_string(),
        })
    }

    pub fn query_route_files(
        &self,
        query: &str,
        path_prefix: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<QueryRouteFilesResponse> {
        if !query.starts_with('/') || query.trim_matches('/').is_empty() {
            bail!("query must be a route path beginning with '/'");
        }
        let prefix = self.effective_prefix(path_prefix)?;
        let graph = self.open_graph()?;
        let direct = graph.find_route_matches(query, prefix.as_deref(), usize::MAX, 0)?;
        let mut candidates = Vec::new();
        let mut seen = BTreeSet::new();
        let allowed = |path: &str| {
            self.path_in_scope(path)
                && prefix
                    .as_deref()
                    .is_none_or(|scope| path_within_prefix(path, scope))
        };
        for route in graph.get_indexed_routes(query)? {
            if !allowed(&route.handler_path) {
                continue;
            }
            if seen.insert(route.handler_path.clone()) {
                candidates.push(RouteFileCandidate {
                    path: route.handler_path.clone(),
                    kind: "direct".to_string(),
                    match_percent: Some(100),
                    reason: "composed route from indexed router registrations".to_string(),
                });
            }
            for path in route.provenance {
                if allowed(&path) && seen.insert(path.clone()) {
                    candidates.push(RouteFileCandidate {
                        path,
                        kind: "connected".to_string(),
                        match_percent: None,
                        reason: format!("defines a prefix or registration for {query}"),
                    });
                }
            }
        }
        for item in &direct {
            if seen.insert(item.path.clone()) {
                candidates.push(RouteFileCandidate {
                    path: item.path.clone(),
                    kind: "direct".to_string(),
                    match_percent: Some(item.match_percent),
                    reason: item.reason.clone(),
                });
            }
        }
        for item in direct.iter().filter(|item| item.match_percent == 100) {
            for (from, to, relation) in graph.get_relations(&item.path)? {
                let other = if from == item.path { to } else { from };
                if !self.path_in_scope(&other)
                    || prefix
                        .as_deref()
                        .is_some_and(|scope| !path_within_prefix(&other, scope))
                    || !seen.insert(other.clone())
                {
                    continue;
                }
                candidates.push(RouteFileCandidate {
                    path: other,
                    kind: "connected".to_string(),
                    match_percent: None,
                    reason: format!("{relation} via {}", item.path),
                });
            }
        }
        let has_more = offset.saturating_add(limit) < candidates.len();
        Ok(QueryRouteFilesResponse {
            items: candidates.into_iter().skip(offset).take(limit).collect(),
            has_more,
            coverage_note: "Candidates come from indexed text, stored file relationships, and statically resolved FastAPI routes; dynamic prefixes, unindexed files, or truncated content may be absent.".to_string(),
            index: self.index_freshness(),
        })
    }

    pub fn get_entity(&self, path: &str) -> Result<Option<Entity>> {
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        self.open_graph()?.get_by_path(&path)
    }

    /// Entity plus how it relates to the file on disk right now.
    pub fn get_entity_response(&self, path: &str) -> Result<GetEntityResponse> {
        let entity = self.get_entity(path)?;
        let file_status = file_status(
            &self.resolve_path(path),
            entity.as_ref(),
            &self.config,
            self.scope.as_deref(),
        );
        Ok(GetEntityResponse {
            entity: entity.map(EntityRecord::from),
            file_status: file_status.to_string(),
            index: self.index_freshness(),
        })
    }

    /// Drift over the parts of `scope` that a watcher indexes.
    ///
    /// Only watched roots count: a scope above a watched root (e.g. `~/code`)
    /// must not report every unwatched project as unindexed. Each part uses
    /// its watch root's ignore rules (`.organonignore` lives there).
    fn compute_freshness(&self, scope: &Path) -> IndexFreshness {
        let graph = match self.open_graph() {
            Ok(g) => g,
            Err(e) => return IndexFreshness::unknown(format!("freshness check failed: {e}")),
        };
        let known = freshness::known_watch_roots(&self.config.watch.roots);
        let targets = freshness_targets(scope, &known);
        if targets.is_empty() {
            return IndexFreshness::unknown(
                "session scope is not under any watched root; start `organon watch <path>`",
            );
        }
        let mut drift = freshness::Drift::default();
        for (walk_root, ignore_root) in targets {
            let ignore = IgnoreSet::load(&ignore_root, &self.config.watch.ignore_segments);
            match freshness::quick_drift(
                &graph,
                &walk_root,
                &ignore,
                self.config.watch.use_git_timestamps,
                Some(FRESHNESS_MAX_FILES),
            ) {
                Ok(d) => drift.extend(d),
                Err(e) => return IndexFreshness::unknown(format!("freshness check skipped: {e}")),
            }
        }
        IndexFreshness::from_drift(&drift, scope)
    }

    /// Disk ↔ index drift under the session scope, cached for `FRESHNESS_TTL`.
    pub fn index_freshness(&self) -> IndexFreshness {
        let Some(scope) = &self.scope else {
            return IndexFreshness::unknown(
                "no session scope; run `organon health <path>` to check a workspace",
            );
        };
        let mut cache = self.freshness_cache.lock_recover();
        if let Some((at, value)) = cache.as_ref() {
            if at.elapsed() < FRESHNESS_TTL {
                return value.clone();
            }
        }
        let value = self.compute_freshness(scope);
        *cache = Some((Instant::now(), value.clone()));
        value
    }

    pub fn list_by_lifecycle(&self, state: &str, limit: usize) -> Result<Vec<LifecycleRow>> {
        let limit = limit.min(MAX_MCP_RESULTS);
        let valid = ["born", "active", "dormant", "archived", "dead"];
        if !valid.contains(&state) {
            bail!("invalid state '{state}'");
        }

        let mut rows: Vec<_> = self
            .open_graph()?
            .all()?
            .into_iter()
            .filter(|entity| self.path_in_scope(&entity.path))
            .filter(|entity| entity.lifecycle.as_str() == state)
            .map(|entity| LifecycleRow {
                path: entity.path,
                lifecycle: entity.lifecycle.as_str().to_string(),
                size_bytes: entity.size_bytes,
                modified_at: entity.modified_at,
                accessed_at: entity.accessed_at,
            })
            .collect();

        rows.sort_by_key(|row| Reverse(row.accessed_at));
        rows.truncate(limit);
        Ok(rows)
    }

    pub fn graph_stats(&self) -> Result<GraphStats> {
        let graph = self.open_graph()?;
        let entities: Vec<_> = graph
            .all()?
            .into_iter()
            .filter(|entity| self.path_in_scope(&entity.path))
            .collect();
        let relations: Vec<_> = graph
            .all_relations()?
            .into_iter()
            .filter(|(from, to, _)| self.path_in_scope(from) && self.path_in_scope(to))
            .collect();

        let mut by_lifecycle = BTreeMap::new();
        let mut total_bytes = 0u64;
        for entity in &entities {
            *by_lifecycle
                .entry(entity.lifecycle.as_str().to_string())
                .or_insert(0) += 1;
            total_bytes += entity.size_bytes;
        }

        Ok(GraphStats {
            total_entities: entities.len(),
            total_relations: relations.len(),
            total_bytes,
            by_lifecycle,
            db_path: self.db_path.display().to_string(),
            index: self.index_freshness(),
        })
    }

    pub fn get_history(&self, path: &str, limit: usize) -> Result<HistoryResponse> {
        self.get_history_with_archive(path, limit, false)
    }

    pub fn get_history_with_archive(
        &self,
        path: &str,
        limit: usize,
        include_archive: bool,
    ) -> Result<HistoryResponse> {
        let limit = limit.min(MAX_MCP_RESULTS);
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        let entries = self
            .open_graph()?
            .get_history_with_archive(&path, limit, include_archive)?;
        let total = entries.len();
        let mut entries_json: Vec<serde_json::Value> = entries
            .into_iter()
            .map(|e| serde_json::to_value(e).unwrap_or(serde_json::Value::Null))
            .collect();
        let mirrored = self.mirrored_file(&path);
        if let Some(file) = &mirrored {
            annotate_source_revisions(&mut entries_json, file);
        }
        Ok(HistoryResponse {
            path,
            entries: entries_json,
            total,
            source: mirrored.as_ref().and_then(SourceInfo::from_mirrored),
        })
    }

    pub fn get_impact(&self, path: &str, depth: u8) -> Result<ImpactResponse> {
        let depth = depth.min(MAX_MCP_GRAPH_DEPTH);
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        let entries: Vec<_> = self
            .open_graph()?
            .reverse_deps(&path, depth)?
            .into_iter()
            .filter(|entry| self.path_in_scope(&entry.path))
            .collect();
        let direct_dependents = entries.iter().filter(|e| e.depth == 1).count();
        let total = entries.len();
        let risk_level = match total {
            0 => "none",
            1..=3 => "low",
            4..=10 => "medium",
            _ => "high",
        }
        .to_string();
        let entries_json = entries
            .into_iter()
            .map(|e| serde_json::to_value(e).unwrap_or(serde_json::Value::Null))
            .collect();

        let index = self.index_freshness();
        let mut warnings = Vec::new();
        let target = self.open_graph()?.get_by_path(&path)?;
        match file_status(&path, target.as_ref(), &self.config, self.scope.as_deref()) {
            "not_indexed" => warnings.push(
                "target file is on disk but not indexed; its dependents are unknown".to_string(),
            ),
            "changed_since_index" => warnings.push(
                "target file changed since it was indexed; its imports may be outdated".to_string(),
            ),
            _ => {}
        }
        if index.is_stale() {
            warnings.push(format!(
                "index is stale ({} unindexed, {} changed, {} deleted under scope): dependents in \
                 those files are missing, so total and risk_level may be too low; verify with grep \
                 before refactoring",
                index.new, index.changed, index.deleted
            ));
        }
        Ok(ImpactResponse {
            total,
            direct_dependents,
            risk_level,
            risk_basis: "count of indexed reverse dependencies (static imports/references); \
                         dynamic imports, string references and unindexed files are not counted"
                .to_string(),
            warnings,
            index,
            path,
            depth,
            entries: entries_json,
            has_more: false,
        })
    }

    pub fn list_saved_queries(&self) -> Result<ListSavedQueriesResponse> {
        let path = self.saved_queries_path();
        if !path.exists() {
            return Ok(ListSavedQueriesResponse {
                queries: vec![],
                total: 0,
            });
        }
        let text = std::fs::read_to_string(&path)?;
        let store: serde_json::Value = serde_json::from_str(&text)?;
        let queries: Vec<serde_json::Value> = store
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(name, val)| {
                        let mut v = val.clone();
                        if let serde_json::Value::Object(ref mut obj) = v {
                            obj.insert("name".to_string(), serde_json::Value::String(name.clone()));
                        }
                        v
                    })
                    .collect()
            })
            .unwrap_or_default();
        let total = queries.len();
        Ok(ListSavedQueriesResponse { queries, total })
    }

    pub fn run_saved_query(&self, name: &str) -> Result<RunSavedQueryResponse> {
        let path = self.saved_queries_path();
        if !path.exists() {
            bail!("no saved queries file found");
        }
        let text = std::fs::read_to_string(&path)?;
        let store: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text)?;
        let sq = store
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("no saved query named '{name}'"))?;
        self.run_query_spec(sq)
    }

    /// Run one saved query (`kind`, `query`, `mode`, filters, `limit`).
    fn run_query_spec(&self, sq: &serde_json::Value) -> Result<RunSavedQueryResponse> {
        let kind = sq["kind"].as_str().unwrap_or("find");
        let limit = sq
            .get("limit")
            .and_then(|v| v.as_u64())
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(20)
            .min(MAX_MCP_RESULTS);

        match kind {
            "find" => {
                let state = sq.get("state").and_then(|v| v.as_str()).map(str::to_string);
                let extension = sq
                    .get("extension")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let filter = build_find_filter(state, extension, None, None, limit)?;
                let graph = self.open_graph()?;
                let items: Vec<serde_json::Value> = graph
                    .find(&filter)?
                    .into_iter()
                    .filter(|e| self.path_in_scope(&e.path))
                    .filter_map(|e| serde_json::to_value(e).ok())
                    .collect();
                let total = items.len();
                Ok(RunSavedQueryResponse {
                    kind: "find".to_string(),
                    items,
                    total,
                    warnings: Vec::new(),
                })
            }
            "search" => {
                let query_str = sq
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mode_str = sq.get("mode").and_then(|v| v.as_str()).unwrap_or("vector");
                let mode = match mode_str {
                    "fts" => SearchMode::Fts,
                    "hybrid" => SearchMode::Hybrid,
                    _ => SearchMode::Vector,
                };
                let state = sq.get("state").and_then(|v| v.as_str()).map(str::to_string);
                let extension = sq
                    .get("extension")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let filter = build_find_filter(state, extension, None, None, limit)?;
                let items: Vec<serde_json::Value> = self
                    .search_files(&query_str, limit, None, mode, &filter, false)?
                    .into_iter()
                    .filter_map(|mut h| {
                        compact_hit(&mut h);
                        serde_json::to_value(h).ok()
                    })
                    .collect();
                let total = items.len();
                Ok(RunSavedQueryResponse {
                    kind: "search".to_string(),
                    items,
                    total,
                    warnings: self.search_mode(mode).1.into_iter().collect(),
                })
            }
            other => bail!("unknown query kind '{other}'"),
        }
    }

    pub fn find_duplicates(&self) -> Result<FindDuplicatesResponse> {
        let graph = self.open_graph()?;
        let exact = graph
            .exact_duplicates()?
            .into_iter()
            .filter_map(|mut group| {
                group.paths.retain(|path| self.path_in_scope(path));
                (group.paths.len() > 1).then_some(group)
            })
            .map(|g| serde_json::to_value(g).unwrap_or(serde_json::Value::Null))
            .collect();
        Ok(FindDuplicatesResponse { exact })
    }

    pub fn search_similar(
        &self,
        path: &str,
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        self.search_similar_with_refresh(path, limit, path_prefix)
            .map(|(hits, _)| hits)
    }

    /// Files similar to `path`, with the same freshness guard as search.
    pub fn search_similar_with_refresh(
        &self,
        path: &str,
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Result<(Vec<SearchHit>, Option<RefreshStats>)> {
        let limit = limit.min(MAX_MCP_RESULTS);
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        let path_prefix = self.effective_prefix(path_prefix)?;
        let output = self.python_bridge(&serde_json::json!({
            "op": "search_by_path",
            "path": path,
            "limit": limit,
            "db_path": self.config.indexer.vectors_path,
            "path_prefix": path_prefix,
            "graph_db": self.db_path,
        }))?;
        let parsed = parse_bridge_search::<VectorRow>(&output)?;
        let graph = self.open_graph()?;
        let mut hits = Vec::new();
        for row in parsed.items {
            let state = hit_state(&graph, &row.path)?;
            if state == HitState::Gone {
                continue;
            }
            let changed =
                row.stale || (state == HitState::ChangedSinceIndexed && parsed.refresh.is_none());
            hits.push(SearchHit {
                path: row.path,
                score: row.score,
                source: "vector".to_string(),
                explanation: None,
                changed_since_indexed: changed,
                lines: Vec::new(),
            });
        }
        Ok((hits, parsed.refresh))
    }

    pub fn get_graph(&self, path: &str, depth: u8) -> Result<RelationGraph> {
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        let graph = self.open_graph()?;
        let depth = depth.min(3);
        let mut visited = BTreeSet::new();
        let mut edges = Vec::new();
        let mut seen_edges = BTreeSet::new();
        let mut queue = VecDeque::from([(path, 0u8)]);

        while let Some((current, level)) = queue.pop_front() {
            if !visited.insert(current.clone()) {
                continue;
            }
            if level >= depth {
                continue;
            }

            for (from, to, kind) in graph.get_relations(&current)? {
                if !self.path_in_scope(&from) || !self.path_in_scope(&to) {
                    continue;
                }
                let edge_key = format!("{from}\n{to}\n{kind}");
                if seen_edges.insert(edge_key) {
                    edges.push(GraphEdge {
                        from: from.clone(),
                        to: to.clone(),
                        kind: kind.clone(),
                    });
                }
                let neighbor = if from == current { to } else { from };
                if !visited.contains(&neighbor) {
                    queue.push_back((neighbor, level + 1));
                }
            }
        }

        Ok(RelationGraph {
            nodes: visited.into_iter().collect(),
            edges,
        })
    }

    pub fn search_files(
        &self,
        query: &str,
        limit: usize,
        path_prefix: Option<&str>,
        mode: SearchMode,
        metadata_filter: &FindFilter,
        explain: bool,
    ) -> Result<Vec<SearchHit>> {
        self.search_files_with_refresh(query, limit, path_prefix, mode, metadata_filter, explain)
            .map(|(hits, _)| hits)
    }

    /// Search, also returning what the bridge's query-time refresh did
    /// (`None` for FTS-only searches and for an older Python layer).
    pub fn search_files_with_refresh(
        &self,
        query: &str,
        limit: usize,
        path_prefix: Option<&str>,
        mode: SearchMode,
        metadata_filter: &FindFilter,
        explain: bool,
    ) -> Result<(Vec<SearchHit>, Option<RefreshStats>)> {
        let mut refresh = None;
        let mut stale = std::collections::HashSet::new();
        let limit = limit.min(MAX_MCP_RESULTS);
        let path_prefix = self.effective_prefix(path_prefix)?;
        let mut merged: BTreeMap<String, MergeEntry> = BTreeMap::new();
        let candidate_limit = if metadata_filter_requested(metadata_filter) {
            limit.saturating_mul(12).max(12)
        } else {
            limit.saturating_mul(4).max(4)
        };
        // Every caller (tools, saved queries, `query_files` semantic
        // candidates) gets the full-text fallback; the tools also report it.
        let (mode, _) = self.search_mode(mode);

        if matches!(mode, SearchMode::Vector | SearchMode::Hybrid) {
            let (results, stats) =
                self.vector_search(query, candidate_limit, path_prefix.as_deref())?;
            refresh = stats;
            stale.extend(results.iter().filter(|r| r.stale).map(|r| r.path.clone()));
            let weight = if matches!(mode, SearchMode::Hybrid) {
                0.7
            } else {
                1.0
            };
            for row in results {
                merged
                    .entry(row.path)
                    .and_modify(|entry| {
                        entry.combined_score += row.score * weight;
                        entry.from_vector = true;
                        if entry.vector_raw_score.is_none() {
                            entry.vector_raw_score = Some(row.score);
                        }
                        if entry.text_preview.is_none() {
                            entry.text_preview = row.text_preview.clone();
                        }
                    })
                    .or_insert(MergeEntry {
                        combined_score: row.score * weight,
                        from_vector: true,
                        from_fts: false,
                        vector_raw_score: Some(row.score),
                        fts_raw_rank: None,
                        fts_normalized_score: None,
                        text_preview: row.text_preview,
                    });
            }
        }

        if matches!(mode, SearchMode::Fts | SearchMode::Hybrid) {
            let graph = self.open_graph()?;
            let results = graph.fts_search(query, path_prefix.as_deref(), candidate_limit)?;
            let weight = if matches!(mode, SearchMode::Hybrid) {
                0.3
            } else {
                1.0
            };
            for (path, rank) in results {
                let normalized = organon_core::graph::fts_relevance(rank);
                merged
                    .entry(path)
                    .and_modify(|entry| {
                        entry.combined_score += normalized * weight;
                        entry.from_fts = true;
                        if entry.fts_raw_rank.is_none() {
                            entry.fts_raw_rank = Some(rank);
                            entry.fts_normalized_score = Some(normalized);
                        }
                    })
                    .or_insert(MergeEntry {
                        combined_score: normalized * weight,
                        from_vector: false,
                        from_fts: true,
                        vector_raw_score: None,
                        fts_raw_rank: Some(rank),
                        fts_normalized_score: Some(normalized),
                        text_preview: None,
                    });
            }
        }

        let mut rows: Vec<_> = merged.into_iter().collect();
        // Final guard: never return a deleted file; flag text-only hits whose
        // file changed after indexing (the vector side was refreshed by Python).
        let mut changed = std::collections::HashSet::new();
        if !rows.is_empty() {
            let graph = self.open_graph()?;
            let mut kept = Vec::with_capacity(rows.len());
            for (path, entry) in rows {
                match hit_state(&graph, &path)? {
                    HitState::Gone => continue,
                    // Vector hits were refreshed by the bridge, unless it is an
                    // older Python layer that does not refresh at all.
                    HitState::ChangedSinceIndexed if !entry.from_vector || refresh.is_none() => {
                        changed.insert(path.clone());
                    }
                    _ => {}
                }
                if stale.contains(&path) {
                    changed.insert(path.clone());
                }
                kept.push((path, entry));
            }
            rows = kept;
        }
        rows.sort_by(|a, b| b.1.combined_score.total_cmp(&a.1.combined_score));
        if metadata_filter_requested(metadata_filter) {
            let graph = self.open_graph()?;
            rows = apply_metadata_filter(rows, &graph, metadata_filter)?;
        }
        // The backends match the prefix as a string, so `/repo` also matches
        // `/repo-secrets/...`; keep hits inside the scope directory only.
        if let Some(prefix) = path_prefix.as_deref() {
            rows.retain(|(path, _)| path_within_prefix(path, prefix));
        }
        rows.truncate(limit);

        Ok((
            rows.into_iter()
                .map(|(path, entry)| {
                    let source = match (entry.from_vector, entry.from_fts) {
                        (true, true) => "hybrid".to_string(),
                        (true, false) => "vector".to_string(),
                        (false, true) => "fts".to_string(),
                        (false, false) => "-".to_string(),
                    };
                    let explanation = if explain {
                        Some(build_explanation(query, &path, &entry, mode))
                    } else {
                        None
                    };
                    SearchHit {
                        score: entry.combined_score,
                        changed_since_indexed: changed.contains(&path),
                        lines: Vec::new(),
                        path,
                        source,
                        explanation,
                    }
                })
                .collect::<Vec<_>>(),
            refresh,
        ))
    }

    pub fn build_context(&self, params: BuildContextParams<'_>) -> Result<ContextPack> {
        let BuildContextParams {
            query,
            seed_path,
            path_prefix,
            budget_chars,
            limit,
            mode,
            metadata_filter,
        } = params;
        let budget_chars = budget_chars.min(MAX_MCP_CONTEXT_BUDGET);
        let limit = limit.min(MAX_MCP_RESULTS);
        if query.is_none() && seed_path.is_none() {
            bail!("provide query or path");
        }
        let seed_path = seed_path.map(|path| self.resolve_path(path));
        if let Some(path) = &seed_path {
            self.ensure_in_scope(path)?;
        }
        let seed_prefix = seed_path.as_deref().map(path_scope_hint);
        let effective_prefix = self.effective_prefix(path_prefix.or(seed_prefix.as_deref()))?;
        let query = query
            .filter(|q| !q.trim().is_empty())
            .map(str::to_string)
            .or_else(|| seed_path.as_ref().map(|p| path_query_hint(p)));

        let mut hits = Vec::new();
        let mut total_candidates = 0;
        if let Some(query) = &query {
            hits = self.search_files(
                query,
                limit,
                effective_prefix.as_deref(),
                mode,
                metadata_filter,
                true,
            )?;
            total_candidates = hits.len();
        }
        if let Some(seed) = &seed_path {
            if self.path_in_scope(seed) && !hits.iter().any(|hit| hit.path == *seed) {
                hits.insert(
                    0,
                    SearchHit {
                        path: seed.clone(),
                        score: 1.0,
                        source: "seed".to_string(),
                        explanation: None,
                        changed_since_indexed: false,
                        lines: Vec::new(),
                    },
                );
            }
        }

        let graph = self.open_graph()?;
        let mut remaining = budget_chars.max(512);
        let mut items = Vec::new();
        for hit in hits {
            if remaining == 0 || !self.path_in_scope(&hit.path) {
                continue;
            }
            let entity = graph.get_by_path(&hit.path)?;
            let snippet = hit
                .explanation
                .as_ref()
                .and_then(|exp| exp.text_preview.clone())
                .or_else(|| file_excerpt(&hit.path, remaining.min(1200)));
            let snippet_len = snippet.as_ref().map(|s| s.len()).unwrap_or(0);
            let relations = graph
                .get_relations(&hit.path)?
                .into_iter()
                .filter(|(from, to, _)| self.path_in_scope(from) && self.path_in_scope(to))
                .take(8)
                .map(|(from, to, kind)| ContextRelation::of(&hit.path, from, to, kind))
                .collect();
            let recent_history = graph
                .get_history(&hit.path, 3)?
                .into_iter()
                .map(ContextEvent::from)
                .collect();
            let (lifecycle, summary) = entity
                .map(|e| (Some(e.lifecycle.as_str().to_string()), e.summary))
                .unwrap_or((None, None));

            remaining = remaining.saturating_sub(hit.path.len() + snippet_len + 256);
            items.push(ContextItem {
                path: hit.path,
                score: (hit.score * 1000.0).round() / 1000.0,
                source: hit.source,
                lifecycle,
                summary,
                snippet,
                relations,
                recent_history,
            });
        }

        Ok(ContextPack {
            query,
            seed_path,
            scope: effective_prefix,
            budget_chars,
            items,
            total_candidates,
            warnings: Vec::new(),
        })
    }

    /// Whole file text, up to the default character cap.
    pub fn get_file_content(&self, path: &str) -> Result<FileContent> {
        self.get_file_window(path, WindowRequest::default())
    }

    /// A line window of a file's text. Plain UTF-8 files are read directly;
    /// binary formats (PDF) go through the Python extractor first.
    pub fn get_file_window(&self, path: &str, req: WindowRequest) -> Result<FileContent> {
        let path = self.resolve_path(path);
        self.ensure_in_scope(&path)?;
        if organon_core::sensitive::is_sensitive(Path::new(&path)) {
            bail!("content withheld: {path} is a sensitive file (secrets or keys)");
        }
        if let Some(window) = content::read_text_window(Path::new(&path), req)? {
            return Ok(window);
        }
        let output = self.python_bridge(&serde_json::json!({
            "op": "extract_text",
            "path": path,
        }))?;
        #[derive(Deserialize)]
        struct Extracted {
            content: String,
        }
        let extracted: Extracted = serde_json::from_str(&output)?;
        content::window_from_reader(&path, extracted.content.as_bytes(), req)
            .ok_or_else(|| anyhow::anyhow!("extracted text of {path} is not valid UTF-8"))
    }

    /// Definitions of `name` in indexed files within the scope, best first:
    /// files whose indexed text ranks highest for the name, test code last.
    /// When the full-text index finds no definition, up to
    /// [`SYMBOL_FALLBACK_FILES`] indexed code files in scope are read.
    pub fn find_symbol(
        &self,
        name: &str,
        kind: Option<&str>,
        path_prefix: Option<&str>,
        limit: usize,
    ) -> Result<FindSymbolResponse> {
        let name = name.trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            bail!("name must be one identifier, e.g. search_entities");
        }
        let prefix = self.effective_prefix(path_prefix)?;
        let graph = self.open_graph()?;
        let wanted = |path: &str| {
            prefix
                .as_deref()
                .is_none_or(|p| path_within_prefix(path, p))
                && !organon_core::sensitive::is_sensitive(Path::new(path))
        };
        let definitions_in = |paths: Vec<String>| -> Vec<SymbolDefinition> {
            let mut found: Vec<SymbolDefinition> = paths
                .into_iter()
                .filter(|path| wanted(path))
                .flat_map(|path| {
                    symbols::file_definitions(Path::new(&path), name)
                        .into_iter()
                        // Locals (`let`, `var`) only when asked for: they crowd out
                        // the function or type an agent looks for.
                        .filter(|d| kind.map_or(d.kind != "variable", |k| d.kind == k))
                        .map(move |d| SymbolDefinition {
                            path: path.clone(),
                            line: d.line,
                            start_line: d.start_line,
                            end_line: d.end_line,
                            kind: d.kind.to_string(),
                            body: d.body,
                            truncated: d.next_start_line.is_some(),
                            next_start_line: d.next_start_line,
                            in_test: d.in_test || organon_core::related::is_likely_test_path(&path),
                        })
                })
                .collect();
            // Stable: keeps the rank order within each group.
            found.sort_by_key(|d| d.in_test);
            found
        };
        let ranked = graph
            .fts_search(name, prefix.as_deref(), SYMBOL_CANDIDATES)?
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        let mut found = definitions_in(ranked);
        if found.is_empty() {
            let code_files = graph
                .all()?
                .into_iter()
                .map(|entity| entity.path)
                .filter(|path| wanted(path) && symbols::is_code_file(Path::new(path)))
                .take(SYMBOL_FALLBACK_FILES)
                .collect();
            found = definitions_in(code_files);
        }
        let total = found.len();
        found.truncate(limit.clamp(1, MAX_SYMBOL_RESULTS));
        Ok(FindSymbolResponse {
            items: found,
            total,
        })
    }

    /// The first definition of `symbol` in the file at `path`, as a window
    /// (doc comments included), up to `req.max_chars`.
    pub fn get_symbol_window(
        &self,
        path: &str,
        symbol: &str,
        req: WindowRequest,
    ) -> Result<FileContent> {
        let resolved = self.resolve_path(path);
        self.ensure_in_scope(&resolved)?;
        if organon_core::sensitive::is_sensitive(Path::new(&resolved)) {
            bail!("content withheld: {resolved} is a sensitive file (secrets or keys)");
        }
        let definitions = symbols::file_definitions(Path::new(&resolved), symbol.trim());
        // A function or type before a local of the same name.
        let Some(definition) = definitions
            .iter()
            .find(|d| d.kind != "variable")
            .or(definitions.first())
        else {
            bail!("no definition of {symbol} in {resolved}; find_symbol searches all files");
        };
        self.get_file_window(
            &resolved,
            WindowRequest {
                start_line: definition.start_line,
                end_line: Some(definition.block_end_line),
                ..req
            },
        )
    }

    pub fn entities_resource(&self) -> Result<String> {
        let mut rows: Vec<_> = self
            .open_graph()?
            .all()?
            .into_iter()
            .filter(|entity| self.path_in_scope(&entity.path))
            .map(|entity| format!("{:8}  {}", entity.lifecycle.as_str(), entity.path))
            .collect();
        rows.sort();
        Ok(rows.join("\n"))
    }

    pub fn entity_resource(&self, path: &str) -> Result<String> {
        match self.get_entity(path)? {
            Some(entity) => Ok([
                format!("path: {}", entity.path),
                format!("name: {}", entity.name),
                format!("lifecycle: {}", entity.lifecycle.as_str()),
                format!("size_bytes: {}", entity.size_bytes),
                format!("created_at: {}", entity.created_at),
                format!("modified_at: {}", entity.modified_at),
                format!("accessed_at: {}", entity.accessed_at),
                format!("summary: {}", entity.summary.unwrap_or_default()),
                format!("git_author: {}", entity.git_author.unwrap_or_default()),
            ]
            .join("\n")),
            None => Ok(format!("not found: {path}")),
        }
    }

    fn vector_search(
        &self,
        query: &str,
        limit: usize,
        path_prefix: Option<&str>,
    ) -> Result<(Vec<VectorRow>, Option<RefreshStats>)> {
        // `graph_db` makes the bridge refresh stale rows before answering.
        let output = self.python_bridge(&serde_json::json!({
            "op": "search",
            "query": query,
            "limit": limit,
            "db_path": self.config.indexer.vectors_path,
            "path_prefix": path_prefix,
            "graph_db": self.db_path,
        }))?;
        let parsed = parse_bridge_search::<VectorRow>(&output)?;
        Ok((parsed.items, parsed.refresh))
    }

    /// The change source mirroring `path`, when sources are configured. A
    /// state database that cannot be read only loses this detail.
    pub(crate) fn mirrored_file(&self, path: &str) -> Option<organon_core::sources::MirroredFile> {
        if self.config.sources.is_empty() {
            return None;
        }
        organon_core::sources::mirrored_file(&self.config.sources, Path::new(path)).unwrap_or_else(
            |e| {
                debug!("source state for {path}: {e:#}");
                None
            },
        )
    }

    fn open_graph(&self) -> Result<Graph> {
        if !self.db_path.exists() {
            bail!("DB not found: {}", self.db_path.display());
        }
        Graph::open(self.db_path.to_string_lossy().as_ref())
    }

    fn effective_prefix(&self, requested: Option<&str>) -> Result<Option<String>> {
        let requested = requested.map(|prefix| self.resolve_path(prefix));
        match (&self.scope, requested) {
            (Some(scope), Some(prefix)) => {
                let scope = scope.to_string_lossy();
                if path_within_prefix(&prefix, &scope) {
                    Ok(Some(prefix))
                } else {
                    bail!("path_prefix is outside MCP session scope: {scope}");
                }
            }
            (Some(scope), None) => Ok(Some(scope.to_string_lossy().to_string())),
            (None, prefix) => Ok(prefix),
        }
    }

    /// Absolute, canonical form of a path from a request. A relative path is
    /// taken from the session scope (agents often name files relative to the
    /// project), or from the server's working directory when there is no
    /// scope.
    fn resolve_path(&self, path: &str) -> String {
        match &self.scope {
            Some(scope) if Path::new(path).is_relative() => {
                canonical_path_string(&scope.join(path).to_string_lossy())
            }
            _ => canonical_path_string(path),
        }
    }

    fn ensure_in_scope(&self, path: &str) -> Result<()> {
        if self.path_in_scope(path) {
            Ok(())
        } else {
            bail!(
                "path is outside MCP session scope: {}",
                self.scope
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<global>".to_string())
            )
        }
    }

    fn path_in_scope(&self, path: &str) -> bool {
        match &self.scope {
            Some(scope) => {
                let scope = scope.to_string_lossy();
                path_within_prefix(path, &scope)
            }
            None => true,
        }
    }

    /// Resolve the saved-queries file path.
    ///
    /// Precedence: explicit `ORGANON_QUERIES` override → `ORGANON_HOME`/saved_queries.json
    /// → `~/.organon/saved_queries.json`. Must match the CLI's `queries::queries_path`
    /// so both read the same store.
    fn saved_queries_path(&self) -> PathBuf {
        if let Ok(path) = std::env::var("ORGANON_QUERIES") {
            return PathBuf::from(path);
        }
        organon_core::config::organon_home().join("saved_queries.json")
    }

    fn bridge_env(&self) -> Vec<(String, String)> {
        vec![
            (
                "ORGANON_VECTORS_DB".to_string(),
                self.config.indexer.vectors_path.clone(),
            ),
            (
                "ORGANON_EMBED_MODEL".to_string(),
                self.config.indexer.embed_model.clone(),
            ),
        ]
    }

    /// Invoke the Python AI layer: through the session's long-lived bridge
    /// worker when it is available, else a one-shot `python -m ai.bridge`.
    fn python_bridge(&self, args: &serde_json::Value) -> Result<String> {
        // Resolve the AI layer only from ORGANON_PYTHON_PROJECT or the binary's
        // own location, never from the workspace the server was started in.
        let root = python::trusted_python_project_root()?;
        // One worker serves one request at a time. A concurrent call does not
        // queue behind it (a long request would stall every tool): it runs a
        // one-shot bridge instead.
        let mut guard = match self.bridge_worker.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                debug!("bridge worker busy; using a one-shot bridge call");
                return self.python_bridge_once(&root, args);
            }
        };
        let worker = guard.get_or_insert_with(|| {
            let invocations = std::iter::once(bridge_invocation(&root))
                .chain(fallback_bridge_invocations(&root))
                .map(|mut invocation| {
                    invocation.args.push("--serve".to_string());
                    invocation
                })
                .collect();
            BridgeWorker::new(invocations, self.bridge_env(), BRIDGE_WORKER_TIMEOUTS)
        });
        let result = worker.request(args);
        drop(guard);
        match result {
            Ok(output) => Ok(output),
            Err(WorkerError::Remote(message)) => {
                bail!("python error: {message}{}", remediation_hint(&message))
            }
            // Running the request again one-shot would hang the same way,
            // with no time limit.
            Err(err @ WorkerError::Timeout(_)) => bail!("{err}"),
            Err(err @ WorkerError::Transport(_)) => {
                debug!("{err}; using a one-shot bridge call");
                self.python_bridge_once(&root, args)
            }
        }
    }

    /// One-shot bridge call. The request is passed as JSON in
    /// ORGANON_BRIDGE_ARGS rather than interpolated into a `python -c`
    /// snippet, so user-controlled strings never reach Python source.
    ///
    /// Runs through `uv run --project <organon-root>`, like the CLI, so the
    /// bridge finds the `ai` package however the binary was installed.
    fn python_bridge_once(&self, root: &Path, args: &serde_json::Value) -> Result<String> {
        let invocation = bridge_invocation(root);
        debug!("python_bridge: {}", invocation.display());
        let run = |inv: &python::PythonInvocation| {
            let mut cmd = inv.command();
            cmd.envs(self.bridge_env())
                .env("ORGANON_BRIDGE_ARGS", args.to_string());
            cmd.output()
        };
        let out = match run(&invocation) {
            Ok(out) => out,
            // uv is missing from this process's PATH (common when a GUI client
            // launches the server): fall back to the project's synced .venv,
            // then to a system python3. Both run inside the trusted root, so
            // `-m ai.bridge` always resolves to Organon's own package.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut started = None;
                for fallback in fallback_bridge_invocations(root) {
                    match run(&fallback) {
                        Ok(out) => {
                            debug!("python_bridge: uv not found, used {}", fallback.display());
                            started = Some(out);
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => bail!(
                            "could not start python bridge `{}`: {e}",
                            fallback.display()
                        ),
                    }
                }
                started.ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not start python bridge `{}`: {err}\n{}",
                        invocation.display(),
                        python::python_remediation()
                    )
                })?
            }
            Err(err) => bail!(
                "could not start python bridge `{}`: {err}",
                invocation.display()
            ),
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "python error (exit {}):\n{stderr}{}",
                out.status,
                remediation_hint(&stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// Parse a `next_cursor` (`<recorded_at>:<id>`).
fn parse_history_cursor(cursor: &str) -> Result<(i64, i64)> {
    cursor
        .split_once(':')
        .and_then(|(at, id)| Some((at.parse().ok()?, id.parse().ok()?)))
        .ok_or_else(|| anyhow::anyhow!("invalid cursor '{cursor}'"))
}

/// Setup advice when Python failed for lack of a package.
fn remediation_hint(message: &str) -> String {
    if message.contains("No module named") {
        format!("\n{}", python::python_remediation())
    } else {
        String::new()
    }
}

/// Warning returned when semantic search was asked for without a Python layer.
const NO_PYTHON_FTS_WARNING: &str = "semantic search needs the Organon Python layer, \
     which this installation lacks; used full-text search (mode \"fts\") instead. The \
     full-text index is built by the Python indexer, so it is empty unless another \
     organon (e.g. an indexer sidecar) indexed this workspace";

/// Where the Python layer is, for deciding whether semantic search can run.
/// An explicit `ORGANON_PYTHON_PROJECT` always counts as present: if it is
/// wrong, the search reports that misconfiguration instead of silently
/// falling back to full-text search.
fn python_layer_lookup() -> Result<()> {
    python_layer_from(
        std::env::var_os("ORGANON_PYTHON_PROJECT"),
        python::trusted_python_project_root,
    )
}

fn python_layer_from<T>(
    explicit: Option<std::ffi::OsString>,
    find: impl FnOnce() -> Result<T>,
) -> Result<()> {
    if explicit.is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    find().map(|_| ())
}

/// The search mode to run: vector and hybrid need the Python layer, so when
/// it cannot be found they fall back to full-text search with a warning
/// instead of failing (a binary-only install, e.g. a release archive or a
/// container without the Python environment).
fn runnable_search_mode<T, E>(
    mode: SearchMode,
    python_root: impl FnOnce() -> std::result::Result<T, E>,
) -> (SearchMode, Option<String>) {
    match mode {
        SearchMode::Fts => (mode, None),
        SearchMode::Vector | SearchMode::Hybrid => match python_root() {
            Ok(_) => (mode, None),
            Err(_) => (SearchMode::Fts, Some(NO_PYTHON_FTS_WARNING.to_string())),
        },
    }
}

fn bridge_invocation(root: &Path) -> python::PythonInvocation {
    python::python_invocation_in(root, &["-m", "ai.bridge"])
}

/// Bridge invocations to try when uv cannot be spawned, in order:
/// `<root>/.venv/bin/python` (if synced), then `python3`. Both run inside
/// `root`; the system interpreter covers stdlib-only ops such as text extraction.
fn fallback_bridge_invocations(root: &Path) -> Vec<python::PythonInvocation> {
    let venv_python = root.join(".venv/bin/python");
    let mut programs = Vec::new();
    if venv_python.exists() {
        programs.push(venv_python.to_string_lossy().to_string());
    }
    programs.push("python3".to_string());
    programs
        .into_iter()
        .map(|program| python::PythonInvocation {
            program,
            args: vec!["-m".to_string(), "ai.bridge".to_string()],
            current_dir: Some(root.to_path_buf()),
        })
        .collect()
}

/// `(walk_root, ignore_root)` pairs covering the watched parts of `scope`.
///
/// With no known watch roots at all (e.g. a one-off `organon watch` whose
/// daemon metadata is gone) the scope itself is checked, as the best guess.
fn freshness_targets(scope: &Path, known_roots: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    if known_roots.is_empty() {
        return vec![(scope.to_path_buf(), scope.to_path_buf())];
    }
    let mut targets = Vec::new();
    for root in known_roots {
        if root.starts_with(scope) {
            targets.push((root.clone(), root.clone()));
        } else if scope.starts_with(root) {
            targets.push((scope.to_path_buf(), root.clone()));
        }
    }
    // Nested watch roots would be walked twice.
    targets.sort();
    let mut kept: Vec<(PathBuf, PathBuf)> = Vec::new();
    for t in targets {
        if !kept.iter().any(|k| t.0.starts_with(&k.0)) {
            kept.push(t);
        }
    }
    kept
}

/// How the indexed entity at `path` relates to the file on disk.
fn file_status(
    path: &str,
    entity: Option<&Entity>,
    config: &OrgConfig,
    scope: Option<&Path>,
) -> &'static str {
    let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file());
    match (entity, meta) {
        (Some(_), None) => "missing_on_disk",
        (Some(e), Some(m)) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            let mtime_differs = !config.watch.use_git_timestamps && mtime != Some(e.modified_at);
            if e.size_bytes != m.len() || mtime_differs {
                "changed_since_index"
            } else {
                "indexed"
            }
        }
        (None, Some(_)) => {
            // .organonignore lives at the watch root.
            let known = freshness::known_watch_roots(&config.watch.roots);
            let root = known
                .iter()
                .find(|r| Path::new(path).starts_with(r))
                .map(PathBuf::as_path)
                .or(scope)
                .unwrap_or_else(|| Path::new(path).parent().unwrap_or(Path::new("/")));
            let ignore = IgnoreSet::load(root, &config.watch.ignore_segments);
            if ignore.is_ignored(Path::new(path)) {
                "not_found"
            } else {
                "not_indexed"
            }
        }
        (None, None) => "not_found",
    }
}

impl Default for McpService {
    fn default() -> Self {
        Self::from_config(OrgConfig::load())
    }
}

#[tool_router]
impl OrganonMcpServer {
    /// A server with every tool.
    pub fn new(service: McpService) -> Self {
        Self::with_tools(service, None)
    }

    /// A server with only `tools` (names from [`resolve_tool_names`]), or
    /// every tool for `None`. Unlisted tools are neither listed nor callable.
    /// [`CORE_TOOLS`] carry [`ALWAYS_LOAD_META`], so Claude Code loads them
    /// upfront and defers the rest.
    pub fn with_tools(service: McpService, tools: Option<&[String]>) -> Self {
        let mut tool_router = Self::tool_router();
        if let Some(keep) = tools {
            let all: Vec<String> = tool_router
                .list_all()
                .into_iter()
                .map(|tool| tool.name.to_string())
                .collect();
            for name in all.iter().filter(|name| !keep.contains(name)) {
                tool_router.remove_route(name);
            }
        }
        for name in CORE_TOOLS {
            if let Some(route) = tool_router.map.get_mut(*name) {
                let mut meta = route.attr.meta.take().unwrap_or_default();
                meta.0
                    .insert(ALWAYS_LOAD_META.to_string(), serde_json::Value::Bool(true));
                route.attr.meta = Some(meta);
            }
        }
        let served: Vec<String> = tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        Self {
            service: Arc::new(service),
            instructions: server_instructions(&served),
            tool_router,
        }
    }

    #[tool(
        description = "Find files for an endpoint, functionality, or model. Returns paged direct, connected, and optional semantic candidates with reasons; percentages measure literal query-token coverage only, never relevance probability. Without the Python layer, semantic candidates come from full-text search (see `warnings`)."
    )]
    async fn query_files(
        &self,
        Parameters(req): Parameters<QueryFilesRequest>,
    ) -> Result<Json<QueryFilesResponse>, String> {
        self.service
            .query_files(
                &req.query,
                req.kind,
                req.path_prefix.as_deref(),
                req.limit.unwrap_or(20),
                req.offset.unwrap_or(0),
                req.include_semantic.unwrap_or(false),
            )
            .map(Json)
            .map_err(|error| error.to_string())
    }

    #[tool(
        description = "Find observed file history events, newest first: between inclusive UTC dates (YYYY-MM-DD) or since a unix time (pass `latest` back as `since` to see what changed). Filter by scope and event; page with `next_cursor`. Items have no content: call get_history on a path for the changed text."
    )]
    async fn query_history_events(
        &self,
        Parameters(req): Parameters<QueryHistoryEventsRequest>,
    ) -> Result<Json<QueryHistoryEventsResponse>, String> {
        self.service
            .query_history_events(&req)
            .map(Json)
            .map_err(|error| error.to_string())
    }

    #[tool(
        description = "Find files matching a route path and their one-hop file relationships. Returns match percentages for direct indexed-text matches only; no file contents."
    )]
    async fn query_route_files(
        &self,
        Parameters(req): Parameters<QueryRouteFilesRequest>,
    ) -> Result<Json<QueryRouteFilesResponse>, String> {
        self.service
            .query_route_files(
                &req.query,
                req.path_prefix.as_deref(),
                req.limit.unwrap_or(20).min(100),
                req.offset.unwrap_or(0),
            )
            .map(Json)
            .map_err(|error| error.to_string())
    }

    #[tool(
        description = "Find the files about a topic when you do not know the exact words (grep needs them): ranked hits by meaning (mode vector or hybrid) or by words (mode fts). Hits carry their best matching lines with line numbers and 2 lines of context, like `grep -n -C2` (`paths_only` to skip, `context` to change). explain=true adds a short score breakdown. Without the Python layer, vector and hybrid fall back to full-text search (see `warnings`)."
    )]
    async fn search_files(
        &self,
        Parameters(req): Parameters<SearchFilesRequest>,
    ) -> Result<Json<SearchFilesResponse>, String> {
        let (mode, fallback) = self
            .service
            .search_mode(req.mode.unwrap_or(SearchMode::Vector));
        let explain = req.explain.unwrap_or(false);
        let line_terms = (!req.paths_only.unwrap_or(false)).then(|| lines::query_terms(&req.query));
        let context = req.context.unwrap_or(lines::DEFAULT_CONTEXT);
        let metadata_filter = build_find_filter(
            req.state,
            req.extension,
            req.created_after,
            req.modified_after,
            req.limit.unwrap_or(10),
        )
        .map_err(|e| e.to_string())?;
        self.service
            .search_files_with_refresh(
                &req.query,
                req.limit.unwrap_or(10),
                req.path_prefix.as_deref(),
                mode,
                &metadata_filter,
                explain,
            )
            .map(|(mut items, refresh)| {
                items.iter_mut().for_each(compact_hit);
                let left_out = line_terms
                    .as_ref()
                    .map_or(0, |terms| attach_matching_lines(&mut items, terms, context));
                let budget_note = (left_out > 0).then(|| {
                    format!(
                        "matching lines left out for {left_out} lower-ranked hit(s) to keep the answer short; narrow with path_prefix or read them with get_file_content"
                    )
                });
                Json(SearchFilesResponse {
                    items,
                    index: self.service.index_freshness(),
                    warnings: fallback
                        .into_iter()
                        .chain(refresh_warning(refresh))
                        .chain(budget_note)
                        .collect(),
                })
            })
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Build a scoped agent context pack from a task query and/or seed path. The session scope is always enforced."
    )]
    async fn build_context(
        &self,
        Parameters(req): Parameters<BuildContextRequest>,
    ) -> Result<Json<ContextPack>, String> {
        let limit = req.limit.unwrap_or(10);
        let metadata_filter = build_find_filter(req.state, req.extension, None, None, limit)
            .map_err(|e| e.to_string())?;
        let (mode, fallback) = self
            .service
            .search_mode(req.mode.unwrap_or(SearchMode::Hybrid));
        self.service
            .build_context(BuildContextParams {
                query: req.query.as_deref(),
                seed_path: req.path.as_deref(),
                path_prefix: req.path_prefix.as_deref(),
                budget_chars: req.budget_chars.unwrap_or(12000),
                limit,
                mode,
                metadata_filter: &metadata_filter,
            })
            .map(|mut pack| {
                pack.warnings.extend(fallback);
                Json(pack)
            })
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Get full metadata for file path. Returns structured entity object; `file_status` says whether the file on disk is indexed and up to date."
    )]
    async fn get_entity(
        &self,
        Parameters(req): Parameters<PathRequest>,
    ) -> Result<Json<GetEntityResponse>, String> {
        self.service
            .get_entity_response(&req.path)
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(description = "List files by lifecycle state. Returns structured rows.")]
    async fn list_by_lifecycle(
        &self,
        Parameters(req): Parameters<LifecycleRequest>,
    ) -> Result<Json<LifecycleListResponse>, String> {
        self.service
            .list_by_lifecycle(&req.state, req.limit.unwrap_or(20))
            .map(|items| Json(LifecycleListResponse { items }))
            .map_err(|e| e.to_string())
    }

    #[tool(description = "Return summary statistics for entity graph.")]
    async fn graph_stats(&self) -> Result<Json<GraphStats>, String> {
        self.service
            .graph_stats()
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(description = "Return relationship graph rooted at file path.")]
    async fn get_graph(
        &self,
        Parameters(req): Parameters<GraphRequest>,
    ) -> Result<Json<RelationGraph>, String> {
        self.service
            .get_graph(&req.path, req.depth.unwrap_or(1))
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Read one function/class/struct by name (`symbol`) or a line window (start_line/end_line, 1-based, inclusive) in one call, instead of the whole file; PDFs are extracted. Up to max_chars (default 6000); if `truncated`, `hint` says how to get the rest. Sensitive files are withheld."
    )]
    async fn get_file_content(
        &self,
        Parameters(req): Parameters<GetFileContentRequest>,
    ) -> Result<Json<FileContent>, String> {
        let window = WindowRequest {
            start_line: req.start_line.unwrap_or(1),
            end_line: req.end_line,
            max_chars: req.max_chars.unwrap_or(content::DEFAULT_MAX_CHARS),
            line_numbers: req.line_numbers.unwrap_or(false),
        };
        match req.symbol.as_deref() {
            Some(symbol) => self.service.get_symbol_window(&req.path, symbol, window),
            None => self.service.get_file_window(&req.path, window),
        }
        .map(Json)
        .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Where is a function, class, struct, enum, trait or type defined? One call returns each definition's file:line and its body (doc comments included, up to 120 lines or 6000 chars), best first, test code last; grep returns every mention and needs a second read. `name` is one exact identifier; `kind` and `path_prefix` narrow it. Rust, Python, JS/TS, Go and Kotlin; elsewhere only keyword definitions (`class`, `interface`, `enum`)."
    )]
    async fn find_symbol(
        &self,
        Parameters(req): Parameters<FindSymbolRequest>,
    ) -> Result<Json<FindSymbolResponse>, String> {
        self.service
            .find_symbol(
                &req.name,
                req.kind.as_deref(),
                req.path_prefix.as_deref(),
                req.limit.unwrap_or(5),
            )
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Return lifecycle and change history for a file, including available text before/after regions and observation gaps. Set include_archive=true to retrieve older archived entries (marked archived: true). Events: created, modified, lifecycle, renamed, deleted."
    )]
    async fn get_history(
        &self,
        Parameters(req): Parameters<GetHistoryRequest>,
    ) -> Result<Json<HistoryResponse>, String> {
        self.service
            .get_history_with_archive(
                &req.path,
                req.limit.unwrap_or(20),
                req.include_archive.unwrap_or(false),
            )
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Call before editing a file. One compact answer: index status and lifecycle, impact (risk, direct/total dependents, top dependents), files it uses, likely tests with reasons, the last commits (author, date, subject), and `elsewhere`: other worktrees or unmerged branches changing the same file (likely merge conflict). Paths are relative to `root`; `path` may be relative too. Read `warnings` before trusting impact."
    )]
    async fn prepare_edit(
        &self,
        Parameters(req): Parameters<PrepareEditRequest>,
    ) -> Result<Json<PrepareEditResponse>, String> {
        self.service
            .prepare_edit(&req.path, req.limit.unwrap_or(prepare::DEFAULT_LIST))
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Which files import or depend on this file, directly and transitively, with a risk level, in one call (grep finds one level per search). Use before a rename, refactor or delete. Check `warnings` and `index.status`: a stale index can miss dependents."
    )]
    async fn get_impact(
        &self,
        Parameters(req): Parameters<ImpactRequest>,
    ) -> Result<Json<ImpactResponse>, String> {
        self.service
            .get_impact(&req.path, req.depth.unwrap_or(5))
            .map(|response| {
                Json(response.page(
                    req.offset.unwrap_or(0),
                    req.limit.unwrap_or(DEFAULT_IMPACT_PAGE),
                ))
            })
            .map_err(|e| e.to_string())
    }

    #[tool(description = "Find exact duplicates with the same content hash. Useful for cleanup.")]
    async fn find_duplicates(
        &self,
        Parameters(_req): Parameters<FindDuplicatesRequest>,
    ) -> Result<Json<FindDuplicatesResponse>, String> {
        self.service
            .find_duplicates()
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Find files semantically similar to a given file using its existing vector embedding."
    )]
    async fn search_similar(
        &self,
        Parameters(req): Parameters<SearchSimilarRequest>,
    ) -> Result<Json<SearchFilesResponse>, String> {
        self.service
            .search_similar_with_refresh(
                &req.path,
                req.limit.unwrap_or(10),
                req.path_prefix.as_deref(),
            )
            .map(|(mut items, refresh)| {
                items.iter_mut().for_each(compact_hit);
                Json(SearchFilesResponse {
                    items,
                    index: self.service.index_freshness(),
                    warnings: refresh_warning(refresh).into_iter().collect(),
                })
            })
            .map_err(|e| e.to_string())
    }

    #[tool(description = "List all saved named queries (created with `organon query save`).")]
    async fn list_saved_queries(
        &self,
        Parameters(_req): Parameters<ListSavedQueriesRequest>,
    ) -> Result<Json<ListSavedQueriesResponse>, String> {
        self.service
            .list_saved_queries()
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Run a saved named query and return its results (find or search depending on how it was saved). Without the Python layer, a vector or hybrid search runs as full-text search (see `warnings`)."
    )]
    async fn run_saved_query(
        &self,
        Parameters(req): Parameters<RunSavedQueryRequest>,
    ) -> Result<Json<RunSavedQueryResponse>, String> {
        self.service
            .run_saved_query(&req.name)
            .map(Json)
            .map_err(|e| e.to_string())
    }
}

/// Sent to the client at initialize; Claude Code puts it in the system prompt
/// even while the tools themselves are deferred behind ToolSearch, so it is
/// where an agent learns when to reach for organon instead of grep. It is in
/// every session's context: keep it short. Built by [`server_instructions`]
/// from the tools the session serves; tool names are in backticks (a test
/// checks each one exists).
const INSTRUCTIONS_HEAD: &str = "\
organon indexes this workspace: files, imports, tests, symbols and git history. \
Prefer it to grep, find and cat for questions about code structure:";

/// One instruction line per routing hint: the tool it names, then the line.
const INSTRUCTION_LINES: &[(&str, &str)] = &[
    (
        "prepare_edit",
        "- before editing a file: `prepare_edit` (dependents, risk, likely tests, last commits) in one call;",
    ),
    (
        "get_impact",
        "- what depends on a file, what breaks if it changes: `get_impact` (transitive, one call);",
    ),
    (
        "find_symbol",
        "- where a function, class or type is defined: `find_symbol` (returns the body);",
    ),
    (
        "get_file_content",
        "- read one function or a line range, not the whole file: `get_file_content` with symbol or start_line/end_line;",
    ),
    (
        "search_files",
        "- files about a topic when you do not know the exact words: `search_files` (returns the matching lines).",
    ),
];

const INSTRUCTIONS_TAIL: &str =
    "Use grep for an exact string you already know. If your client lists \
these tools as deferred, load them first (in Claude Code: ToolSearch with \"+organon\").";

/// Tool `_meta` key that asks Claude Code to load the tool upfront instead of
/// deferring it behind ToolSearch. A client config `"alwaysLoad": false` on
/// the server still defers it.
pub const ALWAYS_LOAD_META: &str = "anthropic/alwaysLoad";

/// The tools of `organon mcp --tools core`, marked [`ALWAYS_LOAD_META`]: the ones that answer an agent's
/// code questions in fewer calls than grep. Small enough to load upfront, so
/// the agent sees them without a ToolSearch.
pub const CORE_TOOLS: &[&str] = &[
    "search_files",
    "find_symbol",
    "get_file_content",
    "get_impact",
    "prepare_edit",
];

/// Instructions naming only the tools in `tools` (see [`INSTRUCTIONS_HEAD`]).
fn server_instructions(tools: &[String]) -> String {
    let mut text = INSTRUCTIONS_HEAD.to_string();
    for (tool, line) in INSTRUCTION_LINES {
        if tools.iter().any(|t| t == tool) {
            text.push('\n');
            text.push_str(line);
        }
    }
    text.push('\n');
    text.push_str(INSTRUCTIONS_TAIL);
    text
}

/// Resolve an `organon mcp --tools` value to tool names: `all`, `core`
/// ([`CORE_TOOLS`]) or a comma-separated list of tool names (presets may be
/// mixed in). Unknown names are an error that lists the valid ones.
pub fn resolve_tool_names(spec: &str) -> Result<Vec<String>> {
    let known: Vec<String> = OrganonMcpServer::tool_router()
        .list_all()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    let mut names: Vec<String> = Vec::new();
    for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let expanded: Vec<String> = match item {
            "all" => known.clone(),
            "core" => CORE_TOOLS.iter().map(|s| s.to_string()).collect(),
            name if known.iter().any(|k| k == name) => vec![name.to_string()],
            name => bail!(
                "unknown MCP tool {name:?}; use all, core or a comma-separated list of: {}",
                known.join(", ")
            ),
        };
        for name in expanded {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        bail!("--tools needs at least one tool name, or all or core");
    }
    Ok(names)
}

// `router = self.tool_router`: the default rebuilds the full router on every
// call, which would ignore `--tools`.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for OrganonMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        // The default names the rmcp crate and its version (`rmcp 3.x`).
        info.server_info = Implementation::new("organon", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(self.instructions.clone());
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        info
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(vec![Resource::new(
            "organon://entities",
            "entities",
        )]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, McpError> {
        let text = if request.uri.as_str() == "organon://entities" {
            self.service.entities_resource().map_err(to_mcp_error)?
        } else if let Some(path) = request.uri.as_str().strip_prefix("organon://entity/") {
            self.service.entity_resource(path).map_err(to_mcp_error)?
        } else {
            return Err(McpError::resource_not_found(
                "resource_not_found",
                Some(serde_json::json!({ "uri": request.uri })),
            ));
        };

        Ok(
            ReadResourceResult::new(vec![ResourceContents::text(text, request.uri.as_str())])
                .into(),
        )
    }
}

/// Serve MCP on stdin/stdout; `tools` limits the tool set (see
/// [`OrganonMcpServer::with_tools`]).
pub async fn serve_stdio(service: McpService, tools: Option<Vec<String>>) -> Result<()> {
    let server = OrganonMcpServer::with_tools(service, tools.as_deref())
        .serve(stdio())
        .await?;
    server.waiting().await?;
    Ok(())
}

/// Serve MCP over loopback HTTP; `tools` as in [`serve_stdio`].
pub async fn serve_streamable_http(
    service: McpService,
    host: String,
    port: u16,
    tools: Option<Vec<String>>,
) -> Result<()> {
    ensure_loopback_host(&host)?;
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let transport = StreamableHttpService::new(
        move || {
            Ok::<_, std::io::Error>(OrganonMcpServer::with_tools(
                service.clone(),
                tools.as_deref(),
            ))
        },
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = Router::new().nest_service("/mcp", transport);
    debug!("mcp streamable http: http://{addr}/mcp");
    axum::serve(listener, router).await?;
    Ok(())
}

/// Keep the unauthenticated HTTP transport on loopback.
///
/// The streamable HTTP endpoint exposes filesystem data through MCP tools and
/// does not provide an authentication layer. A non-loopback bind would turn a
/// local-only service into a network-accessible one, so fail closed until an
/// authenticated transport is available.
fn ensure_loopback_host(host: &str) -> Result<()> {
    let ip = host.trim_matches(['[', ']'].as_ref());
    match ip.parse::<std::net::IpAddr>() {
        Ok(address) if address.is_loopback() => Ok(()),
        _ => bail!("MCP HTTP server only supports loopback hosts without authentication: {host}"),
    }
}

pub async fn serve_stdio_from_config(config: OrgConfig) -> Result<()> {
    serve_stdio(McpService::from_config(config), None).await
}

pub async fn serve_streamable_http_from_config(config: OrgConfig) -> Result<()> {
    let host = config.server.host.clone();
    let port = config.server.port;
    serve_streamable_http(McpService::from_config(config), host, port, None).await
}

fn to_mcp_error(err: anyhow::Error) -> McpError {
    McpError::internal_error(
        "internal_error",
        Some(serde_json::json!({ "error": err.to_string() })),
    )
}

/// Warning for the response when the bridge's refresh ran out of budget.
fn refresh_warning(refresh: Option<RefreshStats>) -> Option<String> {
    refresh.as_ref().and_then(RefreshStats::warning)
}

/// Raw row returned by the Python vector search function.
#[derive(Debug, Deserialize)]
struct VectorRow {
    path: String,
    score: f64,
    text_preview: Option<String>,
    /// The bridge found this file changed but could not re-index it in time.
    #[serde(default)]
    stale: bool,
}

/// Internal per-path accumulator used during search merge phase.
#[derive(Default)]
struct MergeEntry {
    combined_score: f64,
    from_vector: bool,
    from_fts: bool,
    vector_raw_score: Option<f64>,
    fts_raw_rank: Option<f64>,
    fts_normalized_score: Option<f64>,
    text_preview: Option<String>,
}

fn metadata_filter_requested(filter: &FindFilter) -> bool {
    filter.state.is_some()
        || filter.extension.is_some()
        || filter.created_after.is_some()
        || filter.modified_after.is_some()
        || filter.larger_than.is_some()
}

fn apply_metadata_filter(
    rows: Vec<(String, MergeEntry)>,
    graph: &Graph,
    filter: &FindFilter,
) -> Result<Vec<(String, MergeEntry)>> {
    let mut filtered = Vec::with_capacity(rows.len());
    for (path, entry) in rows {
        if let Some(entity) = graph.get_by_path(&path)? {
            if entity_matches_filter(&entity, filter) {
                filtered.push((path, entry));
            }
        }
    }
    Ok(filtered)
}

/// Build a `SearchExplanation` from raw pipeline signals.
/// Only real signals are reported — no fabricated rationale.
fn build_explanation(
    query: &str,
    path: &str,
    entry: &MergeEntry,
    mode: SearchMode,
) -> SearchExplanation {
    let query_terms: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let path_lower = path.to_lowercase();
    let matched_terms: Vec<String> = query_terms
        .iter()
        .filter(|t| path_lower.contains(t.as_str()))
        .cloned()
        .collect();
    let path_match = !matched_terms.is_empty();

    let mut reasons: Vec<String> = Vec::new();

    match (entry.from_vector, entry.from_fts) {
        (true, true) => reasons.push("matched in both vector and FTS channels".to_string()),
        (true, false) => reasons.push("matched via semantic vector search".to_string()),
        (false, true) => reasons.push("matched via full-text search (FTS)".to_string()),
        _ => {}
    }

    if path_match {
        reasons.push(format!(
            "path contains query term(s): {}",
            matched_terms.join(", ")
        ));
    }

    if let Some(vs) = entry.vector_raw_score {
        let label = if vs >= 0.8 {
            "high"
        } else if vs >= 0.6 {
            "moderate"
        } else {
            "low"
        };
        reasons.push(format!("{label} semantic similarity ({vs:.3})"));
    }

    if let Some(fs) = entry.fts_normalized_score {
        let label = if fs >= 0.5 { "strong" } else { "weak" };
        reasons.push(format!("{label} FTS match (score {fs:.3})"));
    }

    let vector_weight = if matches!(mode, SearchMode::Hybrid) {
        0.7
    } else {
        1.0
    };
    let fts_weight = if matches!(mode, SearchMode::Hybrid) {
        0.3
    } else {
        1.0
    };

    SearchExplanation {
        vector_score: entry.vector_raw_score,
        vector_contribution: entry.vector_raw_score.map(|s| s * vector_weight),
        fts_rank: entry.fts_raw_rank,
        fts_score: entry.fts_normalized_score,
        fts_contribution: entry.fts_normalized_score.map(|s| s * fts_weight),
        matched_terms,
        path_match,
        text_preview: entry.text_preview.clone(),
        reasons,
    }
}

/// Give hits, best first, their matching lines from the file on disk, until
/// [`lines::MAX_TOTAL_CHARS`] are used; returns how many hits were left as
/// paths only for the budget (unread hits after it ran out count too). The first hit with matches always
/// gets its lines, so it alone may exceed the budget (at most
/// [`lines::MAX_MATCHES`] blocks of `2 * context + 1` clipped lines).
/// Sensitive files get none: the index never holds their text, and neither
/// do answers.
fn attach_matching_lines(hits: &mut [SearchHit], terms: &[String], context: usize) -> usize {
    let total = hits.len();
    let mut used = 0;
    let mut left_out = 0;
    for (i, hit) in hits.iter_mut().enumerate() {
        if used >= lines::MAX_TOTAL_CHARS {
            // Budget spent: do not read the remaining files at all.
            return left_out + (total - i);
        }
        let path = Path::new(&hit.path);
        if organon_core::sensitive::is_sensitive(path) {
            continue;
        }
        let found = lines::file_matching_lines(path, terms, context);
        if found.is_empty() {
            continue;
        }
        let size: usize = found.iter().map(|l| l.chars().count() + 3).sum();
        if used > 0 && used + size > lines::MAX_TOTAL_CHARS {
            // Too big for what is left; a smaller later hit may still fit.
            left_out += 1;
            continue;
        }
        used += size;
        hit.lines = found;
    }
    left_out
}

/// Shorten a hit for an agent: scores to 3 decimals (17-digit floats are
/// noise an agent pays for on every later turn), and no vector preview in
/// the explanation (the start of the indexed chunk, ~500 characters per hit,
/// not the part that matched).
fn compact_hit(hit: &mut SearchHit) {
    hit.score = round3(hit.score);
    if let Some(exp) = hit.explanation.as_mut() {
        for value in [
            &mut exp.vector_score,
            &mut exp.vector_contribution,
            &mut exp.fts_rank,
            &mut exp.fts_score,
            &mut exp.fts_contribution,
        ]
        .into_iter()
        .flatten()
        {
            *value = round3(*value);
        }
        exp.text_preview = None;
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn build_find_filter(
    state: Option<String>,
    extension: Option<String>,
    created_after: Option<String>,
    modified_after: Option<String>,
    limit: usize,
) -> Result<FindFilter> {
    Ok(FindFilter {
        state,
        extension: extension.map(|ext| ext.trim_start_matches('.').to_string()),
        created_after: created_after
            .as_deref()
            .map(parse_date_to_timestamp)
            .transpose()?,
        modified_after: modified_after
            .as_deref()
            .map(parse_date_to_timestamp)
            .transpose()?,
        larger_than: None,
        offset: 0,
        limit,
    })
}

fn parse_date_to_timestamp(date: &str) -> Result<i64> {
    let parsed = NaiveDate::parse_from_str(date, "%Y-%m-%d")?;
    Ok(parsed
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_utc()
        .timestamp())
}

/// Canonical form of `path`; for a path that does not exist (a deleted
/// file's history), `.` and `..` are resolved lexically, so `scope/../x`
/// cannot pass a prefix check as if it were inside `scope`.
fn canonical_path_string(path: &str) -> String {
    let path = Path::new(path);
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| lexically_normalized(path))
        .to_string_lossy()
        .to_string()
}

fn lexically_normalized(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn path_within_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || (prefix == "/" && path.starts_with('/'))
        || path.starts_with(&format!("{prefix}/"))
}

fn path_query_hint(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().replace(['_', '-', '.'], " "))
        .unwrap_or_else(|| path.to_string())
}

fn path_scope_hint(path: &str) -> String {
    let path = Path::new(path);
    if path.is_dir() {
        path.to_string_lossy().to_string()
    } else {
        path.parent()
            .map(|parent| parent.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string())
    }
}

/// First `max_chars` characters of a text file; never the content of a
/// sensitive file, which must not reach the agent.
fn file_excerpt(path: &str, max_chars: usize) -> Option<String> {
    if organon_core::sensitive::is_sensitive(std::path::Path::new(path)) {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.chars().take(max_chars).collect())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn reverted_content_is_attributed_by_time_too() {
        use organon_core::sources::{MirroredFile, SourceRevision};
        let rev = |hash: &str, author: &str, synced_at: i64| SourceRevision {
            content_hash: hash.into(),
            version: "v".into(),
            revision: Some(format!("c-{author}")),
            author: Some(author.into()),
            modified_at: None,
            synced_at,
        };
        // Ann wrote H1, Bob H2, Carol restored H1 (newest first).
        let file = MirroredFile {
            source: "s".into(),
            kind: "git",
            key: "k".into(),
            revisions: vec![
                rev("h1", "Carol", 30),
                rev("h2", "Bob", 20),
                rev("h1", "Ann", 10),
            ],
        };
        let mut entries: Vec<serde_json::Value> = [("h1", 31), ("h2", 21), ("h1", 11), ("h9", 5)]
            .iter()
            .map(|(h, t)| serde_json::json!({"content_hash": h, "recorded_at": t}))
            .collect();
        annotate_source_revisions(&mut entries, &file);
        let authors: Vec<_> = entries
            .iter()
            .map(|e| e["source_author"].as_str().unwrap_or("-"))
            .collect();
        assert_eq!(authors, ["Carol", "Bob", "Ann", "-"]);
    }

    #[test]
    fn fallbacks_prefer_synced_venv_then_system_python() {
        let dir = tempfile::tempdir().unwrap();
        let programs = |root: &Path| -> Vec<String> {
            super::fallback_bridge_invocations(root)
                .into_iter()
                .inspect(|inv| {
                    assert_eq!(inv.args, ["-m", "ai.bridge"]);
                    assert_eq!(inv.current_dir.as_deref(), Some(root));
                })
                .map(|inv| inv.program)
                .collect()
        };
        assert_eq!(programs(dir.path()), ["python3"]);

        let bin = dir.path().join(".venv/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("python"), "").unwrap();
        let venv = bin.join("python").to_string_lossy().to_string();
        assert_eq!(programs(dir.path()), [venv.as_str(), "python3"]);
    }

    #[test]
    fn bridge_runs_through_uv_inside_project_root() {
        let root = Path::new("/opt/organon");
        let invocation = super::bridge_invocation(root);
        assert_eq!(invocation.program, organon_core::python::uv_bin());
        assert_eq!(
            invocation.args,
            [
                "run",
                "--no-dev",
                "--project",
                "/opt/organon",
                "python",
                "-m",
                "ai.bridge"
            ]
        );
        assert_eq!(invocation.current_dir.as_deref(), Some(root));
    }

    use organon_core::{
        config::OrgConfig,
        entity::{Entity, LifecycleState},
        graph::Graph,
    };
    use tempfile::NamedTempFile;

    use super::*;

    fn test_entity(path: &str) -> Entity {
        Entity {
            id: path.to_string(),
            path: path.to_string(),
            name: Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string(),
            extension: Some("rs".to_string()),
            size_bytes: 42,
            created_at: 1,
            modified_at: 2,
            accessed_at: 3,
            lifecycle: LifecycleState::Active,
            content_hash: Some("hash".to_string()),
            summary: Some("summary".to_string()),
            git_author: Some("Alice".to_string()),
        }
    }

    fn temp_service() -> (McpService, Graph, NamedTempFile) {
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_path_buf();
        let graph = Graph::open(path.to_string_lossy().as_ref()).unwrap();
        let mut config = OrgConfig::default();
        config.indexer.db_path = path.display().to_string();
        (McpService::new(path, config), graph, file)
    }

    /// Writes `files` (name, text) under `dir` and indexes them; with
    /// `fts: false` only the entity is stored (no full-text row).
    fn indexed_files(graph: &Graph, dir: &Path, files: &[(&str, &str)], fts: bool) -> Vec<String> {
        files
            .iter()
            .map(|(name, text)| {
                let path = dir.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap();
                let path = path.to_string_lossy().into_owned();
                graph.upsert(&Entity::from_path(&path).unwrap()).unwrap();
                if fts {
                    graph.update_fts(&path, name, text).unwrap();
                }
                path
            })
            .collect()
    }

    #[test]
    fn find_symbol_returns_definitions_with_bodies_tests_last() {
        let (svc, graph, _db) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let paths = indexed_files(
            &graph,
            &root,
            &[
                ("tests/search_test.rs", "fn search_entities() {}\n"),
                ("src/caller.rs", "fn main() { search_entities(); }\n"),
                (
                    "src/search.rs",
                    "/// Searches.\npub fn search_entities(q: &str) -> usize {\n    q.len()\n}\n",
                ),
            ],
            true,
        );

        let found = svc.find_symbol("search_entities", None, None, 5).unwrap();
        assert_eq!(found.total, 2, "{found:?}");
        let first = &found.items[0];
        assert_eq!(first.path, paths[2]);
        assert_eq!((first.line, first.start_line, first.end_line), (2, 1, 4));
        assert_eq!(first.kind, "function");
        assert!(first.body.contains("q.len()") && !first.in_test);
        assert!(found.items[1].in_test && found.items[1].path == paths[0]);

        assert!(svc
            .find_symbol("search_entities", Some("struct"), None, 5)
            .unwrap()
            .items
            .is_empty());
        assert!(svc.find_symbol("not an identifier", None, None, 5).is_err());
    }

    #[test]
    fn find_symbol_reads_code_files_the_full_text_index_missed() {
        let (svc, graph, _db) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let paths = indexed_files(
            &graph,
            &root,
            &[("big.py", "class Store:\n    pass\n")],
            false,
        );
        let found = svc.find_symbol("Store", None, None, 5).unwrap();
        assert_eq!(found.items.len(), 1);
        assert_eq!(
            (found.items[0].path.as_str(), found.items[0].kind.as_str()),
            (paths[0].as_str(), "class")
        );
    }

    #[test]
    fn get_file_content_returns_one_symbol() {
        let (svc, _graph, _db) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(
            &file,
            "fn a() {}\n\n/// Doc.\nfn get_impact() {\n    1\n}\n\nfn b() {}\n",
        )
        .unwrap();
        let path = file.to_string_lossy();
        let window = svc
            .get_symbol_window(&path, "get_impact", WindowRequest::default())
            .unwrap();
        assert_eq!(window.content, "/// Doc.\nfn get_impact() {\n    1\n}\n");
        assert_eq!((window.start_line, window.end_line), (3, 6));
        let missing = svc
            .get_symbol_window(&path, "nope", WindowRequest::default())
            .unwrap_err();
        assert!(missing.to_string().contains("find_symbol"), "{missing}");
    }

    #[test]
    fn get_file_content_refuses_sensitive_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let env_file = root.join("prod.env");
        std::fs::write(&env_file, "API_KEY=zzz\n").unwrap();
        let (svc, _graph, _db) = temp_scoped_service(root.to_str().unwrap());

        let err = svc
            .get_file_content(env_file.to_str().unwrap())
            .unwrap_err()
            .to_string();

        assert!(err.contains("sensitive"), "{err}");
        assert!(!err.contains("zzz"), "{err}");
    }

    #[test]
    fn prepare_edit_summarises_impact_tests_and_uses_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let p = |rel: &str| root.join(rel).display().to_string();
        let (svc, graph, _db) = temp_scoped_service(root.to_str().unwrap());
        for rel in [
            "src/auth.rs",
            "src/api.rs",
            "src/main.rs",
            "src/util.rs",
            "tests/auth_test.rs",
        ] {
            graph.upsert(&test_entity(&p(rel))).unwrap();
        }
        graph
            .upsert_relation(&p("src/api.rs"), &p("src/auth.rs"), "imports")
            .unwrap();
        graph
            .upsert_relation(&p("src/main.rs"), &p("src/api.rs"), "imports")
            .unwrap();
        graph
            .upsert_relation(&p("src/auth.rs"), &p("src/util.rs"), "imports")
            .unwrap();
        graph
            .upsert_relation(&p("tests/auth_test.rs"), &p("src/auth.rs"), "imports")
            .unwrap();

        // A relative request path resolves against the session scope.
        let brief = svc.prepare_edit("src/auth.rs", 10).unwrap();

        assert_eq!(brief.path, "src/auth.rs");
        assert_eq!(brief.root.as_deref(), root.to_str());
        assert_eq!(brief.lifecycle.as_deref(), Some("active"));
        assert_eq!((brief.impact.direct, brief.impact.total), (2, 3));
        assert_eq!(
            brief.impact.dependents,
            ["src/api.rs", "tests/auth_test.rs", "src/main.rs"]
        );
        assert_eq!(brief.uses, ["src/util.rs"]);
        assert_eq!(brief.tests[0].path, "tests/auth_test.rs");
        assert!(
            brief.tests[0].why.contains("name match"),
            "{}",
            brief.tests[0].why
        );
        assert!(!brief.tests[0].why.contains("test file"));
        assert!(brief.commits.is_empty(), "not a git repository");

        let short = svc.prepare_edit(&p("src/auth.rs"), 1).unwrap();
        assert_eq!(short.impact.dependents.len(), 1);
        assert_eq!(short.impact.more, 2);
    }

    #[test]
    fn get_file_window_reads_text_line_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let file = root.join("big.rs");
        let text: String = (1..=500).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&file, &text).unwrap();
        let (svc, _graph, _db) = temp_scoped_service(root.to_str().unwrap());

        let req = WindowRequest {
            start_line: 100,
            end_line: Some(101),
            ..Default::default()
        };
        let w = svc.get_file_window(file.to_str().unwrap(), req).unwrap();
        assert_eq!(w.content, "line 100\nline 101\n");
        assert_eq!(w.total_lines, 500);

        let capped = WindowRequest {
            max_chars: 100,
            ..Default::default()
        };
        let w = svc.get_file_window(file.to_str().unwrap(), capped).unwrap();
        assert!(w.truncated);
        assert_eq!(w.next_start_line, Some(w.end_line + 1));
    }

    #[test]
    fn semantic_modes_fall_back_to_fts_without_the_python_layer() {
        let missing = || Err::<(), _>("no python layer");
        let found = || Ok::<_, ()>(());
        for mode in [SearchMode::Vector, SearchMode::Hybrid] {
            let (run, warning) = runnable_search_mode(mode, missing);
            assert!(matches!(run, SearchMode::Fts));
            assert!(warning.unwrap().contains("full-text"));
            let (run, warning) = runnable_search_mode(mode, found);
            assert_eq!(std::mem::discriminant(&run), std::mem::discriminant(&mode));
            assert!(warning.is_none());
        }
        let (run, warning) = runnable_search_mode(SearchMode::Fts, || -> Result<(), ()> {
            panic!("FTS never needs the Python layer")
        });
        assert!(matches!(run, SearchMode::Fts) && warning.is_none());
    }

    fn temp_scoped_service(scope: &str) -> (McpService, Graph, NamedTempFile) {
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_path_buf();
        let graph = Graph::open(path.to_string_lossy().as_ref()).unwrap();
        let mut config = OrgConfig::default();
        config.indexer.db_path = path.display().to_string();
        (
            McpService::new_with_scope(path, config, Some(PathBuf::from(scope))),
            graph,
            file,
        )
    }

    #[test]
    fn relative_paths_are_taken_from_the_session_scope() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/lib.rs");
        std::fs::write(&file, "pub fn a() {}\n").unwrap();
        let (service, graph, _db) = temp_scoped_service(root.to_str().unwrap());
        graph
            .upsert(&Entity::from_path(file.to_str().unwrap()).unwrap())
            .unwrap();

        for request in ["src/lib.rs", "./src/lib.rs", file.to_str().unwrap()] {
            let entity = service.get_entity(request).unwrap();
            assert_eq!(
                entity.map(|e| e.path).as_deref(),
                file.to_str(),
                "{request}"
            );
        }
        assert_eq!(
            service.effective_prefix(Some("src")).unwrap().as_deref(),
            root.join("src").to_str()
        );
        // `..` still cannot leave the scope.
        assert!(service.get_entity("../outside.rs").is_err());
        assert!(service.effective_prefix(Some("..")).is_err());
    }

    #[test]
    fn query_route_files_separates_direct_and_connected_with_scope() {
        let (service, graph, _file) = temp_scoped_service("/tmp/work");
        for path in [
            "/tmp/work/route.py",
            "/tmp/work/model.py",
            "/tmp/other/private.py",
        ] {
            graph.upsert(&test_entity(path)).unwrap();
        }
        graph
            .update_fts("/tmp/work/route.py", "route.py", "@app.get('/x/sds/sd')")
            .unwrap();
        graph
            .upsert_relation("/tmp/work/route.py", "/tmp/work/model.py", "imports")
            .unwrap();
        graph
            .upsert_relation("/tmp/work/route.py", "/tmp/other/private.py", "imports")
            .unwrap();

        let response = service.query_route_files("/x/sds/sd", None, 10, 0).unwrap();
        assert_eq!(response.items.len(), 2);
        assert_eq!(response.items[0].path, "/tmp/work/route.py");
        assert_eq!(response.items[0].match_percent, Some(100));
        assert_eq!(response.items[1].path, "/tmp/work/model.py");
        assert_eq!(response.items[1].match_percent, None);
        assert!(response.items[1].reason.contains("imports"));
        assert!(!response.has_more);
        let page = service.query_route_files("/x/sds/sd", None, 1, 1).unwrap();
        assert_eq!(page.items[0].path, "/tmp/work/model.py");
        assert!(service
            .query_route_files("/x/sds/sd", Some("/tmp/other"), 10, 0)
            .is_err());
    }

    #[test]
    fn query_route_files_returns_composed_route_and_prefix_files() {
        let (service, _graph, file) = temp_scoped_service("/tmp/work");
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute(
                "INSERT INTO indexed_routes(route, handler_path, provenance) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    "/api/users/login",
                    "/tmp/work/auth.py",
                    r#"["/tmp/work/auth.py","/tmp/work/api.py","/tmp/work/settings.py"]"#
                ],
            )
            .unwrap();

        let response = service
            .query_route_files("/api/users/login", None, 10, 0)
            .unwrap();
        assert_eq!(response.items.len(), 3);
        assert_eq!(response.items[0].path, "/tmp/work/auth.py");
        assert_eq!(response.items[0].match_percent, Some(100));
        assert_eq!(response.items[1].kind, "connected");
        assert_eq!(response.items[1].match_percent, None);
        assert!(response.items[1].reason.contains("prefix"));
    }

    #[test]
    fn query_route_files_empty_index_does_not_claim_complete_search() {
        let (service, _graph, _file) = temp_service();
        let response = service.query_route_files("/x/sds/sd", None, 20, 0).unwrap();
        assert!(response.items.is_empty());
        assert!(!response.has_more);
        assert!(response.coverage_note.contains("indexed text"));
    }

    #[test]
    fn query_files_explains_direct_and_model_consumers_without_invented_percentages() {
        let (service, graph, _file) = temp_scoped_service("/tmp/work");
        for path in [
            "/tmp/work/models.py",
            "/tmp/work/handler.py",
            "/tmp/work/unrelated.py",
            "/tmp/work/billing.py",
            "/tmp/work/invoice/entry.py",
            "/tmp/other/secret.py",
        ] {
            graph.upsert(&test_entity(path)).unwrap();
        }
        graph
            .update_fts("/tmp/work/models.py", "models.py", "class Order: pass")
            .unwrap();
        graph
            .update_fts("/tmp/work/billing.py", "billing.py", "billing job")
            .unwrap();
        graph
            .update_fts("/tmp/work/invoice/entry.py", "entry.py", "unrelated text")
            .unwrap();
        graph
            .upsert_relation("/tmp/work/handler.py", "/tmp/work/models.py", "imports")
            .unwrap();
        graph
            .upsert_relation("/tmp/work/models.py", "/tmp/work/unrelated.py", "imports")
            .unwrap();
        graph
            .upsert_relation("/tmp/other/secret.py", "/tmp/work/models.py", "imports")
            .unwrap();

        let model = service
            .query_files("Order", FileQueryKind::Model, None, 1, 0, false)
            .unwrap();
        assert_eq!(model.items[0].path, "/tmp/work/models.py");
        assert_eq!(model.items[0].match_percent, Some(100));
        assert!(model.has_more);
        let consumer = service
            .query_files("Order", FileQueryKind::Model, None, 1, 1, false)
            .unwrap();
        assert_eq!(consumer.items[0].path, "/tmp/work/handler.py");
        assert_eq!(consumer.items[0].kind, "connected");
        assert_eq!(consumer.items[0].match_percent, None);
        assert!(consumer.items[0].reason.contains("imports"));
        assert!(!consumer.has_more);
        assert!(!service
            .query_files("Order", FileQueryKind::Model, None, 20, 0, false)
            .unwrap()
            .items
            .iter()
            .any(|item| item.path == "/tmp/work/unrelated.py"));

        let partial = service
            .query_files(
                "billing invoice",
                FileQueryKind::Functionality,
                None,
                20,
                0,
                false,
            )
            .unwrap();
        assert_eq!(partial.items[0].path, "/tmp/work/billing.py");
        assert_eq!(partial.items[0].match_percent, Some(50));
        let path_only = service
            .query_files("invoice", FileQueryKind::Functionality, None, 20, 0, false)
            .unwrap();
        assert_eq!(path_only.items[0].path, "/tmp/work/invoice/entry.py");
        assert_eq!(path_only.items[0].match_percent, Some(100));
        assert!(service
            .query_files(
                "Order",
                FileQueryKind::Model,
                Some("/tmp/other"),
                20,
                0,
                false
            )
            .is_err());
    }

    #[test]
    fn root_scope_includes_descendants_for_file_queries() {
        let (service, graph, _file) = temp_scoped_service("/");
        graph.upsert(&test_entity("/tmp/work/a.rs")).unwrap();
        graph
            .update_fts("/tmp/work/a.rs", "a.rs", "invoice")
            .unwrap();
        let response = service
            .query_files("invoice", FileQueryKind::Functionality, None, 20, 0, false)
            .unwrap();
        assert_eq!(response.items[0].path, "/tmp/work/a.rs");
    }

    #[test]
    fn query_history_events_filters_dates_scope_event_and_archive() {
        let (service, _graph, file) = temp_scoped_service("/tmp/work");
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        let timestamp = |day: u32| {
            NaiveDate::from_ymd_opt(2026, 11, day)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp()
        };
        for (table, id, path, event, day, gap) in [
            ("entity_history", 1, "/tmp/work/a.rs", "modified", 2, 1),
            ("entity_history", 2, "/tmp/work/a.rs", "deleted", 3, 0),
            (
                "entity_history",
                3,
                "/tmp/other/secret.rs",
                "modified",
                2,
                0,
            ),
            (
                "entity_history_archive",
                4,
                "/tmp/work/a.rs",
                "created",
                1,
                0,
            ),
        ] {
            connection
                .execute(
                    &format!("INSERT INTO {table} (id, entity_id, path, event, recorded_at, observation_gap) VALUES (?1, 'id', ?2, ?3, ?4, ?5)"),
                    rusqlite::params![id, path, event, timestamp(day), gap],
                )
                .unwrap();
        }
        let mut request = QueryHistoryEventsRequest {
            from_date: Some("2026-11-01".to_string()),
            to_date: Some("2026-11-02".to_string()),
            since: None,
            cursor: None,
            path_prefix: None,
            event: None,
            include_archive: Some(true),
            limit: Some(1),
            offset: Some(0),
        };
        let page = service.query_history_events(&request).unwrap();
        assert_eq!(page.items[0].event, "modified");
        assert!(page.items[0].observation_gap);
        assert!(page.has_more);
        request.offset = Some(1);
        let page = service.query_history_events(&request).unwrap();
        assert_eq!(page.items[0].event, "created");
        assert!(page.items[0].archived);
        assert!(!page.has_more);
        request.offset = None;
        request.include_archive = Some(false);
        request.event = Some("created".to_string());
        assert!(service
            .query_history_events(&request)
            .unwrap()
            .items
            .is_empty());
        request.event = Some("bogus".to_string());
        assert!(service.query_history_events(&request).is_err());
        request.event = None;
        request.path_prefix = Some("/tmp/other".to_string());
        assert!(service.query_history_events(&request).is_err());
        request.path_prefix = None;
        request.to_date = Some("2026-10-31".to_string());
        assert!(service.query_history_events(&request).is_err());
    }

    #[test]
    fn query_history_events_since_and_cursor() {
        let (service, _graph, file) = temp_scoped_service("/tmp/work");
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        let change = r#"{"start_line":3,"before":"a\nb\n","after":"x\n"}"#;
        for (id, at) in [(1, 100), (2, 200), (3, 200), (4, 300)] {
            connection
                .execute(
                    "INSERT INTO entity_history (id, entity_id, path, event, recorded_at, text_change, observation_gap)
                     VALUES (?1, 'id', '/tmp/work/a.rs', 'modified', ?2, ?3, 0)",
                    rusqlite::params![id, at, change],
                )
                .unwrap();
        }
        let mut request = QueryHistoryEventsRequest {
            from_date: None,
            to_date: None,
            since: Some(200),
            cursor: None,
            path_prefix: None,
            event: None,
            include_archive: None,
            limit: Some(2),
            offset: None,
        };
        let page = service.query_history_events(&request).unwrap();
        let ids: Vec<i64> = page.items.iter().map(|item| item.id).collect();
        assert_eq!(ids, [4, 3]);
        assert_eq!(page.latest, Some(300));
        assert_eq!(page.next_cursor.as_deref(), Some("200:3"));
        // A new event arrives between pages; the cursor page is unaffected.
        connection
            .execute(
                "INSERT INTO entity_history (id, entity_id, path, event, recorded_at, observation_gap)
                 VALUES (5, 'id', '/tmp/work/a.rs', 'deleted', 400, 0)",
                [],
            )
            .unwrap();
        request.cursor = page.next_cursor;
        let page = service.query_history_events(&request).unwrap();
        let ids: Vec<i64> = page.items.iter().map(|item| item.id).collect();
        assert_eq!(ids, [2]);
        assert!(!page.has_more);
        // Items carry line counts, not the changed text.
        let item = serde_json::to_value(&page.items[0]).unwrap();
        assert_eq!(item["changed_line"], 3);
        assert_eq!(
            (item["removed_lines"].clone(), item["added_lines"].clone()),
            (2.into(), 1.into())
        );
        assert!(item.get("text_change").is_none() && item.get("observation_gap").is_none());

        request.cursor = Some("300:4".into());
        request.offset = Some(2);
        assert!(
            service.query_history_events(&request).is_err(),
            "cursor and offset together"
        );
        request.offset = None;
        request.since = Some(2_000_000_000); // 2033
        request.to_date = Some("2026-11-30".into());
        assert!(
            service.query_history_events(&request).is_err(),
            "to_date before since"
        );
        request.to_date = None;
        request.since = None;
        request.cursor = None;
        assert!(
            service.query_history_events(&request).is_err(),
            "needs from_date or since"
        );
        request.since = Some(0);
        request.cursor = Some("garbage".into());
        assert!(service.query_history_events(&request).is_err());
    }

    #[test]
    fn get_entity_returns_row() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/main.rs")).unwrap();

        let entity = svc.get_entity("/tmp/main.rs").unwrap().unwrap();
        assert_eq!(entity.path, "/tmp/main.rs");
    }

    #[test]
    fn get_history_exposes_text_change() {
        let (service, graph, _db) = temp_service();
        let file = NamedTempFile::new().unwrap();
        let path = std::fs::canonicalize(file.path()).unwrap();
        std::fs::write(&path, "old\n").unwrap();
        graph
            .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
            .unwrap();
        std::fs::write(&path, "new\n").unwrap();
        graph
            .upsert(&Entity::from_path(path.to_str().unwrap()).unwrap())
            .unwrap();

        let response = service.get_history(path.to_str().unwrap(), 10).unwrap();
        let changed = response
            .entries
            .iter()
            .find(|entry| entry["event"] == "modified")
            .unwrap();
        assert_eq!(changed["text_change"]["before"], "old\n");
        assert_eq!(changed["text_change"]["after"], "new\n");
        assert_eq!(changed["observation_gap"], false);
    }

    #[test]
    fn graph_stats_counts_entities_and_relations() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/a.rs")).unwrap();
        graph.upsert(&test_entity("/tmp/b.rs")).unwrap();
        graph
            .upsert_relation("/tmp/a.rs", "/tmp/b.rs", "imports")
            .unwrap();

        let stats = svc.graph_stats().unwrap();
        assert_eq!(stats.total_entities, 2);
        assert_eq!(stats.total_relations, 1);
    }

    #[test]
    fn scoped_service_filters_stats_and_rejects_out_of_scope_paths() {
        let (svc, graph, _file) = temp_scoped_service("/tmp/work");
        graph.upsert(&test_entity("/tmp/work/a.rs")).unwrap();
        graph.upsert(&test_entity("/tmp/other/b.rs")).unwrap();

        let stats = svc.graph_stats().unwrap();
        assert_eq!(stats.total_entities, 1);
        assert!(svc.get_entity("/tmp/other/b.rs").is_err());
    }

    #[test]
    fn get_graph_walks_edges() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/a.rs")).unwrap();
        graph.upsert(&test_entity("/tmp/b.rs")).unwrap();
        graph.upsert(&test_entity("/tmp/c.rs")).unwrap();
        graph
            .upsert_relation("/tmp/a.rs", "/tmp/b.rs", "imports")
            .unwrap();
        graph
            .upsert_relation("/tmp/b.rs", "/tmp/c.rs", "imports")
            .unwrap();

        let result = svc.get_graph("/tmp/a.rs", 2).unwrap();
        assert!(result.nodes.contains(&"/tmp/a.rs".to_string()));
        assert!(result.nodes.contains(&"/tmp/b.rs".to_string()));
        assert!(result.nodes.contains(&"/tmp/c.rs".to_string()));
        assert_eq!(result.edges.len(), 2);
    }

    fn real_fts_files(graph: &Graph, dir: &Path, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, "zebra crossing\n").unwrap();
                let path = path.to_string_lossy().into_owned();
                graph.upsert(&Entity::from_path(&path).unwrap()).unwrap();
                graph.update_fts(&path, name, "zebra crossing").unwrap();
                path
            })
            .collect()
    }

    #[test]
    fn search_files_keeps_hits_inside_the_scope_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("scope")).unwrap();
        std::fs::create_dir(root.join("scope-x")).unwrap();
        let scope = root.join("scope");
        let (svc, graph, _db) = temp_scoped_service(scope.to_str().unwrap());
        let paths = real_fts_files(&graph, &root, &["scope/in.py", "scope-x/out.py"]);

        let hits = svc
            .search_files(
                "zebra",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();

        let found: Vec<_> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            found,
            [paths[0].as_str()],
            "a sibling with the scope as name prefix"
        );
    }

    #[test]
    fn search_files_drops_deleted_fts_hit() {
        let (svc, graph, _db) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let paths = real_fts_files(&graph, &root, &["live.py", "gone.py"]);
        std::fs::remove_file(&paths[1]).unwrap();

        let hits = svc
            .search_files(
                "zebra",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();

        let found: Vec<_> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(found, [paths[0].as_str()]);
    }

    #[test]
    fn search_files_marks_changed_fts_hit() {
        let (svc, graph, _db) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let paths = real_fts_files(&graph, &root, &["live.py", "edited.py"]);
        std::fs::write(&paths[1], "zebra crossing, now much longer\n").unwrap();

        let hits = svc
            .search_files(
                "zebra",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();

        let edited = hits.iter().find(|h| h.path == paths[1]).unwrap();
        let live = hits.iter().find(|h| h.path == paths[0]).unwrap();
        assert!(edited.changed_since_indexed);
        assert!(!live.changed_since_indexed);
        assert!(serde_json::to_string(edited)
            .unwrap()
            .contains("changed_since_indexed"));
        assert!(!serde_json::to_string(live)
            .unwrap()
            .contains("changed_since_indexed"));
    }

    #[test]
    fn refresh_warning_only_when_pending() {
        use organon_core::fresh::RefreshStats;
        assert_eq!(refresh_warning(None), None);
        assert_eq!(refresh_warning(Some(RefreshStats::default())), None);
        assert_eq!(
            refresh_warning(Some(RefreshStats {
                pending: 4,
                ..Default::default()
            }))
            .as_deref(),
            Some("4 changed file(s) not yet re-indexed; results may miss them")
        );
        assert_eq!(
            refresh_warning(Some(RefreshStats {
                unchecked: 9,
                ..Default::default()
            }))
            .as_deref(),
            Some("9 file(s) not yet checked for changes; results may miss them")
        );
        assert_eq!(
            refresh_warning(Some(RefreshStats {
                error: Some("database is locked".into()),
                ..Default::default()
            }))
            .as_deref(),
            Some("index refresh skipped (database is locked); results may be stale")
        );
    }

    #[test]
    fn search_files_fts_works() {
        let (svc, graph, _file) = temp_service();
        // Real files: search drops hits whose file is gone from disk.
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let graph_rs = root.join("graph.rs").to_string_lossy().into_owned();
        let notes_rs = root.join("notes.rs").to_string_lossy().into_owned();
        for (path, text) in [
            (&graph_rs, "entity graph sqlite search"),
            (&notes_rs, "gardening shopping list"),
        ] {
            std::fs::write(path, text).unwrap();
            graph.upsert(&Entity::from_path(path).unwrap()).unwrap();
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            graph.update_fts(path, name, text).unwrap();
        }

        let hits = svc
            .search_files(
                "graph sqlite",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();
        assert_eq!(hits[0].path, graph_rs);
        assert!(
            hits[0].explanation.is_none(),
            "explain=false should not attach explanation"
        );
    }

    #[test]
    fn search_files_fts_ranks_by_bm25() {
        let (svc, graph, _file) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        // The weaker match sorts first by path, so path order would fail.
        let weak = root.join("a_weak.rs").to_string_lossy().into_owned();
        let strong = root.join("z_strong.rs").to_string_lossy().into_owned();
        for (path, text) in [
            (
                &weak,
                "a long file about many other things that mentions sqlite once \
                 among gardening shopping lists cooking travel weather music",
            ),
            (&strong, "sqlite graph sqlite graph"),
        ] {
            std::fs::write(path, text).unwrap();
            graph.upsert(&Entity::from_path(path).unwrap()).unwrap();
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            graph.update_fts(path, name, text).unwrap();
        }
        let hits = svc
            .search_files(
                "sqlite graph",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();
        // Both terms are required by FTS5's implicit AND, so only `strong`
        // matches "sqlite graph"; query one shared term to compare.
        assert_eq!(hits[0].path, strong);
        let hits = svc
            .search_files(
                "sqlite",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                false,
            )
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].path, strong, "{hits:?}");
        assert!(hits[0].score > hits[1].score, "{hits:?}");
    }

    fn no_python() -> Result<()> {
        bail!("no Python layer")
    }

    #[test]
    fn saved_and_file_queries_report_the_full_text_fallback() {
        let (mut svc, graph, _file) = temp_service();
        svc.python_layer = no_python;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let path = root.join("graph.rs").to_string_lossy().into_owned();
        std::fs::write(&path, "entity graph sqlite search").unwrap();
        graph.upsert(&Entity::from_path(&path).unwrap()).unwrap();
        graph
            .update_fts(&path, "graph.rs", "entity graph sqlite search")
            .unwrap();

        let vector = serde_json::json!({"kind": "search", "query": "graph sqlite"});
        let out = svc.run_query_spec(&vector).unwrap();
        assert_eq!(out.total, 1, "it ran as full-text search");
        assert_eq!(out.warnings, [NO_PYTHON_FTS_WARNING]);
        let fts = serde_json::json!({"kind": "search", "query": "graph sqlite", "mode": "fts"});
        assert!(svc.run_query_spec(&fts).unwrap().warnings.is_empty());

        let files = svc
            .query_files("graph", FileQueryKind::Functionality, None, 10, 0, true)
            .unwrap();
        assert_eq!(files.warnings, [NO_PYTHON_FTS_WARNING]);
        let files = svc
            .query_files("graph", FileQueryKind::Functionality, None, 10, 0, false)
            .unwrap();
        assert!(
            files.warnings.is_empty(),
            "no semantic candidates asked for"
        );
    }

    #[test]
    fn an_explicit_python_project_counts_as_present() {
        let missing = || -> Result<()> { bail!("not found") };
        // Set but wrong: the search runs and reports the misconfiguration,
        // instead of silently falling back to full-text search.
        assert!(python_layer_from(Some("/nonexistent".into()), missing).is_ok());
        assert!(python_layer_from(Some("".into()), missing).is_err());
        assert!(python_layer_from(None, missing).is_err());
        assert!(python_layer_from(None, || Ok(())).is_ok());
    }

    #[test]
    fn hits_get_matching_lines_except_sensitive_files() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("sensitive.rs");
        let secret = dir.path().join(".env");
        std::fs::write(&code, "const PATTERNS: &[&str] = &[\n    \"*.pem\",\n];\n").unwrap();
        std::fs::write(&secret, "PEM_KEY=hunter2\n").unwrap();
        let hit = |path: &Path| SearchHit {
            path: path.to_string_lossy().into_owned(),
            score: 1.0,
            source: "fts".into(),
            explanation: None,
            changed_since_indexed: false,
            lines: Vec::new(),
        };
        let mut hits = vec![hit(&code), hit(&secret)];
        assert_eq!(
            attach_matching_lines(&mut hits, &lines::query_terms("pem"), 1),
            0
        );
        assert_eq!(
            hits[0].lines,
            ["1-const PATTERNS: &[&str] = &[", "2:    \"*.pem\",", "3-];"]
        );
        assert!(hits[1].lines.is_empty(), "no text of sensitive files");
        let json = serde_json::to_value(&hits[1]).unwrap();
        assert!(json.get("lines").is_none(), "empty lines are left out");

        // Over the total budget, lower-ranked hits keep only their path.
        let big = dir.path().join("big.rs");
        std::fs::write(&big, format!("pem {}\n", "x".repeat(190)).repeat(3)).unwrap();
        let mut many: Vec<_> = (0..30).map(|_| hit(&big)).collect();
        let left_out = attach_matching_lines(&mut many, &lines::query_terms("pem"), 0);
        let kept = many.iter().filter(|h| !h.lines.is_empty()).count();
        assert!(kept > 0 && left_out > 0 && kept + left_out == 30);
        assert!(
            many[..kept].iter().all(|h| !h.lines.is_empty()),
            "best first"
        );
    }

    #[test]
    fn compact_hit_rounds_scores_and_drops_the_preview() {
        let mut hit = SearchHit {
            path: "a.rs".into(),
            score: 0.387_309_012_847_346_77,
            source: "hybrid".into(),
            explanation: Some(SearchExplanation {
                fts_rank: Some(-14.980_024_120_828_457),
                text_preview: Some("x".repeat(500)),
                ..Default::default()
            }),
            changed_since_indexed: false,
            lines: Vec::new(),
        };
        compact_hit(&mut hit);
        assert_eq!(hit.score, 0.387);
        let exp = hit.explanation.unwrap();
        assert_eq!(exp.fts_rank, Some(-14.98));
        assert_eq!(exp.text_preview, None);
        // Empty match lists and a false path match are left out.
        let json = serde_json::to_value(&exp).unwrap();
        assert!(json.get("matched_terms").is_none() && json.get("path_match").is_none());
    }

    #[test]
    fn saved_search_queries_return_compact_hits() {
        let (svc, graph, _file) = temp_service();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let path = root.join("graph.rs").to_string_lossy().into_owned();
        std::fs::write(&path, "entity graph sqlite search").unwrap();
        graph.upsert(&Entity::from_path(&path).unwrap()).unwrap();
        graph
            .update_fts(&path, "graph.rs", "entity graph sqlite search")
            .unwrap();

        let spec = serde_json::json!({"kind": "search", "query": "graph sqlite", "mode": "fts"});
        let out = svc.run_query_spec(&spec).unwrap();
        assert_eq!(out.total, 1);
        let score = out.items[0]["score"].as_f64().unwrap();
        assert_eq!(score, (score * 1000.0).round() / 1000.0, "{score}");
    }

    #[test]
    fn search_files_fts_explain_returns_explanation() {
        let (svc, graph, _file) = temp_service();
        // Real files: search drops hits whose file is gone from disk.
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let graph_rs = root.join("graph.rs").to_string_lossy().into_owned();
        let notes_rs = root.join("notes.rs").to_string_lossy().into_owned();
        for (path, text) in [
            (&graph_rs, "entity graph sqlite search"),
            (&notes_rs, "gardening shopping list"),
        ] {
            std::fs::write(path, text).unwrap();
            graph.upsert(&Entity::from_path(path).unwrap()).unwrap();
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            graph.update_fts(path, name, text).unwrap();
        }

        let hits = svc
            .search_files(
                "graph sqlite",
                5,
                None,
                SearchMode::Fts,
                &FindFilter::default(),
                true,
            )
            .unwrap();
        assert_eq!(hits[0].path, graph_rs);
        let exp = hits[0]
            .explanation
            .as_ref()
            .expect("explanation present when explain=true");
        assert!(exp.fts_score.is_some(), "FTS hit should have fts_score");
        assert!(
            exp.vector_score.is_none(),
            "FTS-only hit should not have vector_score"
        );
        assert!(!exp.reasons.is_empty(), "reasons should be non-empty");
        assert!(
            exp.reasons.iter().any(|r| r.contains("full-text search")),
            "reasons should mention FTS"
        );
        // "graph" appears in the path "/tmp/graph.rs"
        assert!(exp.path_match, "query term 'graph' should match path");
    }

    #[test]
    fn entity_resource_formats_output() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/main.rs")).unwrap();

        let text = svc.entity_resource("/tmp/main.rs").unwrap();
        assert!(text.contains("path: /tmp/main.rs"));
        assert!(text.contains("lifecycle: active"));
    }

    #[tokio::test]
    async fn server_info_enables_resources() {
        let server = OrganonMcpServer::new(McpService::default());
        let info = server.get_info();
        assert!(info.capabilities.resources.is_some());
        assert_eq!(info.server_info.name, "organon");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn http_server_accepts_loopback_hosts() {
        assert!(ensure_loopback_host("127.0.0.1").is_ok());
        assert!(ensure_loopback_host("::1").is_ok());
        assert!(ensure_loopback_host("[::1]").is_ok());
    }

    #[test]
    fn http_server_rejects_non_loopback_hosts() {
        assert!(ensure_loopback_host("0.0.0.0").is_err());
        assert!(ensure_loopback_host("192.168.1.10").is_err());
        assert!(ensure_loopback_host("localhost").is_err());
    }

    #[test]
    fn mcp_resource_limits_are_bounded() {
        assert_eq!(MAX_MCP_RESULTS, 100);
        assert_eq!(MAX_MCP_CONTEXT_BUDGET, 100_000);
        assert_eq!(MAX_MCP_GRAPH_DEPTH, 5);

        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/main.rs")).unwrap();

        let impact = svc.get_impact("/tmp/main.rs", u8::MAX).unwrap();
        assert_eq!(impact.depth, MAX_MCP_GRAPH_DEPTH);

        let context = svc
            .build_context(BuildContextParams {
                query: None,
                seed_path: Some("/tmp/main.rs"),
                path_prefix: None,
                budget_chars: usize::MAX,
                limit: usize::MAX,
                mode: SearchMode::Fts,
                metadata_filter: &FindFilter::default(),
            })
            .unwrap();
        assert_eq!(context.budget_chars, MAX_MCP_CONTEXT_BUDGET);
    }

    #[test]
    fn impact_pages_keep_totals_and_flag_more() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/core.rs")).unwrap();
        for i in 0..5 {
            graph
                .upsert_relation(&format!("/tmp/user{i}.rs"), "/tmp/core.rs", "imports")
                .unwrap();
        }
        let full = svc.get_impact("/tmp/core.rs", 1).unwrap();
        assert_eq!(full.total, 5);

        let first = full.clone().page(0, 2);
        assert_eq!(
            (first.entries.len(), first.has_more, first.total),
            (2, true, 5)
        );
        let last = full.clone().page(4, 2);
        assert_eq!((last.entries.len(), last.has_more), (1, false));
        assert_eq!(last.entries[0], full.entries[4]);
        assert!(full.page(10, 2).entries.is_empty());
    }

    #[test]
    fn build_context_items_are_compact() {
        let (svc, graph, _file) = temp_service();
        graph.upsert(&test_entity("/tmp/main.rs")).unwrap();
        graph
            .upsert_relation("/tmp/main.rs", "/tmp/lib.rs", "imports")
            .unwrap();
        graph
            .upsert_relation("/tmp/cli.rs", "/tmp/main.rs", "imports")
            .unwrap();

        let context = svc
            .build_context(BuildContextParams {
                query: None,
                seed_path: Some("/tmp/main.rs"),
                path_prefix: None,
                budget_chars: 4000,
                limit: 5,
                mode: SearchMode::Fts,
                metadata_filter: &FindFilter::default(),
            })
            .unwrap();
        let item = &context.items[0];
        let value = serde_json::to_value(item).unwrap();
        let relations = value["relations"].as_array().unwrap();
        assert!(relations.contains(&serde_json::json!({"kind": "imports", "to": "/tmp/lib.rs"})));
        assert!(relations.contains(&serde_json::json!({"kind": "imports", "from": "/tmp/cli.rs"})));
        for event in value["recent_history"].as_array().unwrap() {
            let keys: Vec<&str> = event
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert!(
                keys.iter().all(|k| [
                    "event",
                    "recorded_at",
                    "old_path",
                    "lifecycle",
                    "changed_line"
                ]
                .contains(k)),
                "unexpected history keys {keys:?}"
            );
        }
        assert_eq!(value.get("summary").is_some(), item.summary.is_some());
    }

    #[test]
    fn instructions_name_only_real_tools_and_stay_short() {
        let server = OrganonMcpServer::new(McpService::default());
        let tools: Vec<String> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        let instructions = server.get_info().instructions.expect("instructions");

        let named: Vec<&str> = instructions.split('`').skip(1).step_by(2).collect();
        assert!(named.len() >= 5, "{named:?}");
        for name in named {
            assert!(tools.iter().any(|tool| tool == name), "no tool {name}");
        }
        assert!(instructions.len() < 1_000, "{} chars", instructions.len());
    }

    #[test]
    fn core_tool_set_serves_only_core_tools_and_names_only_them() {
        let core = resolve_tool_names("core").unwrap();
        let server = OrganonMcpServer::with_tools(McpService::default(), Some(&core));
        let mut served: Vec<String> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        served.sort();
        let mut expected: Vec<String> = CORE_TOOLS.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(served, expected);
        assert!(!server.tool_router.has_route("graph_stats"));
        // Through the handler, not the field: the `tool_handler` default
        // router would rebuild every tool and ignore the filter.
        assert!(ServerHandler::get_tool(&server, "graph_stats").is_none());
        assert!(ServerHandler::get_tool(&server, "find_symbol").is_some());

        let instructions = server.get_info().instructions.expect("instructions");
        for name in instructions.split('`').skip(1).step_by(2) {
            assert!(served.iter().any(|tool| tool == name), "no tool {name}");
        }

        let only_impact = vec!["get_impact".to_string()];
        let server = OrganonMcpServer::with_tools(McpService::default(), Some(&only_impact));
        let instructions = server.get_info().instructions.expect("instructions");
        assert!(instructions.contains("`get_impact`"));
        assert!(!instructions.contains("`find_symbol`"), "{instructions}");
    }

    #[test]
    fn only_core_tools_are_marked_always_load() {
        let server = OrganonMcpServer::new(McpService::default());
        for tool in server.tool_router.list_all() {
            let marked = tool
                .meta
                .as_ref()
                .and_then(|meta| meta.0.get(ALWAYS_LOAD_META))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            assert_eq!(
                marked,
                CORE_TOOLS.contains(&tool.name.as_ref()),
                "{}",
                tool.name
            );
        }
    }

    #[test]
    fn resolve_tool_names_expands_presets_dedups_and_rejects_unknown() {
        let names = resolve_tool_names("core, get_history,find_symbol").unwrap();
        assert_eq!(names.len(), CORE_TOOLS.len() + 1);
        assert_eq!(names.last().map(String::as_str), Some("get_history"));

        let all = resolve_tool_names("all").unwrap();
        assert_eq!(all.len(), OrganonMcpServer::tool_router().list_all().len());

        let err = resolve_tool_names("core,grep").unwrap_err().to_string();
        assert!(
            err.contains("\"grep\"") && err.contains("find_symbol"),
            "{err}"
        );
        assert!(resolve_tool_names(" , ").is_err());
    }

    #[tokio::test]
    async fn tool_schemas_include_structured_outputs() {
        let server = OrganonMcpServer::new(McpService::default());
        let tools = server.tool_router.list_all();

        for name in [
            "search_files",
            "query_files",
            "query_route_files",
            "query_history_events",
            "build_context",
            "get_entity",
            "list_by_lifecycle",
            "graph_stats",
            "get_graph",
            "get_file_content",
            "get_history",
            "get_impact",
            "prepare_edit",
            "find_duplicates",
            "search_similar",
            "list_saved_queries",
            "run_saved_query",
        ] {
            let tool = tools.iter().find(|tool| tool.name == name).unwrap();
            assert!(
                tool.output_schema.is_some(),
                "missing output schema for {name}"
            );
        }
    }

    // ── index freshness ──────────────────────────────────────────────────────

    struct FreshFx {
        _dir: tempfile::TempDir,
        root: PathBuf,
        service: McpService,
        graph: Graph,
        _db: NamedTempFile,
    }

    impl FreshFx {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let db = NamedTempFile::new().unwrap();
            let graph = Graph::open(db.path().to_string_lossy().as_ref()).unwrap();
            let mut config = OrgConfig::default();
            config.indexer.db_path = db.path().display().to_string();
            // Declare the root as watched; daemons running on the host are
            // also discovered but never overlap a fresh temp dir.
            config.watch.roots = vec![root.clone()];
            let service =
                McpService::new_with_scope(db.path().to_path_buf(), config, Some(root.clone()));
            Self {
                _dir: dir,
                root,
                service,
                graph,
                _db: db,
            }
        }
        fn write(&self, name: &str, body: &str) -> String {
            let p = self.root.join(name);
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().to_string()
        }
        fn index(&self, path: &str) {
            let e = Entity::from_path_with_options(path, false).unwrap();
            self.graph.upsert(&e).unwrap();
        }
    }

    #[test]
    fn impact_on_fresh_index_has_no_warnings() {
        let fx = FreshFx::new();
        let routing = fx.write("routing.py", "QUEUES = 1");
        let metrics = fx.write("metrics.py", "from routing import QUEUES");
        fx.index(&routing);
        fx.index(&metrics);
        fx.graph
            .upsert_relation(&metrics, &routing, "imports")
            .unwrap();

        let r = fx.service.get_impact(&routing, 5).unwrap();
        assert_eq!(r.index.status, "fresh");
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert!(r.risk_basis.contains("unindexed"));
    }

    #[test]
    fn impact_warns_when_dependents_may_be_unindexed() {
        // The reported case: runner.py imports routing.py but is not indexed.
        let fx = FreshFx::new();
        let routing = fx.write("routing.py", "QUEUES = 1");
        let metrics = fx.write("metrics.py", "from routing import QUEUES");
        let runner = fx.write("runner.py", "from routing import QUEUES");
        fx.index(&routing);
        fx.index(&metrics);
        fx.graph
            .upsert_relation(&metrics, &routing, "imports")
            .unwrap();

        let r = fx.service.get_impact(&routing, 5).unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.index.status, "stale");
        assert_eq!(r.index.new, 1);
        assert_eq!(r.index.examples, vec![runner]);
        assert!(
            r.warnings.iter().any(|w| w.contains("index is stale")),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn impact_warns_when_target_is_not_indexed() {
        let fx = FreshFx::new();
        let routing = fx.write("routing.py", "QUEUES = 1");
        let r = fx.service.get_impact(&routing, 5).unwrap();
        assert!(
            r.warnings.iter().any(|w| w.contains("not indexed")),
            "{:?}",
            r.warnings
        );
    }

    #[test]
    fn get_entity_distinguishes_unindexed_changed_and_missing() {
        let fx = FreshFx::new();
        let unindexed = fx.write("runner.py", "x");
        let changed = fx.write("changed.py", "x");
        let gone = fx.write("gone.py", "x");
        let ok = fx.write("ok.py", "x");
        for p in [&changed, &gone, &ok] {
            fx.index(p);
        }
        std::fs::write(&changed, "longer content").unwrap();
        std::fs::remove_file(&gone).unwrap();

        let status = |p: &str| fx.service.get_entity_response(p).unwrap().file_status;
        assert_eq!(status(&unindexed), "not_indexed");
        assert_eq!(status(&changed), "changed_since_index");
        assert_eq!(status(&gone), "missing_on_disk");
        assert_eq!(status(&ok), "indexed");
        assert_eq!(
            status(&fx.root.join("nope.py").to_string_lossy()),
            "not_found"
        );
        let r = fx.service.get_entity_response(&unindexed).unwrap();
        assert!(r.entity.is_none());
        assert_eq!(r.index.status, "stale");
    }

    #[test]
    fn freshness_is_unknown_without_scope() {
        let (service, _graph, _file) = temp_service();
        assert_eq!(service.index_freshness().status, "unknown");
    }

    #[test]
    fn freshness_is_cached_within_ttl() {
        let fx = FreshFx::new();
        let a = fx.write("a.py", "a");
        fx.index(&a);
        assert_eq!(fx.service.index_freshness().status, "fresh");
        fx.write("b.py", "b");
        assert_eq!(
            fx.service.index_freshness().status,
            "fresh",
            "cached value reused"
        );
        *fx.service.freshness_cache.lock().unwrap() = None;
        assert_eq!(fx.service.index_freshness().status, "stale");
    }
}

#[cfg(test)]
mod freshness_target_tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn scope_equal_to_root() {
        assert_eq!(
            freshness_targets(&p("/w/a"), &[p("/w/a")]),
            vec![(p("/w/a"), p("/w/a"))]
        );
    }

    #[test]
    fn scope_inside_root_uses_root_ignore_rules() {
        assert_eq!(
            freshness_targets(&p("/w/a/src"), &[p("/w/a")]),
            vec![(p("/w/a/src"), p("/w/a"))]
        );
    }

    #[test]
    fn scope_above_roots_checks_only_watched_parts() {
        assert_eq!(
            freshness_targets(&p("/w"), &[p("/w/a"), p("/w/b"), p("/other")]),
            vec![(p("/w/a"), p("/w/a")), (p("/w/b"), p("/w/b"))]
        );
    }

    #[test]
    fn unwatched_scope_has_no_targets() {
        assert!(freshness_targets(&p("/w/c"), &[p("/w/a")]).is_empty());
    }

    #[test]
    fn no_known_roots_falls_back_to_scope() {
        assert_eq!(
            freshness_targets(&p("/w/a"), &[]),
            vec![(p("/w/a"), p("/w/a"))]
        );
    }

    #[test]
    fn nested_roots_are_walked_once() {
        assert_eq!(
            freshness_targets(&p("/w"), &[p("/w/a"), p("/w/a/sub")]),
            vec![(p("/w/a"), p("/w/a"))]
        );
    }
}

#[cfg(test)]
mod excerpt_tests {
    use super::file_excerpt;

    #[test]
    fn file_excerpt_never_returns_sensitive_content() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("prod.env");
        let plain = dir.path().join("main.py");
        std::fs::write(&env_file, "API_KEY=s3cr3t\n").unwrap();
        std::fs::write(&plain, "print(1)\n").unwrap();

        assert_eq!(file_excerpt(env_file.to_str().unwrap(), 100), None);
        assert_eq!(
            file_excerpt(plain.to_str().unwrap(), 5).as_deref(),
            Some("print")
        );
    }
}
