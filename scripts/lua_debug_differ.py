#!/usr/bin/env python3
"""Compare typed SCRIPT DEBUG sessions on private Redis 7.2.4 and FrankenRedis servers.

Run with --bin FR --redis-bin REDIS. No existing server or user script is touched.
Each case gets fresh sockets, fixed synthetic values and finite read deadlines.
"""

from contextlib import ExitStack, closing
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import time

import _live_pair as pair
from rc2_whole_system_qualification import RespClient, RespError, encode_resp, parse_info_map

OK = ("+", "OK")
PROGRAM = "local n = 4\nredis.call('set', 'key', n)\nreturn n"
WRITE_CASES = {
    "off": b"4", "isolated": None, "sync": b"4", "abort": b"4", "disconnect": b"4", "extended": b"4",
}
LIST_CONTENTS = ("*", [("$", b"v1"), ("$", b"v2")])
# Source, exact stop sequence, final integer. Redis's line hook follows
# executable instructions, including backward jumps and function entry.
STEPPING = {
    "while": ("local n = 0\nwhile n < 2 do n = n + 1 end\nreturn n", (1, 2, 2, 2, 3), 2),
    "numeric-for": ("local n = 0\nfor i = 1, 2 do n = n + 1 end\nreturn n", (1, 2, 2, 2, 3), 2),
    "repeat": ("local n = 0\nrepeat\n n = n + 1\nuntil n == 2\nreturn n", (1, 3, 4, 3, 4, 5), 2),
    "repeat-inline": ("local n = 0\nrepeat n = n + 1 until n == 2\nreturn n", (1, 2, 2, 3), 2),
    "repeat-return": ("repeat\n return 11\nuntil false", (2,), 11),
    "repeat-empty": ("repeat\nuntil true\nreturn 12", (3,), 12),
    "repeat-wrapped": ("local n = 0\nrepeat\n n = n + 1\nuntil\n n == 2\nreturn n", (1, 3, 5, 3, 5, 6), 2),
    "repeat-shared": ("local n = 0\nrepeat\n n = n + 1 until n == 2\nreturn n", (1, 3, 3, 4), 2),
    "function-entry": ("local function f() return 7 end; return f()", (1, 1), 7),
    "same-line": ("local a = 1; a = a + 1\nreturn a", (1, 2), 2),
    "console-return": ("local a = 10\nreturn a", (1, 2), 10),
}
CASES = ("off", "invalid", "pipeline", "digest", "first-stop", "inspect",
         "isolated", "sync", "abort", "breakpoint", "disconnect", "read-only",
         "extended", *STEPPING)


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
            run(c, "ordinary write", ["EVAL", PROGRAM, "0"], (":", 4))
            run(other, "write visibility", ["GET", "key"], ("$", b"4"))
            return
        if case == "digest":
            run(c, "digest", ["EVALSHA", "a" * 40, "0"],
                ("-", "ERR Please use EVAL instead of EVALSHA for debugging"))
        run(other, "unarmed peer", ["EVAL", "return 19", "0"], (":", 19))
        script = "return 7"
        final = (":", 7)
        stops = (1,)
        if case in STEPPING:
            script, stops, value = STEPPING[case]
            final = (":", value)
        elif case in ("sync", "isolated", "abort", "disconnect"):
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
        source = script.splitlines()
        first = run(c, "initial stop", [command, script, "0"], stop(stops[0], source[stops[0] - 1]))
        if first[0] != "*" or first == lines("<endsession>"):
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
        if case in STEPPING:
            if case == "console-return":
                run(c, "eval abs", ["eval", "math.abs(-11)"], lines("<retval> 11"))
                run(c, "eval log", ["eval", "math.log(1)"], lines("<retval> 0"))
                run(c, "eval tail call", ["eval", "return (function(n) return n + 5 end)(2)"],
                    lines("<retval> 7"))
            for i, line in enumerate(stops[1:], 2):
                reply = run(c, f"stop {i}", ["step"], stop(line, source[line - 1]))
                if reply[0] != "*" or reply == lines("<endsession>"):
                    return  # The missing stop is already a transcript failure.
        elif case == "inspect":
            run(c, "list", ["list"], lines("-> 1   local a = 'hi'", "   2   local n = 3",
                                            "   3   return n+1"))
            run(c, "bad breakpoint", ["b", "8"], lines("Wrong line number."))
            run(c, "set breakpoint", ["break", "3"], lines("   2   local n = 3", "  #3   return n+1"))
            run(c, "break", ["c"], stop(3, "return n+1", "break point", "->#"))
            run(c, "locals", ["print"], lines('<value> a = "hi"', "<value> n = 3"))
            run(c, "named local", ["p", "n"], lines("<value> 3"))
            run(c, "unknown local", ["p", "missing"], lines("No such variable."))
            run(c, "remove breakpoint", ["b", "-3"], lines("Breakpoint removed."))
        elif case in ("abort", "isolated"):
            run(c, "step", ["step"], stop(2, PROGRAM.splitlines()[1]))
            run(c, "print", ["p", "n"], lines("<value> 4"))
            run(c, "step over write", ["next"],
                lines("<redis> set key 4", '<reply> "+OK"', "* Stopped at 3, stop reason = step over",
                      "-> 3   return n"))
            if case == "isolated":
                run(c, "private write", ["redis", "GET", "key"],
                    lines("<redis> GET key", '<reply> "4"'))
            else:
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
        finish = "step" if case in STEPPING else "abort" if case == "abort" else "continue"
        if run(c, "end marker", [finish], lines("<endsession>")) != lines("<endsession>"):
            return  # A further stop here would block the final read.
        check("final result", c.read_reply, final)
        check("closed", lambda: bytes(c.buf) or c.sock.recv(1), b"")
        run(other, "write visibility", ["GET", "key"], ("$", WRITE_CASES.get(case)))
        if case == "extended":
            run(other, "list visibility", ["LRANGE", "l", "0", "-1"], LIST_CONTENTS)
        run(connect(), "next script", ["EVAL", "return 2", "0"], (":", 2))


def exercise_replicated(case, port, transcript, role, engine):
    with ExitStack() as stack:
        replica, follower = pair.start(
            stack, role, *engine, False, None, False,
            extra_args=("--replicaof", "127.0.0.1", str(port)))
        writer = stack.enter_context(closing(RespClient(port, timeout=4)))
        reader = stack.enter_context(closing(RespClient(follower, timeout=4)))
        deadline = time.monotonic() + 12
        while True:
            info = parse_info_map(reader.cmd_ok("INFO", "replication"))
            if (info.get("master_link_status") == "up" and info.get("master_port") == str(port)
                    and info.get("role") == "slave"):
                break
            if time.monotonic() >= deadline:
                raise TimeoutError("replica failed to follow the debugger primary")
            time.sleep(0.03)

        # A missing key after YES proves nothing if the replica never caught
        # up. Bracket the session with acknowledged writes on a separate socket.
        run = transcript.execute

        def verify_marker(phase, expected):
            run(writer, phase + " marker", ["SET", "marker", phase], OK)
            run(writer, phase + " ack", ["WAIT", "1", "2500"], (":", 1))
            run(reader, phase + " replica marker", ["GET", "marker"], ("$", phase.encode()))
            run(reader, phase + " replica key", ["GET", "key"], ("$", expected))

        verify_marker("before", None)
        exercise(case, port, transcript)
        verify_marker("after", WRITE_CASES[case])
        if case == "extended":
            run(reader, "replica list", ["LRANGE", "l", "0", "-1"], LIST_CONTENTS)
        if replica.poll() is not None:
            raise RuntimeError(f"replica exited {replica.returncode}")


def check_replay(case, transcript, role, engine, directory, args):
    with ExitStack() as stack:
        # A different DB filename prevents an incidental snapshot from
        # satisfying the AOF checks. No replica participates in this boot.
        proc, port = pair.start(stack, role, *engine, False, None, True, data_dir=directory,
                                extra_args=(*args, "--dbfilename", "unused.rdb"))
        with closing(RespClient(port, timeout=3)) as client:
            transcript.execute(client, "replayed marker", ["GET", "marker"], ("$", b"after"))
            transcript.execute(client, "replayed key", ["GET", "key"], ("$", WRITE_CASES[case]))
            if case == "extended":
                transcript.execute(client, "replayed list", ["LRANGE", "l", "0", "-1"], LIST_CONTENTS)
        if proc.poll() is not None:
            raise RuntimeError(f"replay process exited {proc.returncode}")


def encode(value):
    return json.dumps(value, default=lambda b: b.decode("ascii"), sort_keys=True)


def main():
    candidate, oracle = pair.binaries()
    failures = []
    for case in CASES:
        for role, engine in (("oracle", oracle), ("candidate", candidate)):
            transcript = Transcript()
            with ExitStack() as outer_stack:
                directory, args = None, ()
                if case in WRITE_CASES:
                    directory = Path(outer_stack.enter_context(
                        tempfile.TemporaryDirectory(prefix=f"ldb-{role}-{case}-")
                    ))
                    args = ("--dir", str(directory), "--appendonly", "yes", "--appendfsync", "always")
                    if role == "oracle":
                        args += ("--repl-diskless-sync-delay", "0")
                    else:
                        args += ("--save", "")
                with ExitStack() as stack:
                    proc, port = pair.start(stack, role, *engine, False, None, directory is not None,
                                            data_dir=directory, extra_args=args)
                    try:
                        if directory is None:
                            exercise(case, port, transcript)
                        else:
                            exercise_replicated(case, port, transcript, role, engine)
                    except (OSError, EOFError, ValueError, RuntimeError, RespError) as exc:
                        transcript.errors.append(f"{type(exc).__name__}: {exc}")
                    status = proc.poll()
                    if status is not None:
                        transcript.errors.append(f"server exited {status}")
                if not transcript.events:
                    transcript.errors.append("empty session")
                if status is None and directory is not None:
                    try:
                        check_replay(case, transcript, role, engine, directory, args)
                    except (OSError, EOFError, ValueError, RuntimeError, RespError) as exc:
                        transcript.errors.append(f"replay {type(exc).__name__}: {exc}")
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
