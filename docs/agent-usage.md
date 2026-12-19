# Agent Usage

Organon is a local-first semantic filesystem layer for AI agents. It builds and
maintains a graph of your codebase — entities, relationships, embeddings, and
history — and exposes that graph to agents through a single MCP server written
in Rust (`organon-mcp`).

## Quick Start

```bash
organon watch .     # build the SQLite graph and keep it live
organon index       # enrich with FTS, vectors, and relations
```

Then connect your agent client (Claude Desktop, Cursor, etc.) via the MCP
config below. That's it.

## MCP Server

The only MCP server is the Rust one built into the `organon` binary. There is
no separate Python server.

### Start in stdio mode (Claude Desktop, Cursor)

```bash
organon mcp
```

### Start in SSE / HTTP mode

```bash
organon mcp --sse
```

The HTTP transport is intentionally loopback-only because it has no built-in
authentication. It listens on `127.0.0.1` by default and refuses non-loopback
hosts; use stdio for local clients or add an authenticated gateway separately.

### Python worker

Semantic search, `build_context` and `get_file_content` call the Python layer.
The server starts one Python worker on the first such call and reuses it, so
the embedding model loads once per session instead of once per call. The worker
exits after 10 minutes without requests and starts again on the next one; if it
cannot start, each call runs Python once as before.

### Scope to a specific directory

```bash
organon mcp --scope /path/to/project
```

By default the server is scoped to the current working directory. Use
`--scope` to choose a different workspace root. Tool-level `path_prefix`
arguments can only narrow that session scope further.

Use `--global` only when the agent should see the entire shared graph across
all workspaces:

```bash
organon mcp --global
```

### Claude Desktop config

Add this to your Claude Desktop `mcpServers` config:

```json
{
  "mcpServers": {
    "organon": {
      "command": "organon",
      "args": ["mcp"],
      "env": {}
    }
  }
}
```

## Available MCP Tools

| Tool | What it does |
|---|---|
| `search_files` | Semantic + keyword search over indexed files; hits carry matching lines with line numbers and 2 lines of context |
| `get_entity` | Retrieve a single entity (function, class, module, etc.) |
| `get_graph` | Return graph edges for a file or entity |
| `find_symbol` | Definitions of one identifier (`name`, optional `kind`, `path_prefix`, `limit`): path, line and body (up to 120 lines or 6,000 chars), test code last. Rust, Python, JS/TS, Go and Kotlin; elsewhere only keyword definitions such as `class` |
| `get_file_content` | Read file text, whole, as a line window (`start_line`, `end_line`, `max_chars`) or one definition (`symbol`); 6,000 chars by default, then `truncated`, `next_start_line` and a `hint` |
| `build_context` | Assemble a compact context pack for a task description |
| `find_duplicates` | Identify exact duplicate groups |
| `get_history` | File and entity events, text before/after regions when available, and gaps detected after downtime; in a source mirror, `source` and each event's `source_revision` / `source_author` |
| `get_impact` | Reverse-dependency impact for a file |
| `prepare_edit` | Before editing one file: status, lifecycle, impact summary, files it uses, likely tests, last commits, other worktrees and unmerged branches changing the same file (`elsewhere`), and for a mirrored file its `source` (revision, author) with a warning; paths relative to the scope |
| `list_saved_queries` | List persisted named queries |
| `run_saved_query` | Execute a named query |
| `list_by_lifecycle` | Filter entities by lifecycle state (active, stale, archived) |
| `stats` | Summary statistics for the current scope |

## Recommended Agent Workflow

1. Run `organon watch .` once (or keep it running for live updates).
2. Run `organon index` to build vector embeddings.
3. Connect Claude Desktop or Cursor using the MCP config above.
4. The agent then works through the MCP tools:
   - `search_files` to find relevant code. Use `mode: "fts"` for identifiers
     and exact words. Each hit lists its best matching lines (`180:fn x`,
     context as `179-...`), so open a file only when you need more than
     those lines; pass `paths_only: true` when you only want file names.
   - `get_entity` and `get_graph` to understand entry points and dependencies.
   - `find_symbol` when you know the name of a function or class: its
     definition in one call, instead of a search and a whole-file read.
   - `get_file_content` to read the actual source; pass `symbol` for one
     function or class.
   - `prepare_edit` before editing a file: one short answer with impact,
     related tests and recent commits. Use `get_impact` for the full list of
     dependents. If `elsewhere` is not empty, another worktree or unmerged
     branch changes the same file: expect a merge conflict, and coordinate,
     pick another file, or rebase after it merges.
   - `get_impact` before editing to understand blast radius. If `warnings` is
     non-empty or `index.status` is `stale`, dependents may be missing: confirm
     with a text search before a rename or refactor. It returns 50 entries per
     page (`limit` up to 100); `total` counts all of them, and `has_more` means
     the next page starts at `offset` + the entries returned.
   - `get_history` to distinguish active files from stale context.
   - `build_context` for a single compact pack when starting a new task.

## Useful Local Commands

These are CLI commands for debugging and local exploration outside of the agent
session:

```bash
organon health .
organon stats
organon search "task description" --mode hybrid --explain
organon context "task description" --scope . --budget 12000 --json
organon context --path src/auth.rs --budget 8000 --json
organon graph path/to/file.rs --depth 2 --format text
organon impact path/to/file.rs --depth 3
organon cleanup --dry-run
```

`organon context` ranks the same files as the `build_context` MCP tool and is
useful for inspecting what the agent receives. The MCP pack is more compact:
each relation names only the other file (`to` or `from`), and history events
carry `event`, `recorded_at` and, when known, `old_path`, `lifecycle` and
`changed_line`. Use `get_history` for full records with diff text.

`get_history` groups edits observed within five seconds into one event. For
readable files up to 256 KiB it includes the changed text region with `before`,
`after`, and `start_line`. Binary, oversized, unreadable, and secret-named files
keep metadata-only events. `observation_gap` means a change was first found by
the startup scan; intermediate edits during downtime cannot be reconstructed.
For older events, call `get_history` with `include_archive=true`; entries from
the local archive include `archived: true`. Tell the user when archival data
was used. `organon history <file> --archive` offers the same view in the CLI.

For continuous background updates, configure absolute paths in `[watch].roots`
and run `organon daemon autostart install`. This registers a per-user service
on macOS or Linux. The watcher rescans after login or restart. History older
than `[history].archive_after_days` (default 90) moves into a cold table in
the same SQLite file, and `organon stats` reports active and archive sizes.

## Scoping

Organon uses a shared SQLite database under `~/.organon` by default. When
indexing or watching a specific workspace, pass the path explicitly to keep
results scoped:

```bash
organon index /path/to/workspace
organon watch /path/to/workspace
```

The MCP server inherits this scoping from `--scope` or from the current working
directory when launched by the agent client.
