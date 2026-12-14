#!/usr/bin/env python3
"""Differential gate: RESP3 client-side-caching invalidation lifecycle, vs redis 7.2.4.

CLIENT TRACKING fires an `invalidate` push when a tracked key is mutated, deleted,
overwritten, has its TTL changed, OR EXPIRES. The existing tracking probes cover
direct mutation but NOT the expiry->invalidation path — which the volatile-only
expiry side-dict refactor (uhthd / isa2w) reworked: key removal on expiry now goes
through a different code path that must still signal the tracking table. This gate
pins the whole lifecycle, with the lazy-expire case as the headline.

For each scenario a RESP3 tracking client A registers interest in a key (GET), a
second client B (or A) performs the event, and we assert the exact set of keys A
is told to invalidate matches redis. All events are DETERMINISTIC (lazy expiry is
forced by an explicit access after a generous wait — no reliance on the active
cycle's timer). A background reader thread captures every push so an invalidation
interleaved with a command reply is never lost.

Usage: tracking_invalidation_lifecycle_gate.py <oracle_port> <fr_port>  Exit 0=parity,1=diverge.
       tracking_invalidation_lifecycle_gate.py --eviction --bin FR --redis-bin REDIS
The pressure cases own fresh processes, since changing maxmemory on shared
ports could evict unrelated keys. They compare ordered frames through a barrier.
The replicated cases require the opposite engine to see the victim before
pressure and the correct key set after the primary acknowledges replication.
"""
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import re
import shlex
import socket
import subprocess
import sys
import tempfile
import threading
import time

import _live_pair as pair
from _respread import conn, encode_command, frame_len
from replication_cross_compat_gate import wait_link_up

def send(s, *a):
    b=b"*%d\r\n"%len(a)
    for x in a:
        x=x if isinstance(x,bytes) else str(x).encode(); b+=b"$%d\r\n%s\r\n"%(len(x),x)
    s.sendall(b)

class Reader(threading.Thread):
    def __init__(s, sock):
        super().__init__(daemon=True); s.sock=sock; s.buf=b""; s.alive=True; s.sock.settimeout(0.15)
    def run(s):
        while s.alive:
            try: d=s.sock.recv(65536)
            except socket.timeout: continue
            except OSError: break
            if not d: break
            s.buf+=d
    def stop(s): s.alive=False

def inv_keys(buf):
    """Extract every invalidated key from RESP3 invalidate pushes in buf (sorted,
    deduped). A null array (FLUSHALL/FLUSHDB) is reported as the token __FLUSH__."""
    out=set()
    for m in re.finditer(rb">2\r\n\$10\r\ninvalidate\r\n(\*-?\d+\r\n(?:\$\d+\r\n[^\r]*\r\n)*)", buf):
        body=m.group(1)
        if body.startswith(b"*-1"): out.add("__FLUSH__"); continue
        for km in re.finditer(rb"\$\d+\r\n([^\r]*)\r\n", body):
            out.add(km.group(1).decode("latin1"))
    return sorted(out)

div=0
def scenario(label, port_pair, body):
    """body(A, B, mark) -> list of invalidated keys captured after `mark`."""
    global div
    res={}
    for port, who in port_pair:
        with conn(port) as A, conn(port) as B:
            rd=Reader(A); rd.start()
            try:
                send(A,"HELLO","3"); time.sleep(0.15)
                send(A,"FLUSHALL"); time.sleep(0.1)
                send(A,"CLIENT","TRACKING","ON"); time.sleep(0.1)
                res[who]=body(A, B, rd)
            finally:
                rd.stop()
                rd.join(timeout=1)
    if res["oracle"]!=res["fr"]:
        div+=1
        print(f"DIVERGE {label}\n  oracle invalidated: {res['oracle']}\n  fr     invalidated: {res['fr']}")

def lifecycle(op, fp):
    pair=[(op,"oracle"),(fp,"fr")]

    def track(A, key="tk", val="v"):
        send(A,"SET",key,val); time.sleep(0.08)
        send(A,"GET",key); time.sleep(0.08)

    # 1) tracked key DELeted by another client
    def s_del(A,B,rd):
        track(A); mark=len(rd.buf)
        send(B,"DEL","tk"); time.sleep(0.25)
        return inv_keys(rd.buf[mark:])
    scenario("del", pair, s_del)

    # 2) tracked key overwritten (SET) by another client
    def s_set(A,B,rd):
        track(A); mark=len(rd.buf)
        send(B,"SET","tk","other"); time.sleep(0.25)
        return inv_keys(rd.buf[mark:])
    scenario("overwrite", pair, s_set)

    # 3) tracked key gets a TTL (PEXPIRE = modification)
    def s_pexpire(A,B,rd):
        track(A); mark=len(rd.buf)
        send(A,"PEXPIRE","tk","100000"); time.sleep(0.25)
        return inv_keys(rd.buf[mark:])
    scenario("pexpire-modify", pair, s_pexpire)

    # 4) HEADLINE: tracked key LAZILY EXPIRES (forced by B's access post-TTL)
    def s_lazy(A,B,rd):
        send(A,"SET","tk","v","PX","200"); time.sleep(0.08)
        send(A,"GET","tk"); time.sleep(0.08)        # track the live key
        mark=len(rd.buf)
        time.sleep(0.5)                              # well past the 200ms TTL
        send(B,"GET","tk"); time.sleep(0.3)          # access -> lazy delete -> invalidate
        return inv_keys(rd.buf[mark:])
    scenario("lazy-expire", pair, s_lazy)

    # 5) tracked key removed by FLUSHALL -> null-array invalidation
    def s_flush(A,B,rd):
        track(A); mark=len(rd.buf)
        send(B,"FLUSHALL"); time.sleep(0.25)
        return inv_keys(rd.buf[mark:])
    scenario("flushall", pair, s_flush)

    # 6) un-tracked key event must NOT invalidate (A tracks tk, B touches other)
    def s_isolated(A,B,rd):
        track(A); mark=len(rd.buf)
        send(B,"SET","other","z"); send(B,"DEL","other"); time.sleep(0.25)
        return inv_keys(rd.buf[mark:])
    scenario("untracked-isolated", pair, s_isolated)

    if div:
        print(f"\nFAIL: {div} lifecycle divergence(s)")
        return 1
    print("OK: tracked-key invalidation lifecycle (del/overwrite/pexpire/lazy-expire/flush/isolation) byte-exact vs redis 7.2.4")
    return 0

INVALIDATE = b">2\r\n$10\r\ninvalidate\r\n*1\r\n$12\r\nvolatile-key\r\n"
ZERO, ONE, PONG = b":0\r\n", b":1\r\n", b"+PONG\r\n"
REDIRECT = (b"*3\r\n$7\r\nmessage\r\n$20\r\n__redis__:invalidate\r\n"
            b"*1\r\n$12\r\nvolatile-key\r\n")
PRESSURE_CASES = (
    "tracked", "retained", "existing", "range", "bitfield", "untracked",
    "headroom", "noeviction", "no_victim", "forced", "delete", "sample",
    "redirect", "broken_redirect",
)
REPLICATED_CASES = ("replicated", "replicated_lazy", "replicated_noeviction")


class UnexpectedReply(ValueError):
    def __init__(self, command, expected, actual):
        super().__init__(f"{command} precondition failed")
        self.command = command
        self.expected = expected
        self.actual = actual


class Wire:
    """Keep surplus frames, including a push and scalar in one TCP segment."""

    def __init__(self, stream, inputs, chunk_size=65536):
        self.stream, self.inputs = stream, inputs
        self.chunk_size = chunk_size
        self.buffer = b""

    def read(self):
        while (length := frame_len(self.buffer)) is None:
            self.buffer += pair.receive(self.stream, self.chunk_size)
            if len(self.buffer) > 2**21:
                raise ValueError("unexpectedly large test frame")
        frame, self.buffer = self.buffer[:length], self.buffer[length:]
        if not frame.endswith(b"\r\n"):
            raise ValueError("invalid test frame terminator")
        return frame

    def send(self, *args):
        request = encode_command(args)
        self.inputs.update(request)
        self.stream.sendall(request)

    def command(self, *args, expected=b"+OK\r\n"):
        self.send(*args)
        result = self.read()
        if expected is not None and result != expected:
            raise UnexpectedReply(args[0], expected, result)
        return result

    def through(self, terminal, trace=None):
        frames = []
        for _ in range(16):
            frames.append(self.read())
            if trace is not None:
                trace.append(frames[-1].hex())
            if frames[-1] == terminal:
                return frames
        raise ValueError("reply barrier not reached")

    def info(self, *, replication=False):
        return parse_info(self.command("INFO", expected=None), replication=replication)

    def client_id(self):
        raw = self.command("CLIENT", "ID", expected=None)
        if not raw.startswith(b":") or int(raw[1:]) <= 0:
            raise ValueError("invalid client ID")
        return int(raw[1:])


def parse_info(raw, *, replication=False):
    if not raw.startswith(b"=") or not raw.partition(b"\r\n")[2].startswith(b"txt:"):
        raise ValueError("expected RESP3 verbatim INFO")
    fields = dict(line.split(b":", 1) for line in raw.splitlines() if b":" in line)
    keys = (
        "used_memory", "mem_not_counted_for_evict", "mem_clients_normal",
        "maxmemory", "evicted_keys", "expired_keys", "blocked_clients",
    )
    if replication:
        keys += ("sync_full", "sync_partial_ok")
    return {key: int(fields[key.encode()]) for key in keys}


def check_order(frames, expected, delta, evict):
    if evict and delta == 0:
        return "no_eviction"
    if delta != int(evict):
        return "wrong_eviction_count"
    if frames == expected:
        return "parity_ok"
    # GETBIT can return zero for both an empty key and an all-zero value.
    # Within this barrier only the second integer reply is EXISTS.
    scalars = [f for f in frames if f.startswith(b":")]
    if evict and len(scalars) == 2 and scalars[1] == ONE:
        return "wrong_victim"
    push = REDIRECT if REDIRECT in expected else INVALIDATE
    if frames.count(push) > expected.count(push):
        return "duplicate_or_unexpected_push"
    if push in expected and push not in frames:
        if any(f.startswith((b">", b"*3\r\n$7\r\nmessage\r\n")) for f in frames):
            return "wrong_invalidation"
        return "missing_push"
    if push in expected and frames.index(push) > expected.index(push):
        return "late_push"
    return "wrong_order_or_victim"


def check_recorder():
    # Real byte streams, both coalesced and split at every possible byte.
    frames = [b"%1\r\n+proto\r\n:3\r\n", b"=7\r\ntxt:abc\r\n", INVALIDATE, ZERO]
    for chunk_size in (1, 65536):
        tx, rx = socket.socketpair()
        with tx, rx:
            tx.sendall(b"".join(frames))
            tx.shutdown(socket.SHUT_WR)
            wire = Wire(rx, hashlib.sha256(), chunk_size)
            if [wire.read() for _ in frames] != frames or wire.buffer:
                raise ValueError("lost or reordered buffered frames")
    for bad, delta, reason in (
        ([ZERO, ONE], 0, "no_eviction"),
        ([ZERO, INVALIDATE], 1, "late_push"),
        ([ZERO], 1, "missing_push"),
        ([INVALIDATE, INVALIDATE, ZERO], 1, "duplicate_or_unexpected_push"),
        ([INVALIDATE, ZERO, ONE], 1, "wrong_victim"),
        ([INVALIDATE.replace(b"volatile-key", b"unwanted-key"), ZERO], 1, "wrong_invalidation"),
    ):
        if check_order(bad, [INVALIDATE, ZERO], delta, True) != reason:
            raise ValueError(f"failed negative control {reason}")
    for bad, reason in (([PONG], "missing_push"), ([PONG, REDIRECT], "late_push"),
                        ([REDIRECT, REDIRECT, PONG], "duplicate_or_unexpected_push")):
        if check_order(bad, [REDIRECT, PONG], 1, True) != reason:
            raise ValueError(f"failed RESP2 redirect control {reason}")


def exercise(port, case, inputs, data, replica_port=None):
    with ExitStack() as stack:
        client = Wire(stack.enter_context(conn(port)), inputs)
        if not client.command("HELLO", "3", expected=None).startswith(b"%"):
            raise ValueError("HELLO 3 negotiation failed")
        data["client_id"] = client.client_id()
        redir = case in ("redirect", "broken_redirect")
        if redir:
            target = Wire(stack.enter_context(conn(port)), inputs)
            target_id = data["target_id"] = target.client_id()
            target.command("SUBSCRIBE", "__redis__:invalidate", expected=(
                b"*3\r\n$9\r\nsubscribe\r\n$20\r\n__redis__:invalidate\r\n:1\r\n"))
            client.command("CLIENT", "TRACKING", "ON", "REDIRECT", target_id)
        elif case in REPLICATED_CASES:
            if replica_port is None or not wait_link_up(replica_port):
                return "replication_link_down"
            replica = Wire(stack.enter_context(conn(replica_port)), inputs)
            if not replica.command("HELLO", "3", expected=None).startswith(b"%"):
                return "replica_negotiation_failed"
            # Prove a real expiry before pressure. Wait for the seed to
            # arrive before assigning its short TTL, even on a slow host.
            client.command("SET", "expires-first", "v")
            client.command("WAIT", 1, 3000, expected=ONE)
            replica.command("GET", "expires-first", expected=b"$1\r\nv\r\n")
            client.command("PEXPIRE", "expires-first", 100, expected=ONE)
            deadline = time.monotonic() + 3
            while True:
                exists = client.command("EXISTS", "expires-first", expected=None)
                if exists == ZERO:
                    break
                if exists != ONE:
                    return "unexpected_expiry_reply"
                if time.monotonic() >= deadline:
                    return "expiry_timeout"
                time.sleep(0.01)
            client.command("CONFIG", "SET", "lazyfree-lazy-eviction",
                           "yes" if case == "replicated_lazy" else "no")
            case = "noeviction" if case == "replicated_noeviction" else "tracked"
        elif replica_port is not None:
            raise ValueError("unexpected replica for standalone pressure case")
        # Tracking the expiry poll itself would put another key's push in
        # the stream before the pressure measurement starts.
        if not redir and case != "untracked":
            client.command("CLIENT", "TRACKING", "ON")
        if case == "retained":
            client.command("ECHO", b"a" * 320000,
                           expected=b"$320000\r\n" + b"a" * 320000 + b"\r\n")
        if case == "existing":
            client.command("SET", "big-key", "a")
        before = data["before"] = client.info(replication=replica_port is not None)
        if replica_port is not None and (before["expired_keys"] != 1 or before["evicted_keys"]):
            return "expiry_miscounted"
        headroom = 2**21 if case in ("headroom", "delete", "forced", "broken_redirect") else 102400
        limit = before["used_memory"] - before["mem_not_counted_for_evict"] + headroom
        policy = "noeviction" if case == "noeviction" else "volatile-random"
        data.update(limit=limit, headroom=headroom, policy=policy)
        client.command("CONFIG", "SET", "maxmemory", limit)
        client.command("CONFIG", "SET", "maxmemory-policy", policy)
        if case == "no_victim":
            client.command("SET", "volatile-key", "x")
        else:
            client.command("SETEX", "volatile-key", 10000, "x")
        client.command("GET", "volatile-key", expected=b"$1\r\nx\r\n")
        if replica_port is not None:
            client.command("WAIT", 1, 3000, expected=ONE)
            replica.command("EXISTS", "expires-first", expected=ZERO)
            replica.command("GET", "volatile-key", expected=b"$1\r\nx\r\n")
            ttl = replica.command("TTL", "volatile-key", expected=None)
            if not ttl.startswith(b":") or not 5000 < int(ttl[1:]) <= 10000:
                return "replica_victim_ttl"
            data["replica_seed_ttl"] = int(ttl[1:])
        if case == "sample":
            data["before_growth"] = client.info()
        if case == "range":
            client.command("SETRANGE", "big-key", 200000, "x", expected=b":200001\r\n")
        elif case == "bitfield":
            client.command("BITFIELD", "big-key", "SET", "u8", 1600000, 0,
                           expected=b"*1\r\n:0\r\n")
        elif case not in ("delete", "broken_redirect"):
            client.command("SETBIT", "big-key", 1600000, 0, expected=ZERO)

        # Only the separate sample case may refresh memory between SETBIT and
        # GETBIT. Keep a push delivered before the INFO frame in wire order.
        early = []
        if case == "sample":
            client.send("INFO")
            raw = client.read()
            while raw.startswith(b">"):
                early.append(raw)
                raw = client.read()
            data["after_growth"] = parse_info(raw)
        if case == "forced":
            client.command("CONFIG", "SET", "maxmemory", 1)
        if case == "broken_redirect":
            target.command("QUIT")
            with conn(port) as writer:
                Wire(writer, inputs).command("SET", "volatile-key", "y")
            expected = [b">2\r\n$21\r\ntracking-redir-broken\r\n:%d\r\n" % target_id, PONG]
        elif case == "delete":
            client.send("DEL", "volatile-key")
            expected = [ONE, INVALIDATE, PONG]
        else:
            client.send("GETBIT", "big-key", 0)
            client.send("EXISTS", "volatile-key")
            survives = case in ("headroom", "noeviction", "no_victim")
            expected = [ZERO, ONE if survives else ZERO, PONG]
            if not survives and case not in ("untracked", "redirect"):
                expected.insert(0, INVALIDATE)
        client.send("PING")
        # The target is a separate TCP stream. Never infer its delivery
        # time from the order in which the observer drains the sockets.
        data["expected"] = [f.hex() for f in expected]
        data["frames"] = [f.hex() for f in early]
        frames = early + client.through(PONG, data["frames"])
        if case not in ("delete", "broken_redirect"):
            scalars = [frame for frame in frames if frame.startswith(b":")]
            if len(scalars) == 2 and scalars[1] in (ZERO, ONE):
                data["victim_exists"] = scalars[1] == ONE
        if case == "redirect":
            target.send("PING", "barrier")
            terminal = b"*2\r\n$4\r\npong\r\n$7\r\nbarrier\r\n"
            redir_expected = [REDIRECT, terminal]
            data["redirect_expected"] = [f.hex() for f in redir_expected]
            data["redirect_frames"] = []
            redir_frames = target.through(terminal, data["redirect_frames"])
        after = data["after"] = client.info()
        delta = data["evicted_delta"] = after["evicted_keys"] - before["evicted_keys"]
        evict = case not in ("headroom", "noeviction", "no_victim", "delete", "broken_redirect")
        reason = check_order(frames, expected, delta, evict)
        if case == "redirect" and reason == "parity_ok":
            reason = check_order(redir_frames, redir_expected, delta, evict)
        if after["expired_keys"] != before["expired_keys"] or after["blocked_clients"]:
            return "expiry_or_blocking"
        if after["maxmemory"] != (1 if case == "forced" else limit):
            return "wrong_budget"
        if case not in ("delete", "broken_redirect"):
            # A zero GETBIT reply alone cannot distinguish the intended
            # zero-filled string from an eviction of the wrong key.
            length = client.command("STRLEN", "big-key", expected=None)
            data["survivor_length_reply"] = length.hex()
            if length != b":200001\r\n":
                return "wrong_victim"
        if case in ("noeviction", "no_victim", "tracked", "headroom"):
            write = client.command("SET", "oom-probe", "x", expected=None)
            data["write_reply"] = write.hex()
            if reason == "parity_ok":
                if case == "headroom" and write != b"+OK\r\n":
                    return "unexpected_refusal"
                if case != "headroom" and not write.startswith(b"-OOM "):
                    return "missing_oom"
        if reason == "parity_ok" and replica_port is not None:
            # WAIT can succeed even if the primary omitted a deletion from
            # the stream. Check the surviving allocation and the victim.
            client.command("WAIT", 1, 3000, expected=ONE)
            replica.send("STRLEN", "big-key")
            replica.send("EXISTS", "volatile-key")
            replica.send("GET", "volatile-key")
            replica.send("EXISTS", "oom-probe")
            replica.send("PING")
            value = b"_\r\n" if evict else b"$1\r\nx\r\n"
            expected_replica = [b":200001\r\n", ZERO if evict else ONE, value, ZERO, PONG]
            data["replica_expected"] = [f.hex() for f in expected_replica]
            data["replica_frames"] = []
            observed = replica.through(PONG, data["replica_frames"])
            if observed != expected_replica:
                return "wrong_replica_state"
            data["replica_after"] = replica.info()
            if data["replica_after"]["evicted_keys"] or data["replica_after"]["expired_keys"]:
                return "replica_local_removal"
            if not wait_link_up(replica_port):
                return "replication_link_lost"
            # A second snapshot could conceal a missing online deletion.
            final = data["primary_final"] = client.info(replication=True)
            if before["sync_full"] != 1 or any(
                final[key] != before[key] for key in ("sync_full", "sync_partial_ok")
            ):
                return "replica_resynchronized"
        return reason


def eviction():
    check_recorder()
    candidate, oracle = pair.binaries()
    work = Path(tempfile.mkdtemp(prefix="tracking-eviction-"))
    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=pair.ROOT, text=True, timeout=10,
    ).strip()
    with ExitStack() as stack:
        fp, fr_port = pair.start(stack, "candidate", *candidate, False, None, False)
        rp, rd_port = pair.start(stack, "oracle", *oracle, False, None, False)
        errors = lifecycle(rd_port, fr_port)
        if fp.poll() is not None or rp.poll() is not None:
            raise RuntimeError("lifecycle server exited early")
    failed = []
    compared = 0
    cases = PRESSURE_CASES + REPLICATED_CASES
    for case in cases:
        for role, (binary, digest) in (("oracle", oracle), ("candidate", candidate)):
            path = work / f"{case}-{role}.json"
            inputs = hashlib.sha256()
            data = {"case": case, "role": role}
            begin = time.monotonic()
            try:
                with ExitStack() as stack:
                    proc, port = pair.start(stack, role, binary, digest, False, None, False)
                    data["pid"] = proc.pid
                    follower = replica_port = None
                    if case in REPLICATED_CASES:
                        peer = "oracle" if role == "candidate" else "candidate"
                        engine = oracle if peer == "oracle" else candidate
                        follower, replica_port = pair.start(
                            stack, peer, *engine, False, None, False,
                            extra_args=("--replicaof", "127.0.0.1", str(port)),
                        )
                        data.update(replica_pid=follower.pid, replica_role=peer)
                    reason = exercise(port, case, inputs, data, replica_port)
                    if proc.poll() is not None or (follower is not None and follower.poll() is not None):
                        reason = "early_exit"
                code = int(reason != "parity_ok")
                compared += 1
            except UnexpectedReply as exc:
                # Preserve the specific reply without counting an incomplete
                # trial as a comparison, whichever engine refused the setup.
                data.update(command=exc.command, expected_reply=exc.expected.hex(),
                            actual_reply=exc.actual.hex())
                reason = "unexpected_oom" if exc.actual.startswith(b"-OOM ") else "precondition_failed"
                code = 2
            except (ValueError, KeyError, OSError, EOFError, RuntimeError,
                    subprocess.TimeoutExpired) as exc:
                reason, code = "harness_failure", 2
                data["error"] = str(exc)
            errors = max(errors, code)
            if code:
                failed.append(f"{case}-{role}={reason}")
            data["reason_code"] = reason
            with path.open("x") as output:
                json.dump(data, output, sort_keys=True)
            event = dict(
                schema_version="fr_testlog_v1", ts_utc=datetime.now(timezone.utc).isoformat(),
                suite_id="tracking_eviction", test_or_scenario_id=f"{case}-{role}",
                packet_id="FR-P2C-002", mode="strict", seed=0, verification_path="e2e",
                revision=revision, candidate_sha256=candidate[1], oracle_sha256=oracle[1],
                input_digest=inputs.hexdigest(), output_digest=pair.sha256_file(path),
                state_before=data.get("before"), state_after=data.get("after"),
                expected_frames={key: data[key] for key in
                                 ("expected", "redirect_expected", "replica_expected", "expected_reply")
                                 if key in data},
                actual_frames={key: data[key] for key in
                               ("frames", "redirect_frames", "replica_frames", "actual_reply")
                               if key in data},
                duration_ms=round((time.monotonic() - begin) * 1000),
                outcome="fail" if code else "pass", reason_code=reason, exit_code=code,
                replay_cmd=shlex.join([sys.executable, "-B", __file__, "--eviction",
                                       "--bin", str(candidate[0]), "--redis-bin", str(oracle[0]),
                                       "--fr-sha256", candidate[1], "--redis-sha256", oracle[1]]),
                artifact_refs=[str(path)],
            )
            with (work / "events.jsonl").open("a") as out:
                print(json.dumps(event), file=out)
            print(json.dumps(event), flush=True)
    if not PRESSURE_CASES or not REPLICATED_CASES or compared != 2 * len(cases):
        errors = 2
    verdict = "FAIL" if errors else "PASS"
    print(f"{verdict}: lifecycle and {compared} pressure runs {' '.join(failed)} {work}/events.jsonl")
    return errors


if __name__ == "__main__":
    if sys.argv[1:2] == ["--eviction"]:
        sys.argv.pop(1)
        try:
            sys.exit(eviction())
        except (ValueError, OSError, EOFError, RuntimeError, subprocess.SubprocessError) as error:
            print(f"tracking harness failed: {error}", file=sys.stderr)
            sys.exit(2)
    sys.exit(lifecycle(int(sys.argv[1]), int(sys.argv[2])))
