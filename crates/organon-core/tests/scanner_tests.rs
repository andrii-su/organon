use std::fs;
use std::sync::{Arc, Mutex};

use organon_core::{graph::Graph, ignore::IgnoreSet, scanner};
use tempfile::{NamedTempFile, TempDir};

fn temp_graph() -> (Arc<Mutex<Graph>>, NamedTempFile) {
    let f = NamedTempFile::new().unwrap();
    let g = Graph::open(f.path().to_str().unwrap()).unwrap();
    (Arc::new(Mutex::new(g)), f)
}

// ── is_ignored ────────────────────────────────────────────────────────────────

#[test]
fn ignores_git_dir() {
    assert!(scanner::is_ignored(std::path::Path::new(
        "/repo/.git/config"
    )));
}

#[test]
fn ignores_node_modules() {
    assert!(scanner::is_ignored(std::path::Path::new(
        "/project/node_modules/lodash/index.js"
    )));
}

#[test]
fn ignores_target_dir() {
    assert!(scanner::is_ignored(std::path::Path::new(
        "/project/target/debug/binary"
    )));
}

#[test]
fn ignores_venv() {
    assert!(scanner::is_ignored(std::path::Path::new(
        "/project/.venv/lib/python3.12/site.py"
    )));
}

#[test]
fn does_not_ignore_src() {
    assert!(!scanner::is_ignored(std::path::Path::new(
        "/project/src/main.rs"
    )));
}

#[test]
fn does_not_ignore_ai_dir() {
    assert!(!scanner::is_ignored(std::path::Path::new(
        "/project/ai/embeddings/store.py"
    )));
}

// ── scan ──────────────────────────────────────────────────────────────────────

#[test]
fn scan_indexes_files() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("a.txt"), "hello").unwrap();
    fs::write(dir.path().join("b.rs"), "fn main() {}").unwrap();

    let (graph, _f) = temp_graph();
    let ignore_set = IgnoreSet::load(dir.path(), &[]);
    let stats = scanner::scan(
        dir.path().to_str().unwrap(),
        Arc::clone(&graph),
        &ignore_set,
        false,
    )
    .unwrap();

    assert_eq!(stats.indexed, 2);
    assert_eq!(stats.errors, 0);

    let all = graph.lock().unwrap().all().unwrap();
    assert_eq!(all.len(), 2);
}

#[test]
fn scan_skips_ignored_dirs() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("src.rs"), "fn main() {}").unwrap();

    let git_dir = dir.path().join(".git");
    fs::create_dir(&git_dir).unwrap();
    fs::write(git_dir.join("config"), "[core]").unwrap();

    let (graph, _f) = temp_graph();
    let ignore_set = IgnoreSet::load(dir.path(), &[]);
    let stats = scanner::scan(
        dir.path().to_str().unwrap(),
        Arc::clone(&graph),
        &ignore_set,
        false,
    )
    .unwrap();

    // only src.rs, not .git/config
    assert_eq!(stats.indexed, 1);
}

#[test]
fn scan_second_run_upserts_not_duplicates() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("x.txt"), "content").unwrap();

    let (graph, _f) = temp_graph();
    let ignore_set = IgnoreSet::load(dir.path(), &[]);
    scanner::scan(
        dir.path().to_str().unwrap(),
        Arc::clone(&graph),
        &ignore_set,
        false,
    )
    .unwrap();
    scanner::scan(
        dir.path().to_str().unwrap(),
        Arc::clone(&graph),
        &ignore_set,
        false,
    )
    .unwrap();

    let all = graph.lock().unwrap().all().unwrap();
    assert_eq!(all.len(), 1);
}

#[test]
fn scan_writes_many_files_in_batches_with_snapshots() {
    // More files than one write batch, so several transactions commit.
    let dir = TempDir::new().unwrap();
    for i in 0..600 {
        fs::write(dir.path().join(format!("f{i}.txt")), format!("line {i}\n")).unwrap();
    }
    let (graph, _f) = temp_graph();
    let ignore_set = IgnoreSet::load(dir.path(), &[]);
    let stats = scanner::scan(
        dir.path().to_str().unwrap(),
        Arc::clone(&graph),
        &ignore_set,
        false,
    )
    .unwrap();
    assert_eq!((stats.indexed, stats.errors), (600, 0));
    assert_eq!(graph.lock().unwrap().all().unwrap().len(), 600);

    // The snapshot read during the scan is the "before" text of the first edit.
    let path = fs::canonicalize(dir.path().join("f7.txt")).unwrap();
    let path = path.to_str().unwrap();
    fs::write(path, "edited\n").unwrap();
    let g = graph.lock().unwrap();
    g.upsert(&organon_core::entity::Entity::from_path(path).unwrap())
        .unwrap();
    let history = g.get_history(path, 10).unwrap();
    let modified = history.iter().find(|e| e.event == "modified").unwrap();
    assert_eq!(modified.text_change.as_ref().unwrap().before, "line 7\n");
}
