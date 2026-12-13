#!/usr/bin/env python3
"""Self-launching cross-server DUMP/RESTORE interop gate vs redis 7.2.4.

The default cases check that each peer can read the other's serialization
and return the original value. --field-ttl also checks the FrankenRedis-only
extension in fresh processes, including rejection by an ordinary Redis peer.
"""
import argparse
from contextlib import ExitStack, closing
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

import _live_pair as pair
from published_binary_persistence_gate import crc64_redis


def seed(c):
    """Create each shape in a verified, private, initially empty process."""
    if c.cmd("DBSIZE") != (":", 0):
        raise RuntimeError("expected an empty test database")
    pair.require_ok(c, "SET", "s_int", "12345")
    pair.require_ok(c, "SET", "s_embstr", "a short string")
    pair.require_ok(c, "SET", "s_raw", "x" * 200)
    c.cmd_ok("RPUSH", "l_lp", *map(str, range(10)))
    c.cmd_ok("RPUSH", "l_ql", *map(str, range(400)))
    c.cmd_ok("RPUSH", "l_ql_big", "y" * 200, "z" * 200)
    c.cmd_ok("SADD", "set_intset", *map(str, range(0, 60, 3)))
    c.cmd_ok("SADD", "set_lp", "alpha", "beta", "gamma")
    c.cmd_ok("SADD", "set_ht", *(f"m{i}" for i in range(300)))
    c.cmd_ok("HSET", "h_lp", "f1", "v1", "f2", "v2")
    c.cmd_ok("HSET", "h_ht", *(v for i in range(300) for v in (f"f{i}", f"v{i}")))
    c.cmd_ok("ZADD", "z_lp", "1", "a", "2.5", "b", "3", "c")
    c.cmd_ok("ZADD", "z_sl", *(v for i in range(300) for v in (str(i * 1.5), f"z{i}")))
    for i in range(40):
        c.cmd_ok("XADD", "stream", "*", "field", str(i))
    pair.require_ok(c, "XGROUP", "CREATE", "stream", "g1", "0")
    return [
        "s_int", "s_embstr", "s_raw",
        "l_lp", "l_ql", "l_ql_big",
        "set_intset", "set_lp", "set_ht",
        "h_lp", "h_ht",
        "z_lp", "z_sl",
        "stream",
    ]


def readback(c, key):
    """Canonical representation retaining reply types and ordered contents."""
    kind = c.cmd_ok("TYPE", key)
    if kind == "string":
        return kind, c.cmd_ok("GET", key)
    if kind == "list":
        return kind, c.cmd_ok("LRANGE", key, "0", "-1")
    if kind == "set":
        return kind, sorted(c.cmd_ok("SMEMBERS", key))
    if kind == "hash":
        flat = c.cmd_ok("HGETALL", key)
        return kind, sorted(zip(flat[::2], flat[1::2], strict=True))
    if kind == "zset":
        return kind, c.cmd_ok("ZRANGE", key, "0", "-1", "WITHSCORES")
    if kind == "stream":
        return kind, c.cmd_ok("XRANGE", key, "-", "+"), c.cmd_ok("XLEN", key)
    raise RuntimeError(f"unexpected type {kind!r} for {key}")


def dump(c, key):
    kind, blob = c.cmd("DUMP", key)
    if kind != "$" or not isinstance(blob, bytes) or len(blob) < 11:
        raise RuntimeError(f"missing or invalid DUMP for {key}")
    return blob


def compare_standard(candidate, oracle, failures):
    keys = seed(oracle)
    if seed(candidate) != keys or len(keys) != 14 or len(set(keys)) != 14:
        raise RuntimeError("incomplete set of ordinary transfer cases")
    for direction, source, target in (("r2f", oracle, candidate), ("f2r", candidate, oracle)):
        for key in keys:
            dest = f"{direction}_{key}"
            value = readback(source, key)
            reply = target.cmd("RESTORE", dest, "0", dump(source, key), "REPLACE")
            if reply != ("+", "OK"):
                failures.append(f"{dest} RESTORE {reply!r}")
            elif readback(target, dest) != value:
                failures.append(f"{dest} {value[0]} mismatch")
        print(f"COMPARED {direction} {len(keys)} ordinary keys")


FIELD = b"\x00field\xff"


def check_fields(client, key, label, failures, original=None):
    ttl = client.cmd("HTTL", key, "FIELDS", "2", FIELD, "keep")
    values = client.cmd("HMGET", key, FIELD, "keep")
    blob = dump(client, key)
    print(json.dumps(dict(case=label, ttl=ttl, tag=blob[0],
                          payload_sha256=hashlib.sha256(blob).hexdigest())), flush=True)
    if values != ("*", [("$", b"v"), ("$", b"stable")]):
        failures.append(f"{label} field contents changed")
    if ttl[0] != "*" or not ttl[1] or len(ttl[1]) != 2 or ttl[1][1] != (":", -1):
        failures.append(f"{label} malformed TTL or persistent field changed: {ttl!r}")
    elif ttl[1][0][0] != ":" or not 3500 <= ttl[1][0][1] <= 3600:
        failures.append(f"{label} lost or shifted deadline: {ttl!r}")
    if original is not None and blob != original:
        failures.append(f"{label} object bytes differ from the snapshot body")
    return blob


def snapshot_dump(path):
    """Extract the independently saved one-key fixture, removing only its key."""
    data = path.read_bytes()
    if (not data.startswith(b"REDIS0011") or data[-9:-8] != b"\xff"
            or crc64_redis(data[:-8]) != int.from_bytes(data[-8:], "little")):
        raise RuntimeError("invalid version-11 snapshot or checksum")
    # This fixture has two short strings per field, in insertion order.
    prefix = b"\x64\x01h\x02\x07" + FIELD + b"\x01v"
    suffix = b"\x04keep\x06stable" + b"\xff" * 8
    raw = data[:-9]
    entry = raw[-(len(prefix) + 8 + len(suffix)):]
    if not entry.startswith(prefix) or not entry.endswith(suffix):
        raise RuntimeError("snapshot did not contain the expected type-100 hash")
    deadline = int.from_bytes(entry[len(prefix):len(prefix) + 8], "little")
    print(json.dumps(dict(case="SAVE", deadline_ms=deadline, snapshot=pair.sha256_file(path))))
    body = entry[:1] + entry[3:] + b"\x0b\x00"
    return body + crc64_redis(body).to_bytes(8, "little")


def replay_transfer(binary, directory, blob, expected, failures):
    """Replay RESTORE from an actual multipart AOF after the writer exits."""
    data = directory / "aof"
    data.mkdir()
    options = ("--aof", str(data / "transfer.aof"), "--appendfsync", "always",
               "--save", "", "--enable-hash-field-ttl", "yes")
    for phase in ("write", "restart"):
        with ExitStack() as stack:
            proc, port = pair.start(stack, "candidate", *binary, False, None, True,
                                    extra_args=options)
            client = stack.enter_context(closing(pair.RespClient(port)))
            if phase == "write":
                pair.require_ok(client, "RESTORE", "copy", "0", blob)
            else:
                check_fields(client, "copy", "AOF restart", failures, expected)
            if proc.poll() is not None:
                raise RuntimeError(f"AOF {phase} exited early")
        if phase == "write":
            manifest = data / "transfer.aof.manifest"
            if not manifest.is_file() or not any(
                    blob in path.read_bytes() for path in data.glob("*.incr.aof")):
                raise RuntimeError("missing manifest or RESTORE bytes in AOF tail")


def compare_extension(spawn, binary, oracle, failures):
    # Keep one immutable SAVE copy for both cold starts. Each new server has
    # its own files because shutdown can rewrite the configured snapshot.
    directory = Path(tempfile.mkdtemp(prefix="field-ttl-"))
    snapshot = directory / "source.rdb"
    enabled = ("--enable-hash-field-ttl", "yes")
    source, _ = spawn("candidate", binary, *enabled, "--rdb", str(snapshot))
    target, port = spawn("candidate", binary, *enabled)
    if source.cmd("HSET", "h", FIELD, "v", "keep", "stable") != (":", 2):
        raise RuntimeError("failed to seed hash")
    plain = dump(source, "h")  # warm the small-hash cache before assigning TTL
    pair.require_ok(oracle, "RESTORE", "plain", "0", plain)
    if dump(oracle, "plain") != plain:
        failures.append("plain hash did not round-trip through Redis byte-for-byte")
    if source.cmd("HEXPIRE", "h", "3600", "FIELDS", "1", FIELD) != ("*", [(":", 1)]):
        raise RuntimeError("HEXPIRE precondition failed")
    pair.require_ok(source, "SAVE")
    expected = snapshot_dump(snapshot)
    blob = check_fields(source, "h", "source", failures, expected)
    if blob[0] != 100 or plain == blob:
        failures.append("DUMP reused the ordinary encoding after HEXPIRE")
    pair.require_ok(target, "RESTORE", "restored", "0", blob)
    check_fields(target, "restored", "RESTORE", failures, expected)
    pair.require_ok(source, "MIGRATE", "127.0.0.1", str(port), "h", "0", "3000", "COPY")
    check_fields(target, "h", "MIGRATE COPY", failures, expected)
    pair.require_ok(oracle, "SET", "guard", "original")
    rejection = oracle.cmd("RESTORE", "guard", "0", expected, "REPLACE")
    print(json.dumps(dict(case="Redis private RESTORE REPLACE", reply=rejection)))
    if rejection != ("-", "ERR Bad data format") or oracle.cmd("GET", "guard") != ("$", b"original"):
        failures.append(f"Redis did not safely reject the private object: {rejection!r}")
    if target.cmd("RESTORE", "reference", "0", expected) != ("+", "OK"):
        failures.append("RESTORE rejected the independently saved type-100 body")
    else:
        check_fields(target, "reference", "reference RESTORE", failures, expected)
    for flag in ("yes", "no"):
        copy = directory / f"{flag}.rdb"
        shutil.copyfile(snapshot, copy)
        reader, _ = spawn("candidate", binary, "--enable-hash-field-ttl", flag, "--rdb", str(copy))
        if flag == "yes":
            check_fields(reader, "h", "SAVE restart", failures, expected)
        else:
            reply = reader.cmd("HTTL", "h", "FIELDS", "1", FIELD)
            if reply[0] != "-" or "unknown command" not in reply[1]:
                failures.append(f"flag-off HTTL was exposed: {reply!r}")
            if reader.cmd("HGET", "h", FIELD) != ("$", b"v") or dump(reader, "h") != expected:
                failures.append("flag-off restart did not export the saved object intact")
    if source.cmd("HPERSIST", "h", "FIELDS", "1", FIELD) != ("*", [(":", 1)]):
        failures.append("HPERSIST failed")
    if dump(source, "h") != plain:
        failures.append("HPERSIST did not restore the ordinary encoding")
    replay_transfer(binary, directory, blob, expected, failures)


def main():
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--field-ttl", action="store_true")
    args, rest = parser.parse_known_args()
    candidate, oracle = pair.binaries(rest, description=__doc__)
    failures = []
    with ExitStack() as stack:
        children = []

        def spawn(role, binary, *options):
            proc, port = pair.start(stack, role, *binary, False, None, False, extra_args=options)
            children.append(proc)
            return stack.enter_context(closing(pair.RespClient(port))), port

        fc, _ = spawn("candidate", candidate)
        rc, _ = spawn("oracle", oracle)
        compare_standard(fc, rc, failures)
        if args.field_ttl:
            compare_extension(spawn, candidate, rc, failures)
        if any(proc.poll() is not None for proc in children):
            raise RuntimeError("a server exited early")
    if failures:
        print("FAIL: " + "\n  ".join(failures), file=sys.stderr)
        return 1
    print("OK: 14 keys transferred both ways" + (" and field TTL checks passed" if args.field_ttl else ""))
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, EOFError, ValueError, RuntimeError, pair.RespError, subprocess.SubprocessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        sys.exit(2)
