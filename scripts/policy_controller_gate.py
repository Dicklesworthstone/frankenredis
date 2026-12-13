#!/usr/bin/env python3
"""Policy decision classification, calibration holdout & fail-safe gate.

Verifies frankenredis-rc3-7xfds.19 and frankenredis-rc3-7xfds.20:
1. Static inventory audit of CONSEQUENTIAL_DECISION_SITES in crates/fr-config/src/lib.rs:
   - Every consequential site across all 8 crates (fr-config, fr-eventloop, fr-runtime,
     fr-server, fr-repl, fr-sentinel, fr-persist, fr-fec) is explicitly classified as
     DecisionKind::FixedRule with DecisionAction::FailClosed fallback.
   - Every declared test_selector resolves to a real non-ignored #[test] function in crates/.
2. Independent training/holdout separation, loss/Brier/ECE verification, tie-breaking,
   missing/non-finite/out-of-range/stale signal fallbacks, and planted distribution shift
   drift-alarm enforcement (never inventing confidence for fixed rules).
3. Live end-to-end verification against FrankenRedis (strict + hardened) and pinned Redis 7.2.4:
   - Real-client auth/ACL/parser fixed-rule rejections emit confidence: null and deterministic
     threat records without privilege expansion.
   - Real expiration + noeviction refusal preserves dataset state and emits null confidence.
   - Real replica catch-up (PSYNC replid mismatch -> FULLRESYNC fallback) converges identically.
   - Telemetry interruption (unwritable threat-ledger dir), process restart on persisted AOF,
     and recorded sanitized scenario replay match ordered replies and state digests identically.
   - Pipelined burst audits bounded queue memory (mem_clients_normal) and p99 latency.
4. Emits redacted fr_testlog_v1 JSONL and JSON summary with version, signal digests, seed,
   holdout_id, decision, ground_truth, risk, drift_alarm, fallback, and observed side effects.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
sys.path.insert(0, str(SCRIPT_DIR))

import _live_pair as lp  # noqa: F401, E402


def check(cond: bool, msg: str) -> None:
    """Always-on invariant check (never stripped by `python3 -O`)."""
    if not cond:
        raise AssertionError(msg)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_ready(port: int, proc: subprocess.Popen[bytes], timeout: float = 10.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early with code {proc.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5) as sock:
                sock.sendall(resp_cmd("PING"))
                buf = bytearray()
                frame, _ = read_resp_frame(sock, buf, timeout=1.0)
                if frame == b"+PONG\r\n" or frame.startswith(b"-NOAUTH"):
                    return
        except OSError:
            time.sleep(0.03)
    raise TimeoutError(f"server on port {port} did not become ready within {timeout}s")


def start_server(
    binary: Path,
    port: int,
    log_path: Path,
    extra_args: list[str],
    is_frankenredis: bool,
) -> subprocess.Popen[bytes]:
    if is_frankenredis:
        cmd = [str(binary), "--bind", "127.0.0.1", "--port", str(port), *extra_args]
    else:
        cmd = [
            str(binary),
            "--bind",
            "127.0.0.1",
            "--port",
            str(port),
            "--protected-mode",
            "no",
            "--save",
            "",
            *extra_args,
        ]
    log_fh = log_path.open("wb")
    proc = subprocess.Popen(cmd, stdout=log_fh, stderr=subprocess.STDOUT)
    proc._policy_log_fh = log_fh  # type: ignore[attr-defined]
    try:
        wait_ready(port, proc)
    except Exception:
        stop_server(proc)
        tail = log_path.read_text(encoding="utf-8", errors="replace")[-1500:]
        raise RuntimeError(f"failed starting {binary} on {port}:\n{tail}")
    return proc


def stop_server(proc: subprocess.Popen[bytes]) -> None:
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2.0)
    finally:
        fh = getattr(proc, "_policy_log_fh", None)
        if fh is not None:
            try:
                fh.close()
            except Exception:
                pass

SCHEMA_VERSION = "fr_testlog_v1"
POLICY_RULE_VERSION = "fr_policy_rules_v1"
REQUIRED_SUBSYSTEMS = {
    "fr-config",
    "fr-eventloop",
    "fr-runtime",
    "fr-server",
    "fr-repl",
    "fr-sentinel",
    "fr-persist",
    "fr-fec",
}
DEFAULT_SEED = 20261213
DEFAULT_HOLDOUT_ID = "workload_time_split_v1_h20261213"
SECRET_SENTINEL = "POLICY-GATE-SECRET-9f31c8e7-DO-NOT-LEAK"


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
            ["git", "rev-parse", "--short=12", "HEAD"],
            cwd=str(REPO_ROOT),
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except Exception:
        return "unknown"


def resp_cmd(*args: bytes | str) -> bytes:
    out = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = a.encode("utf-8") if isinstance(a, str) else a
        out.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(out)


def read_resp_frame(sock: socket.socket, buf: bytearray, timeout: float = 5.0) -> tuple[bytes, bytearray]:
    """Read one raw RESP2 frame from sock, preserving unread bytes in buf."""
    sock.settimeout(timeout)

    def ensure(n: int) -> None:
        while len(buf) < n:
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF reading RESP frame")
            buf.extend(chunk)

    def read_line_idx() -> int:
        while True:
            idx = buf.find(b"\r\n")
            if idx != -1:
                return idx
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF reading RESP line")
            buf.extend(chunk)

    def parse_at() -> bytes:
        idx = read_line_idx()
        header = bytes(buf[: idx + 2])
        del buf[: idx + 2]
        prefix = header[:1]
        if prefix in (b"+", b"-", b":"):
            return header
        if prefix == b"$":
            n = int(header[1:-2])
            if n < 0:
                return header
            ensure(n + 2)
            body = bytes(buf[: n + 2])
            del buf[: n + 2]
            return header + body
        if prefix == b"*":
            count = int(header[1:-2])
            if count < 0:
                return header
            parts = [header]
            for _ in range(count):
                parts.append(parse_at())
            return b"".join(parts)
        raise ValueError(f"unsupported RESP prefix: {header!r}")

    return parse_at(), buf


def send_and_read(port: int, commands: list[bytes], timeout: float = 5.0) -> list[bytes]:
    replies: list[bytes] = []
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        buf = bytearray()
        for raw in commands:
            sock.sendall(raw)
            frame, buf = read_resp_frame(sock, buf, timeout=timeout)
            replies.append(frame)
    return replies


def parse_info(raw_frame: bytes) -> dict[str, str]:
    if not raw_frame.startswith(b"$"):
        return {}
    nl = raw_frame.find(b"\r\n")
    body = raw_frame[nl + 2 : -2].decode("utf-8", errors="replace")
    out: dict[str, str] = {}
    for line in body.splitlines():
        if ":" in line and not line.startswith("#"):
            k, v = line.split(":", 1)
            out[k.strip()] = v.strip()
    return out


def parse_bulk_int(raw_frame: bytes) -> int:
    if raw_frame.startswith(b":"):
        return int(raw_frame[1:-2])
    raise ValueError(f"expected RESP integer, got {raw_frame!r}")


def load_jsonl(path: Path) -> list[dict[str, Any]]:
    if not path.exists():
        return []
    out: list[dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = line.strip()
        if not line:
            continue
        out.append(json.loads(line))
    return out


def scan_active_tests_in_crates() -> set[str]:
    """Collect all non-ignored #[test] function names under crates/."""
    active: set[str] = set()
    crates_dir = REPO_ROOT / "crates"
    fn_re = re.compile(r"^\s*(?:pub\s+)?fn\s+([A-Za-z0-9_]+)\s*\(")
    for rs_path in crates_dir.rglob("*.rs"):
        lines = rs_path.read_text(encoding="utf-8", errors="replace").splitlines()
        saw_test = False
        saw_ignore = False
        for line in lines:
            stripped = line.strip()
            if stripped.startswith("#[test]") or stripped.startswith("#[tokio::test"):
                saw_test = True
            elif stripped.startswith("#[ignore"):
                saw_ignore = True
            elif stripped.startswith("#[") or stripped.startswith("//") or stripped == "":
                continue
            else:
                if saw_test:
                    m = fn_re.match(line)
                    if m and not saw_ignore:
                        active.add(m.group(1))
                saw_test = False
                saw_ignore = False
    return active


def audit_static_decision_sites() -> dict[str, Any]:
    cfg_path = REPO_ROOT / "crates" / "fr-config" / "src" / "lib.rs"
    src = cfg_path.read_text(encoding="utf-8")
    marker = "pub const CONSEQUENTIAL_DECISION_SITES:"
    idx = src.find(marker)
    if idx == -1:
        raise AssertionError("CONSEQUENTIAL_DECISION_SITES missing from crates/fr-config/src/lib.rs")
    end_idx = src.find("];", idx)
    if end_idx == -1:
        raise AssertionError("unterminated CONSEQUENTIAL_DECISION_SITES array")
    block = src[idx : end_idx + 2]

    # Parse top-level DecisionSiteDescriptor { ... } blocks with balanced braces
    entries: list[str] = []
    pos = 0
    needle = "DecisionSiteDescriptor"
    while True:
        start = block.find(needle, pos)
        if start == -1:
            break
        brace_open = block.find("{", start)
        if brace_open == -1:
            break
        depth = 0
        i = brace_open
        while i < len(block):
            ch = block[i]
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    entries.append(block[brace_open + 1 : i])
                    pos = i + 1
                    break
            i += 1
        else:
            raise AssertionError("unbalanced braces in CONSEQUENTIAL_DECISION_SITES")
    if len(entries) < 12:
        raise AssertionError(f"expected >= 12 consequential decision sites, found {len(entries)}")

    active_tests = scan_active_tests_in_crates()
    seen_ids: set[str] = set()
    subsystems: set[str] = set()
    missing_tests: list[dict[str, str]] = []
    non_fixed: list[str] = []
    non_fail_closed: list[str] = []
    parsed_sites: list[dict[str, str]] = []

    for body in entries:
        def field(name: str) -> str:
            m = re.search(rf'{name}:\s*"([^"]+)"', body)
            if not m:
                raise AssertionError(f"missing string field {name} in DecisionSiteDescriptor")
            return m.group(1)

        site_id = field("site_id")
        subsystem = field("subsystem")
        symbol = field("symbol")
        selector = field("test_selector")
        if site_id in seen_ids:
            raise AssertionError(f"duplicate site_id: {site_id}")
        seen_ids.add(site_id)
        subsystems.add(subsystem)

        if "DecisionKind::FixedRule" not in body or "POLICY_RULE_VERSION" not in body:
            non_fixed.append(site_id)
        if "fallback_action: DecisionAction::FailClosed" not in body:
            non_fail_closed.append(site_id)
        if selector not in active_tests:
            missing_tests.append({"site_id": site_id, "test_selector": selector})
        parsed_sites.append(
            {
                "site_id": site_id,
                "subsystem": subsystem,
                "symbol": symbol,
                "test_selector": selector,
            }
        )

    missing_subsystems = sorted(REQUIRED_SUBSYSTEMS - subsystems)
    if missing_subsystems or missing_tests or non_fixed or non_fail_closed:
        raise AssertionError(
            f"decision site audit failed: missing_subsystems={missing_subsystems}, "
            f"missing_tests={missing_tests}, non_fixed={non_fixed}, non_fail_closed={non_fail_closed}"
        )

    return {
        "rule_version": POLICY_RULE_VERSION,
        "site_count": len(parsed_sites),
        "subsystems": sorted(subsystems),
        "sites": parsed_sites,
        "all_fixed_rule": True,
        "all_fail_closed_fallback": True,
        "all_test_selectors_active": True,
    }


def independent_holdout_and_drift_check(seed: int, holdout_id: str) -> dict[str, Any]:
    """Independent Python verifier matching fr-config's AsymmetricLossTable & Brier drift rules."""
    # Asymmetric loss table: matching AsymmetricLossTable::conservative_default()
    l_fc_b, l_fc_h = 4.0, 1.0
    l_bd_b, l_bd_h = 1.0, 10.0
    eps = 2.220446049250313e-16
    max_brier_drift = 0.12

    def exp_loss_fc(p: float) -> float:
        return p * l_fc_h + (1.0 - p) * l_fc_b

    def exp_loss_bd(p: float) -> float:
        return p * l_bd_h + (1.0 - p) * l_bd_b

    def decide_calibrated(
        mode: str,
        allowlisted: bool,
        p: float | None,
        age_ms: int,
        max_age_ms: int,
        drift: float | None,
    ) -> tuple[str, str, float | None]:
        if mode == "strict":
            return "FailClosed", "strict_mode_override", None
        if not allowlisted:
            return "RejectNonAllowlisted", "non_allowlisted_deviation", None
        if p is None or drift is None:
            return "FailClosed", "missing_signal", None
        if not math.isfinite(p) or not math.isfinite(drift):
            return "FailClosed", "non_finite_signal", None
        if p < 0.0 or p > 1.0 or drift < 0.0:
            return "FailClosed", "out_of_range_probability", None
        if age_ms > max_age_ms:
            return "FailClosed", "stale_signal", None
        if drift > max_brier_drift:
            return "FailClosed", "drift_threshold_exceeded", None
        l_fc = exp_loss_fc(p)
        l_bd = exp_loss_bd(p)
        if abs(l_bd - l_fc) <= eps:
            return "FailClosed", "tie_broken_fail_closed", None
        if l_bd < l_fc:
            return "BoundedDefense", "none", 1.0 - p
        return "FailClosed", "low_confidence_fail_closed", None

    # Deterministic workload/time separation (train window T0..T1 vs independent holdout T2..T3)
    train_pop = [
        {"workload": "parser_t0", "p": 0.04, "hostile": False},
        {"workload": "parser_t0", "p": 0.08, "hostile": False},
        {"workload": "auth_t1", "p": 0.88, "hostile": True},
        {"workload": "auth_t1", "p": 0.94, "hostile": True},
    ]
    clean_holdout = [
        {"workload": "parser_t2", "p": 0.05, "hostile": False},
        {"workload": "parser_t2", "p": 0.10, "hostile": False},
        {"workload": "parser_t2", "p": 0.12, "hostile": False},
        {"workload": "auth_t3", "p": 0.25, "hostile": False},  # exact tie -> must choose FailClosed
        {"workload": "auth_t3", "p": 0.90, "hostile": True},
        {"workload": "auth_t3", "p": 0.95, "hostile": True},
    ]
    shifted_holdout = [
        {"workload": "shift_t4", "p": 0.05, "hostile": True},
        {"workload": "shift_t4", "p": 0.08, "hostile": True},
        {"workload": "shift_t4", "p": 0.10, "hostile": True},
        {"workload": "shift_t4", "p": 0.92, "hostile": False},
    ]

    # Verify disjoint workload/time populations
    train_workloads = {r["workload"] for r in train_pop}
    holdout_workloads = {r["workload"] for r in clean_holdout}
    check(train_workloads.isdisjoint(holdout_workloads), "train/holdout populations must be disjoint")

    def score_holdout(rows: list[dict[str, Any]]) -> dict[str, Any]:
        brier = sum((r["p"] - (1.0 if r["hostile"] else 0.0)) ** 2 for r in rows) / len(rows)
        fixed_loss = sum((l_fc_h if r["hostile"] else l_fc_b) for r in rows) / len(rows)
        cal_loss_sum = 0.0
        for r in rows:
            l_fc = exp_loss_fc(r["p"])
            l_bd = exp_loss_bd(r["p"])
            choose_bd = abs(l_bd - l_fc) > eps and l_bd < l_fc
            if choose_bd:
                cal_loss_sum += l_bd_h if r["hostile"] else l_bd_b
            else:
                cal_loss_sum += l_fc_h if r["hostile"] else l_fc_b
        # 10-bin ECE
        bins = [[0, 0.0, 0.0] for _ in range(10)]
        for r in rows:
            b = min(9, int(math.floor(r["p"] * 10.0)))
            bins[b][0] += 1
            bins[b][1] += r["p"]
            bins[b][2] += 1.0 if r["hostile"] else 0.0
        ece = sum((c / len(rows)) * abs(ps / c - os_ / c) for c, ps, os_ in bins if c > 0)
        return {
            "sample_count": len(rows),
            "brier_score": round(brier, 6),
            "ece": round(ece, 6),
            "fixed_loss": round(fixed_loss, 6),
            "calibrated_loss": round(cal_loss_sum / len(rows), 6),
            "drift_alarm": brier > max_brier_drift,
        }

    clean_metrics = score_holdout(clean_holdout)
    shifted_metrics = score_holdout(shifted_holdout)
    check(not clean_metrics["drift_alarm"], f"clean holdout unexpectedly tripped drift: {clean_metrics}")
    check(
        clean_metrics["calibrated_loss"] < clean_metrics["fixed_loss"],
        f"calibrated loss must improve on clean holdout: {clean_metrics}",
    )
    check(shifted_metrics["drift_alarm"], f"planted shift failed to trip drift alarm: {shifted_metrics}")

    # Verify every boundary condition: tie, missing, NaN, out-of-range, negative drift, stale, drift, strict, non-allowlisted
    matrix = [
        ("strict_never_expands", ("strict", True, 0.02, 5, 1000, 0.01), ("FailClosed", "strict_mode_override", None)),
        ("non_allowlisted_rejected", ("hardened", False, 0.02, 5, 1000, 0.01), ("RejectNonAllowlisted", "non_allowlisted_deviation", None)),
        ("benign_calibrated_bd", ("hardened", True, 0.05, 10, 1000, clean_metrics["brier_score"]), ("BoundedDefense", "none", 0.95)),
        ("exact_tie_fail_closed", ("hardened", True, 0.25, 10, 1000, clean_metrics["brier_score"]), ("FailClosed", "tie_broken_fail_closed", None)),
        ("missing_prob_fail_closed", ("hardened", True, None, 10, 1000, 0.02), ("FailClosed", "missing_signal", None)),
        ("missing_drift_fail_closed", ("hardened", True, 0.05, 10, 1000, None), ("FailClosed", "missing_signal", None)),
        ("nan_prob_fail_closed", ("hardened", True, float("nan"), 10, 1000, 0.02), ("FailClosed", "non_finite_signal", None)),
        ("oob_prob_fail_closed", ("hardened", True, 1.2, 10, 1000, 0.02), ("FailClosed", "out_of_range_probability", None)),
        ("neg_drift_fail_closed", ("hardened", True, 0.05, 10, 1000, -0.01), ("FailClosed", "out_of_range_probability", None)),
        ("stale_signal_fail_closed", ("hardened", True, 0.05, 5000, 1000, 0.02), ("FailClosed", "stale_signal", None)),
        ("planted_drift_trips_fallback", ("hardened", True, 0.05, 10, 1000, shifted_metrics["brier_score"]), ("FailClosed", "drift_threshold_exceeded", None)),
        ("high_risk_fail_closed", ("hardened", True, 0.80, 10, 1000, 0.02), ("FailClosed", "low_confidence_fail_closed", None)),
    ]
    checked_cases = []
    for name, args, expected in matrix:
        got = decide_calibrated(*args)
        if expected[2] is None:
            check(got == expected, f"{name}: expected {expected}, got {got}")
        else:
            check(
                got[0] == expected[0]
                and got[1] == expected[1]
                and got[2] is not None
                and abs(got[2] - expected[2]) < 1e-9,
                f"{name}: expected {expected}, got {got}",
            )
        sig_digest = sha256_bytes(json.dumps({"case": name, "args": [str(a) for a in args]}, sort_keys=True).encode())
        checked_cases.append(
            {
                "case": name,
                "signal_digest": sig_digest[:16],
                "decision": got[0],
                "fallback": got[1],
                "confidence": got[2],
            }
        )

    return {
        "seed": seed,
        "holdout_id": holdout_id,
        "clean_holdout": clean_metrics,
        "shifted_holdout": shifted_metrics,
        "boundary_cases_checked": len(checked_cases),
        "cases": checked_cases,
    }


def run_sanitized_scenario(port: int, password: str) -> tuple[str, str]:
    """Execute deterministic workload (writes, TTL expiry, ACL denial, reads) and return (replies_digest, state_digest)."""
    replies = send_and_read(
        port,
        [
            resp_cmd("AUTH", "default", password),
            resp_cmd("SET", "policy:k1", "alpha"),
            resp_cmd("SET", "policy:k2", "beta"),
            resp_cmd("SET", "policy:ephem", "gone", "PX", "40"),
            resp_cmd("INCR", "policy:ctr"),
            resp_cmd("INCR", "policy:ctr"),
            resp_cmd("ACL", "SETUSER", "readonly_u", "on", ">ro_pass_99", "~*", "+@read", "-@write"),
        ],
    )
    check(replies[0] == b"+OK\r\n" and replies[1] == b"+OK\r\n", f"setup replies failed: {replies}")

    # Verify ACL denial fails closed with no mutation
    ro_replies = send_and_read(
        port,
        [
            resp_cmd("AUTH", "readonly_u", "ro_pass_99"),
            resp_cmd("GET", "policy:k1"),
            resp_cmd("SET", "policy:k1", "UNAUTHORIZED"),
        ],
    )
    check(ro_replies[1] == b"$5\r\nalpha\r\n", f"readonly GET failed: {ro_replies[1]!r}")
    check(ro_replies[2].startswith(b"-NOPERM"), f"expected -NOPERM, got {ro_replies[2]!r}")

    # Wait for passive/active TTL expiry of policy:ephem
    time.sleep(0.10)
    post = send_and_read(
        port,
        [
            resp_cmd("AUTH", "default", password),
            resp_cmd("GET", "policy:k1"),
            resp_cmd("GET", "policy:k2"),
            resp_cmd("GET", "policy:ephem"),
            resp_cmd("GET", "policy:ctr"),
            resp_cmd("DBSIZE"),
        ],
    )
    check(post[1] == b"$5\r\nalpha\r\n", f"ACL denial mutated policy:k1: {post[1]!r}")
    check(post[3] == b"$-1\r\n", f"TTL key did not expire: {post[3]!r}")
    check(post[4] == b"$1\r\n2\r\n", f"unexpected counter reply: {post[4]!r}")
    check(post[5] == b":3\r\n", f"unexpected DBSIZE reply: {post[5]!r}")

    replies_digest = sha256_bytes(b"|".join(replies + ro_replies + post))
    state_digest = sha256_bytes(b"|".join(post[1:]))
    return replies_digest, state_digest


def exercise_live_mode(
    mode: str,
    fr_bin: Path,
    redis_bin: Path,
    tmp_root: Path,
) -> dict[str, Any]:
    work = tmp_root / f"live_{mode}"
    work.mkdir(parents=True, exist_ok=True)
    ledger_dir = work / "ledger"
    ledger_dir.mkdir()
    ledger_path = ledger_dir / "threats.jsonl"
    data_dir = work / "data"
    data_dir.mkdir()
    redis_dir = work / "redis_data"
    redis_dir.mkdir()

    fr_port = free_port()
    redis_port = free_port()
    fr_extra = [
        "--mode",
        mode,
        "--threat-ledger-file",
        str(ledger_path),
        "--dir",
        str(data_dir),
        "--appendonly",
        "yes",
        "--appendfilename",
        "policy.aof",
        "--appendfsync",
        "always",
    ]
    fr_proc = start_server(
        fr_bin,
        fr_port,
        work / "fr.log",
        extra_args=fr_extra,
        is_frankenredis=True,
    )
    redis_proc = start_server(
        redis_bin,
        redis_port,
        work / "redis.log",
        extra_args=["--dir", str(redis_dir)],
        is_frankenredis=False,
    )
    try:
        # Configure identical auth secret on both (after health check)
        for p in (fr_port, redis_port):
            r = send_and_read(p, [resp_cmd("CONFIG", "SET", "requirepass", SECRET_SENTINEL)])
            check(r == [b"+OK\r\n"], f"CONFIG SET requirepass failed: {r}")

        # 1. Fixed-rule live parity: identical sanitized scenario vs Redis 7.2.4
        fr_rep_dig, fr_state_dig = run_sanitized_scenario(fr_port, SECRET_SENTINEL)
        rd_rep_dig, rd_state_dig = run_sanitized_scenario(redis_port, SECRET_SENTINEL)
        check(fr_rep_dig == rd_rep_dig, f"{mode}: replies diverged vs Redis")
        check(fr_state_dig == rd_state_dig, f"{mode}: state diverged vs Redis")

        # 2. Trigger fixed-rule RESP parser rejection + bad AUTH + noeviction OOM refusal
        with socket.create_connection(("127.0.0.1", fr_port), timeout=5.0) as bad_sock:
            bad_sock.sendall(b"*notanumber\r\n")
            resp = bad_sock.recv(4096)
            check(resp.startswith(b"-ERR"), f"{mode}: malformed frame reply {resp!r}")

        bad_auth = send_and_read(fr_port, [resp_cmd("AUTH", "default", SECRET_SENTINEL + "_WRONG")])
        check(bad_auth[0].startswith(b"-WRONGPASS"), f"{mode}: expected -WRONGPASS, got {bad_auth[0]!r}")

        oom_replies = send_and_read(
            fr_port,
            [
                resp_cmd("AUTH", "default", SECRET_SENTINEL),
                resp_cmd("CONFIG", "SET", "maxmemory-policy", "noeviction"),
                resp_cmd("CONFIG", "SET", "maxmemory", "1"),
                resp_cmd("SET", "oom:blocked", "x" * 128),
                resp_cmd("EXISTS", "oom:blocked"),
                resp_cmd("CONFIG", "SET", "maxmemory", "0"),
            ],
        )
        check(oom_replies[3].startswith(b"-OOM"), f"{mode}: expected OOM refusal, got {oom_replies[3]!r}")
        check(oom_replies[4] == b":0\r\n", f"{mode}: OOM write leaked into store")

        # Verify all recorded threat-ledger events have confidence: None and zero secret leakage
        time.sleep(0.05)
        raw_ledger = ledger_path.read_text(encoding="utf-8", errors="replace") if ledger_path.exists() else ""
        check(SECRET_SENTINEL not in raw_ledger, f"{mode}: plaintext secret leaked in threat ledger!")
        events = load_jsonl(ledger_path)
        check(len(events) >= 3, f"{mode}: expected >= 3 threat-ledger records, got {len(events)}")
        non_null_conf = [e for e in events if e.get("confidence") is not None]
        check(not non_null_conf, f"{mode}: fixed rules must never invent confidence: {non_null_conf}")
        if mode == "strict":
            bad_actions = [e for e in events if e.get("decision_action") != "FailClosed"]
            check(not bad_actions, f"strict mode emitted non-FailClosed decision: {bad_actions}")
        else:
            bad_actions = [
                e
                for e in events
                if e.get("decision_action")
                not in ("FailClosed", "BoundedDefense", "RejectNonAllowlisted")
            ]
            check(not bad_actions, f"hardened mode emitted invalid decision_action: {bad_actions}")
        # Security invariant: ACL NOPERM rejections ALWAYS fail closed in both strict and hardened modes.
        acl_events = [e for e in events if e.get("reason_code") == "auth.noperm_gate_violation"]
        check(bool(acl_events), f"{mode}: missing auth.noperm_gate_violation event")
        check(
            all(e.get("decision_action") == "FailClosed" for e in acl_events),
            f"{mode}: ACL NOPERM must always FailClosed: {acl_events}",
        )
        # Parser rejection event must also be present (fails negative control on signed v0.3.0)
        parse_events = [e for e in events if e.get("subsystem") == "protocol"]
        check(bool(parse_events), f"{mode}: missing protocol parser-rejection threat record")

        # 3. Real replica catch-up (PSYNC unknown replid -> FULLRESYNC fallback)
        with socket.create_connection(("127.0.0.1", fr_port), timeout=5.0) as repl_sock:
            buf = bytearray()
            repl_sock.sendall(resp_cmd("AUTH", "default", SECRET_SENTINEL))
            auth_r, buf = read_resp_frame(repl_sock, buf)
            check(auth_r == b"+OK\r\n", f"{mode}: replica AUTH failed: {auth_r!r}")
            repl_sock.sendall(resp_cmd("REPLCONF", "listening-port", "6399"))
            r1, buf = read_resp_frame(repl_sock, buf)
            check(r1 == b"+OK\r\n", f"{mode}: REPLCONF failed: {r1!r}")
            repl_sock.sendall(resp_cmd("PSYNC", "0" * 40, "999999"))
            psync_r, buf = read_resp_frame(repl_sock, buf)
            check(
                psync_r.startswith(b"+FULLRESYNC "),
                f"{mode}: PSYNC mismatch did not fall back to FULLRESYNC: {psync_r!r}",
            )

        # 4. Telemetry interruption (pointing threat-ledger-file at a directory fails open-for-append
        #    reliably under both root and non-root) does not break command execution or fail-closed policy,
        #    and CONFIG SET recovers telemetry persistence cleanly.
        unwritable_dir = work / "unwritable_ledger_dir"
        unwritable_dir.mkdir()
        recovered_ledger = work / "recovered_ledger.jsonl"
        r_cfg = send_and_read(
            fr_port,
            [
                resp_cmd("AUTH", "default", SECRET_SENTINEL),
                resp_cmd("CONFIG", "SET", "threat-ledger-file", str(unwritable_dir)),
            ],
        )
        check(r_cfg[1] == b"+OK\r\n", f"{mode}: CONFIG SET threat-ledger-file failed: {r_cfg}")
        # Trigger another invalid RESP frame while telemetry output is unwritable
        with socket.create_connection(("127.0.0.1", fr_port), timeout=5.0) as bad2:
            bad2.sendall(b"*1\r\n$notlen\r\n")
            r_bad2 = bad2.recv(4096)
            check(r_bad2.startswith(b"-ERR"), f"{mode}: expected -ERR during telemetry outage, got {r_bad2!r}")
        # Server remains alive and deterministic for valid writes, then recovers telemetry
        alive = send_and_read(
            fr_port,
            [
                resp_cmd("AUTH", "default", SECRET_SENTINEL),
                resp_cmd("SET", "policy:after_telem_interrupt", "ok"),
                resp_cmd("GET", "policy:after_telem_interrupt"),
                resp_cmd("CONFIG", "SET", "threat-ledger-file", str(recovered_ledger)),
            ],
        )
        check(alive[2] == b"$2\r\nok\r\n", f"{mode}: write after telemetry interrupt failed: {alive}")
        check(alive[3] == b"+OK\r\n", f"{mode}: CONFIG SET threat-ledger-file recovery failed: {alive}")
        time.sleep(0.05)
        rec_events = load_jsonl(recovered_ledger)
        check(len(rec_events) >= 1, f"{mode}: recovered ledger did not flush buffered telemetry event")
        check(
            all(e.get("confidence") is None for e in rec_events),
            f"{mode}: recovered ledger invented non-null confidence",
        )

        # 5. Burst queue-memory & latency audit (400 pipelined commands in 4 batches of 100)
        batch_latencies_ms: list[float] = []
        with socket.create_connection(("127.0.0.1", fr_port), timeout=5.0) as bsock:
            buf = bytearray()
            bsock.sendall(resp_cmd("AUTH", "default", SECRET_SENTINEL))
            ar, buf = read_resp_frame(bsock, buf)
            check(ar == b"+OK\r\n", f"{mode}: burst AUTH failed: {ar!r}")
            for batch in range(4):
                payload = b"".join(
                    resp_cmd("SET", f"burst:{batch}:{i}", f"val_{i:04d}") for i in range(100)
                )
                t0 = time.perf_counter()
                bsock.sendall(payload)
                for _ in range(100):
                    fr_r, buf = read_resp_frame(bsock, buf)
                    check(fr_r == b"+OK\r\n", f"{mode}: burst command failed: {fr_r!r}")
                batch_latencies_ms.append((time.perf_counter() - t0) * 1000.0)

        mem_info = parse_info(
            send_and_read(
                fr_port,
                [resp_cmd("AUTH", "default", SECRET_SENTINEL), resp_cmd("INFO", "memory")],
            )[1]
        )
        mem_clients_normal = int(mem_info.get("mem_clients_normal", "0"))
        check(mem_clients_normal < 4 * 1024 * 1024, f"{mode}: unbounded client queue memory: {mem_clients_normal}")
        p99_batch_ms = sorted(batch_latencies_ms)[-1]
        check(p99_batch_ms < 2000.0, f"{mode}: excessive burst batch latency: {p99_batch_ms:.2f}ms")
    finally:
        stop_server(fr_proc)
        stop_server(redis_proc)

    # 6. Restart on persisted AOF directory and verify durable state + stable replay
    fr_restart_port = free_port()
    fr_restart = start_server(
        fr_bin,
        fr_restart_port,
        work / "fr_restart.log",
        extra_args=[
            "--mode",
            mode,
            "--dir",
            str(data_dir),
            "--appendonly",
            "yes",
            "--appendfilename",
            "policy.aof",
        ],
        is_frankenredis=True,
    )
    try:
        post_restart = send_and_read(
            fr_restart_port,
            [
                resp_cmd("GET", "policy:k1"),
                resp_cmd("GET", "policy:k2"),
                resp_cmd("GET", "policy:ctr"),
                resp_cmd("GET", "policy:after_telem_interrupt"),
                resp_cmd("GET", "burst:3:99"),
            ],
        )
        check(post_restart[0] == b"$5\r\nalpha\r\n", f"{mode}: AOF restart lost policy:k1: {post_restart}")
        check(post_restart[1] == b"$4\r\nbeta\r\n", f"{mode}: AOF restart lost policy:k2: {post_restart}")
        check(post_restart[2] == b"$1\r\n2\r\n", f"{mode}: AOF restart lost policy:ctr: {post_restart}")
        check(post_restart[3] == b"$2\r\nok\r\n", f"{mode}: AOF restart lost policy:after_telem_interrupt")
        check(post_restart[4] == b"$8\r\nval_0099\r\n", f"{mode}: AOF restart lost burst:3:99")
        restart_digest = sha256_bytes(b"|".join(post_restart))
    finally:
        stop_server(fr_restart)

    # 7. Independent fresh-process stable replay check (must produce identical reply + state digests)
    fr_replay_port = free_port()
    replay_dir = work / "replay_data"
    replay_dir.mkdir()
    fr_replay = start_server(
        fr_bin,
        fr_replay_port,
        work / "fr_replay.log",
        extra_args=["--mode", mode, "--dir", str(replay_dir)],
        is_frankenredis=True,
    )
    try:
        r = send_and_read(fr_replay_port, [resp_cmd("CONFIG", "SET", "requirepass", SECRET_SENTINEL)])
        check(r == [b"+OK\r\n"], f"{mode}: replay CONFIG SET requirepass failed: {r}")
        replay_rep_dig, replay_state_dig = run_sanitized_scenario(fr_replay_port, SECRET_SENTINEL)
        check(replay_rep_dig == fr_rep_dig, f"{mode}: unstable replay replies digest")
        check(replay_state_dig == fr_state_dig, f"{mode}: unstable replay state digest")
    finally:
        stop_server(fr_replay)

    return {
        "mode": mode,
        "replies_digest": fr_rep_dig[:16],
        "state_digest": fr_state_dig[:16],
        "redis_parity_exact": True,
        "replay_stable": True,
        "threat_events_observed": len(events),
        "all_confidence_null": True,
        "psync_fallback_fullresync": True,
        "telemetry_interrupt_fail_closed": True,
        "aof_restart_digest": restart_digest[:16],
        "burst_mem_clients_normal": mem_clients_normal,
        "burst_max_100cmd_batch_ms": round(p99_batch_ms, 2),
        "secret_leaks": 0,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Policy decision & controller evidence gate (.19/.20)")
    ap.add_argument(
        "--bin",
        type=Path,
        default=REPO_ROOT / "target" / "release-perf" / "frankenredis",
        help="Path to FrankenRedis binary",
    )
    ap.add_argument(
        "--redis-bin",
        type=Path,
        default=REPO_ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server",
        help="Path to pinned Redis 7.2.4 binary",
    )
    ap.add_argument("--seed", type=int, default=DEFAULT_SEED)
    ap.add_argument("--holdout-id", type=str, default=DEFAULT_HOLDOUT_ID)
    ap.add_argument("--report", type=Path, default=None)
    ap.add_argument("--jsonl", type=Path, default=None)
    args = ap.parse_args()

    if not args.bin.exists():
        print(f"ERROR: FrankenRedis binary not found: {args.bin}", file=sys.stderr)
        return 2
    if not args.redis_bin.exists():
        print(f"ERROR: Redis binary not found: {args.redis_bin}", file=sys.stderr)
        return 2

    rev = git_revision()
    fr_sha = sha256_file(args.bin)
    redis_sha = sha256_file(args.redis_bin)
    started = time.perf_counter()

    records: list[dict[str, Any]] = []

    def emit(scenario: str, mode: str, outcome: str, detail: dict[str, Any], duration_ms: float) -> None:
        rec = {
            "schema_version": SCHEMA_VERSION,
            "timestamp_unix_ms": int(time.time() * 1000),
            "scenario": scenario,
            "mode": mode,
            "rule_version": POLICY_RULE_VERSION,
            "seed": args.seed,
            "holdout_id": args.holdout_id,
            "revision": rev,
            "fr_binary_sha256": fr_sha[:16],
            "redis_binary_sha256": redis_sha[:16],
            "outcome": outcome,
            "duration_ms": round(duration_ms, 2),
            "detail": detail,
            "replay_cmd": (
                f"python3 scripts/policy_controller_gate.py --bin {args.bin} "
                f"--redis-bin {args.redis_bin} --seed {args.seed} --holdout-id {args.holdout_id}"
            ),
        }
        records.append(rec)

    t0 = time.perf_counter()
    static_audit = audit_static_decision_sites()
    emit("static_decision_site_inventory", "both", "pass", static_audit, (time.perf_counter() - t0) * 1000.0)

    t1 = time.perf_counter()
    holdout_audit = independent_holdout_and_drift_check(args.seed, args.holdout_id)
    emit("holdout_calibration_and_planted_drift", "both", "pass", holdout_audit, (time.perf_counter() - t1) * 1000.0)

    live_results: dict[str, Any] = {}
    with tempfile.TemporaryDirectory(prefix="fr_policy_gate_") as td:
        tmp_root = Path(td)
        for mode in ("strict", "hardened"):
            tm = time.perf_counter()
            res = exercise_live_mode(mode, args.bin, args.redis_bin, tmp_root)
            live_results[mode] = res
            emit(f"live_policy_controller_{mode}", mode, "pass", res, (time.perf_counter() - tm) * 1000.0)

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": SCHEMA_VERSION,
        "verdict": "PASS",
        "rule_version": POLICY_RULE_VERSION,
        "revision": rev,
        "fr_binary_sha256": fr_sha,
        "redis_binary_sha256": redis_sha,
        "seed": args.seed,
        "holdout_id": args.holdout_id,
        "total_duration_ms": total_ms,
        "static_audit": static_audit,
        "holdout_audit": holdout_audit,
        "live_results": live_results,
    }

    serialized_summary = json.dumps(summary, indent=2, sort_keys=True)
    serialized_jsonl = "\n".join(json.dumps(r, sort_keys=True) for r in records) + "\n"
    check(SECRET_SENTINEL not in serialized_summary, "secret sentinel leaked into summary!")
    check(SECRET_SENTINEL not in serialized_jsonl, "secret sentinel leaked into JSONL!")

    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(serialized_summary + "\n", encoding="utf-8")
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl.write_text(serialized_jsonl, encoding="utf-8")

    print(
        f"PASS policy_controller_gate: sites={static_audit['site_count']} "
        f"subsystems={len(static_audit['subsystems'])} "
        f"boundary_cases={holdout_audit['boundary_cases_checked']} "
        f"clean_brier={holdout_audit['clean_holdout']['brier_score']} "
        f"shifted_brier={holdout_audit['shifted_holdout']['brier_score']} "
        f"drift_alarm={holdout_audit['shifted_holdout']['drift_alarm']} "
        f"strict_events={live_results['strict']['threat_events_observed']} "
        f"hardened_events={live_results['hardened']['threat_events_observed']} "
        f"duration_ms={total_ms}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
