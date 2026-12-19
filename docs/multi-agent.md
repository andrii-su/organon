# Multi-agent: who else is changing this file?

Status: design (2026-12-18); implemented in #292.

Several agents often work on one repository at once, each in its own git
worktree (Paseo: `~/.paseo/worktrees/<id>/<name>`, all sharing the main
clone's `.git`). Each agent sees only its own worktree. Two agents changing
the same file learn about it when the second PR conflicts, after the work is
done. `prepare_edit` is the call agents make before an edit, so it should
say: "this file is also being changed elsewhere; expect a conflict".

## What counts as "someone else is changing it"

For the file `rel` (path relative to its worktree root), three signals,
cheapest and most certain first:

| Signal | Source | Meaning |
|---|---|---|
| Uncommitted change in another worktree | `git worktree list --porcelain`, then `git -C <wt> status --porcelain -- <rel>` | an agent is editing it now |
| Commits on another branch, not in ours | `git log --branches --remotes --not HEAD --no-merges --since=<window> --source -- <rel>` | changed on a branch that is not merged yet (a local worktree, or pushed by an agent elsewhere) |
| Recent watcher events for `<wt>/<rel>` | organon history (`query_history_events`) | when it last changed, also outside git |

All three come from data the MCP server can already read: the worktrees
share one object store, so another worktree's commits are visible without
any network call, and remote branches are as fresh as the last
`git fetch`. Nothing is fetched by `prepare_edit`.

The third signal is optional in v1: git status already says "uncommitted",
and the file's mtime in the other worktree says "how long ago". Watcher
events become useful for sources without git (see docs/sources.md).

## Response

A new `prepare_edit` section, omitted when empty:

```json
"elsewhere": [
  {"branch": "feat/search-cache",
   "worktree": "/home/paseo/.paseo/worktrees/4f2a/feat-search-cache",
   "uncommitted": "modified", "minutes_ago": 4},
  {"branch": "fix/fts-any-term", "commits": 2,
   "last": {"hash": "bce56ed", "author": "…", "date": "2026-12-18",
            "subject": "fix(search): filter FTS hits by scope before the limit"}}
],
"warnings": ["also changed on 2 other branches, uncommitted in 1 worktree(s): merging both will likely conflict; see `elsewhere`"]
```

- One entry per branch. A local branch and its remote (`feat/x`,
  `origin/feat/x`) are one entry, shown under the local name.
- A branch can have both: uncommitted changes in its worktree and commits
  not in ours. Uncommitted ones are listed first, then by newest commit.
- A branch whose copy of the file is the same blob as ours is left out: it
  cannot conflict on this file. This drops branches merged by squash, whose
  commits are never in `HEAD` (one `git cat-file --batch-check` call).
- Our own worktree and branch (`HEAD`) are never listed.
- Sorted by recency, capped by the request's `limit`.

## Likely conflict, not certain

v1 says "likely conflict" whenever the same file changes on two branches;
that is the signal agents need to coordinate (pick another file, wait, or
rebase first). A finer check, deferred to v2: compare the other side's
changed line ranges (`git diff -U0 <base>..<branch> -- <rel>`) with ours,
and say "different parts of the file" when they do not overlap.

## Limits

- Time: one `git worktree list`, one `git log` over all refs (~160 ms with
  86 refs here), then one `status` per other worktree (~10 ms each, up to 8
  at once). The status checks have a budget (300 ms) that starts after the
  repository-wide calls; worktrees not checked in time are counted in
  `warnings` instead of being left out silently.
- Noise: stale branches (merged by squash, abandoned) keep their commits
  forever. The `--since` window (default 14 days) and `--no-merges` drop
  most of them; the window is configurable:

  ```toml
  [agents]
  elsewhere_window_days = 14   # 0 turns the section off
  ```

- Outside git, or when git is missing: no section, no error (like
  `commits`).

## Alternatives considered

- **Watcher events only** (shared organon index, Paseo sidecar): sees edits
  across worktrees without git, but cannot tell branches apart, misses
  pushed branches from other machines, and needs the indexer running.
  Kept as the optional third signal.
- **Locks or claims** (`claim_file` tool, a lease table in the index):
  precise, but agents must remember to claim and release, and a crashed
  agent leaves stale claims. Deferred; the git signals need no cooperation.
- **Open PRs via the GitHub API**: the most complete picture, but needs
  network and a token in the MCP server. Out of scope; pushed branches
  cover most of it after a `git fetch`.

## Plan

1. `organon_core::git`: `worktrees(repo)`, `uncommitted(worktree, rel)`,
   `unmerged_commits(repo, rel, window)` with `--source`, parsed and tested
   against temporary repositories with two worktrees.
2. `prepare_edit`: `elsewhere` section, the warning, config, time budget.
3. Benchmark task (bench/tasks) with a second worktree.
