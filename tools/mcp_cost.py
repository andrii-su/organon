"""Measure what MCP tool calls cost an agent: latency and response size.

Usage:
    python3 tools/mcp_cost.py <organon-binary> <scope> <calls.json> [--repeat N]

`calls.json` (example: tools/mcp_cost_calls.json) is a list of {"name": str, "arguments": dict}. Paths in arguments
may use the placeholder "{scope}". One MCP stdio session serves all calls, as
in a real agent session. The first round warms caches and is not reported.

Output (JSON on stdout), one row per call:
    name, args, ms_median, bytes (text content the model reads), est_tokens
    (bytes / 4, a rough rule for English and code), error.
"""

from __future__ import annotations

import argparse
import json
import statistics
import subprocess
import time
from pathlib import Path


class Session:
    """A minimal line-delimited JSON-RPC client for `organon mcp`."""

    def __init__(self, binary: str, scope: str) -> None:
        self.proc = subprocess.Popen(
            [binary, "mcp", "--scope", scope],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        self.next_id = 1
        self.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "mcp-cost", "version": "1"},
            },
        )
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send(self, message: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()

    def call(self, method: str, params: dict) -> dict:
        request_id = self.next_id
        self.next_id += 1
        self._send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        assert self.proc.stdout is not None
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("MCP server exited")
            message = json.loads(line)
            if message.get("id") == request_id:
                return message

    def close(self) -> None:
        self.proc.terminate()
        self.proc.wait(timeout=5)


def text_bytes(response: dict) -> tuple[int, str | None]:
    """Bytes of text content in a tools/call response, and the error if any."""
    if "error" in response:
        return 0, response["error"].get("message", "error")
    result = response["result"]
    size = sum(len(c.get("text", "").encode()) for c in result.get("content", []))
    error = result["content"][0].get("text") if result.get("isError") else None
    return size, error


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("scope")
    parser.add_argument("calls")
    parser.add_argument("--repeat", type=int, default=5)
    args = parser.parse_args()

    scope = str(Path(args.scope).resolve())
    raw = Path(args.calls).read_text().replace("{scope}", scope)
    calls = json.loads(raw)
    session = Session(args.binary, scope)
    rows = []
    try:
        for call in calls:
            params = {"name": call["name"], "arguments": call.get("arguments", {})}
            session.call("tools/call", params)  # warm-up
            times, size, error = [], 0, None
            for _ in range(args.repeat):
                started = time.perf_counter()
                response = session.call("tools/call", params)
                times.append((time.perf_counter() - started) * 1000)
                size, error = text_bytes(response)
            rows.append(
                {
                    "name": call["name"],
                    "args": call.get("arguments", {}),
                    "ms_median": round(statistics.median(times), 1),
                    "bytes": size,
                    "est_tokens": size // 4,
                    "error": error,
                }
            )
    finally:
        session.close()
    print(json.dumps(rows, indent=1))


if __name__ == "__main__":
    main()
