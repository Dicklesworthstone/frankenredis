#!/usr/bin/env python3
"""Exercise fr_status.py on isolated FrankenRedis processes. Emit redacted JSON lines."""
import argparse
from contextlib import ExitStack, closing, redirect_stdout
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import time
import unittest

import _live_pair
import fr_status
from rc2_whole_system_qualification import (
    RespClient, parse_info_map, reserve_ports, sha256_file, stop_proc, wait_until,
)


class StatusTests(unittest.TestCase):
    def test_numeric_fields(self):
        self.assertEqual(fr_status.number("0"), 0)
        self.assertEqual(fr_status.number(str(2**64 - 1)), 2**64 - 1)
        for value in (None, "-1", "", "1e3", str(2**64), "NaN", "９"):
            self.assertIsNone(fr_status.number(value))
        for value in ("p99=NaN", "p99=1,p99=2", "p99=inf", "p90=1"):
            self.assertIsNone(fr_status.percentile(value))
        self.assertEqual(fr_status.percentile("p50=1,p99=3.25"), 3.25)
        with self.assertRaises(fr_status.Unavailable):
            fr_status.fields(b"role:master\r\nrole:slave\r\n")

    def test_missing_unsupported_and_counter_reset(self):
        info = dict(redis_version="7.2.4", redis_mode="standalone", role="master",
                    uptime_in_seconds="1", connected_slaves="0", loading="0",
                    master_repl_offset="1", used_memory="40", maxmemory="80",
                    aof_enabled="0", rdb_last_bgsave_status="ok")
        for value in (str(2**64 - 1), "0"):
            row = fr_status.observations(dict(info, evicted_keys=value), {}, 0)
            self.assertEqual(row["metrics"]["evicted_keys_total"], int(value))
            self.assertEqual(row["metrics"]["memory_used_pct"], 50)
            self.assertEqual(row["state"], "healthy")
        for key in ("master_repl_offset", "used_memory", "aof_enabled", "loading"):
            row = fr_status.observations({k: v for k, v in info.items() if k != key}, {}, 0)
            self.assertEqual(row["state"], "unknown")
        for version in ("", "7.4.0", "7.2.4-private"):
            with self.assertRaisesRegex(fr_status.Unavailable, "unsupported_version"):
                fr_status.observations(dict(info, redis_version=version), {}, 0)
        row = fr_status.observations(dict(info, used_memory="80", aof_enabled="1",
                                         aof_last_write_status="err",
                                         aof_last_bgrewrite_status="ok"), {}, 0)
        self.assertEqual(row["state"], "degraded")
        self.assertEqual(row["reasons"], ["aof_last_write_status", "memory_limit"])

    def test_stale_and_backoff(self):
        row = dict(sampled_ms=100, expires_ms=200, state="healthy", schema=fr_status.SCHEMA)
        self.assertEqual(fr_status.state_at(row, 100), "healthy")
        self.assertEqual(fr_status.state_at(row, 99), "unknown")
        self.assertEqual(fr_status.state_at(row, 200), "unknown")
        self.assertEqual(fr_status.state_at(dict(row, schema="v2"), 100), "unknown")
        self.assertEqual([fr_status.next_delay(1, n) for n in (1, 2, 3, 10, 10000, 0)],
                         [1, 2, 4, 60, 60, 1])

    def test_frame_limits_and_deadline(self):
        for frame, reason in [(b"$262145\r\n", "reply_too_large"),
                              (b"$1\r\naXX", "invalid_reply"),
                              (b"-NOPERM private-marker\r\n", "restricted")]:
            a, b = socket.socketpair()
            with a, b:
                b.sendall(frame)
                with self.assertRaisesRegex(fr_status.Unavailable, "^" + reason + "$"):
                    fr_status.request(a, time.monotonic() + 1, fr_status.INFO)
        a, b = socket.socketpair()
        with a, b:
            b.sendall(b"$40\r\nunfinished")
            start = time.monotonic()
            with self.assertRaises(TimeoutError):
                fr_status.request(a, start + 0.05, fr_status.INFO)
            self.assertLess(time.monotonic() - start, 1)

    def test_quorum_requires_complete_consistent_replies(self):
        success = b"+OK 2 usable Sentinels. Quorum and failover authorization can be reached\r\n"
        line = "name=hidden,status=ok,address=localhost:1,slaves=0,sentinels=3"
        one = dict(redis_mode="sentinel", sentinel_masters="1", master0=line)
        for reply, reason in [
                (b"+OK\r\n", "invalid_quorum_reply"),
                (b"$3\r\n123\r\n", "invalid_quorum_reply"),
                (b"-NOQUORUM 1 usable Sentinels. hidden\r\n", "invalid_quorum_reply"),
                (b"-NOPERM hidden\r\n", "restricted"),
                (success.replace(b"2 usable", b"0 usable"), "invalid_quorum_reply"),
                (success.replace(b"2 usable", b"1 usable"), "inconsistent_quorum"),
                (success.replace(b"2 usable", b"4 usable"), "inconsistent_quorum"),
                (success + b"+OK\r\n", "invalid_quorum_reply")]:
            with self.subTest(reply=reply):
                a, b = socket.socketpair()
                with a, b:
                    b.sendall(reply)
                    with self.assertRaisesRegex(fr_status.Unavailable, "^" + reason + "$"):
                        fr_status.sentinel_quorums(a, time.monotonic() + 1, one)
        for info in (dict(one, sentinel_masters="0"), dict(one, sentinel_masters="1025"),
                     dict(one, sentinel_masters="2"), dict(one, master1=line),
                     dict(one, sentinel_masters="2", master1=line),
                     dict(one, master0=line.replace("status=ok", "status=ok,status=odown")),
                     dict(one, master0="status=ok,sentinels=3")):
            with self.assertRaisesRegex(fr_status.Unavailable, "^incomplete_sentinel$"):
                fr_status.sentinel_quorums(None, time.monotonic() + 1, info)

    def test_quorum_keeps_name_bytes_private_and_exact(self):
        name = b"west,\xc3\xa9-\xff"
        info = fr_status.fields(b"redis_mode:sentinel\r\nsentinel_masters:1\r\nmaster0:name=" + name
                                + b",status=ok,address=localhost:1,slaves=0,sentinels=1\r\n")
        a, b = socket.socketpair()
        with a, b:
            b.settimeout(1)
            b.sendall(b"+OK 1 usable Sentinels. Quorum and failover authorization can be reached\r\n")
            self.assertEqual(fr_status.sentinel_quorums(a, time.monotonic() + 1, info), [(1, False, False)])
            a.shutdown(socket.SHUT_WR)
            with b.makefile("rb") as stream:
                self.assertEqual(stream.read(), b"*3\r\n$8\r\nSENTINEL\r\n$8\r\nCKQUORUM\r\n$9\r\n" + name + b"\r\n")


def require(condition, label):
    if not condition:
        raise AssertionError(label)


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def exercise(binary):
    binary_hash = sha256_file(binary)
    password = secrets.token_hex(16)
    user = "private-observer"
    marker = "private-primary"
    script = Path(fr_status.__file__).resolve()
    seen = set()

    def check(label, row, expected, reference):
        raw = json.dumps(row)
        for secret in (password, user, marker, "private-key", "private-value", "127.0.0.1",
                       "sentinel.conf", str(binary), "run_id", "master_replid"):
            require(secret not in raw, "unredacted sample")
        now = time.time_ns() // 1_000_000
        fresh = fr_status.state_at(row, now)
        stale = fr_status.state_at(row, row["expires_ms"])
        print(json.dumps(dict(scenario=label, binary_sha256=binary_hash, expected=expected,
                              observed=fresh, at_expiry=stale, reference=reference,
                              reference_sha256=digest(reference), sample_sha256=digest(row),
                              sample=row), sort_keys=True), flush=True)
        require(fresh == expected == row["state"], label + " state")
        require(stale == "unknown", label + " expired observation")
        for name, value in reference.items():
            require(row["metrics"][name] == value, label + " " + name)
        require(label not in seen, "duplicate scenario")
        seen.add(label)

    def read(port, expected=0):
        return fr_status.poll("127.0.0.1", port, user, password, 1, 15, expected)

    def launch(port=None, extra=()):
        with redirect_stdout(sys.stderr):
            proc, port = _live_pair.start(stack, "candidate", binary, binary_hash,
                                          False, None, True, port=port, extra_args=extra)
        admin = stack.enter_context(closing(RespClient(port, timeout=2)))
        admin.cmd_ok("ACL", "SETUSER", user, "reset", "on", ">" + password, "-@all", "+info")
        return proc, port, admin

    def replication(client):
        return parse_info_map(client.cmd_ok("INFO", "replication"))

    def replica_check(label, port, admin, expected, role):
        before = replication(admin)
        row = read(port, int(role == "master"))
        after = replication(admin)
        require(row["role"] == before["role"] == after["role"] == role, label + " role")
        key = "master_repl_offset" if role == "master" else "slave_repl_offset"
        offset = row["metrics"]["offset_bytes"]
        require(int(before[key]) <= offset <= int(after[key]), label + " offset")
        reference = {"connected_replicas": int(after["connected_slaves"]),
                     "backlog_capacity_bytes": int(after["repl_backlog_size"])}
        if before[key] == after[key]:
            reference["offset_bytes"] = int(after[key])
            reference["backlog_bytes"] = int(after["repl_backlog_histlen"])
        if role == "slave":
            reference["primary_link"] = after["master_link_status"]
        check(label, row, expected, reference)

    with ExitStack() as stack:
        primary, port, admin = launch()
        admin.cmd_ok("SET", "private-key", "private-value")
        require(admin.cmd_ok("GET", "private-key") == b"private-value", "seed data")
        with closing(RespClient(port, timeout=2)) as observer:
            observer.cmd_ok("AUTH", user, password)
            for command in [("GET", "private-key"), ("SET", "private-key", "wrong")]:
                kind, error = observer.cmd(*command)
                require(kind == "-" and error.startswith("NOPERM"), "observer ACL")
        with closing(RespClient(port, timeout=2)) as monitor:
            monitor.cmd_ok("MONITOR")
            row = read(port)
            admin.cmd_ok("ECHO", "end-of-observation")
            verbs = []
            for _ in range(5):
                _, line = monitor.read_reply()
                match = re.search(r'\] "([A-Z]+)"', line)
                require(match is not None, "monitor record")
                if match[1] == "ECHO":
                    break
                verbs.append(match[1])
            else:
                raise AssertionError("monitor end marker missing")
            require(verbs == ["AUTH", "INFO"], "unexpected observer command")
        require(row["metrics"]["get_p99_us"] is not None, "seed latency missing")
        memory = parse_info_map(admin.cmd_ok("INFO", "memory"))
        check("standalone", row, "healthy", {"max_bytes": int(memory["maxmemory"])})
        wrong = fr_status.poll("127.0.0.1", port, user, password, 1, 15, check_quorum=True)
        require(wrong["reasons"] == ["expected_sentinel"] and not wrong["metrics"], "wrong endpoint")
        check("quorum-wrong-endpoint", wrong, "unknown", {})
        admin.cmd_ok("ACL", "SETUSER", user, "-info")
        denied = read(port)
        require(denied["reasons"] == ["restricted"] and not denied["metrics"], "ACL denial")
        check("info-denied", denied, "unknown", {})
        admin.cmd_ok("ACL", "SETUSER", user, "+info")
        check("access-restored", read(port), "healthy", {"connected_replicas": 0})

        def attach(replica_port=None):
            proc, p, client = launch(replica_port)
            client.cmd_ok("REPLICAOF", "127.0.0.1", str(port))
            wait_until("replica received seed", lambda: client.cmd_ok("GET", "private-key")
                       == b"private-value", timeout=12)
            wait_until("online replica", lambda: "state=online" in
                       replication(admin).get("slave0", ""), timeout=8)
            return proc, p, client

        replica, rp, reader = attach()
        replica_check("primary", port, admin, "healthy", "master")
        replica_check("replica", rp, reader, "healthy", "slave")
        stop_proc(replica)
        wait_until("replica detached", lambda: replication(admin)["connected_slaves"] == "0",
                   timeout=8)
        replica_check("replica-lost", port, admin, "degraded", "master")
        replica, rp, reader = attach(rp)
        replica_check("replica-returned", rp, reader, "healthy", "slave")
        replica_check("primary-recovered", port, admin, "healthy", "master")

        sp = reserve_ports(1)[0]
        conf = Path(tempfile.mkdtemp(prefix="fr-status-")) / "sentinel.conf"
        with conf.open("x") as stream:
            stream.write(f"port {sp}\nsentinel monitor {marker} 127.0.0.1 {port} 2\n"
                         f"sentinel down-after-milliseconds {marker} 1300\n")
        _, _, sentinel = launch(sp, ("--sentinel", "--config", str(conf)))

        def sentinel_check(label, down):
            status = b"status=sdown" if down else b"status=ok"
            # Keep the independent INFO check. On timeout report only the
            # observed states, since raw Sentinel replies identify the primary.
            counts = {}

            def observed():
                info = sentinel.cmd_ok("INFO", "sentinel")
                state = next((s for s in ("ok", "sdown", "odown")
                              if b"status=" + s.encode() in info), "other")
                counts[state] = counts.get(state, 0) + 1
                return status in info

            try:
                wait_until(label, observed, timeout=12)
            except TimeoutError as exc:
                raise TimeoutError(f"{label} timed out with INFO states {counts}") from exc
            row = read(sp)
            check(label, row, "degraded" if down else "healthy",
                  {"monitored_primaries": 1, "primaries_down": int(down)})
            require(row["role"] == "sentinel", "sentinel role")

        sentinel_check("sentinel", False)

        def verify_quorum(label, expected, reasons, reference):
            result = subprocess.run(
                [sys.executable, "-B", str(script), "--port", str(sp), "--user", user, "--check-quorum"],
                env=dict(os.environ, FR_STATUS_PASSWORD=password), capture_output=True, timeout=5)
            try:
                sample = json.loads(result.stdout)
            except ValueError:
                raise AssertionError(label + " invalid JSON") from None
            check(label, sample, expected, reference)
            require(result.returncode == {"healthy": 0, "degraded": 1, "unknown": 2}[expected]
                    and not result.stderr, label + " CLI exit")
            require(sample["reasons"] == reasons, label + " reasons")
            if expected == "unknown":
                require(not sample["metrics"], label + " partial metrics")

        verify_quorum("quorum-denied", "unknown", ["restricted"], {})
        sentinel.cmd_ok("ACL", "SETUSER", user, "+sentinel|ckquorum")
        with closing(RespClient(sp, timeout=2)) as observer:
            observer.cmd_ok("AUTH", user, password)
            kind, error = observer.cmd("SENTINEL", "MYID")
            require(kind == "-" and error.startswith("NOPERM"), "observer got unrelated Sentinel access")
            kind, error = observer.cmd("SENTINEL", "CKQUORUM", marker)
            require(kind == "-" and error.startswith("NOQUORUM 1 usable"), "configured quorum")
        reference = dict(monitored_primaries=1, primaries_down=0, min_usable_sentinels=1,
                         quorums_unreachable=1, majorities_unreachable=0)
        verify_quorum("quorum-unreachable", "degraded", ["sentinel_no_quorum"], reference)
        _, second, _ = launch()
        other = marker + ",secondary"
        sentinel.cmd_ok("SENTINEL", "MONITOR", other, "127.0.0.1", str(second), "1")
        verify_quorum("quorum-mixed", "degraded", ["sentinel_no_quorum"],
                      dict(reference, monitored_primaries=2))
        sentinel.cmd_ok("SENTINEL", "REMOVE", other)
        sentinel.cmd_ok("SENTINEL", "SET", marker, "quorum", "1")
        verify_quorum("quorum-recovered", "healthy", [], dict(reference, quorums_unreachable=0))
        sentinel.cmd_ok("SENTINEL", "SET", marker, "quorum", "2")
        stop_proc(primary)
        sentinel_check("sentinel-down", True)
        verify_quorum("quorum-and-primary-down", "degraded", ["primary_down", "sentinel_no_quorum"],
                      dict(reference, primaries_down=1))
        sentinel.cmd_ok("ACL", "SETUSER", user, "-sentinel|ckquorum")
        wait_until("link down", lambda: replication(reader)["master_link_status"] == "down",
                   timeout=8)
        replica_check("primary-lost", rp, reader, "degraded", "slave")
        cli = [sys.executable, "-B", str(script), "--port", str(port), "--user", user,
               "--watch", "1", "--count", "5", "--timeout", "0.5"]
        env = dict(os.environ, FR_STATUS_PASSWORD=password)
        # Restart only after the third observation. The same process must
        # reconnect with its ACL identity and reset its delay after recovery.
        with subprocess.Popen(cli, env=env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, bufsize=0) as watcher:
            try:
                captured = bytearray()
                started = time.monotonic()
                deadline = started + 8
                arrivals_ms = []
                while captured.count(b"\n") < 3:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not select.select([watcher.stdout], [], [], remaining)[0]:
                        # Preserve timing evidence even if the child never emits
                        # a complete record. Raw diagnostics may contain secrets.
                        raise AssertionError(f"watch stalled after {time.monotonic() - started:.3f}s "
                                             f"exit={watcher.poll()} bytes={len(captured)} "
                                             f"arrivals_ms={arrivals_ms}")
                    chunk = os.read(watcher.stdout.fileno(), 8192)
                    require(chunk and len(captured) + len(chunk) <= 32768, "missing or excessive watch output")
                    arrivals_ms.extend([round((time.monotonic() - started) * 1000)] * chunk.count(b"\n"))
                    captured.extend(chunk)
                primary, port, admin = launch(port)
                rest, errors = watcher.communicate(timeout=10)
                require(watcher.returncode == 0 and not errors, "watch exit or diagnostic")
                captured.extend(rest)
            finally:
                stop_proc(watcher)
        try:
            rows = [json.loads(line) for line in captured.splitlines()]
        except (ValueError, UnicodeError):
            raise AssertionError("invalid watch JSON") from None
        require([r["next_poll_s"] for r in rows] == [1, 2, 4, 1, None], "retry delays")
        for i, retry in enumerate(rows[:3]):
            require(retry["duration_ms"] < 600 and not retry["metrics"], "retry budget")
            if i:
                delta = retry["sampled_ms"] - rows[i - 1]["sampled_ms"]
                require(i * 1000 - 5 <= delta <= i * 1000 + 1000, "observed retry time")
            check(f"disconnected-{i}", retry, "unknown", {})
        check("restarted", rows[3], "healthy", {})
        check("watch-resumed", rows[4], "healthy", {})
        sentinel_check("sentinel-recovered", False)

        cp, bus = reserve_ports(2)
        _, _, cluster = launch(cp, ("--cluster-enabled", "yes", "--cluster-port", str(bus)))
        restricted = read(cp)
        require(restricted["reasons"] == ["restricted"], "cluster ACL")
        check("cluster-denied", restricted, "unknown", {})
        cluster.cmd_ok("ACL", "SETUSER", user, "+cluster|info")
        raw = parse_info_map(cluster.cmd_ok("CLUSTER", "INFO"))
        require(raw["cluster_state"] == "fail", "unassigned cluster")
        check("cluster-unassigned", read(cp), "degraded",
              {"cluster_state": "fail", "assigned_slots": int(raw["cluster_slots_assigned"])})
        cluster.cmd_ok("CLUSTER", "ADDSLOTSRANGE", "0", "16383")
        assigned = parse_info_map(cluster.cmd_ok("CLUSTER", "INFO"))
        require(assigned["cluster_state"] == "ok" and assigned["cluster_slots_assigned"] == "16384",
                "cluster bootstrap")
        check("cluster-assigned", read(cp), "healthy",
              {"cluster_state": "ok", "assigned_slots": 16384})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, required=True, help="FrankenRedis server executable")
    args = parser.parse_args()
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(StatusTests)
    if not unittest.TextTestRunner().run(suite).wasSuccessful():
        sys.exit(1)
    exercise(args.bin.resolve())
