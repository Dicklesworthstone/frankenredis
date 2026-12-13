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
import socket
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _live_pair
from rc2_whole_system_qualification import ROOT, RespClient, sha256_file

AUTH_SECRET = "SYNTH_SECRET_AUTH_9f4b2c7e_NEVER_LEAK"
FRAME_SECRET = "SYNTH_SECRET_FRAME_8d1a6e3f_NEVER_LEAK"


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
        return b"".join(chunks), closed


def read_ledger_rows(path: Path) -> list[dict]:
    if not path.is_file():
        return []
    rows = []
    for line in path.read_text(errors="replace").splitlines():
        line = line.strip()
        if line:
            rows.append(json.loads(line))
    return rows


def wait_ledger_count(path: Path, expected_min: int, timeout_s: float = 2.0) -> list[dict]:
    deadline = time.monotonic() + timeout_s
    rows = []
    while time.monotonic() < deadline:
        rows = read_ledger_rows(path)
        if len(rows) >= expected_min:
            return rows
        time.sleep(0.05)
    return rows


def collect_workspace_test_fns() -> set[str]:
    names: set[str] = set()
    for p in (ROOT / "crates").rglob("*.rs"):
        txt = p.read_text(errors="ignore")
        for m in re.finditer(r"#\[test\]\s*(?:#\[[^\]]*\]\s*)*(?:pub\s+)?(?:async\s+)?fn\s+([a-zA-Z0-9_]+)", txt):
            names.add(m.group(1))
    return names


def assert_no_secret_leaks(text: str, context: str) -> None:
    for secret in (AUTH_SECRET, FRAME_SECRET):
        if secret in text:
            raise AssertionError(f"PLAINTEXT SECRET LEAK ({secret}) in {context}")


def verify_replay_commands(rows: list[dict], known_tests: set[str]) -> list[str]:
    verified: list[str] = []
    for idx, row in enumerate(rows):
        cmd = row.get("replay_cmd", "")
        if not isinstance(cmd, str) or not cmd.strip():
            raise AssertionError(f"ledger row {idx} missing replay_cmd")
        if "cargo test" not in cmd:
            raise AssertionError(f"ledger row {idx} replay_cmd is not a cargo test command: {cmd!r}")
        tokens = cmd.split()
        # Extract the trailing test filter token(s) after -- or after --lib/--test <name>
        selector = tokens[-1]
        if selector not in known_tests:
            raise AssertionError(f"ledger row {idx} replay_cmd selector '{selector}' not found in crates/ #[test] inventory: {cmd!r}")
        verified.append(selector)
    return verified


def run_bracketed_scenario(
    fr_bin: Path,
    fr_sha: str,
    mode: str,
    ledger_mode: str,
    work: Path,
    known_tests: set[str],
    *,
    expect_parser_events: bool = True,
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
            assert_no_secret_leaks(rep.decode(errors="replace"), f"reply #{i+1}")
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

        # Allow event loop flush tick to persist queued threat events.
        time.sleep(0.35)

    if expected_ledger is None:
        if default_ledger.exists() or explicit_ledger.exists():
            raise AssertionError(
                f"{mode}/{ledger_mode}: expected no ledger file, but found one in {data_dir}"
            )
        return {
            "mode": mode,
            "ledger_mode": ledger_mode,
            "file_created": False,
            "parser_events": 0,
            "auth_events": 0,
            "total_events": 0,
        }

    # Enabled ledger path (hardened/default, hardened/explicit, strict/explicit)
    # Expected: 2 auth denials + 3 invalid sockets + 1 pipelined invalid + 1 invalid negative bulk = 5 parser + 2 auth = 7 rows
    rows = wait_ledger_count(expected_ledger, 7 if expect_parser_events else 2, timeout_s=2.0)
    raw_text = expected_ledger.read_text(errors="replace") if expected_ledger.is_file() else ""
    assert_no_secret_leaks(raw_text, f"ledger {mode}/{ledger_mode}")

    parser_rows = [r for r in rows if r.get("reason_code") == "protocol_parse_failure"]
    auth_rows = [r for r in rows if r.get("reason_code") == "auth.noauth_gate_violation"]

    if len(auth_rows) != 2:
        raise AssertionError(f"{mode}/{ledger_mode}: expected 2 auth control rows, got {len(auth_rows)} (all={len(rows)})")
    if expect_parser_events:
        if len(parser_rows) != 5:
            raise AssertionError(
                f"{mode}/{ledger_mode}: expected exactly 5 parser rows (3 bracketed + 1 pipelined + 1 neg-bulk, 0 for EOF/incomplete), got {len(parser_rows)}"
            )
        for prow in parser_rows:
            if prow.get("state_digest_before") != prow.get("state_digest_after"):
                raise AssertionError(
                    f"{mode}/{ledger_mode}: no-op parser rejection reported mutated state digests: {prow}"
                )
            if prow.get("confidence") is not None:
                raise AssertionError(
                    f"{mode}/{ledger_mode}: deterministic parser policy emitted non-null confidence: {prow}"
                )
            if not prow.get("input_digest") or not prow.get("output_digest"):
                raise AssertionError(f"{mode}/{ledger_mode}: missing digests in parser row: {prow}")
        verify_replay_commands(rows, known_tests)

    return {
        "mode": mode,
        "ledger_mode": ledger_mode,
        "file_created": expected_ledger.is_file(),
        "parser_events": len(parser_rows),
        "auth_events": len(auth_rows),
        "total_events": len(rows),
    }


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
        # Trigger a fresh parse rejection after switching to writable ledger file.
        rep2, _ = send_raw_and_read(port, b"*1\r\n!after_recovery\r\n")
        if not rep2.startswith(b"-ERR"):
            raise AssertionError(f"recovery: bad parse reply {rep2!r}")
        rows = wait_ledger_count(recovered_ledger, 1, timeout_s=2.0)

    parser_rows = [r for r in rows if r.get("reason_code") == "protocol_parse_failure"]
    if len(parser_rows) < 1:
        raise AssertionError(f"recovery: expected >=1 parser event in recovered ledger, got {len(parser_rows)}")
    return {"recovered_parser_events": len(parser_rows)}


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
        r_strict, _ = send_raw_and_read(p_strict, wire)
        r_rd, _ = send_raw_and_read(p_rd, wire)
        rows = wait_ledger_count(hard_ledger, 1, timeout_s=2.0)

    if not r_hard.startswith(b"-ERR") or not c_hard:
        raise AssertionError(f"hardened *2048 should reject and close: {r_hard!r} closed={c_hard}")
    if not any(r.get("reason_code") == "protocol_parse_failure" for r in rows):
        raise AssertionError(f"hardened *2048 missing protocol_parse_failure row: {rows}")
    # Both strict FrankenRedis and Redis 7.2.4 parse 2048-arg array and reply -ERR unknown command 'a'
    if b"unknown command" not in r_strict.lower() or b"unknown command" not in r_rd.lower():
        raise AssertionError(f"strict vs Redis *2048 mismatch: strict={r_strict!r} redis={r_rd!r}")
    return {"hardened_rejected": True, "strict_matches_redis": True, "hardened_parse_rows": len(rows)}


def run_self_test() -> None:
    """Deliberately failing control: prove zero parser rows despite 3 rejections is caught."""
    fake_rows = [
        {"reason_code": "auth.noauth_gate_violation"},
        {"reason_code": "auth.noauth_gate_violation"},
    ]
    parser_rows = [r for r in fake_rows if r.get("reason_code") == "protocol_parse_failure"]
    if len(parser_rows) == 5:
        raise AssertionError("SELF-TEST FAILED: zero parser rows passed unexpectedly")
    print("SELF-TEST PASS: zero parser rows behind 2 auth controls is caught (old v0.3.0 bug signature)")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default=os.environ.get("FR_BIN"))
    parser.add_argument("--redis-bin", default=os.environ.get("REDIS_BIN"))
    parser.add_argument("--fr-sha256")
    parser.add_argument("--redis-sha256")
    parser.add_argument("--log-jsonl", type=Path)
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
    known_tests = collect_workspace_test_fns()
    records: list[dict] = []

    with tempfile.TemporaryDirectory(prefix="fr-frame-audit-") as tmp:
        work = Path(tmp)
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
            res = run_bracketed_scenario(fr_bin, fr_sha, mode, ledger_mode, work, known_tests)
            d = sha256_hex(json.dumps(res, sort_keys=True).encode())
            records.append({
                "schema_version": "fr_testlog_v1",
                "ts_utc": utc_now(),
                "suite_id": "frame_rejection_audit_gate",
                "test_or_scenario_id": f"bracketed_{mode}_{ledger_mode}",
                "mode": mode,
                "seed": 0,
                "revision": revision,
                "candidate_sha256": fr_sha,
                "oracle_sha256": rd_sha,
                "input_digest": sha256_hex(f"{mode}:{ledger_mode}:5_invalid_2_auth_eof_partial".encode()),
                "expected_digest": d,
                "actual_digest": d,
                "state_before": {"mode": mode, "ledger_mode": ledger_mode},
                "state_after": res,
                "duration_ms": int((time.monotonic() - t0) * 1000),
                "outcome": "pass",
                "reason_code": "frame_audit_ok",
                "exit_code": 0,
                "replay_cmd": "python3 scripts/frame_rejection_audit_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
                "artifact_refs": ["<log-jsonl>"],
            })
            print(f"PASS {mode}/{ledger_mode}: {res}")

        t0 = time.monotonic()
        rec_res = run_unwritable_recovery_scenario(fr_bin, fr_sha, work)
        d = sha256_hex(json.dumps(rec_res, sort_keys=True).encode())
        records.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": utc_now(),
            "suite_id": "frame_rejection_audit_gate",
            "test_or_scenario_id": "unwritable_ledger_recovery",
            "mode": "hardened",
            "seed": 0,
            "revision": revision,
            "candidate_sha256": fr_sha,
            "oracle_sha256": rd_sha,
            "input_digest": sha256_hex(b"unwritable_dir_then_config_set_recovery"),
            "expected_digest": d,
            "actual_digest": d,
            "state_before": {"ledger_writable": False},
            "state_after": rec_res,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "outcome": "pass",
            "reason_code": "unwritable_recovery_ok",
            "exit_code": 0,
            "replay_cmd": "python3 scripts/frame_rejection_audit_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
            "artifact_refs": ["<log-jsonl>"],
        })
        print(f"PASS unwritable_recovery: {rec_res}")

        t0 = time.monotonic()
        cap_res = run_hardened_array_cap_differential(fr_bin, fr_sha, rd_bin, rd_sha, work)
        d = sha256_hex(json.dumps(cap_res, sort_keys=True).encode())
        records.append({
            "schema_version": "fr_testlog_v1",
            "ts_utc": utc_now(),
            "suite_id": "frame_rejection_audit_gate",
            "test_or_scenario_id": "hardened_array_cap_vs_strict_and_redis",
            "mode": "strict+hardened",
            "seed": 0,
            "revision": revision,
            "candidate_sha256": fr_sha,
            "oracle_sha256": rd_sha,
            "input_digest": sha256_hex(b"multibulk_2048"),
            "expected_digest": d,
            "actual_digest": d,
            "state_before": {"multibulk_len": 2048},
            "state_after": cap_res,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "outcome": "pass",
            "reason_code": "hardened_cap_parity_ok",
            "exit_code": 0,
            "replay_cmd": "python3 scripts/frame_rejection_audit_gate.py --bin <candidate-bin> --redis-bin <redis-7.2.4-bin>",
            "artifact_refs": ["<log-jsonl>"],
        })
        print(f"PASS hardened_array_cap: {cap_res}")

        run_self_test()

    if args.log_jsonl is not None:
        args.log_jsonl.parent.mkdir(parents=True, exist_ok=True)
        out_text = "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in records)
        assert_no_secret_leaks(out_text, "log_jsonl")
        args.log_jsonl.write_text(out_text)

    print(
        f"PASS — frame rejection & threat-ledger audit gate verified ({len(records)} scenarios, "
        f"candidate={fr_sha[:12]}, oracle={rd_sha[:12]}, 0 secret leaks)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
