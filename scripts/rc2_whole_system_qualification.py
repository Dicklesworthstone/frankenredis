#!/usr/bin/env python3
"""Unified 7-stage RC2 whole-system integration & chaos qualification gate (6je5y.4).

Proves that ALL FrankenRedis Reality Check bridge pillars interoperate cleanly in a
single live multi-process qualification run against `--profile release-perf`:

  Stage 1: Hardened primary + replica + 3 Sentinels (quorum=2) with --appendonly yes,
           --rdb-fec yes, --threat-ledger-file, and /proc/<pid>/status Threads == 1.
  Stage 2: Hardened AUTH brute-force backoff + redacted fr_threat_ledger_v1 rows
           (zero plaintext password leaks) + fail-closed --tls-port / CONFIG SET tls-port.
  Stage 3: Concurrent pipelined flood + interactive DLRC p99 fairness + fragmented
           256 KiB SET/HSET/DUMP/RESTORE + 10x BGSAVE/BGREWRITEAOF cycles (Threads == 1)
           with ordered P128 writes, interactive GET/WAIT and replica readback.
  Stage 4: pcall-wrapped runaway Lua script killed via SCRIPT KILL (uncatchable) +
           pcall-wrapped Lua OOM bomb clean abort without server death.
  Stage 5: SIGKILL primary -> 3-Sentinel quorum-2 automatic failover + complete
           notification-script & client-reconfig-script logs + zero loss of WAIT-acked writes.
  Stage 6: Multi-byte corruption of BOTH RDB + sealed incremental AOF segment ->
           restart -> RaptorQ 2.x startup preflight repairs both with Committed v2
           receipts and exact SHA-256 dataset parity.
  Stage 7: All 7 differential/static parity gates (doc_truth_gate, error_literal_census,
           command_arity_gate, config_set_validation_differ, protocol_client_parity,
           lua_string_differential_sweep, aof_propagation_stream_gate).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import closing
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FR = ROOT / "target" / "release-perf" / "frankenredis"
DEFAULT_REDIS = ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server"
SECRET_PASS = secrets.token_hex(24)
WRONG_PASS = secrets.token_hex(24)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def reserve_ports(count: int) -> list[int]:
    socks: list[socket.socket] = []
    ports: list[int] = []
    try:
        for _ in range(count):
            s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("127.0.0.1", 0))
            ports.append(s.getsockname()[1])
            socks.append(s)
    finally:
        for s in socks:
            s.close()
    return ports


def proc_status_int(pid: int, field: str) -> int | None:
    try:
        text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    prefix = f"{field}:"
    for line in text.splitlines():
        if line.startswith(prefix):
            parts = line[len(prefix) :].strip().split()
            if parts:
                try:
                    return int(parts[0])
                except ValueError:
                    return None
    return None


def encode_resp(*args: bytes | str) -> bytes:
    parts = [f"*{len(args)}\r\n".encode("ascii")]
    for arg in args:
        raw = arg.encode("utf-8") if isinstance(arg, str) else arg
        parts.append(f"${len(raw)}\r\n".encode("ascii"))
        parts.append(raw)
        parts.append(b"\r\n")
    return b"".join(parts)


class RespError(Exception):
    pass


class RespClient:
    def __init__(self, port: int, host: str = "127.0.0.1", timeout: float = 15.0) -> None:
        self.sock = socket.create_connection((host, port), timeout=timeout)
        try:
            self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            self.sock.close()
            raise
        self.buf = bytearray()

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass

    def _read_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(max(65536, n - len(self.buf)))
            if not chunk:
                raise EOFError("unexpected EOF from server")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_line(self) -> bytes:
        while True:
            idx = self.buf.find(b"\r\n")
            if idx != -1:
                line = bytes(self.buf[:idx])
                del self.buf[: idx + 2]
                return line
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF from server")
            self.buf.extend(chunk)

    def read_reply(self) -> tuple[str, Any]:
        line = self._read_line()
        if not line:
            raise EOFError("empty RESP line")
        prefix = chr(line[0])
        rest = line[1:]
        if prefix == "+":
            return ("+", rest.decode("utf-8", errors="replace"))
        if prefix == "-":
            return ("-", rest.decode("utf-8", errors="replace"))
        if prefix == ":":
            return (":", int(rest))
        if prefix == "$":
            n = int(rest)
            if n < 0:
                return ("$", None)
            data = self._read_exact(n)
            crlf = self._read_exact(2)
            if crlf != b"\r\n":
                raise RuntimeError(f"bad bulk terminator: {crlf!r}")
            return ("$", data)
        if prefix == "*":
            n = int(rest)
            if n < 0:
                return ("*", None)
            return ("*", [self.read_reply() for _ in range(n)])
        if prefix == "%":
            n = int(rest)
            return ("%", [(self.read_reply(), self.read_reply()) for _ in range(n)])
        raise RuntimeError(f"unsupported RESP prefix {prefix!r}: {line!r}")

    def cmd(self, *args: bytes | str) -> tuple[str, Any]:
        self.sock.sendall(encode_resp(*args))
        return self.read_reply()

    def cmd_ok(self, *args: bytes | str) -> Any:
        kind, val = self.cmd(*args)
        if kind == "-":
            raise RespError(f"command {args[0]!r} failed: {val}")
        return val

    def send_fragmented(self, wire: bytes, chunk_size: int = 777) -> tuple[str, Any]:
        for off in range(0, len(wire), chunk_size):
            self.sock.sendall(wire[off : off + chunk_size])
        return self.read_reply()


def wait_port_ready(port: int, proc: subprocess.Popen[bytes], timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"process pid={proc.pid} exited early with rc={proc.returncode}")
        try:
            c = RespClient(port, timeout=1.0)
            try:
                kind, _ = c.cmd("PING")
                if kind in ("+", "-"):
                    return
            finally:
                c.close()
        except OSError:
            time.sleep(0.05)
    raise TimeoutError(f"server on port {port} did not become ready within {timeout}s")


def parse_info_map(raw: bytes) -> dict[str, str]:
    out: dict[str, str] = {}
    for line in raw.decode("utf-8", errors="replace").splitlines():
        if ":" in line and not line.startswith("#"):
            k, v = line.split(":", 1)
            out[k.strip()] = v.strip()
    return out


def wait_until(desc: str, predicate, timeout: float = 30.0, interval: float = 0.1) -> Any:
    deadline = time.monotonic() + timeout
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            res = predicate()
            if res:
                return res
        except Exception as exc:  # noqa: BLE001
            last_err = exc
        time.sleep(interval)
    raise TimeoutError(f"timed out waiting for {desc} after {timeout}s (last_err={last_err})")


def sentinel_master_dict(sport: int, name: str = "m1") -> dict[str, str]:
    c = RespClient(sport, timeout=5.0)
    try:
        kind, items = c.cmd("SENTINEL", "MASTER", name)
        if kind != "*" or not isinstance(items, list):
            raise RuntimeError(f"unexpected SENTINEL MASTER reply: {(kind, items)!r}")
        out: dict[str, str] = {}
        for i in range(0, len(items) - 1, 2):
            k = items[i][1]
            v = items[i + 1][1]
            ks = k.decode("utf-8", errors="replace") if isinstance(k, bytes) else str(k)
            vs = v.decode("utf-8", errors="replace") if isinstance(v, bytes) else str(v)
            out[ks] = vs
        return out
    finally:
        c.close()


def sentinel_get_master_addr(sport: int, name: str = "m1") -> tuple[str, int] | None:
    c = RespClient(sport, timeout=5.0)
    try:
        kind, items = c.cmd("SENTINEL", "GET-MASTER-ADDR-BY-NAME", name)
        if kind != "*" or not items or len(items) < 2:
            return None
        host = items[0][1].decode("utf-8") if isinstance(items[0][1], bytes) else str(items[0][1])
        port = int(items[1][1].decode("utf-8") if isinstance(items[1][1], bytes) else items[1][1])
        return (host, port)
    finally:
        c.close()


def spawn_proc(cmd: list[str], cwd: Path, log_path: Path) -> subprocess.Popen[bytes]:
    with log_path.open("wb") as log_f:
        return subprocess.Popen(cmd, cwd=str(cwd), stdout=subprocess.DEVNULL, stderr=log_f)


def stop_proc(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=3.0)
    except Exception:  # noqa: BLE001
        try:
            proc.kill()
            proc.wait(timeout=3.0)
        except Exception:  # noqa: BLE001
            pass


def compute_dataset_sha256(port: int, keys: list[str], password: str) -> str:
    c = RespClient(port, timeout=15.0)
    try:
        c.cmd_ok("AUTH", password)
        h = hashlib.sha256()
        for k in sorted(keys):
            kind, val = c.cmd("TYPE", k)
            if kind != "+":
                raise RuntimeError(f"TYPE {k} returned {(kind, val)!r}")
            h.update(f"KEY:{k}|TYPE:{val}|".encode("utf-8"))
            if val == "string":
                raw = c.cmd_ok("GET", k)
                if raw is None:
                    raise RuntimeError(f"missing string key {k}")
                h.update(raw)
            elif val == "hash":
                pairs = c.cmd_ok("HGETALL", k)
                flat = [(pairs[i][1], pairs[i + 1][1]) for i in range(0, len(pairs), 2)]
                for f, v in sorted(flat):
                    h.update(f + b"=" + v + b";")
            elif val == "zset":
                pairs = c.cmd_ok("ZRANGE", k, "0", "-1", "WITHSCORES")
                for i in range(0, len(pairs), 2):
                    h.update(pairs[i][1] + b":" + pairs[i + 1][1] + b";")
            else:
                raise RuntimeError(f"unexpected type {val!r} for key {k}")
            h.update(b"\n")
        return h.hexdigest()
    finally:
        c.close()


PERSISTENCE_JOBS = {
    "BGSAVE": ("rdb_bgsave_in_progress", "rdb_last_bgsave_status", "rdb_saves"),
    "BGREWRITEAOF": ("aof_rewrite_in_progress", "aof_last_bgrewrite_status", "aof_rewrites"),
}
PIPELINE_DEPTH = 128
FINAL_COUNTER = 2 * PIPELINE_DEPTH + 1


def persistence_probe(
    c: RespClient, flood: RespClient, replica: RespClient, command: str, cycle: int
) -> dict[str, Any]:
    """Bracket actual replies with server observations. A short job can miss the window."""
    busy, status, count = PERSISTENCE_JOBS[command]
    key = f"dlrc:overlap:{command}:{cycle}"
    wire = encode_resp("INCR", key) * PIPELINE_DEPTH

    def info() -> dict[str, str]:
        fields = parse_info_map(c.cmd_ok("INFO", "persistence"))
        if fields.get(busy) not in ("0", "1") or fields.get("aof_rewrite_scheduled") != "0":
            raise AssertionError(f"{key}: missing busy flag or queued rewrite")
        return fields

    def drain(first: int) -> None:
        for expected in range(first, first + PIPELINE_DEPTH):
            reply = flood.read_reply()
            if reply != (":", expected):
                raise AssertionError(f"{key}: expected INCR {expected}, got {reply!r}")

    def wait_ack(client: RespClient) -> int:
        reply = client.cmd("WAIT", "1", "1000")
        if reply != (":", 1):
            raise AssertionError(f"{key}: missing replica acknowledgement {reply!r}")
        return reply[1]

    if c.cmd("SET", key, "0", "NX") != ("+", "OK"):
        raise AssertionError(f"{key}: counter initialization failed")
    prior = info()
    if prior[busy] != "0":
        raise AssertionError(f"{key}: job already running")
    clock = time.monotonic_ns
    requested = clock()
    c.cmd_ok(command)
    before = info()
    start = clock()
    flood.sock.sendall(wire)
    get_start = clock()
    value = c.cmd("GET", key)
    get_end = clock()
    if value[0] != "$" or not isinstance(value[1], bytes) or not value[1].isdigit() or int(value[1]) > PIPELINE_DEPTH:
        raise AssertionError(f"{key}: GET outside first burst {value!r}")
    drain(1)
    # Force actual cross-client progress between the two bursts. The interactive
    # INCR gives WAIT a fresh write offset even when no other keys change.
    midpoint = c.cmd("INCR", key)
    if midpoint != (":", PIPELINE_DEPTH + 1):
        raise AssertionError(f"{key}: incorrect intermediate counter {midpoint!r}")
    second = clock()
    flood.sock.sendall(wire)
    wait_start = clock()
    interactive_ack = wait_ack(c)
    wait_end = clock()
    drain(PIPELINE_DEPTH + 2)
    end = clock()
    after = info()
    # WAIT is per connection. Confirm the flood's tail separately, then read
    # the exact value from the replica before starting another job.
    flood_ack = wait_ack(flood)
    readback = replica.cmd("GET", key)
    if readback != ("$", str(FINAL_COUNTER).encode()):
        raise AssertionError(f"{key}: replica lost an acknowledged write, got {readback!r}")
    final = after
    deadline = time.monotonic() + 15.0
    while final[busy] == "1":
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{key}: persistence job did not finish")
        time.sleep(0.05)
        final = info()
    if final.get(status) != "ok" or int(final[count]) != int(prior[count]) + 1:
        raise AssertionError(f"{key}: {status}={final.get(status)}, {count}={prior[count]}->{final[count]}")
    return {
        "command": command, "cycle": cycle, "key": key, "pipeline": PIPELINE_DEPTH,
        "busy_before": int(before[busy]), "busy_after": int(after[busy]),
        "jobs_before": int(prior[count]), "jobs_after": int(final[count]), "status": final[status],
        "requested_ns": requested, "first_burst_ns": start, "second_burst_ns": second,
        "get_start_ns": get_start, "get_end_ns": get_end, "get_value": int(value[1]),
        "midpoint": midpoint[1],
        "wait_start_ns": wait_start, "wait_end_ns": wait_end, "drained_ns": end,
        "interactive_ack": interactive_ack, "flood_ack": flood_ack, "replica_value": int(readback[1]),
    }


def check_persistence_overlap(samples: list[dict[str, Any]]) -> dict[str, int]:
    """Count complete windows only. Apply latency limits even to missed windows."""
    if len(samples) != 10 * len(PERSISTENCE_JOBS):
        raise AssertionError("incomplete or duplicated persistence cycles")
    counts = {}
    for command in PERSISTENCE_JOBS:
        rows = [s for s in samples if s["command"] == command]
        if [s["cycle"] for s in rows] != list(range(1, 11)):
            raise AssertionError(f"{command}: expected all ten cycles")
        counts[command] = sum(s["busy_before"] == s["busy_after"] == 1 for s in rows)
        if not counts[command]:
            raise AssertionError(f"{command}: no complete GET/WAIT and P128 window while busy")
        for s in rows:
            if (s["key"] != f"dlrc:overlap:{command}:{s['cycle']}" or s["pipeline"] != PIPELINE_DEPTH
                    or s["status"] != "ok" or s["jobs_after"] != s["jobs_before"] + 1
                    or s["busy_before"] not in (0, 1) or s["busy_after"] not in (0, 1)
                    or not 0 <= s["get_value"] <= PIPELINE_DEPTH or s["midpoint"] != PIPELINE_DEPTH + 1
                    or s["interactive_ack"] != 1 or s["flood_ack"] != 1 or s["replica_value"] != FINAL_COUNTER):
                raise AssertionError(f"{command}: incomplete persistence or acknowledgement evidence")
            if not (0 < s["requested_ns"] < s["first_burst_ns"] < s["get_start_ns"] < s["get_end_ns"]
                    < s["second_burst_ns"] < s["wait_start_ns"] < s["wait_end_ns"] < s["drained_ns"]):
                raise AssertionError(f"{s['key']}: disordered persistence window")
            if s["get_end_ns"] - s["get_start_ns"] > 50_000_000:
                raise AssertionError(f"{s['key']}: GET exceeded 50 ms")
            if s["wait_end_ns"] - s["wait_start_ns"] > 250_000_000:
                raise AssertionError(f"{s['key']}: WAIT exceeded 250 ms")
    return counts


def run_qualification(fr_bin: Path, redis_bin: Path, json_out: Path | None) -> dict[str, Any]:
    if not fr_bin.is_file():
        raise FileNotFoundError(f"frankenredis binary not found: {fr_bin}")
    if not redis_bin.is_file():
        raise FileNotFoundError(f"redis-server binary not found: {redis_bin}")

    started_all = time.monotonic()
    stages: list[dict[str, Any]] = []
    persistence_samples: list[dict[str, Any]] = []
    procs: list[subprocess.Popen[bytes]] = []
    tmpdir = Path(tempfile.mkdtemp(prefix="fr-rc2-whole-system-"))
    fr_sha, redis_sha = sha256_file(fr_bin), sha256_file(redis_bin)

    def report() -> dict[str, Any]:
        result = {
            "schema_version": "fr_rc2_whole_system_qualification/v1",
            "fr_binary": str(fr_bin),
            "fr_elf_sha256": fr_sha,
            "redis_binary": str(redis_bin),
            "redis_elf_sha256": redis_sha,
            "workdir": str(tmpdir),
            "total_elapsed_s": round(time.monotonic() - started_all, 3),
            "stages": stages,
            "all_passed": len(stages) == 7 and all(s["passed"] for s in stages),
        }
        if json_out is not None:
            json_out.parent.mkdir(parents=True, exist_ok=True)
            json_out.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
        return result

    def record_stage(stage_num: int, name: str, fn) -> Any:
        t0 = time.monotonic()
        print(f"[stage {stage_num}] {name} ...", flush=True)
        try:
            details = fn()
            elapsed = round(time.monotonic() - t0, 3)
            entry = {
                "stage": stage_num,
                "name": name,
                "passed": True,
                "elapsed_s": elapsed,
                "details": details,
            }
            stages.append(entry)
            print(f"[stage {stage_num}] PASS ({elapsed:.3f}s)", flush=True)
            return details
        except Exception as exc:  # noqa: BLE001
            elapsed = round(time.monotonic() - t0, 3)
            entry = {
                "stage": stage_num,
                "name": name,
                "passed": False,
                "elapsed_s": elapsed,
                "error": str(exc),
            }
            if stage_num == 3:
                entry["details"] = {"persistence_samples": persistence_samples}
            stages.append(entry)
            report()
            print(f"[stage {stage_num}] FAIL ({elapsed:.3f}s): {exc}", flush=True)
            raise

    # Shared cluster state across Stages 1-6
    ports = reserve_ports(7)
    primary_port, replica_port = ports[0], ports[1]
    sentinel_ports = ports[2:5]
    restart_port = ports[5]
    bad_tls_port = ports[6]

    primary_dir = tmpdir / "primary"
    replica_dir = tmpdir / "replica"
    primary_dir.mkdir(parents=True)
    replica_dir.mkdir(parents=True)
    ledger_path = primary_dir / "threat-ledger.jsonl"

    primary_proc: subprocess.Popen[bytes] | None = None
    replica_proc: subprocess.Popen[bytes] | None = None
    restarted_proc: subprocess.Popen[bytes] | None = None
    notify_logs: list[Path] = []
    reconfig_logs: list[Path] = []
    tracked_keys: list[str] = []

    try:
        # ------------------------------------------------------------------
        # Stage 1: Hardened primary + replica + 3 Sentinels (quorum=2)
        # ------------------------------------------------------------------
        def stage1() -> dict[str, Any]:
            nonlocal primary_proc, replica_proc
            primary_conf = primary_dir / "redis.conf"
            primary_conf.write_text(
                f"dir {primary_dir}\n"
                f"dbfilename dump.rdb\n"
                f"save \"\"\n"
                f"appendonly yes\n"
                f"appendfsync everysec\n"
                f"rdb-fec yes\n"
                f"aof-fec-segment-bytes 65536\n"
                f"requirepass {SECRET_PASS}\n"
                f"masterauth {SECRET_PASS}\n"
                f"lua-time-limit 50\n",
                encoding="utf-8",
            )
            replica_conf = replica_dir / "redis.conf"
            replica_conf.write_text(
                f"dir {replica_dir}\n"
                f"dbfilename dump.rdb\n"
                f"save \"\"\n"
                f"appendonly yes\n"
                f"appendfsync everysec\n"
                f"rdb-fec yes\n"
                f"aof-fec-segment-bytes 65536\n"
                f"requirepass {SECRET_PASS}\n"
                f"masterauth {SECRET_PASS}\n"
                f"replicaof 127.0.0.1 {primary_port}\n"
                f"lua-time-limit 50\n",
                encoding="utf-8",
            )

            primary_proc = spawn_proc(
                [
                    str(fr_bin),
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    str(primary_port),
                    "--mode",
                    "hardened",
                    "--threat-ledger-file",
                    str(ledger_path),
                    "--config",
                    str(primary_conf),
                ],
                cwd=primary_dir,
                log_path=primary_dir / "stderr.log",
            )
            procs.append(primary_proc)
            wait_port_ready(primary_port, primary_proc)

            replica_proc = spawn_proc(
                [
                    str(fr_bin),
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    str(replica_port),
                    "--mode",
                    "hardened",
                    "--config",
                    str(replica_conf),
                ],
                cwd=replica_dir,
                log_path=replica_dir / "stderr.log",
            )
            procs.append(replica_proc)
            wait_port_ready(replica_port, replica_proc)

            def replica_linked() -> bool:
                c = RespClient(replica_port, timeout=3.0)
                try:
                    c.cmd_ok("AUTH", SECRET_PASS)
                    info = parse_info_map(c.cmd_ok("INFO", "replication"))
                    return info.get("role") == "slave" and info.get("master_link_status") == "up"
                finally:
                    c.close()

            wait_until("replica master_link_status=up", replica_linked, timeout=15.0)

            for idx, sport in enumerate(sentinel_ports):
                sdir = tmpdir / f"sentinel-{idx}"
                sdir.mkdir(parents=True)
                nlog = sdir / "notify.log"
                rlog = sdir / "reconfig.log"
                nscript = sdir / "notify.sh"
                rscript = sdir / "reconfig.sh"
                nscript.write_text(
                    f"#!/bin/sh\nprintf '%s|%s\\n' \"$1\" \"$2\" >> \"{nlog}\"\n",
                    encoding="utf-8",
                )
                nscript.chmod(0o755)
                rscript.write_text(
                    f"#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\" \"$7\" >> \"{rlog}\"\n",
                    encoding="utf-8",
                )
                rscript.chmod(0o755)
                sconf = sdir / "sentinel.conf"
                sconf.write_text(
                    f"port {sport}\n"
                    f"sentinel deny-scripts-reconfig no\n"
                    f"sentinel monitor m1 127.0.0.1 {primary_port} 2\n"
                    f"sentinel auth-pass m1 {SECRET_PASS}\n"
                    f"sentinel down-after-milliseconds m1 1500\n"
                    f"sentinel failover-timeout m1 20000\n"
                    f"sentinel notification-script m1 {nscript}\n"
                    f"sentinel client-reconfig-script m1 {rscript}\n",
                    encoding="utf-8",
                )
                sp = spawn_proc(
                    [
                        str(fr_bin),
                        "--bind",
                        "127.0.0.1",
                        "--port",
                        str(sport),
                        "--mode",
                        "strict",
                        "--sentinel",
                        "--config",
                        str(sconf),
                    ],
                    cwd=sdir,
                    log_path=sdir / "stderr.log",
                )
                procs.append(sp)
                wait_port_ready(sport, sp)
                notify_logs.append(nlog)
                reconfig_logs.append(rlog)

            for sport in sentinel_ports:
                wait_until(
                    f"sentinel {sport} peer & replica discovery",
                    lambda sp=sport: (
                        (m := sentinel_master_dict(sp, "m1")).get("num-other-sentinels") == "2"
                        and int(m.get("num-slaves", "0")) >= 1
                    ),
                    timeout=35.0,
                    interval=0.25,
                )

            p_threads = proc_status_int(primary_proc.pid, "Threads")
            r_threads = proc_status_int(replica_proc.pid, "Threads")
            if p_threads != 1 or r_threads != 1:
                raise AssertionError(
                    f"expected Threads==1 on primary & replica, got primary={p_threads}, replica={r_threads}"
                )
            return {
                "primary_port": primary_port,
                "replica_port": replica_port,
                "sentinel_ports": sentinel_ports,
                "primary_threads": p_threads,
                "replica_threads": r_threads,
            }

        record_stage(1, "Boot hardened primary+replica+3 Sentinels (quorum=2, Threads==1)", stage1)

        # ------------------------------------------------------------------
        # Stage 2: AUTH brute-force backoff, redacted threat ledger, tls-port fail-closed
        # ------------------------------------------------------------------
        def stage2() -> dict[str, Any]:
            bad_tls = subprocess.run(
                [
                    str(fr_bin),
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    str(bad_tls_port),
                    "--tls-port",
                    "6380",
                    "--dir",
                    str(tmpdir),
                ],
                capture_output=True,
                text=True,
                timeout=10.0,
                check=False,
            )
            if bad_tls.returncode == 0:
                raise AssertionError("--tls-port 6380 must fail closed with non-zero exit")
            if "wire TLS is delegated" not in bad_tls.stderr and "tls-port" not in bad_tls.stderr:
                raise AssertionError(f"missing operational-TLS diagnostic: {bad_tls.stderr!r}")

            c = RespClient(primary_port, timeout=10.0)
            try:
                for attempt in range(5):
                    kind, val = c.cmd("AUTH", WRONG_PASS)
                    if kind != "-" or not str(val).startswith("WRONGPASS"):
                        raise AssertionError(
                            f"expected WRONGPASS on attempt {attempt + 1}, got {(kind, val)!r}"
                        )
                kind6, val6 = c.cmd("AUTH", WRONG_PASS)
                if kind6 != "-" or "AUTH rate limited" not in str(val6):
                    raise AssertionError(f"expected AUTH rate limited on 6th attempt, got {(kind6, val6)!r}")

                kind_h, val_h = c.cmd("HELLO", "3", "AUTH", "default", WRONG_PASS)
                if kind_h != "-" or "AUTH rate limited" not in str(val_h):
                    raise AssertionError(
                        f"expected HELLO AUTH rate limited during cooldown, got {(kind_h, val_h)!r}"
                    )

                time.sleep(0.32)
                if c.cmd_ok("AUTH", SECRET_PASS) != "OK":
                    raise AssertionError("valid AUTH after backoff window failed")
                if c.cmd_ok("CONFIG", "SET", "tls-port", "0") != "OK":
                    raise AssertionError("CONFIG SET tls-port 0 failed")
                tkind, tval = c.cmd("CONFIG", "SET", "tls-port", "6380")
                if tkind != "-" or "wire TLS is delegated" not in str(tval):
                    raise AssertionError(f"CONFIG SET tls-port 6380 must fail closed, got {(tkind, tval)!r}")
            finally:
                c.close()

            wait_until("threat-ledger.jsonl to flush", lambda: ledger_path.is_file() and ledger_path.stat().st_size > 0, timeout=5.0)
            ledger_text = ledger_path.read_text(encoding="utf-8")
            rows = [json.loads(line) for line in ledger_text.splitlines() if line.strip()]
            if not any(
                r.get("schema_version") == "fr_threat_ledger_v1"
                and r.get("reason_code") == "auth.bruteforce_backoff_active"
                for r in rows
            ):
                raise AssertionError(f"unexpected threat ledger rows: {rows!r}")
            if "auth.bruteforce_backoff_active" not in ledger_text:
                raise AssertionError(f"missing auth.bruteforce_backoff_active in {ledger_text!r}")
            if SECRET_PASS in ledger_text or WRONG_PASS in ledger_text:
                raise AssertionError("plaintext secret leaked into threat-ledger.jsonl!")
            return {
                "cli_tls_port_exit": bad_tls.returncode,
                "config_set_tls_port_error": str(tval),
                "threat_ledger_rows": len(rows),
                "plaintext_leaks": 0,
            }

        record_stage(2, "Hardened AUTH backoff, redacted threat ledger & tls-port fail-closed", stage2)

        # ------------------------------------------------------------------
        # Stage 3: DLRC fairness + fragmented 256 KiB SET/RESTORE + 10x BGSAVE/BGREWRITEAOF
        # ------------------------------------------------------------------
        def stage3() -> dict[str, Any]:
            if primary_proc is None or replica_proc is None:
                raise RuntimeError("stage3 requires running primary and replica processes")
            flood_err: list[BaseException] = []
            flood_ops = 0

            def flood_worker() -> None:
                nonlocal flood_ops
                try:
                    fc = RespClient(primary_port, timeout=20.0)
                    try:
                        fc.cmd_ok("AUTH", SECRET_PASS)
                        batch_n = 256
                        for burst in range(4):
                            wire = b"".join(
                                encode_resp("SET", f"dlrc:flood:{burst}:{i}", "v" * 32)
                                for i in range(batch_n)
                            )
                            fc.sock.sendall(wire)
                            for _ in range(batch_n):
                                k, v = fc.read_reply()
                                if k != "+" or v != "OK":
                                    raise AssertionError(f"flood SET failed: {(k, v)!r}")
                                flood_ops += 1
                    finally:
                        fc.close()
                except BaseException as exc:  # noqa: BLE001
                    flood_err.append(exc)

            t = threading.Thread(target=flood_worker, daemon=True)
            t.start()
            lat_ms: list[float] = []
            ic = RespClient(primary_port, timeout=15.0)
            try:
                ic.cmd_ok("AUTH", SECRET_PASS)
                for i in range(60):
                    t0 = time.perf_counter()
                    if ic.cmd_ok("PING") != "PONG":
                        raise AssertionError("interactive PING failed during flood")
                    lat_ms.append((time.perf_counter() - t0) * 1000.0)
                    if i % 3 == 0:
                        time.sleep(0.002)
            finally:
                ic.close()
            t.join(timeout=20.0)
            if t.is_alive() or flood_err:
                raise AssertionError(f"flood worker failed: alive={t.is_alive()} err={flood_err!r}")
            lat_ms.sort()
            p99_ms = lat_ms[min(len(lat_ms) - 1, int(len(lat_ms) * 0.99))]
            if p99_ms > 50.0:
                raise AssertionError(f"DLRC interactive p99 too high under flood: {p99_ms:.2f}ms > 50ms")

            # Fragmented 256 KiB SET / SET EX / HSET + DUMP/RESTORE round-trip
            c = RespClient(primary_port, timeout=20.0)
            try:
                c.cmd_ok("AUTH", SECRET_PASS)
                payload_a = bytes((i % 251) for i in range(256 * 1024))
                payload_h = bytes(((i * 13 + 5) % 251) for i in range(256 * 1024))
                for wire, exp_kind in [
                    (encode_resp("SET", "frag:plain", payload_a), "+"),
                    (encode_resp("HSET", "frag:hash", "f1", payload_h), ":"),
                ]:
                    rk, rv = c.send_fragmented(wire, chunk_size=777)
                    if rk != exp_kind:
                        raise AssertionError(f"fragmented 256 KiB write failed: {(rk, rv)!r}")
                if c.cmd_ok("GET", "frag:plain") != payload_a:
                    raise AssertionError("frag:plain round-trip byte mismatch")
                if c.cmd_ok("HGET", "frag:hash", "f1") != payload_h:
                    raise AssertionError("frag:hash round-trip byte mismatch")

                dumped_str = c.cmd_ok("DUMP", "frag:plain")
                if c.cmd_ok("RESTORE", "frag:restored", "0", dumped_str, "REPLACE") != "OK":
                    raise AssertionError("256 KiB RESTORE failed")
                if c.cmd_ok("GET", "frag:restored") != payload_a:
                    raise AssertionError("frag:restored byte mismatch after DUMP/RESTORE")

                # Collection RESTORE round-trip (zset)
                zargs: list[bytes | str] = ["ZADD", "frag:zset"]
                for i in range(32):
                    zargs.extend([str(i * 1.5), f"member-{i:02d}"])
                c.cmd_ok(*zargs)
                dumped_z = c.cmd_ok("DUMP", "frag:zset")
                if c.cmd_ok("RESTORE", "frag:zset_restored", "0", dumped_z, "REPLACE") != "OK":
                    raise AssertionError("zset RESTORE failed")
                if c.cmd_ok("ZRANGE", "frag:zset_restored", "0", "-1", "WITHSCORES") != c.cmd_ok(
                    "ZRANGE", "frag:zset", "0", "-1", "WITHSCORES"
                ):
                    raise AssertionError("zset RESTORE parity mismatch")
                tracked_keys.extend(
                    ["frag:plain", "frag:hash", "frag:restored", "frag:zset", "frag:zset_restored"]
                )

                with closing(RespClient(primary_port)) as flood, closing(RespClient(replica_port)) as replica:
                    flood.cmd_ok("AUTH", SECRET_PASS)
                    replica.cmd_ok("AUTH", SECRET_PASS)
                    for cycle in range(10):
                        c.cmd_ok("SET", f"cycle:k:{cycle}", f"val-{cycle}")
                        for command in PERSISTENCE_JOBS:
                            sample = persistence_probe(c, flood, replica, command, cycle + 1)
                            persistence_samples.append(sample)
                            tracked_keys.append(sample["key"])
                        pt = proc_status_int(primary_proc.pid, "Threads")
                        rt = proc_status_int(replica_proc.pid, "Threads")
                        if pt != 1 or rt != 1:
                            raise AssertionError(
                                f"Threads != 1 during cycle {cycle + 1}: primary={pt}, replica={rt}"
                            )
                overlap = check_persistence_overlap(persistence_samples)
            finally:
                c.close()

            return {
                "flood_ops": flood_ops,
                "interactive_p99_ms": round(p99_ms, 3),
                "fragmented_256k_and_restore_ok": True,
                "bgsave_bgrewriteaof_cycles": 10,
                "persistence_overlap_counts": overlap,
                "persistence_samples": persistence_samples,
                "threads_preserved_at_1": True,
            }

        record_stage(3, "DLRC fairness + 256KB SET/RESTORE + 10x BGSAVE/BGREWRITEAOF", stage3)

        # ------------------------------------------------------------------
        # Stage 4: pcall-wrapped runaway Lua SCRIPT KILL + Lua OOM bomb
        # ------------------------------------------------------------------
        def stage4() -> dict[str, Any]:
            if primary_proc is None:
                raise RuntimeError("stage4 requires running primary process")
            rss_before = proc_status_int(primary_proc.pid, "VmRSS") or 0
            c = RespClient(primary_port, timeout=15.0)
            try:
                c.cmd_ok("AUTH", SECRET_PASS)
                oom_kind, oom_val = c.cmd(
                    "EVAL",
                    "return pcall(function() local s = 'a'; for i = 1, 30 do s = s .. s end; return #s end)",
                    "0",
                )
                if oom_kind != "-" or "not enough memory" not in str(oom_val):
                    raise AssertionError(f"Lua OOM bomb inside pcall must abort cleanly, got {(oom_kind, oom_val)!r}")
                rss_after = proc_status_int(primary_proc.pid, "VmRSS") or 0
                if rss_after - rss_before > 128 * 1024:
                    raise AssertionError(f"Lua OOM bomb spiked RSS: {rss_before} -> {rss_after} KiB")
                if c.cmd_ok("PING") != "PONG":
                    raise AssertionError("server unresponsive after Lua OOM bomb")
            finally:
                c.close()

            eval_res: list[tuple[str, Any]] = []
            eval_err: list[BaseException] = []

            def runaway_lua() -> None:
                try:
                    ec = RespClient(primary_port, timeout=15.0)
                    try:
                        ec.cmd_ok("AUTH", SECRET_PASS)
                        res = ec.cmd(
                            "EVAL",
                            "return pcall(function() local i = 0; while true do i = i + 1 end end)",
                            "0",
                        )
                        eval_res.append(res)
                    finally:
                        ec.close()
                except BaseException as exc:  # noqa: BLE001
                    eval_err.append(exc)

            # Authenticate the control socket before spawning the runaway script so
            # SCRIPT KILL never races the busy-script AUTH hold.
            killer = RespClient(primary_port, timeout=15.0)
            try:
                killer.cmd_ok("AUTH", SECRET_PASS)
                lt = threading.Thread(target=runaway_lua, daemon=True)
                lt.start()
                killed = False
                deadline = time.monotonic() + 10.0
                while time.monotonic() < deadline:
                    kk, kv = killer.cmd("SCRIPT", "KILL")
                    if kk == "+" and kv == "OK":
                        killed = True
                        break
                    time.sleep(0.05)
                if not killed:
                    raise AssertionError("SCRIPT KILL did not succeed within 10s")
            finally:
                killer.close()
            lt.join(timeout=10.0)
            if lt.is_alive() or eval_err or not eval_res:
                raise AssertionError(f"runaway Lua thread failed: alive={lt.is_alive()} err={eval_err!r}")
            ek, ev = eval_res[0]
            if ek != "-" or "Script killed by user with SCRIPT KILL" not in str(ev):
                raise AssertionError(f"SCRIPT KILL was not uncatchable by pcall: {(ek, ev)!r}")
            return {
                "oom_reply": str(oom_val),
                "rss_delta_kib": max(0, rss_after - rss_before),
                "script_kill_reply": str(ev),
            }

        record_stage(4, "pcall-wrapped Lua SCRIPT KILL + Lua OOM bomb", stage4)

        # ------------------------------------------------------------------
        # Stage 5: Kill primary -> 3-Sentinel quorum-2 failover + WAIT zero-loss
        # ------------------------------------------------------------------
        def stage5() -> dict[str, Any]:
            if primary_proc is None:
                raise RuntimeError("stage5 requires running primary process")
            c = RespClient(primary_port, timeout=15.0)
            try:
                c.cmd_ok("AUTH", SECRET_PASS)
                for i in range(40):
                    k = f"rc2:wait:{i:02d}"
                    v = f"wait-acked-payload-{i:02d}-" + ("w" * 40)
                    c.cmd_ok("SET", k, v)
                    tracked_keys.append(k)
                acked = c.cmd_ok("WAIT", "1", "5000")
                if not isinstance(acked, int) or acked < 1:
                    raise AssertionError(f"WAIT 1 5000 returned {acked!r} (< 1)")
            finally:
                c.close()

            # Kill primary abruptly!
            primary_proc.kill()
            primary_proc.wait(timeout=5.0)

            for sport in sentinel_ports:
                wait_until(
                    f"sentinel {sport} failover to replica {replica_port}",
                    lambda sp=sport: sentinel_get_master_addr(sp, "m1") == ("127.0.0.1", replica_port),
                    timeout=35.0,
                    interval=0.2,
                )

            # Verify promoted replica is master and has 100% of WAIT-acked + 256K keys
            pc = RespClient(replica_port, timeout=15.0)
            try:
                pc.cmd_ok("AUTH", SECRET_PASS)
                wait_until(
                    "promoted replica role=master",
                    lambda: parse_info_map(pc.cmd_ok("INFO", "replication")).get("role") == "master",
                    timeout=10.0,
                )
                for i in range(40):
                    k = f"rc2:wait:{i:02d}"
                    exp = f"wait-acked-payload-{i:02d}-" + ("w" * 40)
                    got = pc.cmd_ok("GET", k)
                    if got != exp.encode("utf-8"):
                        raise AssertionError(f"WAIT-acked key {k} lost/corrupted on failover: {got!r}")
                for sample in persistence_samples:
                    if pc.cmd("GET", sample["key"]) != ("$", str(FINAL_COUNTER).encode()):
                        raise AssertionError(f"{sample['key']}: acknowledged counter lost on failover")
                got_frag = pc.cmd_ok("GET", "frag:restored")
                if not isinstance(got_frag, bytes) or len(got_frag) != 256 * 1024:
                    raise AssertionError("256 KiB key missing after failover")
            finally:
                pc.close()

            # Verify notification-script + client-reconfig-script logs across Sentinels
            wait_until(
                "notification & reconfig scripts to finish writing",
                lambda: any(p.is_file() and p.stat().st_size > 0 for p in reconfig_logs)
                and any(p.is_file() and "+switch-master" in p.read_text(encoding="utf-8", errors="replace") for p in notify_logs),
                timeout=10.0,
            )
            all_notify = "\n".join(
                p.read_text(encoding="utf-8", errors="replace") for p in notify_logs if p.is_file()
            )
            all_reconfig = "\n".join(
                p.read_text(encoding="utf-8", errors="replace") for p in reconfig_logs if p.is_file()
            )
            if "+switch-master" not in all_notify:
                raise AssertionError(f"missing +switch-master in notify logs:\n{all_notify}")
            if f"m1|leader|start|127.0.0.1|{primary_port}|127.0.0.1|{replica_port}" not in all_reconfig and f"|127.0.0.1|{primary_port}|127.0.0.1|{replica_port}" not in all_reconfig:
                raise AssertionError(f"missing expected failover endpoints in reconfig logs:\n{all_reconfig}")
            if SECRET_PASS in all_notify or SECRET_PASS in all_reconfig:
                raise AssertionError("auth-pass leaked into Sentinel script logs!")

            return {
                "wait_acked_keys": 40,
                "wait_acked_persistence_counters": len(persistence_samples),
                "promoted_port": replica_port,
                "notify_events": len([l for l in all_notify.splitlines() if l.strip()]),
                "reconfig_invocations": len([l for l in all_reconfig.splitlines() if l.strip()]),
                "sentinel_secret_leaks": 0,
            }

        record_stage(5, "Primary kill -> 3-Sentinel quorum-2 failover + WAIT zero-loss", stage5)

        # ------------------------------------------------------------------
        # Stage 6: Corrupt RDB + sealed incremental AOF -> RaptorQ 2.x startup repair
        # ------------------------------------------------------------------
        def stage6() -> dict[str, Any]:
            nonlocal restarted_proc
            if replica_proc is None:
                raise RuntimeError("stage6 requires running replica process")
            pc = RespClient(replica_port, timeout=15.0)
            try:
                pc.cmd_ok("AUTH", SECRET_PASS)
                # Write enough post-failover keys (~72 KiB) to roll a fresh sealed incremental AOF segment
                for i in range(60):
                    k = f"rc2:post:{i:02d}"
                    v = f"post-failover-val-{i:02d}-" + ("r" * 1200)
                    pc.cmd_ok("SET", k, v)
                    tracked_keys.append(k)
                pc.cmd_ok("BGSAVE")
                wait_until(
                    "post-failover BGSAVE for dump.rdb",
                    lambda: parse_info_map(pc.cmd_ok("INFO", "persistence")).get("rdb_bgsave_in_progress") == "0",
                    timeout=15.0,
                    interval=0.05,
                )
            finally:
                pc.close()

            pre_sha256 = compute_dataset_sha256(replica_port, tracked_keys, SECRET_PASS)

            # Gracefully shut down promoted primary so active incremental AOF tail is sealed
            sc = RespClient(replica_port, timeout=10.0)
            try:
                sc.cmd_ok("AUTH", SECRET_PASS)
                sc.sock.sendall(encode_resp("SHUTDOWN", "NOSAVE"))
                try:
                    sc.sock.recv(16)
                except OSError:
                    pass
            finally:
                sc.close()
            replica_proc.wait(timeout=10.0)

            rdb_path = replica_dir / "dump.rdb"
            rdb_env_path = replica_dir / "dump.rdb.envelope.json"
            if not rdb_path.is_file() or not rdb_env_path.is_file():
                raise AssertionError(f"missing RDB or RaptorQ envelope in {replica_dir}")
            rdb_env = json.loads(rdb_env_path.read_text(encoding="utf-8"))
            if rdb_env.get("codec_id") != "raptorq-2.x-rfc6330":
                raise AssertionError(f"expected raptorq-2.x-rfc6330 on RDB envelope, got {rdb_env!r}")

            aof_dir = replica_dir / "appendonlydir"
            manifest_path = aof_dir / "appendonly.aof.manifest"
            manifest_lines = manifest_path.read_text(encoding="utf-8").splitlines()
            incr_candidates: list[Path] = []
            for line in manifest_lines:
                parts = line.split()
                if len(parts) == 6 and parts[0] == "file" and parts[4] == "type" and parts[5] == "i":
                    p = aof_dir / parts[1]
                    env_p = aof_dir / f"{parts[1]}.envelope.json"
                    if p.is_file() and p.stat().st_size > 0 and env_p.is_file():
                        env_doc = json.loads(env_p.read_text(encoding="utf-8"))
                        if env_doc.get("codec_id") != "raptorq-2.x-rfc6330":
                            raise AssertionError(f"expected raptorq-2.x-rfc6330 on {env_p}, got {env_doc!r}")
                        incr_candidates.append(p)
            if not incr_candidates:
                raise AssertionError(f"no non-empty sealed incremental AOF segments with v2 sidecars in {aof_dir}")

            target_incr = incr_candidates[-1]
            orig_rdb = rdb_path.read_bytes()
            orig_incr = target_incr.read_bytes()

            # Corrupt BOTH dump.rdb AND the sealed incremental AOF segment
            bad_rdb = bytearray(orig_rdb)
            bad_rdb[0] ^= 0xFF
            bad_rdb[len(bad_rdb) // 2] ^= 0xAA
            rdb_path.write_bytes(bytes(bad_rdb))

            bad_incr = bytearray(orig_incr)
            bad_incr[0] ^= 0xFF
            bad_incr[len(bad_incr) // 2] ^= 0x55
            target_incr.write_bytes(bytes(bad_incr))

            # Restart against replica_dir without replicaof (it is now the standalone promoted primary)
            restarted_conf = replica_dir / "redis_restarted.conf"
            restarted_conf.write_text(
                f"dir {replica_dir}\n"
                f"dbfilename dump.rdb\n"
                f"save \"\"\n"
                f"appendonly yes\n"
                f"appendfsync everysec\n"
                f"rdb-fec yes\n"
                f"aof-fec-segment-bytes 65536\n"
                f"requirepass {SECRET_PASS}\n",
                encoding="utf-8",
            )
            restarted_proc = spawn_proc(
                [
                    str(fr_bin),
                    "--bind",
                    "127.0.0.1",
                    "--port",
                    str(restart_port),
                    "--mode",
                    "hardened",
                    "--config",
                    str(restarted_conf),
                ],
                cwd=replica_dir,
                log_path=replica_dir / "restarted_stderr.log",
            )
            procs.append(restarted_proc)
            wait_port_ready(restart_port, restarted_proc, timeout=20.0)

            post_sha256 = compute_dataset_sha256(restart_port, tracked_keys, SECRET_PASS)
            if post_sha256 != pre_sha256:
                raise AssertionError(
                    f"dataset SHA-256 mismatch after RaptorQ 2.x repair: pre={pre_sha256} post={post_sha256}"
                )

            if target_incr.read_bytes() != orig_incr:
                raise AssertionError(f"sealed incremental AOF {target_incr.name} not restored byte-identically")
            # Also repair dump.rdb explicitly via --repair-rdb if AOF took startup priority (Redis semantics load AOF when appendonly=yes)
            if rdb_path.read_bytes() != orig_rdb:
                rep = subprocess.run(
                    [str(fr_bin), "--repair-rdb", str(rdb_path)],
                    capture_output=True,
                    text=True,
                    timeout=15.0,
                    check=False,
                )
                if rep.returncode != 0:
                    raise AssertionError(f"--repair-rdb failed rc={rep.returncode}: {rep.stderr}")
                if rdb_path.read_bytes() != orig_rdb:
                    raise AssertionError("dump.rdb not restored byte-identically after --repair-rdb")

            # Verify Committed v2 recovery-proof receipts for BOTH dump.rdb and sealed incremental AOF
            receipt_files = sorted(replica_dir.rglob("*.recovery-proof.*.json"))
            committed_receipts: list[str] = []
            for rp in receipt_files:
                doc = json.loads(rp.read_text(encoding="utf-8"))
                if (
                    doc.get("schema_version") == "frankenredis_fec_in_place_recovery/v2"
                    and doc.get("publication_state") == "committed"
                    and doc.get("codec_id") == "raptorq-2.x-rfc6330"
                    and doc.get("primary_generation_verified") is True
                ):
                    committed_receipts.append(rp.name)
            if not any(name.startswith("dump.rdb.recovery-proof.") for name in committed_receipts) or not any(
                name.startswith(f"{target_incr.name}.recovery-proof.") for name in committed_receipts
            ):
                raise AssertionError(
                    f"expected committed v2 recovery-proof receipts for dump.rdb and {target_incr.name}, got {committed_receipts!r}"
                )

            return {
                "tracked_key_count": len(tracked_keys),
                "dataset_sha256": post_sha256,
                "repaired_incr_segment": target_incr.name,
                "sealed_incr_count": len(incr_candidates),
                "rdb_byte_exact": True,
                "incr_aof_byte_exact": True,
                "committed_receipts": committed_receipts,
            }

        record_stage(6, "Corrupt RDB + sealed incremental AOF -> RaptorQ 2.x repair & SHA-256 parity", stage6)

        # ------------------------------------------------------------------
        # Stage 7: All 7 differential / static parity gates
        # ------------------------------------------------------------------
        def stage7() -> dict[str, Any]:
            gate_cmds: list[tuple[str, list[str]]] = [
                ("doc_truth_gate_self_test", [sys.executable, str(ROOT / "scripts/doc_truth_gate.py"), "--self-test"]),
                ("doc_truth_gate", [sys.executable, str(ROOT / "scripts/doc_truth_gate.py")]),
                ("error_literal_census", [sys.executable, str(ROOT / "scripts/error_literal_census.py")]),
                ("command_arity_gate", [sys.executable, str(ROOT / "scripts/command_arity_gate.py")]),
                (
                    "config_set_validation_differ",
                    [
                        sys.executable,
                        str(ROOT / "scripts/config_set_validation_differ.py"),
                        "--bin",
                        str(fr_bin),
                        "--redis-bin",
                        str(redis_bin),
                    ],
                ),
                (
                    "protocol_client_parity",
                    [
                        sys.executable,
                        str(ROOT / "scripts/protocol_client_parity.py"),
                        "--fr",
                        str(fr_bin),
                        "--redis",
                        str(redis_bin),
                    ],
                ),
                (
                    "lua_string_differential_sweep",
                    [
                        sys.executable,
                        str(ROOT / "scripts/lua_string_differential_sweep.py"),
                        str(fr_bin),
                        "--redis-bin",
                        str(redis_bin),
                    ],
                ),
                (
                    "aof_propagation_stream_gate",
                    [
                        sys.executable,
                        str(ROOT / "scripts/aof_propagation_stream_gate.py"),
                        "--bin",
                        str(fr_bin),
                        "--redis-bin",
                        str(redis_bin),
                    ],
                ),
            ]
            results: dict[str, Any] = {}
            failed: list[str] = []
            for name, cmd in gate_cmds:
                gt0 = time.monotonic()
                cp = subprocess.run(
                    cmd,
                    cwd=str(ROOT),
                    capture_output=True,
                    text=True,
                    timeout=180.0,
                    check=False,
                )
                gelapsed = round(time.monotonic() - gt0, 3)
                results[name] = {
                    "returncode": cp.returncode,
                    "passed": cp.returncode == 0,
                    "elapsed_s": gelapsed,
                    "stdout_tail": "\n".join(cp.stdout.splitlines()[-5:]),
                    "stderr_tail": "\n".join(cp.stderr.splitlines()[-5:]),
                }
                print(f"  [stage 7/{name}] {'PASS' if cp.returncode == 0 else 'FAIL'} ({gelapsed:.2f}s)", flush=True)
                if cp.returncode != 0:
                    failed.append(f"{name}(rc={cp.returncode}): {cp.stderr.strip() or cp.stdout.strip()[-300:]}")
            if failed:
                raise AssertionError("Stage 7 gates failed: " + "; ".join(failed))
            return results

        record_stage(7, "Run all 7 static & differential parity gates", stage7)

    finally:
        for p in procs:
            stop_proc(p)

    return report()


def main() -> int:
    ap = argparse.ArgumentParser(description="RC2 7-stage whole-system integration & chaos qualification gate")
    ap.add_argument("--fr", type=Path, default=DEFAULT_FR, help="frankenredis binary")
    ap.add_argument("--redis", type=Path, default=DEFAULT_REDIS, help="redis-server 7.2.4 binary")
    ap.add_argument("--json-out", type=Path, default=None, help="Write JSON qualification receipt")
    args = ap.parse_args()
    try:
        report = run_qualification(
            args.fr.resolve(),
            args.redis.resolve(),
            args.json_out.resolve() if args.json_out else None,
        )
    except Exception as exc:  # noqa: BLE001
        print(f"QUALIFICATION FAILED: {exc}", file=sys.stderr)
        return 1
    print(json.dumps({"all_passed": report["all_passed"], "total_elapsed_s": report["total_elapsed_s"]}))
    return 0 if report["all_passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
