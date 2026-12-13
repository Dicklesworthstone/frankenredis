#!/usr/bin/env python3
"""Spec §17 live SLO diagnostics against Redis 7.2.4 (j6rnr.5 / g3z6n).

Runs `target/release-perf/fr-bench` with `--client-threads` against live
`target/release-perf/frankenredis` and live vendored `redis-server` 7.2.4 in the
SAME invocation, emitting self-reported ELF SHA-256s, host quiescence telemetry
and command-mix cost attribution. Diagnostic ratios alone cannot qualify a release.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import random
import statistics
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, closing
from pathlib import Path
from typing import Any


import _live_pair as pair
from rc2_whole_system_qualification import (
    DEFAULT_FR, DEFAULT_REDIS, ROOT, RespClient, parse_info_map, proc_status_int,
    check_persistence_overlap, reserve_ports, sha256_file, stop_proc, wait_until,
)


DEFAULT_BENCH = ROOT / "target" / "release-perf" / "fr-bench"


def sample_host_quiescence(window_s: float = 0.5) -> dict[str, Any]:
    def snap() -> dict[str, tuple[int, int]]:
        out: dict[str, tuple[int, int]] = {}
        with open("/proc/stat", encoding="utf-8") as f:
            for line in f:
                if line.startswith("cpu") and line[3:4].isdigit():
                    parts = line.split()
                    vals = [int(x) for x in parts[1:]]
                    idle = vals[3] + (vals[4] if len(vals) > 4 else 0)
                    # Guest time is already included in user and nice.
                    out[parts[0]] = (sum(vals[:8]), idle)
        return out

    a = snap()
    time.sleep(window_s)
    b = snap()
    if not a or a.keys() != b.keys():
        raise RuntimeError("empty or changing CPU set")
    busy = {}
    for k in a:
        ticks = b[k][0] - a[k][0]
        idle = b[k][1] - a[k][1]
        if ticks <= 0 or not 0 <= idle <= ticks:
            raise RuntimeError(f"invalid CPU ticks for {k}")
        busy[k] = 100.0 * (ticks - idle) / ticks
    max_busy = max(busy.values())
    cpus_gt_20 = sum(1 for v in busy.values() if v > 20.0)
    return {
        "cpu_count": len(busy),
        "cpu_busy_pct": busy,
        "affinity": sorted(os.sched_getaffinity(0)),
        "loadavg_1m_5m_15m": [round(x, 3) for x in os.getloadavg()],
        "max_cpu_busy_pct": max_busy,
        "median_cpu_busy_pct": round(sorted(busy.values())[len(busy) // 2], 2) if busy else 0.0,
        "cpus_gt_20_pct": cpus_gt_20,
        "host_quiet_all_le_20pct": cpus_gt_20 == 0,
    }


def verify_child(proc: subprocess.Popen[bytes], port: int, *, reset: bool = False) -> None:
    """Keep process identity and any destructive operation on the same connection."""
    with closing(RespClient(port, timeout=5)) as client:
        pair.require_server_pid(client, proc.pid)
        if proc.poll() is not None:
            raise RuntimeError("benchmark child exited")
        if reset:
            pair.require_ok(client, "FLUSHALL")
            if client.cmd("DBSIZE") != (":", 0):
                raise RuntimeError("benchmark reset did not empty the database")


def wait_replica_up(proc: subprocess.Popen[bytes], port: int, primary: int) -> None:
    with closing(RespClient(port, timeout=2)) as client:
        pair.require_server_pid(client, proc.pid)

        def linked() -> bool:
            info = parse_info_map(client.cmd_ok("INFO", "replication"))
            return (info.get("role") == "slave" and info.get("master_link_status") == "up"
                    and info.get("master_port") == str(primary))

        wait_until(f"replica {port} connected to {primary}", linked, timeout=15)


def run_bench_json(bench_bin: Path, args: list[str], tmpdir: Path, tag: str, timeout: float = 180.0) -> dict[str, Any]:
    out_file = tmpdir / f"bench_{tag}.json"
    cp = subprocess.run(
        [bench_bin, "--json-out", out_file, *args],
        capture_output=True, text=True, timeout=timeout, check=False,
    )
    if cp.returncode != 0:
        raise RuntimeError(f"fr-bench failed rc={cp.returncode}: {args}\nstderr={cp.stderr}\nstdout={cp.stdout[:400]}")
    try:
        return json.loads(out_file.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"invalid fr-bench output {out_file}") from exc


def cpu_ticks(pid: int) -> int:
    # utime and stime are fields 14 and 15, after the parenthesized comm.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])


WORKLOADS = (
    ("set", 1, 80000), ("set", 16, 200000), ("get", 1, 80000), ("get", 16, 200000),
    ("incr", 1, 80000), ("incr", 16, 200000), ("hset", 16, 200000), ("hget", 16, 200000),
    ("lpush", 16, 200000), ("lpop", 16, 200000), ("mixed", 1, 80000), ("mixed", 16, 200000),
    ("xadd-maxlen", 16, 100000), ("zrange-withscores", 16, 100000), ("lrange", 16, 100000),
    ("hgetall", 16, 100000), ("smembers", 16, 100000), ("dump", 16, 100000),
)
PAIRS = (("fr_a", "fr_b"), ("redis_a", "redis_b"), ("fr", "redis"))
RESAMPLES = 20000


def block_order(seed: int, blocks: int):
    """Keep each pair adjacent. Mirror its order and position in the second half."""
    rng = random.Random(seed)
    for _ in range(blocks):
        groups = list(PAIRS)
        rng.shuffle(groups)
        order = [label for group in groups for label in rng.sample(group, 2)]
        yield order + order[::-1]


def paired_intervals(rows: list[dict[str, Any]], seed: int) -> dict[str, Any]:
    """Resample whole mirrored blocks, keeping both engines and their nulls together."""
    logs = []
    for row in rows:
        rates = [row[label]["ops_per_sec"] for group in PAIRS for label in group]
        if any(type(x) not in (int, float) or not math.isfinite(x) or x <= 0 for x in rates):
            raise ValueError("invalid paired rate")
        logs.append([math.log(a / b) for a, b in zip(rates[::2], rates[1::2], strict=True)])
    if len(logs) < 10 or len(logs) % 2:
        raise ValueError("need at least five complete mirrored blocks")
    blocks = list(zip(logs[::2], logs[1::2], strict=True))
    rng = random.Random(seed)
    distributions = [[], [], []]
    for _ in range(RESAMPLES):
        sample = rng.choices(blocks, k=len(blocks))
        for i, dist in enumerate(distributions):
            dist.append(statistics.median(r[i] for block in sample for r in block))
    stats = {}
    for i, name in enumerate(("fr_null", "redis_null", "fr_over_redis")):
        dist = sorted(distributions[i])
        values = [r[i] for r in logs]
        stats[name] = {
            "log_ratios": values, "median": math.exp(statistics.median(values)),
            "ci95": [math.exp(dist[RESAMPLES // 40]), math.exp(dist[-1 - RESAMPLES // 40])],
        }
    controls = [stats["fr_null"], stats["redis_null"]]
    radius = max(abs(bound - 1) for null in controls for bound in null["ci95"])
    band = 2 * radius  # no additional absolute floor for this diagnostic
    valid = all(0.98 <= null["median"] <= 1.02 for null in controls)
    low, high = stats["fr_over_redis"]["ci95"]
    direction = "undecidable"
    if not valid:
        direction = "invalid"
    elif low > 1 + band:
        direction = "higher"
    elif high < 1 - band:
        direction = "lower"
    return {**stats, "resamples": RESAMPLES, "decision_band": [1 - band, 1 + band],
            "controls_valid": valid, "pointwise_direction": direction}


def paired_cell(measure, blocks: int, seed: int) -> dict[str, Any]:
    if blocks < 5:
        raise ValueError("paired runs require at least five mirrored blocks")
    warmup = [measure("fr"), measure("redis")]
    rows = []
    for order in block_order(seed, blocks):
        for half in (order[:6], order[6:]):
            rows.append({label: measure(label.split("_")[0]) for label in half})
    stats = paired_intervals(rows, seed)
    return {
        "seed": seed, "warmup": warmup, "rounds": rows, "paired": stats,
        "fr_over_redis": stats["fr_over_redis"]["median"],
        "fr_aa_null_median": stats["fr_null"]["median"],
        "redis_aa_null_median": stats["redis_null"]["median"],
        **{f"{arm}_ops": statistics.median(r[arm]["ops_per_sec"] for r in rows) for arm in ("fr", "redis")},
        **{f"{arm}_p99_us": statistics.median(r[arm]["latency_us"]["p99"] for r in rows)
           for arm in ("fr", "redis")},
    }


def quiet(report: dict[str, Any]) -> bool:
    before, after = (report[f"host_quiescence_{phase}"] for phase in ("before", "after"))
    if not before.get("affinity") or before["affinity"] != after.get("affinity"):
        return False
    for snap in (before, after):
        readings = snap.get("cpu_busy_pct", {})
        if (not readings or len(readings) != snap["cpu_count"]
                or readings.keys() != before["cpu_busy_pct"].keys()
                or any(type(v) not in (int, float) or not 0 <= v <= 20 for v in readings.values())
                or any(f"cpu{cpu}" not in readings for cpu in snap["affinity"])):
            return False
    return True


def positive(value: Any) -> float:
    if type(value) not in (int, float) or not math.isfinite(value) or value <= 0:
        raise ValueError(f"missing or invalid denominator or metric: {value!r}")
    return value


def budgets(report: dict[str, Any], reference: dict[str, Any] | None = None) -> dict[str, Any]:
    """Recompute from raw metrics. Keep both the numerator and denominator on each line."""
    slos = report["slos"]
    mix = slos["slo3_command_mix"]
    result = {"parse_p95": {"state": "superseded", "by": "end-to-end latency"}}

    def limit(name, value, target, *, minimum=False):
        passed = positive(value) >= target if minimum else positive(value) <= target
        result[name] = {"value": value, "limit": target, "state": "measured" if passed else "failed"}

    def regression(name, a, b, pct):
        failed = 100 * positive(b) > (100 + pct) * positive(a)
        result[name] = {"baseline": a, "observed": b, "delta_pct": 100 * (b - a) / a,
                        "limit_pct": pct, "state": "failed" if failed else "measured"}

    for depth in (1, 16):
        row = mix[f"p{depth}_fr"]
        if row["pipeline"] != depth or row["workload"] != "slo:command-mix":
            raise ValueError("command-mix workload mismatch")
        limit(f"dispatch_p{depth}_p95_us", row["latency_us"]["p95"], 1500)
    limit("throughput_p16_ops", mix["p16_fr"]["ops_per_sec"], 150000, minimum=True)
    for label, key, pct in (("ttl", "slo4_ttl_regression", 8), ("aof", "slo5_aof_regression", 12)):
        arm = slos[key]["fr"]["slo_report"]
        if arm["slo_mode"] != f"{label}-regression":
            raise ValueError("regression workload mismatch")
        regression(label + "_p95_us", arm["baseline_p95_us"], arm["treatment_p95_us"], pct)
    lag = slos["slo6_repl_lag"]["fr"]["slo_report"]
    if lag["slo_mode"] != "repl-lag":
        raise ValueError("replication workload mismatch")
    limit("replica_p95_us", lag["treatment_p95_us"], 250000)
    if reference is None:
        result["peak_rss_kib"] = result["p99_us"] = {"state": "unmeasured"}
    else:
        baseline = reference["slos"]["slo3_command_mix"]["p16_fr"]
        regression("peak_rss_kib", baseline["server"]["peak_rss_kib"],
                   mix["p16_fr"]["server"]["peak_rss_kib"], 10)
        for wl, pipe, _ in WORKLOADS:
            cell = f"{wl}@p{pipe}"
            regression("p99_us/" + cell, reference["matrix_cells"][cell]["fr_p99_us"],
                       report["matrix_cells"][cell]["fr_p99_us"], 10)
    return result


def invalid_controls(report: dict[str, Any]) -> list[str]:
    cells = report["matrix_cells"]
    return [key for key, cell in cells.items() if any(
        not 0.98 <= positive(cell[f"{arm}_aa_null_median"]) <= 1.02 for arm in ("fr", "redis")
    )]


def validate_matrix(report: dict[str, Any]) -> None:
    """Validate the original run order and identities before using a historical reference."""
    cells = report["matrix_cells"]
    if (report.get("schema_version") != "fr_rc2_slo_rebaseline/v2"
            or report.get("matrix_paired") is not True or report["trials"] < 5
            or set(cells) != {f"{wl}@p{pipe}" for wl, pipe, _ in WORKLOADS}):
        raise ValueError("missing paired matrix or workload")
    if not quiet(report):
        raise ValueError("invalid or noisy host CPU samples")
    if report.get("disposition") in ("invalid", "failed") or invalid_controls(report):
        raise ValueError("invalid report or out-of-band control")
    digests = {report[f"{arm}_elf_sha256"] for arm in ("fr", "redis", "bench")}
    if len(digests) != 3 or any(len(d) != 64 or len(bytes.fromhex(d)) != 32 for d in digests):
        raise ValueError("missing or duplicate executable identities")
    for arm, role in (("fr", "candidate"), ("redis", "oracle")):
        for depth, requests in ((1, 80000), (16, 200000)):
            mix = report["slos"]["slo3_command_mix"][f"p{depth}_{arm}"]
            if (mix["server"]["role"] != role or mix["server"]["elf_sha256"] != report[f"{arm}_elf_sha256"]
                    or mix["harness_elf_sha256"] != report["bench_elf_sha256"]
                    or mix["workload"] != "slo:command-mix" or mix["requests"] != requests
                    or mix["latency_us"]["samples"] != requests or mix["pipeline"] != depth
                    or mix["client_threads"] != min(50, report["client_threads"])
                    or mix["clients"] != 50 or mix["trials"] != report["trials"]):
                raise ValueError("mismatched command-mix measurement")
            positive(mix["server"]["peak_rss_kib"])
    last_end = 0
    for index, (wl, pipe, reqs) in enumerate(WORKLOADS):
        name = f"{wl}@p{pipe}"
        cell = cells[name]
        seed = report["seed"] + index
        rows = cell["rounds"]
        orders = list(block_order(seed, report["trials"]))
        if len(rows) != 2 * len(orders) or len(cell["warmup"]) != 2:
            raise ValueError(f"{name}: incomplete blocks")
        for n, row in enumerate(rows):
            offset = 6 * (n % 2)
            for label in orders[n // 2][offset:offset + 6]:
                arm = label.split("_")[0]
                trial = row[label]
                server = trial["server"]
                if (server["role"] != ("candidate" if arm == "fr" else "oracle")
                        or server["elf_sha256"] != report[f"{arm}_elf_sha256"]
                        or trial["harness_elf_sha256"] != report["bench_elf_sha256"]
                        or not last_end <= server["start_ns"] < server["end_ns"]
                        or trial["client_threads"] != min(50, report["client_threads"])
                        or (trial["workload"], trial["pipeline"], trial["requests"], trial["clients"],
                            trial["trials"], trial["latency_us"]["samples"]) != (wl, pipe, reqs, 50, 1, reqs)):
                    raise ValueError(f"{name}: mismatched workload, clock or executable")
                last_end = server["end_ns"]
                for cpu in (server["cpu_pct"], trial["client_cpu_pct"]):
                    if not math.isfinite(cpu) or cpu < 0:
                        raise ValueError(f"{name}: invalid CPU measurement")
                positive(server["peak_rss_kib"])
                for field in ("p50", "p95", "p99"):
                    positive(trial["latency_us"][field])
        lat = statistics.median(row["fr"]["latency_us"]["p99"] for row in rows)
        stats = paired_intervals(rows, seed)
        if (cell["fr_p99_us"] != lat or cell["paired"] != stats or not stats["controls_valid"]
                or cell["seed"] != seed or cell["fr_aa_null_median"] != stats["fr_null"]["median"]
                or cell["redis_aa_null_median"] != stats["redis_null"]["median"]):
            raise ValueError(f"{name}: inconsistent summary or invalid independent control")


def check_overlap(report: dict[str, Any], fr_hash: str, redis_hash: str) -> None:
    if (report.get("fr_elf_sha256") != fr_hash or report.get("redis_elf_sha256") != redis_hash
            or report.get("schema_version") != "fr_rc2_whole_system_qualification/v1"):
        raise ValueError("whole-system executable or receipt mismatch")
    stage, = (s for s in report["stages"] if s["stage"] == 3)
    if stage["passed"] is not True:
        raise ValueError("failed persistence stage")
    details = stage["details"]
    samples = details["persistence_samples"]
    if check_persistence_overlap(samples) != details["persistence_overlap_counts"]:
        raise ValueError("inconsistent persistence overlap counts")


def run_all(
    fr_bin: Path,
    bench_bin: Path,
    redis_bin: Path,
    trials: int,
    client_threads: int,
    skip_matrix: bool,
    json_out: Path | None,
    paired: bool = False,
    seed: int = 724,
    reference: dict[str, Any] | None = None,
    expected: dict[str, str] | None = None,
    receipt_hashes: dict[str, str] | None = None,
) -> dict[str, Any]:
    tmpdir = Path(tempfile.mkdtemp(prefix="fr-rc2-slo-"))
    quiescence_before = sample_host_quiescence(0.5)
    print(f"[quiescence/before] max busy {quiescence_before['max_cpu_busy_pct']:.2f}%", flush=True)
    if expected and not quiescence_before["host_quiet_all_le_20pct"]:
        raise ValueError("host not quiet before run, at least one CPU above 20%")

    slos: dict[str, Any] = {}
    matrix_cells: dict[str, Any] = {}
    if trials < 1 or client_threads < 1:
        raise ValueError("trials and client threads must be positive")
    hashes = {"candidate": sha256_file(fr_bin), "oracle": sha256_file(redis_bin), "bench": sha256_file(bench_bin)}
    if len(set(hashes.values())) != 3:
        raise ValueError("duplicate benchmark executable roles")
    if expected and hashes != expected:
        raise ValueError("pinned SHA-256 mismatch")
    if expected:
        if not reference or not paired or not receipt_hashes:
            raise ValueError("missing paired reference or receipt identities")
        for field, required in (("worker", os.uname().nodename), ("client_threads", client_threads),
                                ("trials", trials), ("mode", "strict"), ("bench_elf_sha256", hashes["bench"]),
                                ("redis_elf_sha256", hashes["oracle"])):
            if reference[field] != required:
                raise ValueError(f"reference mismatch: {field}")
        if reference["host_quiescence_before"]["affinity"] != quiescence_before["affinity"]:
            raise ValueError("reference CPU affinity mismatch")
    stack = ExitStack()
    targets = {}
    counter = 0

    def launch(role: str, port: int, *extra: str) -> subprocess.Popen[bytes]:
        binary = fr_bin if role == "candidate" else redis_bin
        flags = ["--mode", "strict", "--save", ""] if role == "candidate" else []
        proc, _ = pair.start(stack, role, binary, hashes[role], False, None, True,
                             port=port, extra_args=[*flags, *extra])
        targets[port] = proc, role
        return proc

    def run_b(args: list[str], timeout: float = 180.0) -> dict[str, Any]:
        nonlocal counter
        counter += 1
        port = int(args[args.index("--port") + 1])
        proc, role = targets[port]
        for flag in ("--port", "--baseline-port", "--replica-port"):
            if flag in args:
                endpoint = int(args[args.index(flag) + 1])
                server, engine = targets[endpoint]
                if role != engine:
                    raise ValueError("inconsistent benchmark endpoints")
                verify_child(server, endpoint)
        ticks = cpu_ticks(proc.pid)
        start = time.monotonic_ns()
        row = run_bench_json(bench_bin, args, tmpdir, str(counter), timeout=timeout)
        end = time.monotonic_ns()
        ticks = cpu_ticks(proc.pid) - ticks
        verify_child(proc, port)
        if (row.get("harness_elf_sha256") != hashes["bench"] or row.get("port") != port
                or row.get("host") != "127.0.0.1"):
            raise RuntimeError("fr-bench executable or endpoint mismatch")
        if not math.isfinite(row["ops_per_sec"]) or row["ops_per_sec"] <= 0:
            raise RuntimeError("invalid throughput")
        row["server"] = {
            "role": role, "pid": proc.pid, "elf_sha256": hashes[role],
            "start_ns": start, "end_ns": end, "peak_rss_kib": proc_status_int(proc.pid, "VmHWM"),
            "cpu_ticks": ticks, "cpu_pct": 1e11 * ticks / os.sysconf("SC_CLK_TCK") / (end - start),
        }
        return row

    try:
        # ------------------------------------------------------------------
        # 1. SLO-3 / g3z6n: command-mix P=1 (saturation) + P=16 (throughput)
        # ------------------------------------------------------------------
        p_fr, p_rd = reserve_ports(2)
        fr_p = launch("candidate", p_fr)
        rd_p = launch("oracle", p_rd)

        print("[SLO-3 / g3z6n] command-mix P=1 (multi-threaded client saturation) ...", flush=True)
        slo3_p1_fr = run_b(
            [
                "--port", str(p_fr),
                "--slo-mode", "command-mix",
                "--clients", "50",
                "--client-threads", str(client_threads),
                "--pipeline", "1",
                "--requests", "80000",
                "--trials", str(trials),
            ],
        )
        slo3_p1_rd = run_b(
            [
                "--port", str(p_rd),
                "--slo-mode", "command-mix",
                "--clients", "50",
                "--client-threads", str(client_threads),
                "--pipeline", "1",
                "--requests", "80000",
                "--trials", str(trials),
            ],
        )
        print("[SLO-3 / g3z6n] command-mix P=16 (pipelined mixed saturation) ...", flush=True)
        slo3_p16_fr = run_b(
            [
                "--port", str(p_fr),
                "--slo-mode", "command-mix",
                "--clients", "50",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "200000",
                "--trials", str(trials),
            ],
        )
        slo3_p16_rd = run_b(
            [
                "--port", str(p_rd),
                "--slo-mode", "command-mix",
                "--clients", "50",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "200000",
                "--trials", str(trials),
            ],
        )
        slos["slo3_command_mix"] = {
            "p1_fr": slo3_p1_fr,
            "p1_redis": slo3_p1_rd,
            "p1_fr_over_redis": slo3_p1_fr["ops_per_sec"] / slo3_p1_rd["ops_per_sec"],
            "p16_fr": slo3_p16_fr,
            "p16_redis": slo3_p16_rd,
            "p16_fr_over_redis": slo3_p16_fr["ops_per_sec"] / slo3_p16_rd["ops_per_sec"],
            "slo3_target_ops_per_sec": 150000,
            "p1_breaks_75k_ceiling": slo3_p1_fr["ops_per_sec"] > 75000.0,
            "p16_meets_150k_slo": slo3_p16_fr["ops_per_sec"] >= 150000.0,
        }
        print(
            f"  P=1:  FR={slo3_p1_fr['ops_per_sec']:.0f} ops/s (client_cpu={slo3_p1_fr['client_cpu_pct']:.1f}%) vs RD={slo3_p1_rd['ops_per_sec']:.0f} ops/s ({slos['slo3_command_mix']['p1_fr_over_redis']:.3f}x)\n"
            f"  P=16: FR={slo3_p16_fr['ops_per_sec']:.0f} ops/s vs RD={slo3_p16_rd['ops_per_sec']:.0f} ops/s ({slos['slo3_command_mix']['p16_fr_over_redis']:.3f}x)",
            flush=True,
        )

        # ------------------------------------------------------------------
        # 2. SLO-4: TTL sweep regression <= +8%
        # ------------------------------------------------------------------
        print("[SLO-4] ttl-regression (p95 regression <= +8%) ...", flush=True)
        verify_child(fr_p, p_fr, reset=True)
        verify_child(rd_p, p_rd, reset=True)
        slo4_fr = run_b(
            [
                "--port", str(p_fr),
                "--slo-mode", "ttl-regression",
                "--clients", "32",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "100000",
                "--keyspace", "10000",
                "--ttl-ms", "500",
                "--trials", str(trials),
            ],
        )
        slo4_rd = run_b(
            [
                "--port", str(p_rd),
                "--slo-mode", "ttl-regression",
                "--clients", "32",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "100000",
                "--keyspace", "10000",
                "--ttl-ms", "500",
                "--trials", str(trials),
            ],
        )
        slos["slo4_ttl_regression"] = {
            "fr": slo4_fr,
            "redis": slo4_rd,
            "passed": bool(slo4_fr["slo_report"]["passed"]),
        }
        print(
            f"  FR TTL p95 reg={slo4_fr['slo_report']['observed_metric']:+.2f}% (passed={slo4_fr['slo_report']['passed']}) | "
            f"RD TTL p95 reg={slo4_rd['slo_report']['observed_metric']:+.2f}%",
            flush=True,
        )

        # ------------------------------------------------------------------
        # 3. Core paired live matrix (while FR & RD are clean, before stopping)
        # ------------------------------------------------------------------
        if not skip_matrix:
            print("[Matrix] Live FrankenRedis vs Redis 7.2.4 core workloads ...", flush=True)
            ratios: list[float] = []
            for index, (wl, pipe, reqs) in enumerate(WORKLOADS):
                cell = f"{wl}@p{pipe}"
                common = [
                    "--workload", wl,
                    "--clients", "50",
                    "--client-threads", str(client_threads),
                    "--pipeline", str(pipe),
                    "--requests", str(reqs),
                    "--trials", "1" if paired else str(trials),
                ]

                def measure(arm: str) -> dict[str, Any]:
                    proc, port = {"fr": (fr_p, p_fr), "redis": (rd_p, p_rd)}[arm]
                    verify_child(proc, port, reset=True)
                    result = run_b(["--port", str(port)] + common)
                    if (result["workload"], result["pipeline"], result["requests"],
                            result["latency_us"]["samples"]) != (wl, pipe, reqs, reqs):
                        raise RuntimeError(f"{cell}: wrong workload or incomplete sample")
                    return result

                if paired:
                    summary = paired_cell(measure, trials, seed + index)
                    matrix_cells[cell] = summary
                    ratios.append(summary["fr_over_redis"])
                    print(f"  {cell:22s}: controls_valid={summary['paired']['controls_valid']}", flush=True)
                    continue
                fr_r = measure("fr")
                rd_r = measure("redis")
                ratio = fr_r["ops_per_sec"] / rd_r["ops_per_sec"]
                ratios.append(ratio)
                matrix_cells[cell] = {
                    "fr_ops": fr_r["ops_per_sec"],
                    "redis_ops": rd_r["ops_per_sec"],
                    "fr_over_redis": ratio,
                    "fr_p99_us": fr_r["latency_us"]["p99"],
                    "redis_p99_us": rd_r["latency_us"]["p99"],
                    "fr_cv_pct": round(fr_r["cv_pct"], 2),
                    "redis_cv_pct": round(rd_r["cv_pct"], 2),
                    "fr_aa_null_median": fr_r["dual_aa_null"]["ratio_median"],
                    "redis_aa_null_median": rd_r["dual_aa_null"]["ratio_median"],
                    "fr": fr_r, "redis": rd_r,
                }
                print(
                    f"  {cell:22s}: FR={fr_r['ops_per_sec']:10.0f} vs RD={rd_r['ops_per_sec']:10.0f} -> {ratio:.3f}x (p99 {fr_r['latency_us']['p99']}us vs {rd_r['latency_us']['p99']}us)",
                    flush=True,
                )
            geomean = math.exp(sum(math.log(r) for r in ratios) / len(ratios)) if ratios else 0.0
            slos["matrix_summary"] = {
                "cells": len(ratios),
                "design": "paired" if paired else "sequential",
                "aggregate_claim": None,
                "geomean_fr_over_redis": round(geomean, 4),
            }
            print(
                f"  [Matrix Summary] descriptive geomean={geomean:.4f}x",
                flush=True,
            )

        stop_proc(fr_p)
        stop_proc(rd_p)

        # ------------------------------------------------------------------
        # 4. SLO-5: AOF append overhead (everysec) <= +12%
        # ------------------------------------------------------------------
        print("[SLO-5] aof-regression (AOF everysec vs no-AOF p95 <= +12%) ...", flush=True)
        p_fr_base, p_fr_aof, p_rd_base, p_rd_aof = reserve_ports(4)
        fr_base = launch("candidate", p_fr_base)
        fr_aof = launch("candidate", p_fr_aof, "--appendonly", "yes", "--appendfsync", "everysec")
        rd_base = launch("oracle", p_rd_base)
        rd_aof = launch("oracle", p_rd_aof, "--appendonly", "yes", "--appendfsync", "everysec")

        slo5_fr = run_b(
            [
                "--slo-mode", "aof-regression",
                "--baseline-port", str(p_fr_base),
                "--port", str(p_fr_aof),
                "--clients", "32",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "100000",
                "--trials", str(trials),
            ],
        )
        slo5_rd = run_b(
            [
                "--slo-mode", "aof-regression",
                "--baseline-port", str(p_rd_base),
                "--port", str(p_rd_aof),
                "--clients", "32",
                "--client-threads", str(client_threads),
                "--pipeline", "16",
                "--requests", "100000",
                "--trials", str(trials),
            ],
        )
        slos["slo5_aof_regression"] = {
            "fr": slo5_fr,
            "redis": slo5_rd,
            "passed": bool(slo5_fr["slo_report"]["passed"]),
        }
        print(
            f"  FR AOF p95 reg={slo5_fr['slo_report']['observed_metric']:+.2f}% (passed={slo5_fr['slo_report']['passed']}) | "
            f"RD AOF p95 reg={slo5_rd['slo_report']['observed_metric']:+.2f}%",
            flush=True,
        )
        for p in (fr_base, fr_aof, rd_base, rd_aof):
            stop_proc(p)

        # ------------------------------------------------------------------
        # 5. SLO-6: Replication catch-up lag p95 <= 250 ms
        # ------------------------------------------------------------------
        print("[SLO-6] repl-lag (primary -> replica catch-up p95 <= 250 ms) ...", flush=True)
        p_fr_m, p_fr_r, p_rd_m, p_rd_r = reserve_ports(4)
        launch("candidate", p_fr_m)
        fr_r = launch("candidate", p_fr_r, "--replicaof", "127.0.0.1", str(p_fr_m))
        wait_replica_up(fr_r, p_fr_r, p_fr_m)
        launch("oracle", p_rd_m)
        rd_r = launch("oracle", p_rd_r, "--replicaof", "127.0.0.1", str(p_rd_m))
        wait_replica_up(rd_r, p_rd_r, p_rd_m)

        slo6_fr = run_b(
            [
                "--slo-mode", "repl-lag",
                "--port", str(p_fr_m),
                "--replica-port", str(p_fr_r),
                "--burst-size", "500",
                "--trials", str(max(trials, 5)),
            ],
        )
        slo6_rd = run_b(
            [
                "--slo-mode", "repl-lag",
                "--port", str(p_rd_m),
                "--replica-port", str(p_rd_r),
                "--burst-size", "500",
                "--trials", str(max(trials, 5)),
            ],
        )
        slos["slo6_repl_lag"] = {
            "fr": slo6_fr,
            "redis": slo6_rd,
            "passed": bool(slo6_fr["slo_report"]["passed"]),
        }
        print(
            f"  FR repl lag p95={slo6_fr['slo_report']['observed_metric']:.3f}ms (passed={slo6_fr['slo_report']['passed']}) | "
            f"RD repl lag p95={slo6_rd['slo_report']['observed_metric']:.3f}ms",
            flush=True,
        )
    finally:
        stack.close()

    quiescence_after = sample_host_quiescence(0.5)
    print(f"[quiescence/after] max busy {quiescence_after['max_cpu_busy_pct']:.2f}%", flush=True)

    report = {
        "schema_version": "fr_rc2_slo_rebaseline/v2",
        "worker": os.uname().nodename,
        "trials": trials, "client_threads": client_threads, "seed": seed,
        "mode": "strict", "raw_directory": str(tmpdir),
        "retries": 0, "matrix_paired": paired,
        "fr_binary": str(fr_bin),
        "fr_elf_sha256": hashes["candidate"],
        "bench_binary": str(bench_bin),
        "bench_elf_sha256": hashes["bench"],
        "redis_binary": str(redis_bin),
        "redis_elf_sha256": hashes["oracle"],
        "host_quiescence_before": quiescence_before,
        "host_quiescence_after": quiescence_after,
        "input_sha256": receipt_hashes,
        "slos": slos,
        "matrix_cells": matrix_cells,
    }
    report["host_was_quiet_both_phases"] = quiet(report)
    report["budgets"] = budgets(report, reference)
    report["out_of_band_cells"] = invalid_controls(report)
    report["disposition"] = "diagnostic"
    if expected:
        try:
            validate_matrix(report)
        except ValueError as exc:
            report["disposition"] = "invalid"
            report["reason"] = str(exc)
        else:
            failed = any(line["state"] not in ("measured", "superseded") for line in report["budgets"].values())
            report["disposition"] = "failed" if failed else "measured"
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        with json_out.open("x", encoding="utf-8") as out:
            out.write(json.dumps(report, indent=2, allow_nan=False) + "\n")
    return report


def main() -> int:
    ap = argparse.ArgumentParser(description="Spec §17 SLOs + paired live-vs-Redis 7.2.4 re-baseline")
    ap.add_argument("--fr", type=Path, default=DEFAULT_FR)
    ap.add_argument("--bench", type=Path, default=DEFAULT_BENCH)
    ap.add_argument("--redis", type=Path, default=DEFAULT_REDIS)
    ap.add_argument("--trials", type=int, default=5)
    ap.add_argument("--client-threads", type=int, default=4)
    ap.add_argument("--skip-matrix", action="store_true")
    ap.add_argument("--paired", action="store_true", help="independent mirrored matrix, at least five blocks per cell")
    ap.add_argument("--seed", type=int, default=724)
    ap.add_argument("--enforce", action="store_true", help="run paired budget checks with pinned inputs")
    ap.add_argument("--reference", type=Path, help="historical paired report for RSS and p99 comparisons")
    ap.add_argument("--qualification", type=Path, help="whole-system report with measured Stage 3 overlap")
    ap.add_argument("--fr-sha256")
    ap.add_argument("--redis-sha256")
    ap.add_argument("--bench-sha256")
    ap.add_argument("--json-out", type=Path, help="new report path, defaults to a unique file under artifacts/")
    args = ap.parse_args()
    paired = args.paired or args.enforce
    if paired and (args.trials < 5 or args.skip_matrix):
        ap.error("paired measurements need the full matrix and at least five blocks")
    if args.trials < 1 or args.client_threads < 1:
        ap.error("trials and client threads must be positive")
    output = args.json_out or ROOT / "artifacts" / f"rc2_slo_rebaseline_{time.time_ns()}.json"
    if output.exists():
        ap.error(f"report already exists: {output}")
    expected = reference = receipt_hashes = None
    pins = {"candidate": args.fr_sha256, "oracle": args.redis_sha256, "bench": args.bench_sha256}
    if not args.enforce and (args.reference or args.qualification or any(pins.values())):
        ap.error("reference, qualification and executable pins require --enforce")
    try:
        if args.enforce:
            if not (args.reference and args.qualification and all(pins.values())):
                raise ValueError("require --reference, --qualification and all three SHA-256 pins")
            expected = pins
            for role, binary in (("candidate", args.fr), ("oracle", args.redis), ("bench", args.bench)):
                if sha256_file(binary) != pins[role]:
                    raise ValueError(f"{role} SHA-256 mismatch")
            qualification_bytes = args.qualification.read_bytes()
            qualification = json.loads(qualification_bytes)
            check_overlap(qualification, pins["candidate"], pins["oracle"])
            reference_bytes = args.reference.read_bytes()
            reference = json.loads(reference_bytes)
            receipt_hashes = {"reference": hashlib.sha256(reference_bytes).hexdigest(),
                              "qualification": hashlib.sha256(qualification_bytes).hexdigest()}
            validate_matrix(reference)
            if any(line["state"] == "failed" for line in budgets(reference).values()):
                raise ValueError("reference failed an absolute budget")
        report = run_all(
            args.fr.resolve(), args.bench.resolve(), args.redis.resolve(), args.trials, args.client_threads,
            args.skip_matrix, output, paired, args.seed, reference, expected, receipt_hashes,
        )
    except (AssertionError, KeyError, TypeError, ValueError, RuntimeError, OSError, ArithmeticError, EOFError,
            AttributeError, pair.RespError,
            subprocess.SubprocessError) as exc:
        print(json.dumps({"disposition": "invalid", "reason": str(exc)}), file=sys.stderr)
        return 2
    print(json.dumps({"wrote": str(output), "host_quiet": report["host_was_quiet_both_phases"],
                      "disposition": report["disposition"], "reason": report.get("reason"),
                      "out_of_band_cells": report["out_of_band_cells"], "budgets": report["budgets"]}))
    return int(args.enforce and report["disposition"] != "measured")


if __name__ == "__main__":
    raise SystemExit(main())
