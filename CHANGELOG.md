# Changelog

Changes that MCP clients and scripts can see: fields added, dropped or
changed in tool answers, CLI output, config. Entries name the pull request;
the first release (`vX.Y.Z` tag) after its merge contains it.

## Vector search: files are embedded in chunks (#313)

- Vector and hybrid search now see a whole file, not its first ~512
  tokens: each file is embedded as chunks of up to 1,500 characters,
  preferably cut at blank lines (up to 96 per file, roughly 100,000
  characters), and a hit
  scores as its best chunk. A topic deep inside a large file is now found.
  Hits' `text_preview` (used by `build_context`) is the start of that chunk.
- Re-indexing an edited file embeds only the chunks the edit changed
  (vectors are reused by chunk hash), so a query-time refresh of a large
  file stays cheap.
- `search_similar` compares files by the mean of their chunk vectors.
- Lockfiles (`uv.lock`, `Cargo.lock`, `package-lock.json`,
  `pnpm-lock.yaml`, `yarn.lock`, `poetry.lock`) are no longer embedded:
  vector search and `search_similar` never return them, and vectors from an
  earlier index are removed on the next `organon index`. They stay in
  full-text search. `organon health` counts them as not embeddable.
- Upgrade: the old one-vector-per-file table is dropped, and the next
  `organon index` embeds every file again. Until it has run, vector search
  sees only the files that query-time refresh has embedded (up to 50 per
  query), and the first searches are slower. Indexing embeds more text
  (about 6× for this repository) and the vector store grows with it.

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
