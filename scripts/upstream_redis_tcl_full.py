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
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import closing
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
ERR_RE = re.compile(r"^\[err\]:\s*(.*)$", re.IGNORECASE)
HARNESS_RE = re.compile(r"^(\[(?:exception|timeout)\].*|!!! WARNING The following tests failed:.*)$", re.IGNORECASE)
DONE_RE = re.compile(r"^\[(\d+)/(\d+) done\]: (.+?) \(\d+ seconds\)$")
SUCCESS = r"\o/ All tests passed without errors!"
UNIT_COUNT = 89
RELEASE_DIR = Path(__file__).resolve().parents[1] / "artifacts/upstream_redis_tcl_full"
PAIR_CASES = {
    "unit/type/set": ("SRANDMEMBER with a dict containing long chain",),
    # The second assertion is nested in the first. --only must select both.
    "unit/latency-monitor": (
        "LATENCY of expire events are correctly collected",
        "LATENCY GRAPH can output the expire event graph",
    ),
}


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
        # HEAD does not identify local edits to a tracked Tcl assertion.
    version_text = version_h.read_text(encoding="utf-8", errors="replace")
    if 'REDIS_VERSION "7.2.4"' not in version_text:
        raise RuntimeError(f"wrong Redis version in {version_h}: expected 7.2.4")
    digest, file_count = compute_upstream_tree_sha256(upstream)
    if digest != REDIS_724_TREE_SHA256:
        raise RuntimeError(
            f"wrong Redis 7.2.4 content-tree SHA-256 ({file_count} files): "
            f"expected {REDIS_724_TREE_SHA256}, got {digest}"
        )
    return "git_commit" if (upstream / ".git").exists() else "content_tree_sha256"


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
        mode = verify_upstream(copy_root)
        if mode != "content_tree_sha256":
            raise RuntimeError(f"self-test expected content_tree_sha256, got {mode!r}")
        # Planted negative: mutate 1 byte of runtest and confirm fail-closed.
        rt = copy_root / "runtest"
        rt.write_bytes(rt.read_bytes() + b"\n# tamper\n")
        try:
            verify_upstream(copy_root)
        except RuntimeError as exc:
            if "content-tree SHA-256" not in str(exc):
                raise RuntimeError(f"unexpected error: {exc}") from exc
            print("self-test: planted-negative tamper check rejected as expected")
            return 0
        raise RuntimeError("self-test FAILED: tampered upstream tree was accepted!")


def list_units(upstream: Path) -> list[str]:
    raw = run_checked([str(upstream / "runtest"), "--list-tests"], cwd=upstream)
    units = [line.strip() for line in raw.splitlines() if line.strip()]
    if len(units) != UNIT_COUNT:
        raise RuntimeError(f"expected {UNIT_COUNT} default units from Redis 7.2.4, got {len(units)}")
    if len(units) != len(set(units)):
        dupes = sorted({unit for unit in units if units.count(unit) > 1})
        raise RuntimeError(f"upstream unit list contains duplicates: {dupes}")
    return units


def responds_as(port: int, pid: int) -> bool:
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=0.5) as sock:
            sock.sendall(b"*1\r\n$4\r\nPING\r\n*2\r\n$4\r\nINFO\r\n$6\r\nserver\r\n")
            with sock.makefile("rb") as stream:
                if stream.readline(64) != b"+PONG\r\n":
                    return False
                size = stream.readline(64)
                if not size.startswith(b"$") or not 0 < int(size[1:]) <= 1048576:
                    return False
                info = stream.read(int(size[1:]))
                if f"process_id:{pid}".encode() not in info.splitlines():
                    raise RuntimeError(f"server on port {port} is not the launched process {pid}")
                return stream.read(2) == b"\r\n"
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


def wait_ready(proc: subprocess.Popen[bytes], port: int, digest: str) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited before listening (rc={proc.returncode})")
        if responds_as(port, proc.pid):
            executable = Path(f"/proc/{proc.pid}/exe") if sys.platform.startswith("linux") else Path(proc.args[0])
            if sha256_file(executable) != digest:
                raise RuntimeError("running server SHA-256 differs from the selected binary")
            return
        time.sleep(0.1)
    raise RuntimeError(f"server did not become ready on port {port}")


def clean_lines(output: str) -> list[str]:
    return [ANSI_RE.sub("", raw).strip() for raw in output.splitlines()]


def matches(lines: list[str], regex: re.Pattern[str]) -> list[str]:
    out: list[str] = []
    for line in lines:
        match = regex.match(line)
        if match:
            out.append(match.group(1))
    return out


def parse_report(output: str, expected_units: list[str], exit_code: int | None, server_exit_code: int | None,
                 *, timed_out: bool = False, isolated: bool = False) -> dict[str, object]:
    lines = clean_lines(output)
    passed = matches(lines, OK_RE)
    skipped = matches(lines, SKIP_RE)
    ignored = matches(lines, IGNORE_RE)
    errors = matches(lines, ERR_RE)
    failures = matches(lines, HARNESS_RE)
    records = [match.groups() for line in lines if (match := DONE_RE.match(line))]
    completed = [unit for _, _, unit in records]
    numbering_ok = all(
        (n, total) == (("1", "1") if isolated else (str(i), str(len(expected_units))))
        for i, (n, total, _) in enumerate(records, 1)
    )
    markers = [i for i, line in enumerate(lines) if line == SUCCESS]
    end_ok = len(markers) == (len(expected_units) if isolated else 1) and bool(markers)
    if end_ok:
        end_ok = all(not line or line == "Cleanup: may take some time... OK"
                     for line in lines[markers[-1] + 1:])
    completed_set = set(completed)
    expected_set = set(expected_units)
    duplicate_units = sorted(unit for unit in completed_set if completed.count(unit) != 1)
    missing_units = sorted(expected_set - completed_set)
    unexpected_units = sorted(completed_set - expected_set)
    all_units_exactly_once = not duplicate_units and not missing_units and not unexpected_units and len(completed) == len(expected_units)
    anti_vacuity_ok = all_units_exactly_once and numbering_ok and len(passed) > 0
    suite_passed = (
        type(exit_code) is int and exit_code == 0 and server_exit_code is None
        and anti_vacuity_ok and not timed_out and not errors and not failures and end_ok
    )
    report = {
        "schema_version": "fr_upstream_redis_tcl_full/v2",
        "redis_version": "7.2.4",
        "redis_commit": REDIS_724_COMMIT,
        "suite_exit_code": exit_code,
        "frankenredis_early_exit_code": server_exit_code,
        "timed_out": timed_out,
        "harness_failures": failures,
        "success_footer": end_ok,
        "unit_numbering_ok": numbering_ok,
        "expected_units": expected_units,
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
    if not suite_passed:
        # With one Tcl client, a "Testing" record starts exactly one unit.
        # A failed assertion can precede both a completion and a later crash.
        active = first_error = None
        for line in lines:
            if line.startswith("Testing ") and line[8:] in expected_set:
                active = line[8:]
            elif ERR_RE.match(line) and first_error is None:
                first_error = active
            elif (done := DONE_RE.match(line)) and done.group(3) == active:
                active = None
        report.update(last_completed_unit=completed[-1] if completed else None,
                      unfinished_unit=active, first_error_unit=first_error)
    return report


def suite_argv(upstream: Path, port: int) -> list[str]:
    return [
        str(upstream / "runtest"), "--host", "127.0.0.1", "--port", str(port),
        "--clients", "1", "--ignore-encoding", "--ignore-digest", "--no-latency",
    ]


def receipt(raw: bytes, units: list[str], rc: int, early_exit: int | None, timed_out: bool,
            argv: list[str], mode: str, binary: Path, digest: str, tags: str, isolated: bool) -> dict:
    report = parse_report(raw.decode("utf-8", errors="replace"), units, rc, early_exit,
                          timed_out=timed_out, isolated=isolated)
    report.update(
        redis_tree_sha256=REDIS_724_TREE_SHA256,
        upstream_verification_mode=mode,
        frankenredis_binary=str(binary),
        frankenredis_binary_sha256=digest,
        log_sha256=hashlib.sha256(raw).hexdigest(),
        suite_argv=argv,
        tags=tags,
        isolation_triage_mode=isolated,
        enforce=True,
        release_qualifying=report["suite_passed"] and not isolated and not tags,
    )
    return report


def unique_fields(pairs: list[tuple[str, object]]) -> dict:
    obj = {}
    for key, value in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON field {key}")
        obj[key] = value
    return obj


def verify_receipt(report: dict, raw: bytes, units: list[str], binary: Path, upstream: Path) -> None:
    """Reconstruct the only acceptable release result from independent inputs."""
    if not isinstance(report, dict):
        raise ValueError("report must be a JSON object")
    argv = report.get("suite_argv")
    if not isinstance(argv, list) or len(argv) < 5 or not all(isinstance(s, str) for s in argv):
        raise ValueError("missing or invalid suite_argv")
    port = int(argv[4])
    if not 1 <= port <= 65535 or not Path(argv[0]).is_absolute() or Path(argv[0]).name != "runtest":
        raise ValueError("invalid suite_argv port or runner")
    # Accept a receipt copied from the build host. Only paths may relocate.
    expected_argv = suite_argv(upstream, port)
    expected_argv[0] = argv[0]
    recorded_binary = report.get("frankenredis_binary")
    if not isinstance(recorded_binary, str) or not Path(recorded_binary).is_absolute():
        raise ValueError("missing or invalid frankenredis_binary")
    mode = report.get("upstream_verification_mode")
    if mode not in ("git_commit", "content_tree_sha256"):
        raise ValueError("invalid upstream_verification_mode")
    expected = receipt(raw, units, 0, None, False, expected_argv, mode, Path(recorded_binary),
                       sha256_file(binary), "", False)
    errors = []
    for key, value in expected.items():
        # JSON spelling distinguishes true from 1, false from 0, and 89 from 89.0.
        if key not in report or json.dumps(report[key]) != json.dumps(value):
            errors.append(f"{key} missing or inconsistent with the log, candidate or default run")
    extra = sorted(report.keys() - expected.keys())
    if extra:
        errors.append(f"unexpected fields {extra}")
    if not expected["release_qualifying"]:
        errors.append(
            f"log failed: units={expected['completed_unit_count']}/{len(units)} "
            f"missing={expected['missing_units']} duplicate={expected['duplicate_units']} "
            f"unexpected={expected['unexpected_units']} pass={expected['passed_assertion_count']} "
            f"errors={expected['error_count']} harness={expected['harness_failures']} "
            f"success_footer={expected['success_footer']} numbering={expected['unit_numbering_ok']}"
        )
    if errors:
        raise ValueError("\n".join(errors))


def run_suite(argv: list[str], upstream: Path, timeout: int) -> tuple[bytes, int, bool]:
    # Preserve the byte stream and its ordering, even on a parent-side timeout.
    with subprocess.Popen(argv, cwd=upstream, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          start_new_session=True) as proc:
        try:
            raw, _ = proc.communicate(timeout=timeout)
            return raw, proc.returncode, False
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raw, _ = proc.communicate()
            return raw, proc.returncode, True


def check_diagnostic_paths(*paths: Path | None) -> None:
    seen = set()
    for path in paths:
        if path is None:
            continue
        dest = path.resolve()
        if dest in {(RELEASE_DIR / filename).resolve() for filename in ("report.json", "runtest.log")}:
            raise ValueError("diagnostics cannot write to the release report or log")
        if dest in seen or path.exists() or path.is_symlink():
            raise ValueError(f"diagnostics require distinct new output paths: {path}")
        seen.add(dest)


def diagnose_output(raw: bytes, unit: str, targets: tuple[str, ...], rc: int | None,
                    early: int | None, timed_out: bool, responsive: bool,
                    problem: str | None = None) -> dict:
    """Keep assertion evidence even if the Tcl client subsequently aborts."""
    output = raw.decode("utf-8", "replace")
    result = parse_report(output, [unit], rc, early, timed_out=timed_out, isolated=True)
    lines = clean_lines(output)
    passed = matches(lines, OK_RE)
    missing = [target for target in targets if target not in passed]
    completed = result["completed_units"]
    # Tcl repeats failed assertions under a warning banner at normal completion.
    # Only an exception or timeout there is evidence of a harness failure.
    failures = [line for line in result["harness_failures"] if line.startswith("[")]
    if early is not None:
        status = "server_exit"
    elif timed_out or any(line.lower().startswith("[timeout]") for line in failures):
        status = "timeout"
    elif problem:
        status = problem
    elif any("connection refused" in line.lower() for line in failures):
        status = "connection_refused"
    elif failures:
        status = "exception"
    elif not responsive:
        status = "server_unresponsive"
    elif not raw.strip():
        status = "empty_output"
    elif not result["all_units_completed_exactly_once"] or not result["unit_numbering_ok"]:
        status = "incomplete"
    elif result["error_count"]:
        status = "assertion_failure" if rc in (0, 1) else "unknown"
    elif rc != 0 or not result["success_footer"] or result["harness_failures"]:
        status = "unknown"
    elif not passed:
        status = "ignored_only" if result["ignored_assertion_count"] else "no_assertions"
    elif missing:
        status = "missing_target"
    else:
        status = "pass"
    return dict(
        status=status, suite_exit_code=rc, server_early_exit_code=early,
        timed_out=timed_out, responsive_after=responsive,
        unfinished_unit=result.get("unfinished_unit"),
        last_completed_unit=completed[-1] if completed else None,
        failing_unit=None if status == "pass" else unit,
        passed_assertion_count=len(passed), error_count=result["error_count"],
        ignored_assertion_count=result["ignored_assertion_count"],
        skipped_assertion_count=result["skipped_assertion_count"],
        targets_without_pass=missing, harness_failures=failures, errors=result["errors"],
        release_qualifying=False,
    )


def run_diagnostic(upstream: Path, root: Path, unit: str, targets: tuple[str, ...],
                   engine: str, binary: Path, digest: str, port: int, timeout: int) -> dict:
    import _live_pair as pair

    started = time.monotonic()
    work = root / (unit.replace("/", "-") + "-" + engine)
    work.mkdir(mode=0o700)
    argv = suite_argv(upstream, port) + ["--dont-clean", "--dont-pre-clean", "--single", unit]
    for target in targets:
        argv.extend(["--only", target])
    server = [str(binary), "--bind", "127.0.0.1", "--port", str(port),
              "--save", "", "--appendonly", "no", "--enable-debug-command", "yes"]
    raw, rc, timed_out = b"", None, False
    proc = early = problem = detail = version = None
    responsive = False
    stage = "occupied_port"
    try:
        assert_port_unoccupied(port)
        stage = "startup_error"
        with pair.child(server, work, None) as proc:
            try:
                wait_ready(proc, port, digest)
                with closing(pair.RespClient(port, timeout=2)) as client:
                    info = pair.require_server_pid(client, proc.pid)
                    version = next((line.split(b":", 1)[1].decode("ascii") for line in info.splitlines()
                                    if line.startswith(b"redis_version:")), None)
                if engine == "redis" and version != "7.2.4":
                    raise ValueError("wrong live Redis version")
                stage = "harness_error"
                raw, rc, timed_out = run_suite(argv, upstream, timeout)
                stage = "identity_error"
                if proc.poll() is None:
                    responsive = responds_as(port, proc.pid)
                    executable = Path(f"/proc/{proc.pid}/exe") if sys.platform.startswith("linux") else binary
                    if sha256_file(executable) != digest:
                        raise RuntimeError("server executable changed during the test")
            finally:
                early = proc.poll()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError, pair.RespError) as exc:
        problem = stage
        detail = str(exc).replace(str(root), "<output>").replace(str(upstream), "<redis>")
    log = work / "runtest.log"
    with log.open("xb") as stream:
        stream.write(raw)
    result = diagnose_output(raw, unit, targets, rc, early, timed_out, responsive, problem)
    result.update(
        unit=unit, case=targets[0] if targets else unit, engine=engine, seed=None,
        timeout_seconds=timeout,
        pid=proc.pid if proc else None, server_exit_code=proc.returncode if proc else None,
        redis_version=version, binary_sha256=digest, redis_tree_sha256=REDIS_724_TREE_SHA256,
        suite_argv=["./runtest", *argv[1:]], server_argv=[binary.name, *server[1:]],
        log=str(log.relative_to(root)), log_sha256=hashlib.sha256(raw).hexdigest(),
        elapsed_ms=round((time.monotonic() - started) * 1000), detail=detail,
    )
    return result


def diagnose_pair(args: argparse.Namespace, upstream: Path, units: list[str], mode: str) -> int:
    import _live_pair as pair

    root = args.diagnose_pair.resolve()
    check_diagnostic_paths(args.diagnose_pair)
    cases = PAIR_CASES
    if args.diagnostic_unit:
        cases = dict.fromkeys(args.diagnostic_unit, ())
        if len(cases) != len(args.diagnostic_unit):
            raise ValueError("duplicate --diagnostic-unit")
    if unknown := cases.keys() - set(units):
        raise ValueError(f"not a default Redis test unit: {sorted(unknown)}")
    fr, rd = pair.binaries(["--bin", str(args.fr), "--redis-bin", str(args.redis_bin)])
    engines = {"redis": rd, "frankenredis": fr}
    root.mkdir(mode=0o700, parents=True)
    identities = {
        engine: pair.check_binary_role("oracle" if engine == "redis" else "candidate", binary, root, None)
        for engine, (binary, _) in engines.items()
    }
    results = []
    ports = set()
    for unit, targets in cases.items():
        for engine, (binary, digest) in engines.items():
            verify_upstream(upstream)
            for _ in range(64):
                with socket.socket() as reservation:
                    reservation.bind(("127.0.0.1", 0))
                    port = reservation.getsockname()[1]
                if port not in ports:
                    break
            else:
                raise RuntimeError("no fresh server port available")
            ports.add(port)
            result = run_diagnostic(upstream, root, unit, targets, engine, binary, digest, port, args.timeout)
            results.append(result)
            print(f"{unit} {engine}: {result['status']} pass={result['passed_assertion_count']} "
                  f"errors={result['error_count']} log={result['log']}", flush=True)
    verify_upstream(upstream)
    report = dict(schema_version="fr_upstream_redis_tcl_pair/v1", release_qualifying=False,
                  redis_commit=REDIS_724_COMMIT, upstream_verification_mode=mode,
                  identities=identities, results=results)
    with (root / "diagnostics.json").open("x", encoding="utf-8") as stream:
        json.dump(report, stream, indent=2)
        stream.write("\n")
    return max({"pass": 0, "assertion_failure": 1}.get(row["status"], 2) for row in results)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, default=Path("legacy_redis_code/redis"))
    parser.add_argument("--fr", type=Path)
    parser.add_argument("--port", type=int, help="external server port (default 29181)")
    parser.add_argument("--redis-bin", type=Path, help="stock Redis 7.2.4 for --diagnose-pair")
    parser.add_argument("--diagnostic-unit", action="append", metavar="UNIT",
                        help="run a whole default unit on both engines instead of the two named probes (repeatable)")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--log", type=Path)
    parser.add_argument("--timeout", type=int,
                        help="seconds for the suite (7200) or each paired invocation (120)")
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--diagnose-pair", type=Path, metavar="NEW_DIR",
                        help="diagnose the set PID and expiry assertions on fresh servers (never qualifies)")
    action.add_argument("--verify-receipt", action="store_true",
                        help="validate a saved report and raw log against the default suite and --fr")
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
    action.add_argument(
        "--self-test",
        action="store_true",
        help="verify hermetic upstream integrity checks (including planted-negative tamper detection)",
    )
    args = parser.parse_args()

    try:
        upstream = args.upstream.resolve()
        if args.timeout is None:
            args.timeout = 120 if args.diagnose_pair else 7200
        if args.timeout <= 0:
            raise ValueError("--timeout must be positive")
        if args.diagnose_pair:
            if not args.redis_bin or args.report or args.log or args.tags or args.unit_isolate or args.port is not None:
                raise ValueError("--diagnose-pair needs --redis-bin and manages its own paths, filters and ports")
        elif args.redis_bin or args.diagnostic_unit:
            raise ValueError("--redis-bin and --diagnostic-unit require --diagnose-pair")
        if args.port is None:
            args.port = 29181
        if args.self_test:
            return run_self_test(upstream)
        if args.fr is None:
            raise RuntimeError("--fr is required unless --self-test is passed")
        verification_mode = verify_upstream(upstream)
        expected_units = list_units(upstream)
        if not args.fr.is_file():
            raise RuntimeError(f"FrankenRedis binary not found: {args.fr}")
        fr_resolved = args.fr.resolve()
        if not os.access(fr_resolved, os.X_OK):
            raise RuntimeError(f"FrankenRedis binary is not executable: {fr_resolved}")
        if args.diagnose_pair:
            return diagnose_pair(args, upstream, expected_units, verification_mode)
        if args.verify_receipt:
            if not args.report or not args.log or args.tags or args.unit_isolate:
                raise ValueError("--verify-receipt requires --report and --log and no filters")
            report = json.loads(args.report.read_bytes(), object_pairs_hook=unique_fields)
            verify_receipt(report, args.log.read_bytes(), expected_units, fr_resolved, upstream)
            print(f"PASS: verified {UNIT_COUNT}/{UNIT_COUNT} upstream Tcl units, log and candidate SHA-256")
            return 0
        diagnostic = bool(args.tags or args.unit_isolate)
        if diagnostic:
            check_diagnostic_paths(args.log, args.report)
        fr_sha256 = sha256_file(fr_resolved)
        assert_port_unoccupied(args.port)

        print(f"Redis 7.2.4 default upstream units: {len(expected_units)} (verified via {verification_mode})")
        print("Running the complete upstream suite in external-server mode; upstream external:skip tags remain authoritative.")
        base_cmd = suite_argv(upstream, args.port)
        timed_out = False
        if args.tags:
            base_cmd += ["--tags", args.tags]
            print(f"runtest --tags {args.tags!r}: tests excluded by these tags are not run or counted.")

        if args.unit_isolate:
            combined_chunks: list[bytes] = []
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
                        wait_ready(proc, args.port, fr_sha256)
                        chunk, rc, timeout = run_suite(base_cmd + ["--single", unit], upstream, per_unit_timeout)
                        timed_out |= timeout
                        combined_chunks.append(chunk)
                        unit_exit_codes[unit] = rc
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
            combined = b"\n".join(combined_chunks)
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
                    wait_ready(proc, args.port, fr_sha256)
                    combined, suite_rc, timed_out = run_suite(base_cmd, upstream, args.timeout)
                    early_exit = proc.poll()
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=5)

        report = receipt(combined, expected_units, suite_rc, early_exit, timed_out, base_cmd,
                         verification_mode, fr_resolved, fr_sha256, args.tags, args.unit_isolate)
        if args.unit_isolate:
            report["unit_exit_codes"] = unit_exit_codes
        if args.log:
            args.log.parent.mkdir(parents=True, exist_ok=True)
            with args.log.open("xb" if diagnostic else "wb") as stream:
                stream.write(combined)
        if report["release_qualifying"]:
            verify_upstream(upstream)
            verify_receipt(report, combined, expected_units, fr_resolved, upstream)
        if args.report:
            args.report.parent.mkdir(parents=True, exist_ok=True)
            with args.report.open("x" if diagnostic else "w", encoding="utf-8") as stream:
                stream.write(json.dumps(report, indent=2) + "\n")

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
        if timed_out:
            raise RuntimeError("upstream suite timed out, partial output retained")
        return 0 if report["suite_passed"] else 1
    except subprocess.TimeoutExpired as exc:
        print(f"HARNESS FAILURE: upstream suite timed out after {exc.timeout}s", file=sys.stderr)
        return 2
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        print(f"HARNESS FAILURE: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
