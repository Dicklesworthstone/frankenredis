#!/usr/bin/env python3
"""cluster_admin_parity_gate.py — CLUSTER / admin / introspection
parity vs vendored redis 7.2.4.

The data-plane gates (fuzz_untrodden_differ, algebra_resp3_differ, encoding_differ,
…) never touch the *administrative* command surface a non-cluster ("standalone")
redis still answers. This gate pins that surface, which is otherwise only spot-
checked by hand:

  - CLUSTER on a standalone instance: the exact disabled error for both
    queries and mutations, including its precedence against syntax errors.
    No slot computations or topology replies are exercised in this lane.
  - cluster-routing preamble verbs READONLY / READWRITE / ASKING
  - FUNCTION LIST / STATS / DUMP with a library actually loaded (FUNCTION DUMP is
    a full RDB-framed payload incl. version footer + CRC64 — byte-exact here)
  - MEMORY USAGE per-key size estimate (fr matches redis 7.2.4's sizeof model
    byte-for-byte for string/list/hash/set/zset/stream), MEMORY DOCTOR and
    MEMORY MALLOC-STATS reply kinds
  - MODULE LIST, LATENCY RESET/HISTORY/LATEST, ACL WHOAMI/CAT, COMMAND COUNT,
    LOLWUT, plus wrong-arity / unknown-subcommand precedence for the above

The default lane launches both servers fresh and config-less (compiled defaults, cluster
disabled) and seeded with identical data + an identical FUNCTION library, so any
difference is a genuine implementation divergence — except the documented
allocator-internal / data-dependent classes that are normalised below:

  - MEMORY STATS allocator-accounting fields (peak/total/startup.allocated, frag,
    rss-overhead) reflect mimalloc-vs-jemalloc internals — compared by KEY SET +
    value shape, not value
  - MEMORY MALLOC-STATS body (jemalloc-specific) — reply kind only
  - LOLWUT art is version/impl-specific (documented WONTFIX) — reply kind only
  - error cases require identical, nonempty errors from both servers

Usage: cluster_admin_parity_gate.py [--bin PATH] [--redis-bin PATH]
       cluster_admin_parity_gate.py --migration --bin FR --redis-bin REDIS
The migration lane owns separate loopback clusters with durable nodes.conf
files and real replication links. It never uses CLUSTER REPLICATE to cause
or repair the transition under observation.
Exit 0 if the surface matches redis 7.2.4 (modulo the normalisations), else 1.
"""
from contextlib import ExitStack, closing
import json
from pathlib import Path
import tempfile
import socket
import subprocess
import sys
import time

import _live_pair as pair
from _respread import cmd, conn
from rc2_whole_system_qualification import RespClient


# A tiny library so FUNCTION LIST/STATS/DUMP have content to compare.
FUNC_LIB = (
    "#!lua name=problib\n"
    "redis.register_function('pf', function() return 1 end)"
)


def seed(c):
    for args, expected in (
        (("FLUSHALL",), "OK"),
        (("FUNCTION", "FLUSH"), "OK"),
        (("SET", "str1", "hello world"), "OK"),
        (("RPUSH", "list1", "a", "b", "c", "d"), 4),
        (("HSET", "h1", "f1", "v1", "f2", "v2"), 2),
        (("SADD", "s1", "x", "y", "z"), 3),
        (("SADD", "iset", "1", "2", "3"), 3),
        (("ZADD", "z1", "1", "m1", "2", "m2"), 2),
        (("XADD", "stream1", "1-1", "field", "val"), b"1-1"),
        (("FUNCTION", "LOAD", FUNC_LIB), b"problib"),
    ):
        if c.cmd_ok(*args) != expected:
            raise ValueError(f"failed to seed {args[0]}")


# (command, normalisation-tag) — tag drives how the reply is compared.
TESTS = [
    # ── CLUSTER (cluster-disabled standalone) ──
    (["CLUSTER", "INFO"], "error"),
    (["CLUSTER", "MYID"], "error"),
    (["CLUSTER", "SLOTS"], "error"),
    (["CLUSTER", "SHARDS"], "error"),
    (["CLUSTER", "NODES"], "error"),
    (["CLUSTER", "LINKS"], "error"),
    (["CLUSTER", "KEYSLOT", "foo"], "error"),
    (["CLUSTER", "KEYSLOT", "{user1000}.following"], "error"),
    (["CLUSTER", "KEYSLOT", "{}.x"], "error"),
    (["CLUSTER", "KEYSLOT", "abc{def}ghi{jkl}"], "error"),
    (["CLUSTER", "KEYSLOT", ""], "error"),
    (["CLUSTER", "COUNTKEYSINSLOT", "0"], "error"),
    (["CLUSTER", "COUNTKEYSINSLOT", "16383"], "error"),
    (["CLUSTER", "COUNTKEYSINSLOT", "99999"], "error"),
    (["CLUSTER", "GETKEYSINSLOT", "0", "10"], "error"),
    (["CLUSTER", "RESET"], "error"),
    (["CLUSTER", "RESET", "HARD"], "error"),
    (["CLUSTER", "MEET", "127.0.0.1", "7000"], "error"),
    (["CLUSTER", "SAVECONFIG"], "error"),
    (["CLUSTER", "BUMPEPOCH"], "error"),
    (["CLUSTER", "SET-CONFIG-EPOCH", "1"], "error"),
    (["CLUSTER", "FORGET", "abc"], "error"),
    (["CLUSTER", "REPLICAS", "abc"], "error"),
    (["CLUSTER", "SLAVES", "abc"], "error"),
    (["CLUSTER", "FAILOVER"], "error"),
    (["CLUSTER", "ADDSLOTS", "0"], "error"),
    (["CLUSTER", "DELSLOTS", "0"], "error"),
    (["CLUSTER", "SETSLOT", "0", "STABLE"], "error"),
    (["CLUSTER", "KEYSLOT"], "error"),
    (["CLUSTER", "FOO"], "error"),
    # ── cluster-routing preamble verbs on a standalone instance ──
    (["READONLY"], "error"),
    (["READWRITE"], "error"),
    (["ASKING"], "error"),
    # ── FUNCTION (library loaded) ──
    (["FUNCTION", "LIST"], "exact"),
    (["FUNCTION", "LIST", "WITHCODE"], "exact"),
    (["FUNCTION", "STATS"], "exact"),
    (["FUNCTION", "DUMP"], "exact"),
    # ── MEMORY ──
    (["MEMORY", "USAGE", "str1"], "exact"),
    (["MEMORY", "USAGE", "list1"], "exact"),
    (["MEMORY", "USAGE", "h1"], "exact"),
    (["MEMORY", "USAGE", "s1"], "exact"),
    # intset-encoded set MEMORY USAGE now byte-exact after the width fix
    # (frankenredis-intset-memusage-width): redis packs members at the single
    # minimal width (INT16=2/INT32=4/INT64=8), matched by fr-store.
    (["MEMORY", "USAGE", "iset"], "exact"),
    (["MEMORY", "USAGE", "z1"], "exact"),
    (["MEMORY", "USAGE", "stream1"], "exact"),
    (["MEMORY", "USAGE", "nokey"], "exact"),
    (["MEMORY", "USAGE", "str1", "SAMPLES", "0"], "exact"),
    (["MEMORY", "DOCTOR"], "kind"),
    (["MEMORY", "MALLOC-STATS"], "kind"),
    (["MEMORY", "STATS"], "map_keys"),
    (["MEMORY", "FOO"], "error"),
    # ── misc admin / introspection ──
    (["MODULE", "LIST"], "exact"),
    (["MODULE", "FOO"], "error"),
    (["LATENCY", "RESET"], "exact"),
    (["LATENCY", "HISTORY", "event"], "exact"),
    (["LATENCY", "LATEST"], "exact"),
    (["LATENCY", "DOCTOR"], "kind"),
    (["ACL", "WHOAMI"], "exact"),
    (["ACL", "CAT"], "set_members"),
    (["COMMAND", "COUNT"], "exact"),
    (["LOLWUT"], "kind"),
    (["LOLWUT", "VERSION", "5"], "kind"),
    (["DEBUG", "STRINGMATCH-LEN", "a*", "aaa"], "error"),
]


def _flatten_keys(reply):
    """Top-level MEMORY STATS field names and RESP value types."""
    kind, values = reply
    if kind == "%" and values:
        pairs = values
    elif kind == "*" and values and len(values) % 2 == 0:
        pairs = zip(values[::2], values[1::2])
    else:
        raise ValueError("missing or malformed MEMORY STATS fields")
    return sorted((repr(key), value[0]) for key, value in pairs)


def equivalent(tag, ro, rf):
    if tag == "error":
        return ro == rf and ro[0] == "-" and bool(ro[1])
    if tag == "kind":
        # reply-kind match is enough (allocator/art/data-dependent body)
        return ro[0] == rf[0] and ro[0] in ("+", "$", ":") and None not in (ro[1], rf[1])
    if tag == "map_keys":
        # MEMORY STATS: same key set + same value *kinds*, values are allocator-internal
        return _flatten_keys(ro) == _flatten_keys(rf)
    if tag == "set_members":
        return (ro[0] == rf[0] == "*" and bool(ro[1]) and bool(rf[1])
                and sorted(ro[1]) == sorted(rf[1]))
    return tag == "exact" and ro[0] in ("+", "$", ":", "*", "%") and ro == rf


def memory_cases():
    """MEMORY USAGE byte-exactness across DETERMINISTIC encodings at many sizes.

    Locks in the intset-width (e3cb69ca4) and zset-listpack-score (6bb1319a9)
    size-model fixes. Stays strictly within the listpack/intset thresholds
    (compiled defaults: *-max-listpack-entries=128, value len<=64,
    set-max-intset-entries=512) so encodings stay listpack/intset/embstr/raw/int.
    Hashtable/skiplist/quicklist MEMORY USAGE is NOT byte-exact (dict bucket
    array depends on redis's incremental-rehash dual-table state — see
    frankenredis-ht-memusage-bucket-array-kv015) and is deliberately excluded.
    """
    cases = []
    # strings: int / embstr (<=44) / raw (>44)
    for sval in ["7", "12345", "hello", "a" * 44, "a" * 45, "x" * 300]:
        cases.append(("str", [["SET", "mk", sval]]))
    # intset: i16 / i32 / i64 magnitudes, sizes up to the 512 cap
    for n in [1, 2, 3, 5, 8, 16, 64, 200, 512]:
        cases.append((f"iset{n}", [["SADD", "mk"] + [str(i) for i in range(n)]]))
    cases.append(("iset_i32", [["SADD", "mk", "1", "100000", "70000"]]))
    cases.append(("iset_i64", [["SADD", "mk", "1", "5000000000"]]))
    # listpack set (small string members, <=128 entries, len<=64)
    for n in [1, 4, 16, 64, 128]:
        cases.append((f"lpset{n}", [["SADD", "mk"] + [f"m{i:03d}" for i in range(n)]]))
    # listpack hash
    for n in [1, 4, 16, 64, 128]:
        cmds = [["HSET", "mk"] + sum(([f"f{i:03d}", f"v{i:03d}"] for i in range(n)), [])]
        cases.append((f"lphash{n}", cmds))
    # listpack list
    for n in [1, 4, 16, 64, 128]:
        cases.append((f"lplist{n}", [["RPUSH", "mk"] + [f"e{i:03d}" for i in range(n)]]))
    # listpack zset: integer scores (various magnitudes) + fractional + negative
    for n in [1, 2, 3, 5, 8, 16, 64, 128]:
        cmds = [["ZADD", "mk"] + sum(([str(i * 1000), f"m{i:03d}"] for i in range(n)), [])]
        cases.append((f"lpzset{n}", cmds))
    cases.append(("lpzset_frac", [["ZADD", "mk", "3.14159", "a", "-2.5", "b", "0.001", "c"]]))
    cases.append(("lpzset_big", [["ZADD", "mk", "1e20", "a", "5000000000", "b"]]))

    return cases


def case_ids():
    return ([f"admin/{i}/{' '.join(args)}" for i, (args, _) in enumerate(TESTS)]
            + [f"memory/{i}/{label}" for i, (label, _) in enumerate(memory_cases())])


def memusage_sweep(o, f, compared):
    failures = []
    for index, (label, cmds) in enumerate(memory_cases()):
        for c in (o, f):
            c.cmd_ok("DEL", "mk")
            for parts in cmds:
                c.cmd_ok(*parts)
        ro = o.cmd("MEMORY", "USAGE", "mk")
        rf = f.cmd("MEMORY", "USAGE", "mk")
        eo = o.cmd("OBJECT", "ENCODING", "mk")
        ef = f.cmd("OBJECT", "ENCODING", "mk")
        if eo != ef or eo[0] != "$" or not eo[1]:
            failures.append((f"memusage:{label}", "encoding",
                             ("enc", eo), ("enc", ef)))
        elif ro != rf or ro[0] != ":" or ro[1] <= 0:
            failures.append((f"memusage:{label}", f"exact ({eo[1]!r})", ro, rf))
        compared.append(f"memory/{index}/{label}")
    return failures


def cluster_ports(names):
    """Reserve each client port together with its bus port until all are chosen."""
    ports = {}
    with ExitStack() as stack:
        for name in names:
            for _ in range(100):
                client = stack.enter_context(socket.socket())
                client.bind(("127.0.0.1", 0))
                port = client.getsockname()[1]
                if port > 55535:
                    continue
                bus = stack.enter_context(socket.socket())
                try:
                    bus.bind(("127.0.0.1", port + 10000))
                except OSError:
                    continue
                ports[name] = port
                break
            else:
                raise RuntimeError("no loopback cluster port pair available")
    return ports


def await_cluster(description, check, timeout=12):
    deadline = time.monotonic() + timeout
    while not check():
        if time.monotonic() >= deadline:
            raise ValueError(f"timed out waiting for {description}")
        time.sleep(0.08)


def migration_case(stack, role, engine, case):
    # A owns just slot 0. For the orphan cases B has either one or two
    # replicas and C loses its only replica F. The rejoin case adds one
    # more replica on B and one on A.
    parents = {"a": "-", "b": "-", "c": "-"}
    if case.startswith("orphan"):
        parents.update(d="b", f="c")
        if case != "orphan-lone":
            parents["e"] = "b"
        if case == "orphan-rejoin":
            # A third replica sorts before both d and e. Even after it
            # fails, two reachable siblings still satisfy the barrier.
            parents["1"] = "b"
            # Parsing a rewritten nodes.conf may assign A its first slot
            # after loading other replica records, making A eligible too.
            # Keep A covered so C is the only possible destination.
            parents["2"] = "a"
    elif case == "chain":
        parents["d"] = "a"
    slots = {"a": "0", "b": "1-8191", "c": "8192-16383"}
    ports = cluster_ports(parents)
    work = Path(tempfile.mkdtemp(prefix=f"cluster-{role}-{case}-"))
    print(f"CASE {role} {case} {work} {ports}", flush=True)
    children = {}
    started = time.monotonic()

    def start(name):
        context = stack.enter_context(ExitStack())
        children[name] = context
        folder = work / name
        extra = ("--repl-diskless-sync-delay", "0") if role == "oracle" else ()
        pair.start(context, role, *engine, False, None, False, port=ports[name],
                   data_dir=folder, config=folder / "redis.conf", extra_args=extra)

    def request(name, *args):
        with conn(ports[name], timeout=3) as sock:
            return cmd(sock, *args, deadline=3)

    def expect(name, *args, reply=b"+OK\r\n"):
        actual = request(name, *args)
        if actual != reply:
            raise ValueError(f"{name} {args} expected {reply!r}, received {actual[:256]!r}")

    def rows(name):
        raw = request(name, "CLUSTER", "NODES")
        if not raw.startswith(b"$"):
            raise ValueError(f"{name} CLUSTER NODES failed {raw[:128]!r}")
        return {r[0]: r for line in raw.decode().splitlines() if len(r := line.split()) >= 8}

    def linked(name, parent):
        fields = request(name, "INFO", "replication").splitlines()
        topology = rows(name)
        local = topology[name * 40]
        role_prefix = (f"*5\r\n$5\r\nslave\r\n$9\r\n127.0.0.1\r\n:{ports[parent]}\r\n"
                       "$9\r\nconnected\r\n:").encode()
        return (f"master_port:{ports[parent]}".encode() in fields
                and b"master_link_status:up" in fields
                and local[3] == parent * 40
                and local[6] == topology[parent * 40][6]
                and request(name, "ROLE").startswith(role_prefix)
                and request(name, "CLUSTER", "MYSHARDID") == f"$40\r\n{parent * 40}\r\n".encode())

    def empty_primary(name):
        local = rows(name)[name * 40]
        return (local[3] == "-" and len(local) == 8
                and request(name, "ROLE").startswith(b"*3\r\n$6\r\nmaster\r\n:")
                and request(name, "CLUSTER", "MYSHARDID") == f"$40\r\n{name * 40}\r\n".encode())

    def read(name, key):
        with conn(ports[name], timeout=3) as sock:
            if cmd(sock, "READONLY") != b"+OK\r\n":
                raise ValueError("READONLY failed")
            return cmd(sock, "GET", key)

    def snapshot(label):
        for name in sorted(children):
            me = rows(name)[name * 40]
            print(f"{time.monotonic() - started:.3f}s {label} {name} {' '.join(me)}", flush=True)

    def restart(name, parent):
        local = [line.split() for line in (work / name / "nodes.conf").read_text().splitlines()
                 if line.startswith(name * 40 + " ")]
        if len(local) != 1 or local[0][3] != (parent * 40 if parent else "-") or len(local[0]) != 8:
            raise ValueError(f"unexpected persisted role {local!r}")
        children.pop(name).close()
        start(name)
        await_cluster("restarted cluster", lambda: healthy(name))
        if parent:
            await_cluster("restarted replica", lambda: linked(name, parent))
        elif not empty_primary(name):
            raise ValueError("disabled migration changed role on restart")
        snapshot("restarted")

    def slot_owners(name, slot):
        owners = []
        for node, row in rows(name).items():
            for entry in row[8:]:
                if entry.startswith("["):
                    continue
                first, _, last = entry.partition("-")
                if int(first) <= slot <= int(last or first):
                    owners.append(node)
        return owners

    def chain_converged():
        # A local role change on D can precede A learning that D no longer
        # follows it. A restart during that interval can leave a chain in
        # nodes.conf that even the stock loader rejects.
        for n in parents:
            topology = rows(n)
            if any(topology[child * 40][3] != "b" * 40 for child in ("a", "d")):
                return False
        saved = {r[0]: r for line in (work / "a" / "nodes.conf").read_text().splitlines()
                 if len(r := line.split()) >= 8}
        return all(saved[child * 40][3] == "b" * 40 for child in ("a", "d"))

    def healthy(name):
        return b"cluster_state:ok" in request(name, "CLUSTER", "INFO").splitlines()

    for local in parents:
        folder = work / local
        folder.mkdir()
        with (folder / "redis.conf").open("x") as out:
            print("cluster-enabled yes\ncluster-config-file nodes.conf\ncluster-node-timeout 1200",
                  f'dir "{folder}"', sep="\n", file=out)
        with (folder / "nodes.conf").open("x") as out:
            for name, parent in parents.items():
                port = ports[name]
                flags = "myself," if name == local else ""
                flags += "master" if parent == "-" else "slave"
                owner = name if parent == "-" else parent
                epoch = "abc".index(name) + 1 if parent == "-" else 0
                upstream = "-" if parent == "-" else parent * 40
                print((f"{name * 40} 127.0.0.1:{port}@{port + 10000},,shard-id={owner * 40} "
                       f"{flags} {upstream} 0 0 {epoch} connected {slots.get(name, '')}").rstrip(),
                      file=out)
            print("vars currentEpoch 3 lastVoteEpoch 0", file=out)
    for name in parents:
        start(name)
    await_cluster("healthy cluster", lambda: all(healthy(n) for n in parents))
    for name, parent in parents.items():
        if parent != "-":
            await_cluster("initial replication", lambda: linked(name, parent))
        if case.endswith("-off"):
            expect(name, "CONFIG", "SET", "cluster-allow-replica-migration", "no")
        if case in ("orphan-barrier", "orphan-lone"):
            expect(name, "CONFIG", "SET", "cluster-migration-barrier",
                   2 if case == "orphan-barrier" else 0)
    snapshot("ready")
    for name, key, slot in (("a", "3560", 0), ("b", "22179", 1), ("c", "8209", 8192)):
        expect(name, "CLUSTER", "KEYSLOT", key, reply=f":{slot}\r\n".encode())

    if case.startswith("orphan"):
        expect("b", "SET", "22179", "old")
        expect("c", "SET", "8209", "new")
        await_cluster("original datasets", lambda: read("d", "22179") == b"$3\r\nold\r\n"
                      and read("f", "8209") == b"$3\r\nnew\r\n")
        if case == "orphan-rejoin":
            children.pop("1").close()
            await_cluster("failure of the lowest replica", lambda: all(
                "fail" in rows(n)["1" * 40][2].split(",") for n in ("d", "e")))
            snapshot("lowest-failed")
        lost = time.monotonic()
        children.pop("f").close()
        await_cluster("confirmed failure", lambda: all(
            "fail" in rows(n)["f" * 40][2].split(",") for n in ("d", "e") if n in children))
        snapshot("failure")
        moving = "d"
        if case != "orphan":
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                if any(not linked(n, "b") for n in ("d", "e") if n in children):
                    raise ValueError("ineligible donor lost a replica")
                time.sleep(0.1)
            snapshot("retained")
            if case != "orphan-rejoin":
                return
            moving = "1"
            lost = time.monotonic()
            start(moving)
            await_cluster("original parent on rejoin", lambda: linked(moving, "b"))
            snapshot("lowest-returned")
        await_cluster("automatic migration", lambda: linked(moving, "c"))
        remaining = [n for n in ("d", "e") if n != moving]
        if time.monotonic() - lost < 5 or not all(linked(n, "b") for n in remaining):
            raise ValueError("premature migration or wrong donor")
        if case == "orphan-rejoin" and not linked("2", "a"):
            raise ValueError("the covered primary lost its replica")
        snapshot("migrated")
        await_cluster("replacement snapshot", lambda: read(moving, "8209") == b"$3\r\nnew\r\n")
        # A visible value alone does not prove that the old keyspace was replaced.
        expect(moving, "DBSIZE", reply=b":1\r\n")
        expect("b", "SET", "22179", "other")
        await_cluster("old stream", lambda: all(
            read(n, "22179") == b"$5\r\nother\r\n" for n in remaining))
        expect("c", "SET", "8209", "after")
        await_cluster("new stream", lambda: read(moving, "8209") == b"$5\r\nafter\r\n")
        expect(moving, "GET", "22179", reply=f"-MOVED 1 127.0.0.1:{ports['b']}\r\n".encode())
        restart(moving, "c")
        await_cluster("rejoined stream", lambda: read(moving, "8209") == b"$5\r\nafter\r\n")
        expect(moving, "DBSIZE", reply=b":1\r\n")
        return

    expect("b", "SET", "22179", "seed")
    expect("a", "SET", "3560", "held")
    transfer = ("CLUSTER", "SETSLOT", 0, "NODE", "b" * 40)
    expect("a", *transfer, reply=b"-ERR Can't assign hashslot 0 to a different node "
           b"while I still hold keys for this hash slot.\r\n")
    expect("a", "GET", "3560", reply=b"$4\r\nheld\r\n")
    expect("a", "DEL", "3560", reply=b":1\r\n")
    expect("a", "CLUSTER", "SETSLOT", 0, "MIGRATING", "b" * 40)
    expect("b", "CLUSTER", "SETSLOT", 0, "IMPORTING", "a" * 40)
    for name in "abc":
        expect(name, *transfer)
    enabled = case != "final-off"
    if enabled:
        await_cluster("former primary", lambda: linked("a", "b"))
        await_cluster("initial snapshot", lambda: read("a", "22179") == b"$4\r\nseed\r\n")
    elif not empty_primary("a"):
        raise ValueError("disabled migration failed to retain an empty primary")
    if case == "chain":
        await_cluster("former downstream", lambda: linked("d", "b"))
    await_cluster("new ownership", lambda: healthy("b") and healthy("a"))
    await_cluster("one owner on every node",
                  lambda: all(slot_owners(n, 0) == ["b" * 40] for n in parents))
    snapshot("transferred")
    expect("b", "SET", "3560", "fresh")
    redirect = f"-MOVED 0 127.0.0.1:{ports['b']}\r\n".encode()
    expect("a", "GET", "3560", reply=redirect)
    if enabled:
        await_cluster("replicated value", lambda: read("a", "3560") == b"$5\r\nfresh\r\n")
    if case == "chain":
        await_cluster("downstream value", lambda: read("d", "3560") == b"$5\r\nfresh\r\n")
        if not chain_converged():
            snapshot("waiting-for-parent-convergence")
        await_cluster("all views and persisted parents", chain_converged)
        snapshot("parent-convergence")
    restart("a", "b" if enabled else None)
    await_cluster("persisted slot owner", lambda: slot_owners("a", 0) == ["b" * 40])
    expect("a", "GET", "3560", reply=redirect)
    if enabled:
        await_cluster("restarted value", lambda: read("a", "3560") == b"$5\r\nfresh\r\n")


def migration():
    candidate, oracle = pair.binaries()
    failed = []
    for case in ("final", "final-off", "chain", "orphan", "orphan-rejoin",
                 "orphan-off", "orphan-barrier", "orphan-lone"):
        for role, engine in (("oracle", oracle), ("candidate", candidate)):
            try:
                with ExitStack() as stack:
                    migration_case(stack, role, engine, case)
            except (ValueError, KeyError, OSError, EOFError, RuntimeError,
                    subprocess.SubprocessError) as exc:
                print(f"FAIL {role} {case}: {exc}", file=sys.stderr, flush=True)
                failed.append((role, case))
            else:
                print(f"PASS {role} {case}", flush=True)
    return int(bool(failed))


def main():
    if sys.argv[1:2] == ["--migration"]:
        sys.argv.pop(1)
        sys.exit(migration())
    failures = []
    compared = []
    with pair.live_pair(defaults=True) as (fport, oport), ExitStack() as stack:
        o = stack.enter_context(closing(RespClient(oport, timeout=4)))
        f = stack.enter_context(closing(RespClient(fport, timeout=4)))
        seed(o)
        seed(f)
        for index, (args, tag) in enumerate(TESTS):
            ro = o.cmd(*args)
            rf = f.cmd(*args)
            if not equivalent(tag, ro, rf):
                failures.append((args, tag, ro, rf))
            compared.append(f"admin/{index}/{' '.join(args)}")
        failures.extend(memusage_sweep(o, f, compared))
        if not TESTS or not memory_cases() or compared != case_ids():
            raise ValueError("incomplete admin or memory comparisons")

    if failures:
        print(f"FAIL: {len(failures)} of {len(compared)} admin-surface divergences vs redis 7.2.4:")
        for args, tag, ro, rf in failures:
            print(f"  - {' '.join(args) if isinstance(args, list) else args}  [{tag}]")
            print(f"      oracle: {ro!r:.300}")
            print(f"      fr    : {rf!r:.300}")
        sys.exit(1)
    print("COMPARED", json.dumps(compared))
    print(f"PASS — {len(TESTS)} CLUSTER/admin/FUNCTION/MEMORY surface checks + "
          f"{len(compared) - len(TESTS)} deterministic-encoding MEMORY USAGE cases vs redis 7.2.4 "
          "(allocator-internal + art classes normalised; hashtable/skiplist excluded)")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError, OSError, EOFError, subprocess.SubprocessError) as exc:
        sys.exit(f"FAIL: {exc}")
