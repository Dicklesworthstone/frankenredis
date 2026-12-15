#!/usr/bin/env python3
"""Run a curated, non-vacuous slice of Redis 7.2.4's unmodified Tcl tests against FrankenRedis.

This is deliberately different from FrankenRedis's bespoke differential corpus. It executes
the upstream Redis test harness itself in external-server mode, pinned to the exact Redis
7.2.4 release commit, and fails if any selected test disappears, is skipped, runs twice, or
fails. A green result therefore means the named upstream assertions actually executed.

It is not a claim that the complete Redis test suite passes. The selected set avoids tests
that assert Redis's internal encodings/process topology rather than its client-visible API,
and is intended to grow monotonically.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REDIS_724_COMMIT = "d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7"
# SHA-256 content digest over unmodified Redis 7.2.4 `runtest`, `src/version.h`,
# and every `tests/**/*.tcl` file (205 files), used when `legacy_redis_code/redis`
# is a vendored non-git checkout without its own `.git` directory.
REDIS_724_TREE_SHA256 = "5a8e1a7bad4534e11fc5dfbb408a302ce410330ef417a7fc02bcf94924672c48"

SUITES: dict[str, tuple[str, ...]] = {
    "unit/type/string": (
        "SET and GET an item",
        "SET and GET an empty item",
        "SETNX target key missing",
        "SETNX target key exists",
        "GETDEL command",
        "MGET",
        "MGET against non existing key",
        "MGET against non-string key",
        "GETSET (set new value)",
        "GETSET (replace old value)",
        "MSET base case",
        "MSET/MSETNX wrong number of args",
        "STRLEN against non-existing key",
        "STRLEN against plain string",
    ),
    "unit/type/incr": (
        "INCR against non existing key",
        "INCR against key originally set with SET",
        "INCR over 32bit value",
        "INCRBY over 32bit value with over 32bit increment",
        "INCR fails against key with spaces (left)",
        "INCR fails against key with spaces (right)",
        "INCR fails against key with spaces (both)",
        "DECRBY negation overflow",
        "INCR fails against a key holding a list",
        "DECRBY over 32bit value with over 32bit increment, negative res",
        "DECRBY against key is not exist",
    ),
    "unit/keyspace": (
        "DEL against a single item",
        "Vararg DEL",
        "EXISTS",
        "Zero length value in key. SET/GET/EXISTS",
        "Non existing command",
        "RENAME basic usage",
        "RENAME against already existing key",
        "RENAMENX basic usage",
        "RENAMENX against already existing key",
        "RENAME against non existing source key",
        "RENAME where source and dest key are the same (existing)",
        "RENAMENX where source and dest key are the same (existing)",
        "RENAME where source and dest key are the same (non existing)",
    ),
    "unit/multi": (
        "MULTI / EXEC basics",
        "DISCARD",
        "Nested MULTI are not allowed",
        "WATCH inside MULTI is not allowed",
        "EXEC fails if there are errors while queueing commands #1",
        "If EXEC aborts, the client MULTI state is cleared",
        "EXEC works on WATCHed key not modified",
        "EXEC fail on WATCHed key modified (1 key of 1 watched)",
        "EXEC fail on WATCHed key modified (1 key of 5 watched)",
        "After successful EXEC key is no longer watched",
        "After failed EXEC key is no longer watched",
        "It is possible to UNWATCH",
        "UNWATCH when there is nothing watched works as expected",
        "FLUSHALL is able to touch the watched keys",
        "FLUSHALL does not touch non affected keys",
        "FLUSHDB is able to touch the watched keys",
        "FLUSHDB does not touch non affected keys",
        "DISCARD should clear the WATCH dirty flag on the client",
        "DISCARD should UNWATCH all the keys",
    ),
    "unit/protocol": (
        "Handle an empty query",
        "Negative multibulk length",
        "Out of range multibulk length",
        "Wrong multibulk payload header",
        "Negative multibulk payload length",
        "Out of range multibulk payload length",
        "Non-number multibulk payload length",
        "Multi bulk request not followed by bulk arguments",
        "Generic wrong number of args",
        "Unbalanced number of quotes",
        "raw protocol response",
        "raw protocol response - deferred",
        "raw protocol response - multiline",
        "test large number of args",
        "test argument rewriting - issue 9598",
    ),
}

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
OK_RE = re.compile(r"^\[ok\]: (.+) \(\d+ ms\)$")


def run_checked(cmd: list[str], cwd: Path | None = None) -> str:
    result = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, timeout=30)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise RuntimeError(f"command failed ({result.returncode}): {' '.join(cmd)}\n{detail}")
    return result.stdout.strip()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def compute_upstream_tree_sha256(upstream: Path) -> tuple[str, int]:
    files = [upstream / "runtest", upstream / "src" / "version.h"]
    files.extend(sorted((upstream / "tests").rglob("*.tcl")))
    h = hashlib.sha256()
    for p in files:
        if not p.is_file():
            raise RuntimeError(f"missing required upstream Redis 7.2.4 file: {p}")
        rel = p.relative_to(upstream).as_posix()
        data = p.read_bytes()
        h.update(f"{rel}\0{len(data)}\0".encode("utf-8"))
        h.update(data)
    return h.hexdigest(), len(files)


def verify_upstream(upstream: Path) -> str:
    helper = upstream / "tests" / "test_helper.tcl"
    runtest = upstream / "runtest"
    version_h = upstream / "src" / "version.h"
    if not helper.is_file() or not runtest.is_file() or not version_h.is_file():
        raise RuntimeError(
            f"{upstream} is not a Redis source tree with runtest, src/version.h, and tests/test_helper.tcl"
        )
    if (upstream / ".git").exists():
        head = run_checked(["git", "-C", str(upstream), "rev-parse", "HEAD"])
        if head != REDIS_724_COMMIT:
            raise RuntimeError(
                f"wrong Redis source revision: expected {REDIS_724_COMMIT}, got {head or '<empty>'}"
            )
        return "git_commit"
    version_text = version_h.read_text(encoding="utf-8", errors="replace")
    if 'REDIS_VERSION "7.2.4"' not in version_text:
        raise RuntimeError(f"wrong Redis version in {version_h}: expected 7.2.4")
    digest, file_count = compute_upstream_tree_sha256(upstream)
    if digest != REDIS_724_TREE_SHA256:
        raise RuntimeError(
            f"wrong Redis 7.2.4 content-tree SHA-256 ({file_count} files): "
            f"expected {REDIS_724_TREE_SHA256}, got {digest}"
        )
    return "content_tree_sha256"


def run_self_test(upstream: Path) -> int:
    mode = verify_upstream(upstream)
    print(f"self-test: live upstream verified via {mode}")
    with tempfile.TemporaryDirectory(prefix="fr-tcl-selftest-") as tmp:
        copy_root = Path(tmp) / "redis"
        (copy_root / "src").mkdir(parents=True)
        (copy_root / "tests").mkdir(parents=True)
        shutil.copy2(upstream / "runtest", copy_root / "runtest")
        shutil.copy2(upstream / "src" / "version.h", copy_root / "src" / "version.h")
        for tcl in (upstream / "tests").rglob("*.tcl"):
            dst = copy_root / tcl.relative_to(upstream)
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(tcl, dst)
        mode = verify_upstream(copy_root)
        if mode != "content_tree_sha256":
            raise RuntimeError(f"self-test expected content_tree_sha256, got {mode!r}")
        # Planted negative: mutate 1 byte of test_helper.tcl and confirm fail-closed.
        helper = copy_root / "tests" / "test_helper.tcl"
        helper.write_bytes(helper.read_bytes() + b"\n# tamper\n")
        try:
            verify_upstream(copy_root)
        except RuntimeError as exc:
            if "content-tree SHA-256" not in str(exc):
                raise RuntimeError(f"unexpected error: {exc}") from exc
            print("self-test: planted-negative tamper check rejected as expected")
            return 0
        raise RuntimeError("self-test FAILED: tampered upstream tree was accepted!")


def resp_ping_and_pid(port: int, expected_pid: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5) as sock:
            sock.settimeout(0.5)
            sock.sendall(b"*2\r\n$4\r\nINFO\r\n$6\r\nserver\r\n")
            buf = bytearray()
            while b"\r\n" not in buf:
                chunk = sock.recv(4096)
                if not chunk:
                    return False
                buf.extend(chunk)
            idx = buf.find(b"\r\n")
            header = bytes(buf[:idx])
            if not header.startswith(b"$"):
                return False
            body_len = int(header[1:])
            need = idx + 2 + body_len + 2
            while len(buf) < need:
                chunk = sock.recv(4096)
                if not chunk:
                    return False
                buf.extend(chunk)
            body = bytes(buf[idx + 2 : idx + 2 + body_len]).decode("latin-1")
            for line in body.splitlines():
                if line.startswith("process_id:"):
                    return int(line.split(":", 1)[1].strip()) == expected_pid
            return False
    except (OSError, ValueError):
        return False


def wait_ready(proc: subprocess.Popen[bytes], port: int) -> None:
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"FrankenRedis exited before listening (rc={proc.returncode})")
        if resp_ping_and_pid(port, proc.pid):
            return
        time.sleep(0.1)
    raise RuntimeError(f"FrankenRedis did not become ready on port {port} with pid {proc.pid}")


def parse_passed(output: str) -> list[str]:
    passed: list[str] = []
    for raw in output.splitlines():
        line = ANSI_RE.sub("", raw).strip()
        match = OK_RE.match(line)
        if match:
            passed.append(match.group(1))
    return passed


def run_unit(upstream: Path, port: int, unit: str, expected: tuple[str, ...]) -> dict[str, object]:
    cmd = [
        str(upstream / "runtest"),
        "--host", "127.0.0.1",
        "--port", str(port),
        "--clients", "1",
        "--ignore-encoding",
        "--single", unit,
    ]
    for name in expected:
        cmd.extend(["--only", name])
    result = subprocess.run(
        cmd,
        cwd=upstream,
        text=True,
        capture_output=True,
        timeout=180,
    )
    combined = result.stdout + ("\n" + result.stderr if result.stderr else "")
    passed = parse_passed(combined)
    expected_set = set(expected)
    passed_set = set(passed)
    duplicates = sorted(name for name in passed_set if passed.count(name) != 1)
    missing = sorted(expected_set - passed_set)
    unexpected = sorted(passed_set - expected_set)
    ok = result.returncode == 0 and not duplicates and not missing and not unexpected
    return {
        "unit": unit,
        "ok": ok,
        "exit_code": result.returncode,
        "expected_count": len(expected),
        "passed_count": len(passed),
        "missing": missing,
        "duplicates": duplicates,
        "unexpected": unexpected,
        "output": combined,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, default=Path("legacy_redis_code/redis"))
    parser.add_argument("--fr", type=Path)
    parser.add_argument("--port", type=int, default=29171)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--self-test", action="store_true", help="verify hermetic upstream integrity checks")
    args = parser.parse_args()

    try:
        if args.self_test:
            return run_self_test(args.upstream.resolve())
        if args.fr is None:
            raise RuntimeError("--fr is required unless --self-test is passed")
        verification_mode = verify_upstream(args.upstream.resolve())
        if not args.fr.is_file():
            raise RuntimeError(f"FrankenRedis binary not found: {args.fr}")
        fr_sha256 = sha256_file(args.fr.resolve())

        selected = sum(len(names) for names in SUITES.values())
        reports: list[dict[str, object]] = []
        with tempfile.TemporaryDirectory(prefix="fr-upstream-tcl-") as tmp:
            proc = subprocess.Popen(
                [str(args.fr.resolve()), "--port", str(args.port), "--save", ""],
                cwd=tmp,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                wait_ready(proc, args.port)
                for unit, names in SUITES.items():
                    print(f"upstream Tcl: {unit} ({len(names)} selected tests)")
                    report = run_unit(args.upstream.resolve(), args.port, unit, names)
                    reports.append(report)
                    status = "PASS" if report["ok"] else "FAIL"
                    print(
                        f"  {status}: {report['passed_count']}/{report['expected_count']} "
                        f"selected assertions executed"
                    )
                    if not report["ok"]:
                        if report["missing"]:
                            print(f"  missing: {report['missing']}", file=sys.stderr)
                        if report["duplicates"]:
                            print(f"  duplicates: {report['duplicates']}", file=sys.stderr)
                        if report["unexpected"]:
                            print(f"  unexpected: {report['unexpected']}", file=sys.stderr)
                        tail = str(report["output"]).splitlines()[-40:]
                        print("\n".join(tail), file=sys.stderr)
            finally:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)

        passed = sum(int(report["passed_count"]) for report in reports)
        all_ok = len(reports) == len(SUITES) and all(bool(report["ok"]) for report in reports)
        payload = {
            "schema_version": "fr_upstream_redis_tcl_fidelity/v1",
            "redis_version": "7.2.4",
            "redis_commit": REDIS_724_COMMIT,
            "redis_tree_sha256": REDIS_724_TREE_SHA256,
            "upstream_verification_mode": verification_mode,
            "frankenredis_binary": str(args.fr.resolve()),
            "frankenredis_binary_sha256": fr_sha256,
            "selected_count": selected,
            "passed_count": passed,
            "all_selected_executed_exactly_once": all_ok and passed == selected,
            "units": [
                {k: v for k, v in report.items() if k != "output"}
                for report in reports
            ],
        }
        if args.report:
            args.report.parent.mkdir(parents=True, exist_ok=True)
            args.report.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(
            f"UPSTREAM REDIS 7.2.4 TCL FIDELITY: {passed}/{selected} "
            f"selected upstream assertions passed"
        )
        return 0 if payload["all_selected_executed_exactly_once"] else 1
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        print(f"HARNESS FAILURE: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
