#!/usr/bin/env python3
"""Cold upgrade, interrupted publication, RaptorQ generation-bound recovery & fallback gate.

Implements frankenredis-rc3-7xfds.42 against real, hash-pinned binaries:
- Signed v0.3.0 FrankenRedis (previous release)
- Pinned Redis 7.2.4 oracle
- Candidate FrankenRedis (strict + hardened)
- fr-fec CLI (generation-bound v1/v2 RaptorQ sidecar & recovery)

Never mutates any source directory; works solely on isolated temporary copies, retains
pristine originals, verifies pre/post tree hashes, and never records key material or
MAC inputs in logs.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

import _live_pair as pair

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

SCHEMA_VERSION = "fr_testlog_v1"
DEFAULT_SEED = 20261213
BINARY_VAL = b"A\x00\xff"
QUOTED_FN = '#!lua name="qlib"\nredis.register_function("qfn", function() return 7 end)'
PLAIN_FN = "#!lua name=plib\nredis.register_function('pfn', function() return 11 end)"
EXCLUDED_TREE_NAMES = {".frankenredis-fec.key"}
# SHA-256 of the frankenredis member of each v0.3.0 tarball, after checking
# the archive against the release's minisign-verified SHA256SUMS.
V030_BINARIES = {
    "9a96e8b0f4d8775b633497b7d4b3becfee031ade45c5c6133587a25d945dfe03": "aarch64-apple-darwin",
    "555c718180541325f24d5726fe2d0d41eecdd4185bad5f056823afb268da9b72": "aarch64-unknown-linux-gnu",
    "ab4958fb96717b5bde1c7f238608e123d99a052b5f12a5f7ec2d631dbd841f6d": "x86_64-apple-darwin",
    "f6082e1ae4ac6395478eba52d2e0db0f752dea1425b2936b9f6fe3283e5e6495": "x86_64-unknown-linux-gnu",
}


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


def tree_hash(root: Path) -> dict[str, str]:
    """Deterministic map of relative path -> sha256 excluding ephemeral lock/key/log files."""
    out: dict[str, str] = {}
    if not root.exists():
        return out
    for p in sorted(root.rglob("*")):
        if not p.is_file():
            continue
        name = p.name
        if (
            name in EXCLUDED_TREE_NAMES
            or name.endswith(".lock")
            or name.endswith(".log")
            or name.startswith(".frankenredis-generation-")
        ):
            continue
        rel = str(p.relative_to(root))
        out[rel] = sha256_file(p)
    return out


def tree_digest(root: Path) -> str:
    return sha256_bytes(json.dumps(tree_hash(root), sort_keys=True).encode("utf-8"))


def git_revision() -> str:
    return subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True, timeout=10,
    ).strip()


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


def read_resp(sock: socket.socket, buf: bytearray, timeout: float = 5.0) -> Any:
    sock.settimeout(timeout)

    def ensure(n: int) -> None:
        while len(buf) < n:
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF reading RESP")
            buf.extend(chunk)

    def read_line() -> bytes:
        while True:
            idx = buf.find(b"\r\n")
            if idx != -1:
                line = bytes(buf[:idx])
                del buf[: idx + 2]
                return line
            chunk = sock.recv(65536)
            if not chunk:
                raise EOFError("unexpected EOF reading RESP line")
            buf.extend(chunk)

    line = read_line()
    kind, rest = line[:1], line[1:]
    if kind == b"+":
        return ("+", rest.decode("utf-8", errors="replace"))
    if kind == b"-":
        return ("-", rest.decode("utf-8", errors="replace"))
    if kind == b":":
        return (":", int(rest))
    if kind == b"$":
        n = int(rest)
        if n < 0:
            return ("$", None)
        ensure(n + 2)
        body = bytes(buf[:n])
        del buf[: n + 2]
        return ("$", body)
    if kind == b"*":
        n = int(rest)
        if n < 0:
            return ("*", None)
        return ("*", [read_resp(sock, buf, timeout) for _ in range(n)])
    raise ValueError(f"unsupported RESP frame: {line!r}")


class Client:
    def __init__(self, port: int, timeout: float = 5.0) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.buf = bytearray()
        self.timeout = timeout

    def close(self) -> None:
        try:
            self.sock.close()
        except Exception:
            pass

    def __enter__(self) -> Client:
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    def cmd(self, *args: bytes | str) -> Any:
        self.sock.sendall(resp_cmd(*args))
        return read_resp(self.sock, self.buf, self.timeout)

    def ok(self, *args: bytes | str) -> Any:
        r = self.cmd(*args)
        check(r == ("+", "OK"), f"expected +OK for {args[:2]}, got {r!r}")
        return r


def isolated_env() -> dict[str, str]:
    # Neither a cold boot nor fr-fec may read or provision an operator's key.
    env = os.environ.copy()
    env.pop("FRANKENREDIS_FEC_AUTH_KEY_FILE", None)
    return env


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
    cmd = [
        str(binary),
        "--bind",
        "127.0.0.1",
        "--port",
        str(port),
        "--dir",
        str(data_dir),
        "--save",
        "",
    ]
    if is_redis:
        cmd.extend(["--protected-mode", "no"])
    cmd.extend(extra_args)
    with log_path.open("xb") as fh:
        proc = subprocess.Popen(cmd, cwd=data_dir, env=isolated_env(), stdout=fh, stderr=subprocess.STDOUT)
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stop_server(proc)
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-1200:]
            raise RuntimeError(f"server exited early (rc={proc.returncode}): {tail}")
        try:
            with Client(port, timeout=1.0) as c:
                if c.cmd("PING") == ("+", "PONG"):
                    kind, info = c.cmd("INFO", "server")
                    check(kind == "$" and isinstance(info, bytes)
                          and f"process_id:{proc.pid}".encode() in info.splitlines(),
                          "cold boot reached a different process")
                    if is_redis:
                        check(b"redis_version:7.2.4" in info.splitlines(), "wrong live Redis version")
                    return proc
        except OSError:
            time.sleep(0.03)
        except BaseException:
            stop_server(proc)
            raise
    stop_server(proc)
    raise TimeoutError(f"server on port {port} did not become ready")


def stop_server(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)


def expect_startup_failure(
    binary: Path,
    data_dir: Path,
    log_path: Path,
    extra_args: list[str],
    *,
    timeout: float = 5.0,
) -> tuple[int, str]:
    """Start server expecting fail-closed non-zero exit (must NOT become ready)."""
    port = free_port()
    cmd = [
        str(binary),
        "--bind",
        "127.0.0.1",
        "--port",
        str(port),
        "--dir",
        str(data_dir),
        "--save",
        "",
        *extra_args,
    ]
    with log_path.open("xb") as fh:
        proc = subprocess.Popen(cmd, cwd=data_dir, env=isolated_env(), stdout=fh, stderr=subprocess.STDOUT)
    try:
        rc = proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        raise AssertionError(f"server unexpectedly stayed alive instead of failing closed! log={log_path}")
    finally:
        stop_server(proc)
    text = log_path.read_text(encoding="utf-8", errors="replace")
    check(rc > 0, f"expected startup rejection, got rc={rc}; log={text[-400:]}")
    return rc, text


def seed_rich_dataset(
    port: int,
    *,
    include_quoted_fn: bool,
    deadline_ms: int,
    ledger: list[dict[str, Any]],
) -> None:
    """Populate all required data structures + functions + DB3 duplicate + TTL."""
    with Client(port) as c:
        r_plain = c.cmd("FUNCTION", "LOAD", PLAIN_FN)
        check(r_plain == ("$", b"plib"), f"FUNCTION LOAD plain failed: {r_plain!r}")
        ledger.append({"op": "FUNCTION LOAD plain"})
        if include_quoted_fn:
            r_quoted = c.cmd("FUNCTION", "LOAD", QUOTED_FN)
            check(r_quoted == ("$", b"qlib"), f"FUNCTION LOAD quoted failed: {r_quoted!r}")
            ledger.append({"op": "FUNCTION LOAD quoted"})
        c.ok("SET", "bin:key", BINARY_VAL)
        c.cmd("HSET", "h:key", "f1", "v1", "f2", BINARY_VAL)
        c.cmd("RPUSH", "l:key", "e1", "e2", "e3")
        c.cmd("ZADD", "z:key", "1.5", "m1", "2.75", "m2")
        sid = c.cmd("XADD", "s:key", "1000-0", "kind", "upgrade")
        check(sid == ("$", b"1000-0"), f"XADD failed: {sid!r}")
        c.ok("XGROUP", "CREATE", "s:key", "cg1", "0")
        xg = c.cmd("XREADGROUP", "GROUP", "cg1", "c1", "COUNT", "1", "STREAMS", "s:key", ">")
        check(xg[0] == "*" and len(xg[1]) == 1, f"XREADGROUP failed: {xg!r}")
        c.ok("SET", "ttl:key", "still-alive")
        check(c.cmd("PEXPIREAT", "ttl:key", str(deadline_ms)) == (":", 1), "PEXPIREAT failed")
        c.ok("SET", "dup:key", "db0-value")
        check(c.cmd("INCR", "ctr:key") == (":", 1), "INCR 1 failed")
        check(c.cmd("INCR", "ctr:key") == (":", 2), "INCR 2 failed")
        c.ok("SELECT", "3")
        c.ok("SET", "dup:key", "db3-value")
        c.ok("SELECT", "0")
        ledger.append({"op": "seed_rich_dataset", "deadline_ms": deadline_ms, "counter": 2})


def read_semantic_state(port: int, *, expect_quoted_fn: bool, expect_post_write: bool = False) -> dict[str, Any]:
    """Read and validate semantic state directly (not merely DEBUG DIGEST)."""
    with Client(port) as c:
        pfn = c.cmd("FCALL", "pfn", "0")
        check(pfn == (":", 11), f"FCALL pfn expected 11, got {pfn!r}")
        qfn_val = None
        if expect_quoted_fn:
            qfn = c.cmd("FCALL", "qfn", "0")
            check(qfn == (":", 7), f"FCALL qfn expected 7, got {qfn!r}")
            qfn_val = 7
        bin_v = c.cmd("GET", "bin:key")
        check(bin_v == ("$", BINARY_VAL), f"bin:key mismatch: {bin_v!r}")
        h_v = c.cmd("HGET", "h:key", "f2")
        check(h_v == ("$", BINARY_VAL), f"h:key f2 mismatch: {h_v!r}")
        h_f1 = c.cmd("HGET", "h:key", "f1")
        check(h_f1 == ("$", b"v1"), f"h:key f1 mismatch: {h_f1!r}")
        l_v = c.cmd("LRANGE", "l:key", "0", "-1")
        check(l_v == ("*", [("$", b"e1"), ("$", b"e2"), ("$", b"e3")]), f"l:key mismatch: {l_v!r}")
        z_v = c.cmd("ZRANGE", "z:key", "0", "-1", "WITHSCORES")
        check(
            z_v == ("*", [("$", b"m1"), ("$", b"1.5"), ("$", b"m2"), ("$", b"2.75")]),
            f"z:key mismatch: {z_v!r}",
        )
        s_len = c.cmd("XLEN", "s:key")
        check(s_len == (":", 1), f"s:key XLEN mismatch: {s_len!r}")
        xp = c.cmd("XPENDING", "s:key", "cg1")
        check(xp[0] == "*" and xp[1][0] == (":", 1), f"s:key XPENDING count mismatch: {xp!r}")
        ttl_v = c.cmd("GET", "ttl:key")
        check(ttl_v == ("$", b"still-alive"), f"ttl:key missing: {ttl_v!r}")
        pttl = c.cmd("PTTL", "ttl:key")
        check(pttl[0] == ":" and pttl[1] > 1000, f"ttl:key expired unexpectedly: {pttl!r}")
        db0_dup = c.cmd("GET", "dup:key")
        check(db0_dup == ("$", b"db0-value"), f"DB0 dup:key mismatch: {db0_dup!r}")
        ctr = c.cmd("GET", "ctr:key")
        expected_ctr = b"3" if expect_post_write else b"2"
        check(ctr == ("$", expected_ctr), f"ctr:key expected {expected_ctr!r}, got {ctr!r}")
        c.ok("SELECT", "3")
        db3_dup = c.cmd("GET", "dup:key")
        check(db3_dup == ("$", b"db3-value"), f"DB3 dup:key mismatch: {db3_dup!r}")
        if expect_post_write:
            pw = c.cmd("GET", "post:upgrade:db3")
            check(pw == ("$", b"survived-second-boot"), f"DB3 post-upgrade write lost: {pw!r}")
        c.ok("SELECT", "0")
        return {
            "pfn": 11,
            "qfn": qfn_val,
            "bin_sha256": sha256_bytes(BINARY_VAL)[:16],
            "hash_ok": True,
            "list_len": 3,
            "zset_len": 2,
            "stream_pending": 1,
            "ttl_remaining_ms_gt_1000": True,
            "db0_dup": "db0-value",
            "db3_dup": "db3-value",
            "counter": int(expected_ctr),
        }


def apply_post_upgrade_write(port: int, *, save_rdb: bool) -> None:
    with Client(port) as c:
        check(c.cmd("INCR", "ctr:key") == (":", 3), "post-upgrade INCR failed")
        c.ok("SELECT", "3")
        c.ok("SET", "post:upgrade:db3", "survived-second-boot")
        c.ok("SELECT", "0")
        if save_rdb:
            c.ok("SAVE")


def run_cold_upgrade_layouts(
    fr_bin: Path,
    old_bin: Path,
    redis_bin: Path,
    tmp_root: Path,
) -> dict[str, Any]:
    """Exercise cold upgrade across Redis RDB, single-file RDB+RESP AOF, Redis multipart AOF,
    and signed v0.3.0 multipart AOF + fallback rehearsal on preserved source copies."""
    deadline_ms = int(time.time() * 1000) + 3_600_000
    results: dict[str, Any] = {}

    # Layout A: Redis 7.2.4 standalone dump.rdb -> candidate strict & hardened (boot1, write, SAVE, boot2) + Redis fallback
    src_rdb = tmp_root / "src_redis_rdb"
    ledger_a: list[dict[str, Any]] = []
    p_rd = free_port()
    rd = start_server(redis_bin, p_rd, src_rdb, tmp_root / "rd_rdb.log", [], is_redis=True)
    try:
        seed_rich_dataset(p_rd, include_quoted_fn=True, deadline_ms=deadline_ms, ledger=ledger_a)
        with Client(p_rd) as c:
            c.ok("SAVE")
        read_semantic_state(p_rd, expect_quoted_fn=True)
    finally:
        stop_server(rd)
    pristine_rdb_digest = tree_digest(src_rdb)

    for mode in ("strict", "hardened"):
        copy_dir = tmp_root / f"cand_rdb_{mode}"
        shutil.copytree(src_rdb, copy_dir)
        p1 = free_port()
        s1 = start_server(fr_bin, p1, copy_dir, tmp_root / f"cand_rdb_{mode}_b1.log", ["--mode", mode])
        try:
            read_semantic_state(p1, expect_quoted_fn=True)
            apply_post_upgrade_write(p1, save_rdb=True)
        finally:
            stop_server(s1)
        p2 = free_port()
        s2 = start_server(fr_bin, p2, copy_dir, tmp_root / f"cand_rdb_{mode}_b2.log", ["--mode", mode])
        try:
            read_semantic_state(p2, expect_quoted_fn=True, expect_post_write=True)
        finally:
            stop_server(s2)

    # Rehearse fallback on a separate preserved original copy (no in-place downgrade!)
    fallback_copy = tmp_root / "fallback_redis_rdb"
    shutil.copytree(src_rdb, fallback_copy)
    p_fb = free_port()
    fb = start_server(redis_bin, p_fb, fallback_copy, tmp_root / "fb_rdb.log", [], is_redis=True)
    try:
        read_semantic_state(p_fb, expect_quoted_fn=True)
    finally:
        stop_server(fb)
    check(tree_digest(src_rdb) == pristine_rdb_digest, "pristine Redis RDB source mutated!")
    results["redis_rdb_upgrade_and_fallback"] = {"pristine_digest": pristine_rdb_digest, "modes": ["strict", "hardened"]}

    # Layout B: Single-file RDB preamble + RESP tail (legacy appendonly.aof without manifest)
    src_preamble = tmp_root / "src_single_file_preamble"
    src_preamble.mkdir(parents=True)
    rdb_bytes = (src_rdb / "dump.rdb").read_bytes()
    resp_tail = resp_cmd("SELECT", "0") + resp_cmd("SET", "tail:singlefile", "tail-ok")
    (src_preamble / "appendonly.aof").write_bytes(rdb_bytes + resp_tail)
    pristine_pre_digest = tree_digest(src_preamble)

    copy_pre = tmp_root / "cand_single_file_preamble"
    shutil.copytree(src_preamble, copy_pre)
    p_pre1 = free_port()
    sp1 = start_server(
        fr_bin,
        p_pre1,
        copy_pre,
        tmp_root / "cand_pre_b1.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_pre1, expect_quoted_fn=True)
        with Client(p_pre1) as c:
            check(c.cmd("GET", "tail:singlefile") == ("$", b"tail-ok"), "single-file RESP tail missing")
        apply_post_upgrade_write(p_pre1, save_rdb=False)
    finally:
        stop_server(sp1)
    p_pre2 = free_port()
    sp2 = start_server(
        fr_bin,
        p_pre2,
        copy_pre,
        tmp_root / "cand_pre_b2.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_pre2, expect_quoted_fn=True, expect_post_write=True)
        with Client(p_pre2) as c:
            check(c.cmd("GET", "tail:singlefile") == ("$", b"tail-ok"), "single-file tail lost on boot2")
    finally:
        stop_server(sp2)
    check(tree_digest(src_preamble) == pristine_pre_digest, "pristine single-file preamble mutated!")
    results["single_file_rdb_preamble_resp_tail"] = {"pristine_digest": pristine_pre_digest}

    # Layout C: Redis 7.2.4 multipart AOF with BGREWRITEAOF rotation + sealed/active incrementals
    src_mp = tmp_root / "src_redis_multipart"
    p_mp = free_port()
    rd_mp = start_server(
        redis_bin,
        p_mp,
        src_mp,
        tmp_root / "rd_mp.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
        is_redis=True,
    )
    try:
        seed_rich_dataset(p_mp, include_quoted_fn=True, deadline_ms=deadline_ms, ledger=[])
        with Client(p_mp) as c:
            check(c.cmd("BGREWRITEAOF") == ("+", "Background append only file rewriting started"),
                  "Redis did not start BGREWRITEAOF")
            for _ in range(100):
                info = c.cmd("INFO", "persistence")[1].splitlines()
                if b"aof_rewrite_in_progress:0" in info:
                    check(b"aof_last_bgrewrite_status:ok" in info, "Redis BGREWRITEAOF failed")
                    break
                time.sleep(0.05)
            else:
                raise TimeoutError("Redis did not finish BGREWRITEAOF")
            c.ok("SET", "mp:after_rewrite", "incr-active-ok")
    finally:
        stop_server(rd_mp)
    pristine_mp_digest = tree_digest(src_mp)

    copy_mp = tmp_root / "cand_redis_multipart"
    shutil.copytree(src_mp, copy_mp)
    p_cmp1 = free_port()
    cmp1 = start_server(
        fr_bin,
        p_cmp1,
        copy_mp,
        tmp_root / "cand_mp_b1.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_cmp1, expect_quoted_fn=True)
        with Client(p_cmp1) as c:
            check(c.cmd("GET", "mp:after_rewrite") == ("$", b"incr-active-ok"), "multipart incr lost")
        apply_post_upgrade_write(p_cmp1, save_rdb=False)
    finally:
        stop_server(cmp1)
    p_cmp2 = free_port()
    cmp2 = start_server(
        fr_bin,
        p_cmp2,
        copy_mp,
        tmp_root / "cand_mp_b2.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_cmp2, expect_quoted_fn=True, expect_post_write=True)
        with Client(p_cmp2) as c:
            check(c.cmd("GET", "mp:after_rewrite") == ("$", b"incr-active-ok"), "multipart incr lost on boot2")
    finally:
        stop_server(cmp2)
    check(tree_digest(src_mp) == pristine_mp_digest, "pristine Redis multipart source mutated!")
    results["redis_multipart_aof_rotation"] = {"pristine_digest": pristine_mp_digest}

    # Layout D: Signed v0.3.0 FrankenRedis multipart AOF (--appendonly yes --appendfilename legacy.aof)
    # -> upgrade to candidate + fallback rehearsal on preserved v0.3.0 original copy!
    src_old = tmp_root / "src_v030_multipart"
    p_old = free_port()
    s_old = start_server(
        old_bin,
        p_old,
        src_old,
        tmp_root / "v030_mp.log",
        ["--appendonly", "yes", "--appendfilename", "legacy.aof", "--appendfsync", "always"],
    )
    try:
        seed_rich_dataset(p_old, include_quoted_fn=False, deadline_ms=deadline_ms, ledger=[])
        with Client(p_old) as c:
            c.ok("SAVE")
    finally:
        stop_server(s_old)
    pristine_old_digest = tree_digest(src_old)
    # Confirm v0.3.0 explicit legacy.aof produced multipart manifest layout
    manifest_files = list(src_old.rglob("*.manifest"))
    check(bool(manifest_files), f"v0.3.0 legacy.aof expected multipart manifest, got {list(src_old.rglob('*'))}")

    copy_old = tmp_root / "cand_from_v030"
    shutil.copytree(src_old, copy_old)
    p_co1 = free_port()
    co1 = start_server(
        fr_bin,
        p_co1,
        copy_old,
        tmp_root / "cand_v030_b1.log",
        ["--appendonly", "yes", "--appendfilename", "legacy.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_co1, expect_quoted_fn=False)
        apply_post_upgrade_write(p_co1, save_rdb=False)
    finally:
        stop_server(co1)
    p_co2 = free_port()
    co2 = start_server(
        fr_bin,
        p_co2,
        copy_old,
        tmp_root / "cand_v030_b2.log",
        ["--appendonly", "yes", "--appendfilename", "legacy.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_co2, expect_quoted_fn=False, expect_post_write=True)
    finally:
        stop_server(co2)

    # Fallback rehearsal on preserved v0.3.0 original copy
    fb_old = tmp_root / "fallback_v030"
    shutil.copytree(src_old, fb_old)
    p_fbo = free_port()
    s_fbo = start_server(
        old_bin,
        p_fbo,
        fb_old,
        tmp_root / "fb_v030.log",
        ["--appendonly", "yes", "--appendfilename", "legacy.aof", "--appendfsync", "always"],
    )
    try:
        read_semantic_state(p_fbo, expect_quoted_fn=False)
    finally:
        stop_server(s_fbo)
    check(tree_digest(src_old) == pristine_old_digest, "pristine v0.3.0 source mutated!")
    results["v030_multipart_upgrade_and_fallback"] = {
        "pristine_digest": pristine_old_digest,
        "manifest_count": len(manifest_files),
    }

    return results


def run_interrupted_publication_and_ledger_checks(fr_bin: Path, tmp_root: Path) -> dict[str, Any]:
    """Exercise interrupted publication (partial MULTI, truncated tail, stale temp sibling)
    on independent copies, restart twice, and test ledger history classification negatives."""
    base_dir = tmp_root / "interrupt_base"
    p0 = free_port()
    s0 = start_server(
        fr_bin,
        p0,
        base_dir,
        tmp_root / "int_base.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--appendfsync", "always"],
    )
    try:
        with Client(p0) as c:
            c.ok("SET", "ack:k1", "v1")
            c.ok("SET", "ack:k2", "v2")
    finally:
        stop_server(s0)
    pristine_base_digest = tree_digest(base_dir)
    aof_incrs = sorted(base_dir.rglob("*.incr.aof"))
    check(bool(aof_incrs), f"missing incremental AOF in {base_dir}")
    rel_incr = aof_incrs[-1].relative_to(base_dir)

    # Case 1: Interrupted partial MULTI transaction appended to active incremental AOF (no EXEC)
    # Candidate must recover clean prefix (ack:k1, ack:k2) and NEVER apply uncommitted MULTI write!
    partial_multi_dir = tmp_root / "interrupt_partial_multi"
    shutil.copytree(base_dir, partial_multi_dir)
    with (partial_multi_dir / rel_incr).open("ab") as fh:
        fh.write(resp_cmd("MULTI") + resp_cmd("SET", "uncommitted:tx", "MUST_NOT_EXIST"))
    for boot in (1, 2):
        p = free_port()
        sv = start_server(
            fr_bin,
            p,
            partial_multi_dir,
            tmp_root / f"int_multi_b{boot}.log",
            ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--aof-load-truncated", "yes"],
        )
        try:
            with Client(p) as c:
                check(c.cmd("GET", "ack:k1") == ("$", b"v1"), f"boot{boot}: ack:k1 lost")
                check(c.cmd("GET", "ack:k2") == ("$", b"v2"), f"boot{boot}: ack:k2 lost")
                check(
                    c.cmd("GET", "uncommitted:tx") == ("$", None),
                    f"boot{boot}: uncommitted partial MULTI leaked!",
                )
        finally:
            stop_server(sv)

    # Case 2: Interrupted publication leaving orphan temp file before atomic rename
    orphan_tmp_dir = tmp_root / "interrupt_orphan_tmp"
    shutil.copytree(base_dir, orphan_tmp_dir)
    (orphan_tmp_dir / "temp-rewrite-aborted.aof").write_bytes(b"GARBAGE_UNRENAMED_TMP")
    for boot in (1, 2):
        p = free_port()
        sv = start_server(
            fr_bin,
            p,
            orphan_tmp_dir,
            tmp_root / f"int_orphan_b{boot}.log",
            ["--appendonly", "yes", "--appendfilename", "appendonly.aof"],
        )
        try:
            with Client(p) as c:
                check(c.cmd("GET", "ack:k1") == ("$", b"v1"), f"orphan boot{boot}: ack:k1 lost")
                check(c.cmd("GET", "ack:k2") == ("$", b"v2"), f"orphan boot{boot}: ack:k2 lost")
        finally:
            stop_server(sv)

    # Case 3: Unsealed active AOF tail truncated with --aof-load-truncated no -> MUST reject fail-closed!
    trunc_dir = tmp_root / "interrupt_unsealed_trunc_strict"
    shutil.copytree(base_dir, trunc_dir)
    with (trunc_dir / rel_incr).open("ab") as fh:
        fh.write(b"*3\r\n$3\r\nSET\r\n$9\r\ntrunckey1\r\n$20\r\npartial_body")
    before_trunc_hash = sha256_file(trunc_dir / rel_incr)
    rc_trunc, message = expect_startup_failure(
        fr_bin,
        trunc_dir,
        tmp_root / "int_trunc_reject.log",
        ["--appendonly", "yes", "--appendfilename", "appendonly.aof", "--aof-load-truncated", "no"],
    )
    check("failed to load AOF" in message and "Parse(Incomplete)" in message,
          "unsealed tail failed for a reason other than incomplete AOF")
    after_trunc_hash = sha256_file(trunc_dir / rel_incr)
    check(
        before_trunc_hash == after_trunc_hash,
        "unsealed truncated AOF tail was unexpectedly modified on rejection!",
    )

    # Case 4: Outside ledger history classifier self-checks (must reject duplicate, partial MULTI, missing guaranteed write)
    def classify_history(acknowledged: list[str], observed: list[str], fsync_policy: str) -> tuple[bool, str]:
        if len(observed) != len(set(observed)):
            return False, "duplicate_acknowledged_write"
        if any(k.startswith("uncommitted:") for k in observed):
            return False, "partial_multi_leaked"
        if fsync_policy == "always" and any(k not in observed for k in acknowledged):
            return False, "missing_guaranteed_always_fsync_write"
        return True, "legal_history"

    check(classify_history(["ack:k1", "ack:k2"], ["ack:k1", "ack:k2"], "always") == (True, "legal_history"), "valid history failed")
    check(classify_history(["ack:k1", "ack:k2"], ["ack:k1", "ack:k1"], "always") == (False, "duplicate_acknowledged_write"), "duplicate negative failed")
    check(classify_history(["ack:k1"], ["ack:k1", "uncommitted:tx"], "always") == (False, "partial_multi_leaked"), "partial MULTI negative failed")
    check(classify_history(["ack:k1", "ack:k2"], ["ack:k1"], "always") == (False, "missing_guaranteed_always_fsync_write"), "missing write negative failed")
    check(tree_digest(base_dir) == pristine_base_digest, "pristine interrupt base mutated!")

    return {
        "pristine_base_digest": pristine_base_digest,
        "partial_multi_safe_2boots": True,
        "orphan_tmp_safe_2boots": True,
        "unsealed_tail_rejected_rc": rc_trunc,
        "unsealed_tail_bytes_preserved": True,
        "ledger_negatives_verified": 3,
    }


def run_fec(fr_fec_bin: Path, args: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(fr_fec_bin), *args],
        env=isolated_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )


def run_raptorq_generation_and_negatives(
    fr_bin: Path,
    fr_fec_bin: Path,
    tmp_root: Path,
) -> dict[str, Any]:
    """Exercise authenticated generation-bound RaptorQ v1/v2 sidecars, byte-20 corruption recovery,
    backup & v2 proof verification, two clean boots without repeat publication, and five negative branches."""
    # Create an authentic candidate RDB snapshot with enough payload (>1 KiB) for multi-symbol/chunked v2 testing
    src_dir = tmp_root / "fec_src"
    p0 = free_port()
    s0 = start_server(fr_bin, p0, src_dir, tmp_root / "fec_src.log", [])
    try:
        with Client(p0) as c:
            for i in range(64):
                c.ok("SET", f"fec:k:{i:03d}", f"payload_{i:03d}_" + ("Z" * 80))
            c.ok("SAVE")
    finally:
        stop_server(s0)
    src_rdb = src_dir / "dump.rdb"
    orig_rdb_sha = sha256_file(src_rdb)

    # Branch 0: Standalone intact primary WITHOUT .generation.json loads normally
    standalone_dir = tmp_root / "fec_standalone_ok"
    shutil.copytree(src_dir, standalone_dir)
    p_st = free_port()
    s_st = start_server(fr_bin, p_st, standalone_dir, tmp_root / "fec_standalone.log", [])
    try:
        with Client(p_st) as c:
            check(c.cmd("GET", "fec:k:000")[0] == "$", "standalone intact RDB failed to load")
    finally:
        stop_server(s_st)

    # Branch 1A (Positive, RaptorQ v1 single-block envelope, hardened mode):
    # Authenticated generation-bound v1 sidecar + byte-20 flip -> live startup recovery
    gen_v1_dir = tmp_root / "fec_gen_v1"
    shutil.copytree(src_dir, gen_v1_dir)
    gen_v1_rdb = gen_v1_dir / "dump.rdb"
    res_sc_v1 = run_fec(
        fr_fec_bin,
        [
            "sidecar",
            "--type",
            "state",
            "--repair-symbols",
            "8",
            "--symbol-size",
            "256",
            "--generation-bound",
            str(gen_v1_rdb),
        ],
    )
    check(res_sc_v1.returncode == 0, f"fr-fec v1 generation-bound sidecar failed: {res_sc_v1.stderr}")
    env_v1 = pair.read_object(gen_v1_dir / "dump.rdb.envelope.json")
    check(
        env_v1.get("schema_version") == "frankenredis_fec_envelope/v1",
        f"expected v1 envelope schema, got {env_v1.get('schema_version')!r}",
    )
    v1_damaged = bytearray(gen_v1_rdb.read_bytes())
    v1_damaged[20] ^= 0xFF
    gen_v1_rdb.write_bytes(bytes(v1_damaged))
    v1_damaged_sha = sha256_file(gen_v1_rdb)
    p_v1_b1 = free_port()
    s_v1_b1 = start_server(fr_bin, p_v1_b1, gen_v1_dir, tmp_root / "fec_v1_b1.log", ["--mode", "hardened"])
    try:
        with Client(p_v1_b1) as c:
            check(c.cmd("GET", "fec:k:000") == ("$", ("payload_000_" + "Z" * 80).encode()), "v1 recovered b1 mismatch")
    finally:
        stop_server(s_v1_b1)
    check(sha256_file(gen_v1_rdb) == orig_rdb_sha, "v1 restored RDB sha mismatch")
    v1_proofs_b1 = sorted(gen_v1_dir.glob("dump.rdb.recovery-proof.*.json"))
    v1_backups_b1 = sorted(gen_v1_dir.glob("dump.rdb.corrupt.*"))
    check(len(v1_proofs_b1) == 1 and len(v1_backups_b1) == 1, "v1 boot1 must emit 1 proof + 1 backup")
    check(sha256_file(v1_backups_b1[0]) == v1_damaged_sha, "v1 corrupt backup hash mismatch")
    p_v1_b2 = free_port()
    s_v1_b2 = start_server(fr_bin, p_v1_b2, gen_v1_dir, tmp_root / "fec_v1_b2.log", ["--mode", "hardened"])
    try:
        with Client(p_v1_b2) as c:
            check(c.cmd("GET", "fec:k:063") == ("$", ("payload_063_" + "Z" * 80).encode()), "v1 boot2 mismatch")
    finally:
        stop_server(s_v1_b2)
    check(sorted(gen_v1_dir.glob("dump.rdb.recovery-proof.*.json")) == v1_proofs_b1, "v1 repeat publication on boot2!")

    # Branch 1B (Positive, RaptorQ v2 chunked envelope, strict mode, multi-block corruption):
    # Authenticated generation-bound v2 sidecar + byte-20 (chunk 0) AND chunk-1 flip -> startup recovery
    gen_dir = tmp_root / "fec_gen_v2"
    shutil.copytree(src_dir, gen_dir)
    gen_rdb = gen_dir / "dump.rdb"
    res_sc = run_fec(
        fr_fec_bin,
        [
            "sidecar",
            "--type",
            "state",
            "--repair-symbols",
            "8",
            "--symbol-size",
            "256",
            "--chunk-size",
            "1024",
            "--generation-bound",
            str(gen_rdb),
        ],
    )
    check(res_sc.returncode == 0, f"fr-fec generation-bound sidecar failed: {res_sc.stderr}")
    env_v2 = pair.read_object(gen_dir / "dump.rdb.envelope.json")
    check(
        env_v2.get("schema_version") == "frankenredis_fec_envelope/v2",
        f"expected v2 envelope schema, got {env_v2.get('schema_version')!r}",
    )
    check((gen_dir / ".frankenredis-fec.key").is_file(), "ephemeral generation auth key missing")
    check((gen_dir / "dump.rdb.generation.json").is_file(), "generation record missing")
    res_vg = run_fec(fr_fec_bin, ["verify-gate", "--generation-bound", str(gen_rdb)])
    check(res_vg.returncode == 0, f"fr-fec verify-gate --generation-bound failed: {res_vg.stderr}")
    pristine_gen_dir_snapshot = tmp_root / "fec_gen_v2_pristine"
    shutil.copytree(gen_dir, pristine_gen_dir_snapshot)

    # Flip byte 20 (chunk 0) AND byte 1100 (chunk 1) when payload > 1100 bytes for true multi-block damage
    damaged_bytes = bytearray(gen_rdb.read_bytes())
    damaged_bytes[20] ^= 0xFF
    multiblock_flipped = len(damaged_bytes) > 1100
    check(multiblock_flipped, f"RDB too small ({len(damaged_bytes)} bytes) for multi-block v2 corruption test")
    damaged_bytes[1100] ^= 0xA5
    gen_rdb.write_bytes(bytes(damaged_bytes))
    damaged_sha = sha256_file(gen_rdb)
    check(damaged_sha != orig_rdb_sha, "multi-block byte flip did not change hash")

    # Boot 1: candidate detects corruption, recovers in-place from authenticated sidecar, emits v2 proof + 1 backup
    p_rec1 = free_port()
    s_rec1 = start_server(fr_bin, p_rec1, gen_dir, tmp_root / "fec_rec_b1.log", ["--mode", "strict"])
    try:
        with Client(p_rec1) as c:
            check(c.cmd("GET", "fec:k:000") == ("$", ("payload_000_" + "Z" * 80).encode()), "recovered data mismatch b1")
            check(c.cmd("GET", "fec:k:063") == ("$", ("payload_063_" + "Z" * 80).encode()), "recovered tail key mismatch b1")
    finally:
        stop_server(s_rec1)

    restored_sha = sha256_file(gen_rdb)
    check(restored_sha == orig_rdb_sha, f"restored RDB sha mismatch: {restored_sha} != {orig_rdb_sha}")
    proofs_after_b1 = sorted(gen_dir.glob("dump.rdb.recovery-proof.*.json"))
    backups_after_b1 = sorted(gen_dir.glob("dump.rdb.corrupt.*"))
    check(len(proofs_after_b1) == 1, f"expected 1 recovery proof after boot1, found {len(proofs_after_b1)}")
    check(len(backups_after_b1) == 1, f"expected 1 corrupt backup after boot1, found {len(backups_after_b1)}")
    check(sha256_file(backups_after_b1[0]) == damaged_sha, "corrupt backup does not match byte-20-flipped bytes!")
    proof_obj = pair.read_object(proofs_after_b1[0])
    check(
        proof_obj.get("schema_version") == "frankenredis_fec_in_place_recovery/v2",
        f"unexpected recovery proof schema: {proof_obj.get('schema_version')!r}",
    )
    check(
        proof_obj.get("publication_state") == "committed",
        f"recovery proof not committed: {proof_obj.get('publication_state')!r}",
    )
    check(
        proof_obj.get("primary_generation_verified") is True,
        f"proof primary_generation_verified not true: {proof_obj.get('primary_generation_verified')!r}",
    )
    check(
        proof_obj.get("preserved_corrupt_primary_sha256") == f"sha256:{damaged_sha}",
        f"proof preserved_corrupt_primary_sha256 mismatch: {proof_obj.get('preserved_corrupt_primary_sha256')!r}",
    )
    check(
        proof_obj.get("recovered_primary_sha256") == f"sha256:{orig_rdb_sha}",
        f"proof recovered_primary_sha256 mismatch: {proof_obj.get('recovered_primary_sha256')!r}",
    )

    # Boot 2: intact restored RDB must load cleanly with ZERO repeat publication (still 1 proof, 1 backup)
    p_rec2 = free_port()
    s_rec2 = start_server(fr_bin, p_rec2, gen_dir, tmp_root / "fec_rec_b2.log", [])
    try:
        with Client(p_rec2) as c:
            check(c.cmd("GET", "fec:k:000") == ("$", ("payload_000_" + "Z" * 80).encode()), "boot2 data mismatch")
    finally:
        stop_server(s_rec2)
    proofs_after_b2 = sorted(gen_dir.glob("dump.rdb.recovery-proof.*.json"))
    backups_after_b2 = sorted(gen_dir.glob("dump.rdb.corrupt.*"))
    check(proofs_after_b2 == proofs_after_b1, "repeat proof publication occurred on clean boot2!")
    check(backups_after_b2 == backups_after_b1, "repeat backup created on clean boot2!")

    # Negative 1: Old unbound sidecar (without --generation-bound) rejected by verify-gate --generation-bound
    unbound_dir = tmp_root / "fec_neg_unbound"
    shutil.copytree(src_dir, unbound_dir)
    res_ub = run_fec(fr_fec_bin, ["sidecar", "--type", "state", "--repair-symbols", "4", "--symbol-size", "256", str(unbound_dir / "dump.rdb")])
    check(res_ub.returncode == 0, f"unbound sidecar creation failed: {res_ub.stderr}")
    # Give the verifier a real key so this cannot pass on the same error
    # as the omitted-key case. Only the generation record is absent.
    shutil.copy2(pristine_gen_dir_snapshot / ".frankenredis-fec.key", unbound_dir)
    res_ub_gate = run_fec(fr_fec_bin, ["verify-gate", "--generation-bound", str(unbound_dir / "dump.rdb")])
    check(res_ub_gate.returncode > 0 and "read generation record" in res_ub_gate.stderr,
          "unbound sidecar was not rejected for its missing generation record")

    # Negative 2: Omitted auth key rejects EVEN intact primary (no implicit generation stripping!)
    nokey_dir = tmp_root / "fec_neg_omitted_key"
    shutil.copytree(pristine_gen_dir_snapshot, nokey_dir, ignore=shutil.ignore_patterns(".frankenredis-fec.key"))
    nokey_before = tree_digest(nokey_dir)
    rc_nokey, message = expect_startup_failure(fr_bin, nokey_dir, tmp_root / "fec_neg_nokey.log", [])
    check("stat generation auth key" in message, "expected missing key rejection")
    check(tree_digest(nokey_dir) == nokey_before and not (nokey_dir / ".frankenredis-fec.key").exists(),
          "omitted-key rejection modified files!")

    # Negative 3: Damaged primary without symbols fails closed preserving forensic bytes
    nosym_dir = tmp_root / "fec_neg_no_symbols"
    shutil.copytree(pristine_gen_dir_snapshot, nosym_dir, ignore=shutil.ignore_patterns("dump.rdb.symbols"))
    (nosym_dir / "dump.rdb").write_bytes(bytes(damaged_bytes))
    nosym_before = sha256_file(nosym_dir / "dump.rdb")
    rc_nosym, message = expect_startup_failure(fr_bin, nosym_dir, tmp_root / "fec_neg_nosym.log", [])
    check("open symbols" in message, "expected missing symbols rejection")
    check(sha256_file(nosym_dir / "dump.rdb") == nosym_before, "missing-symbols failure altered damaged primary!")

    # Negative 4: Wrong generation (donor sidecar transplanted onto different primary) fails closed
    donor_dir = tmp_root / "fec_donor"
    p_dn = free_port()
    s_dn = start_server(fr_bin, p_dn, donor_dir, tmp_root / "fec_donor.log", [])
    try:
        with Client(p_dn) as c:
            c.ok("SET", "donor:only", "DIFFERENT_GENERATION_" + ("Q" * 100))
            c.ok("SAVE")
    finally:
        stop_server(s_dn)
    check(
        run_fec(fr_fec_bin, ["sidecar", "--type", "state", "--repair-symbols", "8", "--symbol-size", "256", "--generation-bound", str(donor_dir / "dump.rdb")]).returncode == 0,
        "donor sidecar failed",
    )
    wrong_gen_dir = tmp_root / "fec_neg_wrong_gen"
    shutil.copytree(pristine_gen_dir_snapshot, wrong_gen_dir)
    shutil.copy2(donor_dir / "dump.rdb.envelope.json", wrong_gen_dir / "dump.rdb.envelope.json")
    shutil.copy2(donor_dir / "dump.rdb.symbols", wrong_gen_dir / "dump.rdb.symbols")
    (wrong_gen_dir / "dump.rdb").write_bytes(bytes(damaged_bytes))
    wg_before = sha256_file(wrong_gen_dir / "dump.rdb")
    rc_wg, message = expect_startup_failure(fr_bin, wrong_gen_dir, tmp_root / "fec_neg_wrong_gen.log", [])
    check("does not match committed generation" in message, "expected mismatched generation rejection")
    check(sha256_file(wrong_gen_dir / "dump.rdb") == wg_before, "wrong-generation failure altered target!")

    # Negative 5: Multi-block / loss beyond repair (truncate symbol stream to tiny stub) fails closed
    beyond_dir = tmp_root / "fec_neg_beyond_repair"
    shutil.copytree(pristine_gen_dir_snapshot, beyond_dir)
    (beyond_dir / "dump.rdb").write_bytes(bytes(damaged_bytes))
    sym_path = beyond_dir / "dump.rdb.symbols"
    sym_bytes = sym_path.read_bytes()
    sym_path.write_bytes(sym_bytes[: min(32, len(sym_bytes))])
    by_before = sha256_file(beyond_dir / "dump.rdb")
    rc_beyond, message = expect_startup_failure(fr_bin, beyond_dir, tmp_root / "fec_neg_beyond.log", [])
    check("symbol stream range" in message and "out of bounds" in message,
          "expected rejection of truncated repair symbols")
    check(sha256_file(beyond_dir / "dump.rdb") == by_before, "loss-beyond-repair failure altered damaged primary!")

    # These are binary keys. Lossy UTF-8 conversion hides byte sequences.
    keys = {path.read_bytes() for path in tmp_root.rglob(".frankenredis-fec.key")}
    check(bool(keys) and all(len(key) == 32 for key in keys), "missing or invalid generated key")
    representations = {value for key in keys for value in (
        key, key.hex().encode(), key.hex().upper().encode(), base64.b64encode(key))}
    for path in [*tmp_root.rglob("*.log"), *tmp_root.rglob("*.recovery-proof.*.json")]:
        data = path.read_bytes()
        check(not any(value in data for value in representations), f"auth key leaked in {path.name}")

    return {
        "orig_rdb_sha256": orig_rdb_sha,
        "v1_byte20_damaged_sha256": v1_damaged_sha,
        "v1_byte20_recovered": True,
        "v2_multiblock_damaged_sha256": damaged_sha,
        "v2_multiblock_flipped": multiblock_flipped,
        "restored_matches_orig": True,
        "backup_matches_damaged": True,
        "v2_proof_committed": True,
        "no_repeat_publication_boot2": True,
        "standalone_without_gen_ok": True,
        "negatives": {
            "unbound_sidecar": {"rc": res_ub_gate.returncode, "reason": "missing generation record"},
            "omitted_key": {"rc": rc_nokey, "reason": "missing generation auth key"},
            "missing_symbols": {"rc": rc_nosym, "reason": "missing symbols file"},
            "wrong_generation": {"rc": rc_wg, "reason": "generation digest mismatch"},
            "beyond_repair": {"rc": rc_beyond, "reason": "symbol stream range out of bounds"},
        },
        "key_material_leaks": 0,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description="Cold upgrade, interrupted publication & RaptorQ recovery gate (.42)")
    ap.add_argument("--bin", type=Path, default=REPO_ROOT / "target" / "release-perf" / "frankenredis")
    ap.add_argument("--old-bin", type=Path, default=os.environ.get("FR_PREVIOUS_RELEASE_BIN"),
                    help="published v0.3.0 executable (defaults to FR_PREVIOUS_RELEASE_BIN)")
    ap.add_argument("--fr-sha256")
    ap.add_argument("--redis-sha256")
    ap.add_argument("--redis-bin", type=Path, default=REPO_ROOT / "legacy_redis_code" / "redis" / "src" / "redis-server")
    ap.add_argument("--fr-fec", type=Path, default=REPO_ROOT / "target" / "release-perf" / "fr-fec")
    ap.add_argument("--seed", type=int, default=DEFAULT_SEED)
    ap.add_argument("--report", type=Path, default=None)
    ap.add_argument("--jsonl", type=Path, default=None)
    args = ap.parse_args()

    if not args.old_bin:
        ap.error("supply --old-bin or FR_PREVIOUS_RELEASE_BIN for the v0.3.0 upgrade")
    sources = {"old_v030": args.old_bin, "candidate": args.bin,
               "redis_724": args.redis_bin, "fr_fec": args.fr_fec}
    identities = {}
    for label, path in sources.items():
        if not path.is_file() or not os.access(path, os.X_OK):
            ap.error(f"missing or non-executable {label} binary: {path}")
        digest = sha256_file(path)
        if label == "old_v030" and digest not in V030_BINARIES:
            ap.error("previous writer does not match a published v0.3.0 executable")
        if digest in identities.values():
            ap.error("duplicate executable SHA-256 across upgrade roles")
        identities[f"{label}_sha256"] = digest

    rev = git_revision()
    for name, expected in (("candidate", args.fr_sha256), ("redis_724", args.redis_sha256)):
        if expected is not None and identities[f"{name}_sha256"] != expected:
            ap.error(f"{name} SHA-256 mismatch")
    replay = shlex.join([
        "python3", "-O", "-B", "scripts/cold_upgrade_durability_gate.py",
        "--bin", str(args.bin), "--old-bin", str(args.old_bin),
        "--redis-bin", str(args.redis_bin), "--fr-fec", str(args.fr_fec),
        "--fr-sha256", identities["candidate_sha256"], "--redis-sha256", identities["redis_724_sha256"],
        "--seed", str(args.seed),
    ])

    started = time.perf_counter()
    records: list[dict[str, Any]] = []

    def emit(stage: str, detail: dict[str, Any], dur_ms: float) -> None:
        records.append(
            {
                "schema_version": SCHEMA_VERSION,
                "timestamp_unix_ms": int(time.time() * 1000),
                "scenario": stage,
                "seed": args.seed,
                "revision": rev,
                "identities": identities,
                "outcome": "pass",
                "duration_ms": round(dur_ms, 2),
                "detail": detail,
                "replay_cmd": replay,
            }
        )

    with tempfile.TemporaryDirectory(prefix="fr_cold_upgrade_gate_") as td:
        tmp_root = Path(td).resolve()
        # A concurrent build can replace any of the four executable paths
        # between boots. Never mix writers, readers or recovery tools.
        staged = {}
        for label, path in sources.items():
            dest = tmp_root / label
            shutil.copyfile(path, dest)
            if sha256_file(dest) != identities[f"{label}_sha256"]:
                ap.error(f"{label} changed during staging")
            dest.chmod(0o500)
            staged[label] = dest
        try:
            pair.check_binary_role("candidate", staged["candidate"], tmp_root, isolated_env())
            pair.check_binary_role("oracle", staged["redis_724"], tmp_root, isolated_env())
        except (ValueError, OSError, subprocess.SubprocessError) as exc:
            ap.error(str(exc))
        candidate = staged["candidate"]

        t0 = time.perf_counter()
        upgrade_res = run_cold_upgrade_layouts(candidate, staged["old_v030"], staged["redis_724"], tmp_root)
        emit("cold_upgrade_and_fallback_layouts", upgrade_res, (time.perf_counter() - t0) * 1000.0)

        t1 = time.perf_counter()
        interrupt_res = run_interrupted_publication_and_ledger_checks(candidate, tmp_root)
        emit("interrupted_publication_and_ledger", interrupt_res, (time.perf_counter() - t1) * 1000.0)

        t2 = time.perf_counter()
        fec_res = run_raptorq_generation_and_negatives(candidate, staged["fr_fec"], tmp_root)
        emit("raptorq_generation_bound_recovery_and_negatives", fec_res, (time.perf_counter() - t2) * 1000.0)

    total_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": SCHEMA_VERSION,
        "verdict": "PASS",
        "revision": rev,
        "seed": args.seed,
        "tools": {"python3": sys.version.split()[0]},
        "identities": identities,
        "previous_target": V030_BINARIES[identities["old_v030_sha256"]],
        "duration_ms": total_ms,
        "cold_upgrade": upgrade_res,
        "interrupted_publication": interrupt_res,
        "raptorq_durability": fec_res,
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl.write_text(
            "\n".join(json.dumps(r, sort_keys=True) for r in records) + "\n",
            encoding="utf-8",
        )

    print(
        f"PASS cold_upgrade_durability_gate: layouts=4 interrupted=3 ledger_neg=3 "
        f"fec_byte20_v2_recovered=True fec_negatives=5/5 key_leaks=0 duration_ms={total_ms}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
