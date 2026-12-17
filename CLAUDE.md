# Agent notes: organon

Notes for agents working on this repo. Keep them short and current.

## Build and test

- Rust workspace (`crates/`): `cargo fmt --all -- --check`, `cargo clippy`, `cargo test`.
- Python indexer (`ai/`, tests in `tests/`): `uv run --locked --group dev pytest`.
  Use Python 3.11 locally (as CI does); the Docker image runs 3.14. Python 3.15
  is blocked until onnxruntime ships cp315 wheels (dependabot ignores it).
  Check new Pythons with `uv sync --locked --no-dev --python 3.X --no-build`.
- Branch names and PR titles are checked by `.github/workflows/repo-policy.yml`:
  `<type>/<slug>` branches and Conventional Commit titles (`type(scope): subject`).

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
- Every merge to `main` is released automatically: the `release-merge` job in
  `package-smoke.yml` runs `tools/release_merge.sh`, which waits for CI and
  security to pass, then tags `vX.Y.Z` and dispatches Release and Docker.
  Checkouts use `persist-credentials: false`, so any `git push` in a job must
  authenticate on its own (see the tag push in `release_merge.sh`).
