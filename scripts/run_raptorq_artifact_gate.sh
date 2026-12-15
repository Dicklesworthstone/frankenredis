#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage: run_raptorq_artifact_gate.sh [options]

Thin wrapper around the Rust orchestrator:
  cargo run -p fr-conformance --bin raptorq_artifact_orchestrator -- [options]

Options:
  [options]              Forwarded to raptorq_artifact_orchestrator / raptorq_artifact_gate
  -h, --help             Show this help

Execution policy:
  Always executes cargo via fail-closed remote rch (RCH_REQUIRE_REMOTE=1,
  CARGO_TARGET_DIR unset) per AGENTS.md Toolchain policy.
USAGE
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

# Always invoke cargo through fail-closed remote rch (AGENTS.md Toolchain policy).
cmd=(env -u CARGO_TARGET_DIR RCH_REQUIRE_REMOTE=1 rch exec --require-remote -- cargo run -j 1 -p fr-conformance --bin raptorq_artifact_orchestrator -- "$@")

printf 'cmd='
printf '%q ' "${cmd[@]}"
echo
"${cmd[@]}"
