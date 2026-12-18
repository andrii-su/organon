# Changelog

Changes that MCP clients and scripts can see: fields added, dropped or
changed in tool answers, CLI output, config. Every merge to `main` is
released (`vX.Y.Z` tags), so entries name the pull request; the release that
first contains it is the next tag after its merge.

## search_files: smaller explanations (#294)

Contract change in `search_files`, `search_similar` and `run_saved_query` hits:

- `explanation.text_preview` is no longer returned. It was the first ~500
  characters of the indexed chunk, not the part that matched; read the file
  (or the `lines` of a hit) instead. `build_context` still uses it internally.
- `explanation.matched_terms` is left out when empty, and
  `explanation.path_match` when false. Treat a missing field as `[]` /
  `false`.
- `score` and the explanation's numeric fields are rounded to 3 decimals.
