# Agent notes: organon

Notes for agents working on this repo. Keep them short and current.

## Build and test

- Rust workspace (`crates/`): `cargo fmt --all -- --check`, `cargo clippy`, `cargo test`.
- Python indexer (`ai/`, tests in `tests/`): `uv run --locked --group dev pytest`.
  Use Python 3.11 locally (as CI does); the Docker image runs 3.14. Python 3.15
  is blocked until onnxruntime ships cp315 wheels (dependabot ignores it).
  Check new Pythons with `uv sync --locked --no-dev --python 3.X --no-build`.
  Set `UV_PYTHON=3.11` (and a venv outside the repo) in every shell: a bare
  `uv run` creates `.venv` in the worktree with the newest Python.
- Paseo pod without a C compiler: `rusqlite` (bundled SQLite) needs one. Use
  zig from PyPI (`uv pip install ziglang` into a venv under `/workspace`) and
  wrapper scripts `cc`/`c++`/`ar` that run `zig cc -target
  x86_64-linux-gnu.2.36` and drop `--target=*`; set `CC`, `CXX`, `AR` and
  `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER` to them. A cold `cargo build
  --tests -j2` takes about 8 minutes. Also set `CARGO_INCREMENTAL=0` and
  `CARGO_PROFILE_{DEV,TEST}_DEBUG=0`: with debuginfo the target dir fills the
  10 GB volume and the linker aborts (leaving core dumps in the worktree).
- At most 5 open PRs of mine at a time; rules and "Merge next" list at the
  top of `docs/progress.md`.
- No stacked PRs: every PR starts from fresh `main`. A change that needs an
  unmerged PR waits for it or joins it in one PR. (Stacks went wrong here:
  PRs merged into a base branch after the base had merged never reached
  `main`, and `ci.yml`, which runs only on PRs to `main`, skipped them.)
- With `CARGO_TARGET_DIR` outside the repo, set `ORGANON_PYTHON_PROJECT=<repo>`
  for `cargo test`; `tests/python_root.rs` still fails there because it needs
  the binary inside the repo (CI covers it).
- Agent benchmark (organon vs grep on U1–U8, CI thresholds): `tools/agent_bench.py`,
  tasks in `bench/tasks/`, workflow `agent-bench.yml`.
- Live agent benchmark (Claude Code headless, costs ~$0.04/run):
  `tools/live_bench.py`, results in `docs/benchmarks/`. The repo copy must
  have `ANSWER_PATHS` deleted and committed (checked). The pod's bench
  setup lives in `/workspace/bench-live`.
- The Stop hook's pre-commit runs a bare `uv`, which picks Python 3.15 and
  fails on onnxruntime; that failure is environmental. Run ruff with
  `UV_PYTHON=3.11` yourself and delete the `.venv` it leaves.
- Agent cost and latency per MCP call: `tools/mcp_cost.py <binary> <scope>
  <calls.json>`. Baseline and use cases: `docs/agent-use-cases.md`. Progress
  log: `docs/progress.md`.
- Branch names and PR titles are checked by `.github/workflows/repo-policy.yml`:
  `<type>/<slug>` branches and Conventional Commit titles (`type(scope): subject`).

- Record changes clients can see (MCP answer fields, CLI output, config) in
  `CHANGELOG.md`, by PR, in the same PR.

## CI and supply chain

- The repo is scored by Plumber Radar (getplumber.io/radar). Radar uses its own
  fixed study config, not a config in this repo, so findings can only be fixed
  in the workflows themselves.
- Third-party actions must be allowed by that config: `actions/*`, `github/*`,
  `docker/*`, `astral-sh/*`, our own org, or repos with at least 20k stars.
  Check the allowlist (the "Study configuration" button on the Radar page)
  before adding an action. If an action is not allowed, use a `run:` step:
  - Rust: `rustup toolchain install` (rustup is preinstalled on hosted runners),
    not `dtolnay/rust-toolchain` (it also downloads rustup at run time).
  - PR title check: bash regex in `repo-policy.yml`.
  - Releases: `gh release create` in `release.yml`.
- Pin third-party actions by commit SHA (`actions/*` and `github/*` may use tags). Pass `${{ }}` values to `run:` steps through `env:`.
- Dependabot (`.github/dependabot.yml`) tracks cargo, uv, docker (`Dockerfile`
  base images) and github-actions weekly.
- Checked locally with `plumber analyze` too (80/100): all file-level controls
  pass. The open item is ISSUE-510, a repo setting (tag ruleset on all tags).
  Restrict only deletion and non-fast-forward: `release_merge.sh` creates tags
  with `GITHUB_TOKEN`, so restricting creations would break releases, and
  personal repos cannot add GitHub Actions to the ruleset bypass list (same
  decision as datoon, where this was verified).

## Gotchas

- Query-time refresh (`ai/freshness.py`) has a file budget and a time budget.
  Tests that check one budget must lift the other, or they fail on slow runners.
- `delete_branch_on_merge` is on (since 2026-12-18): GitHub deletes a merged
  head branch and retargets PRs based on it to `main`. Before that, such PRs
  were merged into the stale base branch and never reached `main`. Stacks
  are still avoided (rule above).
- Merging a PR labelled `release` releases it: the `release-merge` job in
  `package-smoke.yml` runs `tools/release_merge.sh`, which skips unlabelled
  PRs, waits for CI and security to pass, then tags `vX.Y.Z` and dispatches
  Release and Docker. A manual "Package smoke" run with `release` checked
  releases `main` without the label. The label is read when that job starts
  (minutes after the merge, once the smoke jobs pass): a label added later
  does nothing, so release with the manual run instead.
  Checkouts use `persist-credentials: false`, so any `git push` in a job must
  authenticate on its own (see the tag push in `release_merge.sh`).
- SQLite FTS5: `bm25()` is negative (more negative = better match), and bare
  words in a `MATCH` query cannot contain `.`, `/` or `-` (`graph.rs` is a
  syntax error). Build queries with quoted phrases (`fts_any_term_query` in
  `graph.rs`) and map ranks with `fts_relevance`.
- Checking a source adapter against a real server: `rclone serve s3` and
  `rclone serve webdav` (one static binary from downloads.rclone.org; MinIO
  no longer ships binaries). Pass `--dir-cache-time 0s`, or listings are
  cached for 5 minutes. Steps in docs/sources.md (S3 notes). The same check
  runs in CI (`sources-rclone.yml`); locally: `uv run --no-project python
  tests/rclone_sources.py <organon> <rclone>`.
