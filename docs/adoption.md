# Getting agents to call organon

Registering the MCP server used not to be enough. In Claude Code, MCP tools
are deferred: the agent sees only their names and must load them with
ToolSearch first, while Grep, Glob and Bash are always loaded. With every
organon tool deferred, agents with grep available called organon in 0 of 36
runs (2026-12-19), even with the server's routing instructions. With the
core tools loaded upfront they called it in 9 of 12, and in 10 of 12 with
the CLAUDE.md rule below, at about grep's cost
([benchmarks](benchmarks/README.md)).

## 1. Load the core tools upfront

The server marks its five core tools (`search_files`, `find_symbol`,
`get_file_content`, `get_impact`, `prepare_edit`) with
`_meta["anthropic/alwaysLoad"]`, so Claude Code loads them from the first
turn and defers only the other 13. The plain registration is enough:

```bash
claude mcp add organon -- organon mcp --scope .
```

(This needs an organon release with this change; older servers have every
tool deferred. A server entry with `"alwaysLoad": false` defers them again.)

For the smallest context, serve only the core tools and load the server
upfront. Project `.mcp.json`:

```json
{
  "mcpServers": {
    "organon": {
      "command": "organon",
      "args": ["mcp", "--scope", ".", "--tools", "core"],
      "alwaysLoad": true
    }
  }
}
```

`--tools core` is about 19k characters of tool JSON, against 45k for all 18
tools; tools left out are neither listed nor callable. `--tools` also takes
`all` (the default) or a comma-separated list (`--tools core,get_history`).

## 2. A rule in the project's CLAUDE.md

The server's own instructions say the same thing, but agents weigh project
notes more. Paste this into `CLAUDE.md` (or `AGENTS.md`):

<!-- adoption-snippet:start -->
```markdown
## Code navigation: organon

This repository is indexed by organon (MCP server `organon`). Use it first
for questions about code structure; use grep only for an exact string you
already know:

- what imports or depends on a file, directly or transitively, and which
  tests exercise it: `get_impact` (one call, all levels);
- before editing a file: `prepare_edit` (dependents, risk, likely tests,
  last commits);
- where a function, class or type is defined: `find_symbol` (returns the
  body, so no second read);
- read one function or a line range: `get_file_content` with `symbol` or
  `start_line`/`end_line`;
- files about a topic when you don't know the exact words: `search_files`
  (returns the matching lines).
```
<!-- adoption-snippet:end -->

The Claude Code plugin (`plugins/organon`) adds this rule for you: its
SessionStart hook prints `plugins/organon/hooks/organon-rule.md`, which a
test keeps identical to the block above. `tools/live_bench.py` reads the
block between the `adoption-snippet` markers for its `adopt` arm, so the
benchmark measures exactly this text.

## 3. Keep the index fresh

An agent that gets one stale answer stops trusting the tool. Run the watcher
for the workspace (`organon watch . --daemon`; `organon daemon autostart
install` restarts it after login), and `organon index` after large changes. Answers carry `index.status` and
`warnings`; the rule above does not need to mention them, the tool
descriptions do.

## Optional: a hook

If agents still reach for grep on structural questions, a `PreToolUse`
hook can remind them at the moment they do. It does not block grep. In
`.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Grep",
        "hooks": [
          {
            "type": "command",
            "command": "printf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"additionalContext\":\"For who-imports-this, tests-for-this or where-is-X-defined, organon get_impact / find_symbol answer in one call.\"}}'"
          }
        ]
      }
    ]
  }
}
```

The hook adds tokens to every grep call, and the benchmark does not cover
it; start with 1 and 2.

## Other clients

Cursor, Claude Desktop and other MCP clients load tools upfront, so step 1
is only `--tools core` if you want a smaller tool list (they ignore
`_meta`); step 2 goes in the client's rules file (`.cursor/rules`,
`AGENTS.md`).
