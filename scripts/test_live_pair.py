#!/usr/bin/env python3
"""Exercise the same comparison programs and dispatcher used by /dsr."""

import contextlib
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import tomllib

import _live_pair as pair
import aof_appendonly_cli_restart_gate as aof
import blocking_fairness_gate as blocking
import cluster_admin_parity_gate as admin
import replication_cross_compat_gate as replication
import rc2_slo_and_rebaseline as slo


def must_reject(message, fn, *args):
    try:
        fn(*args)
    except (ValueError, RuntimeError, TimeoutError) as exc:
        if message in str(exc):
            return
        raise
    raise AssertionError(f"accepted invalid input, expected {message}")


def check_reader():
    must_reject("empty", pair.check_cases, [], [], [])
    must_reject("duplicate", pair.check_cases, [1, 1], [1, 1], [1, 1])
    must_reject("candidate unmatched", pair.check_cases, [1], [], [1])
    must_reject("oracle unmatched", pair.check_cases, [1], [1], [])
    must_reject("discovery failed", pair.select_binary, "oracle", None, [])
    first, second = "a" * 64, "b" * 64
    starts = f"STARTED candidate pid=1 sha256={first}\nSTARTED oracle pid=2 sha256={second}\n"
    success = "COMPARED [1]\nOK: verified\n"
    for reason, output in (
        ("process identity", success),
        ("missing or duplicate", starts + "OK: empty\n"),
        ("missing or duplicate", starts + success + success),
        ("incomplete", starts + "COMPARED []\nOK: empty\n"),
        ("malformed comparison", starts + "COMPARED invalid\nOK: malformed\n"),
        ("missing final", starts + "COMPARED [1]\n"),
        ("unsuccessful", starts + "SKIP: wrong port\n" + success),
    ):
        must_reject(reason, pair.verify_output, output, 1, first, second)
    must_reject("differ from", pair.verify_output, starts + success, 1, first, second, [2])
    must_reject("identity count", pair.verify_output, starts + success, 1, first, second, [1], 2)
    must_reject("duplicate", pair.verify_output, starts * 2 + success, 1, first, second, [1], 2)
    must_reject("inconsistent", pair.verify_output, starts + success, 1, second, first)


def check_report_pair(work, inputs, run):
    work.mkdir()
    invalid = work / "invalid.json"
    invalid.write_bytes(b"{")
    must_reject("invalid JSON", pair.read_object, invalid)
    invalid.write_bytes(b"[]")
    must_reject("expected a JSON object", pair.read_object, invalid)
    (candidate, fr), (oracle, rd) = pair.snapshot_binaries(work / "bin", *inputs)
    must_reject("changed during staging", pair.snapshot_binaries, work / "stale",
                (inputs[0][0], rd), inputs[1])
    (work / "live.log").write_text(f"PASS: 1 live comparisons, candidate={fr} oracle={rd}\n")
    ok = {"fr_elf_sha256": fr, "redis_elf_sha256": rd, "all_passed": True}
    for name in ("rc2_whole_system_qualification", "memory_calibration_gate"):
        (work / f"{name}_report.json").write_text(json.dumps(ok))
    with (pair.ROOT / "Cargo.toml").open("rb") as stream:
        version = tomllib.load(stream)["workspace"]["package"]["version"]
    gate = [sys.executable, "-B", "scripts/published_binary_persistence_gate.py",
            "--binary", candidate, "--sha256", fr, "--version", version]
    same = work / "duplicate-writer"
    run("same_writer", gate + ["--previous-binary", candidate, "--previous-sha256", fr,
                               "--previous-version", version, "--output", same], 1, '"passed": false')
    if "duplicate executable SHA-256" not in pair.read_object(same / "report.json")["failure"]:
        raise AssertionError("self-upgrade failed for an unrelated reason")
    run("no_writer", gate + ["--output", work / "no-writer"], 2, "upgrade requires")
    run("no_oracle", gate + ["--redis-migration-only", "--output", work / "no-oracle"],
        2, "requires a Redis pair")
    migration = work / "p0_gates/redis_migration"
    run("cold_migration", gate + ["--redis-migration-only", "--redis-bin", oracle,
                                  "--redis-sha256", rd, "--output", migration], 0, '"passed": true')
    pair.check_report_binaries(work)
    # Mutate separate copies of the live events. Keep the event digest,
    # count and list consistent to exercise the actual boot checks.
    report = pair.read_object(migration / "report.json")
    for label, target, reason in (
        ("diagnostic", "redis-function-checksum-corrupt-rdb:load-failure-diagnostic",
         "changed startup evidence"),
        ("snapshot", "redis-source-plain:save", "Redis source snapshot changed"),
        ("drop", "hardened-redis-quoted-legacy-aof-restart:counter", "missing or mismatched"),
        ("swap", "redis-plain-rdb-first:running-executable", "missing or mismatched"),
        ("tail", "hardened-redis-quoted-multipart-aof:same-input", "different Redis migration inputs"),
    ):
        dest = work / label
        dest.mkdir()
        for log in migration.glob("*.log"):
            shutil.copy2(log, dest / log.name)
        for variant in ("plain", "quoted"):
            directory = f"redis-source-{variant}"
            (dest / directory).mkdir()
            shutil.copy2(migration / directory / "dump.rdb", dest / directory)
        rows = [json.loads(line) for line in (migration / "events.jsonl").read_text().splitlines()]
        row = next(item for item in rows if item["check"] == target)
        if label == "diagnostic":
            with (dest / row["log"]).open("ab") as stream:
                stream.write(b"\nchanged\n")
        elif label == "snapshot":
            with (dest / "redis-source-plain/dump.rdb").open("ab") as stream:
                stream.write(b"\x00")
        elif label == "drop":
            rows.remove(row)
        elif label == "swap":
            row["sha256"] = rd
        else:
            row["files"]["appendonlydir/appendonly.aof.1.incr.aof"] = "0" * 64
        events = dest / "events.jsonl"
        events.write_text("".join(json.dumps(item) + "\n" for item in rows))
        changed = dict(report, check_count=len(rows), checks=[item["check"] for item in rows],
                       events_sha256=pair.sha256_file(events))
        (dest / "report.json").write_text(json.dumps(changed))
        must_reject(reason, pair.check_migration_report, dest, fr, rd)
    for field, value in (("fr_elf_sha256", rd), ("redis_elf_sha256", fr), ("all_passed", 1)):
        (work / "memory_calibration_gate_report.json").write_text(json.dumps({**ok, field: value}))
        must_reject("memory_calibration_gate", pair.check_report_binaries, work)
    (work / "live.log").write_text(f"PASS: 1 live comparisons, candidate={rd} oracle={fr}\n")
    must_reject("live comparison", pair.check_report_binaries, work)


def check_replay_fixture(work):
    cases = aof.load_cases()
    ids = aof.case_ids(cases)
    if len(set(ids)) != pair.GATES["aof_appendonly_cli_restart"] or len(ids) != 26:
        raise AssertionError("incomplete replay selection")
    for field in ("records", "assertions"):
        changed = [{**cases[0], field: cases[0][field][:-1]}, *cases[1:]]
        path = work / f"truncated-{field}.json"
        path.write_text(json.dumps({"suite": "persist_replay", "cases": changed}))
        must_reject("missing replay", aof.load_cases, path)


def check_replication_fixture(work):
    cases = replication.load_cases()
    ids = replication.case_ids(cases)
    if len(set(ids)) != pair.GATES["replication_cross_compat"] or len(ids) != 5:
        raise AssertionError("incomplete replication selection")
    fixture = pair.read_object(replication.FIXTURE)
    fixture["cases"][-1]["steps"].pop()
    path = work / "missing-psync.json"
    path.write_text(json.dumps(fixture))
    must_reject("unexpected online handshake", replication.load_cases, path)
    valid = b"+" + b"a" * 40 + b"\r\n"
    if replication.mismatches(valid, valid):
        raise AssertionError("rejected valid digest")
    for bad in (b"-ERR\r\n", b"+" + b"0" * 40 + b"\r\n", valid[:-1]):
        if not replication.mismatches(bad, bad):
            raise AssertionError("accepted invalid digest")
    if not replication.mismatches(valid, valid.replace(b"a", b"b")):
        raise AssertionError("ignored digest divergence")


def check_blocking_fixture(work):
    cases = blocking.load_cases()
    ids = blocking.case_ids(cases)
    if len(set(ids)) != pair.GATES["blocking_fairness"] or len(ids) != 185:
        raise AssertionError("blocking gate must exercise the full fixture, waits and FIFO cases")
    for kind, expected in (("bulk", b"$-1\r\n"), ("null_array", b"*-1\r\n")):
        if blocking.fixture_wire({"kind": kind, "value": None}) != expected:
            raise AssertionError(f"lost {kind} wire type")
    for reason, changed in (
        ("incomplete", cases[:-1]),
        ("duplicate", cases[:-1] + [cases[0]]),
        ("incomplete empty-source", [{**c, "expect": {"kind": "integer", "value": 0}}
                                     if c["expect"]["value"] is None else c for c in cases]),
    ):
        path = work / f"{reason}.json"
        path.write_text(json.dumps({"suite": "core_blocking", "cases": changed}))
        must_reject(reason, blocking.load_cases, path)


def check_cluster_admin():
    ids = admin.case_ids()
    if (len(admin.TESTS) != 62 or len(admin.memory_cases()) != 42
            or len(set(ids)) != pair.GATES["cluster_admin_parity"]):
        raise AssertionError("admin and encoding comparisons must both run")
    for tag, left, right in (
        ("error", ("-", "ERR syntax"), ("-", "OOM refused")),
        ("error", ("-", "ERR syntax"), ("-", "ERR disabled")),
        ("error", ("+", "OK"), ("+", "OK")),
        ("exact", ("-", "ERR disabled"), ("-", "ERR disabled")),
        ("exact", ("exc", "timeout"), ("exc", "timeout")),
        ("kind", ("+", "ok"), ("$", b"ok")),
        ("set_members", ("*", []), ("*", [])),
        ("map_keys", ("*", [("$", b"k"), (":", 1)]), ("*", [("$", b"k"), ("$", b"1")])),
    ):
        if admin.equivalent(tag, left, right):
            raise AssertionError(f"false admin agreement for {tag}")
    must_reject("malformed MEMORY STATS", admin.equivalent, "map_keys",
                ("*", [("$", b"k")]), ("*", [("$", b"k")]))


def check_slo_measurements():
    # Keep a small, immutable numerical excerpt of the noisy December 12 run.
    def regression(name, before, after):
        return {"fr": {"slo_report": {"slo_mode": name + "-regression",
                                     "baseline_p95_us": before, "treatment_p95_us": after}}}

    mix = {f"p{depth}_fr": {"pipeline": depth, "workload": "slo:command-mix",
                           "latency_us": {"p95": p95}, "ops_per_sec": ops}
           for depth, p95, ops in ((1, 919, 74031), (16, 1418, 742958))}
    report = {
        "slos": {"slo3_command_mix": mix, "slo4_ttl_regression": regression("ttl", 624, 792),
                 "slo5_aof_regression": regression("aof", 679, 813),
                 "slo6_repl_lag": {"fr": {"slo_report": {"slo_mode": "repl-lag", "treatment_p95_us": 1570}}},
                 "matrix_summary": {"geomean_fr_over_redis": 1.3697}},
        "matrix_cells": {"set@p1": {"fr_aa_null_median": 0.99, "redis_aa_null_median": 1.0433}},
    }
    lines = slo.budgets(report)
    if ([key for key, line in lines.items() if line["state"] == "failed"] != ["ttl_p95_us", "aof_p95_us"]
            or slo.invalid_controls(report) != ["set@p1"] or lines["peak_rss_kib"]["state"] != "unmeasured"):
        raise AssertionError("noisy measurements cannot establish budget compliance")
    must_reject("missing paired matrix", slo.validate_matrix, report)
    for metric in (0, -1, float("inf"), float("nan"), True, None):
        must_reject("invalid denominator", slo.positive, metric)
    for label, key, boundary in (("ttl", "slo4_ttl_regression", 108), ("aof", "slo5_aof_regression", 112)):
        for delta, state in ((0, "measured"), (1, "failed")):
            report["slos"][key] = regression(label, 100, boundary + delta)
            if slo.budgets(report)[label + "_p95_us"]["state"] != state:
                raise AssertionError(f"wrong {label} regression boundary")
    mix["p1_fr"]["pipeline"] = 16
    must_reject("command-mix workload mismatch", slo.budgets, report)

    sample = {"affinity": [0, 1], "cpu_busy_pct": {"cpu0": 20, "cpu1": 10}, "cpu_count": 2}
    host = {"host_quiescence_before": sample, "host_quiescence_after": sample}
    if not slo.quiet(host):
        raise AssertionError("20% CPU is within the limit")
    sample["cpu_busy_pct"]["cpu0"] = 20.001
    if slo.quiet(host):
        raise AssertionError("a single busy CPU must invalidate the entire run")
    for order in slo.block_order(724, 5):
        if len(set(order[:6])) != 6 or order[:6] != order[6:][::-1]:
            raise AssertionError("unbalanced engine or control order")
    for fr, rd, speed, direction in (
        (100, 100, 100, "undecidable"), (102, 98, 103, "undecidable"),
        (100, 100, 125, "higher"), (100, 100, 80, "lower"),
        (103, 100, 125, "invalid"), (100, 97, 125, "invalid"),
    ):
        row = {label: {"ops_per_sec": rate} for label, rate in (
            ("fr_a", fr), ("fr_b", 100), ("redis_a", rd), ("redis_b", 100), ("fr", speed), ("redis", 100))}
        result = slo.paired_intervals([row] * 10, 724)
        if result["pointwise_direction"] != direction:
            raise AssertionError(f"unexpected control/interval decision {result!r}")


def read_report(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise AssertionError(f"invalid test input or comparison output in {path}: {exc}") from exc


def main():
    check_reader()
    check_cluster_admin()
    check_slo_measurements()
    (fr, fhash), (rd, rhash) = pair.binaries()
    work = Path(tempfile.mkdtemp(prefix="test-live-pair-"))
    check_blocking_fixture(work)
    check_replay_fixture(work)
    check_replication_fixture(work)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=pair.ROOT,
                                       text=True, timeout=10).strip()
    # Real exited and non-listening processes, without a substitute server.
    with subprocess.Popen([rd, "--version"], stdout=subprocess.DEVNULL) as ended:
        ended.wait(timeout=5)
        must_reject("exited early", pair.wait_port_ready, 0, ended)
    with contextlib.ExitStack() as stack, socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        with contextlib.redirect_stdout(sys.stderr):
            server, _ = pair.start(stack, "oracle", rd, rhash, False, None, False)
        must_reject("did not become ready", pair.wait_port_ready, reserved.getsockname()[1],
                    server, 0.1)

    def run(label, argv, expected, reason):
        begin = time.monotonic()
        command = list(map(str, argv))
        result = subprocess.run(command, cwd=pair.ROOT, capture_output=True, timeout=120)
        output = result.stdout + result.stderr
        ok = (result.returncode == expected and reason.encode() in output
              and (expected == 0 or b"COMPARED " not in output))
        log = work / (label + ".log")
        log.write_bytes(output)
        print(json.dumps(dict(
            schema_version="fr_testlog_v1", ts_utc=datetime.now(timezone.utc).isoformat(),
            suite_id="live_pair", test_or_scenario_id=label, packet_id="FR-P2C-002",
            mode="strict", verification_path="e2e", seed=0, revision=revision,
            candidate_sha256=fhash, oracle_sha256=rhash,
            input_digest=hashlib.sha256(json.dumps(command).encode()).hexdigest(),
            output_digest=hashlib.sha256(output).hexdigest(),
            duration_ms=round((time.monotonic() - begin) * 1000),
            outcome="pass" if ok else "fail", reason_code=label, expected_exit=expected,
            actual_exit=result.returncode, expected_marker=reason,
            replay_cmd=shlex.join(command), artifact_refs=[str(log)],
        )), flush=True)
        if not ok:
            raise SystemExit(f"unexpected {label} result, see {log}")

    check_report_pair(work / "report-pair", [(fr, fhash), (rd, rhash)], run)

    # Compare the same captured workload through the raw and normalized
    # readers. The v2 fixture exercises the schema, not a new measurement.
    reference = pair.ROOT / "baselines/redis_7.2.4_get.json"
    candidate = pair.ROOT / "baselines/frankenredis_v0.1.0_get.json"
    raw = read_report(candidate)["raw_report"]
    v2 = dict(raw, schema_version="fr_bench_report/v2", trials=1, client_threads=2)
    compare = [sys.executable, "-B", "scripts/compare_baselines.py", "--json"]
    run("normalized", [*compare, reference, candidate], 0, '"delta_pct"')
    expected = read_report(work / "normalized.log")["metrics"]
    for label, report in (("raw_v1", raw), ("raw_v2", v2)):
        path = work / f"{label}.json"
        path.write_text(json.dumps(report))
        run(label, [*compare, reference, path], 0, '"delta_pct"')
        if read_report(work / f"{label}.log")["metrics"] != expected:
            raise AssertionError(f"{label} changed the measured deltas")
    for field in ("clients", "pipeline", "keyspace", "datasize", "requests", "db",
                  "trials", "client_threads"):
        path = work / f"mismatch_{field}.json"
        path.write_text(json.dumps({**v2, field: v2[field] + 1}))
        name = "total_requests" if field == "requests" else field
        run(f"mismatch_{field}", [*compare, work / "raw_v2.json", path], 1,
            f"workload mismatch: different {name}")
    invalid = work / "invalid.json"
    invalid.write_text(json.dumps(dict(v2, ops_per_sec="NaN")))
    run("bad_metric", [*compare, reference, invalid], 1, "invalid benchmark metric: ops_sec")
    truncated = work / "truncated.json"
    truncated.write_text('{"workload":')
    run("bad_report", [*compare, truncated, candidate], 1, f"invalid JSON in {truncated}")
    empty = work / "zero-requests.json"
    empty.write_text(json.dumps(dict(v2, requests=0)))
    run("empty_run", [*compare, empty, empty], 1, "invalid total_requests")
    mixed = work / "mixed.json"
    mixed.write_text(json.dumps(dict(v2, workload="mixed", read_percent=10)))
    run("different_mix", [*compare, pair.ROOT / "baselines/redis_7.2.4_mixed.json", mixed],
        1, "workload mismatch: different read_percent")

    # A PONG from an occupied benchmark port cannot authorize a reset.
    with contextlib.ExitStack() as stack:
        with contextlib.redirect_stdout(sys.stderr):
            server, port = pair.start(stack, "oracle", rd, rhash, False, None, False)
            other, _ = pair.start(stack, "candidate", fr, fhash, False, None, False)
        client = stack.enter_context(contextlib.closing(pair.RespClient(port)))
        pair.require_ok(client, "SET", "marker", "unchanged")
        must_reject("PID mismatch", lambda: slo.verify_child(other, port, reset=True))
        child = [sys.executable, "-B", "scripts/_live_pair.py", "--benchmark-child"]
        endpoint = ["127.0.0.1", port]
        run("wrong_child", child + ["reset", *endpoint, other.pid, fr], 2, "PID mismatch")
        if sys.platform.startswith("linux"):
            run("wrong_executable", child + ["reset", *endpoint, server.pid, fr], 2,
                "executable mismatch")
        if client.cmd("GET", "marker") != ("$", b"unchanged"):
            raise AssertionError("unverified server received a reset")
        run("verified_child", child + ["ready", *endpoint, server.pid, rd], 0, rhash)
        run("verified_reset", child + ["reset", *endpoint, server.pid, rd], 0,
            f"reset verified child pid={server.pid}")
        if client.cmd("DBSIZE") != (":", 0):
            raise AssertionError("verified benchmark reset had no effect")
        pair.require_ok(client, "SET", "marker", "owned")
        slo.verify_child(server, port, reset=True)
        if client.cmd("GET", "marker") != ("$", None):
            raise AssertionError("SLO runner failed to reset its verified child")

    absent = work / "absent"
    driver = [sys.executable, "-B", "scripts/rc2_slo_and_rebaseline.py"]
    run("slo_no_reference", driver + ["--enforce"], 2, "require --reference")
    run("slo_stale", driver + ["--enforce", "--fr", fr, "--redis", rd, "--fr-sha256", rhash,
                               "--redis-sha256", fhash, "--bench-sha256", rhash,
                               "--reference", reference, "--qualification", reference], 2, "candidate SHA-256 mismatch")
    run("slo_no_matrix", driver + ["--enforce", "--skip-matrix"], 2, "full matrix")
    run("slo_old_output", driver + ["--json-out", reference], 2, "report already exists")
    run("slo_short", driver + ["--paired", "--trials", "4"], 2, "at least five blocks")
    for name in pair.GATES:
        gate = [sys.executable, "-B", f"scripts/{name}_gate.py"]
        run(name + "_no_fr", gate + ["--bin", absent, "--redis-bin", rd], 2, "candidate missing")
        run(name + "_no_rd", gate + ["--bin", fr, "--redis-bin", absent], 2, "oracle missing")
    shell = ["bash", "scripts/dsr_quality_gates.sh", "--verify-live-only"]
    run("caller_missing_fr", shell + [absent, rd], 2, "candidate missing")
    run("caller_missing_rd", shell + [fr, absent], 2, "oracle missing")
    run("non_executable", shell + [pair.ROOT / "README.md", rd], 2, "not executable")
    run("duplicate", shell + [rd, rd], 2, "duplicate roles")
    run("swapped", shell + [rd, fr], 2, "wrong binary or version")
    run("stale_hash", [sys.executable, "-B", "scripts/acl_semantics_gate.py", "--bin", fr,
                       "--redis-bin", rd, "--fr-sha256", "0" * 64], 2, "SHA-256 mismatch")
    run("live", shell + [fr, rd], 0, f"candidate={fhash} oracle={rhash}")


if __name__ == "__main__":
    main()
