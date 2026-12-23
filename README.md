<p align="center">
  <img src="docs/assets/organon-banner.svg" width="760" alt="Organon — local-first semantic layer over your filesystem" />
</p>

<h1 align="center">Organon</h1>

<p align="center">
  <strong>local-first semantic filesystem layer for AI agents — stable identity, lifecycle, relationships, and semantic search over MCP</strong>
</p>

<p align="center">
  <a href="https://github.com/andrii-su/organon/actions/workflows/ci.yml"><img src="https://github.com/andrii-su/organon/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="./crates/"><img src="https://img.shields.io/badge/core-Rust-1a1320?logo=rust&logoColor=white" alt="Rust"></a>
  <a href="./ai/"><img src="https://img.shields.io/badge/ai-Python%203.12%2B-6d28d9?logo=python&logoColor=white" alt="Python"></a>
  <a href="https://modelcontextprotocol.io"><img src="https://img.shields.io/badge/protocol-MCP-0EA5E9" alt="MCP"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/github/license/andrii-su/organon" alt="License: MIT"></a>
</p>

<p align="center">
  <a href="#why">Why</a> •
  <a href="#install">Install</a> •
  <a href="#quick-start">Quick Start</a> •
  <a href="#mcp-integration">MCP</a> •
  <a href="#how-it-works">How It Works</a> •
  <a href="#cli-reference">CLI</a> •
  <a href="./docs/agent-usage.md">Agent guide</a>
</p>

______________________________________________________________________

When an agent edits your code, it usually starts blind: `grep`, open a few files, guess what's related, hope nothing else breaks. Organon gives it a memory of the filesystem instead — every file is a **living entity** with a stable identity, a lifecycle, a relationship graph, change history, and a semantic index. The agent asks Organon for context *before* it touches anything.

Everything runs **100% locally** — SQLite for the graph, LanceDB for vectors, fastembed for embeddings. No accounts, no telemetry, no network in the critical path.

## Why

<table>
<tr>
<td width="50%" valign="top">

### Agent without Organon

```text
$ grep -r "login" src/
src/auth.rs:  pub fn login(...)
src/main.rs:  use auth::login;
... now what?
```

- Reads files blindly, one `grep` at a time
- No idea what *depends on* `auth.rs`
- Can't tell a hot file from one dead for 6 months
- Re-reads the whole tree every session

</td>
<td width="50%" valign="top">

### Agent with Organon

```text
> get_impact("src/auth.rs")
risk: high — 7 dependents, 3 direct
> build_context("auth refactor")
5 ranked files + snippets + lifecycle
```

- Asks for **impact** before changing a file
- Gets a **ranked context pack** for the task
- Sees **lifecycle**: active / dormant / archived
- Queries a persistent graph, not the raw tree

</td>
</tr>
</table>

**Same repo. The agent just stops guessing.**

### When to use Organon, and when grep

Measured with live agents (Claude Code, headless, this repository; details
in [docs/agent-use-cases.md](docs/agent-use-cases.md#live-agent-findings-owner-2026-12-18-and-the-tasks-that-track-them)):

- **Use Organon for what grep cannot answer:** what depends on a file
  (`get_impact`: transitive and in-function imports, in one call), the
  pre-edit brief (`prepare_edit`: dependents, tests, recent commits,
  lifecycle, other worktrees changing the same file), change history, and
  lifecycle.
- **Use grep for plain text search for now.** With Organon forced for
  everything, agents got the same answers at 1.2–5.7× the cost and 2.5–4× the
  turns: `search_files` returned paths only, so every hit meant reading the
  file. Matching lines in search results, a symbol lookup and
  function-sized file reads are being added; this section changes when
  they land.
- Agents with both available tend to use grep alone: MCP tools are often
  loaded on demand, grep is already there. Name the Organon tools you want
  used in the agent's instructions (see [docs/agent-usage.md](docs/agent-usage.md)).

```text
┌────────────────────────────────────────────────────────┐
│  LIFECYCLE       Born → Active → Dormant → Archived → Dead │
│  SEARCH MODES    vector  ·  full-text (FTS5)  ·  hybrid    │
│  GRAPH           imports · reverse-deps · impact · history │
│  TRANSPORT       MCP stdio  ·  MCP HTTP/SSE  ·  CLI        │
│  STORAGE         SQLite + LanceDB — 100% on disk          │
└────────────────────────────────────────────────────────┘
```

> [!IMPORTANT]
> The entity graph (identity, lifecycle, history, FTS) is built by `organon watch`.
> The **relationship graph and semantic vectors** are built by the Python indexer
> (`organon index`) — `watch` starts it automatically unless you pass `--no-index`.
> `graph`, `impact`, and semantic `search` are empty until indexing has run.

## Install

Requires **Rust stable**, **Python 3.11+**, and [`uv`](https://docs.astral.sh/uv/).

```bash
git clone https://github.com/andrii-su/organon.git
cd organon
bash setup.sh            # builds the binary + installs the Python layer
```

Or build manually:

```bash
cargo build --release   # target/release/organon
uv sync                 # Python AI layer (fastembed, lancedb, ...)
```

Prebuilt binaries for macOS and Linux are attached to each
[GitHub Release](https://github.com/andrii-su/organon/releases) (the graph,
lifecycle, history, and impact tools run from the binary alone; semantic vector
search needs the Python layer; without it, searches use the full-text index and
say so in `warnings`, and that index is built by the Python indexer, so a
binary-only install searches only an index made elsewhere, e.g. by an indexer
sidecar).

A pull request labelled `release` gets a SemVer patch release when it is merged
into `main` and CI and package smoke checks pass; merges without the label ship
with the next release. To release `main` without a labelled merge, run the
"Package smoke" workflow by hand with `release` checked; do the same if the
label was added after the merge (it is read only when the release job starts). The release tag
points to a version-synchronized commit based on that merge; GitHub Releases and the Docker image are published
from the tag. Direct pushes to `main` do not create releases.
The published binaries and image are checked against that tag and include
verifiable build attestations; see [CI and release checks](docs/ci.md).

The first semantic index downloads the embedding model (`BAAI/bge-small-en-v1.5`, ~130 MB) once, then runs fully offline.

### Docker

A self-contained image (Rust binary + Python layer) is published to
`ghcr.io/andrii-su/organon`:

```bash
# Index a project (state persists in a named volume)
docker run --rm -v "$PWD:/workspace" -v organon-data:/data \
  ghcr.io/andrii-su/organon index /workspace

# Serve the MCP server over stdio
docker run -i --rm -v "$PWD:/workspace" -v organon-data:/data \
  ghcr.io/andrii-su/organon mcp --scope /workspace
```

Mount your project at `/workspace` and a named volume at `/data` (graph DB,
vectors, model cache).

## Quick Start

```bash
# 1. Index a workspace (starts the watcher + embedder; runs until stopped)
organon watch .

# 2. ...or index once and exit
organon index .

# 3. Inspect what Organon knows
organon stats
organon status src/auth.rs
organon health
```

```bash
# Ask the questions an agent would ask
organon search "authentication logic" --mode hybrid
organon impact src/auth.rs --depth 3
organon context "authentication refactor" --scope . --json
organon plan "change the auth flow" --file src/auth.rs
organon related-tests src/auth.rs
```

```bash
# Serve the graph to an agent over MCP
organon mcp             # stdio (Claude Desktop, Cursor, ...)
organon mcp --sse       # HTTP / SSE (loopback-only)
organon mcp --scope ./src   # limit a session to a subtree
```

## What You Get

| | What |
|---|---|
| `organon` **CLI** | 20+ subcommands: watch, search, graph, impact, context, plan, health, doctor |
| **MCP Server** | 13 Rust-native tools over stdio or HTTP/SSE for any MCP client |
| **Entity graph** | Stable UUID per file, lifecycle, history, duplicates — in SQLite |
| **Semantic retrieval** | Local vector + FTS + hybrid search via fastembed & LanceDB |
| **Relationship graph** | Imports/references, reverse dependencies, impact analysis |
| **Agent helpers** | `context` packs, `plan` scaffolds, `related-tests` discovery |

## How It Works

1. **Watch** — `notify` turns filesystem events into entity create/modify/delete/rename.
1. **Identify** — each file gets a stable UUID, content hash, size, timestamps, and git author.
1. **Classify** — the lifecycle engine assigns `Born → Active → Dormant → Archived → Dead` from access/modify patterns.
1. **Index** — the Python layer extracts text (code, text, PDF), embeds it into LanceDB, and parses imports into the relationship graph.
1. **Serve** — the Rust MCP server answers agent queries directly from SQLite + LanceDB.

```text
fs events ─▶ organon-core (Rust) ─▶ SQLite graph ─┐
                  │                                 ├─▶ organon-mcp ─▶ AI agent
ai/ indexer (Py) ─┴─▶ LanceDB vectors ─────────────┘        (MCP)
```

Every entity carries its lifecycle and relationships, so agents never treat a 6-month-dormant file the same as one edited this morning.

## MCP Integration

**Claude Desktop** — add to `~/Library/Application Support/Claude/claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "organon": {
      "command": "organon",
      "args": ["mcp", "--scope", "/path/to/your/project"],
      "env": {}
    }
  }
}
```

**Cursor** — add to `.cursor/mcp.json` in the project root (same shape). Full walkthroughs: [docs/claude-desktop.md](./docs/claude-desktop.md) · [docs/cursor.md](./docs/cursor.md).

A session is scoped to the current directory by default; pass a path, `--scope <dir>`, or `--global` to widen it. Tools that take a path or `path_prefix` accept it relative to the scope (`src/lib.rs`) or absolute; `..` cannot leave the scope.

### MCP Tools

| Tool | Description |
|---|---|
| `search_files` | Semantic, FTS, or hybrid search with metadata filters; each hit carries its best matching lines with line numbers (`grep -n -C2` style, `paths_only` to skip) |
| `query_files` | Paged, explained file candidates for endpoints, functionality, and models |
| `search_similar` | Find files similar to a given file (vector) |
| `get_entity` | Full metadata and lifecycle state for a path |
| `get_graph` | Import/reference graph rooted at a file |
| `get_impact` | Reverse dependencies — what breaks if this file changes |
| `prepare_edit` | One call before an edit: impact summary, files used, likely tests, last commits, other worktrees and branches changing the same file |
| `get_history` | Lifecycle and content-change history for a file |
| `query_history_events` | File events, newest first, between UTC dates or since a time; cursor-paged |
| `find_symbol` | Where a function, class, struct or type is defined: `file:line` and its body, test code last |
| `get_file_content` | Read file text, a line window, or one definition (`symbol`); large files are capped (6k chars by default) with `next_start_line` and a hint |
| `build_context` | Compact, ranked context pack for a task |
| `find_duplicates` | Files sharing an identical content hash |
| `list_by_lifecycle` | Files filtered by lifecycle state |
| `list_saved_queries` | List named queries saved with `organon query save` |
| `run_saved_query` | Execute a saved query |
| `graph_stats` | Entity-graph statistics |

`query_files` uses `kind=route`, `functionality`, or `model`. For functionality
and model queries, `match_percent` is the number of distinct literal query terms
found in indexed text or the path, divided by the number of distinct query
terms and rounded down. Route percentages use exact route text or the longest
contiguous segment match. These percentages measure query coverage, not the
probability that a file is responsible for the functionality. Connected and
optional semantic candidates have no percentage. Results include a coverage
note because ignored, sensitive, unindexed, or truncated content may be absent.

`query_history_events` takes inclusive UTC `from_date` / `to_date` values
(`YYYY-MM-DD`) or `since` (unix seconds), with optional `event`, `path_prefix`,
`include_archive` and `limit`. Pages continue with the returned `next_cursor`,
which stays stable while new events arrive (`offset` still works). To ask
"what changed since I last looked", pass the previous response's `latest` as
`since`. Items carry the changed line and line counts, not the text (call
`get_history` for that); `archived` and `observation_gap` appear when true.

## Claude Code

Install the plugin from the marketplace:

```bash
claude plugin marketplace add andrii-su/organon
claude plugin install organon@organon
```

Or point Claude Code at the MCP server directly:

```bash
claude mcp add organon -- organon mcp --scope .
```

Then in-session: *"use organon to find what depends on src/auth.rs before we change it"*.

Claude Code defers MCP tools behind ToolSearch; organon marks its five core
tools to load upfront, so agents see them next to grep.
[docs/adoption.md](./docs/adoption.md) has the CLAUDE.md rule and the
smallest config (`--tools core`) that get agents to use them.

The `organon` binary must be on `PATH`. Other channels and their status are
tracked in [docs/marketplaces.md](./docs/marketplaces.md).

## CLI Reference

```bash
# ── Watcher & indexer ─────────────────────────────────────────
organon watch .                          # watch + auto-index (foreground)
organon watch /path --daemon             # detached background watcher
organon daemon list | status | logs <id> | stop <id>
organon daemon autostart install           # enable user service (configured roots)
organon daemon autostart uninstall         # disable user service
organon index [path] [--watch <secs>]    # Python indexer (vectors + relations)

# ── Inspect ───────────────────────────────────────────────────
organon stats
organon status <file>
organon ls --state active
organon find --state dormant --ext rs --larger-than-mb 10

# ── Search & context ──────────────────────────────────────────
organon search "query" --mode hybrid --explain
organon search --like src/auth.rs --limit 5
organon context "task" --scope . --budget 12000 --json
organon plan "change X" --file src/x.rs
organon related-tests src/auth.rs

# ── Graph & impact ────────────────────────────────────────────
organon graph src/main.rs --depth 2 --format mermaid
organon impact src/auth.rs --depth 3
organon history src/auth.rs --limit 20
organon history src/auth.rs --archive      # include older archived events
organon duplicates

# ── Maintenance ───────────────────────────────────────────────
organon health        # graph/index freshness
organon doctor        # diagnose install + Python deps
organon clean --dry-run
organon archive --dry-run
organon export --format json | csv | dot

# ── Change sources (git refs, WebDAV/Nextcloud, S3, Dropbox) ───────
organon source list
organon source sync [name]                 # mirror [[sources]] from config.toml

# ── Config, queries, workspaces ───────────────────────────────
organon init
organon query save stale-rs --state dormant --ext rs
organon query list | run <name> | show <name> | delete <name>
organon workspace add . --default
organon completions bash
```

Global flags: `--db <path>` (before the subcommand), `--quiet`, `-v` (info), `-vv` (debug).

## Architecture

```text
crates/
  organon-core/   Rust library — entity graph, lifecycle engine, SQLite, watcher, scanner
  organon-cli/    Rust binary `organon` — 20+ subcommands, modular dispatch, Python bridge
  organon-mcp/    Rust — MCP server (stdio + HTTP/SSE), 13 tools
ai/
  indexer.py      Orchestrates extraction → embedding → relation indexing
  embeddings/     Local semantic vectors via fastembed + LanceDB
  extractor/      Content extraction (text, PDF, code)
  relations/      Import/reference graph extraction
docs/             Landing site + agent integration guides
```

| Layer | Technology |
|---|---|
| Core | Rust — `notify`, `tokio`, `rusqlite` (FTS5) |
| MCP server | Rust — `rmcp`, `axum` (SSE) |
| Semantic vectors | Python — `fastembed`, `lancedb` |
| Content extraction | Python — text, PDF, code |
| Storage | SQLite + LanceDB — 100% on disk |

## Configuration

Config lives at `~/.organon/config.toml` (write defaults with `organon init`). Key environment variables:

| Variable | Purpose |
|---|---|
| `ORGANON_HOME` | Base dir for all state (db, vectors, config, queries) — full sandbox switch |
| `ORGANON_DB` | Override the SQLite graph path |
| `ORGANON_CONFIG` / `ORGANON_QUERIES` | Explicit overrides for config / saved queries |
| `ORGANON_PYTHON_PROJECT` | Path to the organon repo if the CLI or MCP server can't resolve it |
| `ORGANON_UV` | Path to `uv` for non-standard installs |

Defaults: `dormant_days=30`, `archive_days=90`, embed model `BAAI/bge-small-en-v1.5`, hybrid score `0.3 * fts + 0.7 * vector`.
Each file is embedded as chunks of up to 1,500 characters, preferably cut at
blank lines (up to 96 per file); a file scores as its best chunk, and re-indexing an
edited file embeds only the chunks that changed.

To keep the watcher running across logins, set absolute directories in
`[watch].roots` and run `organon daemon autostart install`. This installs a
per-user launchd service on macOS or systemd user service on Linux. The watcher
starts when that user logs in; it does not monitor files before login. The watcher
rescans these roots after each start and marks any downtime change as an
observation gap. `organon daemon autostart uninstall` removes the service.
Install from a stable binary path; the service records the current executable
path when installed. Both platforms write watcher output to
`~/.organon/daemon/watch-autostart.log` (or `$ORGANON_HOME/daemon/watch-autostart.log`).

```toml
[watch]
roots = ["/absolute/path/to/project"]

[history]
archive_after_days = 90
warn_at_mb = 100
```

`[history].archive_after_days` defaults to 90; the running watcher moves older
events to a cold table in the same local SQLite database. `get_history` only
reads active history unless `include_archive=true`; archived entries carry
`archived: true`. `[history].warn_at_mb` defaults to 100 and warns separately
for active and archived payload estimates. `organon stats` shows both sizes.
Archiving is a logical separation and does not shrink the database file.

`prepare_edit` also lists other git worktrees with uncommitted changes to the
file and local or fetched branches with commits to it that are not in `HEAD`
(`elsewhere`), so agents working side by side see a likely merge conflict
before they edit. Commits older than `[agents].elsewhere_window_days`
(default 14) are ignored; 0 turns the check off. No network calls: remote
branches are as fresh as the last `git fetch`.

On start, the watcher reconciles the index with the disk: files added, changed
(size or mtime) or deleted while it was not running are updated, moves keep
their history, and reads update the access time used for lifecycle. A root
that reconciles cleanly is not scanned again, so a warm start reads metadata
only. The first start, the first start after an upgrade, and every start with
`use_git_timestamps` hash all files. An edit that keeps the size and lands in
the same second as the indexed mtime is only seen at the next full scan or
change. It reconciles again every
`[watch].reconcile_interval_secs` seconds (default 300, `0` disables),
repairing any events it missed. MCP tools that depend on index completeness (`get_impact`,
`get_entity`, `search_files`, `search_similar`, `query_route_files`,
`graph_stats`) return an `index` field with `status` (`fresh` / `stale` /
`unknown`) and counts of unindexed, changed and deleted files under the session
scope; the check uses file metadata only and is cached for 30 seconds.
`get_impact` adds `warnings` when its result may be incomplete, and `get_entity`
returns `file_status` (`not_indexed` when the file exists but is missing from the
index).

## Development

```bash
# Rust
cargo build --release
cargo test --workspace --all-targets
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Python
uv run --group dev ruff check ai tests
uv run --group dev pytest
uv run python -m ai.indexer --health
```

The Rust CLI and MCP server invoke Python via `uv run --no-dev --project <organon-root> python -m ai.<module>`, run inside `<organon-root>`. The root comes from `ORGANON_PYTHON_PROJECT`, else from the location of the `organon` binary (a `setup.sh` symlink resolves to the repository). It is never taken from the current directory, so running `organon` inside another project cannot execute that project's code or create a venv in it. A binary copied out of the repository (for example from a release archive) needs `ORGANON_PYTHON_PROJECT`.

## Principles

- **Local-first** — nothing leaves your machine unless you wire up another tool.
- **Agent-native** — MCP and task context are first-class product surfaces.
- **Lifecycle-aware** — dormant, archived, and dead files stay visible to agents, not anonymous blobs.
- **Small surface area** — fewer workflows, a stronger core.

## Links

- [docs/agent-usage.md](./docs/agent-usage.md) — how agents use Organon
- [docs/claude-desktop.md](./docs/claude-desktop.md) — Claude Desktop setup
- [docs/cursor.md](./docs/cursor.md) — Cursor setup
- [docs/paseo.md](./docs/paseo.md) — MCP server for agents in the homelab Paseo pod
- [docs/marketplaces.md](./docs/marketplaces.md) — distribution & marketplace status
- [CONTRIBUTING.md](./CONTRIBUTING.md) — contributor workflow
- [Issues](https://github.com/andrii-su/organon/issues) — bugs, features, questions

## License

MIT
