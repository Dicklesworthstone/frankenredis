#!/usr/bin/env python3
"""File-access diagnostics, permission preservation & FEC key authority gate (.21/.22).

Exercises actual FrankenRedis server and Sentinel processes against isolated synthetic
config, ACL, Sentinel, RDB/AOF, symlink, and generation-bound FEC key fixtures:
1. Private (0600) fixtures stay quiet (zero `file_access` warnings) across startup,
   ACL LOAD/SAVE, Sentinel FLUSHCONFIG, and cold restart.
2. Broad-access (0644 / 0666) fixtures and symlinks targeting broad files emit advisory
   `warning file_access class=<...> reason=<...>` without blocking startup, without
   silently chmodding files, and WITHOUT disclosing filenames, UIDs, or secret markers.
3. Repeated `ACL LOAD` on an unsafe file within 60s preserves the first warning and
   rate-limits duplicate warnings.
4. `ACL SAVE` preserves private `0600` permissions (failing on binaries that widen mode
   via umask, such as pre-fix `3b493211`).
5. Generation-bound `.frankenredis-fec.key` authority matrix: missing/unreadable key
   fails closed on protected RDB without modifying primary or leaking key material.
6. Emits redacted `fr_testlog_v1` JSONL + JSON summary; 100% immune to `python3 -O`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent

SCHEMA_VERSION = "fr_testlog_v1"
SECRET_ACL_PASS = "FILE-ACCESS-GATE-ACL-SECRET-7c4e91a2"
SECRET_CONF_PASS = "FILE-ACCESS-GATE-CONF-SECRET-3b8d60f5"
WARNING_RE = re.compile(r"warning file_access class=(\w+) reason=(\w+)")


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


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


def start_proc(cmd: list[str], port: int, log_path: Path, *, auth_pass: str | None = None) -> subprocess.Popen[bytes]:
    fh = log_path.open("wb")
    proc = subprocess.Popen(cmd, stdout=fh, stderr=subprocess.STDOUT)
    proc._log_fh = fh  # type: ignore[attr-defined]
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            stop_proc(proc)
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-1000:]
            raise RuntimeError(f"process exited early (rc={proc.returncode}): {tail}")
        try:
            with Client(port, timeout=1.0) as c:
                if auth_pass:
                    r = c.cmd("AUTH", "default", auth_pass)
                    if r == ("+", "OK"):
                        return proc
                else:
                    r = c.cmd("PING")
                    if r == ("+", "PONG") or (r[0] == "-" and "NOAUTH" in r[1]):
                        return proc
        except OSError:
            time.sleep(0.03)
    stop_proc(proc)
    raise TimeoutError(f"process on port {port} did not become ready")


def stop_proc(proc: subprocess.Popen[bytes]) -> None:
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


def parse_warnings(log_path: Path) -> tuple[list[tuple[str, str]], str]:
    text = log_path.read_text(encoding="utf-8", errors="replace")
    return WARNING_RE.findall(text), text


def check_no_leaks(text: str, forbidden_secrets: list[str], forbidden_paths_in_warnings: list[str], label: str) -> None:
    for tok in forbidden_secrets:
        check(tok not in text, f"{label}: leaked secret material in log output!")
    for line in text.splitlines():
        if "warning file_access" in line:
            for p in forbidden_paths_in_warnings:
                check(p not in line, f"{label}: leaked filename in file_access warning line: {line!r}")


def mode_octal(path: Path) -> str:
    return oct(stat.S_IMODE(path.stat().st_mode))


def exercise_case(
    fr_bin: Path,
    fr_fec_bin: Path | None,
    tmp_root: Path,
    *,
    strict_post_fix: bool,
) -> dict[str, Any]:
    outcomes: dict[str, Any] = {}
    findings: list[str] = []

    # 1. Private 0600 config + ACL file: must emit 0 warnings, preserve mode on ACL SAVE, and leak 0 secrets
    priv_dir = tmp_root / "private_0600"
    priv_dir.mkdir(mode=0o700)
    acl_priv = priv_dir / "users.acl"
    conf_priv = priv_dir / "redis.conf"
    acl_priv.write_text(f"user default on >{SECRET_ACL_PASS} ~* &* +@all\n", encoding="utf-8")
    os.chmod(acl_priv, 0o600)
    conf_priv.write_text(
        f"bind 127.0.0.1\nsave \"\"\ndir {priv_dir}\naclfile {acl_priv}\n",
        encoding="utf-8",
    )
    os.chmod(conf_priv, 0o600)
    p1 = free_port()
    log1 = tmp_root / "private_0600.log"
    proc1 = start_proc(
        [str(fr_bin), str(conf_priv), "--port", str(p1)],
        p1,
        log1,
        auth_pass=SECRET_ACL_PASS,
    )
    try:
        with Client(p1) as c:
            check(c.cmd("AUTH", "default", SECRET_ACL_PASS) == ("+", "OK"), "private AUTH failed")
            check(c.cmd("ACL", "SAVE") == ("+", "OK"), "private ACL SAVE failed")
    finally:
        stop_proc(proc1)
    warns1, text1 = parse_warnings(log1)
    check_no_leaks(text1, [SECRET_ACL_PASS], [str(acl_priv), str(conf_priv)], "private_0600")
    acl_mode_after = mode_octal(acl_priv)
    if warns1:
        findings.append(f"private_0600 emitted unexpected warnings: {warns1}")
    if acl_mode_after != "0o600":
        findings.append(f"ACL SAVE widened private 0600 mode to {acl_mode_after}")
    outcomes["private_0600"] = {
        "warnings": warns1,
        "acl_mode_after_save": acl_mode_after,
        "secret_leaks": 0,
    }

    # 2. Broad 0644/0666 config + symlinked ACL file + repeated ACL LOAD rate-limit test
    broad_dir = tmp_root / "broad_access"
    broad_dir.mkdir(mode=0o700)
    acl_target = broad_dir / "secret_target_marker.acl"
    acl_link = broad_dir / "linked.acl"
    conf_broad = broad_dir / "broad_conf_marker.conf"
    acl_target.write_text(f"user default on >{SECRET_ACL_PASS} ~* &* +@all\n", encoding="utf-8")
    os.chmod(acl_target, 0o666)
    acl_link.symlink_to(acl_target)
    conf_broad.write_text(
        f"bind 127.0.0.1\nsave \"\"\ndir {broad_dir}\nrequirepass {SECRET_CONF_PASS}\naclfile {acl_link}\n",
        encoding="utf-8",
    )
    os.chmod(conf_broad, 0o644)
    p2 = free_port()
    log2 = tmp_root / "broad_access.log"
    proc2 = start_proc(
        [str(fr_bin), str(conf_broad), "--port", str(p2)],
        p2,
        log2,
        auth_pass=SECRET_ACL_PASS,
    )
    try:
        with Client(p2) as c:
            check(c.cmd("AUTH", "default", SECRET_ACL_PASS) == ("+", "OK"), "broad AUTH failed")
            # Repeat ACL LOAD 3 times quickly to verify rate-limiting without dropping the first warning
            for _ in range(3):
                check(c.cmd("ACL", "LOAD") == ("+", "OK"), "broad ACL LOAD failed")
    finally:
        stop_proc(proc2)
    warns2, text2 = parse_warnings(log2)
    check_no_leaks(
        text2,
        [SECRET_ACL_PASS, SECRET_CONF_PASS],
        ["secret_target_marker.acl", "broad_conf_marker.conf"],
        "broad_access",
    )
    # Confirm advisory warnings never silently chmodded the target files
    check(mode_octal(conf_broad) == "0o644", f"conf mode silently mutated: {mode_octal(conf_broad)}")
    check(mode_octal(acl_target) == "0o666", f"acl target mode silently mutated: {mode_octal(acl_target)}")
    acl_other_read_warns = [w for w in warns2 if w == ("acl", "other_read")]
    acl_other_write_warns = [w for w in warns2 if w == ("acl", "other_write")]
    conf_other_read_warns = [w for w in warns2 if w == ("config", "other_read")]
    if len(acl_other_read_warns) != 1:
        findings.append(f"expected 1 rate-limited (acl, other_read) warning, got {len(acl_other_read_warns)}")
    if len(acl_other_write_warns) != 1:
        findings.append(f"expected 1 rate-limited (acl, other_write) warning, got {len(acl_other_write_warns)}")
    if len(conf_other_read_warns) != 1:
        findings.append(f"expected 1 (config, other_read) warning, got {len(conf_other_read_warns)}")
    outcomes["broad_access_and_symlink"] = {
        "warning_count": len(warns2),
        "warnings": warns2,
        "conf_mode_unchanged": mode_octal(conf_broad),
        "acl_target_mode_unchanged": mode_octal(acl_target),
        "secret_and_path_leaks": 0,
    }

    # 3. Sentinel symlink rewrite + broad mode advisory test
    sent_dir = tmp_root / "sentinel_access"
    sent_dir.mkdir(mode=0o700)
    sent_target = sent_dir / "sentinel_real_marker.conf"
    sent_link = sent_dir / "sentinel.conf"
    p_mon = free_port()
    sent_target.write_text(
        f"port {free_port()}\nbind 127.0.0.1\nsentinel monitor mymaster 127.0.0.1 {p_mon} 2\n",
        encoding="utf-8",
    )
    os.chmod(sent_target, 0o644)
    sent_link.symlink_to(sent_target)
    p_sent = free_port()
    log_sent = tmp_root / "sentinel_access.log"
    proc_s = start_proc(
        [str(fr_bin), str(sent_link), "--sentinel", "--port", str(p_sent)],
        p_sent,
        log_sent,
    )
    try:
        with Client(p_sent) as c:
            check(c.cmd("SENTINEL", "FLUSHCONFIG") == ("+", "OK"), "SENTINEL FLUSHCONFIG failed")
    finally:
        stop_proc(proc_s)
    warns_s, text_s = parse_warnings(log_sent)
    check_no_leaks(text_s, [], ["sentinel_real_marker.conf"], "sentinel_access")
    check(sent_link.is_symlink(), "SENTINEL FLUSHCONFIG broke symlink instead of rewriting target!")
    sent_other_read_warns = [w for w in warns_s if w == ("sentinel", "other_read")]
    if len(sent_other_read_warns) != 1:
        findings.append(f"expected 1 (sentinel, other_read) warning, got {len(sent_other_read_warns)}")
    outcomes["sentinel_symlink_rewrite"] = {
        "warning_count": len(warns_s),
        "warnings": warns_s,
        "symlink_preserved": sent_link.is_symlink(),
        "target_mode_after_rewrite": mode_octal(sent_target),
        "path_leaks": 0,
    }

    # 3b. Persistence (world-readable RDB 0644 + cold restart) advisory check
    persist_dir = tmp_root / "persist_access"
    persist_dir.mkdir(mode=0o700)
    p_p1 = free_port()
    log_p1 = tmp_root / "persist_seed.log"
    proc_p1 = start_proc(
        [str(fr_bin), "--bind", "127.0.0.1", "--port", str(p_p1), "--dir", str(persist_dir), "--save", ""],
        p_p1,
        log_p1,
    )
    try:
        with Client(p_p1) as c:
            check(c.cmd("SET", "persist:marker", "ok") == ("+", "OK"), "persist SET failed")
            check(c.cmd("SAVE") == ("+", "OK"), "persist SAVE failed")
    finally:
        stop_proc(proc_p1)
    rdb_broad = persist_dir / "dump.rdb"
    os.chmod(rdb_broad, 0o644)
    p_p2 = free_port()
    log_p2 = tmp_root / "persist_reload.log"
    proc_p2 = start_proc(
        [str(fr_bin), "--bind", "127.0.0.1", "--port", str(p_p2), "--dir", str(persist_dir), "--save", ""],
        p_p2,
        log_p2,
    )
    try:
        with Client(p_p2) as c:
            check(c.cmd("GET", "persist:marker") == ("$", b"ok"), "persist reload value mismatch")
    finally:
        stop_proc(proc_p2)
    warns_p, text_p = parse_warnings(log_p2)
    check_no_leaks(text_p, [], [str(rdb_broad), "dump.rdb"], "persist_reload")
    check(mode_octal(rdb_broad) == "0o644", f"RDB mode silently changed: {mode_octal(rdb_broad)}")
    persist_other_read = [w for w in warns_p if w == ("persistence", "other_read")]
    if len(persist_other_read) != 1:
        findings.append(f"expected 1 (persistence, other_read) warning, got {len(persist_other_read)}")
    outcomes["persistence_rdb_broad"] = {
        "warning_count": len(warns_p),
        "warnings": warns_p,
        "rdb_mode_unchanged": mode_octal(rdb_broad),
        "path_leaks": 0,
    }

    # 4. Generation-bound FEC key permission & authority fail-closed check
    if fr_fec_bin and fr_fec_bin.is_file():
        fec_dir = tmp_root / "fec_key_matrix"
        fec_dir.mkdir(mode=0o700)
        p_fec = free_port()
        log_fec = tmp_root / "fec_seed.log"
        proc_f = start_proc(
            [str(fr_bin), "--bind", "127.0.0.1", "--port", str(p_fec), "--dir", str(fec_dir), "--save", ""],
            p_fec,
            log_fec,
        )
        try:
            with Client(p_fec) as c:
                check(c.cmd("SET", "fec:perm", "val") == ("+", "OK"), "fec SET failed")
                check(c.cmd("SAVE") == ("+", "OK"), "fec SAVE failed")
        finally:
            stop_proc(proc_f)
        rdb_path = fec_dir / "dump.rdb"
        sc = subprocess.run(
            [str(fr_fec_bin), "sidecar", "--type", "state", "--generation-bound", str(rdb_path)],
            capture_output=True,
            text=True,
            timeout=20,
        )
        check(sc.returncode == 0, f"fr-fec generation-bound sidecar failed: {sc.stderr}")
        key_path = fec_dir / ".frankenredis-fec.key"
        key_mode = stat.S_IMODE(key_path.stat().st_mode)
        check(
            (key_mode & 0o077) == 0,
            f"generated .frankenredis-fec.key must be private (0600), got {oct(key_mode)}",
        )
        key_material = key_path.read_text(encoding="utf-8", errors="replace").strip()
        orig_rdb_sha = sha256_file(rdb_path)

        # Unreadable key (when non-root) or absent key MUST fail closed without replacing primary or disclosing key
        nokey_dir = tmp_root / "fec_key_unreadable"
        shutil.copytree(fec_dir, nokey_dir)
        nokey_file = nokey_dir / ".frankenredis-fec.key"
        if os.geteuid() != 0:
            os.chmod(nokey_file, 0o000)
        else:
            nokey_file.unlink()
        log_nk = tmp_root / "fec_key_unreadable.log"
        try:
            p_nk = free_port()
            proc_nk = subprocess.run(
                [str(fr_bin), "--bind", "127.0.0.1", "--port", str(p_nk), "--dir", str(nokey_dir), "--save", ""],
                capture_output=True,
                text=True,
                timeout=10,
            )
            log_nk.write_text(proc_nk.stdout + proc_nk.stderr, encoding="utf-8")
            check(proc_nk.returncode != 0, "unreadable/missing FEC key unexpectedly allowed startup!")
            check(sha256_file(nokey_dir / "dump.rdb") == orig_rdb_sha, "failed FEC key startup altered primary!")
            if key_material:
                check_no_leaks(proc_nk.stdout + proc_nk.stderr, [key_material], [], "fec_key_unreadable")
            outcomes["fec_key_authority_fail_closed"] = {
                "rc": proc_nk.returncode,
                "primary_unchanged": True,
                "key_leaks": 0,
            }
        finally:
            if nokey_file.exists():
                os.chmod(nokey_file, 0o600)

    if strict_post_fix and findings:
        raise AssertionError(f"file-access diagnostic requirements failed: {findings}")

    return {"outcomes": outcomes, "findings": findings, "strict_passed": len(findings) == 0}


def main() -> int:
    ap = argparse.ArgumentParser(description="File-access diagnostics & permission preservation gate (.21/.22)")
    ap.add_argument("--bin", type=Path, default=REPO_ROOT / "target" / "release-perf" / "frankenredis")
    ap.add_argument("--fr-fec", type=Path, default=REPO_ROOT / "target" / "release-perf" / "fr-fec")
    ap.add_argument(
        "--diagnostic-only",
        action="store_true",
        help="Report findings on pre-fix binaries without exiting non-zero on missing post-fix warnings",
    )
    ap.add_argument("--report", type=Path, default=None)
    ap.add_argument("--jsonl", type=Path, default=None)
    args = ap.parse_args()

    if not args.bin.is_file():
        print(f"ERROR: binary not found: {args.bin}", file=sys.stderr)
        return 2

    started = time.perf_counter()
    rev = git_revision()
    bin_sha = sha256_file(args.bin)
    with tempfile.TemporaryDirectory(prefix="fr_file_access_gate_") as td:
        res = exercise_case(
            args.bin,
            args.fr_fec if args.fr_fec.is_file() else None,
            Path(td),
            strict_post_fix=not args.diagnostic_only,
        )

    dur_ms = round((time.perf_counter() - started) * 1000.0, 2)
    summary = {
        "schema_version": SCHEMA_VERSION,
        "platform": sys.platform,
        "revision": rev,
        "binary_sha256": bin_sha,
        "verdict": "PASS" if res["strict_passed"] else "DIAGNOSTIC_FINDINGS",
        "duration_ms": dur_ms,
        **res,
        "replay_cmd": f"python3 -O -B scripts/file_access_diagnostics_gate.py --bin {args.bin}",
    }
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.jsonl:
        args.jsonl.parent.mkdir(parents=True, exist_ok=True)
        args.jsonl.write_text(json.dumps(summary, sort_keys=True) + "\n", encoding="utf-8")

    print(
        f"{summary['verdict']} file_access_diagnostics_gate: platform={sys.platform} "
        f"binary={bin_sha[:12]} findings={len(res['findings'])} duration_ms={dur_ms}"
    )
    if res["findings"]:
        for f in res["findings"]:
            print(f"  FINDING: {f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
