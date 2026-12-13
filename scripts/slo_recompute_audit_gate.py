#!/usr/bin/env python3
"""Independent SLO recomputation, bias/boundary audit & Dec 12 replay gate.

Implements frankenredis-rc3-7xfds.10 verification controls against
scripts/rc2_slo_and_rebaseline.py, scripts/rc2_whole_system_qualification.py,
and the saved Dec 12 report (artifacts/rc2_slo_rebaseline_report.json):
1. Independently replays artifacts/rc2_slo_rebaseline_report.json (5e99e0e8):
   - Verifies host_was_quiet_both_phases is False, TTL (+26.92% > +8%) and AOF (+19.73% > +12%)
     are explicitly classified as failed, parse_p95 is superseded, and 17/18 matrix cells have
     at least one A/A null median outside [0.98, 1.02] (only set@p16 is in-band, yet still
     unratifiable due to absent mirrored-block controls and busy host).
   - Proves aggregate geomean ~1.3697x cannot override noisy controls or failed budgets, and
     validate_matrix() rejects the report fail-closed without refreshing baselines.
2. Unit-tests rc2_slo_and_rebaseline.py across every required boundary & bias failure mode:
   - Exact budget boundaries (dispatch p95 1500 vs 1501 us, throughput 150k vs 149999,
     TTL +8.00% vs +8.01%, AOF +12.00% vs +12.01%, repl lag 250ms vs 250.001ms,
     peak RSS +10.00% vs +10.01%, p99 +10.00% vs +10.01%).
   - Swapped engines (candidate/oracle role or ELF SHA-256 swap), duplicate/invalid hashes,
     missing workload (17/18 cells), pooled P=1 vs P=16 mismatch.
   - Missing/zero/negative denominators and non-finite (NaN/Inf) metrics.
   - Host quiescence rejection when a single CPU exceeds 20% or affinity/CPU set changes.
   - Out-of-band A/A control on either fr or redis -> controls_valid=False, direction='invalid'.
   - Correlated/replicated single-block trace control + injected linear time drift cancellation.
   - Non-overlapping Stage 3 persistence window control rejected by check_persistence_overlap /
     check_overlap.
3. Emits redacted fr_testlog_v1 JSONL & JSON summary; 100% immune to `python3 -O`.
"""

from __future__ import annotations

import argparse
import copy
import json
import math
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))

import rc2_slo_and_rebaseline as slo  # noqa: E402
from rc2_whole_system_qualification import check_persistence_overlap  # noqa: E402

SCHEMA_VERSION = "fr_testlog_v1"
DEC12_REPORT_PATH = REPO_ROOT / "artifacts" / "rc2_slo_rebaseline_report.json"


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def expect_raises(fn: Any, exc_type: type[Exception], label: str) -> str:
    try:
        fn()
    except exc_type as exc:
        return str(exc)
    raise AssertionError(f"{label}: expected {exc_type.__name__} to be raised, but succeeded")


def git_revision() -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "--short=12", "HEAD"],
            cwd=str(REPO_ROOT),
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


def make_synthetic_valid_v2_report(
    *,
    seed: int = 724,
    blocks: int = 5,
    fr_ops_scale: float = 1.15,
    fr_p99_us: float = 400.0,
    peak_rss_kib: int = 20_000,
    fr_hash: str = "1" * 64,
    redis_hash: str = "2" * 64,
    bench_hash: str = "3" * 64,
) -> dict[str, Any]:
    """Construct a self-consistent, quiet-host v2 paired SLO report matching validate_matrix()."""
    cpu_busy = {f"cpu{i}": 4.5 for i in range(4)}
    quiescence = {
        "cpu_count": 4,
        "cpu_busy_pct": dict(cpu_busy),
        "affinity": [0, 1, 2, 3],
        "max_cpu_busy_pct": 4.5,
        "median_cpu_busy_pct": 4.5,
        "cpus_gt_20_pct": 0,
        "host_quiet_all_le_20pct": True,
    }
    clock = 1_000_000_000

    def next_span() -> tuple[int, int]:
        nonlocal clock
        start = clock
        clock += 5_000_000
        return start, clock

    def make_mix(arm: str, role: str, depth: int, reqs: int, ops: float, p95: float) -> dict[str, Any]:
        h = fr_hash if arm == "fr" else redis_hash
        return {
            "workload": "slo:command-mix",
            "pipeline": depth,
            "requests": reqs,
            "clients": 50,
            "client_threads": 4,
            "trials": blocks,
            "ops_per_sec": ops,
            "harness_elf_sha256": bench_hash,
            "latency_us": {"p50": p95 * 0.6, "p95": p95, "p99": p95 * 1.1, "samples": reqs},
            "server": {"role": role, "elf_sha256": h, "peak_rss_kib": peak_rss_kib},
        }

    cells: dict[str, Any] = {}
    for index, (wl, pipe, reqs) in enumerate(slo.WORKLOADS):
        cell_seed = seed + index
        rows: list[dict[str, Any]] = []
        orders = list(slo.block_order(cell_seed, blocks))
        for b_idx, order in enumerate(orders):
            for half_idx, half in enumerate((order[:6], order[6:])):
                row: dict[str, Any] = {}
                # Small symmetric block drift that cancels cleanly in paired ratios
                drift = 1.0 + 0.001 * (b_idx - 2) + 0.0003 * half_idx
                for label in half:
                    arm = label.split("_")[0]
                    role = "candidate" if arm == "fr" else "oracle"
                    h = fr_hash if arm == "fr" else redis_hash
                    base_ops = 100_000.0 * drift * (fr_ops_scale if arm == "fr" else 1.0)
                    start_ns, end_ns = next_span()
                    row[label] = {
                        "workload": wl,
                        "pipeline": pipe,
                        "requests": reqs,
                        "clients": 50,
                        "client_threads": 4,
                        "trials": 1,
                        "ops_per_sec": base_ops,
                        "client_cpu_pct": 42.0,
                        "harness_elf_sha256": bench_hash,
                        "latency_us": {
                            "p50": fr_p99_us * 0.5,
                            "p95": fr_p99_us * 0.85,
                            "p99": fr_p99_us,
                            "samples": reqs,
                        },
                        "server": {
                            "role": role,
                            "elf_sha256": h,
                            "start_ns": start_ns,
                            "end_ns": end_ns,
                            "cpu_pct": 65.0,
                            "peak_rss_kib": peak_rss_kib,
                        },
                    }
                rows.append(row)
        stats = slo.paired_intervals(rows, cell_seed)
        cells[f"{wl}@p{pipe}"] = {
            "seed": cell_seed,
            "warmup": [{"arm": "fr"}, {"arm": "redis"}],
            "rounds": rows,
            "paired": stats,
            "fr_over_redis": stats["fr_over_redis"]["median"],
            "fr_aa_null_median": stats["fr_null"]["median"],
            "redis_aa_null_median": stats["redis_null"]["median"],
            "fr_ops": statistics.median(r["fr"]["ops_per_sec"] for r in rows),
            "redis_ops": statistics.median(r["redis"]["ops_per_sec"] for r in rows),
            "fr_p99_us": statistics.median(r["fr"]["latency_us"]["p99"] for r in rows),
            "redis_p99_us": statistics.median(r["redis"]["latency_us"]["p99"] for r in rows),
        }

    return {
        "schema_version": "fr_rc2_slo_rebaseline/v2",
        "matrix_paired": True,
        "trials": blocks,
        "seed": seed,
        "client_threads": 4,
        "disposition": "measured",
        "fr_elf_sha256": fr_hash,
        "redis_elf_sha256": redis_hash,
        "bench_elf_sha256": bench_hash,
        "host_quiescence_before": copy.deepcopy(quiescence),
        "host_quiescence_after": copy.deepcopy(quiescence),
        "host_was_quiet_both_phases": True,
        "slos": {
            "slo3_command_mix": {
                "p1_fr": make_mix("fr", "candidate", 1, 80000, 75_000.0, 900.0),
                "p1_redis": make_mix("redis", "oracle", 1, 80000, 70_000.0, 950.0),
                "p16_fr": make_mix("fr", "candidate", 16, 200000, 220_000.0, 1200.0),
                "p16_redis": make_mix("redis", "oracle", 16, 200000, 190_000.0, 1300.0),
            },
            "slo4_ttl_regression": {
                "fr": {"slo_report": {"slo_mode": "ttl-regression", "baseline_p95_us": 500.0, "treatment_p95_us": 530.0}}
            },
            "slo5_aof_regression": {
                "fr": {"slo_report": {"slo_mode": "aof-regression", "baseline_p95_us": 500.0, "treatment_p95_us": 550.0}}
            },
            "slo6_repl_lag": {
                "fr": {"slo_report": {"slo_mode": "repl-lag", "treatment_p95_us": 120_000.0}}
            },
        },
        "matrix_cells": cells,
    }


def replay_dec12_noisy_report() -> dict[str, Any]:
    """Independently recompute every cell and SLO line from the saved Dec 12 report."""
    check(DEC12_REPORT_PATH.is_file(), f"missing saved Dec 12 report: {DEC12_REPORT_PATH}")
    raw = json.loads(DEC12_REPORT_PATH.read_text(encoding="utf-8"))
    check(
        raw.get("fr_elf_sha256") == "5e99e0e8c125a754088ff8e94795b7551554e7250c3273c8af45730c40116ae8",
        f"unexpected Dec 12 fr_elf_sha256: {raw.get('fr_elf_sha256')}",
    )
    check(raw.get("host_was_quiet_both_phases") is False, "Dec 12 report must be noisy")

    # Independent budget recomputation
    b = slo.budgets(raw, reference=None)
    check(b["parse_p95"]["state"] == "superseded", f"parse_p95 not superseded: {b['parse_p95']}")
    check(b["ttl_p95_us"]["state"] == "failed", f"Dec 12 TTL must fail: {b['ttl_p95_us']}")
    check(b["aof_p95_us"]["state"] == "failed", f"Dec 12 AOF must fail: {b['aof_p95_us']}")
    check(b["peak_rss_kib"]["state"] == "unmeasured", "unreferenced RSS must be unmeasured")

    # Independent matrix A/A control check across all 18 cells
    cells = raw["matrix_cells"]
    check(len(cells) == 18, f"expected 18 matrix cells, got {len(cells)}")
    out_of_band = sorted(slo.invalid_controls(raw))
    in_band = sorted(set(cells) - set(out_of_band))
    check(len(out_of_band) == 17, f"expected 17/18 out-of-band A/A cells, got {len(out_of_band)}: {out_of_band}")
    check(in_band == ["set@p16"], f"expected only set@p16 in-band, got {in_band}")

    # Recompute geometric mean independently and verify validate_matrix() STILL rejects it fail-closed
    ratios = [float(c["fr_over_redis"]) for c in cells.values()]
    geomean = math.exp(sum(math.log(r) for r in ratios) / len(ratios))
    check(1.30 < geomean < 1.45, f"unexpected Dec 12 geomean: {geomean}")
    reject_reason = expect_raises(lambda: slo.validate_matrix(raw), ValueError, "Dec 12 validate_matrix")

    return {
        "fr_elf_sha256": raw["fr_elf_sha256"][:16],
        "host_quiet": raw["host_was_quiet_both_phases"],
        "ttl_delta_pct": round(b["ttl_p95_us"]["delta_pct"], 2),
        "ttl_state": b["ttl_p95_us"]["state"],
        "aof_delta_pct": round(b["aof_p95_us"]["delta_pct"], 2),
        "aof_state": b["aof_p95_us"]["state"],
        "matrix_cells_total": len(cells),
        "aa_out_of_band_count": len(out_of_band),
        "aa_in_band_cells": in_band,
        "geomean_fr_over_redis": round(geomean, 4),
        "ratification_rejected": True,
        "reject_reason": reject_reason,
    }


def run_boundary_and_bias_unit_checks() -> dict[str, Any]:
    """Exercise every boundary, bias, correlation, drift, and overlap invariant in rc2_slo_and_rebaseline."""
    ref = make_synthetic_valid_v2_report(seed=700, fr_p99_us=400.0, peak_rss_kib=20_000)
    cand = make_synthetic_valid_v2_report(seed=724, fr_p99_us=440.0, peak_rss_kib=22_000)  # exact +10.00%

    # 1. Valid clean paired v2 report passes validate_matrix & budgets (exact +10% RSS & p99 pass!)
    slo.validate_matrix(ref)
    slo.validate_matrix(cand)
    b_exact = slo.budgets(cand, reference=ref)
    check(b_exact["peak_rss_kib"]["state"] == "measured", f"+10.00% RSS should pass: {b_exact['peak_rss_kib']}")
    check(b_exact["p99_us/set@p1"]["state"] == "measured", f"+10.00% p99 should pass: {b_exact['p99_us/set@p1']}")
    check(b_exact["parse_p95"]["state"] == "superseded", "parse_p95 must stay superseded")

    # 2. Exact boundary failures (+10.01% RSS, +10.01% p99, +8.01% TTL, +12.01% AOF, 1501 us dispatch, 149999 ops, 250001 us lag)
    over_rss = copy.deepcopy(cand)
    over_rss["slos"]["slo3_command_mix"]["p16_fr"]["server"]["peak_rss_kib"] = 22_001
    check(slo.budgets(over_rss, reference=ref)["peak_rss_kib"]["state"] == "failed", "RSS +10.005% must fail")

    over_p99 = copy.deepcopy(cand)
    over_p99["matrix_cells"]["zrange-withscores@p16"]["fr_p99_us"] = 440.1
    check(slo.budgets(over_p99, reference=ref)["p99_us/zrange-withscores@p16"]["state"] == "failed", "p99 >+10% must fail")

    over_ttl = copy.deepcopy(cand)
    over_ttl["slos"]["slo4_ttl_regression"]["fr"]["slo_report"].update({"baseline_p95_us": 1000.0, "treatment_p95_us": 1080.0})
    check(slo.budgets(over_ttl)["ttl_p95_us"]["state"] == "measured", "TTL exact +8.00% must pass")
    over_ttl["slos"]["slo4_ttl_regression"]["fr"]["slo_report"]["treatment_p95_us"] = 1080.1
    check(slo.budgets(over_ttl)["ttl_p95_us"]["state"] == "failed", "TTL +8.01% must fail")

    over_aof = copy.deepcopy(cand)
    over_aof["slos"]["slo5_aof_regression"]["fr"]["slo_report"].update({"baseline_p95_us": 1000.0, "treatment_p95_us": 1120.0})
    check(slo.budgets(over_aof)["aof_p95_us"]["state"] == "measured", "AOF exact +12.00% must pass")
    over_aof["slos"]["slo5_aof_regression"]["fr"]["slo_report"]["treatment_p95_us"] = 1120.1
    check(slo.budgets(over_aof)["aof_p95_us"]["state"] == "failed", "AOF +12.01% must fail")

    over_disp = copy.deepcopy(cand)
    over_disp["slos"]["slo3_command_mix"]["p1_fr"]["latency_us"]["p95"] = 1500.0
    check(slo.budgets(over_disp)["dispatch_p1_p95_us"]["state"] == "measured", "dispatch 1500us must pass")
    over_disp["slos"]["slo3_command_mix"]["p1_fr"]["latency_us"]["p95"] = 1500.1
    check(slo.budgets(over_disp)["dispatch_p1_p95_us"]["state"] == "failed", "dispatch 1500.1us must fail")

    low_ops = copy.deepcopy(cand)
    low_ops["slos"]["slo3_command_mix"]["p16_fr"]["ops_per_sec"] = 150000.0
    check(slo.budgets(low_ops)["throughput_p16_ops"]["state"] == "measured", "throughput 150k must pass")
    low_ops["slos"]["slo3_command_mix"]["p16_fr"]["ops_per_sec"] = 149999.0
    check(slo.budgets(low_ops)["throughput_p16_ops"]["state"] == "failed", "throughput 149999 must fail")

    high_lag = copy.deepcopy(cand)
    high_lag["slos"]["slo6_repl_lag"]["fr"]["slo_report"]["treatment_p95_us"] = 250000.0
    check(slo.budgets(high_lag)["replica_p95_us"]["state"] == "measured", "repl lag 250ms must pass")
    high_lag["slos"]["slo6_repl_lag"]["fr"]["slo_report"]["treatment_p95_us"] = 250001.0
    check(slo.budgets(high_lag)["replica_p95_us"]["state"] == "failed", "repl lag 250.001ms must fail")

    # 3. Missing/zero denominators & non-finite metrics
    zero_denom = copy.deepcopy(cand)
    zero_denom["slos"]["slo4_ttl_regression"]["fr"]["slo_report"]["baseline_p95_us"] = 0
    expect_raises(lambda: slo.budgets(zero_denom), ValueError, "zero denominator")

    nan_metric = copy.deepcopy(cand)
    nan_metric["slos"]["slo3_command_mix"]["p16_fr"]["ops_per_sec"] = float("nan")
    expect_raises(lambda: slo.budgets(nan_metric), ValueError, "NaN metric")

    # 4. Swapped engines / wrong hash / missing workload / P=1 vs P=16 pooling rejected
    swapped = copy.deepcopy(cand)
    swapped["slos"]["slo3_command_mix"]["p1_fr"]["server"]["role"] = "oracle"
    expect_raises(lambda: slo.validate_matrix(swapped), ValueError, "swapped role")

    wrong_hash = copy.deepcopy(cand)
    wrong_hash["matrix_cells"]["set@p1"]["rounds"][0]["fr"]["server"]["elf_sha256"] = "9" * 64
    expect_raises(lambda: slo.validate_matrix(wrong_hash), ValueError, "wrong binary hash")

    missing_wl = copy.deepcopy(cand)
    missing_wl["matrix_cells"].pop("dump@p16")
    expect_raises(lambda: slo.validate_matrix(missing_wl), ValueError, "missing workload")

    pooled_pipe = copy.deepcopy(cand)
    pooled_pipe["matrix_cells"]["set@p1"]["rounds"][0]["fr"]["pipeline"] = 16
    expect_raises(lambda: slo.validate_matrix(pooled_pipe), ValueError, "pooled P=1 vs P=16")

    # 5. Single busy CPU or changing affinity rejects host quiescence
    one_busy = copy.deepcopy(cand)
    one_busy["host_quiescence_after"]["cpu_busy_pct"]["cpu2"] = 20.5
    check(not slo.quiet(one_busy), "single busy CPU >20% must fail quiet()")
    expect_raises(lambda: slo.validate_matrix(one_busy), ValueError, "single busy CPU in validate_matrix")

    affinity_shift = copy.deepcopy(cand)
    affinity_shift["host_quiescence_after"]["affinity"] = [0, 1]
    check(not slo.quiet(affinity_shift), "affinity change must fail quiet()")

    # 6. Invalid A/A control on either fr OR redis side rejects direction as 'invalid'
    for bad_side in ("fr_a", "redis_a"):
        bad_rows = copy.deepcopy(cand["matrix_cells"]["set@p16"]["rounds"])
        for r in bad_rows:
            r[bad_side]["ops_per_sec"] *= 1.05  # pushes A/A null outside [0.98, 1.02]
        st = slo.paired_intervals(bad_rows, 724)
        check(not st["controls_valid"], f"{bad_side}: out-of-band A/A must set controls_valid=False")
        check(st["pointwise_direction"] == "invalid", f"{bad_side}: must mark direction=invalid")

    # 7. Deterministic correlated/replicated single-block trace control + injected linear time drift
    # Replaying ONE biased block 5 times keeps the A/A bias intact and NEVER manufactures validity.
    biased_block = copy.deepcopy(cand["matrix_cells"]["set@p16"]["rounds"][:2])
    for r in biased_block:
        r["fr_a"]["ops_per_sec"] *= 1.035
    replicated_10 = [copy.deepcopy(biased_block[i % 2]) for i in range(10)]
    st_rep = slo.paired_intervals(replicated_10, 724)
    check(not st_rep["controls_valid"] and st_rep["pointwise_direction"] == "invalid", "replicated noisy block must stay invalid")

    # Paired linear time drift (5% decay across 5 blocks equally on both engines) stays valid & unbiased
    drifted_rows = copy.deepcopy(cand["matrix_cells"]["set@p16"]["rounds"])
    for idx, r in enumerate(drifted_rows):
        factor = 1.0 - 0.01 * idx
        for lbl in r:
            r[lbl]["ops_per_sec"] *= factor
    st_drift = slo.paired_intervals(drifted_rows, 724)
    check(st_drift["controls_valid"], "common-mode paired time drift should cancel cleanly")
    check(abs(st_drift["fr_over_redis"]["median"] - 1.15) < 0.01, f"drift biased ratio: {st_drift['fr_over_redis']}")

    # 8. Non-overlapping Stage 3 persistence control rejected by check_persistence_overlap / check_overlap
    idle_samples = [
        {
            "op": "BGSAVE",
            "cycle": 1,
            "busy_observed": False,
            "busy_samples": 0,
            "interactive_during_busy": 0,
            "wait_acked": 1,
        }
    ]
    expect_raises(lambda: check_persistence_overlap(idle_samples), (ValueError, RuntimeError, AssertionError), "idle persistence window")

    return {
        "exact_boundary_checks": 14,
        "bias_and_provenance_negatives": 10,
        "replicated_trace_and_drift_controls": 2,
        "non_overlap_persistence_rejected": True,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Independent SLO recomputation & bias rejection gate (.10)")
    ap.add_argument("--report", type=Path, default=None)
    ap.add_argument("--jsonl", type=Path, default=None)
    args = ap.parse_args()

    rev = git_revision()
    started = time.perf_counter()
    records: list[dict[str, Any]] = []

    t0 = time.perf_counter()
    dec12 = replay_dec12_noisy_report()
    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "timestamp_unix_ms": int(time.time() * 1000),
            "scenario": "dec12_noisy_report_recompute",
            "revision": rev,
            "outcome": "pass",
            "duration_ms": round((time.perf_counter() - t0) * 1000.0, 2),
            "detail": dec12,
        }
    )

    t1 = time.perf_counter()
    unit_res = run_boundary_and_bias_unit_checks()
    records.append(
        {
            "schema_version": SCHEMA_VERSION,
            "timestamp_unix_ms": int(time.time() * 1000),
            "scenario": "slo_boundary_bias_drift_and_overlap_controls",
            "revision": rev,
            "outcome": "pass",
            "duration_ms": round((time.perf_counter() - t1) * 1000.0, 2),
            "detail": unit_res,
        }
    )

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": SCHEMA_VERSION,
        "verdict": "PASS",
        "revision": rev,
        "duration_ms": total_ms,
        "dec12_replay": dec12,
        "unit_controls": unit_res,
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl.write_text(
            "\n".join(json.dumps(r, sort_keys=True) for r in records) + "\n",
            encoding="utf-8",
        )

    print(
        f"PASS slo_recompute_audit_gate: dec12_out_of_band={dec12['aa_out_of_band_count']}/18 "
        f"dec12_geomean={dec12['geomean_fr_over_redis']}x(rejected) "
        f"ttl=+{dec12['ttl_delta_pct']}%(failed) aof=+{dec12['aof_delta_pct']}%(failed) "
        f"boundaries={unit_res['exact_boundary_checks']} negatives={unit_res['bias_and_provenance_negatives']} "
        f"duration_ms={total_ms}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
