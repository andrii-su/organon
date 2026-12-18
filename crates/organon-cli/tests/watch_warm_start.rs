//! A warm `organon watch` start reconciles instead of re-scanning every file,
//! and still picks up files changed, added and deleted while it was down.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

use organon_core::graph::Graph;

/// Run the watcher until its startup is done; return its stderr up to then.
fn start_watch_once(root: &Path, home: &Path) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_organon"))
        .args(["watch", root.to_str().unwrap(), "--no-index"])
        .env("ORGANON_HOME", home)
        .env_remove("ORGANON_DB")
        .env_remove("ORGANON_CONFIG")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = String::new();
    for line in BufReader::new(child.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        log.push_str(&line);
        log.push('\n');
        if line.contains("indexer disabled") {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    log
}

#[test]
fn warm_start_skips_the_full_scan_but_catches_offline_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let root = base.join("root");
    let home = base.join("home");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("kept.txt"), "same\n").unwrap();
    fs::write(root.join("edited.txt"), "old\n").unwrap();
    fs::write(root.join("deleted.txt"), "bye\n").unwrap();

    let cold = start_watch_once(&root, &home);
    assert!(cold.contains("indexed 3 files"), "{cold}");

    // Offline changes: a size change, a new file and a deletion.
    fs::write(root.join("edited.txt"), "new and longer\n").unwrap();
    fs::write(root.join("added.txt"), "hi\n").unwrap();
    fs::remove_file(root.join("deleted.txt")).unwrap();

    let warm = start_watch_once(&root, &home);
    assert!(warm.contains("full scan skipped"), "{warm}");
    assert!(!warm.contains("indexed "), "{warm}");

    let graph = Graph::open(home.join("entities.db").to_str().unwrap()).unwrap();
    let size = |name: &str| {
        graph
            .get_by_path(root.join(name).to_str().unwrap())
            .unwrap()
            .map(|e| e.size_bytes)
    };
    assert_eq!(size("edited.txt"), Some(15));
    assert_eq!(size("added.txt"), Some(3));
    assert_eq!(size("deleted.txt"), None);
    assert_eq!(size("kept.txt"), Some(5));
}
