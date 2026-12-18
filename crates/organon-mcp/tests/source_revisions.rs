//! History and `prepare_edit` name the source revision and author of a
//! file mirrored by a change source. Its own process: it sets
//! `ORGANON_HOME`, where the source keeps its state database.

use std::path::Path;
use std::process::Command;

use organon_core::config::OrgConfig;
use organon_core::entity::Entity;
use organon_core::graph::Graph;
use organon_core::sources::{SourceConfig, SourceKind, SyncEngine, SyncOptions};
use organon_mcp::McpService;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit_as(repo: &Path, author: &str, file: &str, body: &str) -> String {
    std::fs::write(repo.join(file), body).unwrap();
    git(repo, &["add", "-A"]);
    git(
        repo,
        &[
            "-c",
            &format!("user.name={author}"),
            "commit",
            "-q",
            "-m",
            author,
        ],
    );
    git(repo, &["rev-parse", "HEAD"])
}

#[test]
fn history_and_prepare_edit_name_the_source_author() {
    let tmp = tempfile::tempdir().unwrap();
    let tmp_path = std::fs::canonicalize(tmp.path()).unwrap();
    std::env::set_var("ORGANON_HOME", tmp_path.join("home"));
    let repo = tmp_path.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);

    let source = SourceConfig {
        name: "notes".into(),
        kind: SourceKind::Git {
            repo: repo.clone(),
            rev: "HEAD".into(),
            fetch: None,
        },
        mirror: Some(tmp_path.join("mirror")),
        sync_interval_secs: None,
        max_delete_percent: None,
    };
    let mut engine = SyncEngine::open(&source.mirror_dir(), &source.state_db()).unwrap();
    let mut adapter = source.open(&|_| None).unwrap();
    let db = tmp_path.join("graph.db");
    let graph = Graph::open(db.to_str().unwrap()).unwrap();
    let file = source.mirror_dir().join("plan.md");
    let file = file.to_str().unwrap();

    // Each sync is seen by the "watcher": an upsert with the file's hash.
    let ann = commit_as(&repo, "Ann", "plan.md", "draft\n");
    engine
        .sync(adapter.as_mut(), &SyncOptions::default())
        .unwrap();
    graph.upsert(&Entity::from_path(file).unwrap()).unwrap();
    let bob = commit_as(&repo, "Bob", "plan.md", "final\n");
    engine
        .sync(adapter.as_mut(), &SyncOptions::default())
        .unwrap();
    graph.upsert(&Entity::from_path(file).unwrap()).unwrap();

    let mut config = OrgConfig::default();
    config.indexer.db_path = db.display().to_string();
    config.sources = vec![source];
    let svc = McpService::new(db.clone(), config);

    let history = svc.get_history_with_archive(file, 10, false).unwrap();
    let source_info = history
        .source
        .as_ref()
        .expect("a mirrored file names its source");
    assert_eq!(source_info.source, "notes");
    assert_eq!(source_info.revision.as_deref(), Some(bob.as_str()));
    assert_eq!(source_info.author.as_deref(), Some("Bob"));
    let authors: Vec<_> = history
        .entries
        .iter()
        .map(|e| e["source_author"].as_str().unwrap_or("-").to_string())
        .collect();
    assert_eq!(authors, ["Bob", "Ann"], "{:#?}", history.entries);
    assert_eq!(history.entries[1]["source_revision"], ann.as_str());

    let brief = svc.prepare_edit(file, 5).unwrap();
    assert_eq!(
        brief.source.as_ref().and_then(|s| s.author.as_deref()),
        Some("Bob")
    );
    assert!(
        brief
            .warnings
            .iter()
            .any(|w| w.contains("mirrored from source notes")),
        "{:?}",
        brief.warnings
    );

    // A local file next to the mirror is not attributed.
    let local = tmp_path.join("local.md");
    std::fs::write(&local, "mine\n").unwrap();
    graph
        .upsert(&Entity::from_path(local.to_str().unwrap()).unwrap())
        .unwrap();
    let history = svc
        .get_history_with_archive(local.to_str().unwrap(), 10, false)
        .unwrap();
    assert!(history.source.is_none());
}
