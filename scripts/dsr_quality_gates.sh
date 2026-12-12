#!/usr/bin/env bash
# Fail-closed local / `/dsr` quality and pre-release qualification gate for FrankenRedis.
#
# Policy (AGENTS.md): FrankenRedis NEVER uses GitHub Actions for CI or releases;
# all build/test/release verification runs via fail-closed `rch` and `/dsr`.
#
# Modes:
#   --mode quick        (default) Fast static/doc gates + rch cargo fmt/check/clippy
#   --mode pre-release  Full release qualification: quick gates + release-perf build +
#                       7-stage whole-system chaos qualification + memory calibration gate +
#                       strict verification of committed 89/89 upstream Redis 7.2.4 Tcl receipt.
#
# Usage:
#   bash scripts/dsr_quality_gates.sh [--mode quick|pre-release] [--skip-build]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

MODE="quick"
SKIP_BUILD=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --mode)
            MODE="${2:-}"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        -h|--help)
            sed -n '2,16p' "$0"
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

if [[ "$MODE" != "quick" && "$MODE" != "pre-release" ]]; then
    echo "error: --mode must be 'quick' or 'pre-release' (got '$MODE')" >&2
    exit 2
fi

run_rch_cargo() {
    RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo "$@"
}

echo "=== [1/4] Git hygiene & static/doc truth gates ==="
git diff --check
python3 scripts/doc_truth_gate.py --self-test
python3 scripts/doc_truth_gate.py
python3 scripts/error_literal_census.py
python3 scripts/command_arity_gate.py

echo "=== [2/4] Rust formatting & workspace check/clippy via fail-closed rch ==="
run_rch_cargo fmt --all -- --check
run_rch_cargo check -j 1 --workspace --all-targets
run_rch_cargo clippy -j 1 --workspace --all-targets -- -D warnings

if [[ "$MODE" == "quick" ]]; then
    echo "PASS: dsr quick quality gates succeeded."
    exit 0
fi

echo "=== [3/4] Release-perf build, 7-stage qualification & memory calibration ==="
if [[ "$SKIP_BUILD" -eq 0 ]]; then
    run_rch_cargo build -j 1 --profile release-perf -p fr-server --bin frankenredis
    run_rch_cargo build -j 1 --profile release-perf -p fr-bench --bin fr-bench
    run_rch_cargo build -j 1 --profile release-perf -p fr-fec --bin fr-fec
fi

FR_BIN="$ROOT/target/release-perf/frankenredis"
REDIS_BIN="$ROOT/legacy_redis_code/redis/src/redis-server"
if [[ ! -x "$FR_BIN" ]]; then
    echo "FAIL: release-perf frankenredis binary missing at $FR_BIN" >&2
    exit 1
fi
if [[ ! -x "$REDIS_BIN" ]]; then
    echo "FAIL: vendored Redis 7.2.4 oracle missing at $REDIS_BIN" >&2
    exit 1
fi

python3 scripts/rc2_whole_system_qualification.py \
    --fr-bin "$FR_BIN" \
    --redis-bin "$REDIS_BIN" \
    --report "$ROOT/artifacts/rc2_whole_system_qualification_report.json"

python3 scripts/memory_calibration_gate.py \
    --fr "$FR_BIN" \
    --redis "$REDIS_BIN" \
    --report "$ROOT/artifacts/memory_calibration_gate_report.json" \
    --enforce

echo "=== [4/4] Verify durable 89/89 upstream Redis 7.2.4 Tcl receipt (fail-closed) ==="
TCL_REPORT="$ROOT/artifacts/upstream_redis_tcl_full/report.json"
TCL_LOG="$ROOT/artifacts/upstream_redis_tcl_full/runtest.log"
if [[ ! -f "$TCL_REPORT" || ! -f "$TCL_LOG" ]]; then
    echo "FAIL: missing durable upstream Redis 7.2.4 full Tcl receipt ($TCL_REPORT / $TCL_LOG)." >&2
    echo "Run scripts/upstream_redis_tcl_full.py on a Tcl-equipped host before releasing." >&2
    exit 1
fi

python3 - "$TCL_REPORT" "$FR_BIN" <<'PY'
import hashlib, json, sys

report_path, fr_bin = sys.argv[1], sys.argv[2]
with open(report_path, encoding="utf-8") as fh:
    r = json.load(fh)

expected_rev = "d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7"
rev = r.get("upstream_commit") or r.get("redis_commit")
anti_vac = bool(r.get("anti_vacuity_ok"))
completed = r.get("completed_unit_count")
expected = r.get("expected_unit_count")
passed = bool(r.get("suite_passed"))
fr_sha_actual = hashlib.sha256(open(fr_bin, "rb").read()).hexdigest()
fr_sha_report = r.get("fr_binary_sha256")

errors = []
if rev != expected_rev:
    errors.append(f"upstream revision mismatch: got {rev!r}, expected {expected_rev!r}")
if not anti_vac:
    errors.append("anti_vacuity_ok is not true")
if not isinstance(completed, int) or completed != expected or completed != 89:
    errors.append(f"unit coverage incomplete: completed={completed!r} expected={expected!r} (need 89/89)")
if not passed:
    errors.append("suite_passed is not true")
if fr_sha_report and fr_sha_report != fr_sha_actual:
    errors.append(f"stale receipt: report fr_binary_sha256={fr_sha_report} != current {fr_sha_actual}")

if errors:
    for err in errors:
        print(f"FAIL: upstream Tcl receipt gate: {err}", file=sys.stderr)
    sys.exit(1)

print(
    f"PASS: upstream Redis 7.2.4 Tcl receipt verified "
    f"({completed}/{expected} units, commit {rev[:12]}, anti_vacuity_ok=true)."
)
PY

echo "PASS: all dsr pre-release quality gates succeeded."
