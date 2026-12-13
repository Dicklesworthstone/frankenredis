#!/usr/bin/env python3
"""`appendonly yes` must survive a restart however it was ENABLED, not just via a file.

WHY THIS EXISTS SEPARATELY FROM `aof_roundtrip_digest_fuzz.py`. That gate proves fr's
AOF round-trips across a restart -- and it passed while `frankenredis --appendonly
yes` lost every key, because it starts fr with fr's own `--aof <path>` flag. The AOF
ENGINE was never the problem; the CONFIG SURFACE was. A gate that only ever enables a
feature one way cannot see a second way that silently does not work.

The failure it locks down (fixed 2026-08-26): `appendonly yes` passed as a
COMMAND-LINE ARGUMENT enabled AOF writing but never set the LOAD path, because
`configured_aof_path()` was consulted only inside the config-file branch. fr wrote a
correct redis-shaped appendonlydir, reported `aof_enabled:1`, then came up EMPTY on
restart and TRUNCATED the AOF it had just failed to read:

    fr --appendonly yes (CLI)   200 keys -> 0   incr.aof 6,380 B -> 0 B

Every arm is compared against LIVE redis on the identical sequence, and the gate
FAILS CLOSED: an engine that will not start, a digest that moves across the restart,
or a digest that differs from redis's is a failure, never a skip.

Also load each persist_replay.json stream on its own cold process. Compare
terminal state after the last requested observation. The simulated-clock
tests in fr-conformance own the intermediate millisecond boundaries.

    aof_appendonly_cli_restart_gate.py --bin FR --redis-bin REDIS
"""
from contextlib import ExitStack, closing, contextmanager
from hmac import compare_digest
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

import _live_pair as pair
from rc2_whole_system_qualification import RespClient, RespError, encode_resp, parse_info_map

KEYS = 200
FIXTURE = pair.ROOT / "crates/fr-conformance/fixtures/persist_replay.json"
ARMS = ("cli", "config", "appenddirname")
MARKER = "__fr_end_of_replay__"


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def load_cases(path=FIXTURE):
    fixture = pair.read_object(path)
    cases = fixture["cases"]
    require(fixture["suite"] == "persist_replay" and len(cases) == 23 and
            len({c["name"] for c in cases}) == len(cases), "incomplete replay fixture")
    require(all(c["records"] and c["assertions"] for c in cases) and
            sum(len(c["records"]) for c in cases) == 85 and
            sum(len(c["assertions"]) for c in cases) == 47, "missing replay record or assertion")
    return cases


def case_ids(cases):
    return [*ARMS, *(case["name"] for case in cases)]


@contextmanager
def boot(role, engine, work, arm):
    with ExitStack() as stack:
        config = work / "server.conf" if arm == "config" else None
        args = [] if config else ["--appendonly", "yes", "--save", "", "--dir", "."]
        if arm == "appenddirname":
            args.extend(["--appenddirname", "customdir"])
        proc, port = pair.start(stack, role, *engine, True, None, True,
                                data_dir=work, config=config, extra_args=args)
        client = stack.enter_context(closing(RespClient(port, timeout=3)))
        pair.require_server_pid(client, proc.pid)
        info = parse_info_map(client.cmd_ok("INFO", "persistence"))
        require(info["aof_enabled"] == "1", f"{role} {arm} AOF disabled")
        yield client
        client.sock.sendall(encode_resp("SHUTDOWN", "NOSAVE"))
        require(proc.wait(timeout=5) == 0, f"{role} {arm} shutdown failed")


def digest(client):
    value = client.cmd_ok("DEBUG", "DIGEST")
    require(isinstance(value, str) and re.fullmatch("[a-f0-9]{40}", value) and
            value != "0" * 40, f"invalid DEBUG DIGEST {value!r}")
    return value


def restart(role, engine, arm):
    work = Path(tempfile.mkdtemp(prefix="fr-aof-"))
    if arm == "config":
        (work / "server.conf").write_text('appendonly yes\nsave ""\ndir .\nenable-debug-command yes\n')
    with boot(role, engine, work, arm) as client:
        client.sock.sendall(b"".join(encode_resp("SET", f"k{i}", f"v{i}") for i in range(KEYS)))
        for i in range(KEYS):
            require(client.read_reply() == ("+", "OK"), f"{role} {arm} seed {i} failed")
        before = digest(client)
    directory = work / ("customdir" if arm == "appenddirname" else "appendonlydir")
    size = sum(path.stat().st_size for path in directory.glob("*.incr.aof"))
    require(size > 0, f"{role} {arm} no incremental AOF")
    with boot(role, engine, work, arm) as client:
        require(client.cmd("DBSIZE") == (":", KEYS), f"{role} {arm} lost keys")
        after = digest(client)
        require(compare_digest(after, before), f"{role} {arm} digest changed {before} -> {after}")
    print(f"{role} {arm}: {KEYS} keys digest={after} incremental_bytes={size}")
    return after


def replay(role, engine, case):
    work = Path(tempfile.mkdtemp(prefix="fr-replay-"))
    directory = work / "appendonlydir"
    directory.mkdir()
    name = case["name"]
    payload = b"".join(encode_resp(*row) for row in case["records"])
    require(MARKER.encode() not in payload, "replay control key collision")
    # A missing original key is sometimes the correct answer. A control
    # record at EOF distinguishes a completed load from an empty startup.
    (directory / "appendonly.aof.1.incr.aof").write_bytes(
        payload + encode_resp("SET", MARKER, name))
    (directory / "appendonly.aof.manifest").write_text("file appendonly.aof.1.incr.aof seq 1 type i\n")
    selected = "0"
    for row in case["records"]:
        if row[0].upper() == "SELECT":
            selected = row[1]
    now = case["now_ms"]
    observations = sorted(case["assertions"], key=lambda a: a.get("at_ms", now))
    horizon = observations[-1].get("at_ms", now) - now
    require(0 <= horizon <= 5000, f"{name} unsupported wall-clock horizon")
    terminal = {a["key"]: a["expect"] for a in observations}
    with boot(role, engine, work, name) as client:
        pair.require_ok(client, "SELECT", selected)
        require(client.cmd("GET", MARKER) == ("$", name.encode()), f"{role} {name} tail missing")
        time.sleep(horizon / 1000)
        values = {}
        for key, expected in terminal.items():
            reply = client.cmd("GET", key)
            want = ("$", expected.encode() if expected is not None else None)
            require(reply == want, f"{role} {name} GET {key}: {reply!r} vs {want!r}")
            values[key] = reply
        return values, digest(client)


def main():
    candidate, oracle = pair.binaries(description=__doc__)
    cases = load_cases()
    results = []
    for role, engine in (("oracle", oracle), ("candidate", candidate)):
        rows = {arm: restart(role, engine, arm) for arm in ARMS}
        require(len(set(rows.values())) == 1, f"{role} restart modes disagree")
        for case in cases:
            rows[case["name"]] = replay(role, engine, case)
        results.append(rows)
    reference, actual = results
    pair.check_cases(case_ids(cases), actual, reference)
    for name in reference:
        require(reference[name] == actual[name], f"state divergence after {name}")
    print(f"OK: {len(ARMS)} appendonly restarts and {len(cases)} cold replay terminal states")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, OSError, EOFError, RuntimeError, RespError,
            subprocess.TimeoutExpired) as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        sys.exit(2)
