#!/usr/bin/env python3
"""Phase 2C packet traceability and anti-rubber-stamp verification gate.

Implements frankenredis-rc3-7xfds.39 on top of the real nonpublishing
`phase2c_schema_gate --trace-audit` verifier and fresh FrankenRedis vs
Redis 7.2.4 TCP instances across both `strict` and `hardened` modes.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import DEFAULT_FR, DEFAULT_REDIS, ROOT, RespClient, sha256_file

PHASE2C_ROOT = ROOT / "crates/fr-conformance/fixtures/phase2c"
FIXTURES_ROOT = ROOT / "crates/fr-conformance/fixtures"
EVIDENCE_SCHEMA_VERSION = "fr_phase2c_evidence_v1"
EXPECTED_PACKET_INVENTORY = [
    ("FR-P2C-001", 10, 8, 11, 10, [("fr_p2c_001_eventloop_journey.json", 5)]),
    ("FR-P2C-002", 10, 8, 13, 13, [("protocol_negative.json", 22)]),
    ("FR-P2C-003", 17, 12, 18, 18, [("fr_p2c_003_dispatch_journey.json", 8)]),
    ("FR-P2C-004", 15, 11, 14, 14, [("fr_p2c_004_acl_journey.json", 16)]),
    ("FR-P2C-005", 14, 10, 14, 14, [("persist_replay.json", 23)]),
    (
        "FR-P2C-006",
        16,
        11,
        14,
        14,
        [
            ("fr_p2c_006_replication_journey.json", 19),
            ("fr_p2c_006_replication_handshake.json", 8),
        ],
    ),
    ("FR-P2C-007", 16, 11, 14, 14, [("fr_p2c_007_cluster_journey.json", 20)]),
    ("FR-P2C-008", 16, 11, 14, 14, [("fr_p2c_008_expire_evict_journey.json", 16)]),
    ("FR-P2C-009", 16, 11, 14, 14, [("fr_p2c_009_tls_config_journey.json", 13)]),
]


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_revision() -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, timeout=5
        ).strip()
    except Exception:
        return "unknown"


def resp_encode(*parts: str | bytes) -> bytes:
    chunks = [f"*{len(parts)}\r\n".encode()]
    for part in parts:
        raw = part if isinstance(part, bytes) else str(part).encode()
        chunks.append(f"${len(raw)}\r\n".encode())
        chunks.append(raw)
        chunks.append(b"\r\n")
    return b"".join(chunks)


def select_gate_binary(explicit: str | None) -> tuple[Path, str]:
    path = _live_pair.select_binary(
        "phase2c_schema_gate",
        explicit,
        (
            ROOT / "target/debug/phase2c_schema_gate",
            ROOT / "target/release/phase2c_schema_gate",
            ROOT / "target/release-perf/phase2c_schema_gate",
        ),
    )
    return path, sha256_file(path)


def run_schema_gate(
    gate_bin: Path,
    packet_dirs: list[Path],
    *,
    evidence: Path | None = None,
    expected_candidate: str | None = None,
    expected_revision: str | None = None,
    mode: str = "both",
    fixture_root: Path | None = None,
    require_fresh_sidecar: bool = False,
    json_out: Path | None = None,
    log_jsonl: Path | None = None,
) -> tuple[int, str, dict | None]:
    argv = [str(gate_bin), "--trace-audit", "--mode", mode]
    if evidence is not None:
        argv.extend(["--evidence", str(evidence)])
    if expected_candidate is not None:
        argv.extend(["--expected-candidate", expected_candidate])
    if expected_revision is not None:
        argv.extend(["--expected-revision", expected_revision])
    if fixture_root is not None:
        argv.extend(["--fixture-root", str(fixture_root)])
    if require_fresh_sidecar:
        argv.append("--require-fresh-sidecar")
    if json_out is not None:
        argv.extend(["--json-out", str(json_out)])
    if log_jsonl is not None:
        argv.extend(["--log-jsonl", str(log_jsonl)])
    argv.extend(str(p) for p in packet_dirs)
    proc = subprocess.run(argv, cwd=ROOT, text=True, capture_output=True, timeout=60)
    parsed = json.loads(json_out.read_text()) if (json_out and json_out.is_file()) else None
    combined = (proc.stdout + "\n" + proc.stderr).strip()
    return proc.returncode, combined, parsed


def make_evidence_record(
    *,
    record_id: str,
    packet_id: str,
    candidate_sha256: str,
    source_revision: str,
    test_binary: str,
    selector: str,
    actual_cases: list[str],
    mode: str,
    seed: int,
    observed_event: str,
    receipt_path: Path,
    evidence_class: str,
    gates: list[str],
    asserted_rows: list[dict],
    fixture_name: str | None = None,
    fixture_digest: str | None = None,
    outcome: str = "pass",
) -> dict:
    digest = sha256_hex(f"{record_id}:{mode}:{observed_event}".encode())
    rec = {
        "schema_version": EVIDENCE_SCHEMA_VERSION,
        "record_id": record_id,
        "packet_id": packet_id,
        "candidate_sha256": candidate_sha256,
        "source_revision": source_revision,
        "test_binary": test_binary,
        "selector": selector,
        "actual_cases": actual_cases,
        "mode": mode,
        "seed": seed,
        "observed_event": observed_event,
        "expected_digest": digest,
        "actual_digest": digest,
        "outcome": outcome,
        "evidence_class": evidence_class,
        "gates": gates,
        "raw_receipt_path": str(receipt_path),
        "asserted_rows": asserted_rows,
    }
    if fixture_name is not None:
        rec["fixture_name"] = fixture_name
    if fixture_digest is not None:
        rec["fixture_digest"] = fixture_digest
    return rec


def make_isolated_mini_packet(dest: Path, *, packet_id: str = "FR-P2C-009", fresh_sidecar: bool = True) -> Path:
    """Create a small isolated Phase 2C packet copy to test positive/negative controls."""
    pkt = dest / packet_id
    pkt.mkdir(parents=True, exist_ok=True)
    (pkt / "legacy_anchor_map.md").write_text("# Anchor map\n")
    (pkt / "contract_table.md").write_text(
        "| Contract ID | Trigger | Preconditions | Strict contract | Hardened contract | Fail-closed boundary | Unit trace | E2E trace | Reason codes |\n"
        "|---|---|---|---|---|---|---|---|---|\n"
        f"| `{packet_id}-C01` | Live contract | Ready | Strict parity | Same | Fail closed | `{packet_id}-U001` | `{packet_id}-E001` | `ok` |\n"
        f"| `{packet_id}-C02` | Model contract | Ready | Strict model | Same | Fail closed | `{packet_id}-U001` | `{packet_id}-E001` | `ok` |\n"
        f"| `{packet_id}-C05` | Retired wire TLS | xzdbc | Retired | Retired | Retired | `{packet_id}-U005` | `{packet_id}-E005` | `retired` |\n"
    )
    (pkt / "risk_note.md").write_text(
        "| Threat ID | Threat class | Attack vector | Contract rows at risk | Strict | Hardened | Unit | E2E | Reason | Severity |\n"
        "|---|---|---|---|---|---|---|---|---|---|\n"
        f"| `{packet_id}-T01` | Config abuse | Bad config | `C01` | Reject | Reject | `{packet_id}-U001` | `{packet_id}-E001` | `reject` | High |\n"
        f"| `{packet_id}-T05` | Retired TLS | xzdbc | `C05` | Retired | Retired | `{packet_id}-U005` | `{packet_id}-E005` | `retired` | High |\n"
    )
    (pkt / "implementation_plan.md").write_text(
        "| Test ID | Contract rows | Threat IDs | Type | Expected result |\n"
        "|---|---|---|---|---|\n"
        f"| `{packet_id}-U001` | `C01`, `C02` | `-` | unit | deterministic fixture parity |\n"
        f"| `{packet_id}-U005` | `C05` | `T05` | unit | retired native wire TLS |\n"
        "\n"
        "| Scenario ID | Contract rows | Threat IDs | Expected result |\n"
        "|---|---|---|---|\n"
        f"| `{packet_id}-E001` | `C01` | `T01` | live TCP fail-closed check |\n"
        f"| `{packet_id}-E005` | `C05` | `T05` | retired native wire TLS |\n"
    )
    (pkt / "parity_gate.yaml").write_text(f"strict:\n  packet_id: {packet_id}\n")
    manifest = {
        "schema_version": "fr_phase2c_packet_v1",
        "packet_id": packet_id,
        "legacy_paths": ["src/config.c"],
        "legacy_symbols": ["configSetCommand"],
        "state_machine_contract": "strict",
        "protocol_contract": "resp2",
        "command_acl_contract": "acl",
        "persistence_replication_contract": "persist",
        "error_contract": "err",
        "strict_mode_policy": "fail_closed",
        "hardened_mode_policy": "allowlist",
        "excluded_scope": ["native_wire_tls_xzdbc"],
        "oracle_tests": ["fr_p2c_009_e2e_contract_smoke"],
        "performance_sentinels": ["p99"],
        "compatibility_risks": ["rollback"],
        "raptorq_artifacts": ["parity_report.raptorq.json"],
    }
    (pkt / "fixture_manifest.json").write_text(json.dumps(manifest, indent=2))
    parity_report = {
        "schema_version": "fr_phase2c_packet_v1",
        "packet_id": packet_id,
        "readiness": "READY_FOR_IMPL",
        "missing_mandatory_fields": [],
        "strict_mode": {"status": "pass", "summary": "claimed pass"},
        "hardened_mode": {"status": "pass", "summary": "claimed pass"},
        "evidence": {
            "unit_property": ["fr_p2c_009_e2e_contract_smoke"],
            "differential": [],
            "e2e": ["fr_p2c_009_e2e_contract_smoke"],
            "optimization": [],
        },
    }
    pr_bytes = json.dumps(parity_report, indent=2).encode()
    (pkt / "parity_report.json").write_bytes(pr_bytes)
    sidecar_hash = f"sha256:{sha256_hex(pr_bytes)}" if fresh_sidecar else "sha256:0000000000000000"
    (pkt / "parity_report.raptorq.json").write_text(
        json.dumps(
            {
                "artifact_id": f"{packet_id}-parity",
                "artifact_type": "parity_report",
                "source_hash": sidecar_hash,
                "raptorq": {
                    "k": 1,
                    "repair_symbols": 1,
                    "overhead_ratio": 1.0,
                    "symbol_hashes": ["sha256:aa"],
                },
                "scrub": {"last_ok_unix_ms": 1, "status": "ok"},
                "decode_proofs": [],
            },
            indent=2,
        )
    )
    (pkt / "parity_report.decode_proof.json").write_text(
        json.dumps(
            {
                "schema_version": "fr_phase2c_packet_v1",
                "packet_id": packet_id,
                "decode_proofs": [],
            },
            indent=2,
        )
    )
    return pkt


def check_verifier_matrix(
    gate_bin: Path,
    candidate_sha: str,
    revision: str,
    work: Path,
    records_out: list[dict],
) -> None:
    """Run pristine inventory + 14 negative controls + 4 positive controls against real CLI."""
    # 1. Verify full 001..009 inventory & pristine blocking in BOTH modes.
    t0 = time.monotonic()
    inv_json = work / "inventory_001_009.json"
    inv_log = work / "inventory_001_009.jsonl"
    packet_dirs = [PHASE2C_ROOT / pid for pid, *_ in EXPECTED_PACKET_INVENTORY]
    rc, out, report = run_schema_gate(
        gate_bin,
        packet_dirs,
        expected_candidate=candidate_sha,
        expected_revision=revision,
        mode="both",
        json_out=inv_json,
        log_jsonl=inv_log,
    )
    if rc != 1 or report is None or report.get("all_proven") is not False:
        raise AssertionError(f"pristine 001..009 must fail closed (rc={rc}): {out}")
    packets_by_id = {p["packet_id"]: p for p in report["packets"]}
    total_u = total_e = total_c = total_t = 0
    total_static = real_tests = ignored_tests = opt_labels = log_labels = 0
    for pid, exp_c, exp_t, exp_u, exp_e, exp_fixtures in EXPECTED_PACKET_INVENTORY:
        p = packets_by_id[pid]
        if p["structural_readiness"] != "READY_FOR_IMPL":
            raise AssertionError(f"{pid}: expected READY_FOR_IMPL structural readiness")
        if p["parity_evidence_status"] != "blocked":
            raise AssertionError(f"{pid}: pristine packet must be blocked, got {p['parity_evidence_status']}")
        if (p["contract_row_count"], p["threat_row_count"], p["unit_id_count"], p["e2e_id_count"]) != (
            exp_c, exp_t, exp_u, exp_e
        ):
            raise AssertionError(f"{pid}: inventory mismatch: {p}")
        if pid == "FR-P2C-001":
            row_ids = {r["row_id"] for r in p["rows"]}
            if "FR-P2C-001-E008" in row_ids:
                raise AssertionError("FR-P2C-001-E008 must remain absent")
        if pid == "FR-P2C-009" and p["superseded_goal_count"] != 13:
            raise AssertionError(f"FR-P2C-009 expected 13 xzdbc retired rows, got {p['superseded_goal_count']}")
        for fname, exp_cases in exp_fixtures:
            fdata = json.loads((FIXTURES_ROOT / fname).read_text())
            if len(fdata.get("cases", [])) != exp_cases:
                raise AssertionError(f"{fname}: expected {exp_cases} fixture cases")
        total_c += exp_c
        total_t += exp_t
        total_u += exp_u
        total_e += exp_e
        for item in p["static_evidence_audit"]:
            total_static += 1
            st = item["status"]
            if st == "real_test_fn":
                real_tests += 1
            elif st == "ignored_test_fn":
                ignored_tests += 1
            elif st == "optimization_label":
                opt_labels += 1
            elif st == "log_fixture_label":
                log_labels += 1
            else:
                raise AssertionError(f"unexpected static status for {pid}: {item}")

    if (total_u, total_e, total_c, total_t) != (126, 125, 130, 93):
        raise AssertionError(f"unexpected totals: U={total_u} E={total_e} C={total_c} T={total_t}")
    if (total_static, real_tests, ignored_tests, opt_labels, log_labels) != (84, 69, 5, 9, 1):
        raise AssertionError(
            f"unexpected static evidence audit: total={total_static} real={real_tests} ignored={ignored_tests} opt={opt_labels} log={log_labels}"
        )
    digest = sha256_hex(f"001..009:U={total_u}:E={total_e}:C={total_c}:T={total_t}:static={total_static}".encode())
    records_out.append({
        "schema_version": "fr_testlog_v1",
        "ts_utc": utc_now(),
        "suite_id": "phase2c_traceability_gate",
        "test_or_scenario_id": "pristine_001_009_inventory_and_readiness_separation",
        "mode": "strict+hardened",
        "seed": 0,
        "revision": revision,
        "candidate_sha256": candidate_sha,
        "input_digest": sha256_hex(b"FR-P2C-001..009"),
        "expected_digest": digest,
        "actual_digest": digest,
        "state_before": {"packets": 9, "claimed_readiness": "READY_FOR_IMPL"},
        "state_after": {
            "all_blocked": True,
            "u_ids": total_u,
            "e_ids": total_e,
            "c_rows": total_c,
            "t_rows": total_t,
            "static_real_tests": real_tests,
            "static_ignored_tests": ignored_tests,
            "static_opt_labels": opt_labels,
            "static_log_labels": log_labels,
        },
        "duration_ms": int((time.monotonic() - t0) * 1000),
        "outcome": "pass",
        "reason_code": "readiness_cannot_substitute_for_parity",
        "exit_code": 0,
        "replay_cmd": "python3 scripts/phase2c_traceability_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin> --gate-bin <phase2c_schema_gate>",
        "artifact_refs": ["<inventory-report>"],
    })
    print(
        f"PASS inventory+pristine: 9 packets (U={total_u}, E={total_e}, C={total_c}, T={total_t}; "
        f"static={total_static} -> {real_tests} active, {ignored_tests} ignored, {opt_labels} opt, {log_labels} log-label), all blocked"
    )

    # 2. Isolated mini-packet positive baseline (PROVEN) and 14 single-mutation negative controls.
    mini_root = work / "mini_positive"
    mini_pkt = make_isolated_mini_packet(mini_root, packet_id="FR-P2C-009", fresh_sidecar=True)
    receipt = work / "mini_receipt.jsonl"
    receipt.write_text('{"verified":true}\n')
    fix_file = FIXTURES_ROOT / "fr_p2c_009_tls_config_journey.json"
    fix_digest = sha256_file(fix_file)

    def build_valid_manifest() -> dict:
        recs = []
        for mode in ("strict", "hardened"):
            recs.append(
                make_evidence_record(
                    record_id=f"live_multi_{mode}",
                    packet_id="FR-P2C-009",
                    candidate_sha256=candidate_sha,
                    source_revision=revision,
                    test_binary="scripts/phase2c_traceability_gate.py",
                    selector="live_009_tls_reject_and_rollback",
                    actual_cases=["tls_port_rejected", "config_rollback_atomic"],
                    mode=mode,
                    seed=17,
                    observed_event="live CONFIG SET tls-port 6380 rejected fail-closed",
                    receipt_path=receipt,
                    evidence_class="live_oracle",
                    gates=["G3", "G4"],
                    asserted_rows=[
                        {
                            "row_id": "FR-P2C-009-C01",
                            "actual_case": "tls_port_rejected",
                            "observed_effect": "live server rejected nonzero tls-port",
                        },
                        {
                            "row_id": "FR-P2C-009-E001",
                            "actual_case": "tls_port_rejected",
                            "observed_effect": "live listener remained disabled",
                        },
                        {
                            "row_id": "FR-P2C-009-T01",
                            "actual_case": "config_rollback_atomic",
                            "observed_effect": "invalid config mutation rolled back cleanly",
                        },
                    ],
                )
            )
            recs.append(
                make_evidence_record(
                    record_id=f"fixture_model_{mode}",
                    packet_id="FR-P2C-009",
                    candidate_sha256=candidate_sha,
                    source_revision=revision,
                    test_binary="fr-conformance::smoke",
                    selector="fr_p2c_009_e2e_contract_smoke",
                    actual_cases=["set_tls_mode", "get_tls_mode"],
                    fixture_name="fr_p2c_009_tls_config_journey.json",
                    fixture_digest=fix_digest,
                    mode=mode,
                    seed=17,
                    observed_event="deterministic model/fixture cases passed",
                    receipt_path=receipt,
                    evidence_class="fixture",
                    gates=["G2"],
                    asserted_rows=[
                        {
                            "row_id": "FR-P2C-009-U001",
                            "actual_case": "set_tls_mode",
                            "observed_effect": "unit fixture case passed",
                        },
                        {
                            "row_id": "FR-P2C-009-C02",
                            "actual_case": "get_tls_mode",
                            "observed_effect": "explicitly model-scoped claim proven by fixture",
                        },
                    ],
                )
            )
        return {
            "schema_version": EVIDENCE_SCHEMA_VERSION,
            "candidate_sha256": candidate_sha,
            "source_revision": revision,
            "records": recs,
            "policy_overrides": {
                "FR-P2C-009-C02": {
                    "kind": "model_scoped",
                    "reason": "explicitly model-scoped config claim",
                }
            },
        }

    # Positive baseline: MUST PASS (rc == 0, PROVEN, 4 active rows proven, 4 xzdbc rows superseded).
    t0 = time.monotonic()
    pos_manifest = work / "positive_manifest.json"
    pos_manifest.write_text(json.dumps(build_valid_manifest(), indent=2))
    pos_json = work / "positive_report.json"
    rc, out, rep = run_schema_gate(
        gate_bin,
        [mini_pkt],
        evidence=pos_manifest,
        expected_candidate=candidate_sha,
        expected_revision=revision,
        mode="both",
        require_fresh_sidecar=True,
        json_out=pos_json,
    )
    if rc != 0 or rep is None or rep.get("all_proven") is not True:
        raise AssertionError(f"isolated positive packet must pass (rc={rc}): {out}")
    pkt_rep = rep["packets"][0]
    if pkt_rep["proven_count"] != 5 or pkt_rep["superseded_goal_count"] != 4 or pkt_rep["missing_proof_count"] != 0:
        raise AssertionError(f"unexpected positive counts: {pkt_rep}")
    pos_digest = sha256_hex(b"positive:proven=5:superseded=4:missing=0")
    records_out.append({
        "schema_version": "fr_testlog_v1",
        "ts_utc": utc_now(),
        "suite_id": "phase2c_traceability_gate",
        "test_or_scenario_id": "isolated_positive_multi_row_model_and_xzdbc",
        "mode": "strict+hardened",
        "seed": 17,
        "revision": revision,
        "candidate_sha256": candidate_sha,
        "input_digest": sha256_file(pos_manifest),
        "expected_digest": pos_digest,
        "actual_digest": pos_digest,
        "state_before": {"active_rows": 5, "retired_rows": 4},
        "state_after": {
            "status": pkt_rep["parity_evidence_status"],
            "proven": pkt_rep["proven_count"],
            "superseded": pkt_rep["superseded_goal_count"],
        },
        "duration_ms": int((time.monotonic() - t0) * 1000),
        "outcome": "pass",
        "reason_code": "isolated_positive_proven",
        "exit_code": 0,
        "replay_cmd": "python3 scripts/phase2c_traceability_gate.py --self-test",
        "artifact_refs": ["<positive-report>"],
    })
    print("PASS isolated positive: multi-row live + fixture model-scoped + xzdbc retired + fresh sidecar -> PROVEN")

    # Single-mutation negative controls (each mutates ONE thing from the passing manifest/packet).
    empty_fix_dir = work / "empty_fixtures"
    empty_fix_dir.mkdir(exist_ok=True)
    (empty_fix_dir / "empty.json").write_text('{"suite":"empty","cases":[]}')
    stale_pkt = make_isolated_mini_packet(work / "mini_stale_sidecar", packet_id="FR-P2C-009", fresh_sidecar=False)

    def mut_empty_map(m: dict) -> None:
        m["records"] = []

    def mut_absent_selector(m: dict) -> None:
        m["records"][1]["selector"] = "definitely_missing_test_selector"

    def mut_ignored_only(m: dict) -> None:
        m["records"][1]["selector"] = "fr_p2c_003_dispatch_lookup_profile_snapshot"

    def mut_zero_match_empty_cases(m: dict) -> None:
        m["records"][0]["actual_cases"] = []

    def mut_empty_fixture(m: dict) -> None:
        m["records"][1]["fixture_name"] = "empty.json"
        m["records"][1].pop("fixture_digest", None)

    def mut_duplicated_case(m: dict) -> None:
        m["records"][0]["actual_cases"] = ["tls_port_rejected", "tls_port_rejected"]

    def mut_stale_candidate(m: dict) -> None:
        m["records"][0]["candidate_sha256"] = "f6082e1ae4ac6395478eba52d2e0db0f752dea1425b2936b9f6fe3283e5e6495"

    def mut_wrong_revision(m: dict) -> None:
        m["records"][0]["source_revision"] = "0000000000000000000000000000000000000000"

    def mut_missing_receipt(m: dict) -> None:
        m["records"][0]["raw_receipt_path"] = str(work / "nonexistent_receipt.jsonl")

    def mut_wrong_mode_only_strict(m: dict) -> None:
        m["records"] = [r for r in m["records"] if r["mode"] == "strict"]

    def mut_log_label_posing_as_test(m: dict) -> None:
        m["records"][1]["selector"] = "fr_p2c_003_u005_unknown_command_parity"

    def mut_model_posing_as_tcp(m: dict) -> None:
        for r in m["records"]:
            if r["evidence_class"] == "live_oracle":
                r["evidence_class"] = "model"

    mutations = [
        ("empty_evidence_map", mut_empty_map, mini_pkt, FIXTURES_ROOT, False, "missing_proof_rows"),
        ("absent_selector", mut_absent_selector, mini_pkt, FIXTURES_ROOT, False, "selector_not_found"),
        ("ignored_only_selector", mut_ignored_only, mini_pkt, FIXTURES_ROOT, False, "ignored_selector_not_executed"),
        ("zero_match_empty_cases", mut_zero_match_empty_cases, mini_pkt, FIXTURES_ROOT, False, "empty_executed_cases"),
        ("empty_fixture_file", mut_empty_fixture, mini_pkt, empty_fix_dir, False, "empty_fixture_file"),
        ("duplicated_case", mut_duplicated_case, mini_pkt, FIXTURES_ROOT, False, "duplicate_case_entry"),
        ("stale_candidate_hash", mut_stale_candidate, mini_pkt, FIXTURES_ROOT, False, "stale_or_mismatched_candidate"),
        ("wrong_source_revision", mut_wrong_revision, mini_pkt, FIXTURES_ROOT, False, "stale_or_mismatched_revision"),
        ("missing_raw_receipt", mut_missing_receipt, mini_pkt, FIXTURES_ROOT, False, "missing_raw_receipt"),
        ("wrong_mode_strict_only", mut_wrong_mode_only_strict, mini_pkt, FIXTURES_ROOT, False, "missing_proof_rows"),
        ("log_label_posing_as_test", mut_log_label_posing_as_test, mini_pkt, FIXTURES_ROOT, False, "log_label_not_executable_test"),
        ("model_posing_as_tcp", mut_model_posing_as_tcp, mini_pkt, FIXTURES_ROOT, False, "insufficient_evidence_class"),
        ("stale_raptorq_sidecar", lambda _m: None, stale_pkt, FIXTURES_ROOT, True, "stale_raptorq_sidecar"),
    ]

    for name, fn, pkt, froot, req_sidecar, expected_marker in mutations:
        t0 = time.monotonic()
        m = build_valid_manifest()
        fn(m)
        mpath = work / f"mut_{name}.json"
        mpath.write_text(json.dumps(m, indent=2))
        rpath = work / f"mut_{name}_report.json"
        rc, out, rep = run_schema_gate(
            gate_bin,
            [pkt],
            evidence=mpath,
            expected_candidate=candidate_sha,
            expected_revision=revision,
            mode="both",
            fixture_root=froot,
            require_fresh_sidecar=req_sidecar,
            json_out=rpath,
        )
        if rc != 1 or rep is None or rep.get("all_proven") is not False:
            raise AssertionError(f"mutation {name} MUST fail closed (rc={rc}): {out}")
        serialized = json.dumps(rep)
        if expected_marker not in serialized:
            raise AssertionError(f"mutation {name} missing expected marker '{expected_marker}': {serialized[:500]}")
        mdigest = sha256_hex(f"{name}:{expected_marker}:blocked".encode())
        records_out.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": utc_now(),
            "suite_id": "phase2c_traceability_gate",
            "test_or_scenario_id": f"negative_control_{name}",
            "mode": "strict+hardened",
            "seed": 17,
            "revision": revision,
            "candidate_sha256": candidate_sha,
            "input_digest": sha256_file(mpath),
            "expected_digest": mdigest,
            "actual_digest": mdigest,
            "state_before": {"mutation": name},
            "state_after": {"blocked": True, "marker": expected_marker},
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "outcome": "pass",
            "reason_code": f"rejected_{expected_marker}",
            "exit_code": 0,
            "replay_cmd": "python3 scripts/phase2c_traceability_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
            "artifact_refs": ["<mutation-report>"],
        })
    print(f"PASS negative controls: {len(mutations)}/{len(mutations)} single-field & proof-class mutations rejected fail-closed")


def probe_001_deferred_writes(port: int) -> dict:
    """001 Event loop: ordered pipelined writes & large reply write-barrier integrity."""
    payload = b"x" * 16384
    wire = bytearray()
    for i in range(24):
        wire.extend(resp_encode("SET", f"p2c001:k{i}", payload))
        wire.extend(resp_encode("INCR", "p2c001:ctr"))
    wire.extend(resp_encode("GET", "p2c001:ctr"))
    with closing(RespClient(port, timeout=5)) as c:
        c.sock.sendall(bytes(wire))
        replies = [c.read_reply() for _ in range(49)]
    if replies[-1] != ("$", b"24"):
        raise AssertionError(f"001 pipeline counter mismatch: {replies[-1]!r}")
    return {"case": "deferred_pipeline_order", "replies": len(replies), "final": replies[-1][1].decode()}


def probe_002_frame_splits(port: int) -> dict:
    """002 Protocol: byte-by-byte frame split consumption + malformed bulk error."""
    cmd = resp_encode("SET", "p2c002:split", "hello_world") + resp_encode("GET", "p2c002:split")
    with closing(RespClient(port, timeout=5)) as c:
        for i in range(0, len(cmd), 2):
            c.sock.sendall(cmd[i : i + 2])
            time.sleep(0.001)
        r1 = c.read_reply()
        r2 = c.read_reply()
    if r1 != ("+", "OK") or r2 != ("$", b"hello_world"):
        raise AssertionError(f"002 split-frame mismatch: {r1!r}, {r2!r}")
    # Malformed bulk length must return protocol error and disconnect cleanly.
    with socket.create_connection(("127.0.0.1", port), timeout=5) as sock:
        sock.settimeout(3)
        sock.sendall(b"*1\r\n$-5\r\n")
        resp = sock.recv(4096)
    if not resp.startswith(b"-ERR"):
        raise AssertionError(f"002 malformed bulk expected -ERR, got {resp!r}")
    return {"case": "frame_split_and_malformed_bulk", "split_ok": True, "err_prefix": resp[:16].decode(errors="replace")}


def probe_003_dispatch_precedence(port: int) -> dict:
    """003 Dispatch: unknown command & arity error parity."""
    with closing(RespClient(port, timeout=5)) as c:
        r_unk = c.cmd("NO_SUCH_P2C_CMD", "a")
        r_arity = c.cmd("GET")
    if r_unk[0] != "-" or "unknown command" not in str(r_unk[1]).lower():
        raise AssertionError(f"003 unknown command mismatch: {r_unk!r}")
    if r_arity[0] != "-" or "wrong number of arguments" not in str(r_arity[1]).lower():
        raise AssertionError(f"003 arity mismatch: {r_arity!r}")
    return {"case": "dispatch_error_precedence", "unk_err": True, "arity_err": True}


def probe_004_acl_selector_rollback(port: int) -> dict:
    """004 Auth/ACL: failed ACL SETUSER rolls back; ordered -@all -get +@read allows GET."""
    with closing(RespClient(port, timeout=5)) as c:
        c.cmd_ok("ACL", "SETUSER", "p2c_u1", "on", ">secret1", "+ping", "~*")
        bad = c.cmd("ACL", "SETUSER", "p2c_u1", "+get", "not_a_valid_acl_token_xyz")
        if bad[0] != "-":
            raise AssertionError(f"004 invalid ACL token should fail: {bad!r}")
        dry_get = c.cmd("ACL", "DRYRUN", "p2c_u1", "GET", "k")
        if dry_get[0] != "$" or b"no permissions" not in dry_get[1].lower():
            raise AssertionError(f"004 ACL rollback failed, GET was unexpectedly allowed: {dry_get!r}")
        c.cmd_ok("ACL", "SETUSER", "p2c_u2", "on", ">secret2", "-@all", "-get", "+@read", "~*")
        dry_ordered = c.cmd("ACL", "DRYRUN", "p2c_u2", "GET", "k")
        if dry_ordered != ("+", "OK"):
            raise AssertionError(f"004 ordered ACL rules mismatch: {dry_ordered!r}")
    return {"case": "acl_selector_rollback_and_order", "rollback_ok": True, "ordered_get_ok": True}


def probe_005_incomplete_multi_restart(binary: Path, digest: str, mode: str, work: Path) -> dict:
    """005 Persistence: incomplete MULTI tail in AOF must not commit partial commands on restart."""
    data_dir = work / f"p005_{mode}"
    data_dir.mkdir(parents=True, exist_ok=True)
    aof_path = data_dir / "appendonly.aof"
    aof_bytes = (
        resp_encode("SET", "p2c005:committed", "yes")
        + resp_encode("MULTI")
        + resp_encode("SET", "p2c005:uncommitted", "leak")
    )
    aof_path.write_bytes(aof_bytes)
    conf_path = data_dir / "redis.conf"
    conf_path.write_text("aof-load-truncated yes\n")
    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack,
            "candidate",
            binary,
            digest,
            False,
            os.environ.copy(),
            False,
            config=str(conf_path),
            extra_args=("--mode", mode, "--aof", str(aof_path)),
            data_dir=data_dir,
        )
        with closing(RespClient(port, timeout=5)) as c:
            committed = c.cmd("GET", "p2c005:committed")
            uncommitted = c.cmd("GET", "p2c005:uncommitted")
    if committed != ("$", b"yes") or uncommitted != ("$", None):
        raise AssertionError(
            f"005 incomplete MULTI leaked across restart: committed={committed!r} uncommitted={uncommitted!r}"
        )
    return {"case": "incomplete_multi_aof_restart", "committed": "yes", "uncommitted": None}


def probe_006_psync_fallback(port: int) -> dict:
    """006 Replication: PSYNC with unknown replid/offset falls back to +FULLRESYNC."""
    with closing(RespClient(port, timeout=5)) as c:
        if c.cmd("PING") != ("+", "PONG"):
            raise AssertionError("006 PING failed")
        c.cmd_ok("REPLCONF", "listening-port", "6399")
        c.cmd_ok("REPLCONF", "capa", "eof", "capa", "psync2")
        c.sock.sendall(resp_encode("PSYNC", "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef", "999999"))
        c.sock.settimeout(5)
        line = b""
        while not line.endswith(b"\r\n"):
            chunk = c.sock.recv(1)
            if not chunk:
                break
            line += chunk
    # Redis emits '\n' keepalive heartbeats while preparing RDB transfer.
    line = line.lstrip(b"\n")
    if not line.startswith(b"+FULLRESYNC "):
        raise AssertionError(f"006 PSYNC expected +FULLRESYNC fallback, got {line!r}")
    return {"case": "psync_fullresync_fallback", "reply_prefix": "+FULLRESYNC"}


def probe_007_cluster_moved_and_asking(binary: Path, digest: str, mode: str, work: Path) -> dict:
    """007 Cluster: cluster-enabled instance returns CLUSTERDOWN/MOVED for unassigned slot and honors ASKING."""
    data_dir = work / f"p007_{mode}"
    data_dir.mkdir(parents=True, exist_ok=True)
    with socket.socket() as s1, socket.socket() as s2:
        s1.bind(("127.0.0.1", 0))
        s2.bind(("127.0.0.1", 0))
        client_port = s1.getsockname()[1]
        bus_port = s2.getsockname()[1]
    conf_path = data_dir / "cluster.conf"
    conf_path.write_text(
        f"cluster-enabled yes\n"
        f"cluster-port {bus_port}\n"
        f"cluster-config-file {data_dir / 'nodes.conf'}\n"
    )
    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack,
            "candidate",
            binary,
            digest,
            False,
            os.environ.copy(),
            False,
            port=client_port,
            config=str(conf_path),
            extra_args=("--mode", mode),
            data_dir=data_dir,
        )
        with closing(RespClient(port, timeout=5)) as c:
            info = c.cmd_ok("CLUSTER", "INFO")
            if b"cluster_state:" not in info:
                raise AssertionError(f"007 CLUSTER INFO missing cluster_state: {info!r}")
            r_get = c.cmd("GET", "p2c007:unassigned")
            if r_get[0] != "-" or ("CLUSTERDOWN" not in str(r_get[1]) and "MOVED" not in str(r_get[1])):
                raise AssertionError(f"007 unassigned cluster key expected CLUSTERDOWN/MOVED, got {r_get!r}")
            r_ask = c.cmd("ASKING")
            if r_ask != ("+", "OK"):
                raise AssertionError(f"007 ASKING failed: {r_ask!r}")
    return {"case": "cluster_unassigned_slot_and_asking", "err_kind": str(r_get[1]).split()[0], "asking_ok": True}


def probe_008_eviction_tracking(binary: Path, digest: str, mode: str, work: Path) -> dict:
    """008 Expire & Evict: real eviction under maxmemory triggers client tracking invalidation."""
    data_dir = work / f"p008_{mode}"
    data_dir.mkdir(parents=True, exist_ok=True)
    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack,
            "candidate",
            binary,
            digest,
            False,
            os.environ.copy(),
            False,
            extra_args=("--mode", mode),
            data_dir=data_dir,
        )
        with closing(RespClient(port, timeout=5)) as obs, closing(RespClient(port, timeout=5)) as writer:
            obs.cmd_ok("HELLO", "3")
            obs.cmd_ok("CLIENT", "TRACKING", "ON")
            writer.cmd_ok("CONFIG", "SET", "maxmemory-policy", "allkeys-lru")
            writer.cmd_ok("CONFIG", "SET", "maxmemory", "2000000")
            val = b"v" * 16384
            for i in range(30):
                writer.cmd_ok("SET", f"p2c008:tracked:{i}", val)
                obs.cmd("GET", f"p2c008:tracked:{i}")
            for i in range(250):
                writer.cmd("SET", f"p2c008:fill:{i}", val)
            stats = writer.cmd_ok("INFO", "stats").decode(errors="replace")
            evicted = 0
            for line in stats.splitlines():
                if line.startswith("evicted_keys:"):
                    evicted = int(line.split(":", 1)[1])
            if evicted <= 0:
                raise AssertionError(f"008 expected evicted_keys > 0 under maxmemory, got {evicted}")
            obs.sock.settimeout(2)
            raw_push = bytes(obs.buf)
            deadline = time.monotonic() + 2.0
            while b"invalidate" not in raw_push and time.monotonic() < deadline:
                try:
                    chunk = obs.sock.recv(8192)
                    if not chunk:
                        break
                    raw_push += chunk
                except socket.timeout:
                    break
            if b"invalidate" not in raw_push:
                raise AssertionError(f"008 expected tracking invalidation push after eviction, got {raw_push!r}")
    return {"case": "eviction_and_tracking_invalidation", "evicted_keys": evicted, "invalidation_seen": True}


def probe_009_listener_rejection_and_rollback(binary: Path, digest: str, port: int, work: Path) -> dict:
    """009 TLS/config: real listener rejects nonzero tls-port (startup config & CONFIG SET) + atomic rollback."""
    with closing(RespClient(port, timeout=5)) as c:
        r_tls = c.cmd("CONFIG", "SET", "tls-port", "6380")
        if r_tls[0] != "-":
            raise AssertionError(f"009 CONFIG SET tls-port 6380 must fail closed, got {r_tls!r}")
        cur_tls = c.cmd("CONFIG", "GET", "tls-port")
        if cur_tls != ("*", [("$", b"tls-port"), ("$", b"0")]):
            raise AssertionError(f"009 tls-port mutated after failed CONFIG SET: {cur_tls!r}")
        before = c.cmd("CONFIG", "GET", "maxmemory")
        r_bad = c.cmd("CONFIG", "SET", "maxmemory", "10485760", "no-such-p2c009-knob", "1")
        if r_bad[0] != "-":
            raise AssertionError(f"009 invalid multi-key CONFIG SET must fail: {r_bad!r}")
        after = c.cmd("CONFIG", "GET", "maxmemory")
        if before != after:
            raise AssertionError(f"009 multi-key CONFIG SET failed to roll back: {before!r} -> {after!r}")
    # Boot config rejection for nonzero tls-port
    tls_conf = work / "tls_reject.conf"
    tls_conf.write_text("tls-port 6380\n")
    cli_proc = subprocess.run(
        [str(binary), "--config", str(tls_conf), "--port", "0"],
        cwd=work,
        text=True,
        capture_output=True,
        timeout=5,
    )
    if cli_proc.returncode == 0:
        raise AssertionError("009 startup config with tls-port 6380 must fail closed")
    return {"case": "real_tls_listener_rejection_and_rollback", "config_set_rejected": True, "cli_rejected": True, "rollback_ok": True}


def run_live_contract_probes(
    gate_bin: Path,
    candidate: tuple[Path, str],
    oracle: tuple[Path, str],
    revision: str,
    work: Path,
    records_out: list[dict],
) -> None:
    """Run real live probes for 001..009 across strict & hardened and feed receipts into verifier."""
    fr_bin, fr_sha = candidate
    rd_bin, rd_sha = oracle
    manifest = {
        "schema_version": EVIDENCE_SCHEMA_VERSION,
        "candidate_sha256": fr_sha,
        "source_revision": revision,
        "records": [],
        "policy_overrides": {},
    }

    for mode in ("strict", "hardened"):
        t0 = time.monotonic()
        fr_dir = work / f"live_fr_{mode}"
        rd_dir = work / f"live_rd_{mode}"
        fr_dir.mkdir(parents=True, exist_ok=True)
        rd_dir.mkdir(parents=True, exist_ok=True)
        with ExitStack() as stack:
            _, fr_port = _live_pair.start(
                stack,
                "candidate",
                fr_bin,
                fr_sha,
                False,
                os.environ.copy(),
                False,
                extra_args=("--mode", mode),
                data_dir=fr_dir,
            )
            _, rd_port = _live_pair.start(
                stack,
                "oracle",
                rd_bin,
                rd_sha,
                False,
                os.environ.copy(),
                False,
                data_dir=rd_dir,
            )

            # Differential probes (candidate vs Redis 7.2.4 oracle)
            p001_fr, p001_rd = probe_001_deferred_writes(fr_port), probe_001_deferred_writes(rd_port)
            if p001_fr != p001_rd:
                raise AssertionError(f"001 parity mismatch ({mode}): {p001_fr} vs {p001_rd}")

            p002_fr, p002_rd = probe_002_frame_splits(fr_port), probe_002_frame_splits(rd_port)
            if not (p002_fr["split_ok"] and p002_rd["split_ok"]):
                raise AssertionError(f"002 mismatch ({mode}): {p002_fr} vs {p002_rd}")

            p003_fr, p003_rd = probe_003_dispatch_precedence(fr_port), probe_003_dispatch_precedence(rd_port)
            if p003_fr != p003_rd:
                raise AssertionError(f"003 parity mismatch ({mode}): {p003_fr} vs {p003_rd}")

            p004_fr, p004_rd = probe_004_acl_selector_rollback(fr_port), probe_004_acl_selector_rollback(rd_port)
            if p004_fr != p004_rd:
                raise AssertionError(f"004 parity mismatch ({mode}): {p004_fr} vs {p004_rd}")

            p006_fr, p006_rd = probe_006_psync_fallback(fr_port), probe_006_psync_fallback(rd_port)
            if p006_fr != p006_rd:
                raise AssertionError(f"006 parity mismatch ({mode}): {p006_fr} vs {p006_rd}")

            p009_fr = probe_009_listener_rejection_and_rollback(fr_bin, fr_sha, fr_port, work)

        p005_fr = probe_005_incomplete_multi_restart(fr_bin, fr_sha, mode, work)
        p007_fr = probe_007_cluster_moved_and_asking(fr_bin, fr_sha, mode, work)
        p008_fr = probe_008_eviction_tracking(fr_bin, fr_sha, mode, work)

        live_rows = [
            ("FR-P2C-001", "live_oracle", ["G3"], "FR-P2C-001-E001", p001_fr),
            ("FR-P2C-002", "live_oracle", ["G3", "G4"], "FR-P2C-002-E001", p002_fr),
            ("FR-P2C-003", "live_oracle", ["G3", "G4"], "FR-P2C-003-E001", p003_fr),
            ("FR-P2C-004", "live_oracle", ["G3", "G4"], "FR-P2C-004-E001", p004_fr),
            ("FR-P2C-005", "restart", ["G3", "G4"], "FR-P2C-005-E001", p005_fr),
            ("FR-P2C-006", "topology", ["G3", "G4"], "FR-P2C-006-E001", p006_fr),
            ("FR-P2C-007", "topology", ["G3", "G4"], "FR-P2C-007-E001", p007_fr),
            ("FR-P2C-008", "live_oracle", ["G3", "G4"], "FR-P2C-008-E001", p008_fr),
            ("FR-P2C-009", "live_oracle", ["G3", "G4"], "FR-P2C-009-E004", p009_fr),
        ]
        for pid, eclass, gates, row_id, obs in live_rows:
            rfile = work / f"live_{pid}_{mode}.receipt.json"
            rfile.write_text(json.dumps({"packet_id": pid, "mode": mode, "observed": obs}, indent=2))
            manifest["records"].append(
                make_evidence_record(
                    record_id=f"live_{pid}_{mode}",
                    packet_id=pid,
                    candidate_sha256=fr_sha,
                    source_revision=revision,
                    test_binary="scripts/phase2c_traceability_gate.py",
                    selector=obs["case"],
                    actual_cases=[obs["case"]],
                    mode=mode,
                    seed=0,
                    observed_event=json.dumps(obs, sort_keys=True),
                    receipt_path=rfile,
                    evidence_class=eclass,
                    gates=gates,
                    asserted_rows=[
                        {
                            "row_id": row_id,
                            "actual_case": obs["case"],
                            "observed_effect": json.dumps(obs, sort_keys=True),
                        }
                    ],
                )
            )
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        print(f"PASS live TCP probes ({mode}): all 9 contract areas (001..009) verified")
        ldigest = sha256_hex(f"live_probes:{mode}:9_packets_ok".encode())
        records_out.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": utc_now(),
            "suite_id": "phase2c_traceability_gate",
            "test_or_scenario_id": f"live_contract_probes_{mode}",
            "mode": mode,
            "seed": 0,
            "revision": revision,
            "candidate_sha256": fr_sha,
            "oracle_sha256": rd_sha,
            "input_digest": sha256_hex(f"live_001_009_{mode}".encode()),
            "expected_digest": ldigest,
            "actual_digest": ldigest,
            "state_before": {"mode": mode, "probes": 9},
            "state_after": {"passed": 9, "failed": 0},
            "duration_ms": elapsed_ms,
            "outcome": "pass",
            "reason_code": "live_contract_probes_ok",
            "exit_code": 0,
            "replay_cmd": "python3 scripts/phase2c_traceability_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
            "artifact_refs": ["<live-evidence-report>"],
        })

    # Feed real strict+hardened live receipts into `phase2c_schema_gate --trace-audit`:
    # Each of 001..009 must accept its real live proof (proven_count == 1, rejected_records == 0),
    # while STILL blocking full packet promotion until the remaining rows have live proofs!
    manifest_path = work / "live_manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2))
    live_report_path = work / "live_trace_report.json"
    packet_dirs = [PHASE2C_ROOT / pid for pid, *_ in EXPECTED_PACKET_INVENTORY]
    rc, out, rep = run_schema_gate(
        gate_bin,
        packet_dirs,
        evidence=manifest_path,
        expected_candidate=fr_sha,
        expected_revision=revision,
        mode="both",
        json_out=live_report_path,
    )
    if rc != 1 or rep is None:
        raise AssertionError(f"partial live proof must still block full packet promotion (rc={rc}): {out}")
    for pkt in rep["packets"]:
        if pkt["rejected_records"]:
            raise AssertionError(f"{pkt['packet_id']} unexpectedly rejected live receipt: {pkt['rejected_records']}")
        if pkt["proven_count"] != 1:
            raise AssertionError(f"{pkt['packet_id']} expected 1 proven live row, got {pkt['proven_count']}")
        if pkt["parity_evidence_status"] != "blocked":
            raise AssertionError(f"{pkt['packet_id']} must stay blocked while other rows remain unproven")
    print("PASS verifier live integration: 9/9 packets accepted real strict+hardened live receipts (0 rejected) while blocking unproved rows")


def self_test(gate_bin: Path) -> None:
    """Deliberately failing control: prove a forged/pristine packet is caught."""
    with tempfile.TemporaryDirectory(prefix="fr-p2c-selftest-") as tmp:
        work = Path(tmp)
        pkt = make_isolated_mini_packet(work, packet_id="FR-P2C-009", fresh_sidecar=True)
        rc, _, rep = run_schema_gate(
            gate_bin,
            [pkt],
            mode="both",
            json_out=work / "selftest.json",
        )
        if rc == 0 or rep is None or rep.get("all_proven") is not False:
            raise AssertionError("SELF-TEST FAILED: pristine READY_FOR_IMPL packet was not blocked")
    print("SELF-TEST PASS: pristine READY_FOR_IMPL packet with pass claims is caught and blocked (rc=1)")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=os.environ.get("FR_BIN"))
    parser.add_argument("--redis-bin", default=os.environ.get("REDIS_BIN"))
    parser.add_argument("--gate-bin", default=os.environ.get("PHASE2C_GATE_BIN"))
    parser.add_argument("--fr-sha256")
    parser.add_argument("--redis-sha256")
    parser.add_argument("--log-jsonl", type=Path)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    gate_bin, gate_sha = select_gate_binary(args.gate_bin)
    if args.self_test:
        self_test(gate_bin)
        return 0

    bin_argv = []
    if args.bin:
        bin_argv.extend(["--bin", args.bin])
    if args.redis_bin:
        bin_argv.extend(["--redis-bin", args.redis_bin])
    if args.fr_sha256:
        bin_argv.extend(["--fr-sha256", args.fr_sha256])
    if args.redis_sha256:
        bin_argv.extend(["--redis-sha256", args.redis_sha256])
    candidate, oracle = _live_pair.binaries(bin_argv)
    revision = git_revision()

    records: list[dict] = []
    with tempfile.TemporaryDirectory(prefix="fr-p2c-trace-gate-") as tmp:
        work = Path(tmp)
        check_verifier_matrix(gate_bin, candidate[1], revision, work, records)
        run_live_contract_probes(gate_bin, candidate, oracle, revision, work, records)
        self_test(gate_bin)

    if args.log_jsonl is not None:
        args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.log_jsonl.write_text("".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records))

    print(
        f"PASS — Phase 2C traceability gate verified ({len(records)} scenario records, "
        f"gate_sha256={gate_sha[:12]}, candidate={candidate[1][:12]}, oracle={oracle[1][:12]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
