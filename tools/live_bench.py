"""Live-agent benchmark: Claude Code headless on T1-T4, with and without organon.

    uv run --no-project python tools/live_bench.py <out.jsonl> <arms> [repeats] [tasks]
    uv run --no-project python tools/live_bench.py summary <out.jsonl>

Arms (comma-separated): ``grep`` (no MCP server), ``main`` and ``instr``
(organon over MCP, grep still available; two binaries to compare, e.g. main
and a branch), ``forced`` (organon with ``instr``'s binary; Bash, Grep and
Glob disallowed, Read allowed). Every arm gets the same model, prompt and
repository copy. Answers are scored on the files and functions they name.

Environment:
    LIVE_REPO      repository copy the agents work in. Delete bench/,
                   docs/agent-use-cases.md and docs/progress.md from it:
                   they contain the answers.
    LIVE_HOME      ORGANON_HOME with that copy indexed
    LIVE_MAIN, LIVE_INSTR   organon binaries for the two organon arms
    LIVE_MODEL     model (default claude-sonnet-5-5, as in the owner's runs)

Costs real money: about $0.04 per run (48 runs: $2.04 on 2026-12-19).
"""

import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(os.environ.get("LIVE_REPO", "/workspace/bench-live/organon"))
HOME = os.environ.get("LIVE_HOME", "/workspace/bench-live/home")
MODEL = os.environ.get("LIVE_MODEL", "claude-sonnet-5-5")
BINARIES = {
    "main": os.environ.get("LIVE_MAIN", "/workspace/bench-live/organon-main"),
    "instr": os.environ.get("LIVE_INSTR", "/workspace/bench-live/organon-instr"),
}
BINARIES["forced"] = BINARIES["instr"]

TASKS = {
    "T1": (
        "Where are impact risk levels computed? (CLI and MCP)",
        [r"graph_cmds\.rs", r"organon-mcp/src/lib\.rs|organon-mcp\S*\s.{0,40}\blib\.rs"],
    ),
    "T2": (
        "Which non-test modules depend on ai/common/sensitive.py?",
        [
            r"indexer\.py",
            r"freshness\.py",
            r"embeddings/store\.py|\bstore\.py",
            r"extract(or/extract)?\.py",
        ],
    ),
    "T3": (
        "Trace organon search from the Rust CLI to the Python bridge",
        [r"search_entities", r"ai\.bridge|bridge\.py", r"search_fresh"],
    ),
    "T4": (
        "Where are sensitive patterns like *.pem defined (Python, Rust, shared fixture)?",
        [r"sensitive\.py", r"sensitive\.rs", r"sensitive_cases\.txt"],
    ),
}
SUFFIX = " Answer briefly, naming the files (and functions) involved. Do not modify any files."


def mcp_config(arm: str) -> str:
    if arm == "grep":
        return json.dumps({"mcpServers": {}})
    return json.dumps(
        {
            "mcpServers": {
                "organon": {
                    "command": BINARIES[arm],
                    "args": ["mcp", "--scope", "."],
                    "env": {"ORGANON_HOME": HOME, "ORGANON_PYTHON_PROJECT": str(REPO)},
                }
            }
        }
    )


def run(arm: str, task: str) -> dict:
    question, expect = TASKS[task]
    cmd = [
        "claude",
        "-p",
        question + SUFFIX,
        "--model",
        MODEL,
        "--output-format",
        "stream-json",
        "--verbose",
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--mcp-config",
        mcp_config(arm),
        "--permission-mode",
        "bypassPermissions",
        "--no-session-persistence",
        "--max-budget-usd",
        "2",
    ]
    if arm == "forced":
        cmd += ["--disallowedTools", "Bash", "Grep", "Glob"]
    started = time.monotonic()
    proc = subprocess.run(
        cmd,
        check=False,
        cwd=REPO,
        capture_output=True,
        text=True,
        timeout=900,
        stdin=subprocess.DEVNULL,
    )
    tools: dict[str, int] = {}
    final: dict = {}
    for line in proc.stdout.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("type") == "assistant":
            for block in event["message"].get("content", []):
                if block.get("type") == "tool_use":
                    tools[block["name"]] = tools.get(block["name"], 0) + 1
        elif event.get("type") == "result":
            final = event
    answer = final.get("result") or ""
    hits = [bool(re.search(p, answer)) for p in expect]
    usage = final.get("usage") or {}
    return {
        "arm": arm,
        "task": task,
        "recall": sum(hits) / len(hits),
        "hits": hits,
        "turns": final.get("num_turns"),
        "cost_usd": final.get("total_cost_usd"),
        "input_tokens": usage.get("input_tokens", 0)
        + usage.get("cache_read_input_tokens", 0)
        + usage.get("cache_creation_input_tokens", 0),
        "output_tokens": usage.get("output_tokens", 0),
        # Cache writes cost ~20x cache reads: tool schemas loaded mid-session
        # (ToolSearch) are written, so they explain most cost differences.
        "cache_write_tokens": usage.get("cache_creation_input_tokens", 0),
        "seconds": round(time.monotonic() - started, 1),
        "tools": tools,
        "error": None if final else (proc.stderr[-500:] or "no result event"),
        "answer": answer,
    }


def summary(path: Path) -> str:
    """Markdown tables: per arm (means over runs), then per task."""
    rows = [json.loads(line) for line in path.open()]
    arms = list(dict.fromkeys(r["arm"] for r in rows))
    tasks = list(dict.fromkeys(r["task"] for r in rows))

    def mean(rs: list[dict], key: str) -> float:
        return sum(r[key] for r in rs) / len(rs)

    lines = [
        "| Arm | runs | recall | turns | input tokens | output tokens | cost $ | runs calling organon |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for arm in arms:
        rs = [r for r in rows if r["arm"] == arm]
        used = sum(1 for r in rs if any(k.startswith("mcp__organon") for k in r["tools"]))
        lines.append(
            f"| {arm} | {len(rs)} | {mean(rs, 'recall'):.2f} | {mean(rs, 'turns'):.1f} "
            f"| {mean(rs, 'input_tokens'):,.0f} | {mean(rs, 'output_tokens'):,.0f} "
            f"| {mean(rs, 'cost_usd'):.3f} | {used}/{len(rs)} |"
        )
    lines += ["", "| Task | " + " | ".join(arms) + " |", "|---|" + "---|" * len(arms)]
    for task in tasks:
        cells = []
        for arm in arms:
            rs = [r for r in rows if r["arm"] == arm and r["task"] == task]
            cells.append(
                f"{mean(rs, 'recall'):.2f} / {mean(rs, 'turns'):.1f} / ${mean(rs, 'cost_usd'):.3f}"
            )
        lines.append(f"| {task} | " + " | ".join(cells) + " |")
    return "\n".join(lines)


def main() -> None:
    if sys.argv[1] == "summary":
        print(summary(Path(sys.argv[2])))
        return
    out, arms = Path(sys.argv[1]), sys.argv[2].split(",")
    repeats = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    tasks = sys.argv[4].split(",") if len(sys.argv) > 4 else list(TASKS)
    with out.open("a") as f:
        for _ in range(repeats):
            for task in tasks:
                for arm in arms:
                    row = run(arm, task)
                    f.write(json.dumps(row) + "\n")
                    f.flush()
                    print(
                        arm,
                        task,
                        row["recall"],
                        row["turns"],
                        row["cost_usd"],
                        row["tools"],
                        row["error"],
                        flush=True,
                    )


if __name__ == "__main__":
    main()
