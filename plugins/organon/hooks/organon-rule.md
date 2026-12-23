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
