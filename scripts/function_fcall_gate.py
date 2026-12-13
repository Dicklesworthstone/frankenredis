#!/usr/bin/env python3
"""function_fcall_gate.py — FUNCTION / FCALL semantics parity vs redis 7.2.4.

Locks in the Lua function-library surface (frankenredis-u9ubo): FUNCTION LOAD
(shebang name parsing, quoted/escaped/mixed-case headers, REPLACE, failed
REPLACE preserving the prior callable, register_function positional + table
forms, no-writes flag), FCALL / FCALL_RO dispatch and read-only enforcement,
numkeys validation, registration errors, FUNCTION DUMP/RESTORE, DELETE/FLUSH/
LIST WITHCODE. Exercises both strict and hardened modes against Redis 7.2.4
and optionally emits redacted TEST_LOG_SCHEMA_V1 (`fr_testlog_v1`) records.

Self-launches clean fr + redis pairs.
Usage: [--bin FR] [--redis-bin REDIS] [--log-jsonl PATH] [--self-test]
"""
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import time

from _live_pair import Connection, binaries, check_cases, start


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


def _git_revision():
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True, stderr=subprocess.DEVNULL, timeout=3,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def _digest_obj(obj):
    return hashlib.sha256(json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")).hexdigest()


def _parse_extra_args(argv):
    log_jsonl = None
    remaining = []
    i = 0
    while i < len(argv):
        if argv[i] == "--log-jsonl" and i + 1 < len(argv):
            log_jsonl = Path(argv[i + 1])
            i += 2
        elif argv[i].startswith("--log-jsonl="):
            log_jsonl = Path(argv[i].split("=", 1)[1])
            i += 1
        else:
            remaining.append(argv[i])
            i += 1
    return log_jsonl, remaining


def _self_test():
    """The complete FUNCTION step comparator must catch planted bad replies."""
    base = [("load", ("S", "lib")), ("call", ("I", 1)), ("replace_answer", ("I", 7))]
    wrong = [("load", ("S", "lib")), ("call", ("I", 2)), ("replace_answer", ("I", 7))]
    stale_replace = [("load", ("S", "lib")), ("call", ("I", 1)), ("replace_answer", ("I", 41))]
    if not _diff_steps(base, wrong):
        print("SELF-TEST FAIL: planted FCALL reply mismatch was accepted")
        return 1
    if not _diff_steps(base, stale_replace):
        print("SELF-TEST FAIL: planted stale REPLACE return value was accepted")
        return 1
    if not _diff_steps(base, base[:1]):
        print("SELF-TEST FAIL: missing trailing FUNCTION step was accepted")
        return 1
    broken = [("call", ("X", "closed"))]
    if not _diff_steps(broken, broken) or not _diff_steps([], []):
        print("SELF-TEST FAIL: absent or failed comparisons were accepted")
        return 1
    print("SELF-TEST PASS: FUNCTION/FCALL gate catches wrong, stale-REPLACE, and missing replies")
    return 0


def main():
    log_jsonl, passthrough = _parse_extra_args(sys.argv[1:])
    try:
        candidate, oracle = binaries(passthrough)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    revision = _git_revision()
    records = []
    all_diffs = []
    total_steps = 0

    for mode in ("strict", "hardened"):
        t0 = time.monotonic()
        with ExitStack() as stack:
            fp_proc, fp = start(stack, "candidate", *candidate, False, None, False,
                                extra_args=("--mode", mode))
            rp_proc, rp = start(stack, "oracle", *oracle, False, None, False)
            with Conn.connect(fp) as cand_conn, Conn.connect(rp) as orac_conn:
                fsteps = steps(cand_conn)
                rsteps = steps(orac_conn)
            for role, proc in (("candidate", fp_proc), ("oracle", rp_proc)):
                if proc.poll() is not None:
                    raise RuntimeError(f"{role} exited early in {mode} mode ({proc.returncode})")
        if mode == "strict":
            check_cases(range(59), range(len(fsteps)), range(len(rsteps)))
        else:
            if len(fsteps) != 59 or len(rsteps) != 59:
                raise RuntimeError(f"unexpected step count in {mode} mode: {len(fsteps)} vs {len(rsteps)}")
        diffs = _diff_steps(fsteps, rsteps)
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        total_steps += len(fsteps)
        for label, a, b in diffs:
            all_diffs.append((f"{mode}:{label}", a, b))
        records.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": datetime.now(timezone.utc).isoformat(),
            "suite_id": "function_fcall_gate",
            "test_or_scenario_id": f"function_fcall_{mode}",
            "mode": mode,
            "seed": 0,
            "revision": revision,
            "candidate_sha256": candidate[1],
            "oracle_sha256": oracle[1],
            "input_digest": _digest_obj([label for label, _ in rsteps]),
            "expected_digest": _digest_obj(rsteps),
            "actual_digest": _digest_obj(fsteps),
            "state_before": {"libraries": 0, "keys": 0},
            "state_after": {"steps": len(fsteps), "diffs": len(diffs)},
            "duration_ms": elapsed_ms,
            "outcome": "pass" if not diffs else "fail",
            "reason_code": "parity_ok" if not diffs else "function_divergence",
            "exit_code": 0 if not diffs else 1,
            "replay_cmd": (
                f"python3 scripts/function_fcall_gate.py --bin <candidate-bin> "
                f"--redis-bin <redis-7.2.4-bin> --fr-sha256 {candidate[1]} "
                f"--redis-sha256 {oracle[1]}"
            ),
            "artifact_refs": ["<log-jsonl>"] if log_jsonl is not None else [],
        })

    # Deliberately failing control (verifies comparator rejects stale REPLACE answer 41 vs 7).
    control_diffs = _diff_steps([("quoted answer", ("I", 41))], [("quoted answer", ("I", 7))])
    control_ok = len(control_diffs) == 1
    records.append({
        "schema_version": "fr_testlog_v1",
        "ts_utc": datetime.now(timezone.utc).isoformat(),
        "suite_id": "function_fcall_gate",
        "test_or_scenario_id": "planted_stale_replace_control",
        "mode": "strict",
        "seed": 0,
        "revision": revision,
        "candidate_sha256": candidate[1],
        "oracle_sha256": oracle[1],
        "input_digest": _digest_obj(["quoted answer"]),
        "expected_digest": _digest_obj([("quoted answer", ("I", 7))]),
        "actual_digest": _digest_obj([("quoted answer", ("I", 41))]),
        "state_before": {"expected_failure": True},
        "state_after": {"detected_diffs": len(control_diffs)},
        "duration_ms": 0,
        "outcome": "pass" if control_ok else "fail",
        "reason_code": "planted_control_caught" if control_ok else "planted_control_missed",
        "exit_code": 0 if control_ok else 1,
        "replay_cmd": "python3 scripts/function_fcall_gate.py --self-test",
        "artifact_refs": ["<log-jsonl>"] if log_jsonl is not None else [],
    })
    if not control_ok:
        all_diffs.append(("planted_control", control_diffs, "expected 1 diff"))

    if log_jsonl is not None:
        log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        with log_jsonl.open("w", encoding="utf-8") as fh:
            for rec in records:
                fh.write(json.dumps(rec, separators=(",", ":")) + "\n")

    for label, a, b in all_diffs:
        print(f"  [DIFF] {label}\n    fr={a}\n    rd={b}")
    if all_diffs:
        print(f"FAIL — {len(all_diffs)} FUNCTION/FCALL divergence(s) vs redis 7.2.4")
        return 1
    print(f"PASS — FUNCTION/FCALL semantics parity vs redis 7.2.4 ({total_steps} steps across strict+hardened)")
    return 0


if __name__ == "__main__":
    sys.exit(_self_test() if sys.argv[1:] == ["--self-test"] else main())
