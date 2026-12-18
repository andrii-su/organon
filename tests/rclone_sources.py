"""Sync the S3 and WebDAV change sources against real servers (rclone).

The adapters' unit tests use fake HTTP servers. This check runs `organon
source sync` against `rclone serve s3` (real SigV4) and `rclone serve
webdav` on localhost: a first full sync, an update/delete/create round, a
no-op sync, and a wrong S3 secret, which must fail as an auth error.

Usage: python3 tests/rclone_sources.py <organon binary> [rclone binary]
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

KEY_ID = "ORGANONKEY"
SECRET = "organon-secret-for-tests"
DAV_USER = "organon"
DAV_PASSWORD = "dav-password-for-tests"


def free_port() -> int:
    """A TCP port nothing listens on right now."""
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_for_port(port: int, proc: subprocess.Popen[bytes], timeout: float = 20) -> None:
    """Block until `port` accepts connections, or fail if `proc` exits."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"rclone exited with {proc.returncode}")
        with socket.socket() as sock:
            if sock.connect_ex(("127.0.0.1", port)) == 0:
                return
        time.sleep(0.2)
    raise RuntimeError(f"rclone did not listen on {port}")


def write_tree(root: Path, files: dict[str, str]) -> None:
    """Write `files` (relative path -> text) under `root`."""
    for rel, text in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)


def mirror_files(mirror: Path) -> dict[str, str]:
    """Relative path -> text of every file in a mirror."""
    return {
        p.relative_to(mirror).as_posix(): p.read_text()
        for p in sorted(mirror.rglob("*"))
        if p.is_file()
    }


def sync(binary: Path, env: dict[str, str], name: str) -> tuple[int, str]:
    """Run `organon source sync <name> --json`; return code and output."""
    proc = subprocess.run(
        [str(binary), "source", "sync", name, "--json"],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    return proc.returncode, proc.stdout + proc.stderr


def report(output: str) -> dict[str, object]:
    """The sync report of a successful single-source `--json` run."""
    start = output.index("[")
    rows = json.loads(output[start : output.rindex("]") + 1])
    assert len(rows) == 1 and "report" in rows[0], output
    return dict(rows[0]["report"])


def check(cond: bool, message: str) -> None:
    """Fail the run with `message` unless `cond` holds."""
    if not cond:
        raise AssertionError(message)


def run(binary: Path, rclone: str, tmp: Path) -> None:
    """The whole check, in `tmp`."""
    s3_data, dav_data = tmp / "s3", tmp / "dav"
    s3_files = {"R&D plan.md": "plan\n", "a b+c.txt": "spaces and plus\n", "sub/deep.md": "deep\n"}
    dav_files = {"notes.md": "notes\n", "sub/x.md": "x\n", "Ünïcode.md": "u\n"}
    write_tree(s3_data / "bucket", s3_files)
    write_tree(dav_data, dav_files)

    s3_port, dav_port = free_port(), free_port()
    # rclone's caches would hide changes for minutes; turn them off.
    no_cache = ["--dir-cache-time", "0s"]
    servers = [
        subprocess.Popen(
            [
                rclone,
                "serve",
                "s3",
                "--addr",
                f"127.0.0.1:{s3_port}",
                *no_cache,
                "--auth-key",
                f"{KEY_ID},{SECRET}",
                str(s3_data),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ),
        subprocess.Popen(
            [
                rclone,
                "serve",
                "webdav",
                "--addr",
                f"127.0.0.1:{dav_port}",
                *no_cache,
                "--user",
                DAV_USER,
                "--pass",
                DAV_PASSWORD,
                str(dav_data),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ),
    ]
    try:
        wait_for_port(s3_port, servers[0])
        wait_for_port(dav_port, servers[1])
        home = tmp / "home"
        home.mkdir()
        (home / "config.toml").write_text(
            f"""
[[sources]]
name = "s3"
kind = "s3"
url = "http://127.0.0.1:{s3_port}/bucket"
access_key_env = "T_KEY_ID"
secret_key_env = "T_SECRET"

[[sources]]
name = "dav"
kind = "webdav"
url = "http://127.0.0.1:{dav_port}/"
user = "{DAV_USER}"
password_env = "T_DAV_PASSWORD"
"""
        )
        env = {
            **os.environ,
            "ORGANON_HOME": str(home),
            "T_KEY_ID": KEY_ID,
            "T_SECRET": SECRET,
            "T_DAV_PASSWORD": DAV_PASSWORD,
        }
        mirrors = {"s3": home / "sources/s3/files", "dav": home / "sources/dav/files"}
        expected = {"s3": dict(s3_files), "dav": dict(dav_files)}
        data = {"s3": s3_data / "bucket", "dav": dav_data}

        for name in ("s3", "dav"):
            code, out = sync(binary, env, name)
            check(code == 0, f"{name}: first sync failed:\n{out}")
            check(report(out)["created"] == 3, f"{name}: first sync:\n{out}")
            check(mirror_files(mirrors[name]) == expected[name], f"{name}: mirror differs")

        # Update one file, delete one, add one. Sleep first: rclone's ETags
        # come from size and modification time.
        time.sleep(1.1)
        for name in ("s3", "dav"):
            first, second = list(expected[name])[:2]
            write_tree(data[name], {first: "changed\n", "new/added.md": "added\n"})
            (data[name] / second).unlink()
            expected[name][first] = "changed\n"
            expected[name]["new/added.md"] = "added\n"
            del expected[name][second]
            code, out = sync(binary, env, name)
            check(code == 0, f"{name}: second sync failed:\n{out}")
            r = report(out)
            check(
                (r["updated"], r["deleted"], r["created"]) == (1, 1, 1),
                f"{name}: second sync:\n{out}",
            )
            check(
                mirror_files(mirrors[name]) == expected[name],
                f"{name}: mirror differs after changes",
            )

            code, out = sync(binary, env, name)
            r = report(out)
            check(
                code == 0 and (r["created"], r["updated"], r["deleted"]) == (0, 0, 0),
                f"{name}: no-op:\n{out}",
            )

        code, out = sync(binary, {**env, "T_SECRET": "wrong"}, "s3")
        check(code != 0 and "authentication failed" in out, f"wrong secret:\n{out}")
        code, out = sync(binary, {**env, "T_DAV_PASSWORD": "wrong"}, "dav")
        check(code != 0 and "authentication failed" in out, f"wrong password:\n{out}")
    finally:
        for proc in servers:
            proc.kill()
            proc.wait()


def main() -> int:
    """Entry point: binary path, optional rclone path."""
    binary = Path(sys.argv[1]).resolve()
    rclone = sys.argv[2] if len(sys.argv) > 2 else "rclone"
    with tempfile.TemporaryDirectory() as tmp:
        try:
            run(binary, rclone, Path(tmp))
        except AssertionError as err:
            print(f"FAIL: {err}", file=sys.stderr)
            return 1
    print("ok: S3 and WebDAV sources against rclone")
    return 0


if __name__ == "__main__":
    sys.exit(main())
