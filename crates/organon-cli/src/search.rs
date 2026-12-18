use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::ValueEnum;
use organon_core::{
    config::OrgConfig,
    fresh::{hit_state, parse_bridge_search, HitState, RefreshStats},
    graph::{entity_matches_filter, FindFilter, Graph},
};
use serde::{Deserialize, Serialize};

use crate::python::python_run_with_env;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Vector,
    Fts,
    Hybrid,
}

/// Explanation block attached to a search hit when `explain=true`.
/// All fields are real signals from the ranking pipeline — no fabricated rationale.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SearchExplanation {
    /// Raw vector similarity (cosine, 0–1) before weight is applied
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
    pub matched_terms: Vec<String>,
    /// True when at least one query term appears in the file path
    pub path_match: bool,
    /// Content snippet stored in the vector index (first ~512 chars of extracted text)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
    /// 2–5 human-readable reason lines summarising why this hit ranked here
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchHit {
    pub path: String,
    pub score: f64,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<SearchExplanation>,
    /// Text-index-only hit whose file changed after indexing; re-read it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed_since_indexed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SearchPage {
    pub items: Vec<SearchHit>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    /// Changed files the bridge's query-time refresh left for later.
    #[serde(default)]
    pub refresh_pending: usize,
    /// Warning when the results may be incomplete or stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_note: Option<String>,
}

// Internal per-path accumulator used during merge phase.
#[derive(Default)]
pub(crate) struct MergeEntry {
    pub combined_score: f64,
    pub from_vector: bool,
    pub from_fts: bool,
    pub vector_raw_score: Option<f64>,
    pub fts_raw_rank: Option<f64>,
    pub fts_normalized_score: Option<f64>,
    pub text_preview: Option<String>,
}

pub fn python_env(config: &OrgConfig) -> Vec<(String, String)> {
    vec![
        (
            "ORGANON_VECTORS_DB".to_string(),
            config.indexer.vectors_path.clone(),
        ),
        (
            "ORGANON_EMBED_MODEL".to_string(),
            config.indexer.embed_model.clone(),
        ),
    ]
}

/// Build the environment for a `python -m ai.bridge` call: the standard python
/// env plus the JSON request in ORGANON_BRIDGE_ARGS. Passing arguments this way
/// keeps user-controlled strings (queries, paths) out of Python source entirely.
pub fn bridge_env(config: &OrgConfig, args: &serde_json::Value) -> Vec<(String, String)> {
    let mut env = python_env(config);
    env.push(("ORGANON_BRIDGE_ARGS".to_string(), args.to_string()));
    env
}

pub fn default_search_mode(config: &OrgConfig) -> SearchMode {
    match config.search.default_mode.as_str() {
        "fts" => SearchMode::Fts,
        "hybrid" => SearchMode::Hybrid,
        _ => SearchMode::Vector,
    }
}

pub struct SearchParams<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub offset: usize,
    pub dir: Option<&'a Path>,
    pub mode: SearchMode,
    pub metadata_filter: &'a FindFilter,
    pub config: &'a OrgConfig,
    pub db_path: &'a Path,
    pub explain: bool,
}

pub fn search_entities(params: SearchParams) -> Result<SearchPage> {
    let path_prefix = params.dir.map(|p| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_string()
    });

    let mut merged: BTreeMap<String, MergeEntry> = BTreeMap::new();
    let mut refresh: Option<RefreshStats> = None;
    let mut bridge_refreshed = false;
    let mut stale = std::collections::HashSet::new();
    let desired = (params.limit + params.offset).max(1);
    let candidate_limit = if metadata_filter_requested(params.metadata_filter) {
        desired.saturating_mul(12)
    } else {
        desired.saturating_mul(4)
    };

    if matches!(params.mode, SearchMode::Vector | SearchMode::Hybrid) {
        let bridge_args = serde_json::json!({
            "op": "search",
            "query": params.query,
            "limit": candidate_limit,
            "db_path": params.config.indexer.vectors_path,
            "path_prefix": path_prefix,
            "graph_db": params.db_path,
        });
        let output = python_run_with_env(
            &["-m", "ai.bridge"],
            &bridge_env(params.config, &bridge_args),
        )?;
        let parsed = parse_bridge_search::<serde_json::Value>(&output)?;
        bridge_refreshed = parsed.refresh.is_some();
        refresh = parsed.refresh;
        let results = parsed.items;
        let weight = if matches!(params.mode, SearchMode::Hybrid) {
            0.7
        } else {
            1.0
        };
        for row in results {
            if let (Some(path), Some(true)) = (row["path"].as_str(), row["stale"].as_bool()) {
                stale.insert(path.to_string());
            }
            if let Some(path) = row["path"].as_str() {
                let raw_score = row["score"].as_f64().unwrap_or(0.0);
                let preview = row["text_preview"].as_str().map(|s| s.to_string());
                merged
                    .entry(path.to_string())
                    .and_modify(|entry| {
                        entry.combined_score += raw_score * weight;
                        entry.from_vector = true;
                        if entry.vector_raw_score.is_none() {
                            entry.vector_raw_score = Some(raw_score);
                        }
                        if entry.text_preview.is_none() {
                            entry.text_preview = preview.clone();
                        }
                    })
                    .or_insert(MergeEntry {
                        combined_score: raw_score * weight,
                        from_vector: true,
                        from_fts: false,
                        vector_raw_score: Some(raw_score),
                        fts_raw_rank: None,
                        fts_normalized_score: None,
                        text_preview: preview,
                    });
            }
        }
    }

    if matches!(params.mode, SearchMode::Fts | SearchMode::Hybrid) {
        let graph = Graph::open(params.db_path.to_string_lossy().as_ref())?;
        let mut results = graph.fts_search(params.query, candidate_limit)?;
        if let Some(prefix) = &path_prefix {
            results.retain(|(path, _)| path.starts_with(prefix));
        }
        let weight = if matches!(params.mode, SearchMode::Hybrid) {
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

    let mut results: Vec<_> = merged.into_iter().collect();
    // Final guard: never return a deleted file; flag text-only hits whose file
    // changed after indexing (the vector side was refreshed by Python).
    let mut changed = std::collections::HashSet::new();
    if !results.is_empty() {
        let graph = Graph::open(params.db_path.to_string_lossy().as_ref())?;
        let mut kept = Vec::with_capacity(results.len());
        for (path, entry) in results {
            match hit_state(&graph, &path)? {
                HitState::Gone => continue,
                // Vector hits were refreshed by the bridge, unless it is an
                // older Python layer that does not refresh at all.
                HitState::ChangedSinceIndexed if !entry.from_vector || !bridge_refreshed => {
                    changed.insert(path.clone());
                }
                _ => {}
            }
            if stale.contains(&path) {
                changed.insert(path.clone());
            }
            kept.push((path, entry));
        }
        results = kept;
    }
    results.sort_by(|a, b| b.1.combined_score.total_cmp(&a.1.combined_score));
    if metadata_filter_requested(params.metadata_filter) {
        let graph = Graph::open(params.db_path.to_string_lossy().as_ref())?;
        results = apply_metadata_filter(results, &graph, params.metadata_filter)?;
    }
    let total = results.len();
    let items = results
        .into_iter()
        .skip(params.offset)
        .take(params.limit)
        .map(|(path, entry)| {
            let source = match (entry.from_vector, entry.from_fts) {
                (true, true) => "hybrid".to_string(),
                (true, false) => "vector".to_string(),
                (false, true) => "fts".to_string(),
                (false, false) => "-".to_string(),
            };
            let explanation = if params.explain {
                Some(build_explanation(params.query, &path, &entry, params.mode))
            } else {
                None
            };
            SearchHit {
                score: entry.combined_score,
                changed_since_indexed: changed.contains(&path),
                path,
                source,
                explanation,
            }
        })
        .collect();

    Ok(SearchPage {
        items,
        total,
        limit: params.limit,
        offset: params.offset,
        has_more: params.offset + params.limit < total,
        refresh_pending: refresh.as_ref().map_or(0, |r| r.pending),
        refresh_note: refresh.as_ref().and_then(RefreshStats::warning),
    })
}

/// Build a `SearchExplanation` from raw pipeline signals.
/// Only real signals are reported — no fabricated semantic rationale.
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

fn metadata_filter_requested(filter: &FindFilter) -> bool {
    filter.state.is_some()
        || filter.extension.is_some()
        || filter.created_after.is_some()
        || filter.modified_after.is_some()
        || filter.larger_than.is_some()
}

fn apply_metadata_filter(
    results: Vec<(String, MergeEntry)>,
    graph: &Graph,
    filter: &FindFilter,
) -> Result<Vec<(String, MergeEntry)>> {
    let mut filtered = Vec::with_capacity(results.len());
    for (path, entry) in results {
        if let Some(entity) = graph.get_by_path(&path)? {
            if entity_matches_filter(&entity, filter) {
                filtered.push((path, entry));
            }
        }
    }
    Ok(filtered)
}

// ── query language parser ─────────────────────────────────────────────────────

/// Result of parsing a mini query expression.
/// Free text is passed to the search engine; field tokens become metadata filters.
///
/// Supported fields:
/// - `state:<value>`           e.g. `state:dormant`
/// - `ext:<value>`             e.g. `ext:rs` or `ext:.rs`
/// - `extension:<value>`       alias for `ext:`
/// - `modified><YYYY-MM-DD>`   e.g. `modified>2026-01-01`
/// - `created><YYYY-MM-DD>`    e.g. `created>2026-01-01`
/// - `size><N>`                e.g. `size>10` (MB)
#[derive(Debug, Default, Clone)]
pub struct ParsedQuery {
    pub free_text: String,
    pub state: Option<String>,
    pub extension: Option<String>,
    pub modified_after: Option<String>,
    pub created_after: Option<String>,
    pub larger_than_mb: Option<u64>,
}

impl ParsedQuery {
    /// True when at least one metadata field was extracted.
    pub fn has_filters(&self) -> bool {
        self.state.is_some()
            || self.extension.is_some()
            || self.modified_after.is_some()
            || self.created_after.is_some()
            || self.larger_than_mb.is_some()
    }
}

/// Parse a mini query expression into free text + metadata filters.
/// Unknown `key:value` tokens are treated as free text.
pub fn parse_query_expr(input: &str) -> ParsedQuery {
    let mut free_words: Vec<&str> = Vec::new();
    let mut state = None;
    let mut extension = None;
    let mut modified_after = None;
    let mut created_after = None;
    let mut larger_than_mb: Option<u64> = None;

    for token in input.split_whitespace() {
        if let Some(val) = token.strip_prefix("state:") {
            state = Some(val.to_string());
        } else if let Some(val) = token
            .strip_prefix("ext:")
            .or_else(|| token.strip_prefix("extension:"))
        {
            extension = Some(val.trim_start_matches('.').to_string());
        } else if let Some(val) = token.strip_prefix("modified>") {
            modified_after = Some(val.to_string());
        } else if let Some(val) = token.strip_prefix("created>") {
            created_after = Some(val.to_string());
        } else if let Some(val) = token.strip_prefix("size>") {
            larger_than_mb = val.parse().ok();
        } else {
            free_words.push(token);
        }
    }

    ParsedQuery {
        free_text: free_words.join(" "),
        state,
        extension,
        modified_after,
        created_after,
        larger_than_mb,
    }
}

/// Find files similar to `like_path` using its existing vector embedding.
/// Returns a `SearchPage` compatible with the text-search path.
pub fn search_by_example(
    like_path: &str,
    limit: usize,
    offset: usize,
    dir: Option<&Path>,
    config: &OrgConfig,
) -> Result<SearchPage> {
    let path_prefix = dir.map(|p| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_string()
    });

    let canonical = std::fs::canonicalize(like_path).unwrap_or_else(|_| PathBuf::from(like_path));
    let path_str = canonical.to_string_lossy().to_string();

    let bridge_args = serde_json::json!({
        "op": "search_by_path",
        "path": path_str,
        "limit": (limit + offset).max(1),
        "db_path": config.indexer.vectors_path,
        "graph_db": config.indexer.db_path,
        "path_prefix": path_prefix,
    });
    let output = python_run_with_env(&["-m", "ai.bridge"], &bridge_env(config, &bridge_args))?;

    let parsed = parse_bridge_search::<serde_json::Value>(&output)?;
    let graph = Graph::open(&config.indexer.db_path)?;
    let mut results = Vec::new();
    for row in parsed.items {
        let Some(path) = row["path"].as_str() else {
            continue;
        };
        let state = hit_state(&graph, path)?;
        if state == HitState::Gone {
            continue;
        }
        results.push(SearchHit {
            path: path.to_string(),
            score: row["score"].as_f64().unwrap_or(0.0),
            source: "vector".to_string(),
            explanation: None,
            changed_since_indexed: row["stale"].as_bool().unwrap_or(false)
                || (state == HitState::ChangedSinceIndexed && parsed.refresh.is_none()),
        });
    }
    let total = results.len();
    let items = results.into_iter().skip(offset).take(limit).collect();

    Ok(SearchPage {
        items,
        total,
        limit,
        offset,
        has_more: offset + limit < total,
        refresh_pending: parsed.refresh.as_ref().map_or(0, |r| r.pending),
        refresh_note: parsed.refresh.as_ref().and_then(RefreshStats::warning),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_entities_drops_deleted_fts_hit() {
        let db = tempfile::NamedTempFile::new().unwrap();
        let graph = Graph::open(db.path().to_str().unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut paths = Vec::new();
        for name in ["live.py", "gone.py"] {
            let path = root.join(name);
            std::fs::write(&path, "zebra crossing\n").unwrap();
            let path = path.to_string_lossy().into_owned();
            graph
                .upsert(&organon_core::entity::Entity::from_path(&path).unwrap())
                .unwrap();
            graph.update_fts(&path, name, "zebra crossing").unwrap();
            paths.push(path);
        }
        std::fs::remove_file(&paths[1]).unwrap();
        let config = OrgConfig::default();

        let page = search_entities(SearchParams {
            query: "zebra",
            limit: 5,
            offset: 0,
            dir: None,
            mode: SearchMode::Fts,
            metadata_filter: &FindFilter::default(),
            config: &config,
            db_path: db.path(),
            explain: false,
        })
        .unwrap();

        let found: Vec<_> = page.items.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(found, [paths[0].as_str()]);
        assert_eq!(page.refresh_pending, 0);
    }

    use organon_core::{
        entity::{Entity, LifecycleState},
        graph::Graph,
    };
    use tempfile::NamedTempFile;

    use super::*;

    fn test_entity(path: &str, extension: &str, modified_at: i64) -> Entity {
        Entity {
            id: path.to_string(),
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap().to_string(),
            extension: Some(extension.to_string()),
            size_bytes: 64,
            created_at: modified_at - 10,
            modified_at,
            accessed_at: modified_at,
            lifecycle: LifecycleState::Active,
            content_hash: Some(format!("hash-{path}")),
            summary: None,
            git_author: None,
        }
    }

    #[test]
    fn apply_metadata_filter_keeps_matching_hits() {
        let file = NamedTempFile::new().unwrap();
        let graph = Graph::open(file.path().to_string_lossy().as_ref()).unwrap();
        graph.upsert(&test_entity("/tmp/a.rs", "rs", 200)).unwrap();
        graph.upsert(&test_entity("/tmp/b.py", "py", 100)).unwrap();

        let filtered = apply_metadata_filter(
            vec![
                (
                    "/tmp/a.rs".to_string(),
                    MergeEntry {
                        combined_score: 0.9,
                        from_vector: true,
                        ..Default::default()
                    },
                ),
                (
                    "/tmp/b.py".to_string(),
                    MergeEntry {
                        combined_score: 0.8,
                        from_vector: true,
                        ..Default::default()
                    },
                ),
            ],
            &graph,
            &FindFilter {
                extension: Some("rs".to_string()),
                modified_after: Some(150),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0, "/tmp/a.rs");
    }

    #[test]
    fn build_explanation_fts_only_hit() {
        let entry = MergeEntry {
            combined_score: 0.71,
            from_vector: false,
            from_fts: true,
            fts_raw_rank: Some(-1.4),
            fts_normalized_score: Some(1.0 / (1.0 + 1.4_f64.max(0.0))),
            ..Default::default()
        };
        let exp = build_explanation("auth token", "/src/auth/token.rs", &entry, SearchMode::Fts);
        assert!(
            !exp.matched_terms.is_empty(),
            "should match 'auth' and 'token' in path"
        );
        assert!(exp.path_match);
        assert!(exp.fts_score.is_some());
        assert!(exp.vector_score.is_none());
        assert!(exp.reasons.iter().any(|r| r.contains("full-text search")));
        assert!(exp.reasons.iter().any(|r| r.contains("path contains")));
    }

    #[test]
    fn build_explanation_vector_only_hit() {
        let entry = MergeEntry {
            combined_score: 0.85,
            from_vector: true,
            from_fts: false,
            vector_raw_score: Some(0.85),
            text_preview: Some("handles JWT token validation".to_string()),
            ..Default::default()
        };
        let exp = build_explanation("jwt auth", "/src/middleware.rs", &entry, SearchMode::Vector);
        assert!(exp.vector_score == Some(0.85));
        assert!(exp.fts_score.is_none());
        assert!(exp.text_preview.is_some());
        assert!(exp
            .reasons
            .iter()
            .any(|r| r.contains("semantic vector search")));
        assert!(exp
            .reasons
            .iter()
            .any(|r| r.contains("semantic similarity")));
    }

    #[test]
    fn build_explanation_hybrid_hit_shows_both_contributions() {
        let raw_vec = 0.82_f64;
        let raw_fts = -0.5_f64;
        let fts_norm = 1.0 / (1.0 + raw_fts.max(0.0));
        let entry = MergeEntry {
            combined_score: raw_vec * 0.7 + fts_norm * 0.3,
            from_vector: true,
            from_fts: true,
            vector_raw_score: Some(raw_vec),
            fts_raw_rank: Some(raw_fts),
            fts_normalized_score: Some(fts_norm),
            text_preview: Some("graph entity search".to_string()),
        };
        let exp = build_explanation("graph search", "/src/graph.rs", &entry, SearchMode::Hybrid);
        assert!(exp.vector_contribution.is_some());
        assert!(exp.fts_contribution.is_some());
        // In hybrid mode weights are 0.7 / 0.3
        assert!((exp.vector_contribution.unwrap() - raw_vec * 0.7).abs() < 1e-9);
        assert!((exp.fts_contribution.unwrap() - fts_norm * 0.3).abs() < 1e-9);
        assert!(exp
            .reasons
            .iter()
            .any(|r| r.contains("both vector and FTS")));
    }

    // ── parse_query_expr ──────────────────────────────────────────────────────

    #[test]
    fn parse_query_plain_text_passthrough() {
        let pq = parse_query_expr("auth token validation");
        assert_eq!(pq.free_text, "auth token validation");
        assert!(!pq.has_filters());
    }

    #[test]
    fn parse_query_state_filter() {
        let pq = parse_query_expr("state:dormant stale notes");
        assert_eq!(pq.state.as_deref(), Some("dormant"));
        assert_eq!(pq.free_text, "stale notes");
    }

    #[test]
    fn parse_query_ext_and_modified() {
        let pq = parse_query_expr("ext:rs modified>2026-01-01 auth");
        assert_eq!(pq.extension.as_deref(), Some("rs"));
        assert_eq!(pq.modified_after.as_deref(), Some("2026-01-01"));
        assert_eq!(pq.free_text, "auth");
    }

    #[test]
    fn parse_query_dot_ext_stripped() {
        let pq = parse_query_expr("ext:.py");
        assert_eq!(pq.extension.as_deref(), Some("py"));
    }

    #[test]
    fn parse_query_size_filter() {
        let pq = parse_query_expr("size>5 big files");
        assert_eq!(pq.larger_than_mb, Some(5));
        assert_eq!(pq.free_text, "big files");
    }

    #[test]
    fn parse_query_extension_alias() {
        let pq = parse_query_expr("extension:toml config");
        assert_eq!(pq.extension.as_deref(), Some("toml"));
        assert_eq!(pq.free_text, "config");
    }

    #[test]
    fn parse_query_unknown_key_is_free_text() {
        let pq = parse_query_expr("foo:bar baz");
        assert_eq!(pq.free_text, "foo:bar baz");
        assert!(!pq.has_filters());
    }

    #[test]
    fn search_hit_explanation_omitted_when_explain_false() {
        // explanation field serializes as absent when None
        let hit = SearchHit {
            path: "/tmp/x.rs".to_string(),
            score: 0.5,
            source: "vector".to_string(),
            explanation: None,
            changed_since_indexed: false,
        };
        let json = serde_json::to_value(&hit).unwrap();
        assert!(
            json.get("explanation").is_none(),
            "explanation should be absent"
        );
    }
}
