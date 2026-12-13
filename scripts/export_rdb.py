#!/usr/bin/env python3
"""Export or check one Redis 7.2.4-compatible RDB. Requires Python 3.11+."""

import argparse
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import shutil
import subprocess


def tool(name, supplied):
    vendored = Path(__file__).resolve().parents[1] / "legacy_redis_code/redis/src" / name
    executable = supplied if supplied is not None else (str(vendored) if vendored.is_file() else name)
    found = shutil.which(executable)
    if not found:
        raise ValueError(f"{name} missing or not executable: {executable}")
    # Keep the symlink name. Redis selects check-rdb mode from argv[0].
    path = Path(found).absolute()
    result = subprocess.run([path, "--version"], capture_output=True, timeout=5)
    if result.returncode or result.stdout.split()[:2] != [name.encode(), b"7.2.4"]:
        raise ValueError(f"expected {name} 7.2.4 at {path}")
    return path


def verify(path, checker, timeout, expected=None):
    if not path.is_file():
        raise ValueError(f"expected a regular RDB file: {path}")
    before = path.stat()
    with path.open("rb") as stream:
        header = stream.read(9)
        if not re.fullmatch(rb"REDIS[0-9]{4}", header) or before.st_size < 18:
            raise ValueError("missing or truncated RDB header")
        stream.seek(-9, os.SEEK_END)
        if stream.read(1) != b"\xff":
            raise ValueError("missing RDB end marker at the file boundary")
        if stream.read(8) == bytes(8):
            raise ValueError("RDB checksum disabled")
        stream.seek(0)
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if expected is not None and not hmac.compare_digest(digest, expected.lower()):
        raise ValueError("RDB SHA-256 mismatch")

    # The stock checker stops at the first valid EOF, even if a stale suffix
    # or another entire RDB follows. Check the actual trailer of its report.
    result = subprocess.run([checker, path.absolute()], capture_output=True, timeout=timeout)
    if result.returncode:
        raise ValueError(f"redis-check-rdb rejected the snapshot (exit {result.returncode})")
    tail = result.stdout.splitlines()[-5:]
    offset = f"[offset {before.st_size}] ".encode()
    if (len(tail) != 5 or tail[0] != offset + b"Checksum OK"
            or tail[1] != offset + rb"\o/ RDB looks OK! \o/"):
        raise ValueError("checker did not confirm a checksum at the exact file size")
    keys = re.fullmatch(rb"\[info\] ([0-9]+) keys read", tail[2])
    if not keys:
        raise ValueError("missing checker key count")
    after = path.stat()
    if (not os.path.samestat(before, after) or before.st_size != after.st_size
            or before.st_mtime_ns != after.st_mtime_ns or before.st_ctime_ns != after.st_ctime_ns):
        raise ValueError("RDB changed during verification")
    return {"bytes": before.st_size, "keys_read": int(keys[1]), "sha256": digest,
            "rdb_version": int(header[5:])}


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def export(args, checker):
    cli = tool("redis-cli", args.redis_cli)
    if not 1 <= args.port <= 65535:
        raise ValueError("expected port 1 through 65535")
    directory = args.output_dir.absolute()
    if args.user and not os.environ.get("REDISCLI_AUTH"):
        raise ValueError("--user requires REDISCLI_AUTH")
    try:
        directory.mkdir(mode=0o700)
    except FileExistsError as exc:
        raise ValueError(f"destination already exists: {directory}") from exc
    target = directory / "dump.rdb"
    partial = directory / "download.part"
    # Use a fresh named file. The 7.2.4 client strips a diskless replication
    # delimiter only on a named output and can leave stale bytes on file reuse.
    command = [cli, "-h", args.host, "-p", str(args.port), "-e"]
    if args.user:
        command.extend(["--user", args.user])
    command.extend(["--rdb", partial])
    with partial.open("xb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        result = subprocess.run(command, capture_output=True, timeout=args.timeout)
        if result.returncode or b"AUTH failed" in result.stderr:
            raise ValueError(f"redis-cli export failed (exit {result.returncode}), check endpoint and access")
        os.fsync(stream.fileno())
    report = verify(partial, checker, args.timeout)
    if os.path.lexists(target):
        raise FileExistsError(f"destination appeared during export: {target}")
    partial.rename(target)
    sync_directory(directory)
    sync_directory(directory.parent)
    return target, report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--output-dir", type=Path, help="create this fresh private directory")
    action.add_argument("--verify", type=Path, help="check an existing RDB offline")
    parser.add_argument("--sha256", help="expected digest for --verify")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=6379)
    parser.add_argument("--user", help="ACL username (use REDISCLI_AUTH for the password)")
    parser.add_argument("--timeout", type=int, default=300, help="seconds per transfer or check")
    parser.add_argument("--redis-cli", default=os.environ.get("REDIS_CLI"))
    parser.add_argument("--redis-check-rdb", default=os.environ.get("REDIS_CHECK_RDB"))
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    if args.sha256 is not None and (not args.verify or not re.fullmatch("[0-9a-fA-F]{64}", args.sha256)):
        parser.error("--sha256 requires --verify and 64 hexadecimal digits")
    try:
        checker = tool("redis-check-rdb", args.redis_check_rdb)
        if args.verify:
            path = args.verify
            report = verify(path, checker, args.timeout, args.sha256)
        else:
            path, report = export(args, checker)
    except subprocess.TimeoutExpired as exc:
        parser.exit(3, f"RDB operation timed out after {exc.timeout} seconds\n")
    except (OSError, ValueError) as exc:
        parser.exit(1, f"RDB operation failed: {exc}\n")
    print(json.dumps({"path": str(path), **report}))


if __name__ == "__main__":
    main()
