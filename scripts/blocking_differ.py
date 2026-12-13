#!/usr/bin/env python3
"""blocking_differ.py — stateful multi-connection differential gate for the
BLOCKING command surface + WATCH/MULTI/EXEC CAS vs vendored redis 7.2.4.

Covers: BLPOP/BRPOP (single + multi-key, immediate + blocked-then-pushed +
timeout), BLMOVE/BRPOPLPUSH, BLMPOP, BZPOPMIN/BZPOPMAX, BZMPOP, XREAD BLOCK,
and WATCH-based optimistic-lock aborts driven by a second connection.

A separate "pusher" connection feeds the waiter after it registers as blocked;
the waiter's reply (and FIFO ordering across two waiters) is compared to redis.
Timeouts use fractional seconds so the suite stays fast.

Usage: blocking_differ.py --bin FRANKENREDIS --redis-bin REDIS_SERVER
Exit 0 for byte-exact agreement, 1 for divergence, 2 or 3 for harness failure.
"""
from contextlib import ExitStack, closing
import sys
import time

import _live_pair as pair
from _respread import cmd, conn, encode_command, read_frame
from blocking_fairness_gate import client_id, require, wait_blocked
from rc2_whole_system_qualification import RespClient


class Conn:
    def __init__(self, stack, port):
        self.s = stack.enter_context(conn(port, timeout=5))

    def cmd(self, *a):
        # A null array and a null bulk string are different RESP2 replies.
        return cmd(self.s, *a, deadline=5)


def feed_waiters(port, commands, feeder_cmds):
    with ExitStack() as stack:
        admin = stack.enter_context(closing(RespClient(port, timeout=3)))
        waiters = []
        for args in commands:
            sock = stack.enter_context(conn(port, timeout=5))
            cid = client_id(sock)
            sock.sendall(encode_command(args))
            wait_blocked(admin, cid)
            waiters.append(sock)
        for args in feeder_cmds:
            admin.cmd_ok(*args)
        return [read_frame(sock, deadline=5) for sock in waiters]


def blocked_then_feed(port, waiter_cmd, feeder_cmds):
    return feed_waiters(port, [waiter_cmd], feeder_cmds)[0]


def run(port, stack):
    r = {}
    c = Conn(stack, port)
    require(c.cmd("FLUSHALL") == b"+OK\r\n", "FLUSHALL failed")

    # --- immediate (non-blocking) cases ---
    c.cmd("RPUSH", "l", "a", "b", "c")
    r["blpop_immediate"] = c.cmd("BLPOP", "l", "0.5")
    r["brpop_immediate"] = c.cmd("BRPOP", "l", "0.5")
    c.cmd("DEL", "l")
    # --- timeout (no data) ---
    r["blpop_timeout"] = c.cmd("BLPOP", "nope", "0.2")
    r["brpop_timeout"] = c.cmd("BRPOP", "nope", "0.2")
    r["blmove_timeout"] = c.cmd("BLMOVE", "nope", "dst", "LEFT", "RIGHT", "0.2")
    r["blmpop_timeout"] = c.cmd("BLMPOP", "0.2", "2", "n1", "n2", "LEFT")
    r["bzpopmin_timeout"] = c.cmd("BZPOPMIN", "nope", "0.2")
    r["bzmpop_timeout"] = c.cmd("BZMPOP", "0.2", "2", "n1", "n2", "MIN")
    # --- blocked then fed (single key) ---
    r["blpop_fed"] = blocked_then_feed(port, ("BLPOP", "bk", "2"), [("RPUSH", "bk", "X")])
    r["brpop_fed"] = blocked_then_feed(port, ("BRPOP", "bk2", "2"), [("RPUSH", "bk2", "Y", "Z")])
    # --- blocked then fed (multi key — first available key wins) ---
    r["blpop_multi"] = blocked_then_feed(
        port, ("BLPOP", "m1", "m2", "2"), [("RPUSH", "m2", "second")])
    # --- BLMOVE / BRPOPLPUSH blocked then fed ---
    r["blmove_fed"] = blocked_then_feed(
        port, ("BLMOVE", "src", "dst", "LEFT", "RIGHT", "2"), [("RPUSH", "src", "v1")])
    r["blmove_dst"] = c.cmd("LRANGE", "dst", "0", "-1")
    r["brpoplpush_fed"] = blocked_then_feed(
        port, ("BRPOPLPUSH", "src2", "dst2", "2"), [("RPUSH", "src2", "w1")])
    # --- BLMPOP blocked then fed ---
    r["blmpop_fed"] = blocked_then_feed(
        port, ("BLMPOP", "2", "2", "p1", "p2", "LEFT", "COUNT", "2"),
        [("RPUSH", "p2", "a", "b", "c")])
    # --- BZPOPMIN / BZPOPMAX blocked then fed ---
    r["bzpopmin_fed"] = blocked_then_feed(
        port, ("BZPOPMIN", "zk", "2"), [("ZADD", "zk", "5", "lo", "9", "hi")])
    r["bzpopmax_fed"] = blocked_then_feed(
        port, ("BZPOPMAX", "zk2", "2"), [("ZADD", "zk2", "5", "lo", "9", "hi")])
    # --- BZMPOP blocked then fed ---
    r["bzmpop_fed"] = blocked_then_feed(
        port, ("BZMPOP", "2", "2", "zp1", "zp2", "MIN", "COUNT", "2"),
        [("ZADD", "zp2", "1", "a", "2", "b", "3", "c")])
    # --- FIFO: two BLPOP waiters, one push wakes the FIRST only ---
    fifo = feed_waiters(port, [("BLPOP", "fk", "2")] * 2, [("RPUSH", "fk", "one")])
    r["fifo_first"] = fifo[0]
    r["fifo_second_timeout"] = fifo[1]
    # --- XREAD BLOCK then fed ---
    c.cmd("XADD", "strm", "1-1", "f", "v0")
    r["xread_block_fed"] = blocked_then_feed(
        port, ("XREAD", "BLOCK", "2000", "STREAMS", "strm", "$"),
        [("XADD", "strm", "2-2", "f", "v1")])
    r["xread_block_timeout"] = c.cmd("XREAD", "BLOCK", "150", "STREAMS", "strm", "$")
    # --- WATCH/MULTI/EXEC CAS: second conn modifies key -> EXEC aborts (nil) ---
    w = Conn(stack, port)
    w.cmd("SET", "cas", "1")
    w.cmd("WATCH", "cas")
    other = Conn(stack, port)
    other.cmd("SET", "cas", "2")
    w.cmd("MULTI")
    w.cmd("SET", "cas", "3")
    r["cas_aborted"] = w.cmd("EXEC")           # nil (watched key changed)
    r["cas_value_after"] = c.cmd("GET", "cas")  # "2"
    # --- WATCH then no modification -> EXEC succeeds ---
    w2 = Conn(stack, port)
    w2.cmd("SET", "cas2", "1")
    w2.cmd("WATCH", "cas2")
    w2.cmd("MULTI")
    w2.cmd("SET", "cas2", "9")
    r["cas_ok"] = w2.cmd("EXEC")               # [OK]
    r["cas_ok_value"] = c.cmd("GET", "cas2")    # "9"
    # --- WATCH key that expires -> EXEC aborts ---
    w3 = Conn(stack, port)
    w3.cmd("SET", "casx", "1", "PX", "50")
    w3.cmd("WATCH", "casx")
    time.sleep(0.12)  # let it expire
    w3.cmd("MULTI")
    w3.cmd("GET", "casx")
    r["cas_expired"] = w3.cmd("EXEC")          # redis: nil (expiry counts as touch)
    # --- UNWATCH clears the watch ---
    w4 = Conn(stack, port)
    w4.cmd("SET", "casu", "1")
    w4.cmd("WATCH", "casu")
    w4.cmd("UNWATCH")
    other2 = Conn(stack, port)
    other2.cmd("SET", "casu", "2")
    w4.cmd("MULTI")
    w4.cmd("SET", "casu", "3")
    r["cas_unwatch_ok"] = w4.cmd("EXEC")       # [OK] (unwatched)

    # --- blocking commands inside MULTI must QUEUE and run NON-blocking at EXEC ---
    # (WAIT/WAITAOF must not block the transaction; they return the immediate
    # count/error at EXEC time, never waiting out their timeout.)
    m = Conn(stack, port)
    m.cmd("MULTI")
    r["multi_wait_queued"] = m.cmd("WAIT", "1", "250")     # +QUEUED
    r["multi_wait_exec"] = m.cmd("EXEC")                   # [0] immediately
    m.cmd("MULTI")
    r["multi_wait0_queued"] = m.cmd("WAIT", "0", "250")
    r["multi_wait0_exec"] = m.cmd("EXEC")                  # [0]
    m.cmd("MULTI")
    r["multi_waitaof_queued"] = m.cmd("WAITAOF", "1", "0", "250")
    r["multi_waitaof_exec"] = m.cmd("EXEC")                # [error: numlocal w/o appendonly]
    m.cmd("MULTI")
    m.cmd("SET", "wk", "v")
    m.cmd("WAIT", "2", "250")
    r["multi_set_wait_exec"] = m.cmd("EXEC")               # [OK, 0]
    return r


def main():
    with pair.live_pair() as (fp, rp), ExitStack() as stack:
        o = run(rp, stack)
        f = run(fp, stack)
        require(len(o) == 35 and list(o) == list(f), "incomplete blocking/CAS comparison")
    diffs = 0
    for k in o:
        if o[k] != f.get(k):
            diffs += 1
            print(f"DIFF [{k}]")
            print(f"   oracle: {o[k]!r}")
            print(f"   fr    : {f.get(k)!r}")
    if diffs:
        print(f"\nFAIL: {diffs} blocking/CAS divergences")
        sys.exit(1)
    print(f"OK: {len(o)} blocking + WATCH/CAS cases byte-exact vs redis 7.2.4")


if __name__ == "__main__":
    main()
