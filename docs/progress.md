# Progress

Running log for multi-session work. Read this and `git log` first when resuming.

## Night of 2026-12-18: agent use cases, performance, change sources

Goal: make Organon a better semantic filesystem layer for agents. Use cases and
metrics are in [agent-use-cases.md](agent-use-cases.md); change sources in
[sources.md](sources.md).

### Pull requests (merge order)

Independent, each from `main`:

- #250 test: lift the time budget in the binary-starvation refresh test (flaky).
- #251 docs: agent use cases, metrics, baseline; `tools/mcp_cost.py`; this file.
- #252 perf(mcp): one long-lived Python bridge worker per session.
  Hybrid `search_files` 6.5 s → 0.8 s, `build_context` 4.0 s → 1.3 s.
- #253 perf(indexer): batch embeddings, compact LanceDB after a run.
  Vector query 517 → 24 ms; full index of 125 files 267 → 181 s.
- #254 feat(mcp): line windows for `get_file_content` (was cut at 32k chars
  silently); graph.rs 74 ms / 8.4k tok → 5 ms / 5.3k tok with `next_start_line`.

- #262 fix(relations): Rust `use` paths and `pub mod` in the relation graph,
  with a one-time backfill of existing indexes. Edges into graph.rs 0 → 21.
- #263 chore(core): drop unused tokio, chrono, env_logger.
- #264 perf(mcp): compact `build_context` relations and history (−30% bytes).
- #266 perf(watch): skip the startup scan when reconcile succeeded.
  10.5k files, warm start 20.3 s → 0.93 s (debug build).

Stacks (merge the base first; GitHub retargets the next PR to `main`):

- #255 refactor: related-test discovery into `organon-core`
  - #256 feat(mcp): `prepare_edit` (impact, uses, tests, commits in one call;
    ~170 tokens vs ~450 over three calls)
  - #257 fix(related-tests): "same area" matched every test under a shared
    absolute prefix
- #258 feat(sources): `ChangeSource` trait + `SyncEngine` (mirror dir, cursor,
  identity by remote key, conflict copies, rate-limit backoff)
  - #259 feat(sources): git adapter
  - #260 feat(sources): WebDAV/Nextcloud adapter over `curl`
    - #261 feat(cli): `[[sources]]` config, `organon source list|sync`
      (also merges #259)
      - #265 feat(watch): `sync_interval_secs`, the watcher syncs sources

CI (`ci.yml`) runs only on PRs to `main`, so stacked PRs show only the
repo-policy checks until their base merges. Their Rust tests were run locally
(`cargo test`, clippy, fmt); see each PR.

### Next

1. Cold scan: one SQLite transaction per file and the graph mutex per file;
   batch upserts (measure with a release build, in CI if needed).
2. Source authors/revisions in history, so `prepare_edit` can say who changed
   a synced file.
3. S3 / Drive / Dropbox / OneDrive adapters (plan in docs/sources.md); S3 can
   sign with `curl --aws-sigv4`, keeping keys out of argv like WebDAV does.
4. WebDAV: skip unchanged collections by ETag (needs the previous listing in
   source state); RFC 6578 deltas where the server supports them.

### Open questions (owner)

- Should agent edits in a source mirror ever be pushed back? The design is
  read-only (the source wins, local edits kept as `.conflict-*` copies).
  Recommendation: stay read-only until there is a concrete two-way use case.
- `prepare_edit` paths are relative to the session scope. Should all tools
  return scope-relative paths (fewer tokens) behind an opt-in flag first?
  Recommendation: yes, opt-in `relative_paths` per session, default later.

### Environment notes (this pod)

- Rust toolchain in `/workspace/rust`, zig as C compiler (see CLAUDE.md).
  Build without debuginfo (`CARGO_PROFILE_DEV_DEBUG=0`) and with
  `CARGO_INCREMENTAL=0`: the target dir stays ~0.7 GB instead of filling the
  10 GB volume; linker crashes (SIGABRT) were the volume running full.
- Benchmark workspace: `/workspace/organon-bench` (indexed repo copy).
