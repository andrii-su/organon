//! Test discovery for source files: which tests probably cover a file.
//!
//! Used by the CLI (`related-tests`, `plan`) and the MCP server.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::graph::Graph;

/// A test file and why it is considered related.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TestCandidate {
    pub path: String,
    pub reasons: Vec<String>,
}

/// Score and rank test files against a set of source files.
///
/// Signals (highest weight first):
/// - import graph edge from test to source
/// - file name stem matches source stem
/// - same package/directory area
pub fn discover_related_tests(
    graph: &Graph,
    inputs: &[String],
    limit: usize,
) -> Result<Vec<TestCandidate>> {
    let entities = graph.all()?;
    let relations = graph.all_relations()?;
    let mut scores: BTreeMap<String, (i32, BTreeSet<String>)> = BTreeMap::new();

    for entity in &entities {
        if is_likely_test_path(&entity.path) {
            scores
                .entry(entity.path.clone())
                .or_insert_with(|| (1, BTreeSet::from(["test file".to_string()])));
        }
    }

    for input in inputs {
        let stem = Path::new(input)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        for entity in &entities {
            if !is_likely_test_path(&entity.path) || entity.path == *input {
                continue;
            }
            if !stem.is_empty() && path_contains_stem(&entity.path, &stem) {
                add_test_score(&mut scores, &entity.path, 10, "name match");
            }
            if same_package_area(input, &entity.path) {
                add_test_score(&mut scores, &entity.path, 4, "same area");
            }
        }
    }

    for (from, to, kind) in relations {
        for input in inputs {
            if to == *input && is_likely_test_path(&from) {
                add_test_score(&mut scores, &from, 15, &format!("{kind} planned file"));
            }
            if from == *input && is_likely_test_path(&to) {
                add_test_score(&mut scores, &to, 8, &format!("linked by {kind}"));
            }
        }
    }

    let mut ranked = scores
        .into_iter()
        .map(|(path, (score, reasons))| {
            (
                score,
                TestCandidate {
                    path,
                    reasons: reasons.into_iter().collect(),
                },
            )
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.path.cmp(&b.1.path)));
    Ok(ranked
        .into_iter()
        .take(limit.max(1))
        .map(|(_, candidate)| candidate)
        .collect())
}

fn add_test_score(
    scores: &mut BTreeMap<String, (i32, BTreeSet<String>)>,
    path: &str,
    score: i32,
    reason: &str,
) {
    let entry = scores
        .entry(path.to_string())
        .or_insert_with(|| (0, BTreeSet::new()));
    entry.0 += score;
    entry.1.insert(reason.to_string());
}

pub fn is_likely_test_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_lowercase();
    let name = Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    normalized.contains("/tests/")
        || normalized.contains("/test/")
        || name.starts_with("test_")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || name.ends_with(".test.ts")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.ts")
        || name.ends_with(".spec.tsx")
        || name.ends_with(".test.js")
        || name.ends_with(".spec.js")
}

fn path_contains_stem(path: &str, stem: &str) -> bool {
    let path = path.to_lowercase();
    let stem = stem.to_lowercase();
    path.contains(&format!("{stem}_test"))
        || path.contains(&format!("{stem}_tests"))
        || path.contains(&format!("test_{stem}"))
        || path.contains(&format!("{stem}.test"))
        || path.contains(&format!("{stem}.spec"))
}

/// True when `test` lives under the source file's directory or its parent
/// (`src/x.rs` and `tests/x_test.rs` of one crate or package).
///
/// Comparing leading path components instead matched every pair of files
/// under a shared absolute prefix such as `/home/me/code/repo`.
fn same_package_area(source: &str, test: &str) -> bool {
    let test = Path::new(test);
    Path::new(source)
        .ancestors()
        .skip(1) // the file itself
        .take(2)
        .filter(|dir| dir.components().count() > 1) // never the filesystem root
        .any(|dir| test.starts_with(dir))
}

#[cfg(test)]
mod tests {
    use crate::entity::Entity;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn test_path_heuristics_match_common_conventions() {
        assert!(is_likely_test_path("/repo/tests/test_indexer.py"));
        assert!(is_likely_test_path("/repo/src/foo_test.rs"));
        assert!(is_likely_test_path("/repo/web/foo.spec.ts"));
        assert!(!is_likely_test_path("/repo/src/foo.rs"));
        assert!(path_contains_stem("/repo/tests/foo_test.rs", "foo"));
        assert!(path_contains_stem("/repo/tests/test_foo.py", "foo"));
    }

    #[test]
    fn same_area_means_the_same_package_not_a_shared_prefix() {
        let src = "/home/me/code/repo/crates/core/src/graph.rs";
        assert!(same_package_area(
            src,
            "/home/me/code/repo/crates/core/tests/graph_tests.rs"
        ));
        assert!(same_package_area(
            src,
            "/home/me/code/repo/crates/core/src/graph_test.rs"
        ));
        assert!(!same_package_area(
            src,
            "/home/me/code/repo/crates/cli/tests/cli.rs"
        ));
        assert!(!same_package_area(
            src,
            "/home/me/code/repo/tests/test_indexer.py"
        ));
        assert!(!same_package_area("/a.rs", "/tests/a_test.rs"));
    }

    #[test]
    fn discover_related_tests_uses_names_and_relations() {
        let db_file = NamedTempFile::new().unwrap();
        let graph = Graph::open(db_file.path().to_str().unwrap()).unwrap();
        let source = Entity {
            id: "src".to_string(),
            path: "/repo/src/auth.rs".to_string(),
            name: "auth.rs".to_string(),
            extension: Some("rs".to_string()),
            size_bytes: 1,
            created_at: 1,
            modified_at: 1,
            accessed_at: 1,
            lifecycle: crate::entity::LifecycleState::Active,
            content_hash: Some("src".to_string()),
            summary: None,
            git_author: None,
        };
        let test = Entity {
            id: "test".to_string(),
            path: "/repo/tests/auth_test.rs".to_string(),
            name: "auth_test.rs".to_string(),
            extension: Some("rs".to_string()),
            size_bytes: 1,
            created_at: 1,
            modified_at: 1,
            accessed_at: 1,
            lifecycle: crate::entity::LifecycleState::Active,
            content_hash: Some("test".to_string()),
            summary: None,
            git_author: None,
        };
        graph.upsert(&source).unwrap();
        graph.upsert(&test).unwrap();
        graph
            .upsert_relation("/repo/tests/auth_test.rs", "/repo/src/auth.rs", "imports")
            .unwrap();

        let tests = discover_related_tests(&graph, &["/repo/src/auth.rs".to_string()], 10).unwrap();
        assert_eq!(tests[0].path, "/repo/tests/auth_test.rs");
        assert!(tests[0].reasons.iter().any(|r| r == "name match"));
        assert!(tests[0].reasons.iter().any(|r| r == "imports planned file"));
    }
}
