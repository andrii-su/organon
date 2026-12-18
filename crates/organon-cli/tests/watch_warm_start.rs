//! A warm `organon watch` start reconciles instead of re-scanning every file,
//! and still picks up files changed, added and deleted while it was down.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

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
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut log = String::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => {
                log.push_str(&line);
                log.push('\n');
                if line.contains("indexer disabled") {
                    break;
                }
            }
            Err(_) => {
                let _ = child.kill();
                panic!("watch did not finish starting within 60 s:\n{log}");
            }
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
    // Unreadable at the first scan: indexed without a hash.
    let locked = root.join("locked.txt");
    fs::write(&locked, "secret-ish\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let can_lock = fs::read(&locked).is_err(); // root reads anything

    let cold = start_watch_once(&root, &home);
    assert!(cold.contains("indexed 4 files"), "{cold}");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();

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
    if can_lock {
        let hash = graph
            .get_by_path(locked.to_str().unwrap())
            .unwrap()
            .and_then(|e| e.content_hash);
        assert!(hash.is_some(), "a file without a hash is read again");
    }
}

#[test]
fn first_start_of_a_new_version_scans_once() {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let root = base.join("root");
    let home = base.join("home");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("a.txt"), "a\n").unwrap();
    start_watch_once(&root, &home);

    // Pretend an older version made the last full scan.
    let graph = Graph::open(home.join("entities.db").to_str().unwrap()).unwrap();
    graph
        .set_scan_mark(root.to_str().unwrap(), "0.0.1")
        .unwrap();
    drop(graph);
    let upgraded = start_watch_once(&root, &home);
    assert!(upgraded.contains("indexed 1 files"), "{upgraded}");
    let again = start_watch_once(&root, &home);
    assert!(again.contains("full scan skipped"), "{again}");
}
