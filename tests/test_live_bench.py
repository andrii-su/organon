"""The live benchmark's arms and the adoption rule it reads from docs/adoption.md."""

import json
import re
from pathlib import Path

import pytest

from tools.live_bench import (
    ARMS,
    REPO,
    TASKS,
    adoption_rule,
    check_no_answers,
    load_tasks,
    mcp_config,
)

CORE_TOOLS = {"search_files", "find_symbol", "get_file_content", "get_impact", "prepare_edit"}


def test_adoption_rule_is_the_markdown_snippet_and_names_core_tools() -> None:
    rule = adoption_rule()
    assert rule.startswith("## Code navigation: organon")
    assert "```" not in rule
    named = set(re.findall(r"`([a-z_]+)`", rule)) - {"organon", "symbol", "start_line", "end_line"}
    assert named == CORE_TOOLS


def test_plugin_hook_ships_the_same_rule() -> None:
    """The Claude Code plugin's SessionStart hook prints the adoption rule."""
    plugin = Path(__file__).resolve().parents[1] / "plugins" / "organon" / "hooks"
    assert (plugin / "organon-rule.md").read_text().strip() == adoption_rule()
    hooks = json.loads((plugin / "hooks.json").read_text())["hooks"]["SessionStart"]
    assert "organon-rule.md" in hooks[0]["hooks"][0]["command"]


def test_mcp_config_per_arm() -> None:
    assert json.loads(mcp_config(ARMS["grep"], REPO)) == {"mcpServers": {}}

    deferred = json.loads(mcp_config(ARMS["instr"], REPO))["mcpServers"]["organon"]
    assert deferred["args"] == ["mcp", "--scope", "."]
    assert "alwaysLoad" not in deferred

    for name in ("load", "adopt"):
        server = json.loads(mcp_config(ARMS[name], REPO))["mcpServers"]["organon"]
        assert server["args"][-2:] == ["--tools", "core"]
        assert server["alwaysLoad"] is True
    assert ARMS["adopt"].adoption_rule and not ARMS["load"].adoption_rule
    assert ARMS["forced"].no_grep

    meta = json.loads(mcp_config(ARMS["meta"], REPO))["mcpServers"]["organon"]
    assert meta["args"] == ["mcp", "--scope", "."]
    assert "alwaysLoad" not in meta


def test_check_no_answers(tmp_path) -> None:
    check_no_answers(tmp_path)
    (tmp_path / "docs").mkdir()
    (tmp_path / "docs" / "progress.md").write_text("answers")
    with pytest.raises(SystemExit, match="docs/progress.md"):
        check_no_answers(tmp_path)


def test_task_patterns_compile() -> None:
    for question, patterns in TASKS.values():
        assert question
        for pattern in patterns:
            re.compile(pattern)


def test_task_files_load() -> None:
    for path in (Path(__file__).resolve().parents[1] / "docs" / "benchmarks").glob("*-tasks.json"):
        tasks, answer_paths = load_tasks(path)
        assert tasks and isinstance(answer_paths, tuple)
        for question, patterns in tasks.values():
            assert question and patterns
            for pattern in patterns:
                re.compile(pattern)
