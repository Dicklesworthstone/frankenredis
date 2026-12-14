#!/usr/bin/env python3
"""Differential maxmemory-eviction behaviour: FrankenRedis vs live Redis 7.2.4.

    python3 scripts/maxmemory_eviction_differ.py --fr /tmp/fr_bin \
        --redis legacy_redis_code/redis/src/redis-server

WHAT THIS CATCHES (frankenredis-uhthd). Under an `allkeys-*` policy Redis evicts
until it is back under `maxmemory` and KEEPS SERVING; it only returns `-OOM` when it
genuinely cannot free anything. fr used to give up after four evictions per command
and refuse the write: measured at `--maxmemory 100mb --maxmemory-policy allkeys-lru`
over a 1M SET load, Redis evicted 143,334 keys and never errored while fr evicted
450 and then answered

    -OOM command not allowed when used memory > 'maxmemory'.

An allkeys-lru server that refuses writes is a straight defect, and no unit test
catches it because it only appears once the keyspace is genuinely over the limit
with a real command stream behind it.

THE LOAD GOES THROUGH THE NORMAL COMMAND PATH, NOT `DEBUG POPULATE`. The pre-command
eviction check is what is under test, and `DEBUG POPULATE` bypasses it -- an earlier
version of this measurement did exactly that and saw nothing.

THE COMPARISON IS DIFFERENTIAL. fr is required to refuse no more writes than Redis
refuses on the identical schedule, rather than to refuse zero absolutely: Redis may
legitimately return `-OOM` if it cannot keep up, and pinning an absolute zero would
be asserting something upstream does not promise.

TWO METRICS, BOTH REPORTED. `used_memory` is each engine's own accounting; VmRSS is
what the operator's machine actually spends. They diverge -- Redis tracks real
allocation so its RSS lands near its limit, while fr's is a logical model that omits
index overhead -- so the RSS overshoot ratio is reported for both engines and is the
honest number for "did maxmemory bound anything".

With --check-budget, compare admission at the cycle limit, inside a script,
while queueing a transaction and at EXEC. Check denial evidence and observe
background work on a passive subscriber. All modes require verified
executables. A failed comparison exits nonzero.
"""

import argparse
from contextlib import ExitStack, closing
import hashlib
import json
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time

import _live_pair as pair
from rc2_whole_system_qualification import RespClient, RespError, encode_resp
from replication_cross_compat_gate import wait_link_up

OOM = ("-", "OOM command not allowed when used memory > 'maxmemory'.")
OK = ("+", "OK")
EVICTION_CYCLES = 16_384


def vmrss_bytes(pid):
    with open(f"/proc/{pid}/status", "r", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("VmRSS:"):
                return int(line.split()[1]) * 1024
    raise SystemExit(f"no VmRSS for pid {pid}")


def info_field(client, section, field):
    kind, body = client.cmd("INFO", section)
    if kind != "$" or not body:
        raise ValueError(f"invalid INFO {section}")
    values = [line.partition(b":")[2] for line in body.splitlines()
              if line.startswith(field.encode() + b":")]
    if len(values) != 1 or not values[0].isdigit():
        raise ValueError(f"missing or invalid {field} in INFO {section}")
    return int(values[0])


def run_arm(label, engine, maxmemory, keys, value_len):
    role = "oracle" if label == "redis" else "candidate"
    with ExitStack() as stack:
        proc, port = pair.start(stack, role, *engine, False, None, False, extra_args=(
            "--maxmemory", str(maxmemory), "--maxmemory-policy", "allkeys-lru"))
        client = stack.enter_context(closing(RespClient(port, timeout=300)))
        value = b"v" * value_len
        refused = 0
        for base in range(0, keys, 2000):
            batch = range(base, min(keys, base + 2000))
            client.sock.sendall(b"".join(encode_resp("SET", f"memkey:{i}", value) for i in batch))
            for i in batch:
                reply = client.read_reply()
                if reply == OOM:
                    refused += 1
                elif reply != OK:
                    raise ValueError(f"{label}: unexpected SET reply at {i}: {reply!r}")

        rss = vmrss_bytes(proc.pid)
        used = info_field(client, "memory", "used_memory")
        # Freeze the eviction counters before comparing two distinct replies.
        # The RSS and used_memory above were sampled under the original limit.
        if client.cmd("CONFIG", "SET", "maxmemory", "0") != OK:
            raise ValueError(f"{label}: cannot stop eviction for the final count")
        evicted = info_field(client, "stats", "evicted_keys")
        size = client.cmd("DBSIZE")
        if used <= 0 or evicted <= 0 or evicted + refused > keys or size != (":", keys - refused - evicted):
            raise ValueError(f"{label}: {keys} SETs, {refused} refusals, {evicted} evictions, "
                             f"DBSIZE={size!r}, used_memory={used}")
        return {
            "refused": refused, "dbsize": size[1], "evicted_keys": evicted,
            "used_memory": used, "rss": rss, "rss_over_limit": rss / maxmemory,
        }


def ledger_events(path):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if path.exists():
            lines = path.read_bytes()
            if lines.endswith(b"\n"):
                if b"denied-value" in lines:
                    raise ValueError("rejected value in ledger")
                try:
                    events = [json.loads(line) for line in lines.splitlines()]
                except json.JSONDecodeError as exc:
                    raise ValueError(f"invalid eviction ledger in {path}") from exc
                if any(not isinstance(event, dict) for event in events):
                    raise ValueError(f"expected JSON objects in {path}")
                denials = [e for e in events if e["subsystem"] == "eviction"]
                if denials:
                    return denials
        time.sleep(0.02)
    raise ValueError(f"missing eviction event in {path}")


def pressure_write(client, stack, port, policy, keys, *, replica=None):
    lower = encode_resp("CONFIG", "SET", "maxmemory", "1")
    write = encode_resp("SET", "denied-key", "denied-value")
    restore = encode_resp("CONFIG", "SET", "maxmemory", "0")
    if policy != "volatile-lru":
        # Stop eviction in the same pipeline to isolate the admission pass.
        client.sock.sendall(lower + write + restore)
        replies = [client.read_reply() for _ in range(3)]
    else:
        # The new persistent key is ineligible. Consume notifications on a
        # second socket without issuing reads that could drive more eviction.
        pending = {f"key-{i}".encode() for i in range(keys)}
        for key in sorted(pending):
            if client.cmd("PEXPIRE", key, "600000") != (":", 1):
                raise ValueError("missing volatile key")
        if replica is not None:
            if (client.cmd("WAIT", "1", "3000") != (":", 1)
                    or replica.cmd("EXISTS", *sorted(pending)) != (":", keys)
                    or replica.cmd("DBSIZE") != (":", keys)):
                raise ValueError("replica did not start with the full victim set")
        if client.cmd("CONFIG", "SET", "notify-keyspace-events", "Ee") != OK:
            raise ValueError("cannot enable eviction events")
        listener = stack.enter_context(closing(RespClient(port, timeout=5)))
        channel = b"__keyevent@0__:evicted"
        if listener.cmd("SUBSCRIBE", channel) != (
                "*", [("$", b"subscribe"), ("$", channel), (":", 1)]):
            raise ValueError("missing subscription acknowledgement")
        client.sock.sendall(lower + write)
        replies = [client.read_reply(), client.read_reply()]
        while pending:
            kind, fields = listener.read_reply()
            if (kind != "*" or not fields or len(fields) != 3
                    or fields[:2] != [("$", b"message"), ("$", channel)]
                    or fields[2][0] != "$" or fields[2][1] not in pending):
                raise ValueError(f"unexpected eviction notification: {fields!r}")
            pending.remove(fields[2][1])
        if replica is not None and client.cmd("SET", "exhausted", "x") != OOM:
            raise ValueError("expected OOM once the last volatile key was gone")
        client.sock.sendall(restore)
        replies.append(client.read_reply())
    if replies[0] != OK or replies[2] != OK or replies[1] not in (OK, OOM):
        raise ValueError(f"unexpected pressure replies: {replies!r}")
    return replies[1] == OK


def replicated_pressure(primary, follower, mode):
    """Observe online deletes from the admission pass and subsequent idle slices."""
    role, peer = ("oracle", "candidate") if mode == "redis" else ("candidate", "oracle")
    extra = () if mode == "redis" else ("--mode", mode)
    with ExitStack() as stack:
        _, port = pair.start(stack, role, *primary, False, None, False, extra_args=extra)
        writer = stack.enter_context(closing(RespClient(port, timeout=5)))
        if mode == "redis":
            writer.cmd_ok("CONFIG", "SET", "repl-diskless-sync-delay", "0")
        _, target = pair.start(stack, peer, *follower, False, None, False,
                               extra_args=("--replicaof", "127.0.0.1", str(port)))
        if not wait_link_up(target):
            raise ValueError(f"{mode} replica did not connect")
        replica = stack.enter_context(closing(RespClient(target, timeout=5)))
        if writer.cmd("CONFIG", "SET", "maxmemory-policy", "volatile-lru",
                      "maxmemory-eviction-tenacity", "0") != OK:
            raise ValueError("cannot set up replicated pressure")
        keys = 64
        pairs = [part for i in range(keys) for part in (f"key-{i}", "v" * 32)]
        if writer.cmd("MSET", *pairs) != OK:
            raise ValueError("cannot seed replicated pressure")
        if not pressure_write(writer, stack, port, "volatile-lru", keys, replica=replica):
            raise ValueError(f"{mode} rejected the productive write")
        # WAIT on the admitted write alone could precede later background
        # deletes. Put a marker after the last notification and restore.
        if (writer.cmd("SET", "fence", "done") != OK
                or writer.cmd("WAIT", "1", "3000") != (":", 1)):
            raise ValueError("missing acknowledgement of post-eviction marker")
        for client, evictions in ((writer, keys), (replica, 0)):
            if (client.cmd("GET", "fence") != ("$", b"done")
                    or client.cmd("GET", "denied-key") != ("$", b"denied-value")
                    or client.cmd("GET", "exhausted") != ("$", None)
                    or client.cmd("DBSIZE") != (":", 2)
                    or info_field(client, "stats", "evicted_keys") != evictions
                    or info_field(client, "stats", "expired_keys") != 0):
                raise ValueError(f"{mode} incorrect state on {'primary' if evictions else 'replica'}")
        if (info_field(writer, "stats", "sync_full") != 1
                or info_field(writer, "stats", "sync_partial_ok") != 0
                or not wait_link_up(target)):
            raise ValueError(f"{mode} disconnected or resynchronized during pressure")
        print(f"{mode} -> {peer} {keys} evictions, admitted write retained, "
              "exhausted write refused, marker acknowledged, no resync")


def pressure_case(engine, mode, policy, keys, tenacity):
    work = Path(tempfile.mkdtemp(prefix=f"eviction-{mode}-{keys}-"))
    ledger = work / "ledger.jsonl"
    oracle = mode == "redis"
    role = "oracle" if oracle else "candidate"
    extra = () if oracle else ("--mode", mode, "--threat-ledger-file", str(ledger))
    with ExitStack() as stack:
        _, port = pair.start(stack, role, *engine, False, None, False,
                             data_dir=work, extra_args=extra)
        client = stack.enter_context(closing(RespClient(port, timeout=30)))
        if client.cmd("CONFIG", "SET", "maxmemory-policy", policy) != OK:
            raise ValueError("failed to set eviction policy")
        if tenacity is not None and client.cmd(
                "CONFIG", "SET", "maxmemory-eviction-tenacity", str(tenacity)) != OK:
            raise ValueError("failed to set eviction tenacity")
        for start in range(0, keys, 400):
            batch = range(start, min(start + 400, keys))
            pairs = [part for i in batch for part in (f"key-{i}", "v" * 32)]
            if client.cmd("MSET", *pairs) != OK:
                raise ValueError("failed to seed eviction workload")
        if client.cmd("DBSIZE") != (":", keys):
            raise ValueError("wrong initial size")
        accepted = pressure_write(client, stack, port, policy, keys)
        # Redis can evict an accepted key while processing the following CONFIG.
        value = client.cmd("GET", "denied-key")
        expected = ("$", b"denied-value" if accepted else None)
        if value != expected and not (accepted and policy == "allkeys-lru" and value == ("$", None)):
            raise ValueError(f"inconsistent write result: accepted={accepted}, GET={value!r}")
        evicted = info_field(client, "stats", "evicted_keys")
        size = client.cmd("DBSIZE")
        if policy == "volatile-lru" and evicted != keys:
            raise ValueError(f"expected all {keys} volatile keys evicted, got {evicted}")
        if evicted > keys + accepted or size != (":", keys + accepted - evicted):
            raise ValueError(f"evicted={evicted}, DBSIZE={size!r}, seeded={keys}")
        if oracle:
            return accepted, evicted, size[1], None
        if accepted:
            # A subsequent known refusal gives an ordered ledger flush point.
            # A silent ledger must never count as proof of successful admission.
            if client.cmd("CONFIG", "SET", "maxmemory-policy", "noeviction") != OK:
                raise ValueError("cannot set up ledger control")
            if (client.cmd("CONFIG", "SET", "maxmemory", "1") != OK
                    or client.cmd("SET", "control", "denied-value") != OOM
                    or client.cmd("CONFIG", "SET", "maxmemory", "0") != OK):
                raise ValueError("missing noeviction control refusal")
        rows = ledger_events(ledger)
        if len(rows) != 1:
            raise ValueError(f"expected one eviction event, got {len(rows)}")
        event = rows[0]
        if (event["schema_version"] != "fr_threat_ledger_v1" or event["mode"] != mode
                or event["action"] != "maxmemory_enforcement"
                or event["threat_class"] != "ResourceExhaustion"):
            raise ValueError("mislabeled eviction event")
        return accepted, evicted, size[1], event


def script_pressure_case(engine, mode):
    """Distinguish the admission sample from a second check inside redis.call."""
    role = "oracle" if mode == "redis" else "candidate"
    extra = () if mode == "redis" else ("--mode", mode)
    with ExitStack() as stack:
        _, port = pair.start(stack, role, *engine, False, None, False, extra_args=extra)
        client = stack.enter_context(closing(RespClient(port, timeout=5)))
        if client.cmd("CONFIG", "SET", "maxmemory-policy", "volatile-lru",
                      "maxmemory-eviction-tenacity", "0") != OK:
            raise ValueError("cannot set up script admission")
        for i in range(64):
            if client.cmd("SET", str(i), "data", "PX", "600000") != OK:
                raise ValueError("cannot seed volatile keys")
        # This write has no TTL. Subsequent volatile eviction cannot hide
        # whether the script actually wrote the key.
        source = "return redis.call('SET','admitted','v')"
        digest = hashlib.sha1(source.encode(), usedforsecurity=False).hexdigest()
        denied = ("-", f"{OOM[1]} script: {digest}, on @user_script:1.")
        client.sock.sendall(encode_resp("CONFIG", "SET", "maxmemory", "1")
                            + encode_resp("EVAL", source, "0")
                            + encode_resp("CONFIG", "SET", "maxmemory", "0"))
        lower, reply, restore = (client.read_reply() for _ in range(3))
        value = client.cmd("GET", "admitted")
        evicted = info_field(client, "stats", "evicted_keys")
        size = client.cmd("DBSIZE")
        accepted = reply == OK
        if (lower != OK or restore != OK or reply not in (OK, denied)
                or value != ("$", b"v" if accepted else None) or not 16 <= evicted <= 64
                or size != (":", 64 + accepted - evicted)):
            raise ValueError(f"{mode} EVAL inconsistent pressure result {lower!r} {reply!r} "
                             f"{restore!r} GET={value!r} evicted={evicted} size={size!r}")
        return accepted, evicted, value


def transaction_pressure_case(engine, mode, case):
    """Distinguish a dirty queue from an EXEC refused after a successful queue."""
    role = "oracle" if mode == "redis" else "candidate"
    extra = () if mode == "redis" else ("--mode", mode)
    productive = case == "productive"
    policy = "volatile-lru" if productive else "noeviction"
    count = 128
    with ExitStack() as stack:
        _, port = pair.start(stack, role, *engine, False, None, False, extra_args=extra)
        writer = stack.enter_context(closing(RespClient(port, timeout=5)))
        admin = stack.enter_context(closing(RespClient(port, timeout=5)))
        if admin.cmd("CONFIG", "SET", "maxmemory-policy", policy,
                     "maxmemory-eviction-tenacity", "0") != OK:
            raise ValueError("cannot set up transaction admission")
        for i in range(count):
            if writer.cmd("SET", str(i), "data", "PX", "600000") != OK:
                raise ValueError("cannot seed transaction pressure")

        lower = ("CONFIG", "SET", "maxmemory", "1")
        restore = ("CONFIG", "SET", "maxmemory", "0")
        operation = ("GET", "0") if case == "read" else ("SET", "admitted", "v")
        if case in ("exec", "read"):
            # A CONFIG sent on the transaction connection would itself be
            # queued. Change the budget only after observing +QUEUED.
            if writer.cmd("MULTI") != OK or writer.cmd(*operation) != ("+", "QUEUED"):
                raise ValueError("failed to queue before applying pressure")
            if admin.cmd(*lower) != OK:
                raise ValueError("failed to reduce budget before EXEC")
            commands = [("EXEC",), restore]
        else:
            # Avoid round trips between the first eviction slice and EXEC.
            commands = [lower, ("MULTI",), operation, ("EXEC",), restore]
        writer.sock.sendall(b"".join(encode_resp(*args) for args in commands))
        replies = [writer.read_reply() for _ in commands]
        value = admin.cmd("GET", "admitted")
        evicted = info_field(admin, "stats", "evicted_keys")
        size = admin.cmd("DBSIZE")
        if (value != ("$", b"v" if productive else None)
                or size != (":", count + int(productive) - evicted)
                or not (16 <= evicted <= count if productive else evicted == 0)):
            raise ValueError(f"{mode}/{case} {replies!r} GET={value!r} "
                             f"evicted={evicted} size={size!r}")
        if writer.cmd("MULTI") != OK or writer.cmd("DISCARD") != OK:
            raise ValueError(f"{mode}/{case} transaction state leaked past EXEC")
        return replies, evicted, value


def check_transactions(candidate, oracle):
    expected = {
        "productive": [OK, OK, ("+", "QUEUED"), ("*", [OK]), OK],
        "queue": [OK, OK, OOM, ("-", "EXECABORT Transaction discarded because of previous errors."), OK],
        "exec": [("-", f"EXECABORT Transaction discarded because of: {OOM[1]}"), OK],
        "read": [("*", [("$", b"data")]), OK],
    }
    for case, wanted in expected.items():
        for mode, engine in (("redis", oracle), ("strict", candidate), ("hardened", candidate)):
            replies, evicted, value = transaction_pressure_case(engine, mode, case)
            print(f"{mode} MULTI/{case} evicted={evicted} replies={replies!r} GET={value!r}")
            if replies != wanted:
                raise ValueError(f"{mode}/{case} expected {wanted!r}, got {replies!r}")
    return len(expected)


def check_budget(candidate, oracle):
    boundary = (EVICTION_CYCLES - 1, EVICTION_CYCLES, EVICTION_CYCLES + 1)
    cases = [("noeviction", 1, None), ("allkeys-lru", 8, None),
             ("allkeys-lru", 64, 0), ("volatile-lru", 64, 0)] + [
        ("allkeys-lru", n, t) for t in (None, 100) for n in boundary
    ]
    failures = []
    for policy, keys, tenacity in cases:
        oracle_accepted = None
        for mode, engine in (("redis", oracle), ("strict", candidate), ("hardened", candidate)):
            label = f"{mode} {policy} keys={keys} tenacity={tenacity if tenacity is not None else 'default'}"
            accepted, evicted, retained, event = pressure_case(engine, mode, policy, keys, tenacity)
            row = f"{label} evicted={evicted} retained={retained} {'OK' if accepted else 'OOM'}"
            if policy == "noeviction" or keys < 16 or tenacity == 100:
                expected_count = (0 if policy == "noeviction" else
                                  keys if mode == "redis" else min(keys, EVICTION_CYCLES))
                if accepted or evicted != expected_count:
                    failures.append(f"{label} expected OOM and {expected_count} evictions")
            elif evicted < 16 or (tenacity == 0 and not accepted):
                failures.append(f"{label} missing productive eviction slice")
            if mode == "redis":
                oracle_accepted = accepted
                print(row)
                continue
            if accepted != oracle_accepted:
                failures.append(f"{label} admission differs from Redis")
            expected = ("expireevict.hardened_budget_exhausted_failclosed"
                        if not accepted and mode == "hardened" and evicted == EVICTION_CYCLES
                        else "evict.eviction_loop_contract_violation")
            print(row, "control" if accepted else "denial", event["reason_code"], event["decision_action"])
            if (event["reason_code"] != expected or event["decision_action"] != "FailClosed"
                    or event["severity"] != "S0" or event["confidence"] is not None):
                failures.append(f"{label} expected {expected} FailClosed S0 with null confidence")
    for mode, engine in (("redis", oracle), ("strict", candidate), ("hardened", candidate)):
        accepted, evicted, value = script_pressure_case(engine, mode)
        print(f"{mode} volatile-lru EVAL keys=64 tenacity=0 evicted={evicted} "
              f"{'OK' if accepted else 'OOM'} GET={value!r}")
        if not accepted:
            failures.append(f"{mode} EVAL denied after productive eviction")
    if failures:
        raise ValueError("\n".join(failures))
    transactions = check_transactions(candidate, oracle)
    replicated_pressure(oracle, candidate, "redis")
    for mode in ("strict", "hardened"):
        replicated_pressure(candidate, oracle, mode)
    print(f"PASS: {len(cases)} SET cases, one EVAL and {transactions} MULTI cases "
          "on Redis and both FrankenRedis modes, plus 3 mixed replication pairs")
    return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fr", required=True)
    ap.add_argument("--redis", required=True)
    ap.add_argument("--maxmemory", type=int, default=100 * 1024 * 1024)
    ap.add_argument("--keys", type=int, default=1_000_000)
    ap.add_argument("--value-len", type=int, default=48)
    ap.add_argument("--check-budget", action="store_true",
                    help="run the fixed cycle-boundary workload and verify denial events")
    args = ap.parse_args()

    if args.maxmemory <= 0 or args.keys <= 0 or args.value_len < 0:
        ap.error("require positive maxmemory and keys, and a nonnegative value length")
    candidate, oracle = pair.binaries(["--bin", args.fr, "--redis-bin", args.redis])
    if args.check_budget:
        return check_budget(candidate, oracle)
    # fr_b is the A/A null partner: same binary, same schedule, own process.
    arms = [
        ("fr_a", candidate),
        ("fr_b", candidate),
        ("redis", oracle),
    ]
    rows = {}
    for label, binary in arms:
        rows[label] = run_arm(
            label, binary, args.maxmemory, args.keys, args.value_len
        )

    print(f"maxmemory = {args.maxmemory / 1e6:.1f} MB, policy allkeys-lru, {args.keys} SETs\n")
    header = f"  {'arm':6s} {'refused':>9s} {'dbsize':>10s} {'evicted':>10s} {'used_mem MB':>12s} {'RSS MB':>9s} {'RSS/limit':>10s}"
    print(header)
    for label in ("fr_a", "fr_b", "redis"):
        r = rows[label]
        print(
            f"  {label:6s} {r['refused']:9d} {r['dbsize']:10d} {r['evicted_keys']:10d} "
            f"{r['used_memory'] / 1e6:12.1f} {r['rss'] / 1e6:9.1f} {r['rss_over_limit']:10.2f}x"
        )

    print("\n=== provenance ===")
    print(f"  host          {platform.node()}")
    print(f"  fr    sha256  {candidate[1]}")
    print(f"  redis sha256  {oracle[1]}")
    print(
        "  redis version "
        + subprocess.check_output([oracle[0], "--version"], text=True, timeout=5).strip()
    )

    failures = []
    # Each candidate must independently serve at least as many writes as Redis.
    for label in ("fr_a", "fr_b"):
        if rows[label]["refused"] > rows["redis"]["refused"]:
            failures.append(f"{label} refused {rows[label]['refused']} writes vs redis "
                            f"{rows['redis']['refused']} under allkeys-lru")
    # A/A null on the refusal count. Eviction sampling can vary the keyspace size.
    if rows["fr_a"]["refused"] != rows["fr_b"]["refused"]:
        failures.append(
            f"A/A null broken: fr_a refused {rows['fr_a']['refused']}, "
            f"fr_b refused {rows['fr_b']['refused']}"
        )

    print("\n=== verdict ===")
    if failures:
        for f in failures:
            print(f"  FAIL  {f}")
        return 1
    print(
        f"  PASS: fr refused {rows['fr_a']['refused']} writes vs redis "
        f"{rows['redis']['refused']}; fr RSS {rows['fr_a']['rss_over_limit']:.2f}x the limit "
        f"vs redis {rows['redis']['rss_over_limit']:.2f}x"
    )
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, KeyError, RuntimeError, RespError, EOFError, OSError, subprocess.SubprocessError) as exc:
        sys.exit(f"FAIL: {exc}")
