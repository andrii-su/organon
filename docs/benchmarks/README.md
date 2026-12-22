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
