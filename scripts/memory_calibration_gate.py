#!/usr/bin/env python3
"""memory_calibration_gate.py — Fresh-process VmRSS & INFO memory used_memory
calibration gate comparing FrankenRedis against live vendored Redis 7.2.4 across
all 6 workload classes + real-RSS maxmemory eviction protection.

Workloads (j6rnr.8 / j6rnr.3):
  1. strings_1m     : 1,000,000 short strings (ratio <= 1.05x)
  2. hashes_100k    :   100,000 x 10-field hashes (ratio <= 0.95x)
  3. zsets_20k      :    20,000 x 50-member zsets (ratio <= 0.95x)
  4. sets_20k       :    20,000 x 50-member sets (ratio <= 0.95x)
  5. lists_20k      :    20,000 x 50-item lists (ratio <= 0.95x)
  6. streams_20k    :    20,000 x 20-entry streams (ratio <= 0.95x)

Also checks INFO memory `used_memory / VmRSS` within [0.90, 1.10] on all 6
workloads, and verifies `maxmemory 64mb` eviction engages before kernel VmRSS
exceeds 72 MiB.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Dict, List, Optional, Tuple


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def reserve_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def encode_cmd(*parts: bytes) -> bytes:
    chunks = [f"*{len(parts)}\r\n".encode()]
    for p in parts:
        chunks.append(f"${len(p)}\r\n".encode())
        chunks.append(p)
        chunks.append(b"\r\n")
    return b"".join(chunks)


class RespClient:
    def __init__(self, port: int, timeout: float = 30.0) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = bytearray()
        self.pos = 0

    def close(self) -> None:
        self.sock.close()

    def _fill(self) -> None:
        if self.pos > 65536 and self.pos == len(self.buf):
            self.buf.clear()
            self.pos = 0
        data = self.sock.recv(1 << 16)
        if not data:
            raise EOFError("server closed connection")
        self.buf.extend(data)

    def _readline(self) -> bytes:
        while True:
            idx = self.buf.find(b"\r\n", self.pos)
            if idx != -1:
                line = bytes(self.buf[self.pos : idx])
                self.pos = idx + 2
                return line
            self._fill()

    def _readexact(self, n: int) -> bytes:
        while len(self.buf) - self.pos < n:
            self._fill()
        out = bytes(self.buf[self.pos : self.pos + n])
        self.pos += n
        return out

    def read_reply(self):
        line = self._readline()
        prefix = line[:1]
        body = line[1:]
        if prefix == b"+":
            return body.decode("utf-8", errors="replace")
        if prefix == b"-":
            raise RuntimeError(f"server error: {body.decode('utf-8', errors='replace')}")
        if prefix == b":":
            return int(body)
        if prefix == b"$":
            n = int(body)
            if n < 0:
                return None
            payload = self._readexact(n)
            crlf = self._readexact(2)
            assert crlf == b"\r\n"
            return payload
        if prefix == b"*":
            n = int(body)
            if n < 0:
                return None
            return [self.read_reply() for _ in range(n)]
        raise RuntimeError(f"unexpected RESP prefix: {line!r}")

    def cmd(self, *parts: bytes):
        self.sock.sendall(encode_cmd(*parts))
        return self.read_reply()

    def send_pipeline(self, wire: bytes, count: int) -> None:
        self.sock.sendall(wire)
        for _ in range(count):
            self.read_reply()


def read_vmrss_bytes(pid: int) -> int:
    with open(f"/proc/{pid}/status", "r", encoding="utf-8") as f:
        for line in f:
            if line.startswith("VmRSS:"):
                kb = int(line.split()[1])
                return kb * 1024
    raise RuntimeError(f"VmRSS not found in /proc/{pid}/status")


def parse_info_memory(raw: bytes) -> Dict[str, int]:
    out: Dict[str, int] = {}
    for line in raw.decode("utf-8", errors="replace").splitlines():
        if ":" in line and not line.startswith("#"):
            k, v = line.split(":", 1)
            v = v.strip()
            if re.fullmatch(r"-?\d+", v):
                out[k.strip()] = int(v)
    return out


def spawn_server(
    binary: Path,
    port: int,
    workdir: Path,
    is_redis: bool,
    extra_args: Optional[List[str]] = None,
) -> subprocess.Popen:
    if is_redis:
        args = [
            str(binary),
            "--bind",
            "127.0.0.1",
            "--port",
            str(port),
            "--dir",
            str(workdir),
            "--save",
            "",
            "--appendonly",
            "no",
            "--loglevel",
            "warning",
        ]
    else:
        args = [
            str(binary),
            "--bind",
            "127.0.0.1",
            "--port",
            str(port),
            "--dir",
            str(workdir),
            "--save",
            "",
            "--appendonly",
            "no",
        ]
    if extra_args:
        args.extend(extra_args)
    proc = subprocess.Popen(
        args,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    deadline = time.monotonic() + 15.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"{binary} exited early ({proc.returncode}): {err}")
        try:
            c = RespClient(port, timeout=1.0)
            pong = c.cmd(b"PING")
            c.close()
            if pong == "PONG":
                return proc
        except OSError:
            time.sleep(0.05)
    proc.kill()
    raise RuntimeError(f"timed out waiting for {binary} on port {port}")


def load_workload(client: RespClient, name: str, scale: float = 1.0) -> int:
    def scaled(n: int) -> int:
        return max(10, int(round(n * scale)))

    if name == "strings_1m":
        total = scaled(1_000_000)
        batch_size = 500
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            for k in range(idx, end):
                chunks.append(encode_cmd(b"SET", f"s:{k}".encode(), f"v:{k:08d}".encode()))
            client.send_pipeline(b"".join(chunks), end - idx)
            idx = end
        return total

    if name == "hashes_100k":
        total = scaled(100_000)
        batch_size = 200
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            for k in range(idx, end):
                parts = [b"HSET", f"h:{k}".encode()]
                for f in range(10):
                    parts.append(f"f{f}".encode())
                    parts.append(f"val:{k}:{f}".encode())
                chunks.append(encode_cmd(*parts))
            client.send_pipeline(b"".join(chunks), end - idx)
            idx = end
        return total

    if name == "zsets_20k":
        total = scaled(20_000)
        batch_size = 100
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            for k in range(idx, end):
                parts = [b"ZADD", f"z:{k}".encode()]
                for m in range(50):
                    parts.append(str(m).encode())
                    parts.append(f"m:{m:03d}".encode())
                chunks.append(encode_cmd(*parts))
            client.send_pipeline(b"".join(chunks), end - idx)
            idx = end
        return total

    if name == "sets_20k":
        total = scaled(20_000)
        batch_size = 100
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            for k in range(idx, end):
                parts = [b"SADD", f"set:{k}".encode()]
                for m in range(50):
                    parts.append(f"member:{m:03d}".encode())
                chunks.append(encode_cmd(*parts))
            client.send_pipeline(b"".join(chunks), end - idx)
            idx = end
        return total

    if name == "lists_20k":
        total = scaled(20_000)
        batch_size = 100
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            for k in range(idx, end):
                parts = [b"RPUSH", f"l:{k}".encode()]
                for m in range(50):
                    parts.append(f"item:{m:03d}".encode())
                chunks.append(encode_cmd(*parts))
            client.send_pipeline(b"".join(chunks), end - idx)
            idx = end
        return total

    if name == "streams_20k":
        total = scaled(20_000)
        batch_size = 50
        idx = 0
        while idx < total:
            end = min(total, idx + batch_size)
            chunks = []
            cmd_count = 0
            for k in range(idx, end):
                key = f"st:{k}".encode()
                for e in range(20):
                    chunks.append(encode_cmd(b"XADD", key, b"*", b"f1", f"v{e:02d}".encode()))
                    cmd_count += 1
            client.send_pipeline(b"".join(chunks), cmd_count)
            idx = end
        return total

    raise ValueError(f"unknown workload: {name}")


def measure_engine(binary: Path, is_redis: bool, workload: str, scale: float) -> Dict[str, object]:
    with tempfile.TemporaryDirectory(prefix=f"memcal-{workload}-") as tmp:
        port = reserve_port()
        proc = spawn_server(binary, port, Path(tmp), is_redis=is_redis)
        try:
            base_rss = read_vmrss_bytes(proc.pid)
            client = RespClient(port, timeout=60.0)
            t0 = time.monotonic()
            loaded_keys = load_workload(client, workload, scale=scale)
            elapsed_s = time.monotonic() - t0
            dbsize = int(client.cmd(b"DBSIZE"))
            info_raw = client.cmd(b"INFO", b"memory")
            client.close()
            time.sleep(0.1)
            post_rss = read_vmrss_bytes(proc.pid)
            info = parse_info_memory(info_raw)
            used_mem = info.get("used_memory", 0)
            return {
                "pid": proc.pid,
                "loaded_keys": loaded_keys,
                "dbsize": dbsize,
                "load_elapsed_s": round(elapsed_s, 3),
                "base_rss_bytes": base_rss,
                "post_rss_bytes": post_rss,
                "delta_rss_bytes": max(0, post_rss - base_rss),
                "info_used_memory_bytes": used_mem,
                "used_memory_vs_vmrss_ratio": round(used_mem / post_rss, 4) if post_rss else 0.0,
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def run_maxmemory_eviction_check(fr_bin: Path, limit_mb: int = 64, max_rss_mb: int = 72) -> Dict[str, object]:
    with tempfile.TemporaryDirectory(prefix="memcal-maxmem-") as tmp:
        port = reserve_port()
        proc = spawn_server(
            fr_bin,
            port,
            Path(tmp),
            is_redis=False,
            extra_args=[
                "--maxmemory",
                f"{limit_mb}mb",
                "--maxmemory-policy",
                "allkeys-lru",
            ],
        )
        try:
            client = RespClient(port, timeout=30.0)
            payload = b"x" * 1024
            peak_rss = read_vmrss_bytes(proc.pid)
            # Load ~120 MiB of raw payload across strings + hashes to force eviction past 64 MiB.
            for batch in range(240):
                chunks = []
                for i in range(500):
                    idx = batch * 500 + i
                    if idx % 2 == 0:
                        chunks.append(encode_cmd(b"SET", f"mm:s:{idx}".encode(), payload))
                    else:
                        chunks.append(
                            encode_cmd(b"HSET", f"mm:h:{idx}".encode(), b"f0", payload[:512], b"f1", payload[512:])
                        )
                client.send_pipeline(b"".join(chunks), 500)
                if batch % 20 == 19:
                    peak_rss = max(peak_rss, read_vmrss_bytes(proc.pid))
            info_mem = parse_info_memory(client.cmd(b"INFO", b"memory"))
            info_stats = parse_info_memory(client.cmd(b"INFO", b"stats"))
            final_rss = read_vmrss_bytes(proc.pid)
            peak_rss = max(peak_rss, final_rss)
            client.close()
            evicted = info_stats.get("evicted_keys", 0)
            used_mem = info_mem.get("used_memory", 0)
            passed = evicted > 0 and peak_rss <= max_rss_mb * 1024 * 1024
            return {
                "limit_mb": limit_mb,
                "max_rss_mb": max_rss_mb,
                "peak_rss_bytes": peak_rss,
                "final_rss_bytes": final_rss,
                "info_used_memory_bytes": used_mem,
                "evicted_keys": evicted,
                "used_memory_vs_vmrss_ratio": round(used_mem / final_rss, 4) if final_rss else 0.0,
                "passed": passed,
            }
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()


def main() -> int:
    parser = argparse.ArgumentParser(description="Fresh-process VmRSS & used_memory calibration gate")
    parser.add_argument("--fr", default="target/release-perf/frankenredis", help="Path to frankenredis binary")
    parser.add_argument(
        "--redis",
        default="legacy_redis_code/redis/src/redis-server",
        help="Path to vendored Redis 7.2.4 binary",
    )
    parser.add_argument(
        "--workloads",
        default="strings_1m,hashes_100k,zsets_20k,sets_20k,lists_20k,streams_20k",
        help="Comma-separated workload list",
    )
    parser.add_argument("--scale", type=float, default=1.0, help="Dataset scale factor (default 1.0)")
    parser.add_argument("--skip-maxmemory", action="store_true", help="Skip 64MB maxmemory eviction check")
    parser.add_argument("--enforce", action="store_true", help="Exit non-zero if any gate fails")
    parser.add_argument("--json-out", help="Optional JSON report output path")
    args = parser.parse_args()

    fr_bin = Path(args.fr)
    redis_bin = Path(args.redis)
    if not fr_bin.is_file():
        print(f"ERROR: frankenredis binary not found: {fr_bin}", file=sys.stderr)
        return 2
    if not redis_bin.is_file():
        print(f"ERROR: redis-server binary not found: {redis_bin}", file=sys.stderr)
        return 2

    fr_sha = sha256_file(fr_bin)
    redis_sha = sha256_file(redis_bin)
    workloads = [w.strip() for w in args.workloads.split(",") if w.strip()]
    rows = []
    all_passed = True

    for wl in workloads:
        fr_res = measure_engine(fr_bin, is_redis=False, workload=wl, scale=args.scale)
        rd_res = measure_engine(redis_bin, is_redis=True, workload=wl, scale=args.scale)
        rss_ratio = fr_res["post_rss_bytes"] / rd_res["post_rss_bytes"] if rd_res["post_rss_bytes"] else 0.0
        rss_limit = 1.05 if wl == "strings_1m" else 0.95
        cal_ratio = fr_res["used_memory_vs_vmrss_ratio"]
        rss_ok = rss_ratio <= rss_limit
        cal_ok = 0.90 <= cal_ratio <= 1.10
        row_ok = rss_ok and cal_ok
        if not row_ok:
            all_passed = False
        row = {
            "workload": wl,
            "scale": args.scale,
            "fr": fr_res,
            "redis": rd_res,
            "fr_vs_redis_rss_ratio": round(rss_ratio, 4),
            "rss_limit": rss_limit,
            "rss_ok": rss_ok,
            "calibration_ok": cal_ok,
            "passed": row_ok,
        }
        rows.append(row)
        print(
            json.dumps(
                {
                    "workload": wl,
                    "fr_rss_mb": round(fr_res["post_rss_bytes"] / (1024 * 1024), 2),
                    "redis_rss_mb": round(rd_res["post_rss_bytes"] / (1024 * 1024), 2),
                    "rss_ratio": row["fr_vs_redis_rss_ratio"],
                    "rss_limit": rss_limit,
                    "fr_used_mem_mb": round(fr_res["info_used_memory_bytes"] / (1024 * 1024), 2),
                    "used_over_rss": cal_ratio,
                    "passed": row_ok,
                }
            ),
            flush=True,
        )

    maxmem_res = None
    if not args.skip_maxmemory:
        maxmem_res = run_maxmemory_eviction_check(fr_bin)
        if not maxmem_res["passed"]:
            all_passed = False
        print(json.dumps({"maxmemory_check": maxmem_res}), flush=True)

    report = {
        "schema_version": "fr_memory_calibration_gate/v1",
        "fr_binary": str(fr_bin),
        "fr_elf_sha256": fr_sha,
        "redis_binary": str(redis_bin),
        "redis_elf_sha256": redis_sha,
        "scale": args.scale,
        "workloads": rows,
        "maxmemory_check": maxmem_res,
        "all_passed": all_passed,
    }
    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    return 0 if (all_passed or not args.enforce) else 1


if __name__ == "__main__":
    raise SystemExit(main())
