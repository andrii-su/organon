# Changelog

Changes that MCP clients and scripts can see: fields added, dropped or
changed in tool answers, CLI output, config. Entries name the pull request;
the first release (`vX.Y.Z` tag) after its merge contains it.

## Vector search: files are embedded in chunks (PR pending)

- Vector and hybrid search now see a whole file, not its first ~512
  tokens: each file is embedded as overlapping chunks of ~1,500 characters
  (up to ~125,000 characters per file) and a hit scores as its best chunk.
  A topic deep inside a large file is now found.
- `search_similar` compares files by the mean of their chunk vectors.
- Upgrade: the old one-vector-per-file table is dropped, and the next
  `organon index` embeds every file again. Until it has run, vector search
  returns nothing and hybrid search is full-text only. Indexing embeds more
  text (about 6× for this repository) and the vector store grows with it.

## search_files: smaller explanations (#294)

Contract change in `search_files`, `search_similar` and `run_saved_query` hits:

- `explanation.text_preview` is no longer returned. It was the first ~500
  characters of the indexed chunk, not the part that matched; read the file
  (or the `lines` of a hit) instead. `build_context` still uses it internally.
- `explanation.matched_terms` is left out when empty, and
  `explanation.path_match` when false. Treat a missing field as `[]` /
  `false`.
- `score` and the explanation's numeric fields are rounded to 3 decimals.
