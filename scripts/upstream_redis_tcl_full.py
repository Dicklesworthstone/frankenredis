#!/usr/bin/env python3
"""Run Redis 7.2.4's complete default Tcl suite against FrankenRedis in external mode.

Redis's own test harness has first-class support for an external server via --host/--port.
This runner deliberately does not copy or translate the Tcl tests: it executes the pinned,
unmodified Redis 7.2.4 test tree itself. Tests tagged by upstream as external:skip are
ignored by upstream's own tags_acceptable logic; every default test unit must still be
scheduled and complete exactly once, so an empty/partial run cannot look green.

The process exit status is Redis's real suite verdict, strengthened with anti-vacuity checks:
wrong upstream revision, a preoccupied port, missing units, duplicate units, an early
FrankenRedis exit, or zero executed assertions are harness failures. A JSON report records
pass/skip/ignore/error counts, the skip/ignore records emitted by upstream, and the exact
units completed.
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
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
OK_RE = re.compile(r"^\[ok\]: (.+?) \(\d+ ms\)$")
SKIP_RE = re.compile(r"^\[skip\]: (.+)$")
IGNORE_RE = re.compile(r"^\[ignore\]: (.+)$")
ERR_RE = re.compile(r"^\[err\]: (.+)$")
DONE_RE = re.compile(r"^\[\d+/\d+ done\]: (.+?) \(\d+ seconds\)$")


def run_checked(cmd: list[str], cwd: Path | None = None, timeout: int = 60) -> str:
    result = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, timeout=timeout)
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
    with tempfile.TemporaryDirectory(prefix="fr-tcl-full-selftest-") as tmp:
        copy_root = Path(tmp) / "redis"
        (copy_root / "src").mkdir(parents=True)
        (copy_root / "tests").mkdir(parents=True)
        shutil.copy2(upstream / "runtest", copy_root / "runtest")
        shutil.copy2(upstream / "src" / "version.h", copy_root / "src" / "version.h")
        for tcl in (upstream / "tests").rglob("*.tcl"):
            dst = copy_root / tcl.relative_to(upstream)
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(tcl, dst)
        assert verify_upstream(copy_root) == "content_tree_sha256"
        # Planted negative: mutate 1 byte of runtest and confirm fail-closed.
        rt = copy_root / "runtest"
        rt.write_bytes(rt.read_bytes() + b"\n# tamper\n")
        try:
            verify_upstream(copy_root)
        except RuntimeError as exc:
            assert "content-tree SHA-256" in str(exc), f"unexpected error: {exc}"
            print("self-test: planted-negative tamper check rejected as expected")
            return 0
        raise RuntimeError("self-test FAILED: tampered upstream tree was accepted!")


def list_units(upstream: Path) -> list[str]:
    raw = run_checked([str(upstream / "runtest"), "--list-tests"], cwd=upstream)
    units = [line.strip() for line in raw.splitlines() if line.strip()]
    if not units:
        raise RuntimeError("upstream runtest --list-tests returned no units")
    if len(units) != len(set(units)):
        dupes = sorted({unit for unit in units if units.count(unit) > 1})
        raise RuntimeError(f"upstream unit list contains duplicates: {dupes}")
    return units


def resp_ping(port: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5) as sock:
            sock.sendall(b"*1\r\n$4\r\nPING\r\n")
            sock.settimeout(0.5)
            return sock.recv(64).startswith(b"+PONG")
    except OSError:
        return False


def assert_port_unoccupied(port: int) -> None:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.3):
            pass
    except OSError:
        return
    raise RuntimeError(
        f"refusing to start on occupied port {port}; a stale server could capture the upstream test run"
    )


def wait_ready(proc: subprocess.Popen[bytes], port: int) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"FrankenRedis exited before listening (rc={proc.returncode})")
        if resp_ping(port):
            return
        time.sleep(0.1)
    raise RuntimeError(f"FrankenRedis did not become ready on port {port}")


def clean_lines(output: str) -> list[str]:
    return [ANSI_RE.sub("", raw).strip() for raw in output.splitlines()]


def matches(lines: list[str], regex: re.Pattern[str]) -> list[str]:
    out: list[str] = []
    for line in lines:
        match = regex.match(line)
        if match:
            out.append(match.group(1))
    return out


def parse_report(output: str, expected_units: list[str], exit_code: int, server_exit_code: int | None) -> dict[str, object]:
    lines = clean_lines(output)
    passed = matches(lines, OK_RE)
    skipped = matches(lines, SKIP_RE)
    ignored = matches(lines, IGNORE_RE)
    errors = matches(lines, ERR_RE)
    completed = matches(lines, DONE_RE)
    completed_set = set(completed)
    expected_set = set(expected_units)
    duplicate_units = sorted(unit for unit in completed_set if completed.count(unit) != 1)
    missing_units = sorted(expected_set - completed_set)
    unexpected_units = sorted(completed_set - expected_set)
    all_units_exactly_once = not duplicate_units and not missing_units and not unexpected_units and len(completed) == len(expected_units)
    anti_vacuity_ok = all_units_exactly_once and len(passed) > 0
    suite_passed = exit_code == 0 and anti_vacuity_ok and server_exit_code is None
    return {
        "schema_version": "fr_upstream_redis_tcl_full/v1",
        "redis_version": "7.2.4",
        "redis_commit": REDIS_724_COMMIT,
        "suite_exit_code": exit_code,
        "frankenredis_early_exit_code": server_exit_code,
        "expected_unit_count": len(expected_units),
        "completed_unit_count": len(completed),
        "passed_assertion_count": len(passed),
        "skipped_assertion_count": len(skipped),
        "ignored_assertion_count": len(ignored),
        "error_count": len(errors),
        "all_units_completed_exactly_once": all_units_exactly_once,
        "anti_vacuity_ok": anti_vacuity_ok,
        "suite_passed": suite_passed,
        "missing_units": missing_units,
        "duplicate_units": duplicate_units,
        "unexpected_units": unexpected_units,
        "completed_units": completed,
        "skips": skipped,
        "ignores": ignored,
        "errors": errors,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, default=Path("legacy_redis_code/redis"))
    parser.add_argument("--fr", type=Path)
    parser.add_argument("--port", type=int, default=29181)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--log", type=Path)
    parser.add_argument("--timeout", type=int, default=7200)
    parser.add_argument(
        "--tags",
        default="",
        help='passed to runtest --tags, e.g. "-slow" as upstream\'s own external-server CI does; '
        "the default runs every default test",
    )
    parser.add_argument(
        "--unit-isolate",
        action="store_true",
        help="triage mode: run each unit in its own fresh FrankenRedis instance to enumerate all failing units in one sweep (non-release-qualifying)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="verify hermetic upstream integrity checks (including planted-negative tamper detection)",
    )
    args = parser.parse_args()

    try:
        upstream = args.upstream.resolve()
        if args.self_test:
            return run_self_test(upstream)
        if args.fr is None:
            raise RuntimeError("--fr is required unless --self-test is passed")
        verification_mode = verify_upstream(upstream)
        expected_units = list_units(upstream)
        if not args.fr.is_file():
            raise RuntimeError(f"FrankenRedis binary not found: {args.fr}")
        fr_resolved = args.fr.resolve()
        fr_sha256 = sha256_file(fr_resolved)
        assert_port_unoccupied(args.port)

        print(f"Redis 7.2.4 default upstream units: {len(expected_units)} (verified via {verification_mode})")
        print("Running the complete upstream suite in external-server mode; upstream external:skip tags remain authoritative.")
        base_cmd = [
            str(upstream / "runtest"),
            "--host", "127.0.0.1",
            "--port", str(args.port),
            "--clients", "1",
            "--ignore-encoding",
            "--ignore-digest",
            "--no-latency",
        ]
        if args.tags:
            base_cmd += ["--tags", args.tags]
            print(f"runtest --tags {args.tags!r}: tests excluded by these tags are not run or counted.")

        if args.unit_isolate:
            combined_chunks: list[str] = []
            unit_exit_codes: dict[str, int] = {}
            any_early_exit: int | None = None
            per_unit_timeout = max(60, args.timeout // max(1, len(expected_units)))
            for unit in expected_units:
                with tempfile.TemporaryDirectory(prefix="fr-upstream-tcl-iso-") as tmp:
                    proc = subprocess.Popen(
                        [str(fr_resolved), "--port", str(args.port), "--save", "", "--appendonly", "no", "--enable-debug-command", "yes"],
                        cwd=tmp,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    try:
                        wait_ready(proc, args.port)
                        res = subprocess.run(
                            base_cmd + ["--single", unit],
                            cwd=upstream,
                            text=True,
                            capture_output=True,
                            timeout=per_unit_timeout,
                        )
                        chunk = res.stdout + ("\n" + res.stderr if res.stderr else "")
                        combined_chunks.append(chunk)
                        unit_exit_codes[unit] = res.returncode
                        if proc.poll() is not None and any_early_exit is None:
                            any_early_exit = proc.poll()
                    finally:
                        if proc.poll() is None:
                            proc.terminate()
                            try:
                                proc.wait(timeout=5)
                            except subprocess.TimeoutExpired:
                                proc.kill()
                                proc.wait(timeout=5)
            combined = "\n".join(combined_chunks)
            suite_rc = 0 if all(rc == 0 for rc in unit_exit_codes.values()) else 1
            early_exit = any_early_exit
        else:
            with tempfile.TemporaryDirectory(prefix="fr-upstream-tcl-full-") as tmp:
                proc = subprocess.Popen(
                    [str(fr_resolved), "--port", str(args.port), "--save", "", "--appendonly", "no", "--enable-debug-command", "yes"],
                    cwd=tmp,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                try:
                    wait_ready(proc, args.port)
                    result = subprocess.run(base_cmd, cwd=upstream, text=True, capture_output=True, timeout=args.timeout)
                    combined = result.stdout + ("\n" + result.stderr if result.stderr else "")
                    suite_rc = result.returncode
                    early_exit = proc.poll()
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=5)

        report = parse_report(combined, expected_units, suite_rc, early_exit)
        report["redis_tree_sha256"] = REDIS_724_TREE_SHA256
        report["upstream_verification_mode"] = verification_mode
        report["frankenredis_binary"] = str(fr_resolved)
        report["frankenredis_binary_sha256"] = fr_sha256
        report["isolation_triage_mode"] = bool(args.unit_isolate)
        report["release_qualifying"] = not bool(args.unit_isolate) and not bool(args.tags)
        if args.log:
            args.log.parent.mkdir(parents=True, exist_ok=True)
            args.log.write_text(combined, encoding="utf-8", errors="replace")
        if args.report:
            args.report.parent.mkdir(parents=True, exist_ok=True)
            args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

        print(
            "UPSTREAM REDIS 7.2.4 FULL TCL: "
            f"units={report['completed_unit_count']}/{report['expected_unit_count']} "
            f"pass={report['passed_assertion_count']} skip={report['skipped_assertion_count']} "
            f"ignore={report['ignored_assertion_count']} errors={report['error_count']} "
            f"exit={report['suite_exit_code']}"
        )
        if report["missing_units"]:
            print(f"missing units: {report['missing_units']}", file=sys.stderr)
        if report["duplicate_units"]:
            print(f"duplicate units: {report['duplicate_units']}", file=sys.stderr)
        if report["unexpected_units"]:
            print(f"unexpected units: {report['unexpected_units']}", file=sys.stderr)
        if early_exit is not None:
            print(f"FrankenRedis exited during the suite with rc={early_exit}", file=sys.stderr)
        return 0 if report["suite_passed"] else 1
    except subprocess.TimeoutExpired as exc:
        print(f"HARNESS FAILURE: upstream suite timed out after {exc.timeout}s", file=sys.stderr)
        return 2
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        print(f"HARNESS FAILURE: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
