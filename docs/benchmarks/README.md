# Live-agent benchmarks

Real agents (Claude Code headless) on fixed discovery tasks in a copy of
this repository, with and without organon. Harness: `tools/live_bench.py`;
how to get agents to use organon: [../adoption.md](../adoption.md).
Earlier runs (2026-12-18, 2026-12-19) are in
[../agent-use-cases.md](../agent-use-cases.md).

## 2026-12-22: tools loaded upfront, CLAUDE.md rule

Setup: `claude -p` 2.1.348, Sonnet 5.5, `--setting-sources project`, a
strict MCP config per arm, T1–T6 × 2 runs per arm. The repository copy is
`main` at 378886d with the answer files (`ANSWER_PATHS` in the script)
deleted, indexed with the branch's indexer (head-only embeddings, no #313).
60 runs, $2.21 in total. Raw rows: [live-2026-12-22.jsonl](live-2026-12-22.jsonl).

Tasks: T1–T4 as before (lookups grep answers in 1–4 calls). New:

- **T5** (transitive): which test files exercise `ai/common/sensitive.py`,
  directly or through modules that import it? Six files; four of them only
  through `indexer.py`, `freshness.py`, `store.py`, `extract.py` or
  `bridge.py`.
- **T6** (symbol): where is `fts_relevance` defined, what does it compute,
  and where is it called?

Arms (all with grep available):

| Arm | organon setup |
|---|---|
| grep | no MCP server |
| instr | every tool deferred (Claude Code's default before this change); new descriptions |
| meta | default config, plain `organon mcp`; the five core tools carry `anthropic/alwaysLoad`, the rest are deferred |
| load | `--tools core` with server `"alwaysLoad": true` |
| adopt | `load` plus the CLAUDE.md rule from adoption.md |

| Arm | runs | recall | turns | input tokens | output tokens | cost $ | runs calling organon |
|---|---|---|---|---|---|---|---|
| grep | 12 | 0.94 | 3.1 | 69,534 | 751 | 0.039 | 0/12 |
| instr | 12 | 1.00 | 3.7 | 78,348 | 824 | 0.037 | 2/12 |
| meta | 12 | 1.00 | 3.6 | 77,475 | 748 | 0.035 | 9/12 |
| load | 12 | 1.00 | 3.7 | 81,628 | 701 | 0.038 | 8/12 |
| adopt | 12 | 0.94 | 3.0 | 64,140 | 661 | 0.035 | 10/12 |

Per task, recall / turns / cost:

| Task | grep | instr | meta | load | adopt |
|---|---|---|---|---|---|
| T1 | 1.00 / 3.0 / $0.042 | 1.00 / 4.0 / $0.038 | 1.00 / 4.5 / $0.044 | 1.00 / 5.5 / $0.055 | 1.00 / 2.5 / $0.040 |
| T2 | 1.00 / 2.5 / $0.034 | 1.00 / 3.0 / $0.031 | 1.00 / 3.0 / $0.031 | 1.00 / 3.0 / $0.034 | 1.00 / 3.0 / $0.039 |
| T3 | 1.00 / 4.0 / $0.049 | 1.00 / 4.0 / $0.054 | 1.00 / 5.0 / $0.057 | 1.00 / 5.0 / $0.059 | 0.67 / 3.5 / $0.049 |
| T4 | 1.00 / 3.0 / $0.035 | 1.00 / 3.0 / $0.031 | 1.00 / 3.0 / $0.033 | 1.00 / 3.0 / $0.039 | 1.00 / 3.0 / $0.039 |
| T5 | 0.67 / 3.0 / $0.044 | 1.00 / 5.0 / $0.042 | 1.00 / 3.0 / $0.025 | 1.00 / 2.5 / $0.029 | 1.00 / 3.0 / $0.032 |
| T6 | 1.00 / 3.0 / $0.030 | 1.00 / 3.0 / $0.026 | 1.00 / 3.0 / $0.022 | 1.00 / 3.0 / $0.011 | 1.00 / 3.0 / $0.011 |

What it shows:

- **Deferral was the blocker.** With the core tools in context from turn
  one, agents call organon in 8–10 of 12 runs, against 0/12 (grep only) and
  2/12 with every tool deferred. Before this change it was 0 of 36 runs
  with grep available (2026-12-19).
- **Out of the box is enough.** `meta` (plain `organon mcp`, no client
  config) gets 9/12; the CLAUDE.md rule adds a little (10/12) and the
  fewest turns (3.0).
- **Organon now wins where grep is weak.** T5 (transitive tests): every
  organon run called `get_impact` (even `instr`, through ToolSearch: its
  only 2 organon runs) and found all six files; both grep runs missed `test_embeddings.py` and `test_bridge_worker.py`, which
  reach the module through an importer (recall 0.67). T6 (symbol with its
  callers): `find_symbol` runs cost $0.011–0.022 against $0.030 for grep.
- **Cost is about even overall**: $0.035–0.038 per run against $0.039 for
  grep. Loading the five core tools upfront did not raise cost measurably;
  forced organon on 2026-12-19 cost 1.8× grep, mostly from loading tool
  schemas mid-session.
- **Where organon still loses:** T3 (trace a call from the CLI to the
  Python bridge) is a reading task; both `adopt` runs answered from
  `search_files` hits without reading the bodies and missed the Python
  handler `search_fresh` (recall 0.67). T1 took more turns in `meta` and `load`.

Caveats: 2 runs per cell, so per-task differences of a turn or a cent are
noise. The `meta` arm ran after the others, in a second invocation; prompt
caching across runs within an arm favours the later runs of each arm
equally. Scoring is by regex on the named files and functions, not by a
judge.

Reproduce (about $0.04 per run):

```bash
# a copy of the repo with ANSWER_PATHS deleted and committed, indexed into $LIVE_HOME
LIVE_REPO=... LIVE_HOME=... LIVE_INSTR=<old binary> LIVE_CORE=<new binary> \
  LIVE_META=<new binary> ORGANON_PYTHON_PROJECT=<organon repo> \
  uv run --no-project python tools/live_bench.py out.jsonl grep,instr,meta,load,adopt 2
uv run --no-project python tools/live_bench.py summary out.jsonl
```

## 2026-12-23: mfhub

The same harness on a different repository: mfhub, the owner's private
Python service (a gateway over dbt MetricFlow), 197 tracked files, mostly
Python (108 `.py`), with a Python client package beside the server.

Setup: `claude -p` 2.1.348, Sonnet 5.5, `--setting-sources project`. The
organon binary and Python layer come from a local merge of #316's head with
#313 (chunked embeddings, lockfiles not embedded). The merge was not pushed.
The copy is mfhub at 5b4dd86 (`git archive`, so only committed files) with
an `.organonignore` for `node_modules/`, `build/`, `dist/`, `.venv/` and
lockfiles. No mfhub file quotes the tasks, so no answer paths were deleted.

Index: graph scan 2 s, `organon index` 160 s on the Paseo pod (2 shared
CPUs). 172 files embedded as 1,286 chunks (23 skipped: no text or
ignored, 1 sensitive). The vector store is 5.0 MB and `ORGANON_HOME` is
8.2 MB in total. The `adopt` copy was indexed a second time.

Tasks, mirroring T1–T6. The expected files were derived from the code
before the runs (an import graph built with Python 3.14's `ast`, plus
grep). The task file and the raw answers are not in this public
repository because mfhub is private.

| Task | Kind | Expected files |
|---|---|---|
| T1 | lookup: where API keys are hashed and checked | 2 |
| T2 | lookup: non-test modules importing one core module | 4 |
| T3 | trace: Python client call → REST route → service → MetricFlow backend | 4 |
| T4 | config: one setting's definition, default, example config and use | 4 |
| T5 | tests importing a UI module directly or through its importer (2 levels) | 3 |
| T6 | symbol: one function's definition and its 3 callers | 4 |

Arms: `grep` (no MCP server), `meta` (plain `organon mcp`, core tools
`anthropic/alwaysLoad`), `adopt` (`--tools core` + `alwaysLoad` + the
CLAUDE.md rule). 6 tasks × 2 runs per arm, 36 runs, $1.94, plus one $0.15
smoke run. Rows without answer text:
[live-2026-12-23-mfhub.jsonl](live-2026-12-23-mfhub.jsonl).

| Arm | runs | recall | turns | input tokens | output tokens | cost $ | runs calling organon |
|---|---|---|---|---|---|---|---|
| grep | 12 | 1.00 | 2.8 | 85,462 | 789 | 0.054 | 0/12 |
| meta | 12 | 1.00 | 3.2 | 85,242 | 770 | 0.051 | 10/12 |
| adopt | 12 | 1.00 | 3.1 | 94,593 | 739 | 0.056 | 10/12 |

Per task, recall / turns / cost:

| Task | grep | meta | adopt |
|---|---|---|---|
| T1 | 1.00 / 2.0 / $0.050 | 1.00 / 2.5 / $0.052 | 1.00 / 2.0 / $0.048 |
| T2 | 1.00 / 3.0 / $0.055 | 1.00 / 3.0 / $0.048 | 1.00 / 3.0 / $0.052 |
| T3 | 1.00 / 3.5 / $0.062 | 1.00 / 4.0 / $0.069 | 1.00 / 5.0 / $0.075 |
| T4 | 1.00 / 3.0 / $0.053 | 1.00 / 3.0 / $0.058 | 1.00 / 2.5 / $0.052 |
| T5 | 1.00 / 2.5 / $0.054 | 1.00 / 4.0 / $0.062 | 1.00 / 3.0 / $0.060 |
| T6 | 1.00 / 2.5 / $0.052 | 1.00 / 3.0 / $0.017 | 1.00 / 3.0 / $0.051 |

What it shows:

- **Adoption carries over.** Agents called organon in 10 of 12 runs in
  both organon arms, on a repository organon was not tuned for. Every run
  except T4 (a config lookup, where all arms used only grep) used
  `find_symbol` or `get_impact`.
- **No accuracy or cost gain here.** Every arm scored recall 1.00 on every
  task, and organon cost the same as grep ($0.051–0.056 per run) with
  about 0.3 more turns. mfhub is small (172 indexed files) and its tasks
  are ones grep answers in 1–2 searches. The two-level T5 was in reach of
  grep too. Full transitive questions were not usable as tasks: through
  `mfhub.main` and `conftest`, almost every test reaches almost every
  module.
- **Organon cost more on the trace (T3):** 4–5 turns against 3.5. Agents
  used `find_symbol` and then grep anyway.

Caveats:

- Two runs per cell.
- The second repeat ran against a warm prompt cache: $0.086 per run in the
  first repeat, $0.022 in the second, equally for all arms. The first T6
  `meta` run's $0.017 is mostly that cache.
- The second repeat ran one task at a time to stay inside the $3 budget,
  so its order was T6, T5, T3, T2, T1, T4.
- Scoring is by regex on file names.
