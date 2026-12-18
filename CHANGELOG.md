# Changelog

Changes that MCP clients and scripts can see: fields added, dropped or
changed in tool answers, CLI output, config. Entries name the pull request;
the first release (`vX.Y.Z` tag) after its merge contains it.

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
