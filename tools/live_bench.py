"""Live-agent benchmark: Claude Code headless on fixed tasks, with and without organon.

    uv run --no-project python tools/live_bench.py <out.jsonl> <arms> [repeats] [tasks]
    uv run --no-project python tools/live_bench.py summary <out.jsonl>

Arms (comma-separated, see ``ARMS``):

- ``grep``: no MCP server.
- ``main``, ``instr``: organon over MCP with every tool deferred (Claude
  Code's default), grep available; two binaries to compare (e.g. main and a
  branch).
- ``forced``: ``instr``'s binary; Bash, Grep and Glob disallowed, Read allowed.
- ``load``: ``--tools core`` with ``alwaysLoad`` (docs/adoption.md step 1).
- ``adopt``: ``load`` plus the CLAUDE.md rule from docs/adoption.md (step 2),
  appended to the CLAUDE.md of a second repository copy.
- ``meta``: ``LIVE_META``'s binary with Claude Code's default config (no
  ``--tools``, no ``alwaysLoad``): the core tools load upfront because the
  server marks them ``anthropic/alwaysLoad``, the rest stay deferred.

Every arm gets the same model, prompt and repository contents. Answers are
scored on the files and functions they name.

Environment:
    LIVE_REPO      git repository copy the agents work in, with the
                   ``ANSWER_PATHS`` deleted and the deletion committed
                   (checked before every run).
    LIVE_HOME      ORGANON_HOME with that copy indexed
    LIVE_MAIN, LIVE_INSTR   organon binaries for the deferred arms
    LIVE_CORE      organon binary with ``--tools`` for ``load`` and ``adopt``
                   (default: LIVE_INSTR)
    LIVE_META      organon binary for ``meta`` (default: LIVE_CORE)
    LIVE_TASKS     JSON file with tasks and answer paths for another
                   repository (see ``load_tasks``); default: the T1-T6 below
    LIVE_PYTHON_PROJECT  organon checkout for the MCP server's Python layer
                   (default: LIVE_REPO, which is right for a copy of organon)
    LIVE_MODEL     model (default claude-sonnet-5-5, as in the owner's runs)

The ``adopt`` copy is ``LIVE_REPO`` + ``-adopt``: on first use it is made
with ``git worktree add`` (``LIVE_REPO`` must be a git repository), gets the
rule, and is indexed into ``LIVE_HOME`` (needs ``ORGANON_PYTHON_PROJECT``).

Costs real money: about $0.04 per run (48 runs: $2.04 on 2026-12-19).
"""

import json
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

REPO = Path(os.environ.get("LIVE_REPO", "/workspace/bench-live/organon"))
HOME = os.environ.get("LIVE_HOME", "/workspace/bench-live/home")
MODEL = os.environ.get("LIVE_MODEL", "claude-sonnet-5-5")
# organon's Python layer for the MCP server; default: the repository copy
# itself (right when the agents work in a copy of organon).
PYTHON_PROJECT = os.environ.get("LIVE_PYTHON_PROJECT")
ADOPTION_DOC = Path(__file__).resolve().parent.parent / "docs" / "adoption.md"


INSTR = "/workspace/bench-live/organon-instr"
# Files in this repository that contain the tasks' answers.
ANSWER_PATHS = (
    "bench",
    "tools/live_bench.py",
    "tools/agent_bench.py",
    "docs/agent-use-cases.md",
    "docs/benchmarks",
    "docs/progress.md",
)


@dataclass(frozen=True)
class Arm:
    """How one benchmark arm runs Claude Code."""

    binary_envs: tuple[str, ...] = ()
    """Variables naming the organon binary, first set one wins; empty: no MCP server."""
    default_binary: str = INSTR
    tools: str | None = None
    """``organon mcp --tools`` value, or ``None`` for every tool."""
    always_load: bool = False
    """Claude Code ``alwaysLoad``: tool schemas in context from turn one."""
    no_grep: bool = False
    """Disallow Bash, Grep and Glob."""
    adoption_rule: bool = False
    """Run in the copy whose CLAUDE.md has the docs/adoption.md rule."""

    def binary(self) -> str:
        """The organon binary for this arm."""
        for name in self.binary_envs:
            if name in os.environ:
                return os.environ[name]
        return self.default_binary


ARMS = {
    "grep": Arm(),
    "main": Arm(("LIVE_MAIN",), "/workspace/bench-live/organon-main"),
    "instr": Arm(("LIVE_INSTR",)),
    "forced": Arm(("LIVE_INSTR",), no_grep=True),
    "load": Arm(("LIVE_CORE", "LIVE_INSTR"), tools="core", always_load=True),
    "adopt": Arm(("LIVE_CORE", "LIVE_INSTR"), tools="core", always_load=True, adoption_rule=True),
    "meta": Arm(("LIVE_META", "LIVE_CORE", "LIVE_INSTR")),
}


def check_no_answers(repo: Path) -> None:
    """Fail if ``repo`` still has a file from ``ANSWER_PATHS``."""
    left = [path for path in ANSWER_PATHS if (repo / path).exists()]
    if left:
        raise SystemExit(f"{repo} contains answers, delete and commit: {', '.join(left)}")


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
    # T5, T6: added 2026-12-22. T5 is transitive (tests import modules that
    # import the file), which grep answers one level per search; T6 is a
    # symbol lookup with its callers.
    "T5": (
        (
            "Which test files exercise ai/common/sensitive.py, directly or through "
            "modules that import it?"
        ),
        [
            r"test_sensitive\.py",
            r"test_indexer\.py",
            r"test_freshness\.py",
            r"test_embeddings\.py",
            r"test_extractor\.py",
            r"test_bridge_worker\.py",
        ],
    ),
    "T6": (
        "Where is fts_relevance defined, what does it compute, and where is it called?",
        [r"graph\.rs", r"search\.rs", r"organon-mcp/src/lib\.rs|organon-mcp\S*\s.{0,40}\blib\.rs"],
    ),
}


def load_tasks(path: Path) -> tuple[dict[str, tuple[str, list[str]]], tuple[str, ...]]:
    """Tasks and answer paths from a JSON file (``LIVE_TASKS``), for another repository.

    Format: ``{"answer_paths": [...], "tasks": {"T1": {"question": ...,
    "expect": [regex, ...]}}}``. ``answer_paths`` are files in that
    repository that quote the answers (often none).
    """
    data = json.loads(path.read_text())
    tasks = {name: (t["question"], list(t["expect"])) for name, t in data["tasks"].items()}
    return tasks, tuple(data.get("answer_paths", ()))


if os.environ.get("LIVE_TASKS"):
    TASKS, ANSWER_PATHS = load_tasks(Path(os.environ["LIVE_TASKS"]))

SUFFIX = " Answer briefly, naming the files (and functions) involved. Do not modify any files."


def adoption_rule() -> str:
    """The CLAUDE.md rule between the adoption-snippet markers in docs/adoption.md."""
    text = ADOPTION_DOC.read_text()
    block = text.split("<!-- adoption-snippet:start -->")[1]
    block = block.split("<!-- adoption-snippet:end -->")[0]
    return block.strip().removeprefix("```markdown").removesuffix("```").strip()


def adopt_repo(binary: str) -> Path:
    """A worktree of ``REPO`` whose CLAUDE.md ends with the adoption rule,
    indexed into ``HOME`` on first use."""
    copy = REPO.with_name(REPO.name + "-adopt")
    if not copy.exists():
        from agent_bench import index_repo  # tools/ is on sys.path when run as a script

        subprocess.run(
            ["git", "-C", str(REPO), "worktree", "add", "--detach", str(copy)], check=True
        )
        claude_md = copy / "CLAUDE.md"
        before = claude_md.read_text() + "\n" if claude_md.exists() else ""
        claude_md.write_text(before + adoption_rule() + "\n")
        os.environ["ORGANON_HOME"] = HOME
        try:
            index_repo(binary, copy)
        except BaseException:
            # Next run must not reuse an unindexed copy.
            subprocess.run(
                ["git", "-C", str(REPO), "worktree", "remove", "--force", str(copy)], check=False
            )
            raise
    return copy


def mcp_config(arm: Arm, repo: Path) -> str:
    """The ``--mcp-config`` JSON for an arm."""
    if not arm.binary_envs:
        return json.dumps({"mcpServers": {}})
    server: dict = {
        "command": arm.binary(),
        "args": ["mcp", "--scope", "."] + (["--tools", arm.tools] if arm.tools else []),
        "env": {"ORGANON_HOME": HOME, "ORGANON_PYTHON_PROJECT": PYTHON_PROJECT or str(repo)},
    }
    if arm.always_load:
        server["alwaysLoad"] = True
    return json.dumps({"mcpServers": {"organon": server}})


def run(arm_name: str, task: str) -> dict:
    """Run one task in one arm; returns the scored result row."""
    arm = ARMS[arm_name]
    repo = adopt_repo(arm.binary()) if arm.adoption_rule else REPO
    check_no_answers(repo)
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
        mcp_config(arm, repo),
        "--permission-mode",
        "bypassPermissions",
        "--no-session-persistence",
        "--max-budget-usd",
        "2",
    ]
    if arm.no_grep:
        cmd += ["--disallowedTools", "Bash", "Grep", "Glob"]
    started = time.monotonic()
    proc = subprocess.run(
        cmd,
        check=False,
        cwd=repo,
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
        "arm": arm_name,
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
