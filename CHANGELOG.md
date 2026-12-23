# Changelog

Changes that MCP clients and scripts can see: fields added, dropped or
changed in tool answers, CLI output, config. Entries name the pull request;
the first release (`vX.Y.Z` tag) after its merge contains it.

## Core tools load upfront in Claude Code; `organon mcp --tools` (PR: feat/mcp-core-tools)

`search_files`, `find_symbol`, `get_file_content`, `get_impact` and
`prepare_edit` now carry `_meta: {"anthropic/alwaysLoad": true}` in
`tools/list`. Claude Code loads these five upfront instead of deferring
them behind ToolSearch (a server entry with `"alwaysLoad": false` still
defers them); other clients ignore the key.

New flag `--tools core|all|<name,name,...>` (default `all`, unchanged).
`core` serves `search_files`, `find_symbol`, `get_file_content`,
`get_impact` and `prepare_edit` (~19k characters of tool JSON instead of
~45k), for a server-level `"alwaysLoad": true`; tools left out are
neither listed nor callable, and the server `instructions` name only the
tools served. Descriptions of `search_files`, `find_symbol`,
`get_file_content` and `get_impact` now say when they beat grep.
See [docs/adoption.md](docs/adoption.md).

Claude Code plugin 0.2.0: a SessionStart hook adds that page's
code-navigation rule (~700 characters) to every new, cleared or compacted
session.

## MCP server instructions: when to use organon instead of grep (#312)

The `instructions` in the initialize answer were one generic sentence. They
now list which tool answers which question (`prepare_edit`, `get_impact`,
`find_symbol`, `get_file_content` with `symbol`, `search_files`), when grep
is the better choice, and how to load deferred tools in Claude Code. Clients
that show server instructions to the model (Claude Code does) get ~750 more
characters of context per session. `search_files` is described as returning matching lines (#298).

## run_saved_query, query_files: fallback warning (#308)

Added `warnings` (left out when empty) to `run_saved_query` and
`query_files` answers. Without the Python layer, a saved vector or hybrid
search and `query_files` semantic candidates run as full-text search; the
warning now says so, as `search_files` already did.

## search_files: smaller explanations (#294)

Contract change in `search_files`, `search_similar` and `run_saved_query` hits:

- `explanation.text_preview` is no longer returned. It was the first ~500
  characters of the indexed chunk, not the part that matched; read the file
  (or the `lines` of a hit) instead. `build_context` still uses it internally.
- `explanation.matched_terms` is left out when empty, and
  `explanation.path_match` when false. Treat a missing field as `[]` /
  `false`.
- `score` and the explanation's numeric fields are rounded to 3 decimals.
