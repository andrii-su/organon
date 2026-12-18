//! Git as a change source: mirror a branch or remote ref without checking it
//! out, and pull only what changed since the last synced commit.
//!
//! Cursor: the last synced commit id. Version: the blob id. Key: the path;
//! renames found by `git diff -M` are reported as [`Change::Rename`].
//! Each changed file carries the newest commit that touched it (id, author,
//! time) within the synced range.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::anyhow;

use super::{Change, ChangePage, ChangeSource, RemoteObject, SourceError};

/// Commits read to attribute changed files, in a delta or a full listing; a
/// file last changed further back gets no author.
const MAX_ATTRIBUTION_COMMITS: usize = 5_000;

/// The newest commit touching a path: id, author name, commit time.
type LastCommit = (String, String, i64);

/// Mirrors `rev` of the repository at `repo`.
pub struct GitSource {
    name: String,
    repo: PathBuf,
    rev: String,
    /// Remote to `git fetch` before each sync (`None` reads local refs only).
    fetch_remote: Option<String>,
}

impl GitSource {
    pub fn new(name: &str, repo: &Path, rev: &str, fetch_remote: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            repo: repo.to_path_buf(),
            rev: rev.to_string(),
            fetch_remote: fetch_remote.map(str::to_string),
        }
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, SourceError> {
        let out = Command::new("git")
            // Never block on a prompt: a sync runs unattended, so missing
            // credentials must fail fast and surface as an auth error.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .map_err(|e| SourceError::Other(anyhow!("running git: {e}")))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let lower = stderr.to_lowercase();
        if lower.contains("authentication failed")
            || lower.contains("permission denied")
            || lower.contains("could not read username")
            || lower.contains("could not read password")
            || lower.contains("terminal prompts disabled")
            || lower.contains("host key verification failed")
        {
            return Err(SourceError::Auth(stderr));
        }
        Err(SourceError::Other(anyhow!(
            "git {}: {stderr}",
            args.join(" ")
        )))
    }

    fn head(&self) -> Result<String, SourceError> {
        let spec = format!("{}^{{commit}}", self.rev);
        let out = self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    fn snapshot(&self, head: &str) -> Result<Vec<Change>, SourceError> {
        let out = self.git(&[
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            "--end-of-options",
            head,
        ])?;
        let mut changes = Vec::new();
        for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8_lossy(entry);
            let Some((meta, path)) = entry.split_once('\t') else {
                continue;
            };
            let mut parts = meta.split(' ');
            let (Some(mode), Some(_kind), Some(blob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if is_regular_file(mode) {
                changes.push(Change::Upsert(object(path, blob)));
            }
        }
        Ok(changes)
    }

    fn is_ancestor(&self, from: &str, to: &str) -> bool {
        self.git(&["merge-base", "--is-ancestor", "--end-of-options", from, to])
            .is_ok()
    }

    /// The newest commit in `range` for each path it touched.
    fn last_commits(&self, range: &str) -> Result<HashMap<String, LastCommit>, SourceError> {
        let max = format!("--max-count={MAX_ATTRIBUTION_COMMITS}");
        // `--cc`: a merge lists only files it changed relative to every
        // parent (conflict resolutions); merged-in changes stay with the
        // commits that made them. `%ct` (commit time) follows the walk order.
        let out = self.git(&[
            "log",
            "-z",
            "--cc",
            "--name-only",
            "--format=%x1e%H%x1f%an%x1f%ct",
            &max,
            "--end-of-options",
            range,
        ])?;
        Ok(parse_name_only_log(&out))
    }

    /// Fill in revision, author and time of each upserted or renamed object.
    fn attribute(&self, changes: &mut [Change], range: &str) -> Result<(), SourceError> {
        if changes
            .iter()
            .all(|c| matches!(c, Change::Delete { .. } | Change::DeleteTree { .. }))
        {
            return Ok(());
        }
        let commits = self.last_commits(range)?;
        for change in changes {
            let object = match change {
                Change::Upsert(object) | Change::Rename { object, .. } => object,
                Change::Delete { .. } | Change::DeleteTree { .. } => continue,
            };
            if let Some((id, author, at)) = commits.get(&object.path) {
                object.revision = Some(id.clone());
                object.author = Some(author.clone());
                object.modified_at = Some(*at);
            }
        }
        Ok(())
    }

    fn delta(&self, from: &str, to: &str) -> Result<Vec<Change>, SourceError> {
        let out = self.git(&[
            "diff",
            "--raw",
            "-z",
            "-M",
            "--no-abbrev",
            "--end-of-options",
            from,
            to,
        ])?;
        Ok(parse_raw_diff(&out))
    }
}

impl ChangeSource for GitSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn changes(&mut self, cursor: Option<&str>) -> Result<ChangePage, SourceError> {
        if let Some(remote) = &self.fetch_remote {
            // `--` keeps a remote named like an option (`--upload-pack=…`)
            // from being parsed as one.
            self.git(&["fetch", "--quiet", "--", remote])?;
        }
        let head = self.head()?;
        let (changes, snapshot) = match cursor {
            None => {
                let mut changes = self.snapshot(&head)?;
                self.attribute(&mut changes, &head)?;
                (changes, true)
            }
            Some(from) if from == head => (Vec::new(), false),
            Some(from) => {
                // History rewritten (force push, gc): the old commit is gone.
                let spec = format!("{from}^{{commit}}");
                if self.git(&["cat-file", "-e", &spec]).is_err() {
                    return Err(SourceError::CursorExpired);
                }
                let mut changes = self.delta(from, &head)?;
                // After a force push to an older or unrelated commit,
                // `from..head` misses the commits behind the files.
                let range = if self.is_ancestor(from, &head) {
                    format!("{from}..{head}")
                } else {
                    head.clone()
                };
                self.attribute(&mut changes, &range)?;
                (changes, false)
            }
        };
        Ok(ChangePage {
            changes,
            cursor: head,
            has_more: false,
            snapshot,
        })
    }

    fn fetch(&mut self, object: &RemoteObject) -> Result<Vec<u8>, SourceError> {
        self.git(&["cat-file", "blob", &object.version])
    }
}

/// Regular files only: symlinks (120000) and submodules (160000) have no
/// file content to mirror.
fn is_regular_file(mode: &str) -> bool {
    mode == "100644" || mode == "100755"
}

fn object(path: &str, blob: &str) -> RemoteObject {
    RemoteObject {
        key: path.to_string(),
        path: path.to_string(),
        version: blob.to_string(),
        size: None,
        modified_at: None,
        revision: None,
        author: None,
    }
}

/// Parse `git log -z --name-only --format=%x1e%H%x1f%an%x1f%ct`: per
/// commit, `\x1e<id>\x1f<author>\x1f<time>\0\n<path>\0<path>\0`, newest
/// first. The first commit seen for a path is its newest.
fn parse_name_only_log(out: &[u8]) -> HashMap<String, LastCommit> {
    let mut last = HashMap::new();
    for record in out.split(|b| *b == 0x1e).filter(|r| !r.is_empty()) {
        let mut fields = record.split(|b| *b == 0);
        let Some(header) = fields.next() else {
            continue;
        };
        let header = String::from_utf8_lossy(header);
        let mut parts = header.splitn(3, '\x1f');
        let (Some(id), Some(author), Some(at)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(at) = at.trim().parse::<i64>() else {
            continue;
        };
        for (i, path) in fields.enumerate() {
            // The first path follows the header's separator newline.
            let path = match path {
                [b'\n', rest @ ..] if i == 0 => rest,
                _ => path,
            };
            let path = String::from_utf8_lossy(path);
            if !path.is_empty() {
                last.entry(path.to_string())
                    .or_insert_with(|| (id.to_string(), author.to_string(), at));
            }
        }
    }
    last
}

/// Parse `git diff --raw -z`: `:<old mode> <new mode> <old sha> <new sha>
/// <status>\0<path>\0` and, for renames and copies, a second path.
///
/// Deletes come first, then renames, then writes, so a path freed in this
/// delta (a directory replaced by a file, `a` renamed away and a new `a`
/// added) is free before anything is written to it. Sorting here also makes
/// the result independent of a user's `diff.orderFile`.
fn parse_raw_diff(out: &[u8]) -> Vec<Change> {
    let fields: Vec<String> = out
        .split(|b| *b == 0)
        .map(|f| String::from_utf8_lossy(f).to_string())
        .collect();
    let mut changes = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let meta = &fields[i];
        if !meta.starts_with(':') {
            i += 1;
            continue;
        }
        let parts: Vec<&str> = meta[1..].split(' ').collect();
        let (Some(new_mode), Some(new_sha), Some(status)) =
            (parts.get(1), parts.get(3), parts.get(4))
        else {
            i += 1;
            continue;
        };
        let two_paths = status.starts_with('R') || status.starts_with('C');
        let Some(path) = fields.get(i + 1).cloned() else {
            break;
        };
        let new_path = if two_paths {
            fields.get(i + 2).cloned()
        } else {
            None
        };
        i += if two_paths { 3 } else { 2 };
        let regular = is_regular_file(new_mode);
        match status.chars().next() {
            Some('D') => changes.push(Change::Delete { key: path }),
            Some('R') => {
                let Some(new_path) = new_path else { continue };
                if regular {
                    changes.push(Change::Rename {
                        from_key: path,
                        object: object(&new_path, new_sha),
                    });
                } else {
                    changes.push(Change::Delete { key: path });
                }
            }
            Some('C') => {
                if let (Some(new_path), true) = (new_path, regular) {
                    changes.push(Change::Upsert(object(&new_path, new_sha)));
                }
            }
            // A, M, T: the path now holds this blob, or is no longer a file.
            Some(_) if regular => changes.push(Change::Upsert(object(&path, new_sha))),
            Some(_) => changes.push(Change::Delete { key: path }),
            None => {}
        }
    }
    changes.sort_by_key(|c| match c {
        Change::Delete { .. } | Change::DeleteTree { .. } => 0,
        Change::Rename { .. } => 1,
        Change::Upsert(_) => 2,
    });
    changes
}

#[cfg(test)]
mod tests {
    use super::super::{SyncEngine, SyncOptions};
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn commit_all(dir: &Path, msg: &str) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", msg]);
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn read(dir: &Path, rel: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(rel)).ok()
    }

    #[test]
    fn parses_raw_diff_statuses() {
        let raw = b":100644 100644 aaa bbb M\0src/a.rs\0\
:000000 100644 000 ccc A\0new.md\0\
:100644 000000 ddd 000 D\0gone.txt\0\
:100644 100644 eee eee R100\0old/x.rs\0new/x.rs\0\
:100644 120000 fff ggg T\0link\0";
        let changes = parse_raw_diff(raw);
        assert_eq!(
            changes,
            vec![
                Change::Delete {
                    key: "gone.txt".into()
                },
                Change::Delete { key: "link".into() },
                Change::Rename {
                    from_key: "old/x.rs".into(),
                    object: object("new/x.rs", "eee")
                },
                Change::Upsert(object("src/a.rs", "bbb")),
                Change::Upsert(object("new.md", "ccc")),
            ]
        );
    }

    #[test]
    fn parses_name_only_log_newest_commit_first() {
        let log = b"\x1ec2\x1fBob\x1f200\0\na\0d e\0\x1ec1\x1fAnn B\x1f100\0\na\0b\0";
        let last = parse_name_only_log(log);
        assert_eq!(last["a"], ("c2".into(), "Bob".into(), 200));
        assert_eq!(last["d e"], ("c2".into(), "Bob".into(), 200));
        assert_eq!(last["b"], ("c1".into(), "Ann B".into(), 100));
        assert_eq!(last.len(), 3);
    }

    #[test]
    fn synced_versions_carry_their_commit_and_author() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let commit_as = |author: &str, msg: &str| {
            git(&repo, &["add", "-A"]);
            git(
                &repo,
                &[
                    "-c",
                    &format!("user.name={author}"),
                    "commit",
                    "-q",
                    "-m",
                    msg,
                ],
            );
            let out = Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        write(&repo, "a.txt", "1\n");
        write(&repo, "b.txt", "x\n");
        let first = commit_as("Ann", "one");

        let mirror = tmp.path().join("mirror");
        let state_db = tmp.path().join("state.db");
        let mut engine = SyncEngine::open(&mirror, &state_db).unwrap();
        let mut source = GitSource::new("repo", &repo, "HEAD", None);
        engine.sync(&mut source, &SyncOptions::default()).unwrap();
        write(&repo, "a.txt", "2\n");
        let second = commit_as("Bob", "two");
        engine.sync(&mut source, &SyncOptions::default()).unwrap();

        let file = |rel: &str| {
            crate::sources::revisions::mirrored_file_at(
                "repo",
                "git",
                &mirror,
                &state_db,
                &mirror.join(rel),
            )
            .unwrap()
            .unwrap()
        };
        let a = file("a.txt");
        let who: Vec<_> = a
            .revisions
            .iter()
            .map(|r| (r.revision.clone().unwrap(), r.author.clone().unwrap()))
            .collect();
        assert_eq!(
            who,
            [
                (second, "Bob".to_string()),
                (first.clone(), "Ann".to_string())
            ]
        );
        assert!(a.revisions[0].modified_at.is_some());
        let b = file("b.txt");
        assert_eq!(b.revisions.len(), 1);
        assert_eq!(b.revisions[0].revision.as_deref(), Some(first.as_str()));
        // A local file in the mirror is no source file.
        std::fs::write(mirror.join("local.txt"), "mine").unwrap();
        assert!(crate::sources::revisions::mirrored_file_at(
            "repo",
            "git",
            &mirror,
            &state_db,
            &mirror.join("local.txt"),
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn merges_are_credited_only_for_conflict_resolutions_and_force_pushes_reattribute() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let commit_as = |author: &str, msg: &str| {
            git(&repo, &["add", "-A"]);
            git(
                &repo,
                &[
                    "-c",
                    &format!("user.name={author}"),
                    "commit",
                    "-q",
                    "-m",
                    msg,
                ],
            );
        };
        write(&repo, "a.txt", "base\n");
        write(&repo, "b.txt", "base\n");
        commit_as("Ann", "base");
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        write(&repo, "a.txt", "feat\n");
        write(&repo, "b.txt", "feat\n");
        commit_as("Fay", "feat");
        git(&repo, &["checkout", "-q", "main"]);
        write(&repo, "a.txt", "main\n");
        commit_as("Cy", "main");
        // Conflicting merge in a.txt, resolved by Mo; b.txt merges cleanly.
        let _ = Command::new("git")
            .args(["-c", "user.name=Mo", "-c", "user.email=m@example.com"])
            .args(["merge", "-q", "feat"])
            .current_dir(&repo)
            .output();
        write(&repo, "a.txt", "resolved\n");
        commit_as("Mo", "merge");

        let mut source = GitSource::new("repo", &repo, "main", None);
        let page = source.changes(None).unwrap();
        let author = |page: &ChangePage, path: &str| {
            page.changes.iter().find_map(|c| match c {
                Change::Upsert(o) if o.path == path => o.author.clone(),
                _ => None,
            })
        };
        assert_eq!(author(&page, "a.txt").as_deref(), Some("Mo"));
        assert_eq!(author(&page, "b.txt").as_deref(), Some("Fay"));

        // Force push to an unrelated history: the delta is attributed from
        // the new head's own log, not from an empty `old..new` range.
        let cursor = page.cursor;
        git(&repo, &["checkout", "-q", "--orphan", "rewritten"]);
        write(&repo, "a.txt", "rewritten\n");
        commit_as("Rae", "rewrite");
        git(&repo, &["branch", "-q", "-f", "main", "rewritten"]);
        let page = source.changes(Some(&cursor)).unwrap();
        assert_eq!(author(&page, "a.txt").as_deref(), Some("Rae"));
    }

    #[test]
    fn mirrors_a_fetched_remote_branch_incrementally() {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream");
        let clone = tmp.path().join("clone");
        std::fs::create_dir_all(&upstream).unwrap();
        git(&upstream, &["init", "-q"]);
        write(&upstream, "README.md", "hello\n");
        write(&upstream, "src/lib.rs", "pub fn a() {}\n");
        write(
            &upstream,
            "notes/old.md",
            "a long enough note to be detected as a rename\n",
        );
        commit_all(&upstream, "init");
        git(
            tmp.path(),
            &["clone", "-q", upstream.to_str().unwrap(), "clone"],
        );

        let mirror = tmp.path().join("mirror");
        let mut engine = SyncEngine::open(&mirror, &tmp.path().join("state.db")).unwrap();
        let mut source = GitSource::new("upstream", &clone, "origin/main", Some("origin"));
        let opts = SyncOptions::default();

        let r = engine.sync(&mut source, &opts).unwrap();
        assert_eq!(r.created, 3);
        assert_eq!(
            read(&mirror, "src/lib.rs").as_deref(),
            Some("pub fn a() {}\n")
        );

        // Upstream moves on; the clone only learns about it through fetch.
        write(&upstream, "src/lib.rs", "pub fn b() {}\n");
        std::fs::create_dir_all(upstream.join("docs")).unwrap();
        std::fs::rename(upstream.join("notes/old.md"), upstream.join("docs/new.md")).unwrap();
        std::fs::remove_file(upstream.join("README.md")).unwrap();
        commit_all(&upstream, "change");

        let r = engine.sync(&mut source, &opts).unwrap();
        assert_eq!((r.updated, r.renamed, r.deleted), (1, 1, 1), "{r:?}");
        assert_eq!(
            read(&mirror, "src/lib.rs").as_deref(),
            Some("pub fn b() {}\n")
        );
        assert!(read(&mirror, "docs/new.md").is_some());
        assert!(read(&mirror, "notes/old.md").is_none());
        assert!(read(&mirror, "README.md").is_none());
        // The clone's working tree was never touched.
        assert_eq!(read(&clone, "README.md").as_deref(), Some("hello\n"));

        // Nothing new: an empty delta.
        let r = engine.sync(&mut source, &opts).unwrap();
        assert_eq!((r.created, r.updated, r.deleted), (0, 0, 0));
    }

    #[test]
    fn rewritten_history_expires_the_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        write(&repo, "a.txt", "a\n");
        commit_all(&repo, "one");
        let mut source = GitSource::new("r", &repo, "HEAD", None);
        let page = source.changes(None).unwrap();
        assert!(page.snapshot);
        let unknown = "0123456789abcdef0123456789abcdef01234567";
        assert!(matches!(
            source.changes(Some(unknown)),
            Err(SourceError::CursorExpired)
        ));
    }

    #[test]
    fn a_directory_replaced_by_a_file_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        write(&repo, "docs/a.md", "a\n");
        commit_all(&repo, "one");
        let mirror = tmp.path().join("mirror");
        let mut engine = SyncEngine::open(&mirror, &tmp.path().join("state.db")).unwrap();
        let mut source = GitSource::new("r", &repo, "HEAD", None);
        let opts = SyncOptions::default();
        engine.sync(&mut source, &opts).unwrap();

        // git lists the new file `docs` before the deleted `docs/a.md`.
        std::fs::remove_dir_all(repo.join("docs")).unwrap();
        write(&repo, "docs", "now a file\n");
        commit_all(&repo, "two");
        let r = engine.sync(&mut source, &opts).unwrap();
        assert_eq!((r.created, r.deleted), (1, 1), "{r:?}");
        assert_eq!(read(&mirror, "docs").as_deref(), Some("now a file\n"));
    }

    #[test]
    fn a_remote_named_like_an_option_is_not_run_as_one() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        write(&repo, "a.txt", "a\n");
        commit_all(&repo, "one");
        let marker = tmp.path().join("pwned");
        let remote = format!("--upload-pack=touch {}", marker.display());
        let mut source = GitSource::new("r", &repo, "HEAD", Some(&remote));
        assert!(source.changes(None).is_err());
        assert!(!marker.exists(), "the remote name ran as a fetch option");
    }
}
