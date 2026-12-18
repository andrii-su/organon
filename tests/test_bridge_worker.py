"""Worker mode of ai.bridge: many requests, one process."""

import io
import json
import os
import subprocess
import sys
from pathlib import Path

from ai.bridge import serve

ROOT = Path(__file__).resolve().parents[1]


def _serve(lines: list[str], idle_seconds: float = 5.0) -> list[dict]:
    read_fd, write_fd = os.pipe()
    os.write(write_fd, "".join(line + "\n" for line in lines).encode())
    os.close(write_fd)
    out = io.StringIO()
    try:
        assert serve(read_fd, out, idle_seconds) == 0
    finally:
        os.close(read_fd)
    ready, *replies = [json.loads(line) for line in out.getvalue().splitlines()]
    assert ready == {"ready": True}
    return replies


def test_answers_each_request_in_order(tmp_path):
    a = tmp_path / "a.txt"
    a.write_text("alpha")
    b = tmp_path / "b.txt"
    b.write_text("beta")
    replies = _serve(
        [
            json.dumps({"op": "extract_text", "path": str(a)}),
            json.dumps({"op": "extract_text", "path": str(b)}),
        ]
    )
    assert [r["ok"]["content"] for r in replies] == ["alpha", "beta"]


def test_bad_request_reports_error_and_keeps_serving(tmp_path):
    a = tmp_path / "a.txt"
    a.write_text("alpha")
    replies = _serve(
        ["not json", json.dumps({"op": "nope"}), json.dumps({"op": "extract_text", "path": str(a)})]
    )
    assert "error" in replies[0]
    assert "unknown bridge op" in replies[1]["error"]
    assert replies[2]["ok"]["content"] == "alpha"


def test_idle_timeout_ends_worker():
    read_fd, write_fd = os.pipe()
    try:
        assert serve(read_fd, io.StringIO(), idle_seconds=0.05) == 0
    finally:
        os.close(read_fd)
        os.close(write_fd)


def test_worker_process_keeps_stdout_for_replies(tmp_path):
    a = tmp_path / "a.txt"
    a.write_text("alpha")
    proc = subprocess.run(
        [sys.executable, "-m", "ai.bridge", "--serve", "--idle-seconds", "5"],
        input=json.dumps({"op": "extract_text", "path": str(a)}) + "\n",
        capture_output=True,
        text=True,
        cwd=ROOT,
        timeout=60,
        check=True,
    )
    ready, reply = proc.stdout.splitlines()
    assert json.loads(ready) == {"ready": True}
    assert json.loads(reply)["ok"]["content"] == "alpha"


def test_unserializable_result_is_an_error_reply(monkeypatch):
    import ai.bridge

    monkeypatch.setattr(ai.bridge, "_run", lambda args: {"x": object()})
    replies = _serve([json.dumps({"op": "anything"})])
    assert "TypeError" in replies[0]["error"]
