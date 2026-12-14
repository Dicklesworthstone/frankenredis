#!/usr/bin/env python3
"""blocking_fairness_gate.py — multi-blocked-client FIFO fairness differential
gate vs vendored redis 7.2.4.

When N clients block on the SAME key, Redis serves the longest-waiting client first (FIFO by
block order), one push wakes EXACTLY one waiter, and a multi-element / MULTI-EXEC
push serves the front-of-queue waiters in order. Those are the wake-queue
ordering invariants that a single-waiter test cannot observe.

Replay core_blocking.json in order. For an empty source, EXEC exercises
the fixture's nonblocking reply and a separate TCP operation exercises the
actual wait. A timeout on the reader is always a failure. The FIFO probes
wait for each client to register before issuing the next blocking command.

Covers BLPOP/BRPOP/BLMOVE/BZPOPMIN/BLMPOP, mixed BLPOP+BRPOP on one key,
N-blockers-vs-M-pushes partial service, and a blocked pop served by MULTI/EXEC.

Usage: blocking_fairness_gate.py --bin FRANKENREDIS --redis-bin REDIS_SERVER
"""
from contextlib import ExitStack, closing
import time

import _live_pair as pair
from _respread import cmd, conn, encode_command, read_frame, read_frames
from rc2_whole_system_qualification import RespClient, parse_info_map


FIXTURE = pair.ROOT / "crates/fr-conformance/fixtures/core_blocking.json"
MOVES = (("BLMOVE", "src", "dst", "LEFT", "RIGHT"), ("BRPOPLPUSH", "src", "dst"))
MODES = ("exec", "natural", "default", "timeout", "error", "push")
ACK_TIMEOUTS = (
    (("WAIT", "1", "75"), (":", 0)),
    (("WAITAOF", "0", "1", "75"), ("*", [(":", 0), (":", 0)])),
)
NULL_ARRAY = b"*-1\r\n"


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def fixture_wire(expect):
    kind, value = expect["kind"], expect["value"]
    if kind == "null_array" and value is None:
        return NULL_ARRAY
    if kind == "bulk":
        if value is None:
            return b"$-1\r\n"
        data = value.encode()
        return b"$%d\r\n%s\r\n" % (len(data), data)
    if kind == "array":
        return b"*%d\r\n" % len(value) + b"".join(map(fixture_wire, value))
    prefix = {"simple": "+", "integer": ":", "error": "-"}.get(kind)
    require(prefix is not None, f"unknown fixture expectation {expect}")
    return f"{prefix}{value}\r\n".encode()


def load_cases(path=FIXTURE):
    fixture = pair.read_object(path)
    cases = fixture["cases"]
    require(fixture["suite"] == "core_blocking" and len(cases) == 119,
            "incomplete core_blocking fixture")
    names = [c["name"] for c in cases]
    require(len(set(names)) == len(names) and all(names), "duplicate or empty fixture ID")
    require(sum(c["expect"]["value"] is None for c in cases) == 28,
            "incomplete empty-source selection")
    return cases


def client_id(sock):
    reply = cmd(sock, "CLIENT", "ID")
    require(reply.startswith(b":") and int(reply[1:]) > 0, f"invalid client ID {reply!r}")
    return str(int(reply[1:]))


def wait_blocked(admin, cid):
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        listing = admin.cmd_ok("CLIENT", "LIST", "ID", cid)
        for line in listing.splitlines():
            fields = dict(part.split(b"=", 1) for part in line.split() if b"=" in part)
            if fields.get(b"id") == cid.encode() and b"b" in fields.get(b"flags", b""):
                return
        time.sleep(0.002)
    raise TimeoutError(f"client {cid} did not register as blocked")


def unblock(admin, cid, *reason):
    require(admin.cmd("CLIENT", "UNBLOCK", cid, *reason) == (":", 1),
            f"client {cid} was not waiting")


def state(admin):
    info = parse_info_map(admin.cmd_ok("INFO", "clients"))
    require(info["blocked_clients"] == "0", "waiter leaked into next case")
    # Only the small, isolated fixture database. Check actual source and
    # destination contents even when the immediate replies compare equal.
    result = {}
    for kind, key in admin.cmd_ok("KEYS", "*"):
        require(kind == "$" and key not in result, "malformed key list")
        ty = admin.cmd_ok("TYPE", key)
        if ty == "list":
            result[key] = admin.cmd("LRANGE", key, "0", "-1")
        elif ty == "zset":
            result[key] = admin.cmd("ZRANGE", key, "0", "-1", "WITHSCORES")
        elif ty == "string":
            result[key] = admin.cmd("GET", key)
        else:
            raise ValueError(f"unexpected key type {ty}")
        require(result[key][0] != "-", f"failed to read {key!r}")
    return result


def in_exec(sock, args):
    require(cmd(sock, "MULTI") == b"+OK\r\n", "MULTI failed")
    require(cmd(sock, *args) == b"+QUEUED\r\n", f"could not queue {args!r}")
    return cmd(sock, "EXEC")


def block(sock, admin, cid, args, mode):
    started = time.monotonic()
    sock.sendall(encode_command(args))
    if mode == "natural":
        reply = read_frame(sock, deadline=4)
        # A server returning a null immediately would otherwise compare equal.
        index = 1 if args[0].upper() in ("BLMPOP", "BZMPOP") else -1
        require(time.monotonic() - started + 0.001 >= float(args[index]),
                f"early timeout for {args!r}")
    else:
        wait_blocked(admin, cid)
        if mode == "push":
            require(admin.cmd("RPUSH", "src", "v") == (":", 1), "failed to feed waiter")
        else:
            unblock(admin, cid, *([] if mode == "default" else [mode.upper()]))
        reply = read_frame(sock, deadline=2)
    require(cmd(sock, "PING") == b"+PONG\r\n", f"stale reply after {args!r}")
    return reply


def run_fifo(port, admin, blockers, feeder, served):
    pair.require_ok(admin, "FLUSHDB")
    with ExitStack() as stack:
        waiters = []
        for args in blockers:
            sock = stack.enter_context(conn(port, timeout=3))
            cid = client_id(sock)
            sock.sendall(encode_command(args))
            wait_blocked(admin, cid)
            waiters.append((sock, cid))
        feeds = [admin.cmd(*args) for args in feeder]
        require(all(kind != "-" for kind, _ in feeds), f"feeder error {feeds!r}")
        winners = [read_frame(sock, deadline=2) for sock, _ in waiters[:served]]
        require(all(r.startswith((b"*", b"$")) and r not in (NULL_ARRAY, b"$-1\r\n")
                    for r in winners), f"invalid FIFO completion {winners!r}")
        remaining = []
        for sock, cid in waiters[served:]:
            unblock(admin, cid, "TIMEOUT")
            remaining.append(read_frame(sock, deadline=2))
        return feeds, winners, remaining, state(admin)


SCENARIOS = [
    ("3xBLPOP 1 push", [["blpop", "k", "0"]] * 3, [["lpush", "k", "v1"]], 1),
    ("3xBLPOP 2 push", [["blpop", "k", "0"]] * 3, [["lpush", "k", "a"], ["lpush", "k", "b"]], 2),
    ("3xBLPOP rpush 3", [["blpop", "k", "0"]] * 3, [["rpush", "k", "a", "b", "c"]], 3),
    ("3xBRPOP 2 push", [["brpop", "k", "0"]] * 3, [["rpush", "k", "a"], ["rpush", "k", "b"]], 2),
    ("BLPOP,BRPOP,BLPOP 1push",
     [["blpop", "k", "0"], ["brpop", "k", "0"], ["blpop", "k", "0"]], [["lpush", "k", "x"]], 1),
    ("2xBLMOVE 1push", [["blmove", "src", "dst", "left", "right", "0"]] * 2, [["lpush", "src", "m1"]], 1),
    ("3xBZPOPMIN 2add", [["bzpopmin", "z", "0"]] * 3, [["zadd", "z", "1", "a"], ["zadd", "z", "2", "b"]], 2),
    ("2xBLMPOP 1push", [["blmpop", "0", "1", "k", "left"]] * 2, [["rpush", "k", "v"]], 1),
    ("5xBLPOP 3push", [["blpop", "k", "0"]] * 5, [["rpush", "k", "a", "b", "c"]], 3),
    ("3xBLPOP via MULTI push",
     [["blpop", "k", "0"]] * 3, [["multi"], ["rpush", "k", "a", "b"], ["exec"]], 2),
]


def case_ids(cases):
    ids = []
    for case in cases:
        ids.append(case["name"])
        if case["expect"]["value"] is None:
            ids.append("wait/" + case["name"])
    ids.extend(f"resp{version}/{move[0]}/{mode}" for version in (2, 3)
               for move in MOVES for mode in MODES)
    ids.extend(f"resp{version}/{args[0]}/timeout" for version in (2, 3)
               for args, _ in ACK_TIMEOUTS)
    ids.extend("fifo/" + tag for tag, *_ in SCENARIOS)
    return ids


def run(port, cases, oracle):
    results = {}
    with closing(RespClient(port, timeout=3)) as admin, conn(port, timeout=3) as sock:
        cid = client_id(sock)

        def record(name, reply, expected):
            if oracle:
                require(reply == expected, f"{name} oracle {reply!r} vs expected {expected!r}")
            results[name] = reply, state(admin)

        for case in cases:
            name, args = case["name"], case["argv"]
            expected = fixture_wire(case["expect"])
            if case["expect"]["value"] is not None:
                record(name, cmd(sock, *args, deadline=3), expected)
                continue
            record(name, in_exec(sock, args), b"*1\r\n" + expected)
            index = 1 if args[0].upper() in ("BLMPOP", "BZMPOP") else -1
            mode = "natural" if 0 < float(args[index]) <= 2 else "timeout"
            record("wait/" + name, block(sock, admin, cid, args, mode), NULL_ARRAY)

        for version in (2, 3):
            if version == 3:
                require(cmd(sock, "HELLO", "3").startswith(b"%"), "HELLO 3 failed")
            for move in MOVES:
                for mode in MODES:
                    name = f"resp{version}/{move[0]}/{mode}"
                    pair.require_ok(admin, "FLUSHDB")
                    args = (*move, "0.05" if mode == "natural" else "0")
                    if mode == "exec":
                        reply = in_exec(sock, args)
                        expected = b"*1\r\n" + (b"$-1\r\n" if version == 2 else b"_\r\n")
                    else:
                        reply = block(sock, admin, cid, args, mode)
                        expected = NULL_ARRAY if version == 2 else b"_\r\n"
                        if mode == "natural":
                            # A PING already buffered when the client blocks
                            # must resume only after the same timeout reply.
                            start = time.monotonic()
                            sock.sendall(encode_command(args) + encode_command(("PING",)))
                            pipeline = read_frames(sock, 2, deadline=4)
                            require(time.monotonic() - start + 0.001 >= float(args[-1]),
                                    f"{name} premature pipelined completion")
                            require(pipeline == reply + b"+PONG\r\n",
                                    f"{name} inconsistent pipelined replies {pipeline!r}")
                        if mode == "error":
                            expected = b"-UNBLOCKED client unblocked via CLIENT UNBLOCK\r\n"
                        if mode == "push":
                            expected = b"$1\r\nv\r\n"
                            require(admin.cmd("LRANGE", "dst", "0", "-1") == ("*", [("$", b"v")]),
                                    f"{name} failed to move exactly one value")
                    record(name, reply, expected)
        # A write and its durability barrier belong to the same connection.
        # Read both frames through a buffered reader in case they coalesce.
        with closing(RespClient(port, timeout=3)) as writer:
            for version in (2, 3):
                writer.cmd_ok("HELLO", str(version))
                for args, expected in ACK_TIMEOUTS:
                    pair.require_ok(writer, "SET", "ack", args[0])
                    start = time.monotonic()
                    writer.sock.sendall(encode_command(args) + encode_command(("PING",)))
                    reply = writer.read_reply()
                    require(time.monotonic() - start + 0.001 >= int(args[-1]) / 1000,
                            f"premature {args[0]} completion")
                    require(writer.read_reply() == ("+", "PONG"), f"reply order after {args[0]}")
                    record(f"resp{version}/{args[0]}/timeout", reply, expected)
        for tag, blockers, feeder, served in SCENARIOS:
            results["fifo/" + tag] = run_fifo(port, admin, blockers, feeder, served)
    return results


def main():
    with pair.live_pair() as (fp, rp):
        cases = load_cases()
        oracle = run(rp, cases, True)
        candidate = run(fp, cases, False)
        pair.check_cases(case_ids(cases), candidate, oracle)
    diffs = [key for key in oracle if candidate[key] != oracle[key]]
    for key in diffs:
        print(f"DIVERGE {key} redis={oracle[key]!r} fr={candidate[key]!r}")
    if diffs:
        print(f"FAIL: {len(diffs)}/{len(oracle)} blocking divergences")
        return 1
    print(f"OK: {len(oracle)} blocking comparisons, including {len(cases)} fixture cases")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
