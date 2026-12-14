#!/usr/bin/env python3
"""Self-launching SENTINEL-mode differential gate vs redis-sentinel 7.2.4.

Locks in frankenredis-w6nhk:
  1. SENTINEL MASTER/MASTERS/SLAVES/SENTINELS reply with a flat array (`*`)
     on a RESP2 connection and a map (`%`) under RESP3 — never a bare `%`
     to a RESP2 client (upstream addReplyMapLen downconverts in RESP2).
  2. Known-subcommand wrong-arity errors name the canonical `sentinel|<sub>`
     pipe fullname (not `sentinel <sub>`).
  3. An unknown subcommand uses the short `unknown subcommand '<x>'. Try
     SENTINEL HELP.` form (commandCheckExistence), not the longer
     "or wrong number of arguments" wording.

Launches a redis master, a redis-sentinel and an fr --sentinel, points both
sentinels at the same master, and compares the deterministic surface.

Add --topology to exercise local, disposable primary/replica pairs and
three monitors per engine. Compare election invariants and actual writes
across process restarts. IDs and times are specific to each run.
"""
import argparse
from contextlib import ExitStack, closing
import json
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import re
import sys
import time
import _live_pair as pair
import fr_status
from rc2_whole_system_qualification import (
    RespClient, RespError, parse_info_map, sha256_file, wait_port_ready, wait_until,
)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def connect(stack, port, proc):
    client = stack.enter_context(closing(RespClient(port, timeout=2)))
    pair.require_server_pid(client, proc.pid)
    return client


def launch(stack, role, engine, port, conf=None):
    binary, digest = engine
    work = Path(tempfile.mkdtemp(prefix="fr-sentinel-"))
    if role == "oracle":
        argv = [binary, conf, "--sentinel"]
    else:
        argv = [binary, "--sentinel", "--bind", "127.0.0.1", "--port", str(port)]
        if conf:
            argv.extend(["--config", conf])
    proc = stack.enter_context(pair.child(argv, work, None))
    wait_port_ready(port, proc, timeout=5)
    client = connect(stack, port, proc)
    exe = Path(f"/proc/{proc.pid}/exe") if sys.platform.startswith("linux") else binary
    require(sha256_file(exe) == digest, "running Sentinel SHA-256 mismatch")
    require(client.cmd("PING") == ("+", "PONG"), "Sentinel failed PING")
    return proc, client


# (subcommand-arg-lists) deterministic SENTINEL invocations whose reply must
# match byte-for-byte. Excludes per-master runtime fields / MYID / FAILOVER.
ERROR_CASES = [
    ["SENTINEL", "ZZZ"],
    ["SENTINEL", "NOSUCHSUB"],
    ["SENTINEL", "MASTER"],
    ["SENTINEL", "GET-MASTER-ADDR-BY-NAME"],
    ["SENTINEL", "CKQUORUM"],
    ["SENTINEL", "SLAVES"],
    ["SENTINEL", "REPLICAS"],
    ["SENTINEL", "SENTINELS"],
    ["SENTINEL", "RESET"],
    ["SENTINEL", "IS-MASTER-DOWN-BY-ADDR"],
    ["SENTINEL", "FAILOVER"],
    ["SENTINEL", "REMOVE"],
    ["SENTINEL", "MONITOR"],
    ["SENTINEL", "MASTERS", "extra"],
    ["SENTINEL", "MYID", "extra"],
    ["SENTINEL", "MASTER", "a", "b"],
    ["SENTINEL", "SET", "nomaster", "quorum", "3"],
    ["SENTINEL", "SET", "mymaster", "badparam", "v"],
    ["SENTINEL", "SET", "mymaster", "quorum", "notanum"],
    ["SENTINEL", "GET-MASTER-ADDR-BY-NAME", "mymaster"],
    ["SENTINEL", "CKQUORUM", "nomaster"],
    ["SENTINEL", "REMOVE", "nomaster"],
    ["SENTINEL", "FAILOVER", "nomaster"],
]


HOST = "127.0.0.1"


def fields(reply, kind="*"):
    require(reply[0] == kind and reply[1], f"expected nonempty {kind}, got {reply!r}")
    items = reply[1]
    pairs = items if kind == "%" else zip(items[::2], items[1::2], strict=True)
    out = {}
    for (kt, key), (vt, value) in pairs:
        require(kt == vt == "$" and isinstance(key, bytes) and isinstance(value, bytes),
                "expected bulk field and value")
        name = key.decode()
        require(name not in out, f"duplicate field {name}")
        out[name] = value.decode()
    return out


def surface(candidate, oracle):
    with ExitStack() as stack:
        _, port = pair.start(stack, "oracle", *oracle, False, None, False)
        sp = free_port()
        conf = Path(tempfile.mkdtemp(prefix="fr-monitor-")) / "sentinel.conf"
        conf.write_text(f"port {sp}\nbind {HOST}\nsentinel monitor mymaster {HOST} {port} 2\n"
                        "sentinel down-after-milliseconds mymaster 5000\n")
        _, rc = launch(stack, "oracle", oracle, sp, conf)
        _, fc = launch(stack, "candidate", candidate, free_port())
        trace("surface", candidate_sha256=candidate[1], oracle_sha256=oracle[1])
        pair.require_ok(fc, "SENTINEL", "MONITOR", "mymaster", HOST, str(port), "2")
        pair.require_ok(fc, "SENTINEL", "SET", "mymaster", "down-after-milliseconds", "5000")
        failures = []
        for case in ERROR_CASES:
            o, f = rc.cmd(*case), fc.cmd(*case)
            if o != f:
                failures.append(f"{' '.join(case)}: redis={o!r} fr={f!r}")
        require(not failures, "\n".join(failures))
        for client in (rc, fc):
            for kind in ("*", "%"):
                if kind == "%":
                    require(client.cmd("HELLO", "3")[0] == "%", "HELLO 3 failed")
                master = fields(client.cmd("SENTINEL", "MASTER", "mymaster"), kind)
                outer, rows = client.cmd("SENTINEL", "MASTERS")
                require(outer == "*" and len(rows) == 1, "expected exactly one monitor")
                for row in (master, fields(rows[0], kind)):
                    require(row["name"] == "mymaster" and row["port"] == str(port),
                            "wrong monitor in MASTER or MASTERS")
    print(f"OK: SENTINEL vs Redis 7.2.4 ({len(ERROR_CASES)} replies and RESP2/3 shapes)")


HOOK = r"""#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$1" in
  +vote-for-leader) kind=vote ;;
  m1) kind=reconfig ;;
  *) exit 0 ;;
esac
mode=$(cat "$kind.mode")
log="$kind.$mode"
(IFS='|'; printf '%s\n' "$*") >> "$log"
if [ "$(wc -l < "$log")" -eq 1 ]; then
  case "$mode" in
    retry) exit 1 ;;
    fail) exit 2 ;;
    timeout) exec sleep 4 ;;
  esac
fi
printf '%s\n' "$mode" >> "$kind.done"
"""


def trace(event, **details):
    print(json.dumps({"event": event, "monotonic_ms": int(time.monotonic() * 1000),
                      **details}, sort_keys=True), flush=True)


def crash(proc):
    require(proc.poll() is None, f"process {proc.pid} already exited")
    proc.kill()
    proc.wait(timeout=3)
    trace("kill", pid=proc.pid)


def lines(path):
    return path.read_text().splitlines() if path.exists() else []


class Monitor:
    def __init__(self, stack, role, engine, primary, mode):
        self.stack, self.role, self.engine = stack, role, engine
        self.port, self.primary, self.mode = free_port(), primary, mode
        self.root = Path(tempfile.mkdtemp(prefix="fr-monitor-"))
        hook = self.root / "hook"
        require(not re.search(r'[\s"\\#]', str(hook)), "use a plain TMPDIR for Sentinel")
        hook.write_text(HOOK)
        hook.chmod(0o700)
        (self.root / "vote.mode").write_text("normal")
        (self.root / "reconfig.mode").write_text(mode)
        self.conf = self.root / "sentinel.conf"
        self.conf.write_text(
            f"port {self.port}\nbind {HOST}\nsentinel monitor m1 {HOST} {primary} 2\n"
            "sentinel down-after-milliseconds m1 1200\nsentinel failover-timeout m1 5000\n"
            f"sentinel notification-script m1 {hook}\nsentinel client-reconfig-script m1 {hook}\n")
        self.identity = None
        self.boot()

    def boot(self):
        self.proc, self.client = launch(self.stack, self.role, self.engine, self.port, self.conf)
        identity = self.client.cmd_ok("SENTINEL", "MYID").decode()
        require(re.fullmatch("[a-f0-9]{40}", identity) and self.identity in (None, identity),
                f"invalid or changed Sentinel MYID {self.identity} -> {identity}")
        version = parse_info_map(self.client.cmd_ok("INFO", "server"))["redis_version"]
        trace("restart" if self.identity else "start", pid=self.proc.pid, port=self.port,
              version=version, identity=identity, engine=self.role, sha256=self.engine[1])
        self.identity = identity
        pair.require_ok(self.client, "SENTINEL", "DEBUG", "script-max-runtime", "350",
                        "script-retry-delay", "250")

    def master(self):
        return fields(self.client.cmd("SENTINEL", "MASTER", "m1"))

    def address(self):
        return self.client.cmd("SENTINEL", "GET-MASTER-ADDR-BY-NAME", "m1")

    def vote(self, epoch, candidate, leader, term):
        reply = self.client.cmd("SENTINEL", "IS-MASTER-DOWN-BY-ADDR", HOST,
                                str(self.primary), str(epoch), candidate)
        trace("vote", port=self.port, epoch=epoch, candidate=candidate, reply=repr(reply))
        require(reply == ("*", [(":", 0), ("$", leader.encode()), (":", term)]),
                f"unexpected vote from {self.port} for epoch {epoch}")
        saved = lines(self.conf)
        require(f"sentinel leader-epoch m1 {term}" in saved and
                f"sentinel current-epoch {term}" in saved, "vote acknowledged before persistence")

    def check_hook(self, kind, mode, expected):
        calls = self.root / f"{kind}.{mode}"
        wait_until(f"{kind} {mode} hook on {self.port}", lambda: lines(calls) and
                   self.client.cmd("SENTINEL", "PENDING-SCRIPTS") == ("*", []), timeout=7)
        attempts = lines(calls)
        done = lines(self.root / f"{kind}.done").count(mode)
        trace("hook", port=self.port, kind=kind, mode=mode, argv=attempts, successes=done)
        count = 2 if mode in ("retry", "timeout") else 1
        require(attempts == [expected] * count and done == int(mode != "fail"),
                f"wrong {kind} {mode} attempts or completion, expected {expected}")


def vote_recovery(peer):
    for epoch, mode in enumerate(("ok", "fail", "retry", "timeout"), 10):
        (peer.root / "vote.mode").write_text(mode)
        peer.vote(epoch, "a" * 40, "a" * 40, epoch)
        peer.check_hook("vote", mode, f"+vote-for-leader|{'a' * 40} {epoch}")
    (peer.root / "vote.mode").write_text("normal")
    peer.vote(13, "b" * 40, "a" * 40, 13)
    previous = peer.conf.read_bytes()
    try:
        peer.root.chmod(0o500)
        reply = peer.client.cmd("SENTINEL", "FLUSHCONFIG")
    finally:
        peer.root.chmod(0o700)
    trace("read-only-rewrite", port=peer.port, reply=reply)
    require(reply == ("-", "ERR Failed to save config file. Check server logs.") and
            peer.conf.read_bytes() == previous, "rewrite fault failed (run as a non-root user)")
    crash(peer.proc)
    peer.boot()
    peer.vote(12, "c" * 40, "*", 13)
    peer.vote(13, "b" * 40, "*", 13)
    peer.vote(14, "d" * 40, "d" * 40, 14)
    pair.require_ok(peer.client, "SENTINEL", "FLUSHCONFIG")


def data_node(stack, role, engine, port=None, upstream=None):
    args = ("--replicaof", HOST, str(upstream)) if upstream else ()
    proc, port = pair.start(stack, role, *engine, False, None, False, port=port, extra_args=args)
    client = connect(stack, port, proc)
    version = parse_info_map(client.cmd_ok("INFO", "server"))["redis_version"]
    trace("data-node", engine=role, pid=proc.pid, port=port, upstream=upstream, version=version)
    return proc, port, client


def replication(client):
    return parse_info_map(client.cmd_ok("INFO", "replication"))


def follows(client, port):
    info = replication(client)
    return (info["role"] == "slave" and info["master_port"] == str(port)
            and info["master_link_status"] == "up")


def watermark(primary, replica, key):
    pair.require_ok(primary, "SET", key, "acknowledged")
    offset = int(replication(primary)["master_repl_offset"])
    ack = primary.cmd("WAIT", "1", "1500")
    received = int(replication(replica)["slave_repl_offset"])
    trace("watermark", key=key, sent=offset, received=received, wait=ack)
    require(ack == (":", 1) and 0 < offset <= received and
            replica.cmd("GET", key) == ("$", b"acknowledged"), "write not present on replica")


def address(port):
    return "*", [("$", HOST.encode()), ("$", str(port).encode())]


def manual_failover(stack, role, engine):
    args = stack, role, engine
    _, port, primary = data_node(*args)
    target_proc, target, replica = data_node(*args, upstream=port)
    peer = Monitor(*args, port, "ok")
    vote_recovery(peer)
    wait_until("replica discovery", lambda: follows(replica, port) and
               peer.master()["num-slaves"] == "1", timeout=20)
    watermark(primary, replica, "manual")
    pair.require_ok(peer.client, "SENTINEL", "FAILOVER", "m1")
    wait_until("manual switch", lambda: peer.address() == address(target), timeout=20)
    replica = connect(stack, target, target_proc)
    require(replication(replica)["role"] == "master", "manual promotion did not take effect")
    require(replica.cmd("GET", "manual") == ("$", b"acknowledged"), "manual write lost")
    peer.check_hook("reconfig", "ok", f"m1|leader|start|{HOST}|{port}|{HOST}|{target}")


def subscribe(peer):
    sub = connect(peer.stack, peer.port, peer.proc)
    reply = sub.cmd("SUBSCRIBE", "+elected-leader")
    require(reply == ("*", [("$", b"subscribe"), ("$", b"+elected-leader"), (":", 1)]),
            f"could not subscribe on {peer.port}: {reply!r}")
    return sub


def election(streams, timeout):
    ready, _, _ = select.select([sub.sock for sub in streams.values()], [], [], timeout)
    if not ready:
        return None
    require(len(ready) == 1, "simultaneous elections, inspect logs")
    peer = next(p for p, sub in streams.items() if sub.sock in ready)
    reply = streams[peer].read_reply()
    expected = f"master m1 {HOST} {peer.primary}".encode()
    require(reply == ("*", [("$", b"message"), ("$", b"+elected-leader"), ("$", expected)]),
            f"unexpected election event {reply!r}")
    epochs = [int(line.split()[-1]) for line in lines(peer.conf)
              if line.startswith("sentinel leader-epoch m1 ")]
    require(len(epochs) == 1 and epochs[0] > 0, "missing durable election epoch")
    trace("elected", port=peer.port, identity=peer.identity, epoch=epochs[0])
    return peer, epochs[0]


def check_quorum_view(peer, stage, usable, *, quorum=True, majority=True):
    """Compare the public, redacted view with the live topology and raw CKQUORUM."""
    row = fr_status.poll(HOST, peer.port, None, None, 2, 15, check_quorum=True)
    reasons = []
    if not majority:
        reasons.append("sentinel_no_majority")
    if not quorum:
        reasons.append("sentinel_no_quorum")
    metrics = row["metrics"]
    trace("quorum-view", stage=stage, engine=peer.role, port=peer.port, sample=row)
    require(row["role"] == "sentinel" and row["state"] == ("degraded" if reasons else "healthy")
            and row["reasons"] == reasons and metrics["monitored_primaries"] == 1
            and metrics["primaries_down"] == 0 and metrics["min_usable_sentinels"] == usable
            and metrics["quorums_unreachable"] == int(not quorum)
            and metrics["majorities_unreachable"] == int(not majority),
            f"{stage}: status disagrees with topology")


def isolate(peers):
    # Redis tests/sentinel/tests/06-ckquorum.tcl separates the configured
    # detection quorum from authorization by a majority of known monitors.
    survivor = peers[0]
    client = survivor.client
    for peer in peers:
        reply = peer.client.cmd("SENTINEL", "CKQUORUM", "m1")
        require(reply[0] == "+" and reply[1].startswith("OK 3 usable"), repr(reply))
        pair.require_ok(peer.client, "SENTINEL", "FLUSHCONFIG")
    check_quorum_view(survivor, "healthy", 3)
    pair.require_ok(client, "SENTINEL", "SET", "m1", "quorum", "4")
    reply = client.cmd("SENTINEL", "CKQUORUM", "m1")
    trace("quorum-unreachable", reply=reply)
    require(reply[0] == "-" and reply[1].startswith("NOQUORUM 3 usable")
            and "specified quorum" in reply[1], repr(reply))
    check_quorum_view(survivor, "configured-quorum", 3, quorum=False)
    pair.require_ok(client, "SENTINEL", "SET", "m1", "quorum", "1")
    for peer in peers[1:]:
        crash(peer.proc)
    deadline = time.monotonic() + 10
    while True:
        reply = client.cmd("SENTINEL", "CKQUORUM", "m1")
        if reply[0] == "-" or time.monotonic() >= deadline:
            break
        time.sleep(0.1)
    trace("majority-unreachable", reply=reply)
    isolated = reply[0] == "-" and reply[1].startswith("NOQUORUM 1 usable")
    if isolated:
        check_quorum_view(survivor, "majority", 1, majority=False)
    # Keep collecting promotion evidence even if this independent probe fails.
    pair.require_ok(client, "SENTINEL", "SET", "m1", "quorum", "2")
    if isolated:
        both = client.cmd("SENTINEL", "CKQUORUM", "m1")
        trace("neither-reachable", reply=both)
        require(both[0] == "-" and both[1].startswith("NOQUORUM 1 usable")
                and "specified quorum" in both[1] and "majority" in both[1], repr(both))
        check_quorum_view(survivor, "both", 1, quorum=False, majority=False)
    return reply


def cold_monitors(peers, target, term, voters):
    # Stop every monitor before reopening any. A running peer can otherwise
    # repair a stale address or epoch through the hello channel.
    for peer in peers:
        crash(peer.proc)
    for peer in peers:
        previous = peer.proc.pid
        peer.boot()
        master = peer.master()
        require(peer.proc.pid != previous and peer.address() == address(target)
                and master["port"] == str(target) and master["config-epoch"] == str(term)
                and master["quorum"] == "2", "lost primary, epoch or quorum during cold restart")
        kind, rows = peer.client.cmd("SENTINEL", "SENTINELS", "m1")
        expected = {(p.identity, str(p.port)) for p in peers if p is not peer}
        require(kind == "*" and rows and len(rows) == len(expected), "lost peer count on restart")
        others = [fields(row) for row in rows]
        require({(p["runid"], p["port"]) for p in others} == expected, "changed voter set on restart")
        if peer.identity in voters:
            peer.primary = target
            peer.vote(term - 1, "e" * 40, "*", term)
            peer.vote(term, "f" * 40, "*", term)
        trace("cold-monitor", engine=peer.role, port=peer.port, previous_pid=previous,
              pid=peer.proc.pid, identity=peer.identity, epoch=term, primary=target,
              peers=len(others), vote_replay_checked=peer.identity in voters)
        crash(peer.proc)


def automatic_failover(stack, role, engine):
    args = stack, role, engine
    proc, port, primary = data_node(*args)
    target_proc, target, replica = data_node(*args, upstream=port)
    peers = [Monitor(*args, port, mode) for mode in ("fail", "retry", "timeout")]
    require(len({peer.identity for peer in peers}) == 3, "duplicate Sentinel IDs")
    wait_until("three monitors with one replica", lambda: follows(replica, port) and all(
        p.master()["num-other-sentinels"] == "2" and p.master()["num-slaves"] == "1"
        for p in peers), timeout=25)
    for i, peer in enumerate(peers):
        resp3 = connect(stack, peer.port, peer.proc)
        require(resp3.cmd("HELLO", "3")[0] == "%", "HELLO 3 failed")
        for sub, count in (("SLAVES", 1), ("SENTINELS", 2)):
            for client, frame in ((peer.client, "*"), (resp3, "%")):
                kind, rows = client.cmd("SENTINEL", sub, "m1")
                require(kind == "*" and rows and len(rows) == count, f"{sub} rows missing")
                ports = {int(fields(row, frame)["port"]) for row in rows}
                expected = {target} if sub == "SLAVES" else {p.port for p in peers if p != peer}
                require(ports == expected, f"wrong {sub} ports {ports} vs {expected}")
        peer.vote(9, peer.identity, peer.identity, 9)
        peer.vote(9, peers[i - 1].identity, peer.identity, 9)
    survivor = peers[0]
    streams = {survivor: subscribe(survivor)}
    majority = isolate(peers)
    watermark(primary, replica, "before")
    crash(proc)
    wait_until("subjective down", lambda: "s_down" in survivor.master()["flags"], timeout=8)
    trace("subjective-down", port=survivor.port, flags=survivor.master()["flags"])
    deadline = time.monotonic() + 2.5
    samples = 0
    while time.monotonic() < deadline:
        require(survivor.address() == address(port) and replication(replica)["role"] == "slave"
                and "o_down" not in survivor.master()["flags"] and not election(streams, 0.05),
                "premature election or promotion below quorum")
        samples += 1
    trace("below-quorum", samples=samples, port=port, target=target, role="slave")
    for peer in peers[1:]:
        peer.boot()
        streams[peer] = subscribe(peer)

    first = election(streams, 25)
    require(first, "no election after restoring quorum")
    leader, epoch = first
    require(epoch > 9, "leader claimed the deliberately split vote")
    crash(leader.proc)
    require(replication(replica)["role"] == "slave", "missed pre-promotion window")
    leader.boot()
    streams[leader] = subscribe(leader)
    second = election(streams, 35)
    require(second and second[1] > epoch, "missing fresh election after leader crash")
    winner, term = second
    wait_until("unanimous switch", lambda: all(
        p.address() == address(target) and p.master()["port"] == str(target) and
        p.master()["config-epoch"] == str(term) for p in peers), timeout=25)
    # Promotion includes CLIENT KILL TYPE normal. Reconnect and verify PID.
    replica = connect(stack, target, target_proc)
    require(replication(replica)["role"] == "master", "target did not become primary")
    require(replica.cmd("GET", "before") == ("$", b"acknowledged"), "pre-failure write lost")
    trace("promotion", port=target, epoch=term, role="master")
    returning_proc, _, _ = data_node(*args, port=port)

    def rejoined():
        with closing(RespClient(port, timeout=2)) as client:
            pair.require_server_pid(client, returning_proc.pid)
            return follows(client, target)

    wait_until("old primary following promoted replica", rejoined)
    returning = connect(stack, port, returning_proc)
    refused = returning.cmd("SET", "divergent", "old-primary")
    trace("former-primary-write", port=port, reply=refused)
    require(refused[0] == "-" and refused[1].startswith("READONLY ") and
            returning.cmd("GET", "divergent") == ("$", None),
            "former primary accepted a divergent write after convergence")
    watermark(replica, returning, "after")
    require(returning.cmd("GET", "before") == ("$", b"acknowledged"), "old data missing")
    voters = set()
    for peer in peers:
        actor = "leader" if peer is winner else "observer"
        peer.check_hook("reconfig", peer.mode, f"m1|{actor}|start|{HOST}|{port}|{HOST}|{target}")
        votes = lines(peer.root / "vote.normal")
        trace("votes", port=peer.port, votes=votes)
        choices = {}
        for line in votes:
            match = re.fullmatch(r"\+vote-for-leader\|([a-f0-9]{40}) ([1-9][0-9]*)", line)
            require(match, "malformed vote notification")
            candidate, number = match.groups()
            require(choices.setdefault(number, candidate) == candidate,
                    f"peer {peer.port} voted twice in epoch {number}")
        if choices.get(str(term)) == winner.identity:
            voters.add(peer.identity)
        require(f"sentinel config-epoch m1 {term}" in lines(peer.conf) and
                f"sentinel monitor m1 {HOST} {target} 2" in lines(peer.conf),
                f"peer {peer.port} did not save new primary and epoch")
        reply = peer.client.cmd("SENTINEL", "CKQUORUM", "m1")
        require(reply[0] == "+" and reply[1].startswith("OK 3 usable"), repr(reply))
    require(not election(streams, 0), "additional leader elected")
    trace("winning-votes", engine=role, epoch=term, leader=winner.identity, voters=sorted(voters))
    require(len(voters) > len(peers) // 2, "missing majority of distinct votes for the final leader")
    check_quorum_view(survivor, "rejoined", 3)
    trace("rejoined", port=port, role="slave", upstream=target)
    require(majority[0] == "-" and majority[1].startswith("NOQUORUM 1 usable")
            and "majority" in majority[1] and "specified quorum" not in majority[1],
            f"CKQUORUM with two monitors offline: {majority}")
    cold_monitors(peers, target, term, voters)


def main():
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--topology", action="store_true")
    flags, argv = parser.parse_known_args()
    candidate, oracle = pair.binaries(argv, description=__doc__)
    surface(candidate, oracle)
    if flags.topology:
        for role, engine in (("oracle", oracle), ("candidate", candidate)):
            for case in (manual_failover, automatic_failover):
                trace("scenario", engine=role, scenario=case.__name__, schedule="fixed-v2")
                with ExitStack() as stack:
                    case(stack, role, engine)
                trace("pass", engine=role, scenario=case.__name__)
        print("OK: Sentinel topology invariants on Redis 7.2.4 and FrankenRedis")


if __name__ == "__main__":
    try:
        main()
    except (OSError, EOFError, ValueError, RuntimeError, RespError, subprocess.TimeoutExpired) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(1)
