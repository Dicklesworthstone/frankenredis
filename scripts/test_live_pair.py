#!/usr/bin/env python3
"""Exercise the same comparison programs and dispatcher used by /dsr."""

import asyncio
from concurrent.futures import ThreadPoolExecutor
import contextlib
from datetime import datetime, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import secrets
import select
import shlex
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import tomllib

import _live_pair as pair
import aof_appendonly_cli_restart_gate as aof
import blocking_differ as cas
import blocking_fairness_gate as blocking
import cluster_admin_parity_gate as admin
import export_rdb
import replication_cross_compat_gate as replication
import rc2_slo_and_rebaseline as slo
import sentinel_differ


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
        try:
            rows = [json.loads(line) for line in (migration / "events.jsonl").read_text().splitlines()]
        except json.JSONDecodeError as exc:
            raise AssertionError(f"invalid migration event before {label} control") from exc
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
    if len(set(cas.CASE_IDS)) != pair.GATES["blocking_differ"] or len(cas.CASE_IDS) != 36:
        raise AssertionError("blocking and WATCH cases must have 36 distinct IDs")
    aborts = ("blmove_timeout", "brpoplpush_timeout", "cas_aborted", "cas_expired")
    commits = ("cas_ok", "cas_unwatch_ok")
    expected = {key: b"*-1\r\n" for key in aborts}
    expected.update({key: b"*1\r\n+OK\r\n" for key in commits})
    cas.check_oracle(expected)
    for key in aborts + commits:
        must_reject(key, cas.check_oracle, {**expected, key: b"$-1\r\n"})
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


async def check_snapshot_framing():
    # Split the delimiter at every byte, including a partial match in the RDB.
    marker = b"0123456789abcdef" * 2 + b"01234567"
    payload = b"REDIS0011\x00\r\n" + marker[:-1] + b"!"
    header = b"\n\r\n$EOF:" + marker + b"\r\n"
    for split in range(len(marker) + 1):
        reader = asyncio.StreamReader()
        reader.feed_data(header + payload + marker[:split])
        loop = asyncio.get_running_loop()
        loop.call_soon(reader.feed_data, marker[split:])
        loop.call_soon(reader.feed_eof)
        out = io.BytesIO()
        if await export_rdb.receive_rdb(reader, out) != "eof" or out.getvalue() != payload:
            raise AssertionError(f"lost snapshot bytes at delimiter split {split}")
    for frame in (header + payload + marker, b"$3\r\nabc"):
        reader = asyncio.StreamReader()
        reader.feed_data(frame)
        loop.call_soon(reader.feed_data, b"x")
        loop.call_soon(reader.feed_eof)
        try:
            await export_rdb.receive_rdb(reader, io.BytesIO())
        except ValueError as exc:
            if str(exc) != "unexpected bytes after RDB":
                raise
        else:
            raise AssertionError("ignored a suffix delivered separately from the snapshot")
    for wire in (header + payload + marker[:-1], header + payload + marker + b"x",
                 b"$3\r\nab", b"$3\r\nabcd", b"$-1\r\n", b"-ERR refused\r\n",
                 b"$EOF:short\r\n", b"$+1\r\nx"):
        reader = asyncio.StreamReader()
        reader.feed_data(wire)
        reader.feed_eof()
        try:
            await export_rdb.receive_rdb(reader, io.BytesIO())
        except ValueError:
            continue
        raise AssertionError("accepted a damaged replication stream")


def tls_contexts(work):
    cert, key = work / "localhost.pem", work / "localhost.key"
    client_cert, client_key = work / "client.pem", work / "client.key"
    password = secrets.token_hex(24)
    request = ["openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
               "-x509", "-days", "1"]
    subprocess.run([*request, "-nodes", "-subj", "/CN=localhost", "-addext",
                    "subjectAltName=DNS:localhost", "-keyout", key, "-out", cert],
                   capture_output=True, check=True, timeout=10)
    subprocess.run([*request, "-subj", "/CN=backup", "-addext", "extendedKeyUsage=clientAuth",
                    "-passout", "env:FR_TLS_KEY_PASSWORD", "-keyout", client_key, "-out", client_cert],
                   capture_output=True, check=True, timeout=10, env={**os.environ, "FR_TLS_KEY_PASSWORD": password})
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, key)
    mutual = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    mutual.load_cert_chain(cert, key)
    mutual.load_verify_locations(cafile=client_cert)
    mutual.verify_mode = ssl.CERT_REQUIRED
    return ctx, mutual, cert, client_cert, client_key, password


@contextlib.contextmanager
def tls_frontend(ctx, backend_port, *, reject=False):
    """One loopback TLS connection. Forward bytes to the actual verified server."""
    def relay():
        incoming, _ = listener.accept()
        with incoming:
            incoming.settimeout(8)
            try:
                tls = ctx.wrap_socket(incoming, server_side=True)
            except ssl.SSLError as exc:
                if reject:
                    if (ctx.verify_mode == ssl.CERT_REQUIRED
                            and exc.reason != "PEER_DID_NOT_RETURN_A_CERTIFICATE"):
                        raise AssertionError(f"unexpected mutual TLS refusal: {exc.reason}") from exc
                    return
                raise
            with tls:
                if reject:
                    raise AssertionError("unexpected handshake for an untrusted endpoint")
                with socket.create_connection(("127.0.0.1", backend_port), timeout=8) as backend:
                    while True:
                        ready = [tls] if tls.pending() else select.select([tls, backend], [], [], 8)[0]
                        if not ready:
                            raise TimeoutError("TLS frontend idle")
                        for source in ready:
                            chunk = source.recv(16384)
                            if not chunk:
                                return
                            (backend if source is tls else tls).sendall(chunk)

    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as pool:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(8)
        proxy = pool.submit(relay)
        yield listener.getsockname()[1]
        proxy.result(timeout=10)


def check_tls_status(work, writer, client, port, run, contexts):
    ctx, mutual, cert, client_cert, client_key, passphrase = contexts
    password = secrets.token_hex(24)
    pair.require_ok(client, "ACL", "SETUSER", "observer", "reset", "on",
                    ">" + password, "+info")
    for case, state, reason in (("wrong_name", "unknown", "tls_verification_failed"),
                                ("verified", "healthy", None), ("mutual", "healthy", None),
                                ("restricted", "unknown", "restricted")):
        if case == "restricted":
            pair.require_ok(client, "ACL", "SETUSER", "observer", "-info")
        label = f"status_{writer}_{case}"
        endpoint = mutual if case == "mutual" else ctx
        name = "wrong.invalid" if case == "wrong_name" else "localhost"
        with tls_frontend(endpoint, port, reject=case == "wrong_name") as front:
            command = [sys.executable, "-B", "scripts/fr_status.py", "--tls", "--port", front,
                       "--server-name", name, "--cacert", cert, "--user", "observer"]
            if case == "mutual":
                command.extend(["--cert", client_cert, "--key", client_key])
            run(label, command, 2 if reason else 0, f'"state":"{state}"', auth=password,
                key_password=passphrase if case == "mutual" else None)
        path = work / f"{label}.log"
        row = read_report(path)
        if (row["reasons"] != ([reason] if reason else [])
                or (reason and row["metrics"])
                or (not reason and (row["role"] != "master" or row["metrics"]["connected_clients"] < 1))
                or any(word in path.read_text() for word in (name, "observer", str(work), "127.0.0.1"))):
            raise AssertionError(f"unexpected status or leaked metadata in {label}")


def check_tls_quorum(work, role, engine, primary, run, contexts):
    """Prove that a restricted observer can check quorum through a mutual TLS frontend."""
    _, mutual, cert, client_cert, client_key, passphrase = contexts
    name = "private-monitor"
    password = secrets.token_hex(24)
    with contextlib.ExitStack() as stack:
        port = sentinel_differ.free_port()
        conf = work / f"{role}-sentinel.conf"
        conf.write_text(f"port {port}\nbind 127.0.0.1\n")
        conf.chmod(0o600)
        proc, admin = sentinel_differ.launch(stack, role, engine, port, conf)
        pair.require_ok(admin, "SENTINEL", "MONITOR", name, "127.0.0.1", str(primary), "2")
        pair.require_ok(admin, "ACL", "SETUSER", "observer", "reset", "on", ">" + password, "+info")
        for case, state, reason, code in (("denied", "unknown", "restricted", 2),
                                           ("short", "degraded", "sentinel_no_quorum", 1),
                                           ("ready", "healthy", None, 0)):
            if case == "short":
                pair.require_ok(admin, "ACL", "SETUSER", "observer", "+sentinel|ckquorum")
            elif case == "ready":
                pair.require_ok(admin, "SENTINEL", "SET", name, "quorum", "1")
            label = f"quorum_{role}_{case}"
            with tls_frontend(mutual, port) as front:
                run(label, [sys.executable, "-B", "scripts/fr_status.py", "--tls", "--port", front,
                            "--server-name", "localhost", "--cacert", cert, "--cert", client_cert,
                            "--key", client_key, "--user", "observer", "--check-quorum"],
                    code, f'"state":"{state}"', auth=password, key_password=passphrase)
            path = work / f"{label}.log"
            sample = read_report(path)
            metrics = sample["metrics"]
            if (sample["reasons"] != ([reason] if reason else [])
                    or any(word in path.read_text() for word in (name, "observer", "localhost", "127.0.0.1"))
                    or (code == 2 and metrics)
                    or (code != 2 and (sample["role"] != "sentinel" or metrics["primaries_down"] != 0
                                       or metrics["monitored_primaries"] != 1
                                       or metrics["min_usable_sentinels"] != 1
                                       or metrics["quorums_unreachable"] != int(case == "short")
                                       or metrics["majorities_unreachable"] != 0))):
                raise AssertionError(f"unexpected quorum result or leaked metadata in {label}")
        pair.require_server_pid(admin, proc.pid)


def check_tls_export(work, writer, client, port, backup, run, contexts):
    ctx, mutual, cert, client_cert, client_key, passphrase = contexts
    password = secrets.token_hex(24)
    pair.require_ok(client, "ACL", "SETUSER", "backup", "reset", "on",
                    ">" + password, "+replconf", "+sync")
    snapshots = []
    for case, name, trust, auth, reason in (
        ("wrong_name", "wrong.invalid", True, password, "certificate verification failed"),
        ("untrusted", "localhost", False, password, "certificate verification failed"),
        ("bad_auth", "localhost", True, secrets.token_hex(24), "AUTH failed"),
        ("missing_cert", "localhost", True, password, "TLS connection failed"),
        ("no_replconf", "localhost", True, password, "REPLCONF failed"),
        ("no_sync", "localhost", True, password, "server refused SYNC"),
        ("verified", "localhost", True, password, '"sha256"'),
        ("mutual", "localhost", True, password, '"sha256"'),
    ):
        pair.require_ok(client, "ACL", "SETUSER", "backup",
                        "-replconf" if case == "no_replconf" else "+replconf",
                        "-sync" if case == "no_sync" else "+sync")
        label = f"tls_{writer}_{case}"
        directory = work / label
        endpoint = mutual if case in ("mutual", "missing_cert") else ctx
        success = case in ("verified", "mutual")
        with tls_frontend(endpoint, port, reject=case in ("wrong_name", "untrusted", "missing_cert")) as front:
            command = [*backup, "--tls", "--server-name", name, "--user", "backup",
                       "--port", front, "--timeout", "12", "--output-dir", directory]
            if trust:
                command.extend(["--cacert", cert])
            if case == "mutual":
                command.extend(["--cert", client_cert, "--key", client_key])
            run(label, command, int(not success), reason, auth=auth,
                key_password=passphrase if case == "mutual" else None)
        snapshot = directory / "dump.rdb"
        if not success and snapshot.exists():
            raise AssertionError(f"{label} published an unverified snapshot")
        if success:
            report = read_report(work / f"{label}.log")
            if (report.get("server_name") != "localhost"
                    or report.get("tls_version") not in ("TLSv1.2", "TLSv1.3")
                    or report.get("framing") != ("length" if writer == "candidate" else "eof")
                    or report.get("keys_read") != 4 or report.get("rdb_version") != 11
                    or report.get("sha256") != pair.sha256_file(snapshot)
                    or report.get("bytes") != snapshot.stat().st_size or report.get("path") != str(snapshot)
                    or snapshot.stat().st_size <= 2 * 65536
                    or directory.stat().st_mode & 0o077 or snapshot.stat().st_mode & 0o077):
                raise AssertionError(f"{writer} unexpected TLS export metadata {report}")
            snapshots.append((label, snapshot, snapshot.read_bytes()))
    if len(snapshots) != 2:
        raise AssertionError("missing a TLS transport")
    return snapshots


def check_tls_startup(work, engine):
    """Verify that importing a Redis TLS configuration cannot enable plaintext by mistake."""
    binary, digest = engine
    pair.check_binary_role("candidate", binary, work, None)
    if pair.sha256_file(binary) != digest:
        raise ValueError("candidate changed before TLS startup checks")
    config = work / "tls.conf"
    config.write_text("tls-port 6380\n")
    for mode in ("strict", "hardened"):
        for source, args in (("file", ["--config", config]), ("cli", ["--tls-port", "6380"])):
            case = work / f"tls-startup-{mode}-{source}"
            case.mkdir(mode=0o700)
            with socket.socket() as reservation:
                reservation.bind(("127.0.0.1", 0))
                address = reservation.getsockname()
            argv = [binary, "--bind", address[0], "--port", str(address[1]), "--mode", mode, *args]
            with pair.child(argv, case, None) as proc:
                deadline = time.monotonic() + 5
                while proc.poll() is None:
                    try:
                        with socket.create_connection(address, timeout=0.25):
                            raise AssertionError(f"{case.name} unexpectedly opened a listener")
                    except ConnectionRefusedError:
                        pass
                    if time.monotonic() > deadline:
                        raise TimeoutError(f"{case.name} did not reject unsupported TLS")
                    time.sleep(0.01)
                log = (case / "server.log").read_bytes()
                if proc.returncode != 1 or b"wire TLS is delegated" not in log or b"tls-port must be 0" not in log:
                    raise AssertionError(f"wrong TLS startup refusal in {case}")
                print(f"REJECTED {case.name} pid={proc.pid} exit=1 sha256={digest}", file=sys.stderr)

        with contextlib.ExitStack() as stack:
            proc, port = pair.start(stack, "candidate", *engine, False, None, False,
                                    config=config, extra_args=("--mode", mode, "--tls-port", "0"))
            client = stack.enter_context(contextlib.closing(pair.RespClient(port)))
            pair.require_ok(client, "CONFIG", "SET", "tls-port", "0")
            kind, error = client.cmd("CONFIG", "SET", "tls-port", "6380")
            if (kind != "-" or "wire TLS is delegated" not in error
                    or client.cmd_ok("CONFIG", "GET", "tls-port") != [("$", b"tls-port"), ("$", b"0")]
                    or client.cmd("PING") != ("+", "PONG")):
                raise AssertionError(f"unexpected tls-port state in {mode}")
            pair.require_server_pid(client, proc.pid)
            print(f"TLS {mode} file=6380 cli=0 effective=0 runtime=refused pid={proc.pid}", file=sys.stderr)


def check_operator_lifecycle(work, candidate, run):
    """Keep the live restart, observer ACL and topology checks in qualification."""
    binary, digest = candidate
    run("operator_lifecycle", [sys.executable, "-B", "scripts/test_fr_status.py", "--bin", binary],
        0, '"cluster-assigned"')
    expected = {
        "standalone", "info-denied", "access-restored", "primary", "replica",
        "replica-lost", "replica-returned", "primary-recovered", "sentinel",
        "sentinel-down", "primary-lost", "disconnected-0", "disconnected-1",
        "disconnected-2", "restarted", "watch-resumed", "sentinel-recovered",
        "cluster-denied", "cluster-unassigned", "cluster-assigned",
        "quorum-wrong-endpoint", "quorum-denied", "quorum-unreachable",
        "quorum-mixed", "quorum-recovered", "quorum-and-primary-down",
        "ledger-disabled", "ledger-untested", "ledger-failed", "ledger-retried",
    }
    try:
        rows = [json.loads(line) for line in (work / "operator_lifecycle.log").read_text().splitlines()
                if line.startswith("{")]
    except json.JSONDecodeError as exc:
        raise AssertionError(f"invalid operator observation in {work}") from exc
    if len(rows) != len(expected) or {r["scenario"] for r in rows} != expected:
        raise AssertionError("incomplete or duplicate operator observations")
    for row in rows:
        if (row["binary_sha256"] != digest or row["observed"] != row["expected"]
                or row["at_expiry"] != "unknown"):
            raise AssertionError(f'unexpected operator observation for {row["scenario"]}')


def check_client_transfer(work, engines, run):
    """Use the installed Redis client and cold readers, including a real pending entry."""
    cli = export_rdb.tool("redis-cli", os.environ.get("REDIS_CLI"))
    checker = export_rdb.tool("redis-check-rdb", os.environ.get("REDIS_CHECK_RDB"))
    for binary in (cli, checker):
        print(f"TOOL {binary.name} sha256={pair.sha256_file(binary)}", file=sys.stderr)
    smoke = ["bash", "scripts/redis_cli_smoke_test.sh", "--redis-cli", cli]
    fr, digest = engines["candidate"]
    run("cli_missing_server", [*smoke, "--bin", work / "absent"], 2, "non-executable binary")
    run("cli_missing_client", ["bash", smoke[1], "--bin", fr, "--redis-cli", work / "absent"],
        2, "non-executable binary")
    run("cli_wrong_build", [*smoke, "--bin", fr], 2, "SHA-256 mismatch",
        env={"FR_SHA256": "0" * 64})
    for mode in ("strict", "hardened"):
        run(f"cli_{mode}", [*smoke, "--bin", fr, "--mode", mode], 0, "33/33 passed",
            mode=mode, env={"FR_SHA256": digest})

    backup = [sys.executable, "-B", "scripts/export_rdb.py", "--redis-check-rdb", checker]
    asyncio.run(check_snapshot_framing())
    contexts = tls_contexts(work)
    _, _, cert, client_cert, client_key, _ = contexts
    run("tls_no_downgrade", [*backup, "--cacert", cert, "--output-dir", work / "downgrade"],
        2, "require --tls")
    run("tls_exclusive", [*backup, "--tls", "--redis-cli", cli, "--output-dir", work / "ambiguous"],
        2, "not allowed with argument")
    run("tls_verify_offline", [*backup, "--tls", "--verify", work / "absent"], 2, "requires --output-dir")
    run("tls_incomplete_identity", [*backup, "--tls", "--cert", client_cert,
                                    "--output-dir", work / "incomplete-key"], 2, "supplied together")
    run("tls_locked_key", [*backup, "--tls", "--cert", client_cert, "--key", client_key,
                           "--output-dir", work / "locked"], 1, "could not load TLS client")
    stalled = work / "tls-stalled"
    for label, command, status, reason in (
        ("tls_stalled", [*backup, "--output-dir", stalled], 3, "timed out"),
        ("tls_status_stalled", [sys.executable, "-B", "scripts/fr_status.py"], 2, '"reasons":["timeout"]'),
    ):
        with socket.socket() as silent:
            silent.bind(("127.0.0.1", 0))
            silent.listen(1)
            silent.settimeout(2)
            run(label, [*command, "--tls", "--port", silent.getsockname()[1], "--timeout", "1"],
                status, reason)
            with silent.accept()[0] as peer:
                peer.settimeout(2)
                if peer.recv(1) != b"\x16":
                    raise AssertionError(f"{label} did not start a TLS handshake")
    if (stalled / "dump.rdb").exists():
        raise AssertionError("a stalled handshake published a snapshot")
    with socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        failed = work / "incomplete"
        run("export_disconnected", [*backup, "--redis-cli", cli, "--port", reserved.getsockname()[1],
                                    "--output-dir", failed], 1, "redis-cli export failed")
        if (failed / "dump.rdb").exists():
            raise AssertionError("a failed transfer produced a finished snapshot")
    # Cross several read buffers with embedded NUL, CRLF and non-UTF8 bytes.
    # The repeated prefix alone compresses to under 2 KiB in both engines.
    blob = (bytes(range(256)) * 300 + b"\x00\r\n\xff"
            + hashlib.shake_256(b"snapshot-multi-buffer").digest(192 * 1024))
    deadline = int(time.time() * 1000) + 600_000

    def expect(client, reply, *args):
        actual = client.cmd(*args)
        if actual != reply:
            raise AssertionError(f"{args[0]} expected {str(reply)[:80]}, got {str(actual)[:80]}")

    def boot(stack, role, **kwargs):
        with contextlib.redirect_stdout(sys.stderr):
            server, port = pair.start(stack, role, *engines[role], False, None, False, **kwargs)
        client = stack.enter_context(contextlib.closing(pair.RespClient(port)))
        return server, port, client

    snapshots = []
    for writer in engines:
        directory = work / f"export-{writer}"
        snapshot = directory / "dump.rdb"
        with contextlib.ExitStack() as stack:
            server, port, client = boot(stack, writer)
            if writer == "oracle":
                pair.require_ok(client, "CONFIG", "SET", "repl-diskless-sync-delay", "0")
            pair.require_ok(client, "MULTI")
            expect(client, ("+", "QUEUED"), "SET", "blob", blob, "PXAT", str(deadline))
            expect(client, ("+", "QUEUED"), "INCR", "count")
            expect(client, ("*", [("+", "OK"), (":", 1)]), "EXEC")
            expect(client, ("$", b"1-0"), "XADD", "stream", "1-0", "body", "one")
            pair.require_ok(client, "XGROUP", "CREATE", "stream", "workers", "0")
            client.cmd_ok("XREADGROUP", "GROUP", "workers", "c", "STREAMS", "stream", ">")
            if client.cmd_ok("XPENDING", "stream", "workers")[0] != (":", 1):
                raise AssertionError("stream export needs a pending entry")
            pair.require_ok(client, "SELECT", "3")
            pair.require_ok(client, "SET", "blob", "db3")
            command = [*backup, "--redis-cli", cli, "--port", port, "--output-dir", directory]
            run(f"export_{writer}", command, 0, '"sha256"')
            pair.require_server_pid(client, server.pid)
            original = snapshot.read_bytes()
            report = read_report(work / f"export_{writer}.log")
            sha = hashlib.sha256(original).hexdigest()
            if (len(original) <= 2 * 65536
                    or report != {"path": str(snapshot), "bytes": len(original), "keys_read": 4,
                                  "rdb_version": 11, "sha256": sha}
                    or directory.stat().st_mode & 0o077 or snapshot.stat().st_mode & 0o077):
                raise AssertionError("incorrect snapshot identity, size or permissions")
            run(f"export_{writer}_reuse", command, 1, "destination already exists")
            snapshots.append((writer, snapshot, original))
            check_tls_status(work, writer, client, port, run, contexts)
            check_tls_quorum(work, writer, engines[writer], port, run, contexts)
            snapshots.extend(check_tls_export(work, writer, client, port, backup, run, contexts))
            pair.require_server_pid(client, server.pid)
        verify = [*backup, "--verify", snapshot, "--sha256"]
        run(f"verify_{writer}", [*verify, sha], 0, sha)
        run(f"verify_{writer}_wrong_digest", [*verify, "0" * 64], 1, "SHA-256 mismatch")
        for label, data, reason in (
            ("short", original[:8], "truncated"),
            ("checksum", original[:-1] + bytes([original[-1] ^ 1]), "redis-check-rdb rejected"),
            ("disabled", original[:-8] + bytes(8), "checksum disabled"),
            ("suffix", original + original, "exact file size"),
        ):
            damaged = work / f"{writer}-{label}.rdb"
            damaged.write_bytes(data)
            run(f"verify_{writer}_{label}", [*backup, "--verify", damaged], 1, reason)

    for writer, snapshot, original in snapshots:
        sha = hashlib.sha256(original).hexdigest()
        for reader in engines:
            data = work / f"{writer}-to-{reader}"
            data.mkdir(mode=0o700)
            shutil.copy(snapshot, data / "dump.rdb")
            with contextlib.ExitStack() as stack:
                server, _, client = boot(stack, reader, data_dir=data)
                expect(client, (":", 3), "DBSIZE")
                expect(client, ("$", blob), "GET", "blob")
                expect(client, (":", deadline), "PEXPIRETIME", "blob")
                expect(client, ("$", b"1"), "GET", "count")
                expect(client, (":", 1), "XACK", "stream", "workers", "1-0")
                expect(client, (":", 0), "XACK", "stream", "workers", "1-0")
                pair.require_ok(client, "MULTI")
                expect(client, ("+", "QUEUED"), "INCR", "count")
                expect(client, ("*", [(":", 2)]), "EXEC")
                pair.require_ok(client, "SELECT", "3")
                expect(client, (":", 1), "DBSIZE")
                expect(client, ("$", b"db3"), "GET", "blob")
                pair.require_server_pid(client, server.pid)
                print(f"RESTORED {writer}->{reader} sha256={sha} pid={server.pid} pxat={deadline}",
                      file=sys.stderr)
        if snapshot.read_bytes() != original:
            raise AssertionError("verification or reload altered the exported RDB")


def main():
    # Disposable test identities only, including for servers and OpenSSL.
    for key in ("REDISCLI_AUTH", "FR_STATUS_PASSWORD", "FR_TLS_KEY_PASSWORD"):
        os.environ.pop(key, None)
    client_only = sys.argv[1:2] == ["--client-only"]
    (fr, fhash), (rd, rhash) = pair.binaries(sys.argv[2:] if client_only else None)
    work = Path(tempfile.mkdtemp(prefix="test-live-pair-"))
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=pair.ROOT,
                                       text=True, timeout=10).strip()

    def run(label, argv, expected, reason, *, mode="strict", env=None, auth=None, key_password=None):
        begin = time.monotonic()
        command = list(map(str, argv))
        replay = ["env", *(f"{k}={v}" for k, v in env.items()), *command] if env else command
        child_env = os.environ.copy()
        if auth is not None:
            variable = "FR_STATUS_PASSWORD" if command[2] == "scripts/fr_status.py" else "REDISCLI_AUTH"
            child_env[variable] = auth
        if key_password is not None:
            child_env["FR_TLS_KEY_PASSWORD"] = key_password
        # Candidate paths and environment-supplied tool paths are arguments
        # to a repository script. Only these two launchers are valid here.
        if command[0] == sys.executable and command[1] == "-B":
            launcher = sys.executable
        elif command[0] == "bash" and command[1] in (
                "scripts/redis_cli_smoke_test.sh", "scripts/dsr_quality_gates.sh"):
            launcher = "bash"
        else:
            raise ValueError(f"unsupported test command: {command[:2]}")
        result = subprocess.run([launcher, *command[1:]], cwd=pair.ROOT, capture_output=True,
                                timeout=120, env={**child_env, **(env or {})})
        output = result.stdout + result.stderr
        if any(s and s.encode() in output for s in (auth, key_password)):
            raise AssertionError(f"{label} exposed credentials")
        ok = (result.returncode == expected and reason.encode() in output
              and (expected == 0 or b"COMPARED " not in output))
        log = work / (label + ".log")
        log.write_bytes(output)
        print(json.dumps(dict(
            schema_version="fr_testlog_v1", ts_utc=datetime.now(timezone.utc).isoformat(),
            suite_id="live_pair", test_or_scenario_id=label, packet_id="FR-P2C-002",
            mode=mode, verification_path="e2e", seed=0, revision=revision,
            candidate_sha256=fhash, oracle_sha256=rhash,
            input_digest=hashlib.sha256(json.dumps(replay).encode()).hexdigest(),
            output_digest=hashlib.sha256(output).hexdigest(),
            duration_ms=round((time.monotonic() - begin) * 1000),
            outcome="pass" if ok else "fail", reason_code=label, expected_exit=expected,
            actual_exit=result.returncode, expected_marker=reason,
            replay_cmd=shlex.join(replay), artifact_refs=[str(log)],
        )), flush=True)
        if not ok:
            raise SystemExit(f"unexpected {label} result, see {log}")

    check_client_transfer(work, {"candidate": (fr, fhash), "oracle": (rd, rhash)}, run)
    check_tls_startup(work, (fr, fhash))
    check_operator_lifecycle(work, (fr, fhash), run)
    if client_only:
        return
    check_reader()
    check_cluster_admin()
    check_slo_measurements()
    check_blocking_fixture(work)
    check_replay_fixture(work)
    check_replication_fixture(work)
    # Real exited and non-listening processes, without a substitute server.
    with contextlib.ExitStack() as stack, socket.socket() as reserved:
        reserved.bind(("127.0.0.1", 0))
        with contextlib.redirect_stdout(sys.stderr):
            server, _ = pair.start(stack, "oracle", rd, rhash, False, None, False)
        must_reject("did not become ready", pair.wait_port_ready, reserved.getsockname()[1],
                    server, 0.1)
    must_reject("exited early", pair.wait_port_ready, 0, server)

    check_report_pair(work / "report-pair", [(fr, fhash), (rd, rhash)], run)

    p0 = ["bash", "scripts/dsr_quality_gates.sh", "--verify-p0-gates-only", fr, rd]
    run("missing_upgrade_writer", p0, 2, "missing or non-executable old_v030",
        env={"FR_PREVIOUS_RELEASE_BIN": str(work / "missing-writer")})
    run("substituted_upgrade_writer", p0, 2, "does not match a published v0.3.0 executable",
        env={"FR_PREVIOUS_RELEASE_BIN": str(rd)})
    if previous := os.environ.get("FR_PREVIOUS_RELEASE_BIN"):
        cold = [sys.executable, "-B", "scripts/cold_upgrade_durability_gate.py",
                "--bin", fr, "--redis-bin", rd, "--old-bin", previous]
        run("missing_fec", cold + ["--fr-fec", work / "missing-fec"], 2, "non-executable fr_fec")
        run("mixed_upgrade", cold + ["--fr-sha256", rhash], 2, "candidate SHA-256 mismatch")
        run("duplicate_upgrade", cold + ["--bin", previous], 2, "duplicate executable SHA-256")
        report = work / "upgrade.json"
        external_key = work / "operator.key"
        run("cold_upgrade", cold + ["--fr-sha256", fhash, "--redis-sha256", rhash, "--report", report],
            0, "PASS cold_upgrade_durability_gate", env={"FRANKENREDIS_FEC_AUTH_KEY_FILE": str(external_key)})
        result = pair.read_object(report)
        identities = result["identities"]
        if (external_key.exists() or result["verdict"] != "PASS" or len(result["cold_upgrade"]) != 4
                or identities["candidate_sha256"] != fhash or identities["redis_724_sha256"] != rhash
                or identities["old_v030_sha256"] != pair.sha256_file(Path(previous))
                or identities["fr_fec_sha256"] != pair.sha256_file(pair.ROOT / "target/release-perf/fr-fec")
                or len({v["reason"] for v in result["raptorq_durability"]["negatives"].values()}) != 5):
            raise AssertionError("cold upgrade used an external key, inconsistent binaries or incomplete cases")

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
        gate = [sys.executable, "-B", pair.gate_path(name)]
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
