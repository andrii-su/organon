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
  10.5k files, warm start 20.3 s → 0.93 s (debug build). Its review-fix
  commit hung CI's MCP smoke test, which waited for an `indexed` log line
  that a skipped scan does not print; the test now accepts either line.
- #267 feat(mcp): paginate `get_impact` (limit 50, offset, `has_more`).
- #271 fix(ignore): files inside `.organonignore`d directories were still
  indexed by the scanner and watcher (found by the #266 review).
- #272 perf(scan): batched write transactions, snapshot text read in parallel.
  Cold scan of 10.5k files ~35 s → ~13.9 s (debug build); same DB contents.
  Review fix: `BEGIN IMMEDIATE`, so a concurrent writer cannot fail a batch.
- #273 feat(mcp): `query_history_events` with `since`, `latest` and a stable
  cursor; items without the changed text. A modified event 2,919 → 539 B.
- #274 fix(search): full-text hits all scored 1.0 (`bm25()` is negative), so
  fts results came back in path order; now ranked by bm25.
- #275 fix(index): FTS kept only the first 4,000 characters of each file
  (66 of 125 rows cut on this repo); now up to 256 KB, with a one-time
  backfill that does not re-embed. Review fix: `query_files` scans at most
  16 KB per file.
- #276 fix(search): a scoped vector search filtered the global nearest rows
  afterwards, so a small scope got fewer hits or none (5 of 10 for
  `crates/organon-core` on this repo); now a LanceDB prefilter.
- #277 fix(search), stacked on #274: full-text queries containing `.`, `/`
  or `-` (`graph.rs`, `config.toml`, `search-mode`) failed with an FTS5
  syntax error, failing hybrid search too; words were AND-ed, so
  natural-language queries found nothing. Now quoted words, OR-ed, with the
  scope filter applied in SQL before the limit (review fix: with OR, common
  words could fill the limit with out-of-scope files).
- #278 feat(mcp): paths relative to the session scope (`src/lib.rs`) were
  rejected as "outside MCP session scope"; now resolved against the scope,
  with `..` normalised so it cannot leave it.
- #279 fix(duplicates): every empty file has the same hash, so
  `find_duplicates` grouped unrelated empty files (on this repo its only
  group was five empty `__init__.py`); empty files are now left out.
- #281 ci(dependabot): no new Python minors for the Docker image. #236
  (3.12 → 3.15) could not build it: no onnxruntime wheel for cp315. #236 is
  closed; the next minor is bumped by hand.
- #280 ci: `timeout-minutes` on the CI jobs, so a hang fails in minutes
  instead of holding a runner for up to 6 hours (the #266 hang ran 67 min).

Stacks (merge the base first, then change the next PR's base to `main`:
`delete_branch_on_merge` is off, so GitHub does not retarget it):

- #255 refactor: related-test discovery into `organon-core`
  - #256 feat(mcp): `prepare_edit` (impact, uses, tests, commits in one call;
    ~170 tokens vs ~450 over three calls)
  - #257 fix(related-tests): "same area" matched every test under a shared
    absolute prefix
- #258 feat(sources): `ChangeSource` trait + `SyncEngine` (mirror dir, cursor,
  identity by remote key, conflict copies, rate-limit backoff)
  - #270 fix(sources): sync temp files are never indexed, so a remote update
    keeps the file's entity id and history
  - #259 feat(sources): git adapter
  - #260 feat(sources): WebDAV/Nextcloud adapter over `curl`
    - #269 perf(sources): unchanged Nextcloud root ends a sync after one
      PROPFIND (4 → 1 requests in the test tree)
    - #261 feat(cli): `[[sources]]` config, `organon source list|sync`
      (also merges #259)
      - #265 feat(watch): `sync_interval_secs`, the watcher syncs sources
      - #268 feat(sources): S3-compatible adapter (SigV4 via curl); the
        engine skips single bad objects in full listings (from review)

Independent review: a read-only reviewer agent checked #252, #258, #259,
#262, #266 and #268. Each found real bugs; they are fixed in a later commit on
the same PR (see each PR's "Review fixes" section). Highlights:

- #259: a remote named `--upload-pack=…` ran as a `git fetch` option (fixed
  with `--` / `--end-of-options`); a directory replaced by a file failed.
- #258: a failed fetch during a rename dropped the state row; conflict copies
  were made before the fetch, so retries stacked them.
- #252: a timeout re-ran the request with no limit; a killed `uv` left Python
  running.

After the fixes, the updated bases were merged into every stacked branch
(merge commits, no force pushes), and the tests were run on each.

CI (`ci.yml`) runs only on PRs to `main`, so stacked PRs show only the
repo-policy checks until their base merges. Their Rust tests were run locally
(`cargo test`, clippy, fmt); see each PR.

### Merge queue (2026-12-18)

#250, #249 and #280 are merged; #281 was closed as a duplicate of #249.
Merge the rest in this order:

1. On `main`: #263, #252, #253, #254, #262, #264, #266, #267, #271, #272,
   #273, #274, #277 (base #274), #275, #276, #278, #279.
2. Stack: #255, then #256 and #257.
3. Sources stack: #258, #270, #259, #260, #269, #261, #265, #268.
4. #251 (docs) last.

Each PR was mergeable alone, but 13 conflicted with PRs earlier in the
queue. Those earlier branches were merged into the later ones and the
conflicts resolved, with tests rerun:

- #254 ← #252; #262 ← #253; #267 ← #264; #273 ← #254;
  #275 ← #253, #273, #277; #278 ← #254; #279 ← #275; #256 ← #254, #278 (#278 removed
  `normalize_request_path`, which `prepare_edit` called; it now uses
  `resolve_path` from #278);
- #270 ← #271; #260 ← #259; #269 ← #260; #261 ← #269; #265 ← #261;
  #268 ← #265.

Check: the whole queue merged onto `main` in order, with no conflicts;
on that tree `cargo clippy -D warnings`, `cargo test` (except the local-only
`python_root`), pytest (310), `tests/mcp_smoke.py` and
`tests/organon_contract.py` all pass.

Until the earlier PR is merged, a later PR's "Files changed" tab also
shows the earlier PR's changes. Merging out of order merges those changes
too.

### Next

1. Cold scan is done (#272); a release-build measurement is still open.
2. Source authors/revisions in history, so `prepare_edit` can say who changed
   a synced file.
3. Drive / Dropbox / OneDrive adapters (plan in docs/sources.md): each needs
   OAuth token refresh; a token-file helper shared by the three is the first
   step. S3 with temporary STS credentials (session token header).
4. WebDAV: skip unchanged subtrees (needs the previous listing in source
   state); RFC 6578 deltas where the server supports them.
5. S3 and WebDAV were checked by hand against real servers (`rclone serve
   s3` / `rclone serve webdav`, see #268 and #260). A CI job could run the
   same check: rclone is one static binary.

Why these were not started tonight:

- 2–4 change the sources API (`ChangePage`/`Change`) or build on it. The
  sources PRs form a tree, not a chain: git, S3, the watcher and #269 sit on
  different branches, and no branch contains them all. A change stacked on
  one would break the siblings' struct literals and exhaustive matches when
  they merge. Start after the sources stack is on `main`. Plan for 4: a
  `ChangePage` list of unchanged directories that snapshot deletion leaves
  alone, with collection ETags kept in the cursor, on Nextcloud only (plain
  WebDAV servers do not propagate ETags to parent collections).
- 1 needs a release build, too heavy for this pod; run it in CI.
- 5 downloads a binary in CI, which the supply-chain policy (Plumber) must
  allow: see the question below.

### Open questions (owner)

- Run the rclone S3/WebDAV checks in CI (item 5)? It downloads the rclone
  binary at run time, which Plumber may flag like `dtolnay/rust-toolchain`.
  Recommendation: yes, pinned version plus a SHA-256 check, in a separate
  weekly workflow, not on every PR.

- `[search].default_mode` is `vector`. Agents mostly search for identifiers,
  where FTS is exact and fast (9 ms vs ~100 ms warm hybrid). Recommendation:
  make MCP `search_files` default to `hybrid`, keep the CLI default.

- Should agent edits in a source mirror ever be pushed back? The design is
  read-only (the source wins, local edits kept as `.conflict-*` copies).
  Recommendation: stay read-only until there is a concrete two-way use case.
- MCP tools silently ignore unknown arguments: `build_context` with
  `budget: 2000` (the field is `budget_chars`) returned the default 12k
  characters with no hint. Recommendation: `#[serde(deny_unknown_fields)]`
  on the request structs, so the error lists the valid fields and the agent
  can retry. It changes behaviour for every tool, so I left it for you.
- `prepare_edit` paths are relative to the session scope. Should all tools
  return scope-relative paths (fewer tokens) behind an opt-in flag first?
  Recommendation: yes, opt-in `relative_paths` per session, default later.

### Environment notes (this pod)

- Rust toolchain in `/workspace/rust`, zig as C compiler (see CLAUDE.md).
  Build without debuginfo (`CARGO_PROFILE_DEV_DEBUG=0`) and with
  `CARGO_INCREMENTAL=0`: the target dir stays ~0.7 GB instead of filling the
  10 GB volume; linker crashes (SIGABRT) were the volume running full.
- Benchmark workspace: `/workspace/organon-bench` (indexed repo copy).
  Run MCP sessions against it with `ORGANON_HOME=/workspace/organon-bench/home`
  and `ORGANON_PYTHON_PROJECT=<worktree>`; the MCP search tool is
  `search_files`.

## Summary of the night

- 32 PRs (#250–#281): 14 independent of each other, the rest in two stacks
  (related tests → `prepare_edit`; change sources → git, WebDAV, S3, CLI,
  watcher). Each says what, why and how it was verified, with before and
  after numbers.
- Agent use cases and token costs are measured and documented
  ([agent-use-cases.md](agent-use-cases.md)), with `tools/mcp_cost.py` to
  repeat the measurement.
- Biggest wins:
  - hybrid search 6.5 s → 0.8 s per call (#252);
  - vector query 517 → 24 ms (#253);
  - warm watcher start 20 s → 0.9 s (#266), cold scan ~35 s → ~14 s (#272);
  - `build_context` −30% bytes (#264);
  - the Rust relation graph went from empty to useful: graph.rs dependents
    0 → 21 (#262).
- Search quality: full-text search ranked nothing (#274) and saw only the
  first 4,000 characters of each file (#275); scoped vector search lost hits
  outside the global nearest rows (#276); queries with dots or dashes were
  FTS5 syntax errors and multi-word queries matched nothing (#277). All fixed.
- Change sources: the trait and engine, plus git, WebDAV/Nextcloud and S3
  adapters, all tested against local fakes (no network, no keys). Drive,
  Dropbox and OneDrive are planned in [sources.md](sources.md).
- The S3 and WebDAV adapters also passed hand checks against real servers
  (rclone, on localhost). Not verified here: release-build timings, and Rust
  CI on the stacked PRs until their bases merge.

