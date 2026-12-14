#!/usr/bin/env python3
"""Exercise the release reader, never produce evidence for a server release.

The positive control binds synthetic Tcl output to the Python interpreter so
even a copied fixture cannot qualify a FrankenRedis build.
"""

import hashlib
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

import upstream_redis_tcl_full as full


def diagnostics(work, upstream, binary, failures):
    unit = "unit/latency-monitor"
    target, nested = full.PAIR_CASES[unit]
    start = f"Testing {unit}\n"
    ok = f"[ok]: {target} (1186 ms)\n"
    done = f"[1/1 done]: {unit} (2 seconds)\n"
    footer = done + full.SUCCESS + "\n"
    passed = start + ok + footer
    error = f"[err]: {target} in tests/{unit}.tcl\n"
    exception = '[exception]: Executing test client: key "pid" not known in dictionary.\n'

    def check(label, condition):
        if not condition:
            failures.append(label)
        print(json.dumps(dict(id=label, test_only=True, matched=condition)), flush=True)

    for label, output, rc, early, live, expected, errors in [
        ("named pass", passed, 0, None, True, "pass", 0),
        ("wrong assertion", passed.replace(target, nested), 0, None, True, "missing_target", 0),
        ("exception before done", start + exception, 1, None, True, "exception", 0),
        ("error then exception", start + error + exception, 1, None, True, "exception", 1),
        ("completed error", start + error + done + "!!! WARNING The following tests failed:\n*** " + error,
         1, None, True, "assertion_failure", 1),
        ("refused", start + "[exception]: couldn't open socket: connection refused\n",
         1, None, False, "connection_refused", 0),
        ("died with status 0", passed, 0, 0, False, "server_exit", 0),
        ("lost identity", passed, 0, None, False, "server_unresponsive", 0),
        ("empty", "", 0, None, True, "empty_output", 0),
        ("no done", start + ok, 0, None, True, "incomplete", 0),
        ("unexpected exit", passed, -9, None, True, "unknown", 0),
        ("ignored unit", start + "[ignore]: external\n" * 2 + footer, 0, None, True, "ignored_only", 0),
        ("skipped", start + "[skip]: excluded\n" + footer, 0, None, True, "no_assertions", 0),
        ("Tcl timeout", start + "[TIMEOUT]: clients state report follows.\n", 1, None, True, "timeout", 0),
    ]:
        row = full.diagnose_output(output.encode(), unit, (target,), rc, early, False, live)
        check(label, row["status"] == expected and row["error_count"] == errors
              and row["suite_exit_code"] == rc and row["server_early_exit_code"] == early
              and row["failing_unit"] == (None if expected == "pass" else unit)
              and row["last_completed_unit"] == (unit if done in output else None)
              and row["release_qualifying"] is False)

    partial = ("Testing unit/info\n[ok]: info (4 ms)\n[1/2 done]: unit/info (1 seconds)\n"
               + start + exception)
    result = full.parse_report(partial, ["unit/info", unit], 1, None)
    check("partial exception zero errors", result["error_count"] == 0 and not result["suite_passed"]
          and result["unfinished_unit"] == unit and result["last_completed_unit"] == "unit/info"
          and result["first_error_unit"] is None)

    # Test the actual process-group timeout with both output streams and a live server verdict.
    command = [str(binary), "-u", "-c",
               f"import sys,time; print({start!r}); print('stderr marker', file=sys.stderr); time.sleep(20)"]
    raw, rc, timed_out = full.run_suite(command, work, 1)
    row = full.diagnose_output(raw, unit, (), rc, None, timed_out, True)
    check("parent timeout", row["status"] == "timeout" and rc != 0 and row["unfinished_unit"] == unit
          and row["responsive_after"] and b"stderr marker" in raw)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        row = full.run_diagnostic(upstream, work, unit, (), "redis", binary,
                                  full.sha256_file(binary), listener.getsockname()[1], 1)
        check("occupied before launch", row["status"] == "occupied_port" and row["pid"] is None
              and row["suite_exit_code"] is None and (work / row["log"]).read_bytes() == b"")
    for name in ("report.json", "runtest.log"):
        try:
            full.check_diagnostic_paths(full.RELEASE_DIR / name)
        except ValueError as exc:
            check(f"protected {name}", "release report or log" in str(exc))
        else:
            failures.append(name)
    sentinel = work / "existing.log"
    sentinel.write_bytes(b"keep")
    for label, args, reason in [
        ("existing log", ["--unit-isolate", "--log", sentinel], "distinct new output"),
        ("existing report", ["--tags=-slow", "--report", sentinel], "distinct new output"),
        ("paired output reuse", ["--diagnose-pair", work, "--redis-bin", binary], "distinct new output"),
        ("paired report", ["--diagnose-pair", work, "--redis-bin", binary, "--report", sentinel],
         "manages its own paths"),
        ("paired unknown unit", ["--diagnose-pair", work / "unknown", "--redis-bin", binary,
                                "--diagnostic-unit", "unit/absent"], "not a default Redis test unit"),
        ("paired same binary", ["--diagnose-pair", work / "duplicate", "--redis-bin", binary],
         "duplicate roles"),
    ]:
        result = subprocess.run([binary, "-B", full.__file__, "--upstream", upstream, "--fr", binary, *args],
                                capture_output=True, text=True, timeout=10)
        check(label, result.returncode == 2 and reason in result.stderr and sentinel.read_bytes() == b"keep")


def main() -> None:
    root = Path(__file__).resolve().parents[1]
    upstream = root / "legacy_redis_code/redis"
    mode = full.verify_upstream(upstream)
    units = full.list_units(upstream)
    binary = Path(sys.executable).resolve()
    work = Path(tempfile.mkdtemp(prefix="test-tcl-reader-"))
    raw = (
        "[ok]: test-only control (1 ms)\n[ignore]: external:skip\n"
        + "".join(f"[{i}/89 done]: {unit} (1 seconds)\n" for i, unit in enumerate(units, 1))
        + "\\o/ All tests passed without errors!\n\n"
    ).encode()
    control = full.receipt(raw, units, 0, None, False, full.suite_argv(upstream, 29181),
                           mode, binary, full.sha256_file(binary), "", False)
    failures = []
    diagnostics(work, upstream, binary, failures)
    for label, bad in [
        ("error with exit zero", b"[err]: failure\n" + raw),
        ("exception with exit zero", b"[exception]: harness\n" + raw),
        ("missing footer", raw.split(b"\\o/")[0]),
    ]:
        if full.parse_report(bad.decode(), units, 0, None)["suite_passed"]:
            failures.append(label)
    if full.parse_report(raw.decode(), units, 0, 0)["suite_passed"]:
        failures.append("server exited early with zero")
    if full.parse_report(raw.decode(), units, 0, None, timed_out=True)["suite_passed"]:
        failures.append("timeout")

    def run(name, report, log, reason):
        result = subprocess.run(
            ["bash", "scripts/dsr_quality_gates.sh", "--verify-tcl-only",
             str(binary), str(report), str(log)],
            cwd=root, capture_output=True, text=True, timeout=30,
        )
        expected = 2 if reason else 0
        message = result.stdout + result.stderr
        ok = result.returncode == expected and (reason or "PASS: verified 89/89") in message
        if not ok:
            failures.append(name)
        print(json.dumps(dict(
            id=name, argv=result.args, test_only=True, expected_exit=expected, actual_exit=result.returncode,
            report_sha256=full.sha256_file(report) if report.exists() else None,
            log_sha256=full.sha256_file(log) if log.exists() else None,
            expected_reason=reason, message=message.strip(), matched=ok,
        )), flush=True)

    def case(name, reason, data=raw, **changes):
        log = work / (name + ".log")
        report = work / (name + ".json")
        log.write_bytes(data)
        # Rebind even the corrupted logs. Hash equality alone must not pass.
        fields = {**control, "log_sha256": hashlib.sha256(data).hexdigest(), **changes}
        if name == "absent-hash":
            del fields["frankenredis_binary_sha256"]
        if name != "missing-report":
            report.write_text(json.dumps(fields), encoding="utf-8")
        run(name, report, log, reason)

    case("control", "")
    case("missing-report", "missing-report.json")
    case("missing-unit", f"missing=['{units[0]}']", raw.replace(b"[1/89 done]", b"[unreported]", 1))
    case("duplicate-unit", f"duplicate=['{units[1]}']", raw.replace(units[0].encode(), units[1].encode(), 1))
    case("unexpected-unit", "unexpected=['unit/unknown']", raw.replace(units[0].encode(), b"unit/unknown", 1))
    case("wrong-denominator", "numbering=False", raw.replace(b"/89 done]", b"/88 done]", 1))
    case("zero-assertions", "pass=0", raw.split(b"\n", 1)[1])
    case("assertion", "errors=1", b"\x1b[31m[err]\x1b[0m: failure\n" + raw)
    case("exception", "[exception]", b"[exception]: no server\n" + raw)
    case("tcl-timeout", "[TIMEOUT]", b"[TIMEOUT]: clients state report follows.\n" + raw)
    case("swapped-log", "log_sha256", raw + b"\n", log_sha256=control["log_sha256"])
    case("truncated", "success_footer=False", raw.split(b"\\o/")[0])
    case("stale-hash", "frankenredis_binary_sha256", frankenredis_binary_sha256="a" * 64)
    case("absent-hash", "frankenredis_binary_sha256")
    case("filtered-argv", "suite_argv", suite_argv=control["suite_argv"] + ["--tags", "-slow"])
    for field, value in {
        "redis_commit": "0" * 40, "redis_tree_sha256": "0" * 64, "schema_version": "v0",
        "tags": "-slow", "isolation_triage_mode": True, "release_qualifying": False,
        "enforce": False, "timed_out": True, "suite_exit_code": False,
        "frankenredis_early_exit_code": 0, "anti_vacuity_ok": "false", "suite_passed": "true",
        "error_count": 1, "completed_unit_count": 89.0, "ignores": [], "suite_argv": [],
    }.items():
        case(field, field, **{field: value})

    history = root / "artifacts/upstream_redis_tcl_full"
    for path, last, unfinished, failed in [
        ("baseline-v0.1.0-runtest.log", "unit/type/incr", "unit/type/list", "unit/type/list"),
        ("v0.1.2/full-runtest.log", "unit/type/list-3", "unit/type/set", None),
    ]:
        historical = full.parse_report((history / path).read_text(errors="replace"), units, 1, None)
        if (historical["last_completed_unit"], historical["unfinished_unit"],
                historical["first_error_unit"]) != (last, unfinished, failed):
            failures.append(f"historical failure context in {path}")
    run("historical-10", history / "baseline-v0.1.0-report.json",
        history / "baseline-v0.1.0-runtest.log", "suite_argv")
    run("historical-13", history / "v0.1.2/full-report.json",
        history / "v0.1.2/full-runtest.log", "suite_argv")
    if failures:
        raise SystemExit(f"Tcl reader regression: {failures}")


if __name__ == "__main__":
    main()
