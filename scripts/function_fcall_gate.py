#!/usr/bin/env python3
"""function_fcall_gate.py — FUNCTION / FCALL semantics parity vs redis 7.2.4.

Locks in the Lua function-library surface (frankenredis-u9ubo): FUNCTION LOAD
(shebang name parsing, REPLACE, register_function positional + table forms,
no-writes flag), FCALL / FCALL_RO dispatch and read-only enforcement, numkeys
validation, registration errors (missing register, duplicate function, bad
shebang), FUNCTION DELETE / FLUSH / LIST (per-library) / STATS.

FUNCTION LIST library *ordering* is intentionally NOT compared: redis stores
libraries in a hash table keyed by a per-process-randomized seed, so the order
varies across restarts (confirmed). The gate queries `FUNCTION LIST LIBRARYNAME`
per library (deterministic) instead.

Self-launches a clean fr + redis pair. Usage: [--bin FR] [--redis-bin REDIS]
"""
import re
import sys

from _live_pair import Connection, check_cases, live_pair


class Conn(Connection):
    def _l(self):
        while b"\r\n" not in self.b:
            d = self.s.recv(65536)
            if not d: raise OSError("closed")
            self.b += d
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
                data = self.s.recv(65536)
                if not data:
                    raise OSError("closed during bulk reply")
                self.b += data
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
        self.s.sendall(o)
        try: return self.rd()
        except Exception as e: return ("X", str(e))


READ_LIB = ("#!lua name=readlib\n"
            "redis.register_function('rget', function(keys, args) "
            "return redis.call('GET', keys[1]) end)")
WRITE_LIB = ("#!lua name=writelib\n"
             "redis.register_function('wset', function(keys, args) "
             "return redis.call('SET', keys[1], args[1]) end)")
NOWRITES_LIB = ("#!lua name=nwlib\n"
                "redis.register_function{function_name='nwget', "
                "callback=function(keys, args) return redis.call('GET', keys[1]) end, "
                "flags={'no-writes'}}")
LIB_NO_REGISTER = "#!lua name=bad1\nreturn 1"
LIB_NO_SHEBANG = "redis.register_function('x', function() return 1 end)"
LIB_DUP_FN = ("#!lua name=dup\n"
              "redis.register_function('d', function() return 1 end)\n"
              "redis.register_function('d', function() return 2 end)")


def _norm(v):
    if isinstance(v, tuple):
        t, x = v
        if t == "E":
            x = re.sub(r"user_function:\d+", "user_function:N", x)
            x = re.sub(r"f_[0-9a-f]{40}", "f_SHA", x)
            return (t, x)
        if t == "A":
            return (t, [_norm(e) for e in x] if x else x)
        return (t, x)
    return v


def steps(c):
    """Return a list of (label, normalized-result) for a deterministic run."""
    out = []
    def do(label, *cmd):
        out.append((label, _norm(c.cmd(*cmd))))
    c.cmd("FUNCTION", "FLUSH")
    c.cmd("SET", "foo", "barval")
    do("load read", "FUNCTION", "LOAD", READ_LIB)
    do("fcall read", "FCALL", "rget", "1", "foo")
    do("fcall_ro read", "FCALL_RO", "rget", "1", "foo")
    do("dup load (no REPLACE)", "FUNCTION", "LOAD", READ_LIB)
    do("replace load", "FUNCTION", "LOAD", "REPLACE", READ_LIB)
    do("load write", "FUNCTION", "LOAD", WRITE_LIB)
    do("fcall write", "FCALL", "wset", "1", "foo", "newv")
    do("get after write", "GET", "foo")
    do("fcall_ro on write fn", "FCALL_RO", "wset", "1", "foo", "x")   # read-only violation
    do("load no-writes", "FUNCTION", "LOAD", NOWRITES_LIB)
    do("fcall_ro no-writes", "FCALL_RO", "nwget", "1", "foo")
    do("load no register", "FUNCTION", "LOAD", LIB_NO_REGISTER)
    do("load no shebang", "FUNCTION", "LOAD", LIB_NO_SHEBANG)
    do("load dup fn name", "FUNCTION", "LOAD", LIB_DUP_FN)
    do("fcall missing fn", "FCALL", "nope", "0")
    do("fcall bad numkeys", "FCALL", "rget", "abc", "foo")
    do("fcall negative numkeys", "FCALL", "rget", "-1", "foo")
    do("fcall numkeys>args", "FCALL", "rget", "3", "foo")
    do("list readlib", "FUNCTION", "LIST", "LIBRARYNAME", "readlib")
    do("list writelib withcode", "FUNCTION", "LIST", "LIBRARYNAME", "writelib", "WITHCODE")
    do("list missing libname", "FUNCTION", "LIST", "LIBRARYNAME", "ghost")
    do("delete writelib", "FUNCTION", "DELETE", "writelib")
    do("delete missing", "FUNCTION", "DELETE", "ghost")
    do("fcall deleted", "FCALL", "wset", "1", "foo", "x")
    do("flush", "FUNCTION", "FLUSH")
    do("list after flush", "FUNCTION", "LIST")
    # Distinct results prevent a stale callable from hiding a rejected REPLACE.
    def library(header, value):
        return header + f"\nredis.register_function('answer', function() return {value} end)"

    do("seed replacement", "FUNCTION", "LOAD", library("#!lua name=foo", 41))
    do("old answer", "FCALL", "answer", 0)
    for label, header, value in [
        ("quoted", '#!lua name="foo"', 7),
        ("single quotes", "#!lua name='foo'", 8),
        ("escaped", r'#!Lua NaMe="f\x6fo"', 9),
        ("unterminated", '#!lua name="foo', 10),
        ("quoted suffix", '#!lua name="foo"bar', 11),
        ("duplicate", "#!lua name=foo NAME=foo", 12),
        ("empty engine", "#! name=foo", 13),
        ("absent name", "#!", 14),
        ("invalid name before engine", "#!python name=lib-bad", 15),
    ]:
        do(label, "FUNCTION", "LOAD", "REPLACE", library(header, value))
        do(label + " answer", "FCALL", "answer", 0)
        do(label + " code", "FUNCTION", "LIST", "LIBRARYNAME", "foo", "WITHCODE")
    dumped = c.cmd("FUNCTION", "DUMP")
    if dumped[0] != "B":
        raise RuntimeError(f"FUNCTION DUMP failed: {dumped!r}")
    do("flush before restore", "FUNCTION", "FLUSH")
    do("restore escaped", "FUNCTION", "RESTORE", dumped[1].encode("latin1"))
    do("restored answer", "FCALL", "answer", 0)
    do("restored code", "FUNCTION", "LIST", "WITHCODE")
    return out


def _diff_steps(fr_steps, redis_steps):
    """Return every missing, extra, or byte-different FUNCTION probe."""
    if not fr_steps and not redis_steps:
        return [("no comparisons", None, None)]
    diffs = []
    for index, (fr_step, redis_step) in enumerate(zip(fr_steps, redis_steps)):
        lf, vf = fr_step
        lr, vr = redis_step
        if lf != lr or vf != vr or vf[0] in ("X", "?"):
            diffs.append((f"{index}:{lf}/{lr}", vf, vr))
    if len(fr_steps) != len(redis_steps):
        longer_name, longer = (
            ("fr", fr_steps) if len(fr_steps) > len(redis_steps) else ("redis", redis_steps)
        )
        for label, value in longer[min(len(fr_steps), len(redis_steps)):]:
            diffs.append((f"{longer_name}-only:{label}", value, "<missing>"))
    return diffs


def _self_test():
    """The complete FUNCTION step comparator must catch planted bad replies."""
    base = [("load", ("S", "lib")), ("call", ("I", 1))]
    wrong = [("load", ("S", "lib")), ("call", ("I", 2))]
    if not _diff_steps(base, wrong):
        print("SELF-TEST FAIL: planted FCALL reply mismatch was accepted")
        return 1
    if not _diff_steps(base, base[:1]):
        print("SELF-TEST FAIL: missing trailing FUNCTION step was accepted")
        return 1
    broken = [("call", ("X", "closed"))]
    if not _diff_steps(broken, broken) or not _diff_steps([], []):
        print("SELF-TEST FAIL: absent or failed comparisons were accepted")
        return 1
    print("SELF-TEST PASS: FUNCTION/FCALL gate catches wrong and missing replies")
    return 0


def main():
    with live_pair() as (fp, rp), Conn.connect(fp) as candidate, Conn.connect(rp) as oracle:
        fsteps = steps(candidate)
        rsteps = steps(oracle)
        check_cases(range(59), range(len(fsteps)), range(len(rsteps)))

    diffs = _diff_steps(fsteps, rsteps)
    for label, a, b in diffs:
        print(f"  [DIFF] {label}\n    fr={a}\n    rd={b}")
    if diffs:
        print(f"FAIL — {len(diffs)} FUNCTION/FCALL divergence(s) vs redis 7.2.4")
        return 1
    print(f"PASS — FUNCTION/FCALL semantics parity vs redis 7.2.4 ({len(fsteps)} steps)")
    return 0


if __name__ == "__main__":
    sys.exit(_self_test() if sys.argv[1:] == ["--self-test"] else main())
