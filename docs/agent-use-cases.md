# Agent use cases and metrics

What coding agents need from Organon, where they spend tokens, and how we
measure whether a tool helps. Facts carry a source; our own measurements say
how they were taken. Sources were checked on 2026-12-18.

## How agents gather context today

- **Claude Code** searches on demand with glob, grep, head and tail instead of a
  vector index, and loads `CLAUDE.md` up front. Exploration subagents may read
  tens of thousands of tokens and return a 1–2k token summary.
  ([Anthropic: effective context engineering](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents))
  The docs recommend a code-intelligence plugin for definitions and references,
  and subagents because "exploring a large codebase fills your context with file
  reads". ([Claude Code: common workflows](https://code.claude.com/docs/en/common-workflows))
- **Cursor** keeps a Merkle tree of file hashes, re-syncs only changed subtrees
  and embeds in the background; reusing a teammate's index cut median time to
  first query from 7.87 s to 525 ms.
  ([Cursor: secure codebase indexing](https://cursor.com/blog/secure-codebase-indexing))
- **Aider** sends a repo map: files and their key symbols (tree-sitter), ranked
  on the file dependency graph, inside a token budget (`--map-tokens`, 1k by
  default). ([Aider: repo map](https://aider.chat/docs/repomap.html))
- **Codex** reads `AGENTS.md` files from the repo root down to the working
  directory, capped at 32 KiB in total.
  ([Codex: AGENTS.md](https://learn.chatgpt.com/docs/agent-configuration/agents-md))
- **SWE-agent** found that interface design changes results: search returns at
  most 50 hits (else "narrow the query"), and a 100-line file window beat both
  30 lines and whole files (18.0 % vs 14.3 % vs 12.7 % on SWE-bench Lite).
  ([SWE-agent paper](https://arxiv.org/html/2405.15793))
- **Paseo** orchestrates these agents and adds no context gathering of its own,
  so Organon reaches Paseo agents through their MCP config.
  ([Paseo docs](https://paseo.sh/docs))

## Where the tokens go

- Input tokens, mostly re-read accumulated context, drive the cost of agent runs;
  runs on the same task differ up to 30×, and in costlier models about half of
  all actions repeat work on a file already seen.
  ([Token cost study on SWE-bench Verified](https://arxiv.org/html/2604.22750v2))
- Claude Code warns above 10k tokens of MCP output and cuts at 25k
  (`MAX_MCP_OUTPUT_TOKENS`); larger output goes to a file.
  ([Claude Code: MCP](https://code.claude.com/docs/en/mcp))
- Anthropic's tool-writing guidance: paginate, filter and truncate with a hint
  on how to get more; offer a concise response format (72 vs 206 tokens in their
  example); return meaningful names, not UUIDs.
  ([Anthropic: writing tools for agents](https://www.anthropic.com/engineering/writing-tools-for-agents))
- MCP: tool results with an `outputSchema` must match it, and should repeat the
  JSON as text. Pagination cursors are defined for list methods only, so a tool
  pages through its own arguments (`limit`/`offset` or a cursor field).
  ([MCP spec 2025-11-25: tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools),
  [pagination](https://modelcontextprotocol.io/specification/2025-11-25/server/utilities/pagination))

## Use cases

The questions an agent asks, in the order it asks them, and the tool that
should answer each in one call.

| # | Question before or during a change | Today | Target |
|---|---|---|---|
| U1 | Which files implement X? | `search_files`, `query_files` | ranked paths, no content, ≤ 50 hits |
| U2 | What breaks if I change this file? | `get_impact` | dependents first, risk, stale-index warning |
| U3 | Which tests cover it, how do I run them? | CLI `related-tests` only | in the pre-edit brief |
| U4 | Who changed it recently, and why? | `get_history` (watcher events, text diffs) | last commits: author, age, subject |
| U5 | Is it live code or dead? | `get_entity` lifecycle | in the pre-edit brief |
| U6 | Show me the relevant part of the file | `get_file_content` (whole file) | line ranges, truncation with a hint |
| U7 | Give me a starting pack for a task | `build_context` | within budget, no repeated paths |
| U8 | What changed since I last looked? | `query_history_events` | paged events since a time |

U2–U5 are asked together before every edit. Today they take four calls
(`get_entity`, `get_impact`, `get_history`, CLI `related-tests`); one
`prepare_edit` call should answer them.

## Metrics

Measured with `tools/mcp_cost.py` (one MCP session, median of runs after a
warm-up call; tokens ≈ bytes / 4):

- **Tokens per answer** for each use case: bytes of text content the model reads.
- **Calls per question**: tool calls to answer U2–U5 for one file.
- **Latency**: median milliseconds per call, warm session.
- **Correctness signals**: dependents found vs `grep` for the module name;
  stale-index warnings when the disk differs from the index.

### Baseline (main at f5dc692, 2026-12-18)

Organon's own repo (130 files), debug build, 6-core pod, warm session:

| Call | ms | bytes | ≈ tokens |
|---|---:|---:|---:|
| `get_entity` graph.rs | 4 | 501 | 125 |
| `get_impact` graph.rs | 6 | 400 | 100 |
| `get_history` graph.rs | 4 | 438 | 109 |
| `get_file_content` graph.rs (1940 lines) | 74 | 33 468 | 8 367 |
| `search_files` fts | 9 | 309 | 77 |
| `search_files` hybrid | 6 508 | 1 323 | 330 |
| `build_context` query | 4 020 | 11 994 | 2 998 |
| `build_context` seed path | 4 558 | 13 801 | 3 450 |
| `graph_stats` | 75 | 234 | 58 |

Findings:

1. Every vector search starts a new Python process and loads the embedding
   model: 4–6.5 s per call. A long-lived worker should bring this under 100 ms.
2. `get_file_content` returns whole files (8k tokens for graph.rs) and starts
   Python even for plain text. Agents need line ranges (SWE-agent's 100-line
   window).
3. Rust `use crate::…` imports are not in the relation graph (only `mod`
   edges), so `get_impact` on `graph.rs` reports 1 dependent while 20 files
   reference `graph::` (`grep -rl`).
4. Pre-edit questions take four calls; the CLI already has `related-tests` and
   `plan`, but MCP clients cannot reach them.

Follow-up PRs report their numbers against this table.

### After the first round of PRs (same repo and setup)

Each row was measured on its PR's branch; see the PR for details.

| Call | Before | After | PR |
|---|---|---|---|
| `search_files` hybrid | 6 508 ms | 801 ms (≈100 ms warm on a compacted index) | #252, #253 |
| `build_context` query | 4 020 ms, 11 994 B | 1 279 ms (#252); 8 409 B (#264) | #252, #264 |
| `build_context` seed path | 13 801 B | 9 196 B | #264 |
| `get_file_content` graph.rs | 74 ms, 33 468 B, silent cut at 32k chars | 5 ms, 21 125 B with `next_start_line`; a 60-line range 1 896 B | #254 |
| U2–U5 before an edit | 3–4 calls, 1 714–2 002 B | 1 `prepare_edit` call, 666–712 B | #256 |
| `get_impact` graph.rs dependents | 0 (vs 21 by `grep`) | 21 | #262 |
| `get_impact` hub file, depth 5 | unbounded | 50 per page, `has_more` | #267 |
| `query_history_events`, 1 modified event (40-line edit) | 2 919 B | 539 B; `since` + cursor | #273 |
| `search_files` fts ranking | every hit 1.0, path order | bm25 order | #274 |
| FTS rows cut at 4 000 chars | 66 of 125 | 0 (256 KB per file) | #275 |
| Vector search scoped to `crates/organon-core`, limit 10 | 5 hits | 10 hits | #276 |
| `search_files` `graph.rs` / `config.toml` (fts, hybrid) | FTS5 syntax error | results | #277 |
| fts, 3 natural-language questions | 0 hits each | relevant files | #277 |
| `get_entity` / `get_impact` / `get_history` with `crates/…/graph.rs` | "outside MCP session scope" | the file | #278 |

Indexing and watching:

| Measure | Before | After | PR |
|---|---|---|---|
| Full index, 125 files | 267.5 s | 181.3 s | #253 |
| No-op `organon index` | 1.07 s | 0.35 s | #253 |
| Vector query on the index | 517 ms | 24 ms | #253 (compaction) |
| `organon watch` warm start, 10.5k files | 20.3 s | 0.93 s | #266 |
| Cold full scan, 10.5k files (debug) | ~35 s | ~13.9 s | #272 |
| WebDAV sync with nothing changed (4 collections) | 4 PROPFIND | 1 PROPFIND | #269 |

## Benchmark: organon vs grep

`tools/agent_bench.py` answers U1–U8 (and the owner's live-agent tasks
T1–T4, C, D below) on two repositories, once with
organon's MCP tools and once with the shell commands an agent without
organon would run (`grep`, `ls`, `sed`, `git log`), and reports what each
side costs and finds:

```bash
ORGANON_HOME=/tmp/bench-home uv run --locked --group dev python tools/agent_bench.py \
  target/debug/organon . bench/tasks/organon.json --index
```

With `CARGO_TARGET_DIR` outside the repository, also set
`ORGANON_PYTHON_PROJECT=<repo>` so `--index` finds the Python layer.

- Tasks: `bench/tasks/organon.json` (this repository) and
  `bench/tasks/itsdangerous.json` (pallets/itsdangerous at a pinned commit,
  a small library with real imports and git history). Each task lists the
  organon calls, the baseline commands, the strings a correct answer
  contains (`expect`, used for recall; `re:` marks a regular expression),
  and thresholds for the organon side: `max_chars`, the characters
  returned to the agent (each one is re-sent on every later turn), and
  `max_ms`.
- Baselines are what an agent would type from the question: its words, or
  the identifiers organon's call is given (both sides know the same), over
  the whole repository (`grep -rI --exclude-dir=.git --exclude-dir=bench .`),
  not directories picked because the answer is there. Both sides are scored
  on the same facts (paths, code lines), never on organon's wording.
  `git log` uses `--first-parent -m`, which lists the files of merge commits
  too.
- Organon's characters are counted with the repository root written as `.`
  (its answers carry absolute paths; a long checkout path added ~1,000
  characters per task, so limits passed in CI and failed in a worktree).
  Returning relative paths would save agents those tokens for real.
- Search tasks use `mode: fts`, so results do not depend on the embedding
  model, and `match: item_paths`, so only paths count as hits on both sides:
  organon's returned paths, and the file part of grep's `path:line:` output
  (the repository's own docs quote the expected paths).
- Task D is the one hybrid task, with the real model. It failed recall
  until files were embedded in chunks: `crates/organon-mcp/src/lib.rs` had
  one vector of its first ~512 tokens (imports), scored 0.017 for "impact
  risk level" and fell out of the top 10. Its best chunk now ranks it 2nd.
  `match: items` counts every string in the returned items (paths,
  matching lines, symbol bodies), unescaped.
- `.organonignore` leaves `bench/tasks/` out of the index: the tasks quote
  their own queries and answers, and ranked second for them.
- A known bug is marked `xfail` with the PR that fixes it, and
  `xfail_checks` names the checks it fails (`errors`, `recall`, `chars`,
  `time`). Those are reported as `known` and do not fail the run; any other
  failing check is a `REGRESSION` and does. The run also fails once the task
  passes, so the marker is removed with the fix.
- CI: `.github/workflows/agent-bench.yml` runs both suites on PRs that touch
  `ai/`, `crates/` or the benchmark, and weekly; the tables go to the job
  summary. The thresholds are regression limits (about 1.5× the measured
  values for characters, generous for time on shared runners), not claims that
  organon beats `grep` on every task.

First run (debug build, pod, warm session; organon / baseline):

Tokens here are characters / 4.

| Repo | Task | organon tokens, ms, recall | baseline calls, tokens, recall |
|---|---|---|---|
| itsdangerous | U2 impact of `signer.py` | 207, 7 ms, 1.00 | 1, 1 617, 0.67 (misses `url_safe.py`, a transitive importer) |
| itsdangerous | U2–U5 pre-edit brief | 186, 18 ms, 1.00 (1 call) | 3, 118, 1.00 |
| itsdangerous | U7 starting pack | 927, 12 ms, 1.00 | 1, 97, 1.00 |
| organon | U2–U5 pre-edit brief for `ai/freshness.py` | 183, 22 ms, 1.00 | 3, 209, 1.00 |
| organon | U1 natural-language search | 0 hits (fixed by #284) | 1, 15, 1.00 |
| organon | U7 query with a hyphen | FTS5 error (fixed by #284) | 1, 144, 1.00 |

What it shows: organon wins where the answer needs the graph (transitive
dependents, tests and commits in one call); `grep` is cheaper for a single
keyword lookup. (These baselines searched only the directories where the
answers are; since the fairness pass below they search the whole
repository.) `build_context` returns ~3.7 KB for a 3 000-char
budget: the budget covers snippets, not the JSON around them.

### Live-agent findings (owner, 2026-12-18) and the tasks that track them

Claude Code (Sonnet 5.5, headless) with organon v1.4.66:

- When grep is available, agents never call organon (0 of 8 runs on
  mfhub): MCP tools are deferred behind ToolSearch, grep is already loaded.
- With organon forced, every task was right but costlier: 4 tasks, 1.2–5.7×
  the cost, 2.5–4× the turns. `get_impact` answered the dependency question
  in one call; everything else became `search_files` → `get_file_content`
  loops: search returns paths only, file reads came in 17–32K-char chunks,
  `explain` added 17K of previews, and every call is a turn that re-sends the
  whole context.

Tasks added for the fixes (asks A–D), all `xfail` on `main` until their PR
lands. Before (main at 61673f6, debug build):

| Task | Ask | organon calls / chars / recall | grep calls / chars / recall |
|---|---|---|---|
| T1 where risk levels are computed | A, #284 | 1 / 226 / 0.00 (paths only) | 1 / 1 969 / 1.00 |
| T2 modules importing `sensitive.py` | — | 1 / 1 498 / 1.00 | 1 / 104 / 1.00 |
| T3 trace `organon search` to Python | B | tool missing | 2 / 4 215 / 1.00 |
| T4 where `*.pem` patterns live | A | 1 / 567 / 0.75 (no lines) | 1 / 232 / 1.00 |
| C read one function of `lib.rs` | C | 1 / 20 890 / 0.00 | 1 / 1 911 / 1.00 |
| D hybrid search, `explain: true` | D | 1 / 8 322 / 1.00 | — |

### Fair baselines (owner review item 9, 2026-12-18)

The grep baselines had answers built in: they searched only the directories
or file types the answer is in, and U8 and D expected organon's own words
(`created`, `reasons`), so grep scored 0 by construction. Now the baselines
use the question's words over the whole repository, and both sides are
scored on the same facts. U8 expects a changed file path; D expects the two
files that compute risk levels.

Baselines before → after (calls / chars / recall; main at a93a587, debug
build). Organon's numbers do not change.

| Repo | Task | before | after |
|---|---|---|---|
| organon | U1 bm25 relevance | 1 / 63 / 1.00 | 1 / 214 / 1.00 |
| organon | U2 impact of `ai/freshness.py` | 1 / 692 / 1.00 | 1 / 9 092 / 1.00 |
| organon | U7 refresh budget | 1 / 577 / 1.00 | 1 / 21 456 / 1.00 |
| organon | U8 what changed | 2 / 351 / 0.00 | 2 / 640 / 1.00 |
| organon | T1 risk levels | 1 / 1 969 / 1.00 | 1 / 2 326 / 1.00 |
| organon | T2 importers of `sensitive.py` | 1 / 104 / 1.00 | 1 / 248 / 1.00 |
| organon | T3 CLI → bridge | 2 / 4 215 / 1.00 | 2 / 7 117 / 1.00 |
| organon | C get_impact | 1 / 1 911 / 1.00 | 1 / 6 066 / 1.00 |
| organon | D hybrid + explain | 1 / 133 / 0.00 | 1 / 661 / 1.00 |
| itsdangerous | U1 signature expiry | 1 / 50 / 1.00 | 1 / 173 / 1.00 |
| itsdangerous | U2 impact of `signer.py` | 1 / 6 469 / 0.67 | 1 / 17 095 / 0.67 |
| itsdangerous | U8 what changed | 2 / 403 / 0.00 | 2 / 857 / 1.00 |

grep still wins on single-keyword lookups (U1, T2, T4) and still misses
transitive dependents (itsdangerous U2: `url_safe.py` reaches `signer.py`
only through `serializer.py`).


### Live-agent re-run after asks A–C (2026-12-19)

The owner's ask: once A–C were merged, re-run organon against grep with the
same facts and the same agent model. `tools/live_bench.py` runs Claude Code
headless (`claude -p`, Sonnet 5.5, `--setting-sources project`, a strict
MCP config per arm) on T1–T4 in a copy of `main` at 3e8b177. The copy has
`bench/` and the two docs that quote the answers removed, and is indexed
with `main`'s indexer. Each task runs 3 times per arm. An answer is scored on
the files and functions it names (the regexes in the script). Arms:

- **grep:** no MCP server.
- **main:** organon on `main`, with grep still available.
- **instr:** the same, plus #312's routing instructions.
- **forced:** organon (#312) with Bash, Grep and Glob disallowed; Read is
  allowed. This matches the owner's earlier "organon forced" runs.

The total cost for 48 runs was $2.04.

| Arm | runs | recall | turns | input tokens | output tokens | cost $ | runs calling organon |
|---|---|---|---|---|---|---|---|
| grep | 12 | 1.00 | 3.6 | 85,939 | 809 | 0.038 | 0/12 |
| main | 12 | 0.96 | 3.4 | 81,877 | 807 | 0.032 | 0/12 |
| instr | 12 | 1.00 | 3.2 | 78,441 | 780 | 0.033 | 0/12 |
| forced | 12 | 0.92 | 3.3 | 69,155 | 672 | 0.067 | 12/12 |

| Task | grep | main | instr | forced |
|---|---|---|---|---|
| T1 | 1.00 / 4.7 / $0.043 | 0.83 / 3.7 / $0.034 | 1.00 / 3.0 / $0.029 | 1.00 / 3.7 / $0.073 |
| T2 | 1.00 / 2.3 / $0.026 | 1.00 / 2.0 / $0.017 | 1.00 / 2.0 / $0.022 | 1.00 / 4.0 / $0.060 |
| T3 | 1.00 / 4.3 / $0.051 | 1.00 / 4.7 / $0.049 | 1.00 / 4.3 / $0.048 | 0.67 / 3.3 / $0.079 |
| T4 | 1.00 / 3.0 / $0.031 | 1.00 / 3.3 / $0.029 | 1.00 / 3.7 / $0.032 | 1.00 / 2.3 / $0.056 |

Cells in the second table are recall / turns / cost. Input tokens include
cache reads and writes.

What it shows:

- **When grep is available, agents never call organon:** 0 of 36 runs,
  including all 12 with #312's instructions in the system prompt. For these
  lookups grep answers in 1–4 calls, so the agent has no reason to look
  further. The instructions alone do not change that.
- **Correctness:** forced organon scores 0.92. Two of the three T3 runs
  traced the CLI to `ai.bridge` but did not name the Python handler
  `search_fresh`.
- **A–C cut the forced cost sharply.** In the owner's earlier forced run, T1
  cost $0.34 and took 17 turns, against $0.06 and 4 turns for grep. Now it
  costs $0.073 and takes 3.7 turns, against $0.043 and 4.7 turns. The
  setups differ (the owner's runs used another checkout and harness), so
  read this as direction, not an exact ratio.
- **Forced is still ~1.8× grep's cost with fewer turns, because of cache
  writes.** One forced T2 run wrote 7,233 cache tokens against 1,927 for
  grep; at 1-hour caching a written token costs about 20× a read one. The
  extra writes come from organon's tool schemas, which ToolSearch loads
  mid-session (the 18 tools total 44.7k characters of JSON, 31k of it
  `outputSchema`; whether the client sends `outputSchema` to the model is
  unverified). Two of the 12 forced runs also started a subagent.

Next, in order: smaller tool schemas (they are paid on every session that
loads them), and live tasks where grep is weak (transitive dependents, tests
for a file, history), which these four lookups do not cover.

### Live run with the core tools loaded upfront (2026-12-22)

Results, arms and caveats: [benchmarks/README.md](benchmarks/README.md).
With `get_impact`, `find_symbol`, `search_files`, `get_file_content` and
`prepare_edit` marked `anthropic/alwaysLoad`, agents with grep available
called organon in 9 of 12 runs (10/12 with the CLAUDE.md rule in
[adoption.md](adoption.md)), at about grep's cost; on the transitive task
T5 organon found all six test files, grep four.

