# Progress

Running log for multi-session work. Read this and `git log` first when resuming.

## Current status (read first; updated 2026-12-18)

### Rules (owner)

- At most 5 of my open PRs in this repo at a time (Dependabot's don't count).
  At the cap: open no new PRs. Keep the open ones mergeable (merge fresh
  `origin/main` in, resolve conflicts, fix red CI, address review findings;
  force pushes are blocked, so no rebases) and keep "Merge next" below
  current. New work stays on local branches until a slot frees.
- A PR steward merges safe green PRs hourly, so `main` keeps moving. Refresh
  a PR only when it has a real conflict or is next to merge, not to keep up.
- Goal: organon should beat plain grep for agents. When A–C are merged,
  re-run the fair benchmark (organon vs grep, same facts, same agent model)
  and report correctness, tokens, turns and cost.

### Status: owner's 9-item review list and live-agent asks A–F

| Item | What | State |
|---|---|---|
| 1 | Mass delete from an empty or partial listing; WebDAV hrefs compared raw | Merged (#304) |
| 2 | Bench: U1/U7 xfails; regressions hidden as "known" | Merged (#296) |
| 3 | #292 elsewhere: macOS paths, budget, parallel checks, docs | Open PR #292 (fixes in, mergeable) |
| 4 | #294 rebase, saved queries, CHANGELOG | Merged (#294) |
| 5 | #287 rebase, release label after merge | Merged (#287) |
| 6 | #285 follow-ups: http auth, curl `-q`, lock, size cap, temp dir, case clashes | Merged (#305, #306) |
| 7 | `is_likely_test_path` too broad | Open PR #307 |
| 8 | Silent FTS fallback in `run_saved_query` / `query_files` | Open PR #308 (also fixes the red bench on `main`, below) |
| 9 | Bench fairness: grep baselines had the answers | Merged (#309); follow-up in #308 |
| A | `search_files` returns matching lines | Open PR #298 |
| B | `find_symbol` | Merged (#299) |
| C | `get_file_content symbol`, 6k default cap | Merged (#299) |
| D | Small `explain` | Merged (#294); the ranking gap it exposed is fixed on `feat/chunked-embeddings` (below) |
| E | Bench updates | Merged (#296, #309) |
| F | README: when organon, when grep | Merged (#297) |

### Merge next (lowest risk, fewest dependants first)

1. #308: two additive `warnings` fields plus a bench fix; it makes the red
   "Organon vs grep" check on `main` green again, which unblocks every PR.
2. #307: path heuristic in one function with a unit test; nothing depends on
   it. Needs one merge of `main` after #308 to rerun its bench check.
3. #298 (ask A): matching lines in `search_files`, off with `paths_only`;
   the benchmark re-run waits on it.
4. #292: `prepare_edit` gains an `elsewhere` section; read-only git calls
   with a time budget, no other PR depends on it.
5. This PR (docs only).

Merged since the list was made: #303 (weekly rclone S3/WebDAV CI job).

### Ready on local branches (pushed, no PR yet: at the cap)

Each opens as a PR when a slot frees, in this order.

1. `feat/chunked-embeddings`: files are embedded as chunks (up to 1,500
   chars, cut at blank lines, up to 96 per file) instead of one vector of
   the first ~512 tokens. Root cause of the task D miss: `lib.rs` (166k
   chars) had semantic score 0.017 for "impact risk level", because its
   vector described only the imports at the top.
   - Task D on a fresh local index: hybrid ranks `lib.rs` 2nd (was 10th or
     lower) and `graph_cmds.rs` 1st, so recall is 1.00 (was 0.50). Chars are
     3,702 with the root written as `.`, under the 4,000 limit. A warm query
     takes ~300 ms.
   - Chunk vectors are reused by hash. A one-line edit in `lib.rs`
     re-embeds 1 chunk of 96, which takes 1.1 s; all 96 take 77 s on this
     pod. Without reuse, a query-time refresh of an edited large file would
     stall the agent.
   - Cost: a full index of this repo took 17.5 min of CPU here, against 2.1
     min before (8.3×). About 10× more text gets embedded, and a lower
     per-file cap saves little (32 chunks: 1,430 vs 1,691). The owner
     question is below.
   - Review: an agent found 2 bugs (a large seed's own chunks filled the
     "similar files" fetch; big files crowded out other hits), both fixed
     with tests.
   - Once #308 merges, remove task D's `xfail`, or the run reports XPASS.
2. `feat/mcp-routing-instructions`: the MCP `instructions` (put in Claude
   Code's system prompt even while the tools are deferred) map questions to
   tools (`prepare_edit`, `get_impact`, `find_symbol`, `get_file_content`
   with `symbol`, `search_files`) and say when grep is better. This targets
   the live finding "agents never call organon when grep is loaded". A test
   checks that each named tool exists and that the text stays under 1,000
   chars.

### Not started (next, one PR at a time within the cap)

- Relative paths in MCP answers: absolute paths cost ~1,000 characters per
  answer in a deep checkout (found while fixing D's char count). A contract
  change for every tool, so it needs the owner's go-ahead (Open questions).
- Fair live-agent benchmark re-run once #298 merges (B and C are in),
  ideally with the routing instructions in.
- Sources: Drive and OneDrive adapters; WebDAV deltas wait for the owner's
  answer (Open questions).

### Why `main`'s bench check is red (fixed in #308)

#309 gave task D real expectations: the two files that compute risk levels.
Hybrid search misses one of them, which is a real gap, so D is now `xfail`
on recall. Its char limit also passed in CI (3,440) but failed in a
worktree (4,479): organon's absolute paths made the count depend on the
checkout path, so characters are now counted with the root written as `.`.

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

Stacks (historical; see "State of `main`" below for where each landed):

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

### State of `main` (2026-12-18, after the merges)

Checked with `git merge-base --is-ancestor <PR head> origin/main` for every
PR. Stacked PRs merged into their base branch *after* that base had merged
never reached `main`; GitHub still shows them as merged. Their changes were
moved to one fresh PR per topic: #283 (related tests), #284 (search),
#285 (sources). #275 and #279 are closed as moved to #284.

| PR | Title | In `main` |
|---|---|---|
| #250 | test: lift time budget in the binary-starvation refresh test | yes |
| #251 | docs: agent use cases, cost metrics and baseline | yes |
| #252 | perf(mcp): reuse one Python bridge worker per session | yes |
| #253 | perf(indexer): batch embeddings and compact the vector store | yes |
| #254 | feat(mcp): line windows for get_file_content | yes |
| #255 | refactor: move related-test discovery into organon-core | yes |
| #256 | feat(mcp): prepare_edit tool for the pre-edit questions | yes |
| #257 | fix(related-tests): same area means the same package, not a shared prefix | no → moved to #283 |
| #258 | feat(sources): change-source trait and mirror sync engine | yes |
| #259 | feat(sources): git adapter | no → moved to #285 |
| #260 | feat(sources): WebDAV and Nextcloud adapter over curl | no → moved to #285 |
| #261 | feat(cli): [[sources]] config and organon source list\|sync | no → moved to #285 |
| #262 | fix(relations): resolve Rust use paths and pub mod declarations | yes |
| #263 | chore(core): drop unused tokio, chrono and env_logger dependencies | yes |
| #264 | perf(mcp): compact build_context relations and history | yes |
| #265 | feat(watch): sync sources with sync_interval_secs while watching | no → moved to #285 |
| #266 | perf(watch): skip the startup scan for roots that reconcile cleanly | yes |
| #267 | feat(mcp): paginate get_impact entries | yes |
| #268 | feat(sources): S3-compatible adapter | no → moved to #285 |
| #269 | perf(sources): stop a WebDAV sync early when the Nextcloud root is unchanged | no → moved to #285 |
| #270 | fix(sources): never index sync temp files, so updates keep file identity | no → moved to #285 |
| #271 | fix(ignore): ignore files inside directories matched by .organonignore | yes |
| #272 | perf(scan): write scanned files in batched transactions | yes |
| #273 | feat(mcp): query_history_events since a time, with a stable cursor | yes |
| #274 | fix(search): rank full-text hits by bm25 instead of scoring all 1.0 | yes |
| #275 | fix(index): full-text search covers whole files, not the first 4000 chars | no → moved to #284 |
| #276 | fix(search): filter vector search by scope before ranking, not after | yes |
| #277 | fix(search): full-text queries with dots or dashes failed; match any word | no → moved to #284 |
| #278 | feat(mcp): accept paths relative to the session scope | yes |
| #279 | fix(duplicates): leave empty files out of duplicate groups | no → moved to #284 |
| #280 | ci: time out hung CI jobs | yes |
| #281 | ci(dependabot): stop proposing new Python minors for the Docker image | no: closed, duplicate of #249 |

From now on PRs are not stacked: each starts from fresh `main`. A change
that depends on an unmerged PR waits for it or joins it in one PR.

### Next (owner's list, 2026-12-18)

1. Done: `main` brought to full state (#283, #284, #285).
2. Rule: no stacked PRs (see CLAUDE.md).
3. Releases: #287 (release only for PRs labelled `release`, or a manual
   run; label created). Recommended over a daily schedule: no empty or
   surprise releases, one click to release. Owner's choice.
4. Dogfooding in Paseo: `docs/paseo.md` (#289) and homelab #385 (draft).
   Organon side: #288 makes search fall back to full-text search when the
   agent container has no Python layer. Order: merge #288, wait for its
   image, bump the digest in homelab #385, then merge it.
5. Agent benchmark: #290 (`tools/agent_bench.py`, `bench/tasks/`, workflow
   `agent-bench.yml`). It found a bug on `main` (a hyphen in a
   `build_context` query is an FTS5 error), fixed by #284; tracked as
   `xfail` until then.
6. Multi-agent: design #291 (`docs/multi-agent.md`), code #292
   (`prepare_edit` lists other worktrees with uncommitted changes and
   unmerged branches touching the file, as `elsewhere` plus a warning).
7. From the earlier list: source authors/revisions in history; a token-file
   helper, then Drive/Dropbox/OneDrive; WebDAV deltas and skipping
   unchanged subtrees; an rclone check in CI. **Waiting for #285** (the
   adapters they extend); by the no-stacks rule each starts from `main`
   after it merges.

### Repository settings

- 2026-12-18: the owner turned on `delete_branch_on_merge` in organon, mfhub
  and melotheon, so a merged base branch is deleted and the PRs on it move to
  `main`. Branches of PRs merged from now on disappear too, which cuts the
  noise in `prepare_edit`'s `elsewhere` (#292); branches of closed (not
  merged) PRs and of earlier merges stay until deleted by hand.

### Open questions (owner)

- Chunked embeddings cost ~8× the indexing CPU (17.5 vs 2.1 min for this
  repo on the pod; CI numbers come with the PR). Recommendation: ship it.
  Semantic search that cannot see past a big file's first ~2,000 characters
  misses exactly the large files agents ask about. Paseo agents use
  full-text search, so they don't pay it. Cheaper variants if wanted:
  don't embed lockfiles (`uv.lock` and `Cargo.lock` are 10% of the chunks),
  or a lower per-file cap.
- Relative paths in MCP answers (saves ~1,000 chars per answer): change
  the contract for every tool, or add an opt-in? Recommendation: return
  paths relative to `root` (as `prepare_edit` already does), with `root`
  in each answer.

- Merge order that avoids rework: #284 (search fix) before #290 (benchmark,
  then drop its two `xfail` lines); #288 before homelab #385 (image digest);
  #291 and #292 together; #285 unblocks item 7.

- After #284 merges, the agent benchmark (#290) reports XPASS on two
  organon tasks and fails until their `xfail` lines are removed; whichever
  of the two merges second, I will update it (or do it in a follow-up PR).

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


### Second part of the night (owner's list 1–7)

- `main` brought to full state: nine merged-but-lost stacked PRs moved into
  #283 (tests), #284 (search), #285 (sources); the table above says where
  each PR went. No stacks since; `delete_branch_on_merge` is now on.
- #287: releases only for PRs labelled `release` (or a manual run); the
  label exists. Recommended over a daily release.
- #288 + #289 + homelab #385 (draft): organon as the MCP server in the Paseo
  pod, with an init container for the binary, a watcher and an indexer
  sidecar with their own memory limits, a shared watch-root config, and
  full-text search when the agent container has no Python.
- #290: agent benchmark (organon vs grep on U1–U8, this repo and
  itsdangerous), green in CI; it found a hyphen-in-query FTS5 error on
  `main` (fixed by #284, tracked as `xfail`).
- #291 + #292: `prepare_edit` warns when the file is changed in another
  worktree or on an unmerged branch (~50 ms per call, no network, never
  touches other worktrees' index locks).
- Waiting on merges: item 7 (source authors/revisions, Drive/Dropbox/
  OneDrive, WebDAV deltas, rclone in CI) starts after #285; the merge order
  is under "Open questions".
- Environment: the Stop hook cannot find `cargo` (the toolchain is only on
  PATH after `source /workspace/rust/env.sh`); pre-commit passes with it.

### Live-agent benchmark (owner's asks A–F)

The owner's Sonnet 5.5 runs: agents ignored organon (deferred MCP tools), and
when forced to use it they paid more than grep (T1 $0.34 vs $0.06, 17 vs 4
turns): search_files returned paths, then whole-file reads of 17–32K chars
followed. Numbers below are `tools/agent_bench.py` organon calls / chars /
recall on this repo (indexed copy of `main`), before → after.

| Ask | PR | Task | Before | After |
|---|---|---|---|---|
| serverInfo said rmcp 3.14.0 | #293 (merged) | — | — | `organon` + crate version |
| A matching lines in search_files | #298 | T1 risk levels | 1 / 689 / 0.00 | 1 / 3,016 / 1.00 |
| | | T4 `*.pem` patterns | 1 / 785 / 0.75 | 1 / 2,406 / 1.00 |
| B `find_symbol` | #299 | T3 CLI → bridge | tool missing | 2 / 6,282 / 1.00 |
| C `get_file_content symbol`, 6k default cap | #299 | C get_impact | 1 / 20,835 / 0.00 | 1 / 2,596 / 1.00 |
| | | graph.rs, no range | ~21K chars | 5,995 + hint |
| D small explain | #294 | D hybrid + explain | 1 / 9,445 | 1 / 3,492 |
| E bench updates | #296 | U1, U7 | xfail | ok (979, 4,271) |
| F README positioning | #297 | — | — | grep for text, organon for impact |

Also: #295 fixes a flaky bridge test ("Text file busy", 4 in 40 runs on
`main`, 0 in 40 with the fix).

Merge order: #296 first (#298 and #299 touch the same bench file and
report XPASS until it merges; I rebase them after), then #298, #299, #294,
#295, #297 in any order; #292 and #287 are independent.

Homelab #385 (draft) now pins organon 1.4.71, the first image with #288
(full-text fallback without Python); ready for review.

Open: the agents ignored organon because Claude Code defers MCP tools
behind ToolSearch. A short "use organon for X" line in the project
CLAUDE.md, or a skill, may matter more than any tool change; worth one
live run after A–C merge.

### Item 7 (change sources), after #285

- #301: source revision and author per synced version (git: newest commit
  per file, merges only for conflict resolutions); MCP `get_history` marks
  events with `source_revision` / `source_author`, `prepare_edit` adds
  `source` and warns that a sync replaces local edits. Touches `prepare.rs`
  like #292: whichever merges second gets a small merge from me.
- #302: token files for OAuth sources (re-read on every request, once more
  on a 401; raw token or rclone token JSON) and a Dropbox source on them
  (cursor deltas, `DeleteTree` for deletes, downloads by `rev:`). Not run
  against the real Dropbox API (no account here). After #301 merges, set
  Dropbox `revision = rev` (left out to avoid a stack).
- #303: weekly CI job syncing the S3 and WebDAV sources against `rclone
  serve`, with a pinned, checksum-verified rclone.
- Next: Drive and OneDrive on the token file (OneDrive's delta omits item
  paths, so it needs a folder map between syncs).
- **Question (WebDAV deltas):** RFC 6578 `sync-collection` looks unusable
  for files. `rclone serve webdav` answers 405, and I found nothing saying
  Nextcloud's `remote.php/dav/files` supports it; its docs only show
  REPORT for filters such as favorites. The practical delta is to skip
  collections whose ETag is unchanged (Nextcloud changes a folder's ETag
  when anything below it changes). That needs the previous listing
  (collection → ETag and children) between syncs, and today the adapter
  keeps only a cursor string. Recommendation: store that listing as JSON in
  the source's `state.db` (about 100 B per file), behind a new
  `ChangeSource` state hook. Waiting for your OK before changing the
  trait.

### Owner review of the PRs (2026-12-18), in order

The A/B/C search work (#298, #299) is paused until items 1–4 are done.

| # | Item | Where | Status |
|---|---|---|---|
| 1 | Mass delete from an empty or partial listing; WebDAV hrefs compared raw | #304 (new) | Done: a guard holds the deletes (empty listing, or more than `max_delete_percent`, default 50, of ≥10 files), keeps the old cursor; `source status`, `--allow-mass-delete`; WebDAV compares decoded NFC paths |
| 2 | Bench: U1/U7 xfails; regressions hidden as "known" | #296 | Done: xfails removed; `xfail_checks` per task, any other failing check is `REGRESSION`. D's xfail is removed by #294 |
| 3 | #292 elsewhere: macOS path, budget, parallel, docs | #292 | Done: symlinked root, file and new-directory cases; budget after repo-wide calls; 8 parallel status checks |
| 4 | #294: description, saved queries, CHANGELOG | #294 | Done: both sentences kept; `run_saved_query` hits compacted; new `CHANGELOG.md` records the contract change |
| 5 | #287: CLAUDE.md paragraphs, label after merge | #287 | Done: both kept; a label added after the merge needs a manual run (documented) |
| 6 | #285 follow-ups: http Basic auth, `curl -q`, sync lock, `--max-filesize`, private temp dir, case-insensitive collisions | #305, #306 (new) | Done: #305 curl `-q`, private 0700 dump dir, body cap, WebDAV password needs https off loopback; #306 `state.lock` per source, case-only clashes skipped on case-insensitive mirrors |
| 7 | `is_likely_test_path` too broad | #307 (new) | Done: needs a code extension and a test name; Rust files under `tests/` still count |
| 8 | Silent FTS fallback in `run_saved_query` / `query_files` | #308 (new) | Done: both return the fallback warning; lookup injectable for tests |
| 9 | Bench fairness: grep baselines contain the answer | #309 (new) | Done: whole-repo baselines from the question words, paths scored on both sides, U8/D on shared facts |

Merge notes: #296 and #294 both edit task D in `bench/tasks/organon.json`;
whichever merges second needs a one-line merge (drop D's `xfail` and
`xfail_checks`). #298 and #299 need the same after #296 (their tasks lose
`xfail_checks` with the `xfail`). #304, #306 and #302 touch the sync engine;
#308 and #294 both split `run_saved_query`; #309 edits task lines next to
#296's and #294's. In each case the later PR gets a small merge from me.

Open questions from this round (in the PRs):
- #305: plain `http://` with a WebDAV password is refused off loopback, with
  no opt-out. Add `allow_insecure_http` for LAN servers?
- #307: no `#[cfg(test)]` content scan (inline test modules are the source
  file itself). Wanted anyway?
