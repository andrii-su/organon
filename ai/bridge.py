"""Argument-safe bridge between the Rust CLI/MCP server and the Python AI layer.

The Rust side used to build a `python -c "...{query}..."` snippet by
interpolating user-controlled strings (search queries, file paths) into Python
source with Rust's Debug formatting. Rust Debug escaping is not Python string
escaping, so control characters produced invalid Python and the whole call
failed — and interpolating untrusted input into source is an injection-shaped
boundary regardless.

This module removes the boundary entirely: the Rust side sets a single
`ORGANON_BRIDGE_ARGS` environment variable to a JSON object and runs
`python -m ai.bridge`. No caller data ever touches Python source.

Request shape (JSON in ORGANON_BRIDGE_ARGS):
    {"op": "search", "query": str, "limit": int, "db_path": str|null,
     "path_prefix": str|null}
    {"op": "search_by_path", "path": str, "limit": int, "db_path": str|null,
     "path_prefix": str|null}
    {"op": "extract_text", "path": str}

The result (a JSON value) is printed to stdout.

Worker mode (`python -m ai.bridge --serve`) keeps one process, and the loaded
embedding model, alive for many requests: it reads one JSON request per line on
stdin and writes one JSON line per request to stdout, either {"ok": result} or
{"error": message}. It exits on EOF or after `--idle-seconds` without input, so
an idle MCP server does not hold the model in memory.
"""

import argparse
import contextlib
import json
import os
import select
import sys

ARGS_ENV = "ORGANON_BRIDGE_ARGS"
DEFAULT_IDLE_SECONDS = 600.0


def _run(args: dict) -> object:
    op = args.get("op")
    if op == "search":
        if args.get("graph_db"):
            from pathlib import Path

            from ai.freshness import search_fresh

            return search_fresh(
                args["query"],
                args["limit"],
                args.get("db_path"),
                args.get("path_prefix"),
                Path(args["graph_db"]),
            )
        from ai.embeddings.store import search

        return search(
            args["query"],
            limit=args["limit"],
            db_path=args.get("db_path"),
            path_prefix=args.get("path_prefix"),
        )
    if op == "search_by_path":
        from ai.embeddings.store import search_by_path

        if args.get("graph_db"):
            from pathlib import Path

            from ai.freshness import search_by_path_fresh

            return search_by_path_fresh(
                args["path"],
                args["limit"],
                args.get("db_path"),
                args.get("path_prefix"),
                Path(args["graph_db"]),
            )
        return search_by_path(
            args["path"],
            limit=args["limit"],
            db_path=args.get("db_path"),
            path_prefix=args.get("path_prefix"),
        )
    if op == "extract_text":
        from ai.extractor.extract import extract_text

        text = extract_text(args["path"]) or ""
        return {"path": args["path"], "content": text, "chars": len(text)}
    raise ValueError(f"unknown bridge op: {op!r}")


def _read_lines(fd: int, idle_seconds: float):
    """Yield complete lines from `fd`; stop on EOF or `idle_seconds` of silence.

    Reads the raw descriptor so `select` sees every pending byte (a buffered
    text stream can hold a request that `select` no longer reports).
    """
    buffer = b""
    while True:
        while b"\n" not in buffer:
            ready, _, _ = select.select([fd], [], [], idle_seconds)
            if not ready:
                return
            chunk = os.read(fd, 65536)
            if not chunk:
                return
            buffer += chunk
        line, buffer = buffer.split(b"\n", 1)
        yield line


def serve(in_fd: int | None = None, out=None, idle_seconds: float = DEFAULT_IDLE_SECONDS) -> int:
    """Answer line-delimited JSON requests until EOF or an idle timeout."""
    in_fd = sys.stdin.fileno() if in_fd is None else in_fd
    out = sys.stdout if out is None else out
    # Tells the caller this layer speaks the protocol; a layer without
    # worker mode exits before writing it.
    out.write(json.dumps({"ready": True}) + "\n")
    out.flush()
    for line in _read_lines(in_fd, idle_seconds):
        if not line.strip():
            continue
        try:
            # Libraries that print (download progress) must not corrupt replies.
            with contextlib.redirect_stdout(sys.stderr):
                text = json.dumps({"ok": _run(json.loads(line))})
        except Exception as e:  # one bad request must not end the worker
            text = json.dumps({"error": f"{type(e).__name__}: {e}"})
        out.write(text + "\n")
        out.flush()
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Organon Rust-to-Python bridge")
    parser.add_argument("--serve", action="store_true", help="answer JSON lines on stdin")
    parser.add_argument("--idle-seconds", type=float, default=DEFAULT_IDLE_SECONDS)
    options = parser.parse_args()
    if options.serve:
        return serve(idle_seconds=options.idle_seconds)
    raw = os.environ.get(ARGS_ENV)
    if not raw:
        print(f"{ARGS_ENV} not set", file=sys.stderr)
        return 2
    try:
        args = json.loads(raw)
    except json.JSONDecodeError as e:
        print(f"invalid {ARGS_ENV} JSON: {e}", file=sys.stderr)
        return 2
    print(json.dumps(_run(args)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
