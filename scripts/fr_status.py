#!/usr/bin/env python3
"""Poll a Redis 7.2 endpoint for a small, read-only operator view. See README."""
import argparse
from contextlib import ExitStack
import ipaddress
import json
import math
import os
import re
import socket
import ssl
import sys
import time

from _respread import add_tls_options, client_tls_context, encode_command


SCHEMA = "fr_status_v1"
INFO = ("INFO", "server", "clients", "memory", "persistence", "stats",
        "replication", "cluster", "sentinel", "latencystats")
MAX_BYTES = 256 * 1024
MAX_PEERS = 1024


class Unavailable(Exception):
    """Only fixed reason codes cross this boundary."""


def remaining(deadline):
    seconds = deadline - time.monotonic()
    if seconds <= 0:
        raise TimeoutError
    return seconds


def quorum_reply(head):
    """Decode the two independent reasons in Redis 7.2 SENTINEL CKQUORUM."""
    match = re.fullmatch(rb"(\+OK|-NOQUORUM) ([1-9][0-9]{0,9}) usable Sentinels\. (.+)", head)
    if not match:
        raise Unavailable("invalid_quorum_reply")
    prefix, count, detail = match.groups()
    quorum = b"Not enough available Sentinels to reach the specified quorum for this master"
    majority = b"Not enough available Sentinels to reach the majority and authorize a failover"
    if prefix == b"+OK" and detail == b"Quorum and failover authorization can be reached":
        return int(count), False, False
    if prefix == b"-NOQUORUM" and detail in (quorum, majority, quorum + b". " + majority):
        return int(count), quorum in detail, majority in detail
    raise Unavailable("invalid_quorum_reply")


def request(sock, deadline, args):
    """Bound each RESP frame and share the poll deadline across all commands."""
    sock.settimeout(remaining(deadline))
    sock.sendall(encode_command(args))
    data = bytearray()

    def receive(limit):
        sock.settimeout(remaining(deadline))
        chunk = sock.recv(limit)
        if not chunk:
            raise Unavailable("disconnected")
        data.extend(chunk)

    while b"\r\n" not in data:
        if len(data) >= 1024:
            raise Unavailable("invalid_reply")
        receive(1024 - len(data))
    head, _, body = data.partition(b"\r\n")
    if args[:2] == ("SENTINEL", "CKQUORUM") and (
            not head.startswith(b"-") or head.startswith(b"-NOQUORUM ")):
        if body:
            raise Unavailable("invalid_quorum_reply")
        return quorum_reply(head)
    if head.startswith(b"-"):
        code = bytes(head[1:].split(b" ", 1)[0])
        raise Unavailable({
            b"NOPERM": "restricted", b"WRONGPASS": "authentication_failed",
            b"NOAUTH": "authentication_required", b"LOADING": "loading",
        }.get(code, "server_error"))
    if args[0] == "AUTH":
        if head != b"+OK" or body:
            raise Unavailable("invalid_reply")
        return None
    if not re.fullmatch(rb"\$[0-9]{1,10}", head):
        raise Unavailable("invalid_reply")
    size = int(head[1:])
    if size > MAX_BYTES:
        raise Unavailable("reply_too_large")
    data = body
    while len(data) < size + 2:
        receive(min(16384, size + 2 - len(data)))
    if len(data) != size + 2 or not data.endswith(b"\r\n"):
        raise Unavailable("invalid_reply")
    return bytes(data[:-2])


def fields(payload):
    result = {}
    # Preserve bytes in Sentinel names for CKQUORUM. The other fields are
    # projected through ASCII-only parsers before appearing in a sample.
    for line in payload.decode("latin-1").split("\r\n"):
        if not line or line.startswith("#"):
            continue
        key, sep, value = line.partition(":")
        if not sep or key in result:
            raise Unavailable("invalid_reply")
        result[key] = value
    return result


def member(line, name):
    prefix = name + "="
    values = [part[len(prefix):] for part in line.split(",") if part.startswith(prefix)]
    return values[0] if len(values) == 1 else None


def number(raw):
    if raw and re.fullmatch(r"[0-9]{1,20}", raw):
        value = int(raw)
        if value < 1 << 64:
            return value
    return None


def percentile(line):
    raw = member(line, "p99")
    if raw and re.fullmatch(r"[0-9]{1,20}(\.[0-9]{1,6})?", raw):
        return float(raw)
    return None


def choice(raw, *allowed):
    return raw if raw in allowed else None


def sentinel_quorums(sock, deadline, info):
    """Use only the monitored names in this poll. Never put names in the sample."""
    if info.get("redis_mode") != "sentinel":
        raise Unavailable("expected_sentinel")
    count = number(info.get("sentinel_masters"))
    if (not count or count > MAX_PEERS
            or sum(bool(re.fullmatch(r"master[0-9]+", k)) for k in info) != count):
        raise Unavailable("incomplete_sentinel")
    groups = {}
    for i in range(count):
        # A name may contain a comma. Split at the actual status suffix.
        line = info.get(f"master{i}", "")
        label, sep, suffix = line.rpartition(",status=")
        name = label.removeprefix("name=").encode("latin-1")
        voters = number(member(suffix, "sentinels"))
        if (not sep or not label.startswith("name=") or not name or name in groups or not voters
                or member(line, "status") not in ("ok", "sdown", "odown")):
            raise Unavailable("incomplete_sentinel")
        groups[name] = voters
    results = []
    for name, voters in groups.items():
        result = request(sock, deadline, ("SENTINEL", "CKQUORUM", name))
        usable, _, no_majority = result
        # Membership can change between INFO and CKQUORUM. Do not mix
        # observations that disagree on whether a majority is reachable.
        if usable > voters or no_majority != (2 * usable <= voters):
            raise Unavailable("inconsistent_quorum")
        results.append(result)
    return results


def ledger_metrics(info):
    """Keep ledger paths, event contents and server-supplied errors out of samples."""
    enabled = choice(info.get("fr_ledger_enabled"), "0", "1")
    last = choice(info.get("fr_ledger_last_write_status"), "none", "ok", "err")
    failures = number(info.get("fr_ledger_write_failures"))
    pending = number(info.get("fr_ledger_unflushed"))
    dropped = number(info.get("fr_ledger_dropped_unwritten"))
    if None in (enabled, last, failures, pending, dropped):
        raise Unavailable("incomplete_ledger")
    if (enabled == "0" and last != "none") or (last == "err" and not failures):
        raise Unavailable("inconsistent_ledger")
    return dict(ledger_enabled=enabled == "1", ledger_last_write_status=last,
                ledger_write_failures=failures, ledger_unflushed=pending,
                ledger_dropped_unwritten=dropped)


def observations(info, cluster, expect_replicas, *, quorums=None, check_ledger=False):
    """Project typed values only. Raw server strings can contain sensitive data."""
    version = info.get("redis_version", "")
    if not re.fullmatch(r"7\.2\.[0-9]{1,3}", version):
        raise Unavailable("unsupported_version")
    mode = choice(info.get("redis_mode"), "standalone", "cluster", "sentinel")
    role = choice(info.get("role"), "master", "slave")
    if mode == "sentinel":
        role = "sentinel"
    if mode is None or role is None:
        raise Unavailable("unknown_topology")

    def count(key):
        return number(info.get(key))

    metrics = {
        "uptime_s": count("uptime_in_seconds"),
        "connected_clients": count("connected_clients"),
        "blocked_clients": count("blocked_clients"),
        "used_bytes": count("used_memory") or None,
        "rss_bytes": count("used_memory_rss") or None,
        "max_bytes": count("maxmemory"),
        "evicted_keys_total": count("evicted_keys"),
        "lazyfree_pending_objects": count("lazyfree_pending_objects"),
        "lazyfreed_objects": count("lazyfreed_objects"),
        "cached_scripts": count("number_of_cached_scripts"),
        "functions": count("number_of_functions"),
        "libraries": count("number_of_libraries"),
        "commands_per_s": count("instantaneous_ops_per_sec"),
        "get_p99_us": percentile(info.get("latency_percentiles_usec_get", "")),
        "set_p99_us": percentile(info.get("latency_percentiles_usec_set", "")),
        # A normal Redis INFO reply does not contain these observations.
        "ledger_write_failures": None,
        "recovery_outcome": None,
    }
    missing, faults = [], []
    if metrics["uptime_s"] is None:
        missing.append("missing_uptime")
    if check_ledger:
        metrics.update(ledger_metrics(info))
        if not metrics["ledger_enabled"]:
            faults.append("ledger_disabled")
        elif metrics["ledger_last_write_status"] == "none":
            missing.append("ledger_untested")
        elif metrics["ledger_last_write_status"] == "err":
            faults.append("ledger_write_failed")
        if metrics["ledger_dropped_unwritten"]:
            faults.append("ledger_events_lost")
    if mode == "sentinel":
        masters = count("sentinel_masters")
        tilt = choice(info.get("sentinel_tilt"), "0", "1")
        metrics.update(monitored_primaries=masters, tilt=None if tilt is None else tilt == "1",
                       queued_scripts=count("sentinel_scripts_queue_length"))
        if tilt is None or not masters or masters > MAX_PEERS:
            missing.append("incomplete_sentinel")
        if tilt == "1":
            faults.append("sentinel_tilt")
        if quorums is not None:
            if not quorums or len(quorums) != masters:
                raise Unavailable("incomplete_sentinel")
            metrics.update(min_usable_sentinels=min(n for n, _, _ in quorums),
                           quorums_unreachable=sum(q for _, q, _ in quorums),
                           majorities_unreachable=sum(m for _, _, m in quorums))
            if metrics["quorums_unreachable"]:
                faults.append("sentinel_no_quorum")
            if metrics["majorities_unreachable"]:
                faults.append("sentinel_no_majority")
        if masters and masters <= MAX_PEERS:
            states = [member(info.get(f"master{i}", ""), "status") for i in range(masters)]
            if any(state not in ("ok", "sdown", "odown") for state in states):
                missing.append("missing_primary_status")
            else:
                metrics["primaries_down"] = sum(state != "ok" for state in states)
                if metrics["primaries_down"]:
                    faults.append("primary_down")
    else:
        used, limit = metrics["used_bytes"], metrics["max_bytes"]
        metrics["memory_used_pct"] = round(100 * used / limit, 2) if used and limit else None
        if used is None or limit is None:
            missing.append("missing_memory")
        elif limit and used >= limit:
            faults.append("memory_limit")
        loading = choice(info.get("loading"), "0", "1")
        aof = choice(info.get("aof_enabled"), "0", "1")
        if loading is None or aof is None:
            missing.append("missing_persistence")
        if loading == "1":
            faults.append("loading")
        metrics["aof_enabled"] = None if aof is None else aof == "1"
        checks = ["rdb_last_bgsave_status"]
        if aof == "1":
            checks.extend(("aof_last_write_status", "aof_last_bgrewrite_status"))
        for key in checks:
            metrics[key] = choice(info.get(key), "ok", "err")
            if metrics[key] is None:
                missing.append("missing_" + key)
            elif metrics[key] == "err":
                faults.append(key)

        peers = count("connected_slaves")
        metrics.update(connected_replicas=peers, backlog_bytes=count("repl_backlog_histlen"),
                       backlog_capacity_bytes=count("repl_backlog_size"),
                       offset_bytes=count("slave_repl_offset" if role == "slave" else "master_repl_offset"),
                       max_ack_age_s=None)
        if metrics["offset_bytes"] is None or peers is None or peers > MAX_PEERS:
            missing.append("incomplete_replication")
        if peers and peers <= MAX_PEERS:
            ages = []
            for i in range(peers):
                line = info.get(f"slave{i}", "")
                state = member(line, "state")
                lag = number(member(line, "lag"))
                if state in ("send_bulk", "wait_bgsave", "wait_bgsave_end", "wait_bgsave_start"):
                    faults.append("replica_syncing")
                elif state != "online" or lag is None:
                    missing.append("missing_replica_status")
                else:
                    ages.append(lag)
            if len(ages) == peers:
                metrics["max_ack_age_s"] = max(ages)
        if role == "slave":
            link = choice(info.get("master_link_status"), "up", "down")
            syncing = choice(info.get("master_sync_in_progress"), "0", "1")
            metrics.update(primary_link=link, primary_io_age_s=count("master_last_io_seconds_ago"))
            if link is None or syncing is None:
                missing.append("missing_primary_link")
            if link == "down":
                faults.append("primary_link_down")
            if syncing == "1":
                faults.append("syncing")
        if mode == "cluster":
            state = choice(cluster.get("cluster_state"), "ok", "fail")
            metrics.update(cluster_state=state, assigned_slots=number(cluster.get("cluster_slots_assigned")))
            if not state:
                missing.append("missing_cluster_state")
            elif state == "fail":
                faults.append("cluster_failure")
        if role == "master" and peers is not None and peers < expect_replicas:
            faults.append("too_few_replicas")
    if expect_replicas and role != "master":
        missing.append("expected_primary")
    return {
        "advertised_version": version, "mode": mode, "role": role, "metrics": metrics,
        "state": "unknown" if missing else "degraded" if faults else "healthy",
        "reasons": sorted(set(missing + faults)),
    }


def state_at(sample, now_ms):
    """Saved samples expire even if the poller or the consuming process stops."""
    if not isinstance(sample, dict) or sample.get("schema") != SCHEMA:
        return "unknown"
    start, end = sample.get("sampled_ms"), sample.get("expires_ms")
    if (type(start) is not int or type(end) is not int or end - start > 3_600_000
            or not start <= now_ms < end):
        return "unknown"
    return choice(sample.get("state"), "healthy", "degraded") or "unknown"


def poll(address, port, user, password, timeout, max_age, expect_replicas=0, *,
         tls_context=None, server_name=None, check_quorum=False, check_ledger=False):
    started = time.monotonic()
    deadline = started + timeout
    sampled = time.time_ns() // 1_000_000
    sample = {"schema": SCHEMA, "sampled_ms": sampled, "expires_ms": sampled + max_age * 1000}
    try:
        ip = ipaddress.ip_address(address)
        family = socket.AF_INET if ip.version == 4 else socket.AF_INET6
        with socket.socket(family, socket.SOCK_STREAM) as sock, ExitStack() as stack:
            sock.settimeout(remaining(deadline))
            sock.connect((str(ip), port))
            if tls_context is not None:
                sock.settimeout(remaining(deadline))
                sock = stack.enter_context(tls_context.wrap_socket(sock, server_hostname=server_name or str(ip)))
            if user:
                if not password:
                    raise Unavailable("password_required")
                request(sock, deadline, ("AUTH", user.encode(), password.encode()))
            sections = INFO + ("frankenredis",) if check_ledger else INFO
            info = fields(request(sock, deadline, sections))
            quorums = sentinel_quorums(sock, deadline, info) if check_quorum else None
            cluster = {}
            if info.get("redis_mode") == "cluster":
                cluster = fields(request(sock, deadline, ("CLUSTER", "INFO")))
            view = observations(info, cluster, expect_replicas, quorums=quorums,
                                check_ledger=check_ledger)
            remaining(deadline)
    except Unavailable as exc:
        reason = str(exc)
    except TimeoutError:
        reason = "timeout"
    except ssl.SSLCertVerificationError:
        reason = "tls_verification_failed"
    except ssl.SSLError:
        reason = "tls_failed"
    except (OSError, ValueError):
        reason = "unreachable"
    else:
        sample.update(view)
        reason = None
    elapsed = time.monotonic() - started
    if elapsed >= max_age or not sampled <= time.time_ns() // 1_000_000 < sample["expires_ms"]:
        reason = "stale"
    if reason:
        sample.update(state="unknown", reasons=[reason], metrics={}, mode=None,
                      role=None, advertised_version=None)
    sample["duration_ms"] = round(elapsed * 1000, 2)
    return sample


def next_delay(interval, failures):
    """Wait one interval after the first failure, then double up to the cap."""
    return min(interval * 2 ** min(6, max(0, failures - 1)), max(60, interval))


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, allow_abbrev=False,
        epilog="One JSON record per poll. Last state determines exit code "
               "(0 healthy, 1 degraded, 2 unknown). Use --tls or a trusted local endpoint.",
    )
    parser.add_argument("--host", default="127.0.0.1", help="numeric IP address")
    parser.add_argument("--port", type=int, default=6379)
    parser.add_argument("--user", help="ACL user, reads FR_STATUS_PASSWORD from the environment")
    add_tls_options(parser)
    parser.add_argument("--timeout", type=float, default=2, help="whole poll budget in seconds")
    parser.add_argument("--max-age", type=int, default=15, help="sample lifetime in seconds")
    topology = parser.add_mutually_exclusive_group()
    topology.add_argument("--expect-replicas", type=int, default=0, help="minimum connected on a primary")
    topology.add_argument("--check-quorum", action="store_true",
                          help="require Sentinel and check failover authorization for every monitored primary")
    parser.add_argument("--check-ledger", action="store_true",
                        help="require FrankenRedis ledger counters and a successful file write")
    parser.add_argument("--watch", type=int, metavar="SECONDS", help="poll repeatedly, minimum 1s")
    parser.add_argument("--count", type=int, help="stop after this many polls with --watch")
    args = parser.parse_args(argv)
    try:
        ipaddress.ip_address(args.host)
    except ValueError:
        parser.error("--host requires a numeric IP address")
    if not 1 <= args.port <= 65535 or not 0 <= args.expect_replicas <= MAX_PEERS:
        parser.error("invalid port or replica count")
    if not math.isfinite(args.timeout) or not 0 < args.timeout <= 30 or not 1 <= args.max_age <= 3600:
        parser.error("--timeout must be positive and at most 30s and --max-age must be 1..3600s")
    if args.watch is not None and not 1 <= args.watch <= 300:
        parser.error("--watch must be 1..300 seconds")
    if args.count is not None and (not args.watch or args.count < 1):
        parser.error("--count requires --watch and a positive count")
    password = os.environ.get("FR_STATUS_PASSWORD") if args.user else None
    if args.user is not None and (not args.user or not password):
        parser.error("--user requires a nonempty ACL name and FR_STATUS_PASSWORD")
    try:
        context = client_tls_context(parser, args)
    except (OSError, ValueError):
        parser.error("cannot load TLS trust or client identity")
    attempts = failures = 0
    while True:
        sample = poll(args.host, args.port, args.user, password, args.timeout,
                      args.max_age, args.expect_replicas, tls_context=context, server_name=args.server_name,
                      check_quorum=args.check_quorum, check_ledger=args.check_ledger)
        attempts += 1
        failures = failures + 1 if sample["state"] == "unknown" else 0
        done = not args.watch or attempts == args.count
        sample["next_poll_s"] = None if done else next_delay(args.watch, failures)
        print(json.dumps(sample, allow_nan=False, separators=(",", ":")), flush=True)
        if done:
            return {"healthy": 0, "degraded": 1, "unknown": 2}[sample["state"]]
        time.sleep(sample["next_poll_s"])


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
