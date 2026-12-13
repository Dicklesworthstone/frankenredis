#!/usr/bin/env python3
"""Exercise the release reader, never produce evidence for a server release.

The positive control binds synthetic Tcl output to the Python interpreter so
even a copied fixture cannot qualify a FrankenRedis build.
"""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

import upstream_redis_tcl_full as full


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
    run("historical-10", history / "baseline-v0.1.0-report.json",
        history / "baseline-v0.1.0-runtest.log", "suite_argv")
    run("historical-13", history / "v0.1.2/full-report.json",
        history / "v0.1.2/full-runtest.log", "suite_argv")
    if failures:
        raise SystemExit(f"Tcl reader regression: {failures}")


if __name__ == "__main__":
    main()
