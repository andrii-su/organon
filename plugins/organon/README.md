# Organon — Claude Code plugin

Registers the [Organon](https://github.com/andrii-su/organon) MCP server in Claude Code.

## Install

```bash
claude plugin marketplace add andrii-su/organon
claude plugin install organon@organon
```

## Prerequisite

The `organon` binary must be on your `PATH`. Build it from the repo root:

```bash
cargo build --release   # then put target/release/organon on PATH, or run setup.sh
```

For semantic vector search, also install the Python layer (`uv sync` in the
Organon repo). The MCP server runs it with `uv run --project <organon-root>`; if
the `organon` binary is not inside that repo (for example a release binary on
`PATH`), export `ORGANON_PYTHON_PROJECT=/path/to/organon` in the shell that
launches Claude Code. `uv` must be on that process's `PATH` (or set
`ORGANON_UV=/path/to/uv`); without it the server falls back to the repo's
synced `.venv`, then to `python3` (text extraction only). The graph, lifecycle, history, and impact tools work from
the binary alone.

## What it registers

An MCP server named `organon` (stdio), scoped to the directory Claude Code is
launched from. It exposes search, entity-graph, lifecycle, impact, history,
duplicate-detection, and context-pack tools. See the
[main README](https://github.com/andrii-su/organon#mcp-tools) for the full tool list.

Claude Code defers MCP tools behind ToolSearch, and with grep already loaded
an agent tends not to look further. The server's `instructions` (in the
system prompt from the first turn) say which questions organon answers
better than grep (`prepare_edit`, `get_impact`, `find_symbol`,
`get_file_content` with `symbol`, `search_files`), and the server marks
those five to load upfront (`anthropic/alwaysLoad`), so they are not
deferred. A SessionStart hook (`hooks/hooks.json`) adds the code-navigation
rule from [docs/adoption.md](https://github.com/andrii-su/organon/blob/main/docs/adoption.md)
to each new session (about 700 characters), so agents prefer these tools
for structural questions without a CLAUDE.md edit.

The `query-files` skill handles endpoint, functionality, model-use, and
file-history questions. It uses `query_files` for explained file candidates and
`query_history_events` for observed changes between dates. Run `organon index`
for the workspace first. Percentages describe literal query coverage, not
relevance probability; unindexed files and missed watcher events may be absent.
