"""The agent benchmark's scoring, thresholds and task files."""

import json
from pathlib import Path

import pytest

from tools.agent_bench import (
    CHECKS,
    MATCHERS,
    Measure,
    Result,
    chars_read,
    check,
    item_paths,
    item_text,
    markdown,
    output_paths,
    recall,
    run_baseline,
    substitute,
)

TASKS = sorted((Path(__file__).resolve().parents[1] / "bench" / "tasks").glob("*.json"))
TOOLS = {
    "build_context",
    "find_symbol",
    "get_entity",
    "get_file_content",
    "get_history",
    "get_impact",
    "prepare_edit",
    "query_files",
    "query_history_events",
    "search_files",
}


def measure(**overrides: object) -> Measure:
    values: dict = {"calls": 1, "chars": 400, "ms": 10.0, "recall": 1.0}
    values.update(overrides)
    return Measure(**values)


def test_recall_is_the_share_of_expected_strings_found():
    assert recall("a.py b.py", ["a.py", "c.py"]) == 0.5
    assert recall("anything", []) == 1.0


def test_check_reports_each_crossed_threshold():
    task = {"max_chars": 50, "max_ms": 5}
    assert check(task, measure()) == ["chars 400 > 50", "time 10 ms > 5 ms"]
    assert check({}, measure(recall=0.5, errors=["boom"])) == [
        "errors: boom",
        "recall 0.50 < 1.00",
    ]
    assert check(task, measure(chars=50, ms=5.0)) == []


RECALL = "recall 0.00 < 1.00"
CHARS = "chars 9000 > 6000"
ERRORS = "errors: no such column"


@pytest.mark.parametrize(
    ("failures", "xfail", "failed", "status"),
    [
        ([], None, False, "ok"),
        ([RECALL], None, True, f"FAIL: {RECALL}"),
        ([RECALL], "bug, see #1", False, "known: bug, see #1"),
        ([RECALL, CHARS], "bug, see #1", True, f"REGRESSION: {CHARS} (known: bug"),
        ([ERRORS, RECALL], "bug, see #1", True, f"REGRESSION: {ERRORS} (known"),
        ([], "bug, see #1", True, "XPASS"),
    ],
)
def test_xfail_tasks_fail_the_run_when_they_pass_or_regress(failures, xfail, failed, status):
    result = Result("U1", "q", measure(), measure(), failures, xfail, ["recall"])
    assert result.failed is failed
    assert result.status.startswith(status)


def test_every_failure_message_names_its_check():
    task = {"max_chars": 1, "max_ms": 1}
    failures = check(task, measure(recall=0.5, errors=["boom"]))
    assert [f.split()[0].rstrip(":") for f in failures] == list(CHECKS)


def test_markdown_escapes_pipes_in_the_status_column():
    result = Result("U1", "q", measure(), measure(), ["errors: a | b"])
    row = markdown("repo", [result]).splitlines()[-1]
    assert "a \\| b" in row


def test_item_paths_ignores_paths_quoted_in_snippets_and_non_json():
    response = json.dumps(
        {"items": [{"path": "/r/a.py", "snippet": "see /r/b.py"}], "relations": ["/r/c.py"]}
    )
    paths = item_paths([response, "no such column: time"])
    assert paths == "/r/a.py"
    assert recall(paths, ["a.py", "b.py"]) == 0.5


def test_recall_accepts_multiline_regular_expressions():
    text = "src/a.rs\n180:pub fn risk_level() {"
    assert recall(text, [r"re:^\d+:pub fn risk_level", "src/a.rs"]) == 1.0
    assert recall(text, [r"re:^pub fn"]) == 0.0


def test_item_text_collects_every_string_of_the_items_unescaped():
    response = json.dumps(
        {
            "items": [{"path": "a.rs", "lines": ['3:  "*.pem",'], "line": 3}],
            "warnings": ["not an item"],
        }
    )
    assert item_text([response, "plain error"]) == 'a.rs\n3:  "*.pem",'


def test_substitute_replaces_the_repo_placeholder_everywhere():
    value = {"path": "{repo}/a.py", "list": ["{repo}"], "n": 3}
    assert substitute(value, "/r") == {"path": "/r/a.py", "list": ["/r"], "n": 3}


def test_chars_are_counted_with_the_repo_root_as_a_dot():
    text = '{"path":"/home/me/long/worktree/repo/src/a.rs"}'
    assert chars_read(text, "/home/me/long/worktree/repo") == len('{"path":"./src/a.rs"}')
    assert chars_read(text, None) == len(text)


def test_baseline_counts_only_paths_for_item_paths_tasks(tmp_path: Path):
    (tmp_path / "a.py").write_text("see b.py\n")
    command = ["grep -rn 'b.py' ."]
    assert run_baseline(tmp_path, command, ["b.py"]).recall == 1.0
    assert run_baseline(tmp_path, command, ["b.py"], "item_paths").recall == 0.0
    assert run_baseline(tmp_path, command, ["a.py"], "item_paths").recall == 1.0
    assert output_paths("./x/a.rs:3:fn a()\ny.py") == "x/a.rs\ny.py"


def test_baseline_runs_commands_in_the_repository(tmp_path: Path):
    (tmp_path / "a.py").write_text("import b\n")
    result = run_baseline(tmp_path, ["grep -rl 'import b' ."], ["a.py"])
    assert (result.calls, result.recall) == (1, 1.0)
    assert result.chars == len("./a.py\n")


@pytest.mark.parametrize("path", TASKS, ids=lambda p: p.name)
def test_task_files_are_complete(path: Path):
    suite = json.loads(path.read_text())
    assert suite["repo"] and suite["tasks"]
    ids = [task["id"] for task in suite["tasks"]]
    assert len(ids) == len(set(ids)), "task ids must be unique"
    for task in suite["tasks"]:
        assert task["question"] and task["expect"], task["id"]
        assert {"max_chars", "max_ms"} <= task.keys(), task["id"]
        assert task["organon"] and task["baseline"], task["id"]
        assert {call["name"] for call in task["organon"]} <= TOOLS, task["id"]
        assert task.get("match") in (None, *MATCHERS), task["id"]
        for command in task["baseline"]:
            if command.startswith("grep"):
                assert "--exclude-dir=bench" in command, f"{task['id']}: {command}"
        assert not {"created", "reasons"} & set(task["expect"]), (
            f"{task['id']}: expect facts both sides can show, not organon's wording"
        )

        if "xfail" in task:
            checks = task.get("xfail_checks")
            assert checks and set(checks) <= set(CHECKS), f"{task['id']}: xfail_checks"
        else:
            assert "xfail_checks" not in task, task["id"]
