# Progress

Running log for multi-session work. Read this and `git log` first when resuming.

## Night of 2026-12-18: agent use cases, performance, change sources

Goal: make Organon a better semantic filesystem layer for agents. Use cases and
metrics are in [agent-use-cases.md](agent-use-cases.md).

### Done

- #250 test: lift the time budget in the binary-starvation refresh test (flaky).
- docs: agent use cases, metrics, baseline numbers; `tools/mcp_cost.py`.

### Next

1. Long-lived Python bridge worker: vector search 6.5 s → target < 100 ms.
2. `get_file_content` in Rust with line ranges and truncation.
3. `prepare_edit` MCP tool: status, impact, tests, recent commits in one call.
4. Rust `use crate::…` imports in the relation graph.
5. Change-source adapters (git, WebDAV) behind a `ChangeSource` trait.

### Open questions (owner)

None yet.
