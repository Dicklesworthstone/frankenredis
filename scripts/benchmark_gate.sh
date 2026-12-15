#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  ./scripts/benchmark_gate.sh [options]

Options:
  --port <port>             Server port to use for benchmark runs (default: 6399)
  --bind <addr>             Bind address for benchmark runs (default: 127.0.0.1)
  --mode <mode>             FrankenRedis runtime mode: strict|hardened (default: hardened)
  --requests <count>        Requests per workload (default: 100000)
  --clients <count>         Concurrent benchmark clients (default: 50)
  --datasize <bytes>        Payload size for write workloads (default: 3)
  --keyspace <count>        Keyspace size for benchmark runs (default: 10000)
  --out-dir <path>          Output directory for gate artifacts
  --run-id <id>             Artifact subdirectory name (default: gate-<utc timestamp>)
  --baseline-prefix <name>  Use baselines/<name>_<workload>.json instead of auto-discovery
  --skip-build              Skip the Rust release build step
  --help                    Show this help text

Environment:
  FR_BENCH_THROUGHPUT_DROP_PCT  Allowed throughput drop percent before failure (default: 15)
  FR_BENCH_P99_REGRESSION_PCT   Allowed p99 latency increase percent before failure (default: 10)
  FR_BENCH_RSS_REGRESSION_PCT   Allowed server peak-RSS increase percent before failure
                                (default: 10; needs FR_BENCH_BASELINE_RSS_KB)
  FR_BENCH_BASELINE_RSS_KB      Reference server peak RSS in KiB (VmHWM) from a prior run;
                                unset = RSS is recorded in the report but not enforced
                                (checked-in baseline JSONs predate RSS capture)
  FR_BENCH_BUILD_RUNNER         rch or auto (both require remote execution)

Description:
  Builds FrankenRedis + fr-bench, runs the standard benchmark workload suite
  against a local FrankenRedis instance, compares each workload against the
  checked-in FrankenRedis baselines, writes a delta report under
  artifacts/benchmark/, and exits non-zero when throughput or p99 latency
  regress past the configured thresholds.

Notes:
  - Builds require a successful disk preflight and a remote rch worker.
  - Baseline auto-discovery picks the newest matching
    `baselines/frankenredis_*_<workload>.json`.
  - Artifacts are preserved; this script does not delete its output directory.
USAGE
}

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
port=6399
bind_addr="127.0.0.1"
server_mode="hardened"
requests=100000
clients=50
datasize=3
keyspace=10000
out_dir="${FR_BENCH_OUT_DIR:-$repo_root/artifacts/benchmark}"
run_id="gate-$(date -u +%Y%m%dT%H%M%SZ)"
baseline_prefix="${FR_BENCH_BASELINE_PREFIX:-}"
skip_build=0

throughput_drop_pct="${FR_BENCH_THROUGHPUT_DROP_PCT:-15}"
p99_regression_pct="${FR_BENCH_P99_REGRESSION_PCT:-10}"
rss_regression_pct="${FR_BENCH_RSS_REGRESSION_PCT:-10}"
baseline_rss_kb="${FR_BENCH_BASELINE_RSS_KB:-}"
build_runner="${FR_BENCH_BUILD_RUNNER:-rch}"

fr_bin="$repo_root/target/release-perf/frankenredis"
bench_bin="$repo_root/target/release-perf/fr-bench"
fec_bin="$repo_root/target/release-perf/fr-fec"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --fr-bin)
      fr_bin="$2"
      shift 2
      ;;
    --bench-bin)
      bench_bin="$2"
      shift 2
      ;;
    --fec-bin)
      fec_bin="$2"
      shift 2
      ;;
    --port)
      port="$2"
      shift 2
      ;;
    --bind)
      bind_addr="$2"
      shift 2
      ;;
    --mode)
      server_mode="$2"
      shift 2
      ;;
    --requests)
      requests="$2"
      shift 2
      ;;
    --clients)
      clients="$2"
      shift 2
      ;;
    --datasize)
      datasize="$2"
      shift 2
      ;;
    --keyspace)
      keyspace="$2"
      shift 2
      ;;
    --out-dir)
      out_dir="$2"
      shift 2
      ;;
    --run-id)
      run_id="$2"
      shift 2
      ;;
    --baseline-prefix)
      baseline_prefix="$2"
      shift 2
      ;;
    --skip-build)
      skip_build=1
      shift
      ;;
    --help|-h)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [[ "$server_mode" != "strict" && "$server_mode" != "hardened" ]]; then
  echo "error: --mode must be strict or hardened" >&2
  exit 1
fi

artifact_root="$out_dir/$run_id"
raw_dir="$artifact_root/raw"
candidate_dir="$artifact_root/candidate"
compare_dir="$artifact_root/compare"
log_dir="$artifact_root/logs"
manifest_path="$artifact_root/workloads.tsv"
report_path="$artifact_root/gate_report.json"
summary_path="$artifact_root/summary.md"

preflight="$repo_root/scripts/_live_pair.py"
server_pid=""
server_log=""

cleanup() {
  if [[ -n "$server_pid" ]] && kill -0 "$server_pid" 2>/dev/null; then
    kill "$server_pid" >/dev/null 2>&1 || true
    wait "$server_pid" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

require_executable() {
  local path="$1"
  if [[ ! -x "$path" ]]; then
    echo "error: required executable not found: $path" >&2
    exit 1
  fi
}

build_release_binaries() {
  if [[ "$skip_build" -eq 1 ]]; then
    return
  fi

  case "$build_runner" in
    rch|auto) ;;
    *) echo "error: builds require remote rch, local compilation disabled" >&2; exit 1 ;;
  esac
  (
    cd "$repo_root" || exit 1
    sbh check --need 20G
    RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 \
      --profile release-perf -p fr-server -p fr-bench -p fr-fec
  )
}

start_frankenredis() {
  server_log="$log_dir/frankenredis.log"
  local work
  work="$(mktemp -d "$log_dir/server.XXXXXX")"
  (
    cd "$work" || exit 1
    exec "$fr_bin" --bind "$bind_addr" --port "$port" --mode "$server_mode" --save "" --appendonly no
  ) >"$server_log" 2>&1 &
  server_pid="$!"
  python3 -B "$preflight" --benchmark-child ready "$bind_addr" "$port" "$server_pid" "$fr_bin" \
    >"$work/server.sha256"
}

resolve_baseline_path() {
  local workload_name="$1"
  if [[ -n "$baseline_prefix" ]]; then
    local explicit="$repo_root/baselines/${baseline_prefix}_${workload_name}.json"
    if [[ ! -f "$explicit" ]]; then
      echo "error: baseline file not found: $explicit" >&2
      exit 1
    fi
    printf '%s\n' "$explicit"
    return
  fi

  python3 - "$repo_root/baselines" "$workload_name" <<'PY'
import pathlib
import sys

baseline_dir = pathlib.Path(sys.argv[1])
workload = sys.argv[2]
matches = [path for path in baseline_dir.glob(f"frankenredis_*_{workload}.json") if path.is_file()]
if not matches:
    raise SystemExit(f"error: no FrankenRedis baseline found for workload {workload!r}")
matches.sort(key=lambda path: (path.stat().st_mtime, path.name))
print(matches[-1])
PY
}

run_workload() {
  local workload_name="$1"
  local bench_workload="$2"
  local pipeline="$3"
  local read_percent="$4"
  local require_baseline="${5:-1}"

  local baseline_path=""
  if [[ "$require_baseline" -eq 1 ]]; then
    baseline_path="$(resolve_baseline_path "$workload_name")"
    echo "benchmark gate: verifying RaptorQ sidecar for baseline: $baseline_path"
    "$fec_bin" verify-gate "$baseline_path"
  fi
  local raw_path="$raw_dir/${workload_name}.json"
  local candidate_path="$candidate_dir/${workload_name}.json"
  local compare_json_path="$compare_dir/${workload_name}.json"
  local compare_text_path="$compare_dir/${workload_name}.txt"

  python3 -B "$preflight" --benchmark-child reset "$bind_addr" "$port" "$server_pid" "$fr_bin"

  local cmd=(
    "$bench_bin"
    --host "$bind_addr"
    --port "$port"
    --workload "$bench_workload"
    --requests "$requests"
    --clients "$clients"
    --pipeline "$pipeline"
    --keyspace "$keyspace"
    --datasize "$datasize"
    --read-percent "$read_percent"
    --json-out "$raw_path"
  )

  echo "benchmark gate: workload=${workload_name} baseline=${baseline_path:-<record-only>}"
  "${cmd[@]}"
  python3 - "$raw_path" "$candidate_path" "$workload_name" <<'PY'
from __future__ import annotations

import json
import sys

raw_path, candidate_path, workload_name = sys.argv[1:]

with open(raw_path, encoding="utf-8") as handle:
    raw = json.load(handle)

latency = raw["latency_us"]
candidate = {
    "schema_version": "frankenredis_baseline/v1",
    "server": "frankenredis",
    "server_version": "candidate",
    "workload": workload_name,
    "host": raw["host"],
    "port": raw["port"],
    "clients": raw["clients"],
    "pipeline": raw["pipeline"],
    "keyspace": raw["keyspace"],
    "datasize": raw["datasize"],
    "read_percent": raw["read_percent"],
    "generated_at_ms": raw["generated_at_ms"],
    "total_requests": raw["requests"],
    "total_time_sec": raw["total_time_ms"] / 1000.0,
    "ops_sec": raw["ops_per_sec"],
    "p50_us": latency["p50"],
    "p95_us": latency["p95"],
    "p99_us": latency["p99"],
    "p999_us": latency["p999"],
    "bytes_sent": raw["bytes_sent"],
    "bytes_received": raw["bytes_received"],
    "raw_report": raw,
}

with open(candidate_path, "w", encoding="utf-8") as handle:
    json.dump(candidate, handle, indent=2, sort_keys=True)
    handle.write("\n")
PY
  if [[ -n "$baseline_path" ]]; then
    python3 "$repo_root/scripts/compare_baselines.py" --json "$baseline_path" "$candidate_path" \
      >"$compare_json_path"
    python3 "$repo_root/scripts/compare_baselines.py" "$baseline_path" "$candidate_path" \
      >"$compare_text_path"
  else
    : >"$compare_json_path"
    : >"$compare_text_path"
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$workload_name" "$baseline_path" "$raw_path" "$candidate_path" "$compare_json_path" "$compare_text_path" \
    >>"$manifest_path"
}

write_gate_report() {
  local rss_report="$1"
  local candidate_sha
  candidate_sha="$(python3 -B -c 'import hashlib,sys; print(hashlib.file_digest(open(sys.argv[1],"rb"),"sha256").hexdigest())' "$fr_bin")"
  FR_GATE_BIND="$bind_addr" \
    FR_GATE_PORT="$port" \
    FR_GATE_MODE="$server_mode" \
    FR_GATE_REQUESTS="$requests" \
    FR_GATE_CLIENTS="$clients" \
    FR_GATE_DATASIZE="$datasize" \
    FR_GATE_KEYSPACE="$keyspace" \
    FR_GATE_CANDIDATE_SHA="$candidate_sha" \
    FR_GATE_RSS_REPORT="$rss_report" \
    FR_GATE_RSS_BASELINE_KB="$baseline_rss_kb" \
    FR_GATE_RSS_REGRESSION_PCT="$rss_regression_pct" \
    python3 - "$manifest_path" "$report_path" "$summary_path" "$throughput_drop_pct" "$p99_regression_pct" <<'PY'
from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path

manifest_path = Path(sys.argv[1])
report_path = Path(sys.argv[2])
summary_path = Path(sys.argv[3])
throughput_drop_pct = float(sys.argv[4])
p99_regression_pct = float(sys.argv[5])

# (frankenredis-rc-spec-slo-budget-enforcement-d3c6y) Spec §17 memory budget:
# parse the server's VmHWM/VmRSS sample and enforce the peak-RSS regression
# threshold when a baseline reference is configured.
rss_lines: dict[str, int] = {}
for line in os.environ.get("FR_GATE_RSS_REPORT", "").splitlines():
    if " " in line:
        key, _, value = line.partition(" ")
        try:
            rss_lines[key.strip()] = int(value.strip())
        except ValueError:
            pass
rss_hwm_kb = rss_lines.get("VmHWM")
rss_current_kb = rss_lines.get("VmRSS")
rss_baseline_kb = os.environ.get("FR_GATE_RSS_BASELINE_KB", "").strip()
rss_regression_pct = float(os.environ.get("FR_GATE_RSS_REGRESSION_PCT", "10"))
rss_failures: list[str] = []
rss_delta_pct = None
if rss_baseline_kb:
    baseline = float(rss_baseline_kb)
    if rss_hwm_kb is None:
        rss_failures.append("server peak RSS sample unavailable but a baseline was configured")
    else:
        rss_delta_pct = (rss_hwm_kb - baseline) / baseline * 100.0
        if rss_delta_pct > rss_regression_pct:
            rss_failures.append(
                f"peak RSS grew {rss_delta_pct:.2f}% (allowed {rss_regression_pct:.2f}%)"
            )
workloads: list[dict[str, object]] = []
failing_workloads: list[str] = []

for line in manifest_path.read_text(encoding="utf-8").splitlines():
    if not line.strip():
        continue
    (
        workload_name,
        baseline_path,
        raw_path,
        candidate_path,
        compare_json_path,
        compare_text_path,
    ) = line.split("\t")
    candidate_obj = json.loads(Path(candidate_path).read_text(encoding="utf-8"))
    candidate_p99_us = float(candidate_obj["p99_us"])
    candidate_ops_sec = float(candidate_obj["ops_sec"])
    failures: list[str] = []
    comparison = None
    ops_delta_pct = 0.0
    p99_delta_pct = 0.0
    if baseline_path:
        comparison = json.loads(Path(compare_json_path).read_text(encoding="utf-8"))
        ops_delta_pct = float(comparison["metrics"]["ops_sec"]["delta_pct"])
        p99_delta_pct = float(comparison["metrics"]["p99_us"]["delta_pct"])
        if ops_delta_pct < (-throughput_drop_pct):
            failures.append(
                f"throughput dropped {abs(ops_delta_pct):.2f}% (allowed {throughput_drop_pct:.2f}%)"
            )
        if p99_delta_pct > p99_regression_pct:
            failures.append(
                f"p99 latency regressed {p99_delta_pct:.2f}% (allowed {p99_regression_pct:.2f}%)"
            )
    elif candidate_p99_us <= 0.0 or candidate_ops_sec <= 0.0:
        failures.append("missing positive throughput or p99 measurement")
    status = "pass" if not failures else "fail"
    if failures:
        failing_workloads.append(workload_name)
    workloads.append(
        {
            "workload": workload_name,
            "status": status,
            "baseline_path": baseline_path or None,
            "raw_report_path": raw_path,
            "candidate_path": candidate_path,
            "comparison_path": compare_json_path if baseline_path else None,
            "comparison_text_path": compare_text_path if baseline_path else None,
            "candidate_ops_sec": candidate_ops_sec,
            "candidate_p99_us": candidate_p99_us,
            "ops_sec_delta_pct": ops_delta_pct,
            "p99_delta_pct": p99_delta_pct,
            "failures": failures,
            "comparison": comparison,
        }
    )

passed = not failing_workloads and not rss_failures
report = {
    "schema_version": "frankenredis_benchmark_gate/v1",
    "generated_at_ms": int(time.time() * 1000),
    "status": "pass" if passed else "fail",
    "passed": passed,
    "candidate_sha256": os.environ["FR_GATE_CANDIDATE_SHA"],
    "reference_profile": "release-perf",
    "competitive_claim_status": "not_claimed",
    "skipped_workloads": [],
    "server_rss": {
        "vm_hwm_kb": rss_hwm_kb,
        "vm_rss_kb": rss_current_kb,
    },
    "thresholds": {
        "throughput_drop_pct": throughput_drop_pct,
        "p99_regression_pct": p99_regression_pct,
        "rss_regression_pct": rss_regression_pct,
    },
    "memory": {
        # (frankenredis-rc-spec-slo-budget-enforcement-d3c6y) Spec §17 peak-RSS
        # budget: VmHWM is the kernel's high-water mark for the server process.
        # Enforcement is active only when a baseline reference is provided;
        # otherwise the sample records the reference future runs are judged by.
        "server_peak_rss_kb": rss_hwm_kb,
        "server_current_rss_kb": rss_current_kb,
        "baseline_rss_kb": int(float(rss_baseline_kb)) if rss_baseline_kb else None,
        "delta_pct": rss_delta_pct,
        "failures": rss_failures,
    },
    "config": {
        "bind": os.environ["FR_GATE_BIND"],
        "port": int(os.environ["FR_GATE_PORT"]),
        "mode": os.environ["FR_GATE_MODE"],
        "requests": int(os.environ["FR_GATE_REQUESTS"]),
        "clients": int(os.environ["FR_GATE_CLIENTS"]),
        "datasize": int(os.environ["FR_GATE_DATASIZE"]),
        "keyspace": int(os.environ["FR_GATE_KEYSPACE"]),
    },
    "workloads": workloads,
    "failing_workloads": failing_workloads,
}
report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")

summary_lines = [
    "# Benchmark Regression Gate",
    "",
    f"- status: {'PASS' if passed else 'FAIL'}",
    f"- throughput_drop_pct threshold: {throughput_drop_pct:.2f}",
    f"- p99_regression_pct threshold: {p99_regression_pct:.2f}",
    f"- rss_regression_pct threshold: {rss_regression_pct:.2f}"
    + (f" vs baseline {int(float(rss_baseline_kb))} KiB" if rss_baseline_kb else " (record-only; no baseline set)"),
    f"- report: `{report_path}`",
    "",
    "| workload | status | ops/sec delta | p99 delta | baseline | candidate |",
    "| --- | --- | ---: | ---: | --- | --- |",
]

for workload in workloads:
    summary_lines.append(
        "| {workload} | {status} | {ops:+.2f}% | {p99:+.2f}% | `{baseline}` | `{candidate}` |".format(
            workload=workload["workload"],
            status=workload["status"],
            ops=workload["ops_sec_delta_pct"],
            p99=workload["p99_delta_pct"],
            baseline=workload["baseline_path"],
            candidate=workload["candidate_path"],
        )
    )
    failures = workload["failures"]
    if failures:
        for failure in failures:
            summary_lines.append(f"  - {workload['workload']}: {failure}")

summary_path.write_text("\n".join(summary_lines) + "\n", encoding="utf-8")
print("PASS" if passed else "FAIL")
PY
}

build_release_binaries
require_executable "$fr_bin"
require_executable "$bench_bin"
require_executable "$fec_bin"
mkdir -p "$raw_dir" "$candidate_dir" "$compare_dir" "$log_dir"
: >"$manifest_path"
start_frankenredis
run_workload "set" "set" 1 0 1
run_workload "get" "get" 1 100 1
run_workload "mixed" "mixed" 1 50 1
run_workload "incr" "incr" 1 0 1
run_workload "hset" "hset" 1 0 0
run_workload "lpush" "lpush" 1 0 0
run_workload "zadd" "zrange-withscores" 1 0 0

# (frankenredis-rc-spec-slo-budget-enforcement-d3c6y) Spec §17 memory budget:
# peak server RSS (VmHWM, kernel-accurate high-water mark) captured after all
# workloads. Enforcement activates when a reference RSS is provided; otherwise
# the sample is recorded so a baseline value can be pinned from any run.
sample_server_rss_kb() {
  awk '/^(VmHWM|VmRSS):/ { gsub(/\r/, ""); sub(/:$/, "", $1); print $1" "$2 }' "/proc/${server_pid}/status"
}
rss_report="$(sample_server_rss_kb)"

gate_status="$(write_gate_report "$rss_report")"

echo "wrote $report_path"
echo "wrote $summary_path"
echo "artifacts: $artifact_root"
cat "$summary_path"

if [[ "$gate_status" != "PASS" ]]; then
  exit 1
fi
