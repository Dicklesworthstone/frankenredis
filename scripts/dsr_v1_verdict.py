#!/usr/bin/env python3
"""V1 G1-G6 /dsr release qualification verdict assembler, verifier & planted-negative suite.

Implements frankenredis-rc3-7xfds.11 and frankenredis-rc3-7xfds.12:
- Produces and strictly verifies a single machine-readable `/dsr` verdict covering:
  * Provenance: immutable candidate SHA-256, oracle SHA-256, source revision, build profile,
    features, tool versions, and fail-closed remote `rch` discipline (no local fallback).
  * G1: static hygiene, formatting, clippy `-D warnings`, doc/arity truth gates.
  * G2: workspace unit & integration tests (non-zero executed counts, 0 failures).
  * G3: live differential parity against pinned Redis 7.2.4 across all required suites
    (metadata, config defaults, blocking, replication, AOF/RDB, field TTL, Phase 2C trace).
  * G4: property/adversarial/fuzz gate enumerating all 33 targets in `fuzz/Cargo.toml`,
    strictly separating smoke replay from dated sustained fuzzing, AND requiring live TCP
    parser-rejection evidence (distinct from auth-only ledger rows).
  * G5: historical regression gate enforcing peak RSS (distinct from delta RSS), full p99
    family coverage (zero skipped diagnostic lanes), and matched `release-perf` profile,
    kept strictly separate from optional competitive claims.
  * G6: durability & RaptorQ sidecar inventory across all durability classes (baselines,
    fixtures, manifests, release logs, reproduction ledgers, protected snapshots), with
    independent decode proofs outside protected inputs, scrub/recovery proof, and cold
    upgrade verification.
  * Separate External Tcl: pinned Redis 7.2.4 external-mode full suite receipt.
- Includes `--self-test` proving every planted negative is rejected at its intended boundary
  in an isolated temp directory (never touching real release directories), while a clean
  positive verifier control passes and an incomplete real workspace candidate is blocked.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

VERDICT_SCHEMA = "fr_dsr_v1_verdict_v1"
TESTLOG_SCHEMA = "fr_testlog_v1"
REQUIRED_GATES = ("G1", "G2", "G3", "G4", "G5", "G6", "TCL")
RCH_REFUSAL_PATTERNS = (
    "no admissible",
    "refusing local fallback",
    "insufficient_slots",
    "queue_timeout",
    "RCH-E330",
)
REQUIRED_DURABILITY_CLASSES = (
    "baselines",
    "fixtures",
    "manifests",
    "release_logs",
    "reproduction_ledgers",
    "protected_snapshots",
)
REQUIRED_G5_P99_FAMILIES = ("set", "get", "hset", "lpush", "zadd", "mixed")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def git_revision() -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"],
            cwd=str(REPO_ROOT),
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


def discover_fuzz_targets(repo_root: Path = REPO_ROOT) -> list[str]:
    """Parse [[bin]] target names from fuzz/Cargo.toml."""
    cargo_toml = repo_root / "fuzz" / "Cargo.toml"
    if not cargo_toml.is_file():
        return []
    text = cargo_toml.read_text(encoding="utf-8", errors="replace")
    targets: list[str] = []
    in_bin = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped == "[[bin]]":
            in_bin = True
            continue
        if stripped.startswith("[") and stripped != "[[bin]]":
            in_bin = False
            continue
        if in_bin:
            m = re.match(r'^name\s*=\s*"([^"]+)"', stripped)
            if m:
                targets.append(m.group(1))
                in_bin = False
    return targets


def verify_verdict(
    verdict: dict[str, Any],
    *,
    expected_fuzz_targets: list[str],
    base_dir: Path | None = None,
) -> tuple[bool, list[dict[str, str]]]:
    """Validate a G1-G6 + Tcl verdict fail-closed.

    Returns (ok, list_of_{boundary, reason}).
    """
    failures: list[dict[str, str]] = []

    def fail(boundary: str, reason: str) -> None:
        failures.append({"boundary": boundary, "reason": reason})

    if verdict.get("schema_version") != VERDICT_SCHEMA:
        fail("schema", f"expected schema_version={VERDICT_SCHEMA}, got {verdict.get('schema_version')!r}")
        return False, failures

    if verdict.get("mode") == "quick":
        fail("provenance", "quick pass cannot authorize release qualification or publication")

    prov = verdict.get("provenance")
    if not isinstance(prov, dict):
        fail("provenance", "missing provenance block")
        return False, failures

    cand_sha = prov.get("candidate_sha256", "")
    oracle_sha = prov.get("oracle_sha256", "")
    source_rev = prov.get("source_revision", "")
    profile = prov.get("profile", "")
    if not re.fullmatch(r"[0-9a-f]{64}", str(cand_sha)):
        fail("provenance", f"invalid candidate_sha256: {cand_sha!r}")
    if not re.fullmatch(r"[0-9a-f]{64}", str(oracle_sha)):
        fail("provenance", f"invalid oracle_sha256: {oracle_sha!r}")
    if not source_rev or source_rev == "unknown":
        fail("provenance", "missing immutable source_revision")
    if profile != "release-perf":
        fail("provenance", f"qualification requires profile='release-perf', got {profile!r}")
    if not isinstance(prov.get("features"), list):
        fail("provenance", "provenance.features must be a list")
    if not isinstance(prov.get("tools"), dict) or not prov["tools"]:
        fail("provenance", "provenance.tools must record tool versions")

    gates = verdict.get("gates")
    if not isinstance(gates, dict):
        fail("gates", "missing gates dictionary")
        return False, failures

    def check_file_hash(boundary: str, rel_or_abs: str | None, expected_hex: str | None, label: str) -> str | None:
        if not rel_or_abs or not expected_hex:
            fail(boundary, f"missing {label} path or sha256")
            return None
        if not re.fullmatch(r"[0-9a-f]{64}", str(expected_hex)):
            fail(boundary, f"invalid sha256 format for {label}: {expected_hex!r}")
            return None
        if base_dir is not None:
            p = Path(rel_or_abs)
            if not p.is_absolute():
                p = base_dir / p
            if not p.is_file():
                fail(boundary, f"missing referenced file for {label}: {rel_or_abs}")
                return None
            actual = sha256_file(p)
            if actual != expected_hex:
                fail(boundary, f"hash mismatch for {label}: expected {expected_hex[:12]} got {actual[:12]}")
                return None
            return p.read_text(encoding="utf-8", errors="replace")
        return None

    for gname in REQUIRED_GATES:
        g = gates.get(gname)
        if not isinstance(g, dict):
            fail(gname, f"missing required gate report: {gname}")
            continue
        if g.get("status") != "pass":
            fail(gname, f"gate {gname} status is {g.get('status')!r}, expected 'pass'")
        if not isinstance(g.get("argv"), list) or not g["argv"]:
            fail(gname, f"gate {gname} missing non-empty argv")
        if g.get("source_revision") != source_rev:
            fail(
                gname,
                f"source_revision mismatch in {gname}: {g.get('source_revision')!r} != {source_rev!r}",
            )
        if gname in ("G3", "G4", "G5", "G6", "TCL"):
            if g.get("candidate_sha256") != cand_sha:
                fail(
                    gname,
                    f"mixed candidate binary in {gname}: {g.get('candidate_sha256')!r} != {cand_sha!r}",
                )
        if gname in ("G3", "G5", "TCL"):
            if g.get("oracle_sha256") != oracle_sha:
                fail(
                    gname,
                    f"mixed oracle binary in {gname}: {g.get('oracle_sha256')!r} != {oracle_sha!r}",
                )
        check_file_hash(gname, g.get("report_path"), g.get("report_sha256"), f"{gname}.report")
        log_text = check_file_hash(gname, g.get("log_path"), g.get("log_sha256"), f"{gname}.log")
        if gname in ("G1", "G2"):
            if not g.get("remote_rch_enforced"):
                fail(gname, f"{gname} must enforce fail-closed remote rch execution")
            if log_text is not None:
                lower = log_text.lower()
                for pat in RCH_REFUSAL_PATTERNS:
                    if pat.lower() in lower:
                        fail(gname, f"{gname} log contains remote compilation refusal marker: {pat}")

    # G1-specific checks
    g1 = gates.get("G1")
    if isinstance(g1, dict):
        if int(g1.get("checks_passed", 0)) <= 0 or int(g1.get("checks_failed", 0)) != 0:
            fail("G1", f"G1 requires checks_passed>0 and checks_failed==0 (got {g1.get('checks_passed')}/{g1.get('checks_failed')})")

    # G2-specific checks (reject zero-test success)
    g2 = gates.get("G2")
    if isinstance(g2, dict):
        executed = int(g2.get("tests_executed", 0))
        failed = int(g2.get("tests_failed", 0))
        if executed <= 0:
            fail("G2", f"zero-test success rejected: tests_executed={executed}")
        if failed != 0:
            fail("G2", f"G2 has failing tests: tests_failed={failed}")

    # G3-specific checks (differential parity & non-empty fixtures + live matrix freshness)
    g3 = gates.get("G3")
    if isinstance(g3, dict):
        cases = int(g3.get("cases_executed", 0))
        expected_cases = int(g3.get("expected_cases", 0))
        fixtures = int(g3.get("fixture_files_covered", 0))
        if cases <= 0 or expected_cases <= 0 or cases < expected_cases:
            fail("G3", f"G3 case coverage incomplete: {cases}/{expected_cases}")
        if fixtures <= 0:
            fail("G3", f"G3 empty fixture corpus rejected: fixture_files_covered={fixtures}")
        if g3.get("matrix_stale"):
            fail("G3", "G3 rejected stale live matrix")
        if not g3.get("phase2c_trace_verified"):
            fail("G3", "G3 requires verified Phase 2C contract-to-case traceability")

    # G4-specific checks (33 fuzz targets, smoke vs sustained separation, live parser-rejection control)
    g4 = gates.get("G4")
    if isinstance(g4, dict):
        fuzz_targets = g4.get("fuzz_targets_inventoried")
        if not isinstance(fuzz_targets, list):
            fail("G4", "G4 missing fuzz_targets_inventoried list")
        else:
            missing_targets = sorted(set(expected_fuzz_targets) - set(fuzz_targets))
            if missing_targets:
                fail("G4", f"G4 missing {len(missing_targets)} fuzz targets (e.g. {missing_targets[:3]})")
        fuzz_evidence_class = g4.get("fuzz_evidence_class")
        if fuzz_evidence_class not in ("smoke_replay", "sustained_fuzzing"):
            fail("G4", f"G4 invalid fuzz_evidence_class: {fuzz_evidence_class!r}")
        if g4.get("claims_continuous_coverage"):
            if fuzz_evidence_class != "sustained_fuzzing":
                fail("G4", "G4 cannot claim continuous coverage from smoke_replay")
            if int(g4.get("sustained_cpu_seconds", 0)) <= 0 or not g4.get("sustained_record_date"):
                fail("G4", "G4 continuous coverage requires dated sustained_cpu_seconds > 0 record")
        parser_events = int(g4.get("parser_rejection_events", 0))
        auth_control_events = int(g4.get("auth_control_events", 0))
        if parser_events <= 0:
            fail(
                "G4",
                f"G4 TCP parser-rejection evidence absent (parser_rejection_events={parser_events}, "
                f"auth_control_events={auth_control_events})",
            )
        if auth_control_events <= 0:
            fail("G4", "G4 missing authentication control rows to prove ledger liveness")

    # G5-specific checks (historical regression, peak RSS vs delta, p99 families, profile match)
    g5 = gates.get("G5")
    if isinstance(g5, dict):
        if g5.get("reference_profile") != "release-perf":
            fail("G5", f"G5 reference_profile mismatch: {g5.get('reference_profile')!r} != 'release-perf'")
        if g5.get("rss_metric_kind") != "peak_rss":
            fail("G5", f"G5 requires peak_rss (not delta/current mix-up), got {g5.get('rss_metric_kind')!r}")
        if int(g5.get("peak_rss_bytes", 0)) <= 0:
            fail("G5", "G5 missing positive peak_rss_bytes measurement")
        skipped_lanes = g5.get("skipped_workloads", [])
        if skipped_lanes:
            fail("G5", f"G5 rejected skipped diagnostic workloads: {skipped_lanes}")
        p99_families = g5.get("p99_families_measured")
        if not isinstance(p99_families, dict):
            fail("G5", "G5 missing p99_families_measured map")
        else:
            missing_fam = [f for f in REQUIRED_G5_P99_FAMILIES if f not in p99_families or p99_families[f] is None]
            if missing_fam:
                fail("G5", f"G5 omitted required p99 families: {missing_fam}")
        if g5.get("competitive_claim_status") not in ("not_claimed", "independently_proven"):
            fail("G5", f"G5 must explicitly separate competitive_claim_status, got {g5.get('competitive_claim_status')!r}")

    # G6-specific checks (RaptorQ durability classes, decode proof outside inputs, corruption & upgrade proofs)
    g6 = gates.get("G6")
    if isinstance(g6, dict):
        classes = g6.get("durability_classes")
        if not isinstance(classes, dict):
            fail("G6", "G6 missing durability_classes inventory")
        else:
            for cls_name in REQUIRED_DURABILITY_CLASSES:
                entry = classes.get(cls_name)
                if not isinstance(entry, dict):
                    fail("G6", f"G6 missing durability class: {cls_name}")
                    continue
                if int(entry.get("artifact_count", 0)) <= 0:
                    fail("G6", f"G6 empty durability class: {cls_name}")
                if entry.get("scrub_status") != "clean":
                    fail("G6", f"G6 sidecar scrub failed for {cls_name}: {entry.get('scrub_status')!r}")
                if not entry.get("recoverable_corruption_proven"):
                    fail("G6", f"G6 recoverable corruption proof missing for {cls_name}")
                if entry.get("generation_mismatch_rejected") is not True:
                    fail("G6", f"G6 wrong-generation rejection missing for {cls_name}")
                if entry.get("truncation_past_recovery_rejected") is not True:
                    fail("G6", f"G6 truncation-past-recovery rejection missing for {cls_name}")
                if entry.get("unsealed_tail_rejected") is not True:
                    fail("G6", f"G6 unsealed-tail rejection missing for {cls_name}")
                if entry.get("decode_evidence_outside_inputs") is not True:
                    fail("G6", f"G6 recursive decode evidence inside protected inputs for {cls_name}")
                if entry.get("source_hash_matches_artifact") is not True:
                    fail("G6", f"G6 stale sidecar source_hash mismatch for {cls_name}")
        if g6.get("cold_upgrade_proven") is not True:
            fail("G6", "G6 missing cold upgrade proof before signing")

    # Separate External Tcl checks
    tcl = gates.get("TCL")
    if isinstance(tcl, dict):
        if not tcl.get("suite_argv"):
            fail("TCL", "TCL receipt missing suite_argv")
        if tcl.get("anti_vacuity_ok") is not True:
            fail("TCL", "TCL receipt anti_vacuity_ok is not true")
        exp_u = int(tcl.get("expected_unit_count", 0))
        comp_u = int(tcl.get("completed_unit_count", 0))
        if exp_u <= 0 or comp_u != exp_u:
            fail("TCL", f"TCL unit count mismatch: completed={comp_u} expected={exp_u}")
        if int(tcl.get("failed_assertions", 1)) != 0:
            fail("TCL", f"TCL has failing assertions: {tcl.get('failed_assertions')}")
        if tcl.get("redis_revision") != "d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7":
            fail("TCL", f"TCL pinned Redis 7.2.4 revision mismatch: {tcl.get('redis_revision')!r}")

    return len(failures) == 0, failures


def build_synthetic_clean_bundle(root: Path, fuzz_targets: list[str]) -> dict[str, Any]:
    """Create an isolated test-only positive control bundle under root (never touches real release dirs)."""
    cand_sha = sha256_bytes(b"synthetic-candidate-binary-v040-test-only")
    oracle_sha = sha256_bytes(b"synthetic-oracle-redis-724-test-only")
    source_rev = "deadbeefcafebabe1234567890abcdef12345678"

    def write_pair(name: str, report_obj: dict[str, Any], log_body: str) -> tuple[str, str, str, str]:
        rp = root / f"{name}.json"
        lp = root / f"{name}.log"
        rp.write_text(json.dumps(report_obj, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        lp.write_text(log_body, encoding="utf-8")
        return str(rp.name), sha256_file(rp), str(lp.name), sha256_file(lp)

    gates: dict[str, Any] = {}

    r_p, r_h, l_p, l_h = write_pair("g1", {"checks": 5, "failed": 0}, "clippy ok\nfmt ok\n")
    gates["G1"] = {
        "status": "pass",
        "argv": ["bash", "scripts/dsr_quality_gates.sh", "--mode", "quick"],
        "source_revision": source_rev,
        "remote_rch_enforced": True,
        "checks_passed": 5,
        "checks_failed": 0,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    r_p, r_h, l_p, l_h = write_pair("g2", {"tests_executed": 4120, "tests_failed": 0}, "test result: ok. 4120 passed\n")
    gates["G2"] = {
        "status": "pass",
        "argv": ["rch", "exec", "--require-remote", "--", "cargo", "test", "-j", "2", "--workspace"],
        "source_revision": source_rev,
        "remote_rch_enforced": True,
        "tests_executed": 4120,
        "tests_failed": 0,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    r_p, r_h, l_p, l_h = write_pair("g3", {"cases": 1011, "fixtures": 44}, "PASS 1011 live comparisons\n")
    gates["G3"] = {
        "status": "pass",
        "argv": ["python3", "-B", "scripts/_live_pair.py"],
        "source_revision": source_rev,
        "candidate_sha256": cand_sha,
        "oracle_sha256": oracle_sha,
        "cases_executed": 1011,
        "expected_cases": 1011,
        "fixture_files_covered": 44,
        "matrix_stale": False,
        "phase2c_trace_verified": True,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    r_p, r_h, l_p, l_h = write_pair("g4", {"targets": len(fuzz_targets), "parser_events": 5, "auth_controls": 2}, "PASS G4\n")
    gates["G4"] = {
        "status": "pass",
        "argv": ["python3", "-B", "scripts/frame_rejection_audit_gate.py"],
        "source_revision": source_rev,
        "candidate_sha256": cand_sha,
        "fuzz_targets_inventoried": list(fuzz_targets),
        "fuzz_evidence_class": "sustained_fuzzing",
        "claims_continuous_coverage": True,
        "sustained_cpu_seconds": 3600,
        "sustained_record_date": "2026-12-13",
        "parser_rejection_events": 5,
        "auth_control_events": 2,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    r_p, r_h, l_p, l_h = write_pair("g5", {"peak_rss_bytes": 18_874_368}, "PASS G5 historical regression\n")
    gates["G5"] = {
        "status": "pass",
        "argv": ["python3", "-B", "scripts/memory_calibration_gate.py", "--enforce"],
        "source_revision": source_rev,
        "candidate_sha256": cand_sha,
        "oracle_sha256": oracle_sha,
        "reference_profile": "release-perf",
        "rss_metric_kind": "peak_rss",
        "peak_rss_bytes": 18_874_368,
        "skipped_workloads": [],
        "p99_families_measured": {fam: 0.42 for fam in REQUIRED_G5_P99_FAMILIES},
        "competitive_claim_status": "not_claimed",
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    durability_classes = {
        cls: {
            "artifact_count": 10,
            "scrub_status": "clean",
            "recoverable_corruption_proven": True,
            "generation_mismatch_rejected": True,
            "truncation_past_recovery_rejected": True,
            "unsealed_tail_rejected": True,
            "decode_evidence_outside_inputs": True,
            "source_hash_matches_artifact": True,
            "decode_proof_path": f"durability_out/{cls}_decode_proof.json",
        }
        for cls in REQUIRED_DURABILITY_CLASSES
    }
    r_p, r_h, l_p, l_h = write_pair("g6", {"classes": list(REQUIRED_DURABILITY_CLASSES)}, "PASS G6 durability\n")
    gates["G6"] = {
        "status": "pass",
        "argv": ["raptorq_artifact_gate", "--output-root", "durability_out"],
        "source_revision": source_rev,
        "candidate_sha256": cand_sha,
        "durability_classes": durability_classes,
        "cold_upgrade_proven": True,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    r_p, r_h, l_p, l_h = write_pair("tcl", {"expected": 89, "completed": 89, "failed": 0}, "89/89 OK\n")
    gates["TCL"] = {
        "status": "pass",
        "argv": ["python3", "-B", "scripts/upstream_redis_tcl_full.py"],
        "suite_argv": ["./runtest", "--host", "127.0.0.1", "--port", "6379"],
        "source_revision": source_rev,
        "candidate_sha256": cand_sha,
        "oracle_sha256": oracle_sha,
        "redis_revision": "d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7",
        "anti_vacuity_ok": True,
        "expected_unit_count": 89,
        "completed_unit_count": 89,
        "failed_assertions": 0,
        "report_path": r_p,
        "report_sha256": r_h,
        "log_path": l_p,
        "log_sha256": l_h,
    }

    return {
        "schema_version": VERDICT_SCHEMA,
        "mode": "pre-release",
        "run_id": "selftest-positive-control",
        "provenance": {
            "candidate_sha256": cand_sha,
            "oracle_sha256": oracle_sha,
            "source_revision": source_rev,
            "profile": "release-perf",
            "features": ["default"],
            "tools": {"rustc": "nightly", "python3": sys.version.split()[0], "dsr": "local"},
        },
        "gates": gates,
    }


def deep_copy_json(obj: Any) -> Any:
    return json.loads(json.dumps(obj))


def check_incomplete_real_workspace(fuzz_targets: list[str]) -> tuple[bool, list[dict[str, str]]]:
    """Verify the current repo state is honestly BLOCKED if full G1-G6 + 89/89 Tcl receipts are incomplete."""
    cand = REPO_ROOT / "target" / "release-perf" / "frankenredis"
    oracle = REPO_ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server"
    cand_sha = sha256_file(cand) if cand.is_file() else "0" * 64
    oracle_sha = sha256_file(oracle) if oracle.is_file() else "0" * 64
    tcl_report = REPO_ROOT / "artifacts" / "upstream_redis_tcl_full" / "report.json"
    tcl_log = REPO_ROOT / "artifacts" / "upstream_redis_tcl_full" / "runtest.log"
    tcl_gate: dict[str, Any] = {
        "status": "fail",
        "argv": ["python3", "-B", "scripts/upstream_redis_tcl_full.py"],
        "source_revision": git_revision(),
        "candidate_sha256": cand_sha,
        "oracle_sha256": oracle_sha,
    }
    if tcl_report.is_file() and tcl_log.is_file():
        try:
            tr = json.loads(tcl_report.read_text(encoding="utf-8"))
            tcl_gate.update(
                {
                    "status": "pass" if tr.get("verdict") == "pass" else "fail",
                    "suite_argv": tr.get("suite_argv"),
                    "redis_revision": tr.get("redis_revision"),
                    "anti_vacuity_ok": tr.get("anti_vacuity_ok"),
                    "expected_unit_count": tr.get("expected_unit_count", 0),
                    "completed_unit_count": tr.get("completed_unit_count", 0),
                    "failed_assertions": tr.get("failed_assertions", 1),
                    "report_path": str(tcl_report),
                    "report_sha256": sha256_file(tcl_report),
                    "log_path": str(tcl_log),
                    "log_sha256": sha256_file(tcl_log),
                }
            )
        except Exception:
            pass
    real_verdict = {
        "schema_version": VERDICT_SCHEMA,
        "mode": "pre-release",
        "run_id": "real-workspace-check",
        "provenance": {
            "candidate_sha256": cand_sha,
            "oracle_sha256": oracle_sha,
            "source_revision": git_revision(),
            "profile": "release-perf",
            "features": ["default"],
            "tools": {"python3": sys.version.split()[0]},
        },
        "gates": {"TCL": tcl_gate},
    }
    return verify_verdict(real_verdict, expected_fuzz_targets=fuzz_targets, base_dir=REPO_ROOT)


def run_self_test(report_out: Path | None, jsonl_out: Path | None) -> int:
    fuzz_targets = discover_fuzz_targets(REPO_ROOT)
    if len(fuzz_targets) != 33:
        print(f"FAIL: expected 33 fuzz targets in fuzz/Cargo.toml, found {len(fuzz_targets)}", file=sys.stderr)
        return 1
    for required_target in ("fuzz_resp_configured_sequences", "fuzz_command_parse_advanced"):
        if required_target not in fuzz_targets:
            print(f"FAIL: missing required fuzz target {required_target}", file=sys.stderr)
            return 1

    rev = git_revision()
    decision_table: list[dict[str, Any]] = []
    jsonl_records: list[dict[str, Any]] = []
    started = time.perf_counter()

    with tempfile.TemporaryDirectory(prefix="fr_dsr_v1_selftest_") as td:
        root = Path(td)
        clean = build_synthetic_clean_bundle(root, fuzz_targets)

        # 1. Clean positive control MUST pass
        t0 = time.perf_counter()
        ok, errs = verify_verdict(clean, expected_fuzz_targets=fuzz_targets, base_dir=root)
        dur = round((time.perf_counter() - t0) * 1000.0, 2)
        if not ok:
            print(f"FAIL: positive control unexpectedly rejected: {errs}", file=sys.stderr)
            return 1
        decision_table.append(
            {"case": "positive_clean_control", "expected": "ACCEPT", "actual": "ACCEPT", "boundary": "all", "ok": True}
        )
        jsonl_records.append(
            {
                "schema_version": TESTLOG_SCHEMA,
                "scenario": "positive_clean_control",
                "revision": rev,
                "outcome": "pass",
                "duration_ms": dur,
                "boundary": "all",
            }
        )

        # 2. Planted negatives — every single one MUST be rejected at its intended boundary
        def mutate_case(
            name: str, expected_boundary: str, fn: Any
        ) -> None:
            t_case = time.perf_counter()
            cand_dir = root / f"mut_{name}"
            cand_dir.mkdir(exist_ok=True)
            bundle = build_synthetic_clean_bundle(cand_dir, fuzz_targets)
            fn(bundle, cand_dir)
            ok_m, errs_m = verify_verdict(bundle, expected_fuzz_targets=fuzz_targets, base_dir=cand_dir)
            boundaries = {e["boundary"] for e in errs_m}
            passed = (not ok_m) and (expected_boundary in boundaries)
            decision_table.append(
                {
                    "case": name,
                    "expected": f"REJECT@{expected_boundary}",
                    "actual": "ACCEPT" if ok_m else f"REJECT@{sorted(boundaries)}",
                    "boundary": expected_boundary,
                    "ok": passed,
                    "reasons": errs_m,
                }
            )
            jsonl_records.append(
                {
                    "schema_version": TESTLOG_SCHEMA,
                    "scenario": name,
                    "revision": rev,
                    "outcome": "pass" if passed else "fail",
                    "duration_ms": round((time.perf_counter() - t_case) * 1000.0, 2),
                    "expected_boundary": expected_boundary,
                    "observed_boundaries": sorted(boundaries),
                }
            )
            if not passed:
                raise AssertionError(
                    f"negative case {name} failed: ok={ok_m}, expected_boundary={expected_boundary}, errs={errs_m}"
                )

        mutate_case("quick_pass_cannot_publish", "provenance", lambda b, _: b.update({"mode": "quick"}))
        mutate_case("omit_g1_report", "G1", lambda b, _: b["gates"].pop("G1"))
        mutate_case("g1_rch_remote_refusal_in_log", "G1", lambda b, d: (
            (d / "g1.log").write_text("error: queue_timeout refusing local fallback\n", encoding="utf-8"),
            b["gates"]["G1"].update({"log_sha256": sha256_file(d / "g1.log")}),
        ))
        mutate_case("g2_zero_test_success", "G2", lambda b, _: b["gates"]["G2"].update({"tests_executed": 0}))
        mutate_case("g2_failing_subcommand", "G2", lambda b, _: b["gates"]["G2"].update({"status": "fail"}))
        mutate_case(
            "g3_mixed_candidate_binary_hash",
            "G3",
            lambda b, _: b["gates"]["G3"].update({"candidate_sha256": "a" * 64}),
        )
        mutate_case(
            "g3_empty_fixtures",
            "G3",
            lambda b, _: b["gates"]["G3"].update({"fixture_files_covered": 0}),
        )
        mutate_case("g3_stale_matrix", "G3", lambda b, _: b["gates"]["G3"].update({"matrix_stale": True}))
        mutate_case(
            "g3_report_hash_tampered",
            "G3",
            lambda b, d: (d / "g3.json").write_text('{"tampered": true}\n', encoding="utf-8"),
        )
        mutate_case(
            "g4_missing_fuzz_target",
            "G4",
            lambda b, _: b["gates"]["G4"]["fuzz_targets_inventoried"].remove("fuzz_command_parse_advanced"),
        )
        mutate_case(
            "g4_smoke_masquerading_as_sustained",
            "G4",
            lambda b, _: b["gates"]["G4"].update({"fuzz_evidence_class": "smoke_replay", "claims_continuous_coverage": True}),
        )
        mutate_case(
            "g4_empty_malformed_event_stream",
            "G4",
            lambda b, _: b["gates"]["G4"].update({"parser_rejection_events": 0, "auth_control_events": 0}),
        )
        mutate_case(
            "g4_auth_only_ledger_missing_parser_rows",
            "G4",
            lambda b, _: b["gates"]["G4"].update({"parser_rejection_events": 0, "auth_control_events": 4}),
        )
        mutate_case(
            "g5_omitted_p99_family",
            "G5",
            lambda b, _: b["gates"]["G5"]["p99_families_measured"].pop("zadd"),
        )
        mutate_case(
            "g5_skipped_diagnostic_workload",
            "G5",
            lambda b, _: b["gates"]["G5"].update({"skipped_workloads": ["bigkey_zset"]}),
        )
        mutate_case(
            "g5_peak_vs_delta_rss_mixup",
            "G5",
            lambda b, _: b["gates"]["G5"].update({"rss_metric_kind": "delta_rss"}),
        )
        mutate_case(
            "g5_mismatched_reference_profile",
            "G5",
            lambda b, _: b["gates"]["G5"].update({"reference_profile": "debug"}),
        )
        mutate_case(
            "g6_stale_sidecar_source_hash",
            "G6",
            lambda b, _: b["gates"]["G6"]["durability_classes"]["baselines"].update({"source_hash_matches_artifact": False}),
        )
        mutate_case(
            "g6_wrong_generation_not_rejected",
            "G6",
            lambda b, _: b["gates"]["G6"]["durability_classes"]["protected_snapshots"].update({"generation_mismatch_rejected": False}),
        )
        mutate_case(
            "g6_truncation_past_recovery_not_rejected",
            "G6",
            lambda b, _: b["gates"]["G6"]["durability_classes"]["fixtures"].update({"truncation_past_recovery_rejected": False}),
        )
        mutate_case(
            "g6_unsealed_tail_not_rejected",
            "G6",
            lambda b, _: b["gates"]["G6"]["durability_classes"]["manifests"].update({"unsealed_tail_rejected": False}),
        )
        mutate_case(
            "g6_recursive_decode_inside_inputs",
            "G6",
            lambda b, _: b["gates"]["G6"]["durability_classes"]["reproduction_ledgers"].update({"decode_evidence_outside_inputs": False}),
        )
        mutate_case(
            "g6_missing_cold_upgrade_proof",
            "G6",
            lambda b, _: b["gates"]["G6"].update({"cold_upgrade_proven": False}),
        )
        mutate_case(
            "tcl_missing_suite_argv",
            "TCL",
            lambda b, _: b["gates"]["TCL"].update({"suite_argv": []}),
        )
        mutate_case(
            "tcl_incomplete_unit_count",
            "TCL",
            lambda b, _: b["gates"]["TCL"].update({"completed_unit_count": 88}),
        )
        mutate_case(
            "tcl_source_revision_mismatch",
            "TCL",
            lambda b, _: b["gates"]["TCL"].update({"source_revision": "0" * 40}),
        )

    # 3. Verify incomplete real workspace candidate is blocked honestly
    real_ok, real_errs = check_incomplete_real_workspace(fuzz_targets)
    if real_ok:
        print("FAIL: incomplete real workspace was unexpectedly accepted!", file=sys.stderr)
        return 1
    decision_table.append(
        {
            "case": "real_workspace_incomplete_blocked",
            "expected": "REJECT",
            "actual": f"REJECT@{sorted({e['boundary'] for e in real_errs})}",
            "boundary": "real_workspace",
            "ok": True,
            "missing_boundaries": sorted({e["boundary"] for e in real_errs}),
        }
    )
    jsonl_records.append(
        {
            "schema_version": TESTLOG_SCHEMA,
            "scenario": "real_workspace_incomplete_blocked",
            "revision": rev,
            "outcome": "pass",
            "blocked_boundaries": sorted({e["boundary"] for e in real_errs}),
        }
    )

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": VERDICT_SCHEMA,
        "mode": "self-test",
        "verdict": "PASS",
        "revision": rev,
        "fuzz_target_count": len(fuzz_targets),
        "cases_total": len(decision_table),
        "positive_controls": 1,
        "planted_negatives_rejected": len(decision_table) - 2,
        "real_workspace_blocked_honestly": True,
        "duration_ms": total_ms,
        "decision_table": decision_table,
    }
    if report_out:
        report_out.parent.mkdir(parents=True, exist_ok=True)
        report_out.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if jsonl_out:
        jsonl_out.parent.mkdir(parents=True, exist_ok=True)
        jsonl_out.write_text(
            "\n".join(json.dumps(r, sort_keys=True) for r in jsonl_records) + "\n",
            encoding="utf-8",
        )

    print(
        f"PASS dsr_v1_verdict self-test: fuzz_targets={len(fuzz_targets)} "
        f"positive=1 planted_negatives={len(decision_table) - 2}/{len(decision_table) - 2} "
        f"real_workspace_blocked=True duration_ms={total_ms}"
    )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="V1 G1-G6 /dsr verdict verifier & planted-negative suite (.11/.12)")
    ap.add_argument("--self-test", action="store_true", help="Run isolated positive + 26 planted-negative controls")
    ap.add_argument("--verify", type=Path, default=None, help="Verify an assembled G1-G6 verdict JSON fail-closed")
    ap.add_argument("--base-dir", type=Path, default=None, help="Base directory for resolving relative verdict file paths")
    ap.add_argument("--report", type=Path, default=None, help="Write JSON summary/decision table")
    ap.add_argument("--jsonl", type=Path, default=None, help="Write redacted fr_testlog_v1 JSONL records")
    args = ap.parse_args()

    if args.self_test:
        return run_self_test(args.report, args.jsonl)

    if args.verify is not None:
        if not args.verify.is_file():
            print(f"FAIL: verdict file not found: {args.verify}", file=sys.stderr)
            return 2
        verdict = json.loads(args.verify.read_text(encoding="utf-8"))
        base_dir = args.base_dir or args.verify.parent
        ok, errs = verify_verdict(verdict, expected_fuzz_targets=discover_fuzz_targets(REPO_ROOT), base_dir=base_dir)
        if not ok:
            print(json.dumps({"verdict": "FAIL", "failures": errs}, indent=2), file=sys.stderr)
            return 1
        print(f"PASS dsr_v1_verdict verify: {args.verify}")
        return 0

    ap.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
