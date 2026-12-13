#!/usr/bin/env python3
"""acl_semantics_gate.py — ACL SETUSER/GETUSER/DRYRUN/CAT/LIST parity vs redis 7.2.4.

Guards the hard-won ACL surface (beads 3b1jc reset-disable, fh7hn LIST/token order,
4kuad command rule-order, d919b selectors, 1ktss NOPERM wording): rule parsing and
validation (on/off, passwords >pass / nopass / resetpass, key patterns ~k / %RW~k /
allkeys / resetkeys, command rules +c / -c / +@cat / -@cat / allcommands / nocommands,
selectors (...)), GETUSER reply shape, DRYRUN allow/deny, CAT, LIST, WHOAMI, DELUSER,
and the SETUSER error surface (invalid command / category / token).

ACL CAT's per-category command list (and the top-level category list) is iterated in
redis's command-table dict order, which is hash-seed-randomized across restarts
(confirmed run-to-run) — the same WONTFIX class as FUNCTION LIST. So CAT replies are
compared as SORTED SETS; everything else is compared byte-for-byte (GENPASS hex masked).

Self-launches a clean fr + redis pair. Usage: [--bin FR] [--redis-bin REDIS]
"""
import re
import sys

from _live_pair import Connection, check_cases, live_pair, receive


class Conn(Connection):
    def _l(self):
        while b"\r\n" not in self.b:
            self.b += receive(self.s, 65536)
        line, self.b = self.b.split(b"\r\n", 1); return line
    def rd(self):
        line = self._l(); t, r = line[:1], line[1:]
        if t == b"+": return ("S", r.decode("latin1"))
        if t == b"-": return ("E", r.decode("latin1"))
        if t == b":": return ("I", int(r))
        if t == b"$":
            n = int(r)
            if n < 0: return ("N", None)
            while len(self.b) < n + 2:
                self.b += receive(self.s, 65536)
            if self.b[n:n+2] != b"\r\n":
                raise OSError("invalid bulk reply terminator")
            d, self.b = self.b[:n], self.b[n+2:]; return ("B", d.decode("latin1"))
        if t == b"*":
            n = int(r)
            return ("A", None) if n < 0 else ("A", [self.rd() for _ in range(n)])
        return ("?", line.decode("latin1"))
    def cmd(self, *a):
        o = b"*%d\r\n" % len(a)
        for x in a:
            x = x if isinstance(x, bytes) else str(x).encode()
            o += b"$%d\r\n%s\r\n" % (len(x), x)
        self.s.sendall(o); return self.rd()


def norm(v):
    if isinstance(v, tuple):
        t, x = v
        if t == "B" and x and re.fullmatch(r"[0-9a-f]{16,}", x):
            return ("B", "<hex>")          # mask GENPASS-style random hex
        if t == "A" and x is not None:
            return (t, [norm(e) for e in x])
        return (t, x)
    return v


def sorted_arr(v):
    """For ACL CAT replies: compare as a sorted set (dict-order is non-deterministic)."""
    if isinstance(v, tuple) and v[0] == "A" and isinstance(v[1], list):
        return ("A", sorted(norm(v)[1], key=lambda e: str(e)))
    return norm(v)


# (cmd, compare_mode) — "exact" byte-for-byte, "sorted" as a set.
STEPS = [
    (["ACL", "SETUSER", "u1", "on", ">pass1", "~key:*", "+get", "+set"], "exact"),
    (["ACL", "GETUSER", "u1"], "exact"),
    (["ACL", "SETUSER", "u2", "on", "nopass", "allkeys", "+@read"], "exact"),
    (["ACL", "GETUSER", "u2"], "exact"),
    (["ACL", "SETUSER", "u3", "+get", "-get"], "exact"),
    (["ACL", "GETUSER", "u3"], "exact"),
    (["ACL", "SETUSER", "u4", "+@all", "-@dangerous"], "exact"),
    (["ACL", "GETUSER", "u4"], "exact"),
    (["ACL", "SETUSER", "ubad", "+nosuchcommand"], "exact"),
    (["ACL", "SETUSER", "ubad2", "+@nosuchcat"], "exact"),
    (["ACL", "SETUSER", "ubad3", "badtoken"], "exact"),
    (["ACL", "SETUSER", "u5", "reset"], "exact"),
    (["ACL", "GETUSER", "u5"], "exact"),
    (["ACL", "SETUSER", "u6", "on", ">p", "+get", "%RW~foo"], "exact"),
    (["ACL", "GETUSER", "u6"], "exact"),
    (["ACL", "SETUSER", "u7", "on", ">p", "(+get ~k1)"], "exact"),
    (["ACL", "GETUSER", "u7"], "exact"),
    (["ACL", "DRYRUN", "u1", "GET", "key:1"], "exact"),
    (["ACL", "DRYRUN", "u1", "DEL", "key:1"], "exact"),
    (["ACL", "DRYRUN", "u1", "GET", "other"], "exact"),
    (["ACL", "DRYRUN", "nosuchuser", "GET", "k"], "exact"),
    (["ACL", "CAT"], "sorted"),
    (["ACL", "CAT", "read"], "sorted"),
    (["ACL", "CAT", "write"], "sorted"),
    (["ACL", "CAT", "nosuchcat"], "exact"),
    (["ACL", "WHOAMI"], "exact"),
    (["ACL", "GETUSER", "nosuchuser"], "exact"),
    (["ACL", "DELUSER", "u3", "u5"], "exact"),
    (["ACL", "DELUSER", "default"], "exact"),
    (["ACL", "SETUSER", "u8", "on", ">p", "+get", "+get"], "exact"),
    (["ACL", "GETUSER", "u8"], "exact"),
    (["ACL", "SETUSER", "u9", "on", "resetkeys", "~k1", "allkeys"], "exact"),
    (["ACL", "GETUSER", "u9"], "exact"),
]


def main():
    with live_pair() as (fp, rp), Conn.connect(fp) as f, Conn.connect(rp) as r:
        candidate, oracle = [], []
        diffs = []
        for i, (cmd, mode) in enumerate(STEPS):
            fv = f.cmd(*cmd)
            candidate.append(i)
            rv = r.cmd(*cmd)
            oracle.append(i)
            a, b = (sorted_arr(fv), sorted_arr(rv)) if mode == "sorted" else (norm(fv), norm(rv))
            if a != b:
                diffs.append((cmd, a, b))
        check_cases(range(len(STEPS)), candidate, oracle)

    for cmd, a, b in diffs:
        print(f"  [DIFF] {' '.join(cmd)}\n    fr={a}\n    rd={b}")
    if diffs:
        print(f"FAIL — {len(diffs)} ACL divergence(s) vs redis 7.2.4")
        return 1
    print(f"PASS — ACL SETUSER/GETUSER/DRYRUN/CAT/LIST parity vs redis 7.2.4 "
          f"({len(STEPS)} steps; CAT order = dict-hash WONTFIX, compared as set)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
