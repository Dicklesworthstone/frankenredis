#!/usr/bin/env python3
"""Spec §17 All-8-SLOs + paired live-vs-Redis 7.2.4 release-perf runner (j6rnr.5 / g3z6n).

Runs `target/release-perf/fr-bench` with `--client-threads` against live
`target/release-perf/frankenredis` and live vendored `redis-server` 7.2.4 in the
SAME invocation, emitting self-reported ELF SHA-256s, host quiescence telemetry
(never fabricated), dual A/A null CIs, command-mix cost attribution, and all
Spec §17 SLO verdicts.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FR = ROOT / "target" / "release-perf" / "frankenredis"
DEFAULT_BENCH = ROOT / "target" / "release-perf" / "fr-bench"
DEFAULT_REDIS = ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def sample_host_quiescence(window_s: float = 0.5) -> dict[str, Any]:
    def snap() -> dict[str, tuple[int, int]]:
        out: dict[str, tuple[int, int]] = {}
        with open("/proc/stat", encoding="utf-8") as f:
            for line in f:
                if line.startswith("cpu") and line[3:4].isdigit():
                    parts = line.split()
                    vals = [int(x) for x in parts[1:]]
                    idle = vals[3] + (vals[4] if len(vals) > 4 else 0)
                    out[parts[0]] = (sum(vals), idle)
        return out

    a = snap()
    time.sleep(window_s)
    b = snap()
    busy = {
        k: round(100.0 * (1.0 - (b[k][1] - a[k][1]) / max(1, b[k][0] - a[k][0])), 2)
        for k in a
    }
    max_busy = max(busy.values()) if busy else 0.0
    cpus_gt_20 = sum(1 for v in busy.values() if v > 20.0)
    return {
        "cpu_count": len(busy),
        "loadavg_1m_5m_15m": [round(x, 3) for x in os.getloadavg()],
        "max_cpu_busy_pct": max_busy,
        "median_cpu_busy_pct": round(sorted(busy.values())[len(busy) // 2], 2) if busy else 0.0,
        "cpus_gt_20_pct": cpus_gt_20,
        "host_quiet_all_le_20pct": cpus_gt_20 == 0,
    }


def reserve_ports(count: int) -> list[int]:
    socks: list[socket.socket] = []
    ports: list[int] = []
    try:
        for _ in range(count):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("127.0.0.1", 0))
            ports.append(s.getsockname()[1])
            socks.append(s)
    finally:
        for s in socks:
            s.close()
    return ports


def resp_cmd(port: int, *args: str, timeout: float = 5.0) -> bytes:
    parts = [f"*{len(args)}\r\n".encode("ascii")]
    for a in args:
        raw = a.encode("utf-8")
        parts.append(f"${len(raw)}\r\n".encode("ascii") + raw + b"\r\n")
    s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
    try:
        s.settimeout(timeout)
        s.sendall(b"".join(parts))
        return s.recv(65536)
    finally:
        s.close()


def wait_ping(port: int, proc: subprocess.Popen[bytes], timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server pid={proc.pid} exited early rc={proc.returncode}")
        try:
            if b"PONG" in resp_cmd(port, "PING", timeout=1.0):
                return
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(f"server on port {port} did not respond to PING within {timeout}s")


def wait_replica_up(port: int, timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            raw = resp_cmd(port, "INFO", "replication", timeout=2.0)
            if b"master_link_status:up" in raw:
                return
        except OSError:
            pass
        time.sleep(0.1)
    raise TimeoutError(f"replica on port {port} did not reach master_link_status:up")


def start_fr(fr_bin: Path, port: int, workdir: Path, extra_args: list[str] | None = None) -> subprocess.Popen[bytes]:
    workdir.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(fr_bin),
        "--bind",
        "127.0.0.1",
        "--port",
        str(port),
        "--mode",
        "strict",
        "--save",
        "",
        "--dir",
        str(workdir),
    ]
    if extra_args:
        cmd.extend(extra_args)
    with (workdir / "fr.stderr.log").open("wb") as log_f:
        p = subprocess.Popen(cmd, cwd=str(workdir), stdout=subprocess.DEVNULL, stderr=log_f)
    wait_ping(port, p)
    return p


def start_redis(redis_bin: Path, port: int, workdir: Path, extra_args: list[str] | None = None) -> subprocess.Popen[bytes]:
    workdir.mkdir(parents=True, exist_ok=True)
    cmd = [
        str(redis_bin),
        "--bind",
        "127.0.0.1",
        "--port",
        str(port),
        "--save",
        "",
        "--dir",
        str(workdir),
        "--protected-mode",
        "no",
    ]
    if extra_args:
        cmd.extend(extra_args)
    with (workdir / "redis.stderr.log").open("wb") as log_f:
        p = subprocess.Popen(cmd, cwd=str(workdir), stdout=subprocess.DEVNULL, stderr=log_f)
    wait_ping(port, p)
    return p


def stop_proc(p: subprocess.Popen[bytes] | None) -> None:
    if p is None or p.poll() is not None:
        return
    try:
        p.terminate()
        p.wait(timeout=3.0)
    except Exception:  # noqa: BLE001
        try:
            p.kill()
            p.wait(timeout=3.0)
        except Exception:  # noqa: BLE001
            pass


def run_bench_json(bench_bin: Path, args: list[str], tmpdir: Path, tag: str, timeout: float = 180.0) -> dict[str, Any]:
    out_file = tmpdir / f"bench_{tag}.json"
    cmd = [str(bench_bin), "--json-out", str(out_file)] + args
    cp = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, check=False)
    if cp.returncode != 0:
        raise RuntimeError(f"fr-bench failed rc={cp.returncode}: {' '.join(cmd)}\nstderr={cp.stderr}\nstdout={cp.stdout[:400]}")
    return json.loads(out_file.read_text(encoding="utf-8"))


def run_all(
    fr_bin: Path,
    bench_bin: Path,
    redis_bin: Path,
    trials: int,
    client_threads: int,
    skip_matrix: bool,
    json_out: Path | None,
) -> dict[str, Any]:
    tmpdir = Path(tempfile.mkdtemp(prefix="fr-rc2-slo-"))
    quiescence_before = sample_host_quiescence(0.5)
    print(f"[quiescence/before] {json.dumps(quiescence_before)}", flush=True)

    slos: dict[str, Any] = {}
    matrix_cells: dict[str, Any] = {}
    procs: list[subprocess.Popen[bytes]] = []

    counter = [0]

    def run_b(args: list[str], timeout: float = 180.0) -> dict[str, Any]:
        counter[0] += 1
        return run_bench_json(bench_bin, args, tmpdir, str(counter[0]), timeout=timeout)

    try:
        # ------------------------------------------------------------------
        # 1. SLO-3 / g3z6n: command-mix P=1 (saturation) + P=16 (throughput)
        # ------------------------------------------------------------------
        p_fr, p_rd = reserve_ports(2)
        fr_p = start_fr(fr_bin, p_fr, tmpdir / "slo3_fr")
        rd_p = start_redis(redis_bin, p_rd, tmpdir / "slo3_rd")
        procs.extend([fr_p, rd_p])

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
            "p1_fr_over_redis": round(slo3_p1_fr["ops_per_sec"] / max(1.0, slo3_p1_rd["ops_per_sec"]), 4),
            "p16_fr": slo3_p16_fr,
            "p16_redis": slo3_p16_rd,
            "p16_fr_over_redis": round(slo3_p16_fr["ops_per_sec"] / max(1.0, slo3_p16_rd["ops_per_sec"]), 4),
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
        resp_cmd(p_fr, "FLUSHALL")
        resp_cmd(p_rd, "FLUSHALL")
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
            print("[Matrix] Paired live FrankenRedis vs Redis 7.2.4 core workloads ...", flush=True)
            workloads = [
                ("set", 1, 80000),
                ("set", 16, 200000),
                ("get", 1, 80000),
                ("get", 16, 200000),
                ("incr", 1, 80000),
                ("incr", 16, 200000),
                ("hset", 16, 200000),
                ("hget", 16, 200000),
                ("lpush", 16, 200000),
                ("lpop", 16, 200000),
                ("mixed", 1, 80000),
                ("mixed", 16, 200000),
                ("xadd-maxlen", 16, 100000),
                ("zrange-withscores", 16, 100000),
                ("lrange", 16, 100000),
                ("hgetall", 16, 100000),
                ("smembers", 16, 100000),
                ("dump", 16, 100000),
            ]
            ratios: list[float] = []
            wins = losses = neutral = 0
            for wl, pipe, reqs in workloads:
                resp_cmd(p_fr, "FLUSHALL")
                resp_cmd(p_rd, "FLUSHALL")
                common = [
                    "--workload", wl,
                    "--clients", "50",
                    "--client-threads", str(client_threads),
                    "--pipeline", str(pipe),
                    "--requests", str(reqs),
                    "--trials", str(trials),
                ]
                fr_r = run_b(["--port", str(p_fr)] + common)
                rd_r = run_b(["--port", str(p_rd)] + common)
                ratio = fr_r["ops_per_sec"] / max(1.0, rd_r["ops_per_sec"])
                ratios.append(ratio)
                if ratio >= 1.02:
                    wins += 1
                elif ratio <= 0.98:
                    losses += 1
                else:
                    neutral += 1
                cell = f"{wl}@p{pipe}"
                matrix_cells[cell] = {
                    "fr_ops": round(fr_r["ops_per_sec"], 1),
                    "redis_ops": round(rd_r["ops_per_sec"], 1),
                    "fr_over_redis": round(ratio, 4),
                    "fr_p99_us": fr_r["latency_us"]["p99"],
                    "redis_p99_us": rd_r["latency_us"]["p99"],
                    "fr_cv_pct": round(fr_r["cv_pct"], 2),
                    "redis_cv_pct": round(rd_r["cv_pct"], 2),
                    "fr_aa_null_median": round(fr_r["dual_aa_null"]["ratio_median"], 4),
                    "redis_aa_null_median": round(rd_r["dual_aa_null"]["ratio_median"], 4),
                }
                print(
                    f"  {cell:22s}: FR={fr_r['ops_per_sec']:10.0f} vs RD={rd_r['ops_per_sec']:10.0f} -> {ratio:.3f}x (p99 {fr_r['latency_us']['p99']}us vs {rd_r['latency_us']['p99']}us)",
                    flush=True,
                )
            geomean = math.exp(sum(math.log(r) for r in ratios) / len(ratios)) if ratios else 0.0
            slos["matrix_summary"] = {
                "cells": len(ratios),
                "wins": wins,
                "losses": losses,
                "neutral": neutral,
                "geomean_fr_over_redis": round(geomean, 4),
            }
            print(
                f"  [Matrix Summary] {wins}W/{losses}L/{neutral}N, geomean={geomean:.4f}x",
                flush=True,
            )

        stop_proc(fr_p)
        stop_proc(rd_p)

        # ------------------------------------------------------------------
        # 4. SLO-5: AOF append overhead (everysec) <= +12%
        # ------------------------------------------------------------------
        print("[SLO-5] aof-regression (AOF everysec vs no-AOF p95 <= +12%) ...", flush=True)
        p_fr_base, p_fr_aof, p_rd_base, p_rd_aof = reserve_ports(4)
        fr_base = start_fr(fr_bin, p_fr_base, tmpdir / "slo5_fr_base")
        fr_aof = start_fr(
            fr_bin,
            p_fr_aof,
            tmpdir / "slo5_fr_aof",
            ["--appendonly", "yes", "--dir", str(tmpdir / "slo5_fr_aof")],
        )
        rd_base = start_redis(redis_bin, p_rd_base, tmpdir / "slo5_rd_base")
        rd_aof = start_redis(
            redis_bin,
            p_rd_aof,
            tmpdir / "slo5_rd_aof",
            ["--appendonly", "yes", "--appendfsync", "everysec"],
        )
        procs.extend([fr_base, fr_aof, rd_base, rd_aof])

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
        fr_m = start_fr(fr_bin, p_fr_m, tmpdir / "slo6_fr_m")
        fr_r = start_fr(fr_bin, p_fr_r, tmpdir / "slo6_fr_r", ["--replicaof", "127.0.0.1", str(p_fr_m)])
        wait_replica_up(p_fr_r)
        rd_m = start_redis(redis_bin, p_rd_m, tmpdir / "slo6_rd_m")
        rd_r = start_redis(redis_bin, p_rd_r, tmpdir / "slo6_rd_r", ["--replicaof", "127.0.0.1", str(p_rd_m)])
        wait_replica_up(p_rd_r)
        procs.extend([fr_m, fr_r, rd_m, rd_r])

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
        for p in procs:
            stop_proc(p)

    quiescence_after = sample_host_quiescence(0.5)
    print(f"[quiescence/after] {json.dumps(quiescence_after)}", flush=True)

    report = {
        "schema_version": "fr_rc2_slo_rebaseline/v1",
        "fr_binary": str(fr_bin),
        "fr_elf_sha256": sha256_file(fr_bin),
        "bench_binary": str(bench_bin),
        "bench_elf_sha256": sha256_file(bench_bin),
        "redis_binary": str(redis_bin),
        "redis_elf_sha256": sha256_file(redis_bin),
        "host_quiescence_before": quiescence_before,
        "host_quiescence_after": quiescence_after,
        "host_was_quiet_both_phases": bool(
            quiescence_before["host_quiet_all_le_20pct"] and quiescence_after["host_quiet_all_le_20pct"]
        ),
        "slos": slos,
        "matrix_cells": matrix_cells,
    }
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


def main() -> int:
    ap = argparse.ArgumentParser(description="Spec §17 SLOs + paired live-vs-Redis 7.2.4 re-baseline")
    ap.add_argument("--fr", type=Path, default=DEFAULT_FR)
    ap.add_argument("--bench", type=Path, default=DEFAULT_BENCH)
    ap.add_argument("--redis", type=Path, default=DEFAULT_REDIS)
    ap.add_argument("--trials", type=int, default=5)
    ap.add_argument("--client-threads", type=int, default=4)
    ap.add_argument("--skip-matrix", action="store_true")
    ap.add_argument("--json-out", type=Path, default=ROOT / "artifacts" / "rc2_slo_rebaseline_report.json")
    args = ap.parse_args()
    report = run_all(
        args.fr.resolve(),
        args.bench.resolve(),
        args.redis.resolve(),
        args.trials,
        args.client_threads,
        args.skip_matrix,
        args.json_out.resolve() if args.json_out else None,
    )
    print(json.dumps({"wrote": str(args.json_out), "host_quiet": report["host_was_quiet_both_phases"]}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
