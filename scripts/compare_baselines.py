#!/usr/bin/env python3
from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
from typing import Any


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Compare two FrankenRedis benchmark baseline JSON files."
    )
    parser.add_argument("baseline_a", type=Path, help="Reference baseline JSON path")
    parser.add_argument("baseline_b", type=Path, help="Candidate baseline JSON path")
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON instead of the text report",
    )
    return parser.parse_args()


def load_json(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as handle:
        try:
            report = json.load(handle)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid JSON in {path} at {exc.lineno}:{exc.colno}") from exc
    if not isinstance(report, dict):
        raise ValueError(f"expected a report object in {path}")
    return report


def normalize(report: dict[str, Any], source: Path) -> dict[str, Any]:
    schema = report.get("schema_version")
    # The capture scripts embed the original report. Historical normalized
    # files may omit the raw payload or some of these optional parameters.
    raw = report.get("raw_report", {})
    if not isinstance(raw, dict):
        raise ValueError(f"invalid raw_report in {source}")
    parameters = {
        name: report.get(name, raw.get(name))
        for name in ("keyspace", "datasize", "read_percent", "db", "client_threads",
                     "trials", "harness_elf_sha256")
        if name in report or name in raw
    }
    if schema == "frankenredis_baseline/v1":
        return {
            **parameters,
            "source": str(source),
            "server": report["server"],
            "server_version": report["server_version"],
            "workload": report["workload"],
            "clients": report["clients"],
            "pipeline": report["pipeline"],
            "total_requests": report["total_requests"],
            "ops_sec": float(report["ops_sec"]),
            "p50_us": float(report["p50_us"]),
            "p95_us": float(report["p95_us"]),
            "p99_us": float(report["p99_us"]),
            "p999_us": float(report["p999_us"]),
            "total_time_sec": float(report["total_time_sec"]),
        }

    if schema in ("fr_bench_report/v1", "fr_bench_report/v2"):
        latency = report["latency_us"]
        if not isinstance(latency, dict):
            raise ValueError(f"invalid latency_us in {source}")
        return {
            **parameters,
            "source": str(source),
            "server": "unknown",
            "server_version": "unknown",
            "workload": report["workload"],
            "clients": report["clients"],
            "pipeline": report["pipeline"],
            "total_requests": report["requests"],
            "ops_sec": float(report["ops_per_sec"]),
            "p50_us": float(latency["p50"]),
            "p95_us": float(latency["p95"]),
            "p99_us": float(latency["p99"]),
            "p999_us": float(latency["p999"]),
            "total_time_sec": float(report["total_time_ms"]) / 1000.0,
        }

    raise ValueError(f"unsupported benchmark schema in {source}: {schema!r}")


def percent_delta(reference: float, candidate: float) -> float:
    if reference == 0:
        if candidate != 0:
            raise ValueError("percentage change is undefined for a zero reference")
        return 0.0
    return ((candidate - reference) / reference) * 100.0


def compare(reference: dict[str, Any], candidate: dict[str, Any]) -> dict[str, Any]:
    # Reject a different load even when the workload name is identical.
    # v1 lacks client_threads and trials, so compare those when available.
    fields = ["workload", "pipeline", "clients", "total_requests", "keyspace",
              "datasize", "db", "client_threads", "trials"]
    if reference["workload"] == "mixed":
        fields.append("read_percent")
    mismatches = [
        key for key in fields
        if key in reference and key in candidate and reference[key] != candidate[key]
    ]
    if mismatches:
        raise ValueError(f"workload mismatch: different {', '.join(mismatches)}")
    for report in (reference, candidate):
        for field in ("clients", "pipeline", "total_requests"):
            if type(report[field]) is not int or report[field] <= 0:
                raise ValueError(f"invalid {field} in {report['source']}")
    metrics = {}
    for key in ("ops_sec", "p50_us", "p95_us", "p99_us", "p999_us", "total_time_sec"):
        ref_value = float(reference[key])
        cand_value = float(candidate[key])
        if (not all(math.isfinite(value) and value >= 0 for value in (ref_value, cand_value))
                or (key == "ops_sec" and min(ref_value, cand_value) == 0)):
            raise ValueError(f"invalid benchmark metric: {key}")
        metrics[key] = {
            "reference": ref_value,
            "candidate": cand_value,
            "delta": cand_value - ref_value,
            "delta_pct": percent_delta(ref_value, cand_value),
        }
        if not math.isfinite(metrics[key]["delta_pct"]):
            raise ValueError(f"invalid percentage change: {key}")

    return {
        "reference": reference,
        "candidate": candidate,
        "metrics": metrics,
    }


def render_text(result: dict[str, Any]) -> str:
    reference = result["reference"]
    candidate = result["candidate"]
    metrics = result["metrics"]

    lines = [
        "baseline comparison",
        f"reference: {reference['source']}",
        f"candidate: {candidate['source']}",
        (
            f"workload: {reference['workload']}  "
            f"clients={reference['clients']}  "
            f"pipeline={reference['pipeline']}  "
            f"requests={reference['total_requests']}"
        ),
        "",
    ]

    for key, label in (
        ("ops_sec", "throughput ops/sec"),
        ("p50_us", "p50 latency us"),
        ("p95_us", "p95 latency us"),
        ("p99_us", "p99 latency us"),
        ("p999_us", "p999 latency us"),
        ("total_time_sec", "total time sec"),
    ):
        metric = metrics[key]
        lines.append(
            (
                f"{label}: ref={metric['reference']:.3f}  "
                f"cand={metric['candidate']:.3f}  "
                f"delta={metric['delta']:+.3f}  "
                f"delta_pct={metric['delta_pct']:+.2f}%"
            )
        )

    return "\n".join(lines)


def main() -> int:
    args = parse_args()
    try:
        reference = normalize(load_json(args.baseline_a), args.baseline_a)
        candidate = normalize(load_json(args.baseline_b), args.baseline_b)
        result = compare(reference, candidate)
    except (OSError, KeyError, TypeError, ValueError, OverflowError) as exc:
        raise SystemExit(f"cannot compare benchmark reports: {exc}") from exc

    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True, allow_nan=False))
    else:
        print(render_text(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
