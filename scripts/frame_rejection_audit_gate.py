#!/usr/bin/env python3
"""TCP frame rejection, threat-ledger persistence, redaction & replay gate.

Exercises frankenredis-rc3-7xfds.7 and frankenredis-rc3-7xfds.8 on fresh
isolated FrankenRedis processes across strict and hardened modes, comparing
wire replies against pinned Redis 7.2.4 and verifying no plaintext secret
leaks anywhere in replies or ledger JSONL.
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import ROOT, RespClient, parse_info_map

# Vary both sentinels per run while preserving the original wire lengths.
AUTH_SECRET = f"SYNTH_SECRET_AUTH_{secrets.token_hex(4)}_NEVER_LEAK"
FRAME_SECRET = f"SYNTH_SECRET_FRAME_{secrets.token_hex(4)}_NEVER_LEAK"
PARSE = "protocol_parse_failure"
AUTH = "auth.noauth_gate_violation"
REPLAYS = {
    PARSE: ("crates/fr-server/tests/tcp_e2e_test.rs",
            "fr-server --test tcp_e2e_test tcp_parser_rejections_reach_ledger"),
    AUTH: ("crates/fr-runtime/src/lib.rs",
           "fr-runtime --lib fr_p2c_004_u005_noauth_gate_runs_before_dispatch"),
    "streamed": ("crates/fr-server/src/main.rs",
                 "fr-server --bin frankenredis tcp_parser_rejections_reach_ledger_on_direct_reads_without_counting_eof"),
}
TEST_PREFIX = "RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 -p "


def utc_now() -> str:
    return datetime.now(timezone.utc).isoformat()


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def git_revision() -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, timeout=5
        ).strip()
    except Exception:
        return "unknown"


def resp_encode(*parts: str | bytes) -> bytes:
    chunks = [f"*{len(parts)}\r\n".encode()]
    for part in parts:
        raw = part if isinstance(part, bytes) else str(part).encode()
        chunks.append(f"${len(raw)}\r\n".encode())
        chunks.append(raw)
        chunks.append(b"\r\n")
    return b"".join(chunks)


def send_raw_and_read(port: int, payload: bytes, *, chunk_size: int | None = None, delay_s: float = 0.0) -> tuple[bytes, bool]:
    """Send raw bytes, read reply, and detect whether server closed socket."""
    with socket.create_connection(("127.0.0.1", port), timeout=5) as sock:
        sock.settimeout(2.5)
        if chunk_size is None:
            sock.sendall(payload)
        else:
            for off in range(0, len(payload), chunk_size):
                sock.sendall(payload[off : off + chunk_size])
                if delay_s > 0:
                    time.sleep(delay_s)
        chunks = []
        closed = False
        while True:
            try:
                data = sock.recv(8192)
                if not data:
                    closed = True
                    break
                chunks.append(data)
                # For non-closing replies stop once a line ends if server keeps socket open.
                if sum(len(c) for c in chunks) > 0 and not closed:
                    sock.settimeout(0.25)
            except socket.timeout:
                break
            except OSError:
                closed = True
                break
        reply = b"".join(chunks)
        assert_no_secret_leaks(reply.decode(errors="replace"), "wire reply")
        return reply, closed


def read_ledger_rows(path: Path, *, writing: bool = False) -> list[dict]:
    if not path.is_file():
        return []
    data = path.read_bytes()
    if data and not data.endswith(b"\n"):
        if not writing:
            raise AssertionError("incomplete final ledger row")
        # A concurrent append can split a UTF-8 character or a JSON token.
        data = data[:data.rfind(b"\n") + 1]
    try:
        assert_no_secret_leaks(data.decode(), "ledger")
        rows = [json.loads(line) for line in data.splitlines()]
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise AssertionError("invalid UTF-8 or JSON in ledger") from None
    if not all(isinstance(row, dict) for row in rows):
        raise AssertionError("ledger events must be JSON objects")
    return rows


def wait_ledger_count(path: Path, expected_min: int, timeout_s: float = 2.0) -> list[dict]:
    deadline = time.monotonic() + timeout_s
    rows = []
    while time.monotonic() < deadline:
        rows = read_ledger_rows(path, writing=True)
        if len(rows) >= expected_min:
            return rows
        time.sleep(0.05)
    raise AssertionError(f"ledger deadline: expected at least {expected_min} events, got {len(rows)}")


def verify_replay_targets() -> None:
    for source, target in REPLAYS.values():
        name = target.split()[-1]
        if not re.search(r"#\[test\]\s*fn\s+" + re.escape(name) + r"\s*\(", (ROOT / source).read_text()):
            raise AssertionError(f"missing replay test {name} in {source}")


def assert_no_secret_leaks(text: str, context: str) -> None:
    for secret in (AUTH_SECRET, FRAME_SECRET, "SYNTH_SECRET_", "_NEVER_LEAK"):
        if secret in text:
            raise AssertionError(f"PLAINTEXT SECRET LEAK in {context}")


def fnv64(data: bytes) -> str:
    value = 0xcbf29ce484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return f"{value:016x}"


def verify_events(rows: list[dict], mode: str, expected: list[tuple[bytes | None, bytes | None]]) -> None:
    """Match framing lines and errors in wire order. Streamed failures have neither."""
    if len(rows) != len(expected):
        raise AssertionError(f"{mode}: expected {len(expected)} events, got {len(rows)}")
    previous = -1
    for index, (row, (header, reply)) in enumerate(zip(rows, expected, strict=True)):
        streamed = reply is None
        reason = AUTH if header is None and not streamed else PARSE
        location = f"{mode} row {index} ({reason})"
        packet = row.get("packet_id")
        if type(packet) is not int or packet <= previous:
            raise AssertionError(f"{location}: duplicate or unordered packet")
        previous = packet
        if (row.get("schema_version") != "fr_threat_ledger_v1" or row.get("mode") != mode
                or row.get("reason_code") != reason):
            raise AssertionError(f"{location}: wrong event")
        source, target = REPLAYS["streamed" if streamed else reason]
        refs = row.get("artifact_refs")
        if row.get("replay_cmd") != TEST_PREFIX + target or not isinstance(refs, list) or source not in refs:
            raise AssertionError(f"{location}: wrong replay target")
        if row.get("output_digest") != ("no-reply" if reply is None else fnv64(reply)):
            raise AssertionError(f"{location}: reply fingerprint mismatch")
        if reason == PARSE:
            if streamed:
                if row.get("input_digest") != "unavailable:streamed" or row.get("reason") != "invalid bulk trailer":
                    raise AssertionError(f"{location}: wrong streamed failure")
            elif row.get("input_digest") != f"prefix:{len(header)}:{fnv64(header)}":
                raise AssertionError(f"{location}: wrong framing prefix")
            state = row.get("state_digest_before")
            if (state != row.get("state_digest_after") or not isinstance(state, str)
                    or not re.fullmatch(r"[a-f0-9]{16}|unavailable", state)):
                raise AssertionError(f"{location}: missing or changed state")
            if "confidence" not in row or row["confidence"] is not None:
                raise AssertionError(f"{location}: parser confidence must be null")


def run_bracketed_scenario(
    fr_bin: Path,
    fr_sha: str,
    mode: str,
    ledger_mode: str,
    work: Path,
) -> dict:
    """Exercise bracketed invalid frames, partial frames, EOF, pipelined prefix & mutation."""
    data_dir = work / f"{mode}_{ledger_mode}"
    data_dir.mkdir(parents=True, exist_ok=True)
    conf_lines: list[str] = []
    explicit_ledger = data_dir / "explicit-threat-ledger.jsonl"
    default_ledger = data_dir / "threat-ledger.jsonl"

    if ledger_mode == "explicit":
        conf_lines.append(f"threat-ledger-file {explicit_ledger}")
        expected_ledger = explicit_ledger
    elif ledger_mode == "disabled":
        conf_lines.append('threat-ledger-file ""')
        expected_ledger = None
    elif ledger_mode == "default":
        expected_ledger = default_ledger if mode == "hardened" else None
    else:
        raise ValueError(f"unknown ledger_mode={ledger_mode}")

    conf_arg: str | None = None
    if conf_lines:
        conf_path = data_dir / "redis.conf"
        conf_path.write_text("\n".join(conf_lines) + "\n")
        conf_arg = str(conf_path)

    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack,
            "candidate",
            fr_bin,
            fr_sha,
            False,
            os.environ.copy(),
            False,
            config=conf_arg,
            extra_args=("--mode", mode),
            data_dir=data_dir,
        )
        # Enable requirepass after _live_pair.start finishes PID/binary attestation.
        with closing(RespClient(port, timeout=5)) as setup_c:
            setup_c.cmd_ok("CONFIG", "SET", "requirepass", AUTH_SECRET)

        # 1. Auth denial #1 (before invalid frames)
        r_auth1, _ = send_raw_and_read(port, resp_encode("GET", "audit:k"))
        if not r_auth1.startswith(b"-NOAUTH"):
            raise AssertionError(f"{mode}/{ledger_mode}: expected -NOAUTH #1, got {r_auth1!r}")

        # 2. Clean EOF on idle socket (must emit 0 parser events)
        with socket.create_connection(("127.0.0.1", port), timeout=3):
            pass

        # 3. Incomplete frame followed by EOF (must emit 0 parser events)
        with socket.create_connection(("127.0.0.1", port), timeout=3) as s:
            s.sendall(b"*2\r\n$3\r\nGET\r\n")
            time.sleep(0.05)

        # 4. Partial frame then completed valid AUTH + PING (must emit 0 parser events)
        auth_wire = resp_encode("AUTH", AUTH_SECRET) + resp_encode("PING")
        r_partial, closed_partial = send_raw_and_read(port, auth_wire, chunk_size=3, delay_s=0.002)
        if b"+OK\r\n+PONG\r\n" not in r_partial or closed_partial:
            raise AssertionError(f"{mode}/{ledger_mode}: split valid frame failed: {r_partial!r} closed={closed_partial}")

        # 5. Three invalid sockets carrying unique secret sentinel in malformed payload
        bad_payload = f"*1\r\n!invalid_{FRAME_SECRET}\r\n".encode()
        bad_replies = []
        for i in range(3):
            rep, closed = send_raw_and_read(port, bad_payload)
            if not rep.startswith(b"-ERR"):
                raise AssertionError(f"{mode}/{ledger_mode}: invalid frame #{i+1} expected -ERR, got {rep!r}")
            if not closed:
                raise AssertionError(f"{mode}/{ledger_mode}: invalid frame #{i+1} did not close socket")
            bad_replies.append(rep)

        # 6. Auth denial #2 (after invalid frames — proves server & writer alive)
        r_auth2, _ = send_raw_and_read(port, resp_encode("GET", "audit:k"))
        if not r_auth2.startswith(b"-NOAUTH"):
            raise AssertionError(f"{mode}/{ledger_mode}: expected -NOAUTH #2, got {r_auth2!r}")

        # 7. Pipelined valid prefix (AUTH + PING) + invalid tail + trailing SET (SET must NOT execute!)
        pipe_wire = (
            resp_encode("AUTH", AUTH_SECRET)
            + resp_encode("PING")
            + f"*1\r\n!pipe_bad_{FRAME_SECRET}\r\n".encode()
            + resp_encode("SET", "audit:should_not_exist", "mutated")
        )
        r_pipe, closed_pipe = send_raw_and_read(port, pipe_wire)
        if not r_pipe.startswith(b"+OK\r\n+PONG\r\n-ERR") or not closed_pipe:
            raise AssertionError(f"{mode}/{ledger_mode}: pipelined prefix+invalid failed: {r_pipe!r} closed={closed_pipe}")

        # 8. Invalid negative bulk length (*1\r\n$-5\r\n)
        r_negbulk, closed_neg = send_raw_and_read(port, b"*1\r\n$-5\r\n")
        if not r_negbulk.startswith(b"-ERR") or not closed_neg:
            raise AssertionError(f"{mode}/{ledger_mode}: invalid negative bulk length failed: {r_negbulk!r} closed={closed_neg}")

        # 9. Verify healthy authenticated client + zero unauthorized mutation + real authorized SET mutation
        with closing(RespClient(port, timeout=5)) as c:
            c.cmd_ok("AUTH", AUTH_SECRET)
            if c.cmd("GET", "audit:should_not_exist") != ("$", None):
                raise AssertionError(f"{mode}/{ledger_mode}: trailing SET after malformed frame mutated state!")
            c.cmd_ok("SET", "audit:healthy", "alive_ok")
            if c.cmd("GET", "audit:healthy") != ("$", b"alive_ok"):
                raise AssertionError(f"{mode}/{ledger_mode}: healthy mutation check failed")

        if expected_ledger is not None:
            wait_ledger_count(expected_ledger, 7)
        else:
            # Give an incorrectly enabled writer a chance to produce a file.
            time.sleep(0.35)

    for path in (default_ledger, explicit_ledger):
        if path != expected_ledger and path.exists():
            raise AssertionError(f"{mode}/{ledger_mode}: unexpected ledger file {path.name}")
    if expected_ledger is None:
        return {
            "mode": mode,
            "ledger_mode": ledger_mode,
            "file_created": False,
            "parser_events": 0,
            "auth_events": 0,
            "total_events": 0,
        }

    # The server has stopped. Inspect the final file, including any late duplicates.
    rows = read_ledger_rows(expected_ledger)
    header = b"*1\r\n"
    verify_events(rows, mode, [
        (None, r_auth1), *((header, reply) for reply in bad_replies), (None, r_auth2),
        (header, r_pipe.removeprefix(b"+OK\r\n+PONG\r\n")), (header, r_negbulk),
    ])

    return {
        "mode": mode,
        "ledger_mode": ledger_mode,
        "file_created": expected_ledger.is_file(),
        "parser_events": sum(row["reason_code"] == PARSE for row in rows),
        "auth_events": sum(row["reason_code"] == AUTH for row in rows),
        "total_events": len(rows),
    }


def wait_for_input(admin: RespClient, target: int, *, evictions: int | None = None) -> None:
    """Wait until a prefix is read or the client is evicted while sending it."""
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        stats = parse_info_map(admin.cmd_ok("INFO", "stats"))
        if int(stats["total_net_input_bytes"]) >= target:
            return
        if evictions is not None and int(stats["evicted_clients"]) > evictions:
            return
        time.sleep(0.01)
    raise AssertionError("upload stalled before the trailer")


def run_streamed_scenario(fr_bin: Path, fr_sha: str, mode: str, work: Path) -> dict:
    data_dir = work / f"streamed_{mode}"
    data_dir.mkdir()
    path = data_dir / "events.jsonl"
    payload = FRAME_SECRET.encode().ljust(256 * 1024, b"z")
    rejected = completed = abandoned = 0
    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack, "candidate", fr_bin, fr_sha, False, None, False, data_dir=data_dir,
            extra_args=("--mode", mode, "--threat-ledger-file", str(path)),
        )
        admin = stack.enter_context(closing(RespClient(port, timeout=2)))
        # Exercise the plain SET reader, generic accumulator, and a second large
        # argument parsed after the first one has already been consumed.
        for args, lookup, ok in (
            (("SET", "s"), ("GET", "s"), ("+", "OK")),
            (("HSET", "h", "f"), ("HGET", "h", "f"), (":", 1)),
            (("MSET", "first", payload, "second"), ("GET", "second"), ("+", "OK")),
        ):
            wire = resp_encode(*args, payload)
            for ending in ("eof", "bad", "valid"):
                with closing(RespClient(port, timeout=2)) as writer:
                    start = int(parse_info_map(admin.cmd_ok("INFO", "stats"))["total_net_input_bytes"])
                    writer.sock.sendall(wire[:-2])
                    wait_for_input(admin, start + len(wire) - 2)
                    if admin.cmd_ok("DBSIZE") != 0:
                        raise AssertionError(f"{mode}/{args[0]}: incomplete upload mutated a key")
                    if ending == "valid":
                        writer.sock.sendall(b"\r\n" + resp_encode("PING"))
                        if writer.read_reply() != ok or writer.read_reply() != ("+", "PONG"):
                            raise AssertionError(f"{mode}/{args[0]}: command or pipelined PING lost")
                        if admin.cmd_ok(*lookup) != payload:
                            raise AssertionError(f"{mode}/{args[0]}: changed payload")
                        if args[0] == "MSET" and admin.cmd_ok("GET", "first") != payload:
                            raise AssertionError(f"{mode}/MSET: changed first argument")
                        completed += 1
                        admin.cmd_ok("FLUSHDB", "SYNC")
                        continue
                    if ending == "eof":
                        writer.sock.shutdown(socket.SHUT_WR)
                        abandoned += 1
                    else:
                        writer.sock.sendall(b"xx")
                        rejected += 1
                    if writer.sock.recv(1) or admin.cmd_ok("DBSIZE") != 0:
                        raise AssertionError(f"{mode}/{args[0]}/{ending}: reply or mutation on close")
                    if ending == "bad":
                        verify_events(wait_ledger_count(path, rejected), mode, [(None, None)] * rejected)
                    elif len(read_ledger_rows(path)) != rejected:
                        raise AssertionError(f"{mode}/{args[0]}: EOF produced an event")
    rows = read_ledger_rows(path)
    verify_events(rows, mode, [(None, None)] * rejected)
    return dict(valid=completed, abandoned=abandoned, rejected=rejected, events=len(rows))


def run_partial_mset(role: str, binary: Path, digest: str, work: Path) -> dict:
    """Separate argument-table capacity from the announced value's eviction charge."""
    data_dir = work / f"partial_{role}"
    data_dir.mkdir()
    observed = {}
    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack, role, binary, digest, False, None, False, data_dir=data_dir,
            extra_args=("--mode", "strict") if role == "candidate" else (),
        )
        admin = stack.enter_context(closing(RespClient(port, timeout=3)))
        for label, argc, size in (("small", 3, 131072), ("many", 100001, 131072), ("large", 3, 4194304)):
            admin.cmd_ok("CONFIG", "SET", "maxmemory-clients", "2mb")
            with closing(RespClient(port, timeout=5)) as writer:
                client = str(writer.cmd_ok("CLIENT", "ID"))
                stats = parse_info_map(admin.cmd_ok("INFO", "stats"))
                prefix = b"*%d\r\n$4\r\nMSET\r\n$1\r\na\r\n$%d\r\n" % (argc, size) + b"x" * 65536
                writer.sock.sendall(prefix)
                wait_for_input(admin, int(stats["total_net_input_bytes"]) + len(prefix),
                               evictions=int(stats["evicted_clients"]))
                # Observe eviction while the sender is still held at the same prefix.
                deadline = time.monotonic() + 0.25
                while True:
                    alive = bool(admin.cmd_ok("CLIENT", "LIST", "ID", client))
                    if not alive or time.monotonic() >= deadline:
                        break
                    time.sleep(0.01)
                after = parse_info_map(admin.cmd_ok("INFO", "stats"))
                evicted = int(after["evicted_clients"]) - int(stats["evicted_clients"])
                if admin.cmd_ok("DBSIZE") != 0:
                    raise AssertionError(f"{role}/{label}: partial MSET became visible")
                completed = False
                if alive and label != "large":
                    # The complete command is allowed to exceed the prefix budget.
                    admin.cmd_ok("CONFIG", "SET", "maxmemory-clients", "0")
                    tail = b"x" * (size - 65536) + b"\r\n"
                    tail += b"$1\r\nb\r\n$1\r\ny\r\n" * ((argc - 3) // 2)
                    writer.sock.sendall(tail + resp_encode("PING"))
                    if (writer.read_reply() != ("+", "OK") or writer.read_reply() != ("+", "PONG")
                            or admin.cmd_ok("GET", "a") != b"x" * size
                            or admin.cmd_ok("GET", "b") != (b"y" if argc > 3 else None)):
                        raise AssertionError(f"{role}/{label}: MSET lost data or pipeline alignment")
                    completed = True
                    admin.cmd_ok("FLUSHDB", "SYNC")
                observed[label] = dict(connected=alive, evicted=evicted, completed=completed)
    return observed


def run_unwritable_recovery_scenario(fr_bin: Path, fr_sha: str, work: Path) -> dict:
    """Verify unwritable threat-ledger-file does not crash server and recovers via CONFIG SET."""
    data_dir = work / "unwritable_recovery"
    data_dir.mkdir(parents=True, exist_ok=True)
    # Point threat-ledger-file at a directory path so open-for-append fails reliably even under root/unprivileged users.
    unwritable_dir = data_dir / "not_a_file_dir"
    unwritable_dir.mkdir(exist_ok=True)
    recovered_ledger = data_dir / "recovered-ledger.jsonl"
    conf_path = data_dir / "redis.conf"
    conf_path.write_text(f"threat-ledger-file {unwritable_dir}\n")

    with ExitStack() as stack:
        _, port = _live_pair.start(
            stack,
            "candidate",
            fr_bin,
            fr_sha,
            False,
            os.environ.copy(),
            False,
            config=str(conf_path),
            extra_args=("--mode", "hardened"),
            data_dir=data_dir,
        )
        # Trigger parse failure while ledger target is unwritable -> server must stay alive.
        rep, closed = send_raw_and_read(port, b"*1\r\n!unwritable_test\r\n")
        if not rep.startswith(b"-ERR") or not closed:
            raise AssertionError(f"unwritable: bad parse reply {rep!r} closed={closed}")
        time.sleep(0.25)
        with closing(RespClient(port, timeout=5)) as c:
            if c.cmd("PING") != ("+", "PONG"):
                raise AssertionError("unwritable: server became unresponsive")
            c.cmd_ok("CONFIG", "SET", "threat-ledger-file", str(recovered_ledger))
        # A fresh rejection must never stand in for the one pending before CONFIG SET.
        first = wait_ledger_count(recovered_ledger, 1)
        verify_events(first, "hardened", [(b"*1\r\n", rep)])
        rep2, closed2 = send_raw_and_read(port, b"*2\r\n$-5\r\n")
        if not rep2.startswith(b"-ERR") or not closed2:
            raise AssertionError(f"recovery: bad parse reply {rep2!r} closed={closed2}")
        wait_ledger_count(recovered_ledger, 2)

    rows = read_ledger_rows(recovered_ledger)
    verify_events(rows, "hardened", [(b"*1\r\n", rep), (b"*2\r\n", rep2)])
    if rows[:1] != first:
        raise AssertionError("recovery: writer replaced the retried event")
    return {"retried_before_next_request": len(first), "recovered_parser_events": len(rows)}


def run_hardened_array_cap_differential(fr_bin: Path, fr_sha: str, rd_bin: Path, rd_sha: str, work: Path) -> dict:
    """Verify hardened array-count cap rejects *2048 with parser event while strict matches Redis."""
    wire = b"*2048\r\n" + (b"$1\r\na\r\n" * 2048)
    data_hard = work / "cap_hardened"
    data_strict = work / "cap_strict"
    data_rd = work / "cap_redis"
    for p in (data_hard, data_strict, data_rd):
        p.mkdir(parents=True, exist_ok=True)
    hard_ledger = data_hard / "cap-ledger.jsonl"
    conf_hard = data_hard / "hard.conf"
    conf_hard.write_text(f"threat-ledger-file {hard_ledger}\n")

    with ExitStack() as stack:
        _, p_hard = _live_pair.start(
            stack, "candidate", fr_bin, fr_sha, False, os.environ.copy(), False,
            config=str(conf_hard), extra_args=("--mode", "hardened"), data_dir=data_hard,
        )
        _, p_strict = _live_pair.start(
            stack, "candidate", fr_bin, fr_sha, False, os.environ.copy(), False,
            extra_args=("--mode", "strict"), data_dir=data_strict,
        )
        _, p_rd = _live_pair.start(
            stack, "oracle", rd_bin, rd_sha, False, os.environ.copy(), False, data_dir=data_rd,
        )
        r_hard, c_hard = send_raw_and_read(p_hard, wire)
        r_strict, c_strict = send_raw_and_read(p_strict, wire)
        r_rd, c_rd = send_raw_and_read(p_rd, wire)
        wait_ledger_count(hard_ledger, 1)

    if not r_hard.startswith(b"-ERR") or not c_hard:
        raise AssertionError(f"hardened *2048 should reject and close: {r_hard!r} closed={c_hard}")
    rows = read_ledger_rows(hard_ledger)
    verify_events(rows, "hardened", [(b"*2048\r\n", r_hard)])
    # Both strict FrankenRedis and Redis 7.2.4 parse 2048-arg array and reply -ERR unknown command 'a'
    if c_strict or c_rd or r_strict != r_rd or not r_rd.startswith(b"-ERR unknown command 'a'"):
        raise AssertionError(f"strict vs Redis *2048 mismatch: strict={r_strict!r} redis={r_rd!r}")
    return {"hardened_rejected": True, "strict_matches_redis": True, "hardened_parse_rows": len(rows)}


def result_digest(result: dict) -> str:
    return sha256_hex(json.dumps(result, sort_keys=True).encode())


def run_self_test() -> None:
    """Run the same validator on a well-formed trace and on corruptions of it."""
    verify_replay_targets()
    header = b"*1\r\n"
    error = b"-ERR Protocol error: expected '$', got '!'\r\n"
    expected = [(header, error), (header, error)]
    source, target = REPLAYS[PARSE]
    first = dict(schema_version="fr_threat_ledger_v1", mode="strict", packet_id=1,
                 reason_code=PARSE, input_digest="prefix:4:e53b16c744d67f93",
                 output_digest=fnv64(error), state_digest_before="unavailable",
                 state_digest_after="unavailable", confidence=None,
                 replay_cmd=TEST_PREFIX + target, artifact_refs=[source])
    second = dict(first, packet_id=2)
    verify_events([first, second], "strict", expected)
    controls = {
        "auth only": [dict(row, reason_code=AUTH) for row in (first, second)],
        "lost retry": [second],
        "duplicate": [first, first],
        "reordered": [second, first],
        "extra": [first, second, dict(second, packet_id=3)],
        "wrong prefix": [first, dict(second, input_digest="prefix:4:0000000000000000")],
        "wrong reply": [first, dict(second, output_digest=fnv64(b"+OK\r\n"))],
        "wrong crate": [first, dict(second, replay_cmd=first["replay_cmd"].replace("fr-server", "fr-store"))],
        "mutation": [first, dict(second, state_digest_after="0123456789abcdef")],
    }
    for label, rows in controls.items():
        try:
            verify_events(rows, "strict", expected)
        except AssertionError:
            continue
        raise AssertionError(f"SELF-TEST FAILED: accepted {label}")
    print(f"SELF-TEST PASS: accepted valid trace and rejected {len(controls)} corruptions")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=os.environ.get("FR_BIN"))
    parser.add_argument("--redis-bin", default=os.environ.get("REDIS_BIN"))
    parser.add_argument("--fr-sha256")
    parser.add_argument("--redis-sha256")
    parser.add_argument("--log-jsonl", type=Path)
    parser.add_argument("--work-dir", type=Path, help="retain logs and synthetic ledger files in a new directory")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
        return 0

    bin_argv = []
    if args.bin:
        bin_argv.extend(["--bin", args.bin])
    if args.redis_bin:
        bin_argv.extend(["--redis-bin", args.redis_bin])
    if args.fr_sha256:
        bin_argv.extend(["--fr-sha256", args.fr_sha256])
    if args.redis_sha256:
        bin_argv.extend(["--redis-sha256", args.redis_sha256])
    candidate, oracle = _live_pair.binaries(bin_argv)
    fr_bin, fr_sha = candidate
    rd_bin, rd_sha = oracle
    revision = git_revision()
    verify_replay_targets()
    records: list[dict] = []

    def record(name: str, mode: str, started: float, reason: str, inputs: bytes,
               before: dict, expected: dict, actual: dict) -> None:
        want, got = result_digest(expected), result_digest(actual)
        passed = want == got
        records.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": utc_now(),
            "suite_id": "frame_rejection_audit_gate",
            "test_or_scenario_id": name,
            "mode": mode,
            "seed": 0,
            "revision": revision,
            "candidate_sha256": fr_sha,
            "oracle_sha256": rd_sha,
            "input_digest": sha256_hex(inputs),
            "expected_digest": want,
            "actual_digest": got,
            "state_before": before,
            "state_after": actual,
            "duration_ms": int((time.monotonic() - started) * 1000),
            "outcome": "pass" if passed else "fail",
            "reason_code": reason if passed else "frame_audit_mismatch",
            "exit_code": 0 if passed else 1,
            "replay_cmd": (f'python3 -B scripts/frame_rejection_audit_gate.py --bin "$FR_BIN" '
                           f'--fr-sha256 {fr_sha} --redis-bin "$REDIS_BIN" --redis-sha256 {rd_sha}'),
            "artifact_refs": [str(args.log_jsonl)] if args.log_jsonl else [],
        })
        if passed:
            print(f"PASS {name}: {actual}")
        else:
            print(f"FAIL {name}: expected {expected}, observed {actual}")

    with ExitStack() as stack:
        if args.work_dir:
            work = args.work_dir.resolve()
            work.mkdir(mode=0o700, parents=True, exist_ok=False)
        else:
            work = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="fr-frame-audit-")))
        matrix = [
            ("hardened", "default"),
            ("hardened", "explicit"),
            ("hardened", "disabled"),
            ("strict", "default"),
            ("strict", "explicit"),
            ("strict", "disabled"),
        ]
        for mode, ledger_mode in matrix:
            t0 = time.monotonic()
            res = run_bracketed_scenario(fr_bin, fr_sha, mode, ledger_mode, work)
            enabled = ledger_mode == "explicit" or (mode, ledger_mode) == ("hardened", "default")
            expected = dict(mode=mode, ledger_mode=ledger_mode, file_created=enabled,
                            parser_events=5 if enabled else 0, auth_events=2 if enabled else 0,
                            total_events=7 if enabled else 0)
            record(f"bracketed_{mode}_{ledger_mode}", mode, t0, "frame_audit_ok",
                   f"{mode}:{ledger_mode}:5_invalid_2_auth_eof_partial".encode(),
                   {"mode": mode, "ledger_mode": ledger_mode}, expected, res)

        t0 = time.monotonic()
        rec_res = run_unwritable_recovery_scenario(fr_bin, fr_sha, work)
        recovery = {"retried_before_next_request": 1, "recovered_parser_events": 2}
        record("unwritable_ledger_recovery", "hardened", t0, "unwritable_recovery_ok",
               b"unwritable_dir_then_config_set_recovery", {"ledger_writable": False}, recovery, rec_res)

        t0 = time.monotonic()
        cap_res = run_hardened_array_cap_differential(fr_bin, fr_sha, rd_bin, rd_sha, work)
        cap = {"hardened_rejected": True, "strict_matches_redis": True, "hardened_parse_rows": 1}
        record("hardened_array_cap_vs_strict_and_redis", "strict+hardened", t0, "hardened_cap_parity_ok",
               b"multibulk_2048", {"multibulk_len": 2048}, cap, cap_res)

        for mode in ("strict", "hardened"):
            t0 = time.monotonic()
            streamed = run_streamed_scenario(fr_bin, fr_sha, mode, work)
            record(f"streamed_{mode}", mode, t0, "streamed_rejections_ok",
                   b"SET,HSET,MSET:256KiB:eof,bad,valid", {"payload_bytes": 262144},
                   dict(valid=3, abandoned=3, rejected=3, events=3), streamed)

        t0 = time.monotonic()
        reference = run_partial_mset("oracle", rd_bin, rd_sha, work)
        accepted = dict(connected=True, evicted=0, completed=True)
        evicted = dict(connected=False, evicted=1, completed=False)
        if reference != dict(small=accepted, many=accepted, large=evicted):
            raise AssertionError(f"invalid Redis partial MSET control: {reference}")
        observed = run_partial_mset("candidate", fr_bin, fr_sha, work)
        record("partial_mset_client_limit", "strict", t0, "partial_mset_ok",
               b"2MiB:65536:3/131072,100001/131072,3/4194304", {"redis": reference},
               reference, observed)

        run_self_test()

    if args.log_jsonl is not None:
        args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        out_text = "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records)
        assert_no_secret_leaks(out_text, "log_jsonl")
        args.log_jsonl.write_text(out_text)

    if any(row["outcome"] != "pass" for row in records):
        return 1
    print(
        f"PASS — frame rejection & threat-ledger audit gate verified ({len(records)} scenarios, "
        f"candidate={fr_sha[:12]}, oracle={rd_sha[:12]}, 0 secret leaks)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
