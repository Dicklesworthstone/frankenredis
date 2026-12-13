#!/usr/bin/env python3
"""active_expire_reaping_gate.py — active expiration reaps volatile keys without
access, matching redis 7.2.4. Guards frankenredis-bk7pi (092bd0453).

bk7pi added an O(1) fast-exit to run_active_expire_cycle when
store.count_expiring_keys() == 0, to skip the per-command cycle (and its clock
reads) on no-TTL workloads. The correctness-critical risk is a desync of that
counter: if it ever read 0 while volatile keys still need reaping, the fast-exit
would skip them and expired keys would LEAK (survive past their TTL without being
actively reaped). This gate seeds a mix of volatile (short-TTL) and persistent
keys, waits WITHOUT touching them (so only the active-expire cycle can remove
them — never lazy-on-access), and asserts fr reaps exactly the volatile keys, the
same as redis. It also checks the no-volatile-keys steady state.

Self-launches a clean fr + redis pair. Usage: [--bin FR] [--redis-bin REDIS]
"""
import sys
import time

from _live_pair import Connection, check_cases, live_pair, receive


class Conn(Connection):
    def _l(self):
        while b"\r\n" not in self.b:
            self.b += receive(self.s, 65536)
        line, self.b = self.b.split(b"\r\n", 1); return line
    def rd(self):
        line = self._l(); t, r = line[:1], line[1:]
        if t in (b"+", b"-"): return r.decode("latin1")
        if t == b":": return int(r)
        if t == b"$":
            n = int(r)
            if n < 0: return None
            while len(self.b) < n + 2:
                self.b += receive(self.s, 65536)
            if self.b[n:n+2] != b"\r\n":
                raise OSError("invalid bulk reply terminator")
            d, self.b = self.b[:n], self.b[n+2:]; return d.decode("latin1")
        if t == b"*":
            n = int(r)
            return None if n < 0 else [self.rd() for _ in range(n)]
        return line.decode("latin1")
    def cmd(self, *a):
        o = b"*%d\r\n" % len(a)
        for x in a:
            x = x if isinstance(x, bytes) else str(x).encode()
            o += b"$%d\r\n%s\r\n" % (len(x), x)
        self.s.sendall(o); return self.rd()


def scenario(c):
    """Measure DB size and persistent keys without accessing volatile keys."""
    c.cmd("FLUSHALL")
    # 200 volatile keys @ 120ms, 50 persistent keys.
    for i in range(200):
        c.cmd("SET", f"vol:{i}", "x", "PX", "120")
    for i in range(50):
        c.cmd("SET", f"perm:{i}", "x")
    before = c.cmd("DBSIZE")
    # Drive the event loop with PINGs on a SEPARATE concern (no access to vol/perm
    # keys) while the active-expire cycle runs. Wait well past the TTL.
    deadline = time.monotonic() + 2.0
    while time.monotonic() < deadline:
        c.cmd("PING")
        time.sleep(0.02)
    after = c.cmd("DBSIZE")
    # Confirm persistent keys are all still present (without expiring them).
    perm_present = sum(1 for i in range(50) if c.cmd("EXISTS", f"perm:{i}") == 1)
    return {"before": before, "after": after, "persistent": perm_present}


def main():
    with live_pair() as (fp, rp):
        with Conn.connect(fp) as fc:
            candidate = scenario(fc)
        with Conn.connect(rp) as rc:
            oracle = scenario(rc)
        check_cases(("before", "after", "persistent"), candidate, oracle)
    f_before, f_after, f_perm = candidate.values()
    r_before, r_after, r_perm = oracle.values()

    fails = []
    # Both must have started with 250 keys.
    if f_before != 250 or r_before != 250:
        fails.append(f"seed mismatch: fr_before={f_before} rd_before={r_before}")
    # After active reaping, only the 50 persistent keys remain — on BOTH.
    if f_after != r_after:
        fails.append(f"post-reap DBSIZE diverges: fr={f_after} rd={r_after}")
    if f_after != 50:
        fails.append(f"fr did not actively reap to 50 (got {f_after}) — possible "
                     f"count_expiring_keys desync / fast-exit leak (bk7pi)")
    if f_perm != 50 or r_perm != 50:
        fails.append(f"persistent keys disappeared: fr={f_perm} rd={r_perm}")

    for m in fails:
        print(f"  [FAIL] {m}")
    if fails:
        print(f"FAIL — active-expire reaping diverges from redis 7.2.4")
        return 1
    print("PASS — active expiration reaps volatile keys without access "
          f"(fr {f_before}->{f_after}, 50 persistent intact), matching redis 7.2.4")
    return 0


if __name__ == "__main__":
    sys.exit(main())
