# Getting agents to call organon

Registering the MCP server is not enough. In Claude Code, MCP tools are
deferred: the agent sees only their names and must load them with ToolSearch
first, while Grep, Glob and Bash are always loaded. In our live runs
(Sonnet, headless) agents with grep available called organon in 0 of 24
runs, with and without the server's routing instructions
([benchmarks](benchmarks/README.md)).

Three things change that. Use all three.

## 1. Load the core tools upfront

Serve the five tools that beat grep (`--tools core`) and mark the server
`alwaysLoad`, so Claude Code puts their schemas in context from the first
turn instead of deferring them. Project `.mcp.json`:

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

Or from the command line:

```bash
claude mcp add organon --scope project -- organon mcp --scope . --tools core
# then add "alwaysLoad": true to the organon entry in .mcp.json
```

`core` is `search_files`, `find_symbol`, `get_file_content`, `get_impact`
and `prepare_edit`: about 19k characters of tool JSON, against 45k for all
18 tools. `--tools` also takes `all` (the default) or a comma-separated list
(`--tools core,get_history`). Tools left out are neither listed nor callable.

Without `alwaysLoad`, keep the default `all`: deferred tools cost nothing
until loaded, and the agent can find any of them with ToolSearch.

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

`tools/live_bench.py` reads the block between the `adoption-snippet` markers
for its `adopt` arm, so the benchmark measures exactly this text.

## 3. Keep the index fresh

An agent that gets one stale answer stops trusting the tool. Run the watcher
for the workspace (`organon watch . --daemon`, or `organon daemon`), and
`organon index` after large changes. Answers carry `index.status` and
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
is only `--tools core` if you want a smaller tool list; step 2 goes in the
client's rules file (`.cursor/rules`, `AGENTS.md`).
