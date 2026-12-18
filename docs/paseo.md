# Organon in Paseo

How organon runs as the MCP server for the coding agents in the homelab
Paseo pod (`k8s/manifests/paseo` in `andrii-su/homelab`). The manifests
live in homelab; this page explains the design and how to check it.

## Shape

```
pod paseo-0
├─ init  organon-bin       copies /usr/local/bin/organon into an emptyDir
├─ paseo (agents)          Claude Code runs `/opt/organon/bin/organon mcp`
│                          per session (stdio), FTS + graph + history,
│                          reads /workspace/.organon/entities.db
├─ organon-watch           `organon watch --no-index`: Rust scan of
│                          /home/paseo/.paseo/worktrees (graph, history)
└─ organon-indexer         `organon index --watch 60`: Python layer,
                           text, FTS, relations, embeddings
both write /workspace/.organon; all three read /etc/organon/config.toml
```

- **One indexer, many readers.** Two sidecars run the published image
  (`ghcr.io/andrii-su/organon`), which already has the Python layer. Each
  has its own memory limit, so indexing cannot take the agents' 10 Gi,
  and Kubernetes restarts each on its own (a crashed Python indexer is not
  hidden behind a healthy watcher). Agents only read the index.
- **Shared watch root.** A ConfigMap `organon-config` holds `config.toml`
  with `[watch] roots = ["/home/paseo/.paseo/worktrees"]`; every container
  points `ORGANON_CONFIG` at it. The watcher takes its root from there, and
  agents' sessions use it to know their worktree is watched (otherwise
  every answer says the scope is not under a watched root).
- **No Python in the agent container.** The Paseo image is left as it is;
  an init container copies the organon binary (Debian bookworm, glibc
  2.36, same as the Paseo image) into an `emptyDir`. Without the Python
  layer, `search_files` and `build_context` use full-text search and say
  so in `warnings` (organon #288); graph, impact, history, `prepare_edit`
  and file content work fully.
- **Scope per agent.** The MCP server is started without `--scope`, so
  each session is scoped to the directory Claude Code starts it in: the
  agent's worktree. Paths in requests may be relative to it.
- **Same version everywhere.** The init container and the sidecar use the
  same image tag and digest, so reader and writer agree on the database
  schema. Renovate bumps both together.

## Resources (measured)

On a copy of this repository (144 files), debug build:

| Process | Peak memory | Time |
|---|---|---|
| `organon watch --no-index` (Rust scan) | 34 MB | — |
| `organon index` (embeddings, relations, FTS) | 581 MB | 35 s |
| MCP session, full-text search | 38 MB | 13 ms per query |
| MCP session, hybrid search (Python worker per session) | 438 MB | 1.3 s per query, cold |

So the agents stay on full-text search: a semantic worker per session
would cost ~0.4 GB each with several agents at once. `organon-indexer` gets
`requests: 256Mi`, `limits: 1536Mi` (headroom for larger repositories and
embedding batches of 16 files); `organon-watch` gets `limits: 256Mi`.

Disk: the index for this repository is ~3 MB plus vectors; the embedding
model (`BAAI/bge-small-en-v1.5`) is ~130 MB, downloaded once into
`/workspace/.organon/hf-cache`. Worktrees on the home volume (3 Gi) are
only read; all organon state is on the workspace volume (10 Gi).
`target/`, `node_modules/`, `.venv/` and `.git/` are never indexed.

## Configuration

Agent side (`claude/paseo/config.json` in homelab, applied by
`claude-sync`):

```json
"organon": {
  "type": "stdio",
  "command": "/opt/organon/bin/organon",
  "args": ["mcp"],
  "env": {
    "ORGANON_HOME": "/workspace/.organon",
    "ORGANON_CONFIG": "/etc/organon/config.toml"
  }
}
```

plus `mcp__organon` in the managed permission policy
(`claude-policy.yaml`), or agents ask before every call.

Sidecars:

- `organon-watch`: `command: [organon, watch, --no-index]`;
  `organon-indexer`: `command: [organon, index, --watch, '60']` (no path:
  it indexes every entity in the database).
- Both: `ORGANON_HOME=/workspace/.organon`,
  `ORGANON_CONFIG=/etc/organon/config.toml`. Indexer: `HF_HOME` and
  `FASTEMBED_CACHE_PATH` under it, `UV_CACHE_DIR` under it too.
- `UV_NO_SYNC=1`: the image's virtual environment is complete and owned by
  root; `uv run` must not try to update it as uid 1000.
- `runAsUser: 1000`, `runAsGroup: 1000`: the agents (uid 1000) must be
  able to write SQLite's `-wal`/`-shm` files next to the database.

## Check after a deploy

```bash
kubectl -n paseo logs paseo-0 -c organon-watch | tail       # "indexed N files" from the scan
kubectl -n paseo logs paseo-0 -c organon-indexer | tail     # Python indexer passes
kubectl -n paseo get pod paseo-0 -o jsonpath='{.status.containerStatuses[*].restartCount}'
```

In an agent session: `graph_stats` (entity count > 0), then
`search_files` with a word from the worktree, and `prepare_edit` on a file.
A warning about full-text search is expected; an error is not.

## Limits and next steps

- New worktrees are indexed by the watcher as they appear; the first
  minutes of a fresh worktree may return partial results (`index.status`
  says so).
- Semantic search for agents would need the Python layer in the Paseo
  image or an HTTP MCP endpoint on the sidecar (`organon mcp --sse`) with
  per-request path prefixes. Not worth the memory yet.
- "Who else is changing this file" across worktrees (several agents on one
  repository) builds on this shared index; see the multi-agent design.
