#!/usr/bin/env bash
# Fail-closed local / `/dsr` quality and pre-release qualification gate for FrankenRedis.
#
# Policy (AGENTS.md): FrankenRedis NEVER uses GitHub Actions for CI or releases;
# all build/test/release verification runs via fail-closed `rch` and `/dsr`.
#
# Modes:
#   --mode quick        (default) Fast static/doc gates + rch cargo fmt/check/clippy
#   --mode pre-release  Quick gates + workspace tests + release-perf build + live checks +
#                       7-stage whole-system chaos qualification + memory calibration gate +
#                       strict verification of committed 89/89 upstream Redis 7.2.4 Tcl receipt.
#
# Usage:
#   export FR_PREVIOUS_RELEASE_BIN=/path/to/unpacked/v0.3.0/frankenredis  # pre-release and P0
#   bash scripts/dsr_quality_gates.sh [--mode quick|pre-release] [--skip-build]
#   bash scripts/dsr_quality_gates.sh --verify-tcl-only BINARY REPORT LOG
#   bash scripts/dsr_quality_gates.sh --verify-live-only BINARY REDIS
#   bash scripts/dsr_quality_gates.sh --verify-p0-gates-only BINARY REDIS
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT" || exit 1

verify_tcl_receipt() {
    python3 -B scripts/upstream_redis_tcl_full.py --verify-receipt \
        --fr "$1" --report "$2" --log "$3"
}

verify_live_pairs() {
    local fr="$1" rd="$2"
    shift 2
    python3 -B scripts/_live_pair.py --bin "$fr" --redis-bin "$rd" "$@"
}

verify_p0_gates() {
    local fr="$1" rd="$2" out_dir="$3" gate_bin="${4:-}" raptorq_bin="${5:-}"
    local version fr_hash rd_hash
    mkdir -p "$out_dir"
    version="$(python3 -B -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')"
    fr_hash="$(python3 -B -c 'import hashlib,sys; print(hashlib.file_digest(open(sys.argv[1],"rb"),"sha256").hexdigest())' "$fr")"
    rd_hash="$(python3 -B -c 'import hashlib,sys; print(hashlib.file_digest(open(sys.argv[1],"rb"),"sha256").hexdigest())' "$rd")"
    # Run before the other live probes so a missing previous writer or
    # recovery tool cannot silently drop upgrade and fallback coverage.
    python3 -O -B scripts/cold_upgrade_durability_gate.py \
        --bin "$fr" --fr-sha256 "$fr_hash" --redis-bin "$rd" --redis-sha256 "$rd_hash" \
        --fr-fec "$ROOT/target/release-perf/fr-fec" \
        --report "$out_dir/cold_upgrade_durability.json" \
        --jsonl "$out_dir/cold_upgrade_durability.jsonl" 2>&1 | tee "$out_dir/cold_upgrade_durability.log"
    python3 -B scripts/config_defaults_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --report "$out_dir/config_defaults.json" 2>&1 | tee "$out_dir/config_defaults.log"
    python3 -B scripts/function_fcall_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --fr-sha256 "$fr_hash" --redis-sha256 "$rd_hash" \
        --log-jsonl "$out_dir/function_fcall.jsonl" 2>&1 | tee "$out_dir/function_fcall.log"
    # Live registration does not exercise the three cold loaders. Use the
    # exact pair from the command comparison for both boots of each dataset.
    python3 -B scripts/published_binary_persistence_gate.py --redis-migration-only \
        --binary "$fr" --sha256 "$fr_hash" --version "$version" \
        --redis-bin "$rd" --redis-sha256 "$rd_hash" \
        --output "$out_dir/redis_migration" 2>&1 | tee "$out_dir/redis_migration.log"
    python3 -B scripts/geo_boundary_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --log-jsonl "$out_dir/geo_boundary.jsonl" 2>&1 | tee "$out_dir/geo_boundary.log"
    python3 -B scripts/frame_rejection_audit_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --log-jsonl "$out_dir/frame_rejection_audit.jsonl" 2>&1 | tee "$out_dir/frame_rejection_audit.log"
    python3 -B scripts/client_pause_lifecycle_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --log-jsonl "$out_dir/client_pause_lifecycle.jsonl" 2>&1 | tee "$out_dir/client_pause_lifecycle.log"
    python3 -B scripts/lazyfree_lifecycle_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --log-jsonl "$out_dir/lazyfree_lifecycle.jsonl" 2>&1 | tee "$out_dir/lazyfree_lifecycle.log"
    python3 -B scripts/dump_restore_differ.py --field-ttl \
        --bin "$fr" --redis-bin "$rd" 2>&1 | tee "$out_dir/dump_restore_field_ttl.log"
    python3 -O -B scripts/policy_controller_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --report "$out_dir/policy_controller.json" \
        --jsonl "$out_dir/policy_controller.jsonl" 2>&1 | tee "$out_dir/policy_controller.log"
    python3 -O -B scripts/file_access_diagnostics_gate.py \
        --bin "$fr" --fr-fec "$ROOT/target/release-perf/fr-fec" \
        --report "$out_dir/file_access_diagnostics.json" \
        --jsonl "$out_dir/file_access_diagnostics.jsonl" 2>&1 | tee "$out_dir/file_access_diagnostics.log"
    python3 -O -B scripts/hardened_budget_boundary_gate.py \
        --bin "$fr" --redis-bin "$rd" \
        --report "$out_dir/hardened_budget_boundary.json" \
        --jsonl "$out_dir/hardened_budget_boundary.jsonl" 2>&1 | tee "$out_dir/hardened_budget_boundary.log"
    python3 -B scripts/lua_debug_differ.py \
        --bin "$fr" --redis-bin "$rd" 2>&1 | tee "$out_dir/lua_debug.log"
    python3 -B scripts/maxmemory_eviction_differ.py --check-budget \
        --fr "$fr" --redis "$rd" 2>&1 | tee "$out_dir/maxmemory_eviction_budget.log"
    python3 -B scripts/cluster_admin_parity_gate.py --migration \
        --bin "$fr" --redis-bin "$rd" 2>&1 | tee "$out_dir/cluster_migration.log"
    python3 -B scripts/blocking_fairness_gate.py \
        --bin "$fr" --redis-bin "$rd" 2>&1 | tee "$out_dir/blocking_fairness.log"
    python3 -O -B scripts/dsr_v1_verdict.py --self-test \
        --report "$out_dir/dsr_v1_verdict_selftest.json" \
        --jsonl "$out_dir/dsr_v1_verdict_selftest.jsonl" 2>&1 | tee "$out_dir/dsr_v1_verdict_selftest.log"
    python3 -O -B scripts/slo_recompute_audit_gate.py \
        --report "$out_dir/slo_recompute_audit.json" \
        --jsonl "$out_dir/slo_recompute_audit.jsonl" 2>&1 | tee "$out_dir/slo_recompute_audit.log"
    if [[ -z "$gate_bin" || ! -x "$gate_bin" ]]; then
        echo "FAIL: phase2c_schema_gate binary missing or non-executable (build -p fr-conformance --bin phase2c_schema_gate)" >&2
        return 1
    fi
    python3 -B scripts/phase2c_traceability_gate.py \
        --gate-bin "$gate_bin" --bin "$fr" --redis-bin "$rd" \
        --log-jsonl "$out_dir/phase2c_traceability.jsonl" 2>&1 | tee "$out_dir/phase2c_traceability.log"
    if [[ -z "$raptorq_bin" || ! -x "$raptorq_bin" ]]; then
        echo "FAIL: raptorq_artifact_gate binary missing or non-executable (build -p fr-conformance --bin raptorq_artifact_gate)" >&2
        return 1
    fi
    "$raptorq_bin" --output-root "$out_dir/raptorq_durability" --run-id "p0-gate" 2>&1 | tee "$out_dir/raptorq_artifact_gate.log"
}

if [[ "${1:-}" == "--verify-live-only" ]]; then
    [[ $# -eq 3 ]] || { echo "expected BINARY REDIS" >&2; exit 2; }
    verify_live_pairs "$2" "$3"
    exit 0
fi

if [[ "${1:-}" == "--verify-p0-gates-only" ]]; then
    [[ $# -eq 3 ]] || { echo "expected BINARY REDIS" >&2; exit 2; }
    out_dir="$(mktemp -d "${TMPDIR:-/tmp}/fr-p0-gates.XXXXXXXX")"
    echo "P0/P1 gate logs in $out_dir"
    gate_bin=""
    for cand in "$ROOT/target/release-perf/phase2c_schema_gate" "$ROOT/target/release/phase2c_schema_gate" "$ROOT/target/debug/phase2c_schema_gate"; do
        if [[ -x "$cand" ]]; then
            gate_bin="$cand"
            break
        fi
    done
    raptorq_bin=""
    for cand in "$ROOT/target/release-perf/raptorq_artifact_gate" "$ROOT/target/release/raptorq_artifact_gate" "$ROOT/target/debug/raptorq_artifact_gate"; do
        if [[ -x "$cand" ]]; then
            raptorq_bin="$cand"
            break
        fi
    done
    verify_p0_gates "$2" "$3" "$out_dir" "$gate_bin" "$raptorq_bin"
    exit 0
fi

# Diagnostic entry to the same reader. Never prints a pre-release verdict.
if [[ "${1:-}" == "--verify-tcl-only" ]]; then
    [[ $# -eq 4 ]] || { echo "expected BINARY REPORT LOG" >&2; exit 2; }
    verify_tcl_receipt "$2" "$3" "$4"
    exit 0
fi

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

if [[ "$MODE" == "pre-release" && ! -x "${FR_PREVIOUS_RELEASE_BIN:-}" ]]; then
    echo "FAIL: set FR_PREVIOUS_RELEASE_BIN to the unpacked v0.3.0 executable" >&2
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
python3 -O -B scripts/dsr_v1_verdict.py --self-test
python3 -O -B scripts/slo_recompute_audit_gate.py

echo "=== [2/4] Rust formatting & workspace check/clippy via fail-closed rch ==="
sbh check --need 20G
# Formatting is a non-compilation job. Keep the remote requirement and
# propagate rustfmt's failure status just as we do for the compiler.
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec --job -- cargo fmt --all -- --check
run_rch_cargo check -j 1 --workspace --all-targets
run_rch_cargo clippy -j 1 --workspace --all-targets -- -D warnings

if [[ "$MODE" == "quick" ]]; then
    echo "PASS: dsr quick quality gates succeeded."
    exit 0
fi

echo "=== [3/4] Workspace tests, release-perf build, 7-stage qualification & memory calibration ==="
# The live probes cover successful replication sessions and cold AOF loads.
# Invalid local transitions and simulated-clock assertions run in Rust.
run_rch_cargo test -j 2 --workspace
if [[ "$SKIP_BUILD" -eq 0 ]]; then
    run_rch_cargo build -j 1 --profile release-perf -p fr-server --bin frankenredis
    run_rch_cargo build -j 1 --profile release-perf -p fr-bench --bin fr-bench
    run_rch_cargo build -j 1 --profile release-perf -p fr-fec --bin fr-fec
    run_rch_cargo build -j 1 --profile release-perf -p fr-conformance --bin phase2c_schema_gate --bin raptorq_artifact_gate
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

# Stage one verified pair for every subsequent process. A concurrent build
# may replace target/release-perf while qualification is running.
RUN_DIR="$(mktemp -d "$ROOT/artifacts/quality.XXXXXXXX")"
echo "Qualification evidence in $RUN_DIR"
verify_live_pairs "$FR_BIN" "$REDIS_BIN" --snapshot-dir "$RUN_DIR/bin" 2>&1 | tee "$RUN_DIR/live.log"
FR_BIN="$RUN_DIR/bin/frankenredis"
REDIS_BIN="$RUN_DIR/bin/redis-server"

# Exercise the deployed client against the staged binaries. Both engines
# must reopen each live export before the migration checks can pass.
TMPDIR="$RUN_DIR" python3 -B scripts/test_live_pair.py --client-only \
    --bin "$FR_BIN" --redis-bin "$REDIS_BIN" 2>&1 | tee "$RUN_DIR/client-transfer.log"

# Keep the frame transcripts with this run. The standalone pressure cases
# and cross-engine replicas must exercise the same staged executables.
TMPDIR="$RUN_DIR" python3 -B scripts/tracking_invalidation_lifecycle_gate.py --eviction \
    --bin "$FR_BIN" --redis-bin "$REDIS_BIN" 2>&1 | tee "$RUN_DIR/tracking.log"

# The command comparison alone does not interrupt an election or prove
# that the acknowledged write reaches the new primary after promotion.
python3 -B scripts/sentinel_differ.py --topology \
    --bin "$FR_BIN" --redis-bin "$REDIS_BIN" 2>&1 | tee "$RUN_DIR/sentinel.log"

GATE_BIN="$ROOT/target/release-perf/phase2c_schema_gate"
if [[ ! -x "$GATE_BIN" ]]; then
    echo "FAIL: phase2c_schema_gate binary missing; build -p fr-conformance --bin phase2c_schema_gate" >&2
    exit 1
fi
RAPTORQ_BIN="$ROOT/target/release-perf/raptorq_artifact_gate"
if [[ ! -x "$RAPTORQ_BIN" ]]; then
    echo "FAIL: raptorq_artifact_gate binary missing; build -p fr-conformance --bin raptorq_artifact_gate" >&2
    exit 1
fi
verify_p0_gates "$FR_BIN" "$REDIS_BIN" "$RUN_DIR/p0_gates" "$GATE_BIN" "$RAPTORQ_BIN"

python3 scripts/rc2_whole_system_qualification.py \
    --fr "$FR_BIN" \
    --redis "$REDIS_BIN" \
    --json-out "$RUN_DIR/rc2_whole_system_qualification_report.json"

python3 scripts/memory_calibration_gate.py \
    --fr "$FR_BIN" \
    --redis "$REDIS_BIN" \
    --json-out "$RUN_DIR/memory_calibration_gate_report.json" \
    --enforce

echo "=== [4/4] Verify durable 89/89 upstream Redis 7.2.4 Tcl receipt (fail-closed) ==="
TCL_REPORT="$ROOT/artifacts/upstream_redis_tcl_full/report.json"
TCL_LOG="$ROOT/artifacts/upstream_redis_tcl_full/runtest.log"
if [[ ! -f "$TCL_REPORT" || ! -f "$TCL_LOG" ]]; then
    echo "FAIL: missing durable upstream Redis 7.2.4 full Tcl receipt ($TCL_REPORT / $TCL_LOG)." >&2
    echo "Run scripts/upstream_redis_tcl_full.py on a Tcl-equipped host before releasing." >&2
    exit 1
fi

verify_tcl_receipt "$FR_BIN" "$TCL_REPORT" "$TCL_LOG"
for path in artifacts/upstream_redis_tcl_full/{report.json,runtest.log}; do
    if [[ "$(git hash-object --no-filters "$path")" != "$(git rev-parse "HEAD:$path")" ]]; then
        echo "FAIL: verified Tcl evidence must be committed together before release ($path)." >&2
        exit 1
    fi
done

python3 -B scripts/_live_pair.py --check-report-binaries "$RUN_DIR"
echo "PASS: all dsr pre-release quality gates succeeded."
