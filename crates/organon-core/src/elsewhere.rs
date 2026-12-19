//! Who else is changing a file: other git worktrees and unmerged branches.
//!
//! Agents work in separate worktrees of one repository, which share a single
//! object store. So without any network call, one worktree can see:
//!
//! - uncommitted changes to the same file in the other worktrees
//!   (`git worktree list`, then `git status -- <file>` in each), and
//! - commits touching the file on local or fetched remote branches that are
//!   not in `HEAD` (`git log --branches --remotes --not HEAD`).
//!
//! Either means merging both lines of work will likely conflict. Design and
//! limits: docs/multi-agent.md.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::git::{parse_commits, CommitInfo};

/// One other line of work that changes the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Branch name. Remote branches are folded into their local name
    /// (`origin/x` is reported as `x`, with or without a local `x`), so a
    /// pushed branch and its local copy are one entry. Detached worktrees
    /// show `(detached)`.
    pub branch: String,
    /// Worktree where the branch is checked out, if any.
    pub worktree: Option<PathBuf>,
    /// `git status` of the file in that worktree ("modified", "added",
    /// "deleted", "renamed", "untracked", "conflicted"), when uncommitted.
    pub uncommitted: Option<String>,
    /// Minutes since the file was last written in that worktree.
    pub minutes_ago: Option<u64>,
    /// Commits touching the file on the branch, not in our `HEAD`.
    pub commits: usize,
    /// The newest of those commits.
    pub last: Option<CommitInfo>,
}

impl Change {
    fn new(branch: String) -> Self {
        Self {
            branch,
            worktree: None,
            uncommitted: None,
            minutes_ago: None,
            commits: 0,
            last: None,
        }
    }
}

/// Changes elsewhere, and whether the search stopped early.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Elsewhere {
    /// Uncommitted changes first, then by newest commit.
    pub changes: Vec<Change>,
    /// Worktrees not checked because the time budget ran out.
    pub skipped_worktrees: usize,
}

/// A worktree of the repository (`git worktree list --porcelain`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Worktree {
    path: PathBuf,
    /// Short branch name; `None` for a detached `HEAD`.
    branch: Option<String>,
}

/// Find other worktrees and branches that change `file` (an absolute path
/// inside a git worktree).
///
/// Commits older than `window_days` are ignored (abandoned and squash-merged
/// branches keep their commits forever), and a window of 0 turns the whole
/// check off. `budget` limits the per-worktree status checks, which run in
/// parallel (at most [`PARALLEL_STATUS`] at once) and start after the few
/// repository-wide git calls; a check still running when it runs out is
/// stopped and counted as skipped. Outside
/// git, or when git fails, the answer is empty: this is context, never a
/// reason to fail a request.
pub fn changes_elsewhere(file: &Path, window_days: u32, budget: Duration) -> Elsewhere {
    if window_days == 0 {
        return Elsewhere::default();
    }
    let Some(file) = resolve(file) else {
        return Elsewhere::default();
    };
    // git needs an existing directory to run in.
    let Some(dir) = file.ancestors().skip(1).find(|d| d.is_dir()) else {
        return Elsewhere::default();
    };
    let Some(own_root) = git(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from) else {
        return Elsewhere::default();
    };
    let Ok(rel) = file
        .strip_prefix(canonical(&own_root))
        .map(Path::to_path_buf)
    else {
        return Elsewhere::default();
    };
    let rel_arg = rel.to_string_lossy().to_string();

    // Pathspecs are relative to git's working directory: run from the root.
    let worktrees = git(&own_root, &["worktree", "list", "--porcelain"])
        .map(|out| parse_worktrees(&out))
        .unwrap_or_default();
    let mut remotes: Vec<String> = git(&own_root, &["remote"])
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default();
    // Longest first, so remote `a/b` wins over `a` for `a/b/feat`.
    remotes.sort_by_key(|r| std::cmp::Reverse(r.len()));

    let since = format!("--since={window_days}.days");
    let mut by_branch: BTreeMap<String, Change> = BTreeMap::new();
    {
        let log = git(
            &own_root,
            &[
                "log",
                "--no-merges",
                &since,
                "--source",
                "--branches",
                "--exclude=*/HEAD",
                "--remotes",
                "--not",
                "HEAD",
                "--format=%S%x1f%h%x1f%an%x1f%as%x1f%s",
                "--",
                &rel_arg,
            ],
        )
        .unwrap_or_default();
        let mut sources: BTreeMap<String, String> = BTreeMap::new();
        for (branch, source, commit) in parse_sourced_commits(&log, &remotes) {
            sources.entry(branch.clone()).or_insert(source);
            let change = by_branch
                .entry(branch.clone())
                .or_insert_with(|| Change::new(branch));
            change.commits += 1;
            // `git log` lists newest first.
            change.last.get_or_insert(commit);
        }
        // A branch whose copy of the file equals ours cannot conflict on it:
        // usually a branch merged by squash, or one that copied our change.
        let same = if rel_arg.contains('\n') {
            Vec::new() // cat-file reads one object name per line
        } else {
            same_content_as_head(&own_root, &rel_arg, &sources)
        };
        for branch in same {
            if let Some(change) = by_branch.get_mut(&branch) {
                change.commits = 0;
                change.last = None;
            }
        }
    }

    // Budgeted from here: the repository-wide calls above must finish for
    // any answer, the worktree checks can be skipped one by one.
    let deadline = Instant::now() + budget;
    let others: Vec<&Worktree> = worktrees
        .iter()
        .filter(|w| canonical(&w.path) != own_root)
        .collect();
    let statuses = parallel_map(&others, PARALLEL_STATUS, |worktree| {
        git_until(
            &worktree.path,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--",
                &rel_arg,
            ],
            deadline,
        )
    });
    let mut skipped_worktrees = 0;
    for (worktree, status) in others.into_iter().zip(statuses) {
        let status = match status {
            Some(out) => out.and_then(|out| out.lines().next().map(describe_status)),
            None => {
                skipped_worktrees += 1;
                continue;
            }
        };
        // Detached worktrees have no branch to share an entry with.
        let (key, branch) = match &worktree.branch {
            Some(branch) => (branch.clone(), branch.clone()),
            None => (
                format!("\0{}", worktree.path.display()),
                "(detached)".to_string(),
            ),
        };
        let change = by_branch.entry(key).or_insert_with(|| Change::new(branch));
        change.worktree = Some(worktree.path.clone());
        if let Some(status) = status {
            change.minutes_ago = minutes_since_modified(&worktree.path.join(&rel));
            change.uncommitted = Some(status.to_string());
        }
    }

    let mut changes: Vec<Change> = by_branch
        .into_values()
        .filter(|c| c.uncommitted.is_some() || c.commits > 0)
        .collect();
    changes.sort_by(|a, b| {
        b.uncommitted
            .is_some()
            .cmp(&a.uncommitted.is_some())
            .then_with(|| a.minutes_ago.cmp(&b.minutes_ago))
            .then_with(|| {
                let date = |c: &Change| c.last.as_ref().map(|l| l.date.clone());
                date(b).cmp(&date(a))
            })
            .then_with(|| a.branch.cmp(&b.branch))
    });
    Elsewhere {
        changes,
        skipped_worktrees,
    }
}

/// Worktree status checks run at once: enough to cover a typical set of
/// agent worktrees within the budget, few enough not to swamp the disk.
pub const PARALLEL_STATUS: usize = 8;

/// `f` over `items` on up to `threads` threads; results in input order.
fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    threads: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<R>>> =
        items.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..threads.clamp(1, items.len().max(1)) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let result = f(item);
                *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            });
        }
    });
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every item was mapped")
        })
        .collect()
}

/// One line summary for agents, or `None` when nothing changes elsewhere.
pub fn conflict_warning(elsewhere: &Elsewhere) -> Option<String> {
    let mut parts = Vec::new();
    let branches = elsewhere.changes.len();
    if branches > 0 {
        let uncommitted = elsewhere
            .changes
            .iter()
            .filter(|c| c.uncommitted.is_some())
            .count();
        let plural = if branches == 1 { "" } else { "es" };
        let mut text = format!("also changed on {branches} other branch{plural}");
        if uncommitted > 0 {
            text.push_str(&format!(", uncommitted in {uncommitted} worktree(s)"));
        }
        text.push_str(": merging both will likely conflict; see `elsewhere`");
        parts.push(text);
    }
    if elsewhere.skipped_worktrees > 0 {
        parts.push(format!(
            "{} worktree(s) not checked for changes (time budget)",
            elsewhere.skipped_worktrees
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// A git command in `dir` that never takes optional locks (`git status`
/// would otherwise refresh another agent's index and hold its
/// `index.lock`) and reads paths literally (`app/[id]/page.tsx` is a file,
/// not a glob).
fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(["--no-optional-locks", "--literal-pathspecs"])
        .args(args)
        .current_dir(dir);
    command
}

/// Run git in `dir`; trimmed stdout on success.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_command(dir, args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Run git in `dir` with `input` on stdin; trimmed stdout on success.
fn git_with_input(dir: &Path, args: &[&str], input: &str) -> Option<String> {
    let mut child = git_command(dir, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // cat-file answers line by line, so a large input could fill the stdout
    // pipe while we still write: write from another thread.
    let mut stdin = child.stdin.take()?;
    let input = input.to_string();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output().ok()?;
    writer.join().ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Run git in `dir`, stopping it at `deadline`: `None` when it was stopped
/// (or never started because the deadline had passed), else its result as
/// in [`git`]. For commands with small output (it is read after exit).
fn git_until(dir: &Path, args: &[&str], deadline: Instant) -> Option<Option<String>> {
    if Instant::now() >= deadline {
        return None;
    }
    let Ok(mut child) = git_command(dir, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Some(None);
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => return Some(None),
        }
    }
    Some(child.wait_with_output().ok().and_then(|out| {
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }))
}

/// `path` with symlinks resolved, as git's `--show-toplevel` reports the
/// root (`/private/var` for `/var` on macOS, a symlinked checkout's target,
/// `AGENTS.md` for a `CLAUDE.md` link). The file, and even its directories,
/// may exist only on another branch: the nearest existing ancestor is
/// resolved and the rest appended. `None` for a path ending in `..`.
fn resolve(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Some(real);
    }
    let mut missing = Vec::new();
    let mut base = path;
    loop {
        missing.push(base.file_name()?);
        base = base.parent()?;
        if let Ok(real) = std::fs::canonicalize(base) {
            return Some(missing.iter().rev().fold(real, |p, name| p.join(name)));
        }
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn parse_worktrees(porcelain: &str) -> Vec<Worktree> {
    let mut worktrees = Vec::new();
    for block in porcelain.split("\n\n") {
        let mut path = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch ") {
                branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            }
        }
        if let Some(path) = path {
            worktrees.push(Worktree { path, branch });
        }
    }
    worktrees
}

/// Branches (keys of `sources`, a branch name to the ref it was found
/// through) whose version of `rel` is the same blob as in `HEAD`.
fn same_content_as_head(root: &Path, rel: &str, sources: &BTreeMap<String, String>) -> Vec<String> {
    if sources.is_empty() {
        return Vec::new();
    }
    let mut input = format!("HEAD:{rel}\n");
    for source in sources.values() {
        input.push_str(&format!("{source}:{rel}\n"));
    }
    let Some(out) = git_with_input(root, &["cat-file", "--batch-check=%(objectname)"], &input)
    else {
        return Vec::new();
    };
    let mut blobs = out.lines();
    let Some(head) = blobs.next().filter(|b| !b.ends_with(" missing")) else {
        return Vec::new();
    };
    sources
        .keys()
        .zip(blobs)
        .filter(|(_, blob)| *blob == head)
        .map(|(branch, _)| branch.clone())
        .collect()
}

/// `%S` lines of `git log --source`: the branch each commit was reached
/// from (with `origin/x` folded into `x`, so a pushed branch and its local
/// copy are one entry), the ref itself, and the commit.
fn parse_sourced_commits(stdout: &str, remotes: &[String]) -> Vec<(String, String, CommitInfo)> {
    stdout
        .lines()
        .filter_map(|line| {
            let (source, rest) = line.split_once('\u{1f}')?;
            let commit = parse_commits(rest).into_iter().next()?;
            let branch = remotes
                .iter()
                .find_map(|remote| source.strip_prefix(&format!("{remote}/")))
                .unwrap_or(source);
            Some((branch.to_string(), source.to_string(), commit))
        })
        .collect()
}

/// Name the `XY` code of a `git status --porcelain` line.
fn describe_status(line: &str) -> &'static str {
    let code = line.get(..2).unwrap_or("");
    match code {
        "??" => "untracked",
        "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => "conflicted",
        _ if code.contains('R') => "renamed",
        _ if code.contains('A') => "added",
        _ if code.contains('D') => "deleted",
        _ => "modified",
    }
}

fn minutes_since_modified(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default();
    Some(age.as_secs() / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worktrees_reads_branches_and_detached_heads() {
        let porcelain = "worktree /r/main\nHEAD abc\nbranch refs/heads/main\n\n\
                         worktree /r/wt\nHEAD def\ndetached\n";
        assert_eq!(
            parse_worktrees(porcelain),
            vec![
                Worktree {
                    path: "/r/main".into(),
                    branch: Some("main".into())
                },
                Worktree {
                    path: "/r/wt".into(),
                    branch: None
                },
            ]
        );
    }

    #[test]
    fn parse_sourced_commits_folds_remote_branches_into_local_names() {
        let out = "origin/feat/x\x1fabc\x1fAl\x1f2026-12-18\x1ffix: a\n\
                   feat/y\x1fdef\x1fBo\x1f2026-12-17\x1ffeat: b\n";
        let parsed = parse_sourced_commits(out, &["origin".to_string()]);
        let names: Vec<_> = parsed
            .iter()
            .map(|(b, s, c)| (b.as_str(), s.as_str(), c.hash.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("feat/x", "origin/feat/x", "abc"),
                ("feat/y", "feat/y", "def")
            ]
        );
    }

    #[test]
    fn parallel_map_keeps_input_order_and_bounds_threads() {
        let running = std::sync::atomic::AtomicUsize::new(0);
        let peak = std::sync::atomic::AtomicUsize::new(0);
        let items: Vec<u64> = (0..20).collect();
        let out = parallel_map(&items, 4, |&n| {
            let now = running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5 * (20 - n) % 13));
            running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            n * 2
        });
        assert_eq!(out, (0..20).map(|n| n * 2).collect::<Vec<_>>());
        assert!(peak.into_inner() <= 4);
        assert!(parallel_map(&[] as &[u8], 4, |_| 0).is_empty());
    }

    #[test]
    fn describe_status_names_porcelain_codes() {
        assert_eq!(describe_status(" M a.rs"), "modified");
        assert_eq!(describe_status("A  a.rs"), "added");
        assert_eq!(describe_status("?? a.rs"), "untracked");
        assert_eq!(describe_status("UU a.rs"), "conflicted");
        assert_eq!(describe_status("R  b.rs -> a.rs"), "renamed");
        assert_eq!(describe_status(" D a.rs"), "deleted");
    }

    #[test]
    fn conflict_warning_summarises_branches_and_skipped_worktrees() {
        let change = |uncommitted: Option<&str>| Change {
            branch: "b".into(),
            worktree: None,
            uncommitted: uncommitted.map(str::to_string),
            minutes_ago: None,
            commits: 1,
            last: None,
        };
        assert_eq!(conflict_warning(&Elsewhere::default()), None);
        let warning = conflict_warning(&Elsewhere {
            changes: vec![change(Some("modified")), change(None)],
            skipped_worktrees: 3,
        })
        .unwrap();
        assert!(warning.starts_with("also changed on 2 other branches, uncommitted in 1"));
        assert!(warning.ends_with("3 worktree(s) not checked for changes (time budget)"));
    }

    /// A repository with a clone as `origin`, our worktree on `main`, and:
    /// worktree `busy` (uncommitted edit), branch `done` (committed, not
    /// merged), remote branch `pushed`, and worktree `idle` (no change).
    #[test]
    fn finds_uncommitted_worktrees_and_unmerged_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .args(["-c", "user.name=Tester", "-c", "user.email=t@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        let upstream = root.join("upstream");
        std::fs::create_dir(&upstream).unwrap();
        git(&upstream, &["init", "-q"]);
        std::fs::write(upstream.join("a.rs"), "1\n").unwrap();
        std::fs::write(upstream.join("b.rs"), "1\n").unwrap();
        std::fs::create_dir(upstream.join("src")).unwrap();
        std::fs::write(upstream.join("src/c.rs"), "1\n").unwrap();
        git(&upstream, &["add", "."]);
        git(&upstream, &["commit", "-qm", "init"]);
        git(&upstream, &["checkout", "-qb", "pushed"]);
        std::fs::write(upstream.join("a.rs"), "pushed\n").unwrap();
        git(&upstream, &["commit", "-qam", "feat: pushed change"]);
        git(&upstream, &["checkout", "-q", "main"]);

        let me = root.join("me");
        git(root, &["clone", "-q", "upstream", "me"]);
        git(&me, &["branch", "done"]);
        git(&me, &["worktree", "add", "-q", "../done-wt", "done"]);
        std::fs::write(root.join("done-wt/a.rs"), "done\n").unwrap();
        std::fs::write(root.join("done-wt/src/c.rs"), "done\n").unwrap();
        git(
            &root.join("done-wt"),
            &["commit", "-qam", "fix: done change"],
        );
        git(&me, &["worktree", "remove", "../done-wt"]);
        git(&me, &["worktree", "add", "-qb", "busy", "../busy"]);
        std::fs::write(root.join("busy/a.rs"), "editing\n").unwrap();
        std::fs::write(root.join("busy/src/c.rs"), "editing\n").unwrap();
        git(&me, &["worktree", "add", "-qb", "idle", "../idle"]);
        // `copied` changed b.rs the same way our HEAD later did (as after a
        // squash merge): identical content, no conflict, not listed.
        git(&me, &["branch", "copied"]);
        git(&me, &["worktree", "add", "-q", "../copied", "copied"]);
        std::fs::write(root.join("copied/b.rs"), "2\n").unwrap();
        git(&root.join("copied"), &["commit", "-qam", "feat: b"]);
        git(&me, &["worktree", "remove", "../copied"]);
        std::fs::write(me.join("b.rs"), "2\n").unwrap();
        git(&me, &["commit", "-qam", "feat: b, squashed"]);

        let found = changes_elsewhere(&me.join("a.rs"), 14, Duration::from_secs(10));
        let summary: Vec<_> = found
            .changes
            .iter()
            .map(|c| (c.branch.as_str(), c.uncommitted.as_deref(), c.commits))
            .collect();
        assert_eq!(
            summary,
            [
                ("busy", Some("modified"), 0),
                ("done", None, 1),
                ("pushed", None, 1),
            ]
        );
        assert_eq!(
            found.changes[0].worktree.as_deref().map(canonical),
            Some(canonical(&root.join("busy")))
        );
        assert_eq!(found.changes[0].minutes_ago, Some(0));
        assert_eq!(
            found.changes[1].last.as_ref().unwrap().subject,
            "fix: done change"
        );
        assert_eq!(found.skipped_worktrees, 0);

        // Two detached worktrees, one dirty: separate entries, the dirty one
        // with its own path.
        git(&me, &["worktree", "add", "-q", "--detach", "../d1"]);
        git(&me, &["worktree", "add", "-q", "--detach", "../d2"]);
        std::fs::write(root.join("d1/b.rs"), "detached edit\n").unwrap();
        let detached = changes_elsewhere(&me.join("b.rs"), 14, Duration::from_secs(10));
        assert_eq!(detached.changes.len(), 1);
        assert_eq!(detached.changes[0].branch, "(detached)");
        assert_eq!(
            detached.changes[0].worktree.as_deref().map(canonical),
            Some(canonical(&root.join("d1")))
        );
        std::fs::write(root.join("d1/b.rs"), "2\n").unwrap();

        // A file in a subdirectory: pathspecs must not be taken relative to it.
        let nested = changes_elsewhere(&me.join("src/c.rs"), 14, Duration::from_secs(10));
        let nested: Vec<_> = nested
            .changes
            .iter()
            .map(|c| (c.branch.as_str(), c.uncommitted.is_some(), c.commits))
            .collect();
        assert_eq!(nested, [("busy", true, 0), ("done", false, 1)]);

        // From the busy worktree, our own uncommitted edit is not "elsewhere"
        // (our own branch is still reported when its remote copy moved on).
        let from_busy = changes_elsewhere(&root.join("busy/a.rs"), 14, Duration::from_secs(10));
        assert!(from_busy.changes.iter().all(|c| c.branch != "busy"));

        // Upstream `main` moved on: reported as `main`, not `origin/HEAD`.
        std::fs::write(upstream.join("u.rs"), "upstream\n").unwrap();
        git(&upstream, &["add", "u.rs"]);
        git(&upstream, &["commit", "-qm", "feat: upstream u"]);
        git(&me, &["fetch", "-q"]);
        let behind = changes_elsewhere(&me.join("u.rs"), 14, Duration::from_secs(10));
        let names: Vec<_> = behind.changes.iter().map(|c| c.branch.as_str()).collect();
        assert_eq!(names, ["main"]);
        // The same through a symlinked checkout (as /var -> /private/var on
        // macOS), for a file that does not exist here yet.
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&me, &link).unwrap();
            let via_link = changes_elsewhere(&link.join("u.rs"), 14, Duration::from_secs(10));
            let names: Vec<_> = via_link.changes.iter().map(|c| c.branch.as_str()).collect();
            assert_eq!(names, ["main"]);
            // A symlinked file is checked as its target.
            std::os::unix::fs::symlink("a.rs", me.join("alias.rs")).unwrap();
            let alias = changes_elsewhere(&me.join("alias.rs"), 14, Duration::from_secs(10));
            assert!(
                alias.changes.iter().any(|c| c.branch == "busy"),
                "{alias:?}"
            );
            std::fs::remove_file(me.join("alias.rs")).unwrap();
        }

        // A file in a directory that exists only on another branch.
        std::fs::create_dir_all(upstream.join("newmod")).unwrap();
        std::fs::write(upstream.join("newmod/x.rs"), "new\n").unwrap();
        git(&upstream, &["add", "newmod"]);
        git(&upstream, &["commit", "-qm", "feat: newmod"]);
        git(&me, &["fetch", "-q"]);
        let new_dir = changes_elsewhere(&me.join("newmod/x.rs"), 14, Duration::from_secs(10));
        let names: Vec<_> = new_dir.changes.iter().map(|c| c.branch.as_str()).collect();
        assert_eq!(names, ["main"]);

        // Glob characters in a path are literal: `[c].rs` is not `c.rs`.
        std::fs::write(me.join("src/[c].rs"), "1\n").unwrap();
        git(&me, &["add", "--", ":(literal)src/[c].rs"]);
        git(&me, &["commit", "-qm", "add [c].rs"]);
        assert!(
            changes_elsewhere(&me.join("src/[c].rs"), 14, Duration::from_secs(10))
                .changes
                .is_empty()
        );

        // Untouched file, a zero window, a file outside git: nothing.
        assert!(
            changes_elsewhere(&me.join("b.rs"), 14, Duration::from_secs(10))
                .changes
                .is_empty()
        );
        assert_eq!(
            changes_elsewhere(&me.join("a.rs"), 0, Duration::from_secs(10)),
            Elsewhere::default()
        );
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            changes_elsewhere(&outside.path().join("x.rs"), 14, Duration::from_secs(10)),
            Elsewhere::default()
        );

        // No time left: worktrees are counted, not checked.
        let rushed = changes_elsewhere(&me.join("a.rs"), 14, Duration::ZERO);
        assert_eq!(rushed.skipped_worktrees, 4);
    }
}
