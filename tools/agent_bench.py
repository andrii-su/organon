"""Agent benchmark: organon MCP calls vs a grep/git baseline, per use case.

Usage:
    uv run python tools/agent_bench.py <organon-binary> <repo> <tasks.json>
        [--repeat N] [--json out.json] [--no-check] [--index]

`tasks.json` (see bench/tasks/) describes one repository:

    {"repo": "name", "tasks": [{
        "id": "U2", "question": "What breaks if I change signer.py?",
        "organon": [{"name": "get_impact", "arguments": {"path": "..."}}],
        "baseline": ["grep -rl 'from .signer' src tests"],
        "expect": ["src/itsdangerous/timed.py"],
        "max_chars": 1600, "max_ms": 2000,
        "match": "item_paths",
        "xfail": "optional: why this task is known to fail",
        "xfail_checks": ["recall"]}]}

For each task the organon calls run in one MCP session (as an agent would:
warm-up round first, then the median of `--repeat` rounds) and the baseline
shell commands run in the repository. Both report the text an agent would
read (characters; ~4 per token), wall time, and recall: the share of `expect`
strings found in the output. With `"match": "item_paths"` (for search and
context tools) only paths count on both sides: organon's `items[].path`
values and the file part of grep's `path:line:text` lines, so a path quoted
in a snippet, a relation or a matching line is not a hit.

Baselines are what an agent would type from the question: its words (or the
identifiers organon's call is given, so both sides know the same), over the
whole repository (`grep -rI --exclude-dir=.git --exclude-dir=bench .`; the
task files quote their own answers), not directories picked because the
answer is there. Both sides are scored on the same `expect` facts (paths,
code lines), never on one side's wording. The
repository must already be indexed (with `ORGANON_HOME` pointing at that
index), or pass `--index`.

Checks (exit 1 unless --no-check): organon recall must be complete, and
organon characters and time must stay within the task's `max_chars` and
`max_ms`. These are regression thresholds, not claims that organon beats the
baseline on every task; the table shows both side by side. A task with
`xfail` (a known bug, with the PR that fixes it) lists in `xfail_checks` the
checks it is known to fail (`errors`, `recall`, `chars`, `time`). Those are
reported as `known` and do not fail the run; a failure of any other check is a
`REGRESSION` and does, and once the task passes, the run fails until the
`xfail` is removed.
"""

from __future__ import annotations

import argparse
import json
import re
import statistics
import subprocess
import sys
import threading
import time
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any, cast

#: Kinds of check, the first word of each failure message from `check`.
CHECKS = ("errors", "recall", "chars", "time")

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from tools.mcp_cost import Session, text_bytes


@dataclass
class Measure:
    """What one side (organon or baseline) cost and found for a task."""

    calls: int
    #: Characters of text the agent reads (every one is re-sent on each
    #: later turn of its conversation).
    chars: int
    ms: float
    recall: float
    errors: list[str] = field(default_factory=list)


@dataclass
class Result:
    """One task: both sides and the threshold failures, if any."""

    id: str
    question: str
    organon: Measure
    baseline: Measure
    failures: list[str]
    xfail: str | None = None
    #: Checks the `xfail` task is known to fail (see `CHECKS`).
    xfail_checks: list[str] = field(default_factory=list)

    @property
    def regressions(self) -> list[str]:
        """Failures not covered by the task's xfail: all of them without one."""
        if self.xfail is None:
            return self.failures
        return [f for f in self.failures if f.split()[0].rstrip(":") not in self.xfail_checks]

    @property
    def status(self) -> str:
        """`ok`, `FAIL: ...`, `known: ...`, `REGRESSION: ...` (an xfail task
        failing another check) or `XPASS: ...`."""
        if self.xfail is None:
            return "ok" if not self.failures else "FAIL: " + "; ".join(self.failures)
        if self.regressions:
            return f"REGRESSION: {'; '.join(self.regressions)} (known: {self.xfail})"
        if self.failures:
            return f"known: {self.xfail} ({'; '.join(self.failures)})"
        return f"XPASS: passes now, remove its xfail ({self.xfail})"

    @property
    def failed(self) -> bool:
        """Whether this task fails the run: a failure outside its xfail, or an
        xfail task that passes."""
        return bool(self.regressions) or (self.xfail is not None and not self.failures)


def found(item: str, text: str) -> bool:
    """Whether an expected item occurs in `text`: a plain substring, or a
    regular expression (multi-line) when it starts with `re:`."""
    if item.startswith("re:"):
        return re.search(item[3:], text, re.MULTILINE) is not None
    return item in text


def recall(text: str, expect: list[str]) -> float:
    """Share of expected items found in `text` (1.0 when none expected)."""
    if not expect:
        return 1.0
    return sum(1 for item in expect if found(item, text)) / len(expect)


def check(task: dict, organon: Measure) -> list[str]:
    """Threshold failures of the organon side of a task."""
    failures = []
    if organon.errors:
        failures.append(f"errors: {'; '.join(organon.errors)[:200]}")
    if organon.recall < 1.0:
        failures.append(f"recall {organon.recall:.2f} < 1.00")
    if "max_chars" in task and organon.chars > task["max_chars"]:
        failures.append(f"chars {organon.chars} > {task['max_chars']}")
    if "max_ms" in task and organon.ms > task["max_ms"]:
        failures.append(f"time {organon.ms:.0f} ms > {task['max_ms']} ms")
    return failures


def substitute(value: object, repo: str) -> object:
    """Replace `{repo}` in every string of a JSON value."""
    if isinstance(value, str):
        return value.replace("{repo}", repo)
    if isinstance(value, list):
        return [substitute(item, repo) for item in value]
    if isinstance(value, dict):
        return {key: substitute(item, repo) for key, item in value.items()}
    return value


def item_paths(texts: list[str]) -> str:
    """The `items[].path` values of JSON tool responses, one per line."""
    paths: list[str] = []
    for text in texts:
        try:
            items = json.loads(text).get("items", [])
        except (ValueError, AttributeError):
            continue
        paths.extend(str(item.get("path", "")) for item in items if isinstance(item, dict))
    return "\n".join(paths)


def item_text(texts: list[str]) -> str:
    """Every string in the `items` of JSON tool responses (paths, matching
    lines, bodies), one per line, unescaped."""
    out: list[str] = []

    def walk(value: object) -> None:
        if isinstance(value, str):
            out.append(value)
        elif isinstance(value, list):
            for item in value:
                walk(item)
        elif isinstance(value, dict):
            for item in value.values():
                walk(item)

    for text in texts:
        try:
            walk(json.loads(text).get("items", []))
        except (ValueError, AttributeError):
            continue
    return "\n".join(out)


MATCHERS = {"item_paths": item_paths, "items": item_text}


def chars_read(text: str, root: str | None) -> int:
    """Characters of `text` with the repository root written as `.`: organon
    answers with absolute paths, so a long checkout path (a worktree vs a CI
    runner) would change the count by ~1,000 characters per task, and grep's
    output is relative anyway."""
    return len(text.replace(root, ".")) if root else len(text)


def run_organon(
    session: Session,
    calls: list[dict],
    expect: list[str],
    repeat: int,
    match: str | None = None,
    root: str | None = None,
) -> Measure:
    """Median time of `repeat` rounds of the task's calls, after a warm-up.
    Characters are counted relative to `root` (see `chars_read`)."""
    params = [{"name": c["name"], "arguments": c.get("arguments", {})} for c in calls]
    for p in params:
        session.call("tools/call", p)
    rounds, texts, errors = [], [], []
    for _ in range(repeat):
        started = time.perf_counter()
        responses = [session.call("tools/call", p) for p in params]
        rounds.append((time.perf_counter() - started) * 1000)
        texts = [
            "".join(c.get("text", "") for c in r.get("result", {}).get("content", []))
            for r in responses
        ]
        errors = [e for e in (text_bytes(r)[1] for r in responses) if e]
    text = "\n".join(texts)
    if match is not None and match not in MATCHERS:
        raise ValueError(f"unknown match mode: {match}")
    matched = MATCHERS[match](texts) if match else text
    return Measure(
        calls=len(params),
        chars=chars_read(text, root),
        ms=round(statistics.median(rounds), 1),
        recall=recall(matched, expect),
        errors=errors,
    )


def output_paths(text: str) -> str:
    """File paths of grep-style output (`path` or `path:line:text`), one per
    line: the baseline's counterpart of `item_paths`, so a path quoted in a
    matching line is not a hit for either side."""
    return "\n".join(line.split(":", 1)[0].removeprefix("./") for line in text.splitlines())


def run_baseline(
    repo: Path, commands: list[str], expect: list[str], match: str | None = None
) -> Measure:
    """Run the baseline shell commands in the repository, as an agent's tools
    would. With `match="item_paths"` only the paths of the output count."""
    started = time.perf_counter()
    outputs = [
        subprocess.run(
            ["bash", "-c", command], cwd=repo, capture_output=True, text=True, check=False
        ).stdout
        for command in commands
    ]
    elapsed = (time.perf_counter() - started) * 1000
    text = "\n".join(outputs)
    return Measure(
        calls=len(commands),
        chars=len(text),
        ms=round(elapsed, 1),
        recall=recall(output_paths(text) if match == "item_paths" else text, expect),
    )


def index_repo(binary: str, repo: Path, timeout: float = 600.0) -> None:
    """Scan `repo` into the graph (watch until its first scan is logged), then
    run the Python indexer on it (text, FTS, relations, embeddings).

    The watcher's log is echoed to stderr, so a failed scan can be diagnosed.
    """
    watch = subprocess.Popen(
        [binary, "watch", str(repo), "--no-index"],
        stderr=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        text=True,
    )
    scanned = threading.Event()

    def follow() -> None:
        assert watch.stderr is not None
        for line in watch.stderr:
            sys.stderr.write(line)
            if "indexed " in line or "full scan skipped" in line:
                scanned.set()

    reader = threading.Thread(target=follow, daemon=True)
    reader.start()
    deadline = time.monotonic() + timeout
    try:
        while not scanned.wait(1) and watch.poll() is None and time.monotonic() < deadline:
            pass
    finally:
        watch.terminate()
        watch.wait(timeout=10)
        reader.join(timeout=10)
    if not scanned.is_set():
        raise RuntimeError(f"organon watch did not finish scanning {repo}")
    subprocess.run([binary, "index", str(repo)], check=True, timeout=timeout)


def markdown(repo: str, results: list[Result]) -> str:
    """A table for the CI job summary."""
    lines = [
        f"### {repo}",
        "",
        "| Task | organon calls / chars / ms / recall | baseline calls / chars / ms / recall | |",
        "|---|---|---|---|",
    ]
    for r in results:
        o, b = r.organon, r.baseline
        status = r.status.replace("|", "\\|")
        lines.append(
            f"| {r.id} {r.question} | {o.calls} / {o.chars} / {o.ms:.0f} / {o.recall:.2f} "
            f"| {b.calls} / {b.chars} / {b.ms:.0f} / {b.recall:.2f} | {status} |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    parser.add_argument("binary")
    parser.add_argument("repo")
    parser.add_argument("tasks")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--json", help="also write the results as JSON to this file")
    parser.add_argument("--no-check", action="store_true", help="report only, exit 0")
    parser.add_argument("--index", action="store_true", help="scan and index the repository first")
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    suite = cast(dict[str, Any], substitute(json.loads(Path(args.tasks).read_text()), str(repo)))
    if args.index:
        index_repo(args.binary, repo)
    session = Session(args.binary, str(repo))
    results = []
    try:
        for task in suite["tasks"]:
            expect = task.get("expect", [])
            organon = run_organon(
                session, task["organon"], expect, args.repeat, task.get("match"), str(repo)
            )
            baseline = run_baseline(repo, task.get("baseline", []), expect, task.get("match"))
            results.append(
                Result(
                    task["id"],
                    task["question"],
                    organon,
                    baseline,
                    check(task, organon),
                    task.get("xfail"),
                    task.get("xfail_checks", []),
                )
            )
    finally:
        session.close()

    print(markdown(suite["repo"], results))
    if args.json:
        Path(args.json).write_text(
            json.dumps({"repo": suite["repo"], "results": [asdict(r) for r in results]}, indent=1)
            + "\n"
        )
    failed = [r for r in results if r.failed]
    if failed and not args.no_check:
        print(f"{len(failed)} task(s) failed: {', '.join(r.id for r in failed)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
