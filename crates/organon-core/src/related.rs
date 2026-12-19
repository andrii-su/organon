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

/// Extensions of source files that can be tests.
const CODE_EXTENSIONS: &[&str] = &[
    "py", "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "go", "java", "kt", "rb", "php", "cs",
    "swift", "c", "cc", "cpp",
];

/// Whether `path` looks like a test file: a source file (see
/// [`CODE_EXTENSIONS`]) with a test name (`test_x.py`, `x_test.go`,
/// `x.spec.ts`, `XTest.java`, `x_spec.rb`, Rust `tests.rs`), or a Rust file
/// under `tests/` (Cargo integration tests have no naming rule). Fixtures,
/// `conftest.py` and helpers in a `tests/` directory are not tests.
pub fn is_likely_test_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let file = Path::new(&normalized);
    let (Some(stem), Some(ext)) = (
        file.file_stem().and_then(|s| s.to_str()),
        file.extension().and_then(|s| s.to_str()),
    ) else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    if !CODE_EXTENSIONS.contains(&ext.as_str()) {
        return false;
    }
    let lower = stem.to_ascii_lowercase();
    let in_tests_dir = normalized
        .to_ascii_lowercase()
        .split('/')
        .rev()
        .skip(1)
        .any(|dir| dir == "tests");
    lower.starts_with("test_")
        || lower.ends_with("_test")
        || lower.ends_with("_tests")
        || lower.ends_with(".test")
        || lower.ends_with(".spec")
        || (ext == "rb" && lower.ends_with("_spec"))
        || (matches!(ext.as_str(), "java" | "kt" | "cs" | "swift")
            && (stem.ends_with("Test") || stem.ends_with("Tests")))
        || (ext == "rs" && (lower == "tests" || in_tests_dir))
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
        for test in [
            "/repo/tests/test_indexer.py",
            "/repo/pkg/indexer_test.py",
            "/repo/src/foo_test.rs",
            "/repo/src/sources/webdav/tests.rs",
            "/repo/crates/cli/tests/source_cli.rs",
            "/repo/web/foo.spec.ts",
            "/repo/web/foo.test.jsx",
            "/repo/svc/handler_test.go",
            "/repo/src/test/java/a/ParserTest.java",
            "/repo/spec/user_spec.rb",
            "C:\\repo\\tests\\test_a.py",
        ] {
            assert!(is_likely_test_path(test), "{test}");
        }
        for not_test in [
            "/repo/src/foo.rs",
            "/repo/tests/conftest.py",
            "/repo/tests/helpers.py",
            "/repo/tests/fixtures/schema.sql",
            "/repo/tests/fixtures/config.yml",
            "/repo/tests/data/test_cases.json",
            "/repo/test/README.md",
            "/repo/src/contest.py",
            "/repo/src/Latest.java",
            "/repo/tests",
        ] {
            assert!(!is_likely_test_path(not_test), "{not_test}");
        }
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
