#!/usr/bin/env python3
"""Bidirectional cross-impl replication gate: fr <-> redis 7.2.4.

Replication wire-compatibility is what makes zero-downtime migration possible
(make fr a replica of a live redis, let it sync, then promote fr) and what a
mixed fr/redis fleet relies on. A break = failed migration or silent replica
divergence. This gate proves BOTH roles work both ways, via DEBUG DIGEST:

  (1) fr master  <- redis replica : redis full-syncs the RDB from fr, then
                                    online writes to fr propagate to redis.
  (2) redis master <- fr replica  : fr full-syncs (PSYNC client side) the RDB
                                    from redis, then online writes to redis
                                    propagate to fr.

Both phases check DIGEST after full sync AND after a batch of online writes
(SET/INCR x2/LPUSH/EXPIRE/ZADD/HSET/SADD/DEL) across string/list/hash/zset/set
/stream types. They then disconnect the replication link, require a partial
resync without another full sync, and check non-idempotent INCR replay in DB 3.

Both servers launched with --enable-debug-command. Self-orchestrating.

Usage: replication_cross_compat_gate.py --bin FR --redis-bin REDIS
       replication_cross_compat_gate.py --planted-negative
"""
from contextlib import ExitStack, closing
import re
import secrets
import subprocess
import sys
import time

import _live_pair as pair
from _respread import assert_ok, assert_seed, cmd, conn
from rc2_whole_system_qualification import RespClient, encode_resp


SUITE = "fr_p2c_006_replication_handshake"
FIXTURE = pair.ROOT / "crates/fr-conformance/fixtures" / f"{SUITE}.json"
ONLINE_STEPS = {
    "happy_path_no_auth": ["ping", "replconf", "psync"],
    "happy_path_auth_required": ["ping", "auth", "replconf", "psync"],
    "allow_multiple_replconf_before_psync": ["ping", "replconf", "replconf", "psync"],
}
DIRECTIONS = ("candidate-to-oracle", "oracle-to-candidate")


def q(port, a):
    """One fresh connection, but never a one-recv partial RESP reply."""
    s = conn(port)
    try:
        return cmd(s, *a)
    finally:
        s.close()


def wait_link_up(port, deadline=10):
    end = time.monotonic() + deadline
    while time.monotonic() < end:
        try:
            if b"master_link_status:up" in q(port, ["INFO", "replication"]).splitlines():
                return True
        except (OSError, ValueError):
            pass
        time.sleep(0.2)
    return False


def digests_converge(p_master, p_replica, deadline=6):
    """Poll until replica digest == master digest (online propagation settled)."""
    end = time.monotonic() + deadline
    last = (None, None)
    while time.monotonic() < end:
        dm = q(p_master, ["DEBUG", "DIGEST"])
        dr = q(p_replica, ["DEBUG", "DIGEST"])
        last = (dm, dr)
        if not mismatches(dm, dr):
            return True, last
        time.sleep(0.3)
    return False, last


def replication_totals(port):
    """Require real PSYNC counters; a full-sync fallback must fail this lane."""
    reply = q(port, ["INFO", "stats"])
    if not reply.startswith(b"$"):
        raise SystemExit(f"INFO stats failed on {port}: {reply!r}")
    fields = dict(line.split(b":", 1) for line in reply.split(b"\r\n") if b":" in line)
    try:
        return int(fields[b"sync_full"]), int(fields[b"sync_partial_ok"])
    except (KeyError, ValueError) as exc:
        raise SystemExit(f"missing/invalid replication counters on {port}: {reply!r}") from exc


def check_partial_resync(p_master, p_replica, label, failures):
    """Redis PSYNC names last-applied + 1; replay must preserve DB and INCR."""
    writer = conn(p_master)
    try:
        assert_ok(cmd(writer, "SELECT", "3"), f"{label} select DB 3")
        assert_seed(cmd(writer, "INCR", "partial:counter"), 1, f"{label} before disconnect")
        # The write and WAIT belong to the same client. A fresh connection has
        # offset zero and would not prove that this counter reached the replica.
        assert_seed(cmd(writer, "WAIT", "1", "5000"), 1, f"{label} initial counter ACK")
        before_full, before_partial = replication_totals(p_master)
        assert_seed(q(p_master, ["CLIENT", "KILL", "TYPE", "replica"]), 1,
                    f"{label} disconnect replica")
        for expected in (2, 3, 4):
            assert_seed(cmd(writer, "INCR", "partial:counter"), expected,
                        f"{label} disconnected INCR {expected}")

        deadline = time.monotonic() + 12
        after_full, after_partial = before_full, before_partial
        while time.monotonic() < deadline:
            after_full, after_partial = replication_totals(p_master)
            if after_full != before_full or after_partial > before_partial:
                break
            time.sleep(0.05)
        if after_full != before_full or after_partial <= before_partial:
            failures.append((f"{label} partial resync required",
                             (before_full, before_partial + 1),
                             (after_full, after_partial)))
            return
        if not wait_link_up(p_replica):
            failures.append((f"{label} reconnected link", "up", "down"))
            return
        assert_seed(cmd(writer, "INCR", "partial:counter"), 5,
                    f"{label} post-reconnect INCR")
        assert_seed(cmd(writer, "WAIT", "1", "5000"), 1,
                    f"{label} post-reconnect counter ACK")
        replica_reader = conn(p_replica)
        try:
            assert_ok(cmd(replica_reader, "SELECT", "3"), f"{label} read DB 3")
            assert_reply(cmd(replica_reader, "GET", "partial:counter"), b"$1\r\n5\r\n",
                         f"{label} exact-once INCR replay")
            assert_ok(cmd(replica_reader, "SELECT", "0"), f"{label} read DB 0")
            assert_reply(cmd(replica_reader, "GET", "partial:counter"), b"$-1\r\n",
                         f"{label} DB isolation")
        finally:
            replica_reader.close()
        ok, (dm, dr) = digests_converge(p_master, p_replica)
        if not ok:
            failures.append((f"{label} partial-resync dataset", dm, dr))
        final_full, final_partial = replication_totals(p_master)
        if final_full != before_full or final_partial <= before_partial:
            failures.append((f"{label} no late full-sync fallback",
                             (before_full, before_partial + 1),
                             (final_full, final_partial)))
    finally:
        writer.close()


SEED = [
    ("SET s", ["SET", "s", "hi"], b"+OK\r\n"),
    ("RPUSH l", ["RPUSH", "l", *[str(i) for i in range(50)]], b":50\r\n"),
    ("HSET h", ["HSET", "h", *[value for i in range(300) for value in (f"f{i}", str(i))]], b":300\r\n"),
    ("ZADD z", ["ZADD", "z", *[value for i in range(300) for value in (str(i * 1.5), f"m{i}")]], b":300\r\n"),
    ("SADD st", ["SADD", "st", *[f"m{i}" for i in range(300)]], b":300\r\n"),
    ("XADD x", ["XADD", "x", "1-1", "f", "v"], b"$3\r\n1-1\r\n"),
]
ONLINE = [
    ("SET on", ["SET", "on", "v"], b"+OK\r\n"),
    ("INCR c first", ["INCR", "c"], b":1\r\n"),
    ("INCR c second", ["INCR", "c"], b":2\r\n"),
    ("LPUSH ol", ["LPUSH", "ol", "a", "b"], b":2\r\n"),
    ("EXPIRE on", ["EXPIRE", "on", "100000"], b":1\r\n"),
    ("ZADD oz", ["ZADD", "oz", "5", "m"], b":1\r\n"),
    ("HSET oh", ["HSET", "oh", "f", "v"], b":1\r\n"),
    ("SADD os", ["SADD", "os", "x"], b":1\r\n"),
    ("DEL s", ["DEL", "s"], b":1\r\n"),
]


def assert_reply(reply, expected, label):
    """Fail closed when a seed/write did not actually take effect."""
    if expected == b"+OK\r\n":
        return assert_ok(reply, label)
    if expected.startswith(b":"):
        return assert_seed(reply, int(expected[1:-2]), label)
    if reply != expected:
        raise SystemExit(
            f"SEED FAILED [{label}]: got {reply!r}, expected {expected!r}")
    return reply


def apply_checked(port, writes, phase):
    for label, command, expected in writes:
        assert_reply(q(port, command), expected, f"{phase} {label}")


def mismatches(expected, actual):
    """The gate predicate, isolated so the planted negative exercises it."""
    return (expected != actual or not re.fullmatch(rb"\+[0-9a-f]{40}\r\n", expected)
            or expected == b"+" + b"0" * 40 + b"\r\n")


def planted_negative():
    """Must fail: a differing full digest reply cannot pass this gate."""
    oracle = b"+0123456789abcdef0123456789abcdef01234567\r\n"
    wrong = b"+0123456789abcdef0123456789abcdef01234568\r\n"
    if mismatches(oracle, oracle) or not mismatches(oracle, wrong):
        print("PLANTED NEGATIVE MISSED: unequal replication digests compared equal")
        return 0
    print("PLANTED NEGATIVE DETECTED: unequal replication digest replies fail the gate")
    return 1


def load_cases(path=FIXTURE):
    """Only the online traces describe wire sessions. Invalid local transitions
    (e.g. receiving a reply before sending PSYNC) belong to the replica FSM test.
    """
    fixture = pair.read_object(path)
    cases = fixture["cases"]
    if (fixture["suite"] != SUITE or len(cases) != 8 or
            len({case["name"] for case in cases}) != 8):
        raise ValueError("incomplete handshake fixture")
    online = [case for case in cases if case["expect_state"] == "online"]
    if {case["name"]: case["steps"] for case in online} != ONLINE_STEPS:
        raise ValueError("unexpected online handshake steps")
    for case in online:
        needs_auth = "auth" in case["steps"]
        if case["auth_required"] is not needs_auth or case["accept_psync_reply"] is not True:
            raise ValueError("invalid online handshake expectations")
    return online


def case_ids(cases):
    return [case["name"] for case in cases] + list(DIRECTIONS)


def handshake(role, engine, case):
    with ExitStack() as stack:
        _, port = pair.start(stack, role, *engine, False, None, False)
        admin = stack.enter_context(closing(RespClient(port, timeout=3)))
        pair.require_ok(admin, "SET", "handshake:seed", "snapshot-value")
        token = secrets.token_hex(16)
        if case["auth_required"]:
            pair.require_ok(admin, "CONFIG", "SET", "requirepass", token)
            if admin.cmd("AUTH", token) != ("+", "OK"):
                raise ValueError("admin reauthentication failed")

        replica = stack.enter_context(closing(RespClient(port, timeout=10)))
        for index, step in enumerate(case["steps"]):
            if step == "ping":
                expect = ("-", "NOAUTH Authentication required.") if case["auth_required"] else ("+", "PONG")
                if replica.cmd("PING") != expect:
                    raise ValueError("wrong pre-auth PING reply")
            elif step == "auth":
                if replica.cmd("AUTH", token) != ("+", "OK"):
                    raise ValueError("replica authentication failed")
            elif step == "replconf":
                repeated = case["steps"][index - 1] == "replconf"
                args = ("capa", "psync2") if repeated else ("listening-port", "0")
                pair.require_ok(replica, "REPLCONF", *args)
            elif step == "psync":
                # A length-prefixed replication RDB has no trailing bulk CRLF.
                replica.sock.sendall(encode_resp("PSYNC", "?", "-1"))
                if not re.fullmatch(rb"\+FULLRESYNC [0-9a-f]{40} [0-9]+", replica._read_line()):
                    raise ValueError("missing FULLRESYNC")
                header = replica._read_line()
                if not re.fullmatch(rb"\$[1-9][0-9]{0,6}", header):
                    raise ValueError("invalid snapshot size")
                rdb = replica._read_exact(int(header[1:]))
                if (not rdb.startswith(b"REDIS0011") or b"handshake:seed" not in rdb
                        or b"snapshot-value" not in rdb):
                    raise ValueError("incomplete replication snapshot")

        pair.require_ok(admin, "SET", "first", "value")
        for frame in ((b"SELECT", b"0"), (b"SET", b"first", b"value")):
            if replica.read_reply() != ("*", [("$", arg) for arg in frame]):
                raise ValueError("invalid first online replication frames")


def topology(primary, replica, label):
    failures = []
    with ExitStack() as stack:
        _, source = pair.start(stack, *primary, True, None, False)
        assert_ok(q(source, ["FLUSHALL"]), f"{label} FLUSHALL")
        apply_checked(source, SEED, f"{label} seed")
        _, sink = pair.start(stack, *replica, True, None, False,
                             extra_args=("--replicaof", "127.0.0.1", str(source)))
        if not wait_link_up(sink):
            raise ValueError(f"{label} link never came up")
        for phase in ("full-sync", "online"):
            if phase == "online":
                apply_checked(source, ONLINE, f"{label} online")
            ok, (dm, dr) = digests_converge(source, sink)
            if not ok:
                failures.append((f"{label} {phase}", dm, dr))
        with closing(conn(source)) as writer:
            assert_ok(cmd(writer, "SET", "wait_probe", "v"), f"{label} WAIT probe")
            assert_seed(cmd(writer, "WAIT", "1", "2000"), 1, f"{label} replica ACK")
        assert_reply(q(sink, ["GET", "wait_probe"]), b"$1\r\nv\r\n", f"{label} acknowledged value")
        check_partial_resync(source, sink, label, failures)
    if failures:
        raise ValueError(f"replication divergence: {failures!r}")


def main():
    if sys.argv[1:] == ["--planted-negative"]:
        return planted_negative()
    candidate, oracle = pair.binaries()
    cases = load_cases()
    observed = {"candidate": [], "oracle": []}
    for role, engine in (("oracle", oracle), ("candidate", candidate)):
        for case in cases:
            handshake(role, engine, case)
            observed[role].append(case["name"])
    fr, rd = ("candidate", *candidate), ("oracle", *oracle)
    for source, sink in ((fr, rd), (rd, fr)):
        label = f"{source[0]}-to-{sink[0]}"
        topology(source, sink, label)
        observed[source[0]].append(label)
        observed[sink[0]].append(label)
    pair.check_cases(case_ids(cases), observed["candidate"], observed["oracle"])
    print("OK: 3 live handshakes and 2 mixed topologies passed full and partial PSYNC,"
          " DB-isolated exact-once INCR, WAIT and DEBUG DIGEST")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, KeyError, OSError, EOFError, RuntimeError, pair.RespError,
            subprocess.TimeoutExpired) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(2)
