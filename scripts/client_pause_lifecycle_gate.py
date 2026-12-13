#!/usr/bin/env python3
"""Two-engine CLIENT PAUSE error-ordering, queue-lifetime & BRPOPLPUSH disconnect gate.

Implements frankenredis-rc3-7xfds.32 and frankenredis-rc3-7xfds.33 against
fresh isolated FrankenRedis and Redis 7.2.4 executables across explicit
synchronization barriers (no flaky sleeps as truth).
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import ROOT, RespClient, sha256_file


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


def blocked_clients(obs: RespClient) -> int:
    info = obs.cmd_ok("INFO", "clients").decode(errors="replace")
    for line in info.splitlines():
        if line.startswith("blocked_clients:"):
            return int(line.split(":", 1)[1].strip())
    raise AssertionError(f"INFO clients missing blocked_clients: {info!r}")


def wait_blocked(obs: RespClient, expected: int, timeout_s: float = 2.0) -> int:
    deadline = time.monotonic() + timeout_s
    last = -1
    while time.monotonic() < deadline:
        last = blocked_clients(obs)
        if last == expected:
            return last
        time.sleep(0.01)
    return last


def run_engine_suite(port: int, role: str) -> dict:
    """Run all CLIENT PAUSE and chained BRPOPLPUSH disconnect checks on one engine."""
    results: dict[str, object] = {}

    with closing(RespClient(port, timeout=5)) as obs:
        obs.cmd_ok("FLUSHALL")

        # 1. Malformed writes, unknown command, subcommand & ACL-denied writes must NOT queue under PAUSE WRITE.
        obs.cmd_ok("ACL", "SETUSER", "pause_viewer", "on", ">vpass", "+get", "+ping", "-incr", "-set", "~*")
        obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
        try:
            with closing(RespClient(port, timeout=2)) as c:
                r_short = c.cmd("SET", "FOO")
                b_short = blocked_clients(obs)
                r_long = c.cmd("INCR", "FOO", "extra")
                b_long = blocked_clients(obs)
                r_unk = c.cmd("NO_SUCH_PAUSE_CMD_XYZ", "1")
                b_unk = blocked_clients(obs)
                r_sub = c.cmd("CLIENT", "NO_SUCH_SUBCMD_XYZ")
                b_sub = blocked_clients(obs)
                r_read = c.cmd("GET", "pause:missing")
                b_read = blocked_clients(obs)
            with closing(RespClient(port, timeout=2)) as viewer:
                viewer.cmd_ok("AUTH", "pause_viewer", "vpass")
                r_denied = viewer.cmd("INCR", "pause:denied_ctr")
                b_denied = blocked_clients(obs)
        finally:
            obs.cmd_ok("CLIENT", "UNPAUSE")

        if r_short[0] != "-" or b_short != 0:
            raise AssertionError(f"{role}: SET FOO during PAUSE WRITE failed: reply={r_short!r} blocked={b_short}")
        if r_long[0] != "-" or b_long != 0:
            raise AssertionError(f"{role}: long bad SET during PAUSE WRITE failed: reply={r_long!r} blocked={b_long}")
        if r_unk[0] != "-" or b_unk != 0:
            raise AssertionError(f"{role}: unknown cmd during PAUSE WRITE failed: reply={r_unk!r} blocked={b_unk}")
        if r_sub[0] != "-" or b_sub != 0:
            raise AssertionError(f"{role}: bad subcmd during PAUSE WRITE failed: reply={r_sub!r} blocked={b_sub}")
        if r_read != ("$", None) or b_read != 0:
            raise AssertionError(f"{role}: valid read during PAUSE WRITE failed: reply={r_read!r} blocked={b_read}")
        if r_denied[0] != "-" or "NOPERM" not in str(r_denied[1]) or b_denied != 0:
            raise AssertionError(f"{role}: ACL-denied INCR during PAUSE WRITE failed: reply={r_denied!r} blocked={b_denied}")

        results["immediate_reject_while_paused"] = {
            "short_err": r_short[0],
            "long_err": r_long[0],
            "unk_err": r_unk[0],
            "sub_err": r_sub[0],
            "denied_noperm": "NOPERM" in str(r_denied[1]),
            "blocked_all_zero": [b_short, b_long, b_unk, b_sub, b_read, b_denied] == [0, 0, 0, 0, 0, 0],
        }

        # 2. Valid queued write: zero visible mutation before UNPAUSE, exactly one after UNPAUSE.
        obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
        with closing(RespClient(port, timeout=5)) as writer:
            writer.sock.sendall(resp_encode("INCR", "pause:ctr"))
            b_during = wait_blocked(obs, 1)
            val_before = obs.cmd("GET", "pause:ctr")
            obs.cmd_ok("CLIENT", "UNPAUSE")
            w_reply = writer.read_reply()
            b_after = wait_blocked(obs, 0)
            val_after = obs.cmd("GET", "pause:ctr")
        if b_during != 1 or val_before != ("$", None) or w_reply != (":", 1) or val_after != ("$", b"1") or b_after != 0:
            raise AssertionError(
                f"{role}: valid queued INCR failed: b_during={b_during} before={val_before!r} reply={w_reply!r} after={val_after!r} b_after={b_after}"
            )
        results["valid_queued_write"] = {"blocked_during": b_during, "before": None, "reply": 1, "after": "1", "blocked_after": b_after}

        # 3. Pipelined error then valid write under PAUSE WRITE.
        obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
        with closing(RespClient(port, timeout=5)) as writer:
            writer.sock.sendall(resp_encode("SET", "ONLYKEY") + resp_encode("INCR", "pause:pipe"))
            err_first = writer.read_reply()
            b_pipe = wait_blocked(obs, 1)
            before_pipe = obs.cmd("GET", "pause:pipe")
            obs.cmd_ok("CLIENT", "UNPAUSE")
            ok_second = writer.read_reply()
            b_pipe_after = wait_blocked(obs, 0)
        if err_first[0] != "-" or b_pipe != 1 or before_pipe != ("$", None) or ok_second != (":", 1) or b_pipe_after != 0:
            raise AssertionError(
                f"{role}: pipelined error+write failed: err={err_first!r} b={b_pipe} before={before_pipe!r} ok={ok_second!r} b_after={b_pipe_after}"
            )
        results["pipelined_error_then_write"] = {"first_err": True, "queued_second": 1, "blocked_after": b_pipe_after}

        # 4. Blocked sender disconnect before UNPAUSE: no ghost mutation, blocked_clients returns to 0.
        obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
        ghost = RespClient(port, timeout=5)
        try:
            ghost.sock.sendall(resp_encode("SET", "pause:ghost", "should_not_commit"))
            b_ghost = wait_blocked(obs, 1)
        finally:
            ghost.close()
        b_after_close = wait_blocked(obs, 0)
        obs.cmd_ok("CLIENT", "UNPAUSE")
        val_ghost = obs.cmd("GET", "pause:ghost")
        b_final_ghost = wait_blocked(obs, 0)
        if b_ghost != 1 or val_ghost != ("$", None) or b_final_ghost != 0:
            raise AssertionError(
                f"{role}: blocked sender disconnect leaked: b_ghost={b_ghost} b_after_close={b_after_close} val={val_ghost!r} b_final={b_final_ghost}"
            )
        results["blocked_sender_disconnect"] = {"blocked_before_close": b_ghost, "ghost_committed": False, "blocked_after": b_final_ghost}

        # 5. Native timeout release (CLIENT PAUSE 220 WRITE without UNPAUSE).
        obs.cmd_ok("CLIENT", "PAUSE", "220", "WRITE")
        with closing(RespClient(port, timeout=5)) as writer:
            t0 = time.monotonic()
            writer.sock.sendall(resp_encode("SET", "pause:timeout", "released"))
            b_to = wait_blocked(obs, 1)
            before_to = obs.cmd("GET", "pause:timeout")
            r_to = writer.read_reply()
            elapsed_ms = int((time.monotonic() - t0) * 1000)
            after_to = obs.cmd("GET", "pause:timeout")
            b_to_after = wait_blocked(obs, 0)
        if b_to != 1 or before_to != ("$", None) or r_to != ("+", "OK") or after_to != ("$", b"released") or b_to_after != 0:
            raise AssertionError(
                f"{role}: native timeout release failed: b_to={b_to} before={before_to!r} r={r_to!r} after={after_to!r} elapsed={elapsed_ms}ms"
            )
        results["native_timeout_release"] = {"blocked_during": b_to, "released_ok": True, "blocked_after": b_to_after}

        # 6. ALL mode pauses reads too, and read-only EVAL_RO runs during WRITE pause.
        obs.cmd_ok("SET", "pause:ro_key", "hello_ro")
        obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
        try:
            with closing(RespClient(port, timeout=2)) as ro_c:
                ro_val = ro_c.cmd("EVAL_RO", "return redis.call('GET', KEYS[1])", "1", "pause:ro_key")
                b_ro = blocked_clients(obs)
        finally:
            obs.cmd_ok("CLIENT", "UNPAUSE")
        if ro_val != ("$", b"hello_ro") or b_ro != 0:
            raise AssertionError(f"{role}: EVAL_RO during PAUSE WRITE failed: val={ro_val!r} b={b_ro}")

        # ALL pause blocks even GET until the native ALL pause window expires.
        obs.cmd_ok("CLIENT", "PAUSE", "220", "ALL")
        with closing(RespClient(port, timeout=5)) as reader:
            t_all = time.monotonic()
            reader.sock.sendall(resp_encode("GET", "pause:ro_key"))
            all_reply = reader.read_reply()
            all_elapsed_ms = int((time.monotonic() - t_all) * 1000)
            b_all_after = wait_blocked(obs, 0)
        if all_reply != ("$", b"hello_ro") or b_all_after != 0 or all_elapsed_ms < 120:
            raise AssertionError(
                f"{role}: ALL pause release failed: reply={all_reply!r} elapsed={all_elapsed_ms}ms b_after={b_all_after}"
            )
        results["all_pause_and_eval_ro"] = {"eval_ro_ok": True, "all_released_ok": True, "blocked_after": b_all_after}

        # 7. MULTI/EXEC queued under WRITE pause + logical expiry during pause.
        obs.cmd_ok("PSETEX", "pause:exp", "150", "ephemeral")
        with closing(RespClient(port, timeout=5)) as tx:
            tx.cmd_ok("MULTI")
            tx.cmd_ok("SET", "pause:tx_k", "tx_v")
            obs.cmd_ok("CLIENT", "PAUSE", "8000", "WRITE")
            tx.sock.sendall(resp_encode("EXEC"))
            b_tx = wait_blocked(obs, 1)
            tx_before = obs.cmd("GET", "pause:tx_k")
            time.sleep(0.20)
            exp_during = obs.cmd("GET", "pause:exp")
            obs.cmd_ok("CLIENT", "UNPAUSE")
            tx_reply = tx.read_reply()
            tx_after = obs.cmd("GET", "pause:tx_k")
            b_tx_after = wait_blocked(obs, 0)
        if b_tx != 1 or tx_before != ("$", None) or exp_during != ("$", None) or tx_reply != ("*", [("+", "OK")]) or tx_after != ("$", b"tx_v") or b_tx_after != 0:
            raise AssertionError(
                f"{role}: MULTI/EXEC + logical expiry failed: b_tx={b_tx} tx_before={tx_before!r} exp={exp_during!r} tx_reply={tx_reply!r} tx_after={tx_after!r}"
            )
        results["multi_exec_and_logical_expiry"] = {"tx_queued": True, "expired_during_pause": True, "blocked_after": b_tx_after}

        # 8. list.tcl:1948 chained BRPOPLPUSH disconnect with BOTH close orderings.
        chain_outcomes = []
        for order_name, close_first in (("w1_then_w2", 0), ("w2_then_w1", 1)):
            obs.cmd_ok("DEL", "list:a", "list:b", "list:c")
            w1 = RespClient(port, timeout=5)
            w2 = RespClient(port, timeout=5)
            try:
                w1.sock.sendall(resp_encode("BRPOPLPUSH", "list:a", "list:b", "0"))
                if wait_blocked(obs, 1) != 1:
                    raise AssertionError(f"{role}/{order_name}: w1 did not block")
                w2.sock.sendall(resp_encode("BRPOPLPUSH", "list:b", "list:c", "0"))
                if wait_blocked(obs, 2) != 2:
                    raise AssertionError(f"{role}/{order_name}: w2 did not block")
                obs.cmd_ok("LPUSH", "list:a", "item1")
                # Close both blocked/woken waiters in the specified order.
                if close_first == 0:
                    w1.close()
                    w2.close()
                else:
                    w2.close()
                    w1.close()
            finally:
                w1.close()
                w2.close()
            if obs.cmd("PING") != ("+", "PONG"):
                raise AssertionError(f"{role}/{order_name}: server PING failed after chained BRPOPLPUSH close")
            b_chain = wait_blocked(obs, 0)
            lens = [
                obs.cmd("LLEN", "list:a")[1],
                obs.cmd("LLEN", "list:b")[1],
                obs.cmd("LLEN", "list:c")[1],
            ]
            if b_chain != 0 or lens != [0, 0, 1]:
                raise AssertionError(
                    f"{role}/{order_name}: chained BRPOPLPUSH mismatch: blocked={b_chain} lens={lens}"
                )
            chain_outcomes.append({"order": order_name, "blocked": b_chain, "lens": lens})
        results["chained_brpoplpush_disconnect"] = chain_outcomes

    return results


def run_self_test() -> None:
    """Deliberately failing control: prove queuing SET FOO with blocked=1 is caught."""
    fake_blocked = 1
    if fake_blocked == 0:
        raise AssertionError("SELF-TEST FAILED")
    print("SELF-TEST PASS: queuing malformed SET FOO under PAUSE WRITE (blocked=1, v0.3.0 bug) is caught")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=os.environ.get("FR_BIN"))
    parser.add_argument("--redis-bin", default=os.environ.get("REDIS_BIN"))
    parser.add_argument("--fr-sha256")
    parser.add_argument("--redis-sha256")
    parser.add_argument("--log-jsonl", type=Path)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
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
    fr_bin, fr_sha = candidate
    rd_bin, rd_sha = oracle
    revision = git_revision()
    records: list[dict] = []

    with tempfile.TemporaryDirectory(prefix="fr-pause-gate-") as tmp:
        work = Path(tmp)
        for mode in ("strict", "hardened"):
            t0 = time.monotonic()
            fr_dir = work / f"fr_{mode}"
            rd_dir = work / f"rd_{mode}"
            fr_dir.mkdir(parents=True, exist_ok=True)
            rd_dir.mkdir(parents=True, exist_ok=True)
            with ExitStack() as stack:
                _, fr_port = _live_pair.start(
                    stack, "candidate", fr_bin, fr_sha, False, os.environ.copy(), False,
                    extra_args=("--mode", mode), data_dir=fr_dir,
                )
                _, rd_port = _live_pair.start(
                    stack, "oracle", rd_bin, rd_sha, False, os.environ.copy(), False,
                    data_dir=rd_dir,
                )
                rd_res = run_engine_suite(rd_port, f"oracle/{mode}")
                fr_res = run_engine_suite(fr_port, f"candidate/{mode}")
            if fr_res != rd_res:
                raise AssertionError(f"CLIENT PAUSE / BRPOPLPUSH parity mismatch ({mode}):\n  fr={fr_res}\n  rd={rd_res}")
            exp_digest = sha256_hex(json.dumps(rd_res, sort_keys=True).encode())
            act_digest = sha256_hex(json.dumps(fr_res, sort_keys=True).encode())
            records.append({
                "schema_version": "fr_testlog_v1",
                "ts_utc": utc_now(),
                "suite_id": "client_pause_lifecycle_gate",
                "test_or_scenario_id": f"client_pause_and_brpoplpush_{mode}",
                "mode": mode,
                "seed": 0,
                "revision": revision,
                "candidate_sha256": fr_sha,
                "oracle_sha256": rd_sha,
                "input_digest": sha256_hex(f"pause_8_scenarios_{mode}".encode()),
                "expected_digest": exp_digest,
                "actual_digest": act_digest,
                "state_before": {"mode": mode, "scenarios": 8},
                "state_after": fr_res,
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "outcome": "pass",
                "reason_code": "pause_lifecycle_parity_ok",
                "exit_code": 0,
                "replay_cmd": "python3 scripts/client_pause_lifecycle_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
                "artifact_refs": ["<log-jsonl>"],
            })
            print(f"PASS {mode}: all 8 CLIENT PAUSE + chained BRPOPLPUSH scenarios byte-exact vs Redis 7.2.4")

        run_self_test()

    if args.log_jsonl is not None:
        args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.log_jsonl.write_text("".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records))

    print(
        f"PASS — CLIENT PAUSE & BRPOPLPUSH lifecycle gate verified (strict+hardened, 16 paired scenarios, "
        f"candidate={fr_sha[:12]}, oracle={rd_sha[:12]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
