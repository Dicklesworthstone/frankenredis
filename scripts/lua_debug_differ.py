#!/usr/bin/env python3
"""Compare typed SCRIPT DEBUG sessions on private Redis 7.2.4 and FrankenRedis servers.

Run with --bin FR --redis-bin REDIS. No existing server or user script is touched.
Each case gets fresh sockets, fixed synthetic values and finite read deadlines.
"""

from contextlib import ExitStack, closing
import hashlib
import json
import sys
import time

import _live_pair as pair
from rc2_whole_system_qualification import RespClient, encode_resp

OK = ("+", "OK")
PROGRAM = "local n = 4\nredis.call('set', 'key', n)\nreturn n"
CASES = ("off", "invalid", "pipeline", "digest", "first-stop", "inspect",
         "isolated", "sync", "abort", "breakpoint", "disconnect", "read-only",
         "extended")


def lines(*values):
    return "*", [("+", s) for s in values]


def stop(number, source, reason="step over", prefix="-> "):
    return lines(f"* Stopped at {number}, stop reason = {reason}", f"{prefix}{number:<3} {source}")


class Transcript:
    def __init__(self):
        self.events = []
        self.errors = []

    def observe(self, action, fn, expected):
        before = time.monotonic_ns()
        actual = fn()
        elapsed = (time.monotonic_ns() - before) // 1000
        self.events.append(dict(action=action, expected=expected, observed=actual, us=elapsed))
        if actual != expected:
            self.errors.append(action)
        return actual

    def execute(self, client, action, parts, expected):
        return self.observe(action, lambda: client.cmd(*parts), expected)


def exercise(case, port, transcript):
    with ExitStack() as stack:
        def connect():
            return stack.enter_context(closing(RespClient(port, timeout=3)))

        c = connect()
        other = connect()
        run = transcript.execute
        check = transcript.observe
        mode = "YES" if case == "isolated" else "SYNC"
        if case == "pipeline":
            c.sock.sendall(encode_resp("PING") + encode_resp("SCRIPT", "DEBUG", "SYNC"))
            check("preceding reply", c.read_reply, ("+", "PONG"))
            check("pipeline", c.read_reply, ("-", "ERR SCRIPT DEBUG must be called outside a pipeline"))
            run(c, "unarmed", ["EVAL", "return 7", "0"], (":", 7))
            return
        if case == "invalid":
            run(c, "invalid mode", ["SCRIPT", "DEBUG", "bad"], ("-", "ERR Use SCRIPT DEBUG YES/SYNC/NO"))
            run(c, "unarmed", ["EVAL", "return 7", "0"], (":", 7))
            return
        run(c, "arm", ["SCRIPT", "DEBUG", mode], OK)
        if case == "off":
            run(c, "disarm", ["SCRIPT", "DEBUG", "NO"], OK)
            run(c, "normal result", ["EVAL", "return 7", "0"], (":", 7))
            run(c, "connection stays open", ["PING"], ("+", "PONG"))
            return
        if case == "digest":
            run(c, "digest", ["EVALSHA", "a" * 40, "0"],
                ("-", "ERR Please use EVAL instead of EVALSHA for debugging"))
        run(other, "unarmed peer", ["EVAL", "return 19", "0"], (":", 19))
        script = "return 7"
        final = (":", 7)
        if case in ("sync", "isolated", "abort", "disconnect"):
            script = PROGRAM
            final = (":", 4)
        elif case == "inspect":
            script = "local a = 'hi'\nlocal n = 3\nreturn n+1"
            final = (":", 4)
        elif case == "breakpoint":
            script = "redis.debug('hi', 3)\nredis.breakpoint()\nreturn 2"
            final = (":", 2)
        elif case == "extended":
            script = (
                "local t = {a = 1}\n"
                "local r = redis.call('rpush', 'l', 'v1', 'v2')\n"
                "local arr = redis.call('lrange', 'l', 0, -1)\n"
                "return r"
            )
            final = (":", 2)
        command = "EVAL_RO" if case == "read-only" else "EVAL"
        first = run(c, "initial stop", [command, script, "0"], stop(1, script.splitlines()[0]))
        if first[0] != "*":
            # Never send debugger verbs to an ordinary command processor.
            # Still measure any externally visible effect of the premature reply.
            run(other, "premature write", ["GET", "key"], ("$", None))
            return
        if case == "disconnect":
            c.close()
            # Redis continues a synchronous script on EOF. Probe the other
            # socket until the write is visible, bounded even if no write occurs.
            def after_eof():
                deadline = time.monotonic() + 2
                while True:
                    answer = other.cmd("GET", "key")
                    if answer != ("$", None) or time.monotonic() >= deadline:
                        return answer
                    time.sleep(0.01)
            check("disconnect effect", after_eof, ("$", b"4"))
            run(other, "next script", ["EVAL", "return 2", "0"], (":", 2))
            return
        if case == "inspect":
            run(c, "list", ["list"], lines("-> 1   local a = 'hi'", "   2   local n = 3",
                                            "   3   return n+1"))
            run(c, "bad breakpoint", ["b", "8"], lines("Wrong line number."))
            run(c, "set breakpoint", ["break", "3"], lines("   2   local n = 3", "  #3   return n+1"))
            run(c, "break", ["c"], stop(3, "return n+1", "break point", "->#"))
            run(c, "locals", ["print"], lines('<value> a = "hi"', "<value> n = 3"))
            run(c, "named local", ["p", "n"], lines("<value> 3"))
            run(c, "unknown local", ["p", "missing"], lines("No such variable."))
            run(c, "remove breakpoint", ["b", "-3"], lines("Breakpoint removed."))
        elif case == "abort":
            run(c, "step", ["step"], stop(2, PROGRAM.splitlines()[1]))
            run(c, "print", ["p", "n"], lines("<value> 4"))
            run(c, "step over write", ["next"],
                lines("<redis> set key 4", '<reply> "+OK"', "* Stopped at 3, stop reason = step over",
                      "-> 3   return n"))
            digest = hashlib.sha1(script.encode(), usedforsecurity=False).hexdigest()
            final = ("-", f"ERR script aborted for user request script: {digest}, on @user_script:3.")
        elif case == "breakpoint":
            run(c, "Lua breakpoint", ["continue"],
                lines('<debug> line 1: "hi", 3', "* Stopped at 3, stop reason = redis.breakpoint() called",
                      "-> 3   return 2"))
        elif case == "extended":
            check("help header and count", lambda: (lambda r: (r[0], len(r[1]), r[1][0]))(c.cmd("help")),
                  ("*", 30, ("+", "Redis Lua debugger help:")))
            run(c, "maxlen default", ["maxlen"], lines("<value> replies are truncated at 256 bytes."))
            run(c, "maxlen clamp", ["m", "20"], lines("<value> replies are truncated at 60 bytes."))
            run(c, "maxlen unlimited", ["maxlen", "0"], lines("<value> replies are unlimited."))
            run(c, "eval expr", ["e", "2 + 3"], lines("<retval> 5"))
            run(c, "redis ping", ["r", "PING"], lines("<redis> PING", '<reply> "+PONG"'))
            run(c, "redis set", ["redis", "SET", "key", "4"], lines("<redis> SET key 4", '<reply> "+OK"'))
            run(c, "step to rpush", ["s"], stop(2, script.splitlines()[1]))
            run(c, "print hash table", ["p", "t"], lines('<value> {["a"]=1}'))
            run(c, "step rpush", ["s"],
                lines("<redis> rpush l v1 v2", "<reply> 2",
                      "* Stopped at 3, stop reason = step over", f"-> 3   {script.splitlines()[2]}"))
            run(c, "step lrange aggregate", ["s"],
                lines("<redis> lrange l 0 -1", '<reply> ["v1","v2"]',
                      "* Stopped at 4, stop reason = step over", f"-> 4   {script.splitlines()[3]}"))
            run(c, "trace", ["t"], lines("In top level:", f"-> 4   {script.splitlines()[3]}"))
        run(c, "end marker", ["abort" if case == "abort" else "continue"], lines("<endsession>"))
        check("final result", c.read_reply, final)
        check("closed", lambda: bytes(c.buf) or c.sock.recv(1), b"")
        expected = b"4" if case in ("sync", "abort", "extended") else None
        run(other, "write visibility", ["GET", "key"], ("$", expected))
        run(connect(), "next script", ["EVAL", "return 2", "0"], (":", 2))


def encode(value):
    return json.dumps(value, default=lambda b: b.decode("ascii"), sort_keys=True)


def main():
    candidate, oracle = pair.binaries()
    failures = []
    for case in CASES:
        for role, engine in (("oracle", oracle), ("candidate", candidate)):
            transcript = Transcript()
            with ExitStack() as stack:
                proc, port = pair.start(stack, role, *engine, False, None, False)
                try:
                    exercise(case, port, transcript)
                except (OSError, EOFError, ValueError, RuntimeError) as exc:
                    transcript.errors.append(f"{type(exc).__name__}: {exc}")
                status = proc.poll()
                if status is not None:
                    transcript.errors.append(f"server exited {status}")
                if not transcript.events:
                    transcript.errors.append("empty session")
                if transcript.errors:
                    failures.append(f"{role}/{case}")
                frames = [(e["action"], e["observed"]) for e in transcript.events]
                print(encode(dict(case=case, role=role, pid=proc.pid, sha256=engine[1],
                                  status="running" if status is None else status,
                                  transcript_sha256=hashlib.sha256(encode(frames).encode()).hexdigest(),
                                  events=transcript.events, failures=transcript.errors)), flush=True)
    if failures:
        raise SystemExit("FAIL: " + ", ".join(failures))
    print(f"PASS: {len(CASES)} interactive and control cases per executable")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError) as error:
        sys.exit(f"FAIL: {error}")
