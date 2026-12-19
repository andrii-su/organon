//! Git integration — extract file timestamps from git history.
//!
//! Returns (created_at, modified_at) as Unix timestamps.
//! Returns None if not in a git repo or file is untracked.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use log::debug;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitFileMetadata {
    pub created_at: i64,
    pub modified_at: i64,
    pub top_author: Option<String>,
}

/// Get (created_at, modified_at) from git for a file.
/// - created_at  = timestamp of the first commit that added this file
/// - modified_at = timestamp of the most recent commit touching this file
///
/// Returns None if git is not available, file is not tracked, or any error.
pub fn git_timestamps(path: &Path) -> Option<(i64, i64)> {
    git_file_metadata(path).map(|meta| (meta.created_at, meta.modified_at))
}

/// Get created/modified timestamps and top author from git history.
pub fn git_file_metadata(path: &Path) -> Option<GitFileMetadata> {
    // `git log --follow --format=%at -- <file>` outputs timestamps newest-first
    let out = Command::new("git")
        .args([
            "log",
            "--follow",
            "--format=%at%x1f%an",
            "--",
            &path.to_string_lossy(),
        ])
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .output()
        .ok()?;

    if !out.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let metadata = parse_git_log(stdout.as_ref())?;
    debug!(
        "git metadata for {}: created={} modified={} author={:?}",
        path.display(),
        metadata.created_at,
        metadata.modified_at,
        metadata.top_author
    );
    Some(metadata)
}

/// Check if a path is inside a git repository.
pub fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(path)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// One commit that touched a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// Abbreviated commit hash.
    pub hash: String,
    pub author: String,
    /// Author date, `YYYY-MM-DD`.
    pub date: String,
    /// First line of the commit message.
    pub subject: String,
}

/// The newest `limit` commits that touched `path` (following renames).
///
/// Empty when git is missing, the file is untracked or outside a repository:
/// commit history is context, never a reason to fail a request.
pub fn recent_commits(path: &Path, limit: usize) -> Vec<CommitInfo> {
    let out = Command::new("git")
        .args([
            "log",
            "--follow",
            "-n",
            &limit.to_string(),
            "--format=%h%x1f%an%x1f%as%x1f%s",
            "--",
            &path.to_string_lossy(),
        ])
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .output();
    match out {
        Ok(out) if out.status.success() => parse_commits(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

pub(crate) fn parse_commits(stdout: &str) -> Vec<CommitInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, '\u{1f}');
            Some(CommitInfo {
                hash: parts.next()?.to_string(),
                author: parts.next()?.to_string(),
                date: parts.next()?.to_string(),
                subject: parts.next()?.to_string(),
            })
        })
        .collect()
}

fn parse_git_log(stdout: &str) -> Option<GitFileMetadata> {
    let mut timestamps = Vec::new();
    let mut authors: HashMap<String, usize> = HashMap::new();

    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let (timestamp, author) = line.split_once('\u{1f}')?;
        let timestamp = timestamp.trim().parse::<i64>().ok()?;
        timestamps.push(timestamp);
        let author = author.trim();
        if !author.is_empty() {
            *authors.entry(author.to_string()).or_insert(0) += 1;
        }
    }

    if timestamps.is_empty() {
        return None;
    }

    let top_author = authors
        .into_iter()
        .max_by(|(author_a, count_a), (author_b, count_b)| {
            count_a.cmp(count_b).then_with(|| author_b.cmp(author_a))
        })
        .map(|(author, _)| author);

    Some(GitFileMetadata {
        modified_at: timestamps[0],
        created_at: timestamps[timestamps.len() - 1],
        top_author,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_git_log_extracts_timestamps_and_top_author() {
        let metadata = parse_git_log("300\x1fAlice\n200\x1fBob\n100\x1fAlice\n").unwrap();
        assert_eq!(metadata.created_at, 100);
        assert_eq!(metadata.modified_at, 300);
        assert_eq!(metadata.top_author.as_deref(), Some("Alice"));
    }

    #[test]
    fn parse_commits_splits_fields_and_skips_garbage() {
        let commits =
            parse_commits("abc123\x1fAlice\x1f2026-12-01\x1ffix: a \x1f b\nnot a commit\n");
        assert_eq!(
            commits,
            vec![CommitInfo {
                hash: "abc123".into(),
                author: "Alice".into(),
                date: "2026-12-01".into(),
                subject: "fix: a \u{1f} b".into(),
            }]
        );
    }

    #[test]
    fn recent_commits_reads_a_real_repository() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(["-c", "user.name=Tester", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        let file = dir.path().join("a.rs");
        for (body, msg) in [("1", "feat: add a"), ("2", "fix: change a")] {
            std::fs::write(&file, body).unwrap();
            git(&["add", "a.rs"]);
            git(&["commit", "-q", "-m", msg]);
        }
        let commits = recent_commits(&file, 5);
        let subjects: Vec<_> = commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, ["fix: change a", "feat: add a"]);
        assert_eq!(commits[0].author, "Tester");
        assert_eq!(recent_commits(&file, 1).len(), 1);
        assert!(recent_commits(&dir.path().join("untracked.rs"), 5).is_empty());
    }

    #[test]
    fn parse_git_log_returns_none_for_empty_output() {
        assert!(parse_git_log("").is_none());
    }
}
