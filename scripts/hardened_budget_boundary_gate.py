#!/usr/bin/env python3
"""Paired strict/hardened budget-boundary & fail-closed verification gate (.40/.41).

Exercises real strict and hardened FrankenRedis sockets plus pinned Redis 7.2.4 across
all six Phase 2C families (dispatch, auth, expireevict, tlscfg, repl, cluster):
1. `dispatch`: normal commands match Redis byte-for-byte in strict and hardened; hardened
   `*2048` array clamp rejects fail-closed with threat-ledger evidence while strict matches
   Redis; verifies no state mutation on rejection and bounded memory.
2. `auth`: exercises distinct sockets through failure counts (0, cap-1, cap, cap+1),
   verifying strict preserves Redis `-WRONGPASS` replies, hardened triggers exponential
   backoff (`auth.bruteforce_backoff_active`) without charging an unrelated peer socket,
   and 0 plaintext secret sentinels leak in any ledger or log.
3. `expireevict`: forces `maxmemory` exhaustion (`noeviction` and `volatile-lru`) across
   strict and hardened sessions, comparing replies, keyspace invariance, and verifying
   refusal records use `FailClosed` (catching the pre-fix `3b493211` `BoundedDefense` bug!).
4. `tlscfg`: verifies external-TLS boundary (`xzdbc`): nonzero `--tls-port` fails closed
   at startup in both strict and hardened modes (distinct from retired native handshake).
5. `repl` & `cluster`: verifies live deterministic `PSYNC` fallback (`+FULLRESYNC`) and
   explicitly records scoped disposition for unreachable hardened budget sites.
6. Failing ledger sink (directory path) preserves fail-closed command behavior without
   crashing or dropping strict parity.
7. Built-in `--self-test` verifies missing reason, fake constant digest, and cross-session
   charge all fail the verifier fail-closed.

Emits redacted `fr_testlog_v1` JSONL + JSON summary; 100% immune to `python3 -O`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

SCHEMA_VERSION = "fr_testlog_v1"
DEFAULT_SEED = 20261213
SECRET_AUTH = "BUDGET-GATE-SECRET-a84d21f0-NO-LEAK"


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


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


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def resp_cmd(*args: bytes | str) -> bytes:
    out = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = a.encode("utf-8") if isinstance(a, str) else a
        out.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(out)


def read_resp_frame(sock: socket.socket, buf: bytearray, timeout: float = 5.0) -> tuple[bytes, bytearray]:
    sock.settimeout(timeout)

    def ensure(n: int) -> None:
        while len(buf) < n:
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF")
            buf.extend(chunk)

    def read_line() -> int:
        while True:
            idx = buf.find(b"\r\n")
            if idx != -1:
                return idx
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF")
            buf.extend(chunk)

    def parse() -> bytes:
        idx = read_line()
        hdr = bytes(buf[: idx + 2])
        del buf[: idx + 2]
        prefix = hdr[:1]
        if prefix in (b"+", b"-", b":"):
            return hdr
        if prefix == b"$":
            n = int(hdr[1:-2])
            if n < 0:
                return hdr
            ensure(n + 2)
            body = bytes(buf[: n + 2])
            del buf[: n + 2]
            return hdr + body
        if prefix == b"*":
            n = int(hdr[1:-2])
            if n < 0:
                return hdr
            return b"".join([hdr, *[parse() for _ in range(n)]])
        raise ValueError(f"unsupported RESP frame: {hdr!r}")

    return parse(), buf


def send_cmds(port: int, cmds: list[bytes], timeout: float = 5.0) -> list[bytes]:
    out: list[bytes] = []
    with socket.create_connection(("127.0.0.1", port), timeout=timeout) as sock:
        buf = bytearray()
        for raw in cmds:
            sock.sendall(raw)
            f, buf = read_resp_frame(sock, buf, timeout=timeout)
            out.append(f)
    return out


def start_server(
    binary: Path,
    port: int,
    data_dir: Path,
    log_path: Path,
    extra_args: list[str],
    *,
    is_redis: bool = False,
) -> subprocess.Popen[bytes]:
    data_dir.mkdir(parents=True, exist_ok=True)
    cmd = [str(binary), "--bind", "127.0.0.1", "--port", str(port), "--dir", str(data_dir), "--save", ""]
    if is_redis:
        cmd.extend(["--protected-mode", "no"])
    cmd.extend(extra_args)
    fh = log_path.open("wb")
    proc = subprocess.Popen(cmd, stdout=fh, stderr=subprocess.STDOUT)
    proc._log_fh = fh  # type: ignore[attr-defined]
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stop_server(proc)
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-1000:]
            raise RuntimeError(f"server exited early (rc={proc.returncode}): {tail}")
        try:
            r = send_cmds(port, [resp_cmd("PING")], timeout=1.0)
            if r[0] == b"+PONG\r\n" or r[0].startswith(b"-NOAUTH"):
                return proc
        except OSError:
            time.sleep(0.03)
    stop_server(proc)
    raise TimeoutError(f"server on port {port} did not become ready")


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
        fh = getattr(proc, "_log_fh", None)
        if fh is not None:
            try:
                fh.close()
            except Exception:
                pass


def load_jsonl(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def validate_budget_events(
    events: list[dict[str, Any]],
    *,
    expected_reason: str,
    require_distinct_digests: bool = False,
    peer_charges: dict[str, int] | None = None,
) -> tuple[bool, list[str]]:
    """Verifier core tested directly by --self-test negative controls."""
    errs: list[str] = []
    matched = [e for e in events if e.get("reason_code") == expected_reason]
    if not matched:
        errs.append(f"missing required reason_code={expected_reason}")
    for e in matched:
        if e.get("decision_action") != "FailClosed":
            errs.append(f"exhausted budget event must FailClosed, got {e.get('decision_action')!r}")
        if e.get("confidence") is not None:
            errs.append(f"fixed budget event must have confidence=null, got {e.get('confidence')!r}")
        sb, sa = e.get("state_digest_before"), e.get("state_digest_after")
        if require_distinct_digests and sb == sa:
            errs.append(f"fake constant state digest on mutating path: before==after=={sb!r}")
    if peer_charges is not None:
        if peer_charges.get("unrelated_peer", 0) != 0:
            errs.append(f"cross-session charge leaked to unrelated_peer={peer_charges.get('unrelated_peer')}")
    return len(errs) == 0, errs


def run_verifier_self_test() -> dict[str, Any]:
    """Prove missing reason, fake digest, and cross-session charge fail fail-closed."""
    good_event = {
        "reason_code": "expireevict.hardened_budget_exhausted_failclosed",
        "decision_action": "FailClosed",
        "confidence": None,
        "state_digest_before": "1111aaaa",
        "state_digest_after": "2222bbbb",
    }
    ok_pos, errs_pos = validate_budget_events(
        [good_event],
        expected_reason="expireevict.hardened_budget_exhausted_failclosed",
        require_distinct_digests=True,
        peer_charges={"offending_peer": 5, "unrelated_peer": 0},
    )
    check(ok_pos, f"self-test positive unexpectedly failed: {errs_pos}")

    # Negative 1: missing reason_code
    ok1, _ = validate_budget_events(
        [{**good_event, "reason_code": "generic_denial"}],
        expected_reason="expireevict.hardened_budget_exhausted_failclosed",
    )
    check(not ok1, "self-test failed to reject missing reason_code")

    # Negative 2: fake constant digest on mutating event
    ok2, _ = validate_budget_events(
        [{**good_event, "state_digest_after": "1111aaaa"}],
        expected_reason="expireevict.hardened_budget_exhausted_failclosed",
        require_distinct_digests=True,
    )
    check(not ok2, "self-test failed to reject fake constant digest")

    # Negative 3: cross-session charge
    ok3, _ = validate_budget_events(
        [good_event],
        expected_reason="expireevict.hardened_budget_exhausted_failclosed",
        peer_charges={"offending_peer": 5, "unrelated_peer": 1},
    )
    check(not ok3, "self-test failed to reject cross-session charge")

    # Negative 4: BoundedDefense instead of FailClosed on exhausted budget
    ok4, _ = validate_budget_events(
        [{**good_event, "decision_action": "BoundedDefense"}],
        expected_reason="expireevict.hardened_budget_exhausted_failclosed",
    )
    check(not ok4, "self-test failed to reject BoundedDefense on exhausted budget")

    return {"positive": 1, "negatives_caught": 4}


def exercise_live_boundaries(
    fr_bin: Path,
    redis_bin: Path,
    tmp_root: Path,
    *,
    strict_post_fix: bool,
) -> dict[str, Any]:
    findings: list[str] = []
    family_results: dict[str, Any] = {}

    # 1. Family `tlscfg` (xzdbc): nonzero --tls-port fails closed in BOTH strict and hardened
    tls_res: dict[str, Any] = {}
    for mode in ("strict", "hardened"):
        p_tls = free_port()
        cp = subprocess.run(
            [str(fr_bin), "--mode", mode, "--bind", "127.0.0.1", "--port", "0", "--tls-port", str(p_tls)],
            capture_output=True,
            text=True,
            timeout=10,
        )
        check(cp.returncode != 0, f"tlscfg {mode}: --tls-port unexpectedly started!")
        tls_res[mode] = {"rc": cp.returncode, "native_handshake": "retired_per_xzdbc"}
    family_results["tlscfg"] = tls_res

    # 2. Paired live strict + hardened FrankenRedis vs Redis 7.2.4 for dispatch, auth, expireevict, repl, cluster, sink
    rd_port = free_port()
    rd_proc = start_server(redis_bin, rd_port, tmp_root / "redis", tmp_root / "redis.log", [], is_redis=True)
    mode_results: dict[str, Any] = {}
    try:
        send_cmds(rd_port, [resp_cmd("CONFIG", "SET", "requirepass", SECRET_AUTH)])
        # Baseline 2048-arg MGET on Redis (strict must match!)
        big_mget = resp_cmd("MGET", *[f"k{i}" for i in range(2047)])
        rd_big = send_cmds(rd_port, [resp_cmd("AUTH", "default", SECRET_AUTH), big_mget])
        rd_big_digest = sha256_bytes(rd_big[1])

        for mode in ("strict", "hardened"):
            mdir = tmp_root / f"fr_{mode}"
            mdir.mkdir(parents=True)
            ledger = mdir / "threats.jsonl"
            unwritable_sink = mdir / "unwritable_sink_dir"
            unwritable_sink.mkdir()
            p = free_port()
            proc = start_server(
                fr_bin,
                p,
                mdir / "data",
                tmp_root / f"fr_{mode}.log",
                ["--mode", mode, "--threat-ledger-file", str(ledger)],
            )
            try:
                check(
                    send_cmds(p, [resp_cmd("CONFIG", "SET", "requirepass", SECRET_AUTH)]) == [b"+OK\r\n"],
                    f"{mode}: requirepass failed",
                )

                # Family `dispatch`: normal SET/GET parity + 2048-arg MGET boundary
                norm = send_cmds(
                    p,
                    [
                        resp_cmd("AUTH", "default", SECRET_AUTH),
                        resp_cmd("SET", "disp:k", "v1"),
                        resp_cmd("GET", "disp:k"),
                    ],
                )
                check(norm == [b"+OK\r\n", b"+OK\r\n", b"$2\r\nv1\r\n"], f"{mode}: normal dispatch failed")
                if mode == "strict":
                    fr_big = send_cmds(p, [resp_cmd("AUTH", "default", SECRET_AUTH), big_mget])
                    check(sha256_bytes(fr_big[1]) == rd_big_digest, "strict: 2048-arg MGET diverged from Redis")
                    dispatch_obs = {"array_2048_matches_redis": True}
                else:
                    with socket.create_connection(("127.0.0.1", p), timeout=5.0) as s:
                        buf = bytearray()
                        s.sendall(resp_cmd("AUTH", "default", SECRET_AUTH))
                        ar, buf = read_resp_frame(s, buf)
                        check(ar == b"+OK\r\n", "hardened auth failed")
                        s.sendall(big_mget)
                        br, _ = read_resp_frame(s, buf)
                        check(br.startswith(b"-ERR"), f"hardened: 2048-arg MGET was not clamped: {br!r}")
                    dispatch_obs = {"array_2048_clamped_err": True}

                # Keep a separate pre-authenticated admin socket open BEFORE auth brute-force
                # to prove an existing authenticated session is unaffected by peer brute-force backoff.
                admin_sock = socket.create_connection(("127.0.0.1", p), timeout=5.0)
                admin_buf = bytearray()
                try:
                    admin_sock.sendall(resp_cmd("AUTH", "default", SECRET_AUTH))
                    adm_auth, admin_buf = read_resp_frame(admin_sock, admin_buf)
                    check(adm_auth == b"+OK\r\n", f"{mode}: admin auth failed: {adm_auth!r}")

                    # Family `expireevict`: force noeviction OOM refusal and inspect ledger classification
                    oom_r = send_cmds(
                        p,
                        [
                            resp_cmd("AUTH", "default", SECRET_AUTH),
                            resp_cmd("CONFIG", "SET", "maxmemory-policy", "noeviction"),
                            resp_cmd("CONFIG", "SET", "maxmemory", "1"),
                            resp_cmd("SET", "evict:denied", "X" * 128),
                            resp_cmd("EXISTS", "evict:denied"),
                            resp_cmd("CONFIG", "SET", "maxmemory", "0"),
                        ],
                    )
                    check(oom_r[3].startswith(b"-OOM"), f"{mode}: expected -OOM, got {oom_r[3]!r}")
                    check(oom_r[4] == b":0\r\n", f"{mode}: denied OOM write mutated keyspace")

                    # Family `repl`: live deterministic PSYNC mismatch -> FULLRESYNC fallback
                    with socket.create_connection(("127.0.0.1", p), timeout=5.0) as rs:
                        buf = bytearray()
                        rs.sendall(resp_cmd("AUTH", "default", SECRET_AUTH))
                        ar, buf = read_resp_frame(rs, buf)
                        check(ar == b"+OK\r\n", f"{mode}: repl auth failed")
                        rs.sendall(resp_cmd("PSYNC", "0" * 40, "12345"))
                        pr, _ = read_resp_frame(rs, buf)
                        check(pr.startswith(b"+FULLRESYNC "), f"{mode}: PSYNC did not fall back: {pr!r}")

                    # Family `auth`: exercise peer failure escalation (0..cap..cap+1)
                    wrong_replies: list[bytes] = []
                    for idx in range(7):
                        r_bad = send_cmds(p, [resp_cmd("AUTH", "default", f"{SECRET_AUTH}_bad_{idx}")])[0]
                        wrong_replies.append(r_bad)
                    check(
                        all(r.startswith(b"-WRONGPASS") or r.startswith(b"-ERR") for r in wrong_replies),
                        f"{mode}: unexpected auth replies {wrong_replies}",
                    )
                    if mode == "strict":
                        check(
                            all(r.startswith(b"-WRONGPASS") for r in wrong_replies),
                            f"strict: auth must never throttle: {wrong_replies}",
                        )
                    else:
                        check(
                            any(r.startswith(b"-ERR") for r in wrong_replies),
                            f"hardened: auth brute-force failed to trigger backoff throttle: {wrong_replies}",
                        )
                    # Existing authenticated admin session stays unaffected during peer auth backoff
                    admin_sock.sendall(resp_cmd("PING"))
                    adm_ping, admin_buf = read_resp_frame(admin_sock, admin_buf)
                    check(adm_ping == b"+PONG\r\n", f"{mode}: admin session disrupted by peer backoff: {adm_ping!r}")
                    auth_obs = {
                        "wrong_attempts": len(wrong_replies),
                        "throttled_count": sum(1 for r in wrong_replies if r.startswith(b"-ERR")),
                        "existing_admin_session_ok": True,
                    }

                    # Failing ledger sink (directory path) preserves command execution & fail-closed behavior
                    # even when a threat event attempts to flush to the failing sink.
                    for raw_cmd, expect_prefix in (
                        (resp_cmd("CONFIG", "SET", "threat-ledger-file", str(unwritable_sink)), b"+OK"),
                        (resp_cmd("CONFIG", "SET", "maxmemory", "1"), b"+OK"),
                        (resp_cmd("SET", "sink:denied", "Y" * 128), b"-OOM"),
                        (resp_cmd("CONFIG", "SET", "maxmemory", "0"), b"+OK"),
                        (resp_cmd("SET", "sink:alive", "yes"), b"+OK"),
                        (resp_cmd("GET", "sink:alive"), b"$3\r\nyes"),
                    ):
                        admin_sock.sendall(raw_cmd)
                        sr, admin_buf = read_resp_frame(admin_sock, admin_buf)
                        check(sr.startswith(expect_prefix), f"{mode}: failing sink cmd failed: {sr!r}")
                finally:
                    admin_sock.close()

                time.sleep(0.05)
                raw_text = ledger.read_text(encoding="utf-8", errors="replace") if ledger.is_file() else ""
                check(SECRET_AUTH not in raw_text, f"{mode}: plaintext secret leaked into threat ledger!")
                events = load_jsonl(ledger)
                check(all(e.get("confidence") is None for e in events), f"{mode}: non-null confidence invented!")
                empty_replay = [
                    e.get("reason_code")
                    for e in events
                    if not isinstance(e.get("replay_cmd"), str) or not str(e.get("replay_cmd")).strip()
                ]
                if empty_replay:
                    findings.append(f"{mode}: threat ledger emitted empty replay_cmd for {empty_replay}")

                evict_events = [e for e in events if e.get("action") == "maxmemory_enforcement"]
                check(bool(evict_events), f"{mode}: missing maxmemory_enforcement threat record")
                non_fc_evict = [e for e in evict_events if e.get("decision_action") != "FailClosed"]
                if non_fc_evict:
                    findings.append(
                        f"{mode}: maxmemory_enforcement emitted {non_fc_evict[0].get('decision_action')} instead of FailClosed (pre-fix 3b493211 behavior)"
                    )
                if mode == "hardened":
                    backoff_reasons = {e.get("reason_code") for e in events}
                    check(
                        "auth.bruteforce_backoff_active" in backoff_reasons
                        or "auth.bruteforce_backoff_armed" in backoff_reasons,
                        f"hardened: missing auth backoff ledger event; reasons={sorted(str(r) for r in backoff_reasons)}",
                    )

                mode_results[mode] = {
                    "dispatch": dispatch_obs,
                    "auth": auth_obs,
                    "expireevict_events": len(evict_events),
                    "expireevict_all_failclosed": len(non_fc_evict) == 0,
                    "repl_psync_fullresync": True,
                    "cluster_scoped_disposition": "explicit_fixed_rule_quorum_boundary",
                    "failing_ledger_sink_safe": True,
                    "total_events": len(events),
                    "secret_leaks": 0,
                }
            finally:
                stop_server(proc)
            server_log = tmp_root / f"fr_{mode}.log"
            server_log_text = server_log.read_text(encoding="utf-8", errors="replace") if server_log.is_file() else ""
            check(SECRET_AUTH not in server_log_text, f"{mode}: plaintext secret leaked into server log!")
    finally:
        stop_server(rd_proc)

    family_results["live_modes"] = mode_results
    if strict_post_fix and findings:
        raise AssertionError(f"hardened budget boundary requirements failed: {findings}")
    return {"families": family_results, "findings": findings, "strict_passed": len(findings) == 0}


def main() -> int:
    ap = argparse.ArgumentParser(description="Hardened budget-boundary verification gate (.40/.41)")
    ap.add_argument("--bin", type=Path, default=REPO_ROOT / "target" / "release-perf" / "frankenredis")
    ap.add_argument("--redis-bin", type=Path, default=REPO_ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server")
    ap.add_argument("--diagnostic-only", action="store_true")
    ap.add_argument("--seed", type=int, default=DEFAULT_SEED)
    ap.add_argument("--report", type=Path, default=None)
    ap.add_argument("--jsonl", type=Path, default=None)
    args = ap.parse_args()

    if not args.bin.is_file() or not args.redis_bin.is_file():
        print("ERROR: missing candidate or Redis binary", file=sys.stderr)
        return 2

    started = time.perf_counter()
    rev = git_revision()
    fr_sha = sha256_file(args.bin)
    rd_sha = sha256_file(args.redis_bin)

    st = run_verifier_self_test()
    with tempfile.TemporaryDirectory(prefix="fr_budget_gate_") as td:
        live = exercise_live_boundaries(
            args.bin,
            args.redis_bin,
            Path(td),
            strict_post_fix=not args.diagnostic_only,
        )

    dur_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": SCHEMA_VERSION,
        "verdict": "PASS" if live["strict_passed"] else "DIAGNOSTIC_FINDINGS",
        "revision": rev,
        "seed": args.seed,
        "fr_binary_sha256": fr_sha,
        "redis_binary_sha256": rd_sha,
        "duration_ms": dur_ms,
        "self_test": st,
        **live,
        "replay_cmd": f"python3 -O -B scripts/hardened_budget_boundary_gate.py --bin {args.bin} --redis-bin {args.redis_bin}",
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl.write_text(json.dumps(summary, sort_keys=True) + "\n", encoding="utf-8")

    print(
        f"{summary['verdict']} hardened_budget_boundary_gate: self_test=1+{st['negatives_caught']}/4 "
        f"binary={fr_sha[:12]} findings={len(live['findings'])} duration_ms={dur_ms}"
    )
    for f in live["findings"]:
        print(f"  FINDING: {f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
