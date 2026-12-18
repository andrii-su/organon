//! `organon source` end to end: config → sync → mirror, with a local git repo.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn organon(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_organon"))
        .args(args)
        .env("ORGANON_HOME", home)
        .env_remove("ORGANON_CONFIG")
        .env_remove("NOTES_TOKEN")
        .output()
        .unwrap()
}

#[test]
fn syncs_a_configured_git_source_into_its_mirror() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "[[sources]]\nname = \"up\"\nkind = \"git\"\nrepo = \"{}\"\n\n\
             [[sources]]\nname = \"notes\"\nkind = \"webdav\"\nurl = \"https://example.invalid/dav/\"\n\
             user = \"me\"\npassword_env = \"NOTES_TOKEN\"\n",
            repo.display()
        ),
    )
    .unwrap();

    let out = organon(&home, &["source", "list"]);
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(
        listing.contains("up") && listing.contains("notes"),
        "{listing}"
    );

    let out = organon(&home, &["source", "sync", "up", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report[0]["report"]["created"], 1);
    let mirror = home.join("sources/up/files");
    assert_eq!(
        fs::read_to_string(mirror.join("src/lib.rs")).unwrap(),
        "pub fn a() {}\n"
    );

    // The WebDAV source fails before any request: its secret is not set.
    let out = organon(&home, &["source", "sync", "notes"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("NOTES_TOKEN is not set"), "{stderr}");

    let out = organon(&home, &["source", "status"]);
    assert!(out.status.success());
    let status = String::from_utf8_lossy(&out.stdout);
    assert!(status.contains("up: last sync"), "{status}");
    assert!(status.contains("1 file(s) mirrored"), "{status}");
    // Its secret check fails before the state is opened: never synced.
    assert!(status.contains("notes: never synced"), "{status}");
    let out = organon(&home, &["source", "status", "up", "--json"]);
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows[0]["last_sync"]["tracked"], 1);
    assert_eq!(rows[0]["last_sync"]["report"]["held_deletes"], 0);
}

#[test]
fn invalid_source_config_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("config.toml"),
        "[[sources]]\nname = \"x\"\nkind = \"ftp\"\n",
    )
    .unwrap();
    let out = organon(tmp.path(), &["source", "list"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("config.toml"));
}
