"""The live benchmark's arms and the adoption rule it reads from docs/adoption.md."""

import json
import re

from tools.live_bench import ARMS, REPO, TASKS, adoption_rule, mcp_config

CORE_TOOLS = {"search_files", "find_symbol", "get_file_content", "get_impact", "prepare_edit"}


def test_adoption_rule_is_the_markdown_snippet_and_names_core_tools() -> None:
    rule = adoption_rule()
    assert rule.startswith("## Code navigation: organon")
    assert "```" not in rule
    named = set(re.findall(r"`([a-z_]+)`", rule)) - {"organon", "symbol", "start_line", "end_line"}
    assert named == CORE_TOOLS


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


def test_task_patterns_compile() -> None:
    for question, patterns in TASKS.values():
        assert question
        for pattern in patterns:
            re.compile(pattern)
