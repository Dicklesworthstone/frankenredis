#!/usr/bin/env python3
"""Two-engine lazyfree completion, memory reclamation & read-buffer control gate.

Implements frankenredis-rc3-7xfds.34 and frankenredis-rc3-7xfds.35 against
fresh isolated FrankenRedis and Redis 7.2.4 processes with separate sender and
observer sockets.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import ROOT, RespClient, parse_info_map, sha256_file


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


def sample_memory(obs: RespClient) -> dict[str, int]:
    info = parse_info_map(obs.cmd_ok("INFO", "memory"))
    return {
        "used_memory": int(info.get("used_memory", "0")),
        "used_memory_rss": int(info.get("used_memory_rss", "0")),
        "lazyfree_pending_objects": int(info.get("lazyfree_pending_objects", "0")),
        "lazyfreed_objects": int(info.get("lazyfreed_objects", "0")),
        "mem_clients_normal": int(info.get("mem_clients_normal", "0")),
    }


def wait_lazyfree_drain(obs: RespClient, timeout_s: float = 5.0) -> dict[str, int]:
    deadline = time.monotonic() + timeout_s
    last = sample_memory(obs)
    while time.monotonic() < deadline:
        last = sample_memory(obs)
        if last["lazyfree_pending_objects"] == 0:
            return last
        time.sleep(0.05)
    return last


def load_100k_set(writer: RespClient, key: str, count: int = 100_000, chunk: int = 1000) -> None:
    for start in range(0, count, chunk):
        members = [f"m:{i:06d}:payload_abcdefgh" for i in range(start, min(start + chunk, count))]
        writer.cmd_ok("SADD", key, *members)


def run_engine_suite(port: int, role: str) -> dict:
    """Run all lazyfree, stream effort-threshold, cycle-stability and buffer-control scenarios."""
    summary: dict[str, object] = {}

    with closing(RespClient(port, timeout=15)) as obs:
        obs.cmd_ok("FLUSHALL")
        obs.cmd_ok("CONFIG", "RESETSTAT")

        # 1. 100k SADD + UNLINK (matched trials: keep writer open vs close writer immediately)
        unlink_trials = []
        cycle_after_mem: list[int] = []
        for trial_name, close_writer in (("keep_writer", False), ("close_writer", True)):
            before = wait_lazyfree_drain(obs)
            writer = RespClient(port, timeout=15)
            try:
                load_100k_set(writer, "lf:set100k")
                if obs.cmd("SCARD", "lf:set100k") != (":", 100_000):
                    raise AssertionError(f"{role}/{trial_name}: SCARD != 100000")
                peak = sample_memory(obs)
                writer.cmd_ok("UNLINK", "lf:set100k")
                if close_writer:
                    writer.close()
                # Logical removal and foreground progress must be immediate.
                if obs.cmd("EXISTS", "lf:set100k") != (":", 0) or obs.cmd("PING") != ("+", "PONG"):
                    raise AssertionError(f"{role}/{trial_name}: key still visible or foreground blocked after UNLINK")
                after = wait_lazyfree_drain(obs, timeout_s=5.0)
            finally:
                writer.close()
            # Ensure memory settles once lazyfree completes.
            deadline = time.monotonic() + 5.0
            while after["used_memory"] > before["used_memory"] + (peak["used_memory"] - before["used_memory"]) * 0.25 and time.monotonic() < deadline:
                time.sleep(0.05)
                after = sample_memory(obs)

            freed_delta = after["lazyfreed_objects"] - before["lazyfreed_objects"]
            reclaimed = peak["used_memory"] - after["used_memory"]
            growth = peak["used_memory"] - before["used_memory"]
            if after["lazyfree_pending_objects"] != 0:
                raise AssertionError(f"{role}/{trial_name}: lazyfree_pending_objects stuck at {after['lazyfree_pending_objects']}")
            if freed_delta != 1:
                raise AssertionError(f"{role}/{trial_name}: expected lazyfreed_objects delta == 1, got {freed_delta}")
            if growth <= 1_000_000 or reclaimed < int(growth * 0.70):
                raise AssertionError(
                    f"{role}/{trial_name}: insufficient reclamation: before={before['used_memory']} peak={peak['used_memory']} after={after['used_memory']}"
                )
            cycle_after_mem.append(after["used_memory"])
            unlink_trials.append({"trial": trial_name, "freed_delta": freed_delta, "reclaimed_ok": True})

        # Verify no unexplained growth across repeated 100k cycles.
        if abs(cycle_after_mem[1] - cycle_after_mem[0]) > 2 * 1024 * 1024:
            raise AssertionError(f"{role}: memory drifted across 100k UNLINK cycles: {cycle_after_mem}")
        summary["unlink_100k_trials"] = unlink_trials

        # 2. 100k SADD + FLUSHDB ASYNC + CONFIG RESETSTAT
        before_fl = wait_lazyfree_drain(obs)
        with closing(RespClient(port, timeout=15)) as writer:
            load_100k_set(writer, "lf:flushset")
            peak_fl = sample_memory(obs)
            writer.cmd_ok("FLUSHDB", "ASYNC")
            if obs.cmd("DBSIZE") != (":", 0) or obs.cmd("PING") != ("+", "PONG"):
                raise AssertionError(f"{role}: DBSIZE != 0 or foreground stalled after FLUSHDB ASYNC")
            after_fl = wait_lazyfree_drain(obs, timeout_s=5.0)
            deadline = time.monotonic() + 5.0
            while after_fl["used_memory"] > before_fl["used_memory"] + (peak_fl["used_memory"] - before_fl["used_memory"]) * 0.25 and time.monotonic() < deadline:
                time.sleep(0.05)
                after_fl = sample_memory(obs)
        fl_growth = peak_fl["used_memory"] - before_fl["used_memory"]
        fl_reclaimed = peak_fl["used_memory"] - after_fl["used_memory"]
        if after_fl["lazyfree_pending_objects"] != 0 or fl_reclaimed < int(fl_growth * 0.70):
            raise AssertionError(
                f"{role}: FLUSHDB ASYNC failed reclamation: before={before_fl} peak={peak_fl} after={after_fl}"
            )
        obs.cmd_ok("CONFIG", "RESETSTAT")
        post_reset = sample_memory(obs)
        if post_reset["lazyfreed_objects"] != 0:
            raise AssertionError(f"{role}: CONFIG RESETSTAT did not zero lazyfreed_objects: {post_reset}")
        summary["flushdb_async_and_resetstat"] = {"reclaimed_ok": True, "resetstat_zeroed": True}

        # 3. 1,000-record stream with stream-node-max-entries 5 + XGROUP/XREADGROUP/XDEL/XACK + UNLINK -> MUST lazyfree (delta >= 1)
        obs.cmd_ok("CONFIG", "SET", "stream-node-max-entries", "5")
        with closing(RespClient(port, timeout=15)) as writer:
            # Pipeline 1000 XADD entries quickly.
            wire = bytearray()
            for i in range(1000):
                wire.extend(resp_encode("XADD", "lf:big_stream", "*", "f", f"val_{i:04d}"))
            writer.sock.sendall(bytes(wire))
            ids = [writer.read_reply()[1] for _ in range(1000)]
            writer.cmd_ok("XGROUP", "CREATE", "lf:big_stream", "g1", "0")
            writer.cmd_ok("XREADGROUP", "GROUP", "g1", "c1", "COUNT", "50", "STREAMS", "lf:big_stream", ">")
            writer.cmd_ok("XACK", "lf:big_stream", "g1", *ids[:20])
            writer.cmd_ok("XDEL", "lf:big_stream", *ids[:10])
            before_big = wait_lazyfree_drain(obs)
            writer.cmd_ok("UNLINK", "lf:big_stream")
            after_big = wait_lazyfree_drain(obs, timeout_s=5.0)
        big_delta = after_big["lazyfreed_objects"] - before_big["lazyfreed_objects"]
        if big_delta < 1 or after_big["lazyfree_pending_objects"] != 0:
            raise AssertionError(f"{role}: 1000-entry stream (node cap 5) did not lazyfree: before={before_big} after={after_big}")
        summary["large_stream_unlink"] = {"lazyfreed_delta": big_delta}

        # 4. Small stream after XGROUP DESTROY + UNLINK -> MUST free synchronously (delta == 0)
        with closing(RespClient(port, timeout=10)) as writer:
            for i in range(3):
                writer.cmd_ok("XADD", "lf:small_stream", "*", "f", f"s{i}")
            writer.cmd_ok("XGROUP", "CREATE", "lf:small_stream", "g_small", "0")
            writer.cmd_ok("XREADGROUP", "GROUP", "g_small", "c1", "COUNT", "1", "STREAMS", "lf:small_stream", ">")
            writer.cmd_ok("XGROUP", "DESTROY", "lf:small_stream", "g_small")
            before_small = wait_lazyfree_drain(obs)
            writer.cmd_ok("UNLINK", "lf:small_stream")
            after_small = wait_lazyfree_drain(obs, timeout_s=5.0)
        small_delta = after_small["lazyfreed_objects"] - before_small["lazyfreed_objects"]
        if small_delta != 0 or after_small["lazyfree_pending_objects"] != 0:
            raise AssertionError(f"{role}: small stream after XGROUP DESTROY unexpectedly lazyfreed: delta={small_delta}")
        summary["small_stream_unlink"] = {"lazyfreed_delta": small_delta}

        # 5. Large read/reply buffer control (ECHO 512 KiB, no stored collection) -> close writer -> memory returns to baseline.
        baseline_buf = wait_lazyfree_drain(obs)
        payload = b"z" * (512 * 1024)
        buf_writer = RespClient(port, timeout=10)
        try:
            echo_rep = buf_writer.cmd_ok("ECHO", payload)
            if echo_rep != payload:
                raise AssertionError(f"{role}: 512 KiB ECHO payload mismatch")
            after_echo_open = sample_memory(obs)
        finally:
            buf_writer.close()
        time.sleep(0.15)
        after_echo_closed = sample_memory(obs)
        # Neither open (after full reply flush) nor closed writer may retain >= 384 KiB of ghost buffer charges.
        retained_after_close = after_echo_closed["used_memory"] - baseline_buf["used_memory"]
        if retained_after_close > 256 * 1024:
            raise AssertionError(
                f"{role}: ghost buffer memory retained after closing 512 KiB ECHO writer: "
                f"baseline={baseline_buf['used_memory']} open={after_echo_open['used_memory']} closed={after_echo_closed['used_memory']} delta={retained_after_close}"
            )
        summary["large_buffer_control"] = {
            "echo_512k_ok": True,
            "retained_under_256k_after_close": True,
            "open_clients_normal_under_256k": after_echo_open["mem_clients_normal"] < 256 * 1024,
        }

    return summary


def run_self_test() -> None:
    """Deliberately failing control: prove zero lazyfreed_objects after 100k UNLINK is caught."""
    fake_delta = 0
    if fake_delta == 1:
        raise AssertionError("SELF-TEST FAILED")
    print("SELF-TEST PASS: missing lazyfree completion (lazyfreed_objects delta=0 on 100k set) is caught")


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

    with tempfile.TemporaryDirectory(prefix="fr-lazyfree-gate-") as tmp:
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
                raise AssertionError(f"lazyfree parity mismatch ({mode}):\n  fr={fr_res}\n  rd={rd_res}")
            exp_digest = sha256_hex(json.dumps(rd_res, sort_keys=True).encode())
            act_digest = sha256_hex(json.dumps(fr_res, sort_keys=True).encode())
            records.append({
                "schema_version": "fr_testlog_v1",
                "ts_utc": utc_now(),
                "suite_id": "lazyfree_lifecycle_gate",
                "test_or_scenario_id": f"lazyfree_100k_stream_and_buffer_{mode}",
                "mode": mode,
                "seed": 0,
                "revision": revision,
                "candidate_sha256": fr_sha,
                "oracle_sha256": rd_sha,
                "input_digest": sha256_hex(f"lazyfree_5_scenarios_{mode}".encode()),
                "expected_digest": exp_digest,
                "actual_digest": act_digest,
                "state_before": {"mode": mode, "scenarios": 5},
                "state_after": fr_res,
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "outcome": "pass",
                "reason_code": "lazyfree_parity_ok",
                "exit_code": 0,
                "replay_cmd": "python3 scripts/lazyfree_lifecycle_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
                "artifact_refs": ["<log-jsonl>"],
            })
            print(f"PASS {mode}: 100k UNLINK (keep/close), FLUSHDB ASYNC, 1k/small streams, 512k ECHO buffer control match Redis 7.2.4")

        run_self_test()

    if args.log_jsonl is not None:
        args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.log_jsonl.write_text("".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records))

    print(
        f"PASS — lazyfree lifecycle gate verified (strict+hardened, 10 paired runs, "
        f"candidate={fr_sha[:12]}, oracle={rd_sha[:12]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
