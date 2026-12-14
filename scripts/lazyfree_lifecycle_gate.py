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
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import ROOT, RespClient, RespError, parse_info_map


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
    return {key: int(info[key]) for key in (
        "used_memory", "used_memory_rss", "lazyfree_pending_objects",
        "lazyfreed_objects", "mem_clients_normal",
    )}


def wait_lazyfree_drain(obs: RespClient, timeout_s: float = 5.0) -> dict[str, int]:
    deadline = time.monotonic() + timeout_s
    last = sample_memory(obs)
    while last["lazyfree_pending_objects"]:
        if time.monotonic() >= deadline:
            raise AssertionError(f"lazyfree queue did not drain: {last}")
        time.sleep(0.01)
        last = sample_memory(obs)
    return last


def require_completion(label: str, before: dict, after: dict, expected: int) -> int:
    delta = after["lazyfreed_objects"] - before["lazyfreed_objects"]
    if after["lazyfree_pending_objects"] or delta != expected:
        raise AssertionError(f"{label}: expected {expected} completions, got {delta}, "
                             f"pending={after['lazyfree_pending_objects']}")
    return delta


def load_100k_set(writer: RespClient, key: str, count: int = 100_000, chunk: int = 1000) -> None:
    for start in range(0, count, chunk):
        members = [f"m:{i:06d}:payload_abcdefgh" for i in range(start, min(start + chunk, count))]
        writer.cmd_ok("SADD", key, *members)


def check_wide_request(obs, port, pid, operation, samples):
    """Keep the original writer alive across the upstream reclamation bound."""
    def observe(phase):
        memory = sample_memory(obs)
        client = obs.cmd_ok("CLIENT", "LIST", "ID", writer_id)
        fields = dict(part.split(b"=", 1) for part in client.split() if b"=" in part)
        item = {"trial": operation, "phase": phase, **memory, "keys": obs.cmd_ok("DBSIZE"),
                "writer_open": bool(client), "elapsed_ms": (time.monotonic_ns() - start) // 1_000_000}
        if client:
            if fields.get(b"id") != writer_id.encode():
                raise AssertionError("CLIENT LIST returned a different writer")
            for name in ("qbuf", "qbuf-free", "tot-mem"):
                item[name] = int(fields[name.encode()])
        if sys.platform == "linux":
            pages = Path(f"/proc/{pid}/statm").read_text().split()
            item["process_rss"] = int(pages[1]) * os.sysconf("SC_PAGE_SIZE")
        samples.append(item)
        return item

    obs.cmd_ok("FLUSHDB", "SYNC")
    wait_lazyfree_drain(obs)
    with closing(RespClient(port, timeout=15)) as writer:
        writer_id = str(writer.cmd_ok("CLIENT", "ID"))
        start = time.monotonic_ns()
        before = observe("before")
        members = [str(i) for i in range(100_000)]
        if operation == "EXISTS":
            # Same number of arguments and bytes as SADD myset 0 ... 99999.
            if writer.cmd("EXISTS", "key", *members) != (":", 0):
                raise AssertionError("read-only control found an existing key")
        elif writer.cmd("SADD", "myset", *members) != (":", 100_000):
            raise AssertionError("single-frame SADD did not add all members")
        peak = observe("peak")
        if operation != "EXISTS":
            if (obs.cmd("SCARD", "myset") != (":", 100_000)
                    or peak["used_memory"] <= before["used_memory"] + 1_000_000):
                raise AssertionError(f"{operation}: missing collection or uncharged growth")
            if operation == "UNLINK":
                if writer.cmd("UNLINK", "myset") != (":", 1):
                    raise AssertionError("UNLINK failed to detach the set")
            elif writer.cmd("FLUSHDB", "ASYNC") != ("+", "OK"):
                raise AssertionError("FLUSHDB ASYNC failed")
        removed = time.monotonic()
        first = observe("removed")
        if first["keys"] or obs.cmd("PING") != ("+", "PONG"):
            raise AssertionError(f"{operation}: keys remained visible or observer stalled")
        after = first
        deadline = removed + 5.0
        while True:
            if (not after["lazyfree_pending_objects"]
                    and after["used_memory"] < 2 * before["used_memory"]
                    and (operation == "EXISTS" or after["used_memory"] < peak["used_memory"])):
                break
            if time.monotonic() >= deadline:
                raise AssertionError(f"{operation}: writer-open memory did not settle: {after}")
            time.sleep(0.05)
            after = observe("waiting")
        require_completion(operation, before, after, int(operation != "EXISTS"))
        # A separate diagnostic sample, never the deadline for the Tcl assertion.
        time.sleep(max(0, removed + 1.0 - time.monotonic()))
        held = observe("writer-held")
        if not held["writer_open"]:
            raise AssertionError("writer disappeared during the retention measurement")
        require_completion(operation, before, held, int(operation != "EXISTS"))
    deadline = time.monotonic() + 2.0
    while observe("writer-closed")["writer_open"]:
        if time.monotonic() >= deadline:
            raise AssertionError("disconnected writer still reported by CLIENT LIST")
        time.sleep(0.01)
    obs.cmd_ok("CONFIG", "RESETSTAT")
    if observe("reset")["lazyfreed_objects"]:
        raise AssertionError("RESETSTAT left completed objects")


def run_engine_suite(port: int, role: str, pid: int, mode: str, samples: list) -> dict:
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
            with closing(RespClient(port, timeout=15)) as writer:
                load_100k_set(writer, "lf:set100k")
                if obs.cmd("SCARD", "lf:set100k") != (":", 100_000):
                    raise AssertionError(f"{role}/{trial_name}: SCARD != 100000")
                peak = sample_memory(obs)
                if writer.cmd("UNLINK", "lf:set100k") != (":", 1):
                    raise AssertionError(f"{role}/{trial_name}: failed UNLINK")
                if close_writer:
                    writer.close()
                # Logical removal and foreground progress must be immediate.
                if obs.cmd("EXISTS", "lf:set100k") != (":", 0) or obs.cmd("PING") != ("+", "PONG"):
                    raise AssertionError(f"{role}/{trial_name}: key still visible or foreground blocked after UNLINK")
                after = wait_lazyfree_drain(obs, timeout_s=5.0)
                # The keep-writer trial must not rely on disconnect to pass.
                deadline = time.monotonic() + 5.0
                target = before["used_memory"] + (peak["used_memory"] - before["used_memory"]) * 0.25
                while after["used_memory"] > target and time.monotonic() < deadline:
                    time.sleep(0.05)
                    after = sample_memory(obs)

            samples.append({"trial": trial_name, "before": before, "peak": peak, "after": after})
            freed_delta = require_completion(f"{role}/{trial_name}", before, after, 1)
            reclaimed = peak["used_memory"] - after["used_memory"]
            growth = peak["used_memory"] - before["used_memory"]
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
            if obs.cmd("SCARD", "lf:flushset") != (":", 100_000):
                raise AssertionError(f"{role}: incomplete FLUSHDB seed")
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
        samples.append({"trial": "flush", "before": before_fl, "peak": peak_fl, "after": after_fl})
        require_completion(f"{role}/FLUSHDB ASYNC", before_fl, after_fl, 1)
        if fl_growth <= 1_000_000 or fl_reclaimed < int(fl_growth * 0.70):
            raise AssertionError(
                f"{role}: FLUSHDB ASYNC failed reclamation: before={before_fl} peak={peak_fl} after={after_fl}"
            )
        obs.cmd_ok("CONFIG", "RESETSTAT")
        post_reset = sample_memory(obs)
        if post_reset["lazyfreed_objects"] != 0:
            raise AssertionError(f"{role}: CONFIG RESETSTAT did not zero lazyfreed_objects: {post_reset}")
        summary["flushdb_async_and_resetstat"] = {"reclaimed_ok": True, "resetstat_zeroed": True}

        # 3. A 1,000-record stream with pending deliveries is one detached key.
        obs.cmd_ok("CONFIG", "SET", "stream-node-max-entries", "5")
        with closing(RespClient(port, timeout=15)) as writer:
            # Pipeline 1000 XADD entries quickly.
            wire = bytearray()
            for i in range(1000):
                wire.extend(resp_encode("XADD", "lf:big_stream", "*", "f", f"val_{i:04d}"))
            writer.sock.sendall(bytes(wire))
            replies = [writer.read_reply() for _ in range(1000)]
            ids = [value for kind, value in replies if kind == "$" and value]
            if len(set(ids)) != 1000 or obs.cmd("XLEN", "lf:big_stream") != (":", 1000):
                raise AssertionError(f"{role}: incomplete stream population")
            writer.cmd_ok("XGROUP", "CREATE", "lf:big_stream", "g1", "0")
            writer.cmd_ok("XREADGROUP", "GROUP", "g1", "c1", "COUNT", "50", "STREAMS", "lf:big_stream", ">")
            if (writer.cmd("XACK", "lf:big_stream", "g1", *ids[:20]) != (":", 20)
                    or writer.cmd("XDEL", "lf:big_stream", *ids[:10]) != (":", 10)
                    or writer.cmd("XDEL", "lf:big_stream", *ids[20:30]) != (":", 10)
                    or obs.cmd_ok("XPENDING", "lf:big_stream", "g1")[0] != (":", 30)):
                raise AssertionError(f"{role}: unexpected stream pending list or deletion count")
            before_big = wait_lazyfree_drain(obs)
            if writer.cmd("UNLINK", "lf:big_stream") != (":", 1):
                raise AssertionError(f"{role}: large stream not removed")
            after_big = wait_lazyfree_drain(obs, timeout_s=5.0)
        samples.append({"trial": "large_stream", "before": before_big, "after": after_big})
        big_delta = require_completion(f"{role}/large stream", before_big, after_big, 1)
        summary["large_stream_unlink"] = {"lazyfreed_delta": big_delta}

        # 4. Small stream after XGROUP DESTROY + UNLINK -> MUST free synchronously (delta == 0)
        with closing(RespClient(port, timeout=10)) as writer:
            for i in range(3):
                writer.cmd_ok("XADD", "lf:small_stream", "*", "f", f"s{i}")
            writer.cmd_ok("XGROUP", "CREATE", "lf:small_stream", "g_small", "0")
            writer.cmd_ok("XREADGROUP", "GROUP", "g_small", "c1", "COUNT", "1", "STREAMS", "lf:small_stream", ">")
            if writer.cmd("XGROUP", "DESTROY", "lf:small_stream", "g_small") != (":", 1):
                raise AssertionError(f"{role}: small stream group still present")
            before_small = wait_lazyfree_drain(obs)
            if writer.cmd("UNLINK", "lf:small_stream") != (":", 1):
                raise AssertionError(f"{role}: small stream not removed")
            after_small = wait_lazyfree_drain(obs, timeout_s=5.0)
        samples.append({"trial": "small_stream", "before": before_small, "after": after_small})
        small_delta = require_completion(f"{role}/small stream", before_small, after_small, 0)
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
        samples.append({"trial": "echo", "before": baseline_buf, "open": after_echo_open,
                        "after": after_echo_closed})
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
        if mode == "strict":
            for operation in ("UNLINK", "FLUSHDB", "EXISTS"):
                check_wide_request(obs, port, pid, operation, samples)
            summary["single_request_members"] = 100_000
        _live_pair.require_server_pid(obs, pid)

    return summary


CACHE_FLUSH_CASES = (
    # Entries, lazyfree-lazy-user-flush, explicit mode, background completions.
    (64, "no", "ASYNC", 0), (65, "no", "aSyNc", 65),
    (65, "yes", "SYNC", 0), (65, "no", None, 0), (65, "yes", None, 65),
)


def cache_flush_trials(port, pid, samples):
    """Count scripts and registered functions, independent of library count."""
    trials = {}
    with closing(RespClient(port)) as writer, closing(RespClient(port)) as obs:
        _live_pair.require_server_pid(writer, pid)
        _live_pair.require_server_pid(obs, pid)
        for family in ("SCRIPT", "FUNCTION"):
            for count, default, mode, expected in CACHE_FLUSH_CASES:
                label = f"{family}/{count}/{default}/{mode or 'default'}"
                last = count - 1
                writer.cmd_ok("CONFIG", "SET", "lazyfree-lazy-user-flush", default)
                writer.cmd_ok("CONFIG", "RESETSTAT")
                if family == "SCRIPT":
                    for i in range(count):
                        digest = writer.cmd_ok("SCRIPT", "LOAD", f"return {i}")
                    if writer.cmd("SCRIPT", "LOAD", f"return {last}") != ("$", digest):
                        raise AssertionError(f"{label}: repeated load changed digest")
                    lookup = ("SCRIPT", "EXISTS", digest)
                    present, absent = ("*", [(":", 1)]), ("*", [(":", 0)])
                    field = "number_of_cached_scripts"
                    invalid = "ERR SCRIPT FLUSH only support SYNC|ASYNC option"
                else:
                    body = "#!lua name=lfcache\n" + "\n".join(
                        f"redis.register_function('lf_{i}',function(keys,args) return {i} end)"
                        for i in range(count))
                    if writer.cmd("FUNCTION", "LOAD", body) != ("$", b"lfcache"):
                        raise AssertionError(f"{label}: library not registered")
                    lookup = ("FCALL", f"lf_{last}", "0")
                    present, absent = (":", last), ("-", "ERR Function not found")
                    field = "number_of_functions"
                    invalid = "ERR FUNCTION FLUSH only supports SYNC|ASYNC option"

                before = wait_lazyfree_drain(obs)
                info = parse_info_map(obs.cmd_ok("INFO", "memory"))
                if (int(info[field]) != count or before["lazyfreed_objects"] != 0
                        or (family == "FUNCTION" and int(info["number_of_libraries"]) != 1)):
                    raise AssertionError(f"{label}: wrong registration count or stale completions")
                bad = writer.cmd(family, "FLUSH", b"\xff")
                if obs.cmd(*lookup) != present:
                    raise AssertionError(f"{label}: invalid mode changed the cache")
                command = (family, "FLUSH") if mode is None else (family, "FLUSH", mode)
                if writer.cmd(*command) != ("+", "OK") or obs.cmd(*lookup) != absent:
                    raise AssertionError(f"{label}: names still visible after flush")
                first = sample_memory(obs)
                # Reuse the digest or library immediately. Completing an earlier
                # job must never remove a registration in the live dictionary.
                if family == "SCRIPT":
                    writer.cmd_ok("SCRIPT", "LOAD", f"return {last}")
                    reused = present
                else:
                    writer.cmd_ok("FUNCTION", "LOAD", "#!lua name=lfcache\n"
                                  f"redis.register_function('lf_{last}',function() return -7 end)")
                    reused = (":", -7)
                after = wait_lazyfree_drain(obs)
                if obs.cmd(*lookup) != reused or obs.cmd("PING") != ("+", "PONG"):
                    raise AssertionError(f"{label}: reuse failed or observer unavailable")
                writer.cmd_ok(family, "FLUSH", "SYNC")
                cleanup = wait_lazyfree_drain(obs)
                require_completion(label + "/sync", after, cleanup, 0)
                delta = after["lazyfreed_objects"] - before["lazyfreed_objects"]
                trials[label] = {"completed": delta, "mode_error_ok": bad == ("-", invalid)}
                samples.append({"trial": label, "pid": pid, "before": before, "detached": first,
                                "after": after, "expected": expected, "completed": delta,
                                "mode_error": bad, "input_sha256": sha256_hex(resp_encode(*command))})
                if delta != expected or bad != ("-", invalid):
                    print(f"DIFF {label}: expected {expected} completions and {invalid!r}, "
                          f"got {delta} and {bad!r}")
    return trials


def server_delete_trials(port, pid, samples):
    """Compare live replies and completed work with the user policy set oppositely."""
    trials = {}
    members = [str(i) for i in range(1024)]
    expected = sorted(m.encode() for m in members)
    with closing(RespClient(port)) as writer, closing(RespClient(port)) as obs:
        _live_pair.require_server_pid(writer, pid)
        for enabled in ("no", "yes"):
            writer.cmd_ok("CONFIG", "SET", "lazyfree-lazy-server-del", enabled)
            writer.cmd_ok("CONFIG", "SET", "lazyfree-lazy-user-del", "yes" if enabled == "no" else "no")
            for command in (
                "SET k x", "SET k x XX", "SET k x NX", "SET k x KEEPTTL",
                "SET k x EX 30", "SET k x XX PX 30000", "SET k x NX PX 30000",
                "MSET k x", "GETSET k x", "SET k x GET", "COPY src k REPLACE",
                "RENAME src k", "RENAMENX src k", "RESTORE k 0 payload REPLACE",
                "SUNIONSTORE k empty", "SUNIONSTORE k other", "ZUNIONSTORE k 1 empty",
                "BITOP OR k src", "SUNION k", "SDIFF k other", "SINTER k", "SMEMBERS k",
                "SPOP k 0", "SPOP k 1", "SPOP k 853", "SPOP k 854", "SPOP k 1023",
                "SPOP k 1024", "SPOP k 1025", "DEL k", "UNLINK k",
            ):
                label = f"{enabled}/{command}"
                writer.cmd_ok("FLUSHDB", "SYNC")
                writer.cmd_ok("SET", "src", "x")
                writer.cmd_ok("SADD", "other", "unrelated")
                # Both strict and hardened modes can accept these same two frames.
                for start in (0, 512):
                    if writer.cmd("SADD", "k", *members[start:start+512]) != (":", 512):
                        raise AssertionError(f"{label}: seed failed")
                if writer.cmd("EXPIRE", "k", "300") != (":", 1):
                    raise AssertionError(f"{label}: missing key")
                expiry = obs.cmd_ok("PEXPIRETIME", "k")
                args = command.split()
                if args[0] == "RESTORE":
                    args[3] = writer.cmd_ok("DUMP", "src")
                before = wait_lazyfree_drain(obs)
                kind, reply = writer.cmd(*args)
                after = wait_lazyfree_drain(obs)
                delta = after["lazyfreed_objects"] - before["lazyfreed_objects"]
                key_type = obs.cmd_ok("TYPE", "k")
                deadline = obs.cmd_ok("PEXPIRETIME", "k")
                ttl = "kept" if deadline == expiry else "replaced" if deadline > 0 else deadline
                if key_type == "set":
                    stored = obs.cmd_ok("SMEMBERS", "k")
                    live = sorted(m for tag, m in stored if tag == "$")
                    if len(live) != len(stored):
                        raise AssertionError(f"{label}: unexpected stored member type")
                else:
                    live = []
                if kind == "*":
                    values = sorted(m for tag, m in reply if tag == "$")
                    if len(values) != len(reply):
                        raise AssertionError(f"{label}: unexpected member type")
                    if args[0] == "SPOP":
                        if len(values) != min(1024, int(args[-1])) or sorted(values + live) != expected:
                            raise AssertionError(f"{label}: lost or repeated member")
                        reply = len(values)
                    else:
                        if values != expected:
                            raise AssertionError(f"{label}: incorrect set result")
                        reply = len(values)
                if key_type == "string" and obs.cmd("GET", "k") != ("$", b"x"):
                    raise AssertionError(f"{label}: wrong replacement")
                if key_type == "set" and args[0] != "SPOP":
                    wanted = [b"unrelated"] if args[0] == "SUNIONSTORE" else expected
                    if live != wanted:
                        raise AssertionError(f"{label}: wrong stored set")
                if isinstance(reply, bytes):
                    reply = reply.hex()
                trials[label] = [kind, reply, key_type, len(live), ttl, delta]
                samples.append({"trial": label, "before": before, "after": after,
                                "input_sha256": sha256_hex(resp_encode(*args)),
                                "result": trials[label]})
        _live_pair.require_server_pid(obs, pid)
    return trials


def replica_trials(primary, follower, engines, mode, samples):
    """Distinguish a replicated UNLINK from DEL under a primary-only lazy policy."""
    def start(role, *extra):
        opts = ("--mode", mode) if role == "candidate" else ()
        return _live_pair.start(stack, role, *engines[role], False, None, False,
                                extra_args=opts + extra)

    def wait_for(label, predicate):
        deadline = time.monotonic() + 16
        while not predicate():
            if time.monotonic() >= deadline:
                raise AssertionError(f"{primary}->{follower}: timeout waiting for {label}")
            time.sleep(0.01)

    def link_up():
        return parse_info_map(replica.cmd_ok("INFO", "replication"))["master_link_status"] == "up"

    def check_sync():
        # A second snapshot could conceal a missing online deletion.
        info = parse_info_map(writer.cmd_ok("INFO", "stats"))
        counts = [int(info[k]) for k in ("sync_full", "sync_partial_ok")]
        if counts != [1, 0] or not link_up():
            raise AssertionError(f"{primary}->{follower}: unstable replication link {counts}")
        return counts

    results = {}
    with ExitStack() as stack:
        source, port = start(primary)
        writer = stack.enter_context(closing(RespClient(port)))
        watcher = stack.enter_context(closing(RespClient(port)))
        if primary == "oracle":
            writer.cmd_ok("CONFIG", "SET", "repl-diskless-sync-delay", "0")
        target, peer = start(follower, "--replicaof", "127.0.0.1", str(port))
        replica = stack.enter_context(closing(RespClient(peer)))
        wait_for("replica link", link_up)
        writer.cmd_ok("SET", "start", "yes")
        wait_for("initial write", lambda: replica.cmd("GET", "start") == ("$", b"yes"))
        check_sync()
        replica.cmd_ok("CONFIG", "SET", "lazyfree-lazy-user-del", "no")
        for op, policy in (("UNLINK", "no"), ("DEL", "yes"), ("DEL", "no"), ("UNLINK", "yes")):
            key = f"lf:{op}:{policy}"
            writer.cmd_ok("CONFIG", "SET", "lazyfree-lazy-user-del", policy)
            for first in (0, 512):
                if writer.cmd("SADD", key, *map(str, range(first, first + 512))) != (":", 512):
                    raise AssertionError(f"{key}: incomplete seed on primary")
            wait_for("replicated set", lambda: replica.cmd("SCARD", key) == (":", 1024))
            before = [wait_lazyfree_drain(c)["lazyfreed_objects"] for c in (writer, replica)]
            if watcher.cmd("WATCH", key) != ("+", "OK"):
                raise AssertionError(f"{key}: WATCH did not register")
            if writer.cmd(op, key, key, "missing") != (":", 1):
                raise AssertionError(f"{key}: duplicate or missing key counted")
            wait_for("online deletion", lambda: replica.cmd("EXISTS", key) == (":", 0))
            if (watcher.cmd("MULTI") != ("+", "OK")
                    or watcher.cmd("SET", key, "wrong") != ("+", "QUEUED")
                    or watcher.cmd("EXEC") != ("*", None) or writer.cmd("EXISTS", key) != (":", 0)):
                raise AssertionError(f"{key}: WATCH did not abort the transaction")
            writer.cmd_ok("SET", key, "replacement")
            wait_for("key reuse", lambda: replica.cmd("GET", key) == ("$", b"replacement"))
            after = [wait_lazyfree_drain(c)["lazyfreed_objects"] for c in (writer, replica)]
            delta = [a - b for a, b in zip(after, before)]
            expected = [int(op == "UNLINK" or policy == "yes"), int(op == "UNLINK")]
            samples.append({"trial": key, "primary": primary, "replica": follower,
                            "primary_pid": source.pid, "replica_pid": target.pid,
                            "sync": check_sync(), "before": before, "after": after,
                            "delta": delta, "expected": expected})
            if primary == follower == "oracle" and delta != expected:
                raise AssertionError(f"{key}: Redis control expected {expected}, got {delta}")
            results[key] = delta
        _live_pair.require_server_pid(writer, source.pid)
        _live_pair.require_server_pid(replica, target.pid)
    return results


def run_self_test() -> None:
    before = {"lazyfreed_objects": 8, "lazyfree_pending_objects": 0}
    require_completion("single", before, dict(before, lazyfreed_objects=9), 1)
    require_completion("inline", before, before, 0)
    for label, completed, pending in (("missing", 8, 0), ("double", 10, 0), ("pending", 9, 1)):
        after = {"lazyfreed_objects": completed, "lazyfree_pending_objects": pending}
        try:
            require_completion(label, before, after, 1)
        except AssertionError:
            continue
        raise AssertionError(f"validator accepted {label} completion")
    print("SELF-TEST PASS: completion check detects missing, double and outstanding releases")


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
    fr_sha, rd_sha = candidate[1], oracle[1]
    revision = git_revision()
    run_self_test()
    failed = False
    with ExitStack() as logs:
        report = None
        if args.log_jsonl is not None:
            args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
            report = logs.enter_context(args.log_jsonl.open("w", encoding="utf-8"))
        for mode in ("strict", "hardened"):
            t0 = time.monotonic()
            results, errors, lifecycle, replication, caches = {}, {}, {}, {}, {}
            engines = {"oracle": oracle, "candidate": candidate}
            refs = []
            for role, engine in engines.items():
                samples = []
                opts = ("--mode", mode) if role == "candidate" else ()
                errors[role] = {}
                for lane in ("lifecycle", "server-delete", "cache-flush"):
                    try:
                        with ExitStack() as stack:
                            proc, port = _live_pair.start(stack, role, *engine, False, None, False,
                                                          extra_args=opts)
                            if lane == "lifecycle":
                                lifecycle[role] = run_engine_suite(port, role, proc.pid, mode, samples)
                            elif lane == "cache-flush":
                                caches[role] = cache_flush_trials(port, proc.pid, samples)
                            else:
                                results[role] = server_delete_trials(port, proc.pid, samples)
                            if proc.poll() is not None:
                                raise AssertionError(f"early process exit {proc.returncode}")
                    except (AssertionError, OSError, EOFError, RuntimeError, RespError, ValueError, KeyError) as exc:
                        errors[role][lane] = str(exc)
                        print(f"FAIL {mode}/{role}/{lane}: {exc}", file=sys.stderr)
                replication[role] = {}
                for peer in engines:
                    lane = f"{role}->{peer}"
                    try:
                        replication[role][peer] = replica_trials(role, peer, engines, mode, samples)
                    except (AssertionError, OSError, EOFError, RuntimeError, RespError, ValueError, KeyError) as exc:
                        errors[role][lane] = str(exc)
                        print(f"FAIL {mode}/{lane}: {exc}", file=sys.stderr)
                if report is not None:
                    path = args.log_jsonl.with_name(f"{args.log_jsonl.name}.{mode}.{role}.jsonl")
                    with path.open("w", encoding="utf-8") as trace:
                        for item in samples:
                            trace.write(json.dumps(item, separators=(",", ":")) + "\n")
                    refs.append(path.name)
            expected, actual = results.get("oracle", {}), results.get("candidate", {})
            paired = expected.keys() & actual.keys()
            missing = sorted(expected.keys() ^ actual.keys())
            diffs = sorted(k for k in paired if expected[k] != actual[k])
            for key in diffs:
                print(f"DIFF {mode}/{key}: oracle={expected.get(key)} candidate={actual.get(key)}")
            lifecycle_ok = (bool(lifecycle.get("oracle"))
                            and lifecycle.get("oracle") == lifecycle.get("candidate")
                            and all("lifecycle" not in err for err in errors.values()))
            if not lifecycle_ok:
                print(f"FAIL {mode}/lifecycle: {lifecycle}", file=sys.stderr)
            reference = replication["oracle"].get("oracle", {})
            replication_ok = len(reference) == 4 and all(
                replication[src].get(dst) == reference for src in engines for dst in engines
            )
            if not replication_ok:
                print(f"FAIL {mode}/replication: {replication}", file=sys.stderr)
            required = {
                f"{family}/{count}/{default}/{option or 'default'}":
                    {"completed": completed, "mode_error_ok": True}
                for family in ("SCRIPT", "FUNCTION")
                for count, default, option, completed in CACHE_FLUSH_CASES
            }
            cache_ok = (len(required) == 10
                        and caches.get("oracle") == required == caches.get("candidate"))
            ok = (bool(paired) and not any(errors.values()) and not missing and not diffs
                  and lifecycle_ok and replication_ok and cache_ok)
            failed |= not ok
            print(f"{mode}: lifecycle={'pass' if lifecycle_ok else 'fail'}, "
                  f"replication={'pass' if replication_ok else 'fail'}, "
                  f"cache-flush={'pass' if cache_ok else 'fail'}, "
                  f"{len(paired)} paired server-delete trials, {len(diffs)} mismatches, "
                  f"{len(missing)} unpaired")

            def result_digest(role):
                payload = [lifecycle.get(role), results.get(role), replication[role],
                           caches.get(role), errors[role]]
                return sha256_hex(json.dumps(payload, sort_keys=True).encode())

            record = {
                "schema_version": "fr_testlog_v1",
                "ts_utc": utc_now(),
                "suite_id": "lazyfree_lifecycle_gate",
                "test_or_scenario_id": f"lazyfree_100k_stream_and_buffer_{mode}",
                "mode": mode,
                "seed": 0,
                "revision": revision,
                "candidate_sha256": fr_sha,
                "oracle_sha256": rd_sha,
                "input_digest": sha256_hex(Path(__file__).read_bytes() + mode.encode()),
                "expected_digest": result_digest("oracle"),
                "actual_digest": result_digest("candidate"),
                "state_before": {"mode": mode, "fresh_processes": True},
                "state_after": {"lifecycle": lifecycle, "replication": replication,
                                "cache_flush": caches,
                                "server_delete_trials": len(paired),
                                "mismatches": diffs, "unpaired": missing, "errors": errors},
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "outcome": "pass" if ok else "fail",
                "reason_code": "lazyfree_parity_ok" if ok else "lazyfree_mismatch",
                "exit_code": int(not ok),
                "replay_cmd": ("python3 scripts/lazyfree_lifecycle_gate.py --bin <candidate-bin> "
                               f"--redis-bin <redis-7.2.4-bin> --fr-sha256 {fr_sha} "
                               f"--redis-sha256 {rd_sha} --log-jsonl lazyfree.jsonl"),
                "artifact_refs": refs,
            }
            if report is not None:
                report.write(json.dumps(record, separators=(",", ":")) + "\n")
                report.flush()

    if failed:
        return 1

    print(
        f"PASS — lazyfree lifecycle gate verified (strict+hardened, "
        f"candidate={fr_sha[:12]}, oracle={rd_sha[:12]})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
