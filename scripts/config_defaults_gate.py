#!/usr/bin/env python3
"""config_defaults_gate.py — CONFIG defaults, visibility, validation & persistence gate.

A config-less redis and a freshly-started frankenredis both expose their
COMPILED-IN defaults, so `CONFIG GET *` should agree on (a) the full set of
parameter names and (b) every default value except parameters whose value is
legitimately host/runtime specific (paths, bind/port, cpulists, run-id, ...).

In addition to compiled-in defaults parity against live Redis 7.2.4, this gate
verifies:
  - RESP2 array (`*`) and RESP3 map (`%`) wire shapes, request ordering,
    case-insensitive duplicate elimination, unknown keys, and overlapping
    wildcard + exact selectors (`*`, `*fec*`, `?`, `[...]`, escaped, mixed-case).
  - Exact visibility of private FrankenRedis controls (`rdb-fec`,
    `aof-fec-segment-bytes`, `threat-ledger-file`) while keeping them hidden
    from every wildcard pattern in both `strict` and `hardened` modes.
  - Boundary and invalid segment sizes, failed multi-key `CONFIG SET` atomicity,
    read-only boot options (`port`, `databases`), and ACL `-NOPERM` rejection.
  - `CONFIG SET` -> `CONFIG GET` -> `CONFIG REWRITE` -> fresh restart across
    `strict` and `hardened` modes, plus a real `SAVE` check guarding RaptorQ
    sidecar generation (`dump.rdb.envelope.json` + `dump.rdb.symbols`) against
    accidental disablement.

Usage: config_defaults_gate.py [--bin PATH] [--redis-bin PATH] [--report PATH]
                               [--check-dynamic-hz]
The optional clock check requires room for 402 simultaneous local connections.
Exit 0 if all checks pass, else 1.
"""
from contextlib import ExitStack
import json
from pathlib import Path
import socket
import sys
import tempfile
import time

from _live_pair import Connection, binaries, start


class Conn(Connection):
    def _line(self):
        while b"\r\n" not in self.b:
            self._receive()
        l, self.b = self.b.split(b"\r\n", 1)
        return l

    def _rn(self, n):
        while len(self.b) < n + 2:
            self._receive()
        d, self.b = self.b[:n], self.b[n + 2:]
        return d

    def _receive(self):
        data = self.s.recv(65536)
        if not data:
            raise ConnectionError("closed during CONFIG reply")
        self.b += data

    def parse_typed(self):
        l = self._line()
        t, r = l[:1], l[1:]
        if t == b"$":
            n = int(r)
            return ("$", None if n < 0 else self._rn(n).decode("latin1"))
        if t == b":":
            return (":", int(r))
        if t == b"+":
            return ("+", r.decode())
        if t == b"-":
            return ("-", r.decode())
        if t == b"*":
            n = int(r)
            return ("*", None if n < 0 else [self.parse() for _ in range(n)])
        if t == b"%":
            # Keep ordered pairs to catch duplicates before converting to dict.
            return ("%", [(self.parse(), self.parse()) for _ in range(int(r))])
        raise ValueError(l)

    def parse(self):
        tag, val = self.parse_typed()
        if tag == "-":
            return "ERR:" + val
        return val

    def cmd_typed(self, *a):
        out = b"*%d\r\n" % len(a)
        for x in a:
            x = x if isinstance(x, bytes) else str(x).encode()
            out += b"$%d\r\n%s\r\n" % (len(x), x)
        self.s.sendall(out)
        return self.parse_typed()

    def cmd(self, *a):
        tag, val = self.cmd_typed(*a)
        if tag == "-":
            return "ERR:" + val
        return val

    def hello(self, protocol):
        tag, val = self.cmd_typed("HELLO", protocol)
        if protocol == 2:
            if tag != "*" or not isinstance(val, list):
                raise ValueError(f"HELLO 2 did not return array: {(tag, val)!r}")
            mapping = dict(zip(val[::2], val[1::2], strict=True))
        else:
            if tag != "%" or not isinstance(val, list):
                raise ValueError(f"HELLO 3 did not return map: {(tag, val)!r}")
            mapping = dict(val)
        if mapping.get("proto") != protocol:
            raise ValueError(f"HELLO {protocol} negotiated wrong proto: {mapping!r}")

    def config_all(self):
        pairs = self.config_pairs(2, "*")
        if not pairs:
            raise ValueError("empty CONFIG GET *")
        return dict(pairs)

    def config_pairs(self, protocol, *patterns):
        tag, result = self.cmd_typed("CONFIG", "GET", *patterns)
        expected_tag = "*" if protocol == 2 else "%"
        if tag != expected_tag or not isinstance(result, list):
            raise ValueError(
                f"RESP{protocol} CONFIG GET {patterns!r} expected tag {expected_tag!r}, "
                f"got {(tag, result)!r}"
            )
        if protocol == 2:
            result = list(zip(result[::2], result[1::2], strict=True))
        if any(not isinstance(pair, tuple) for pair in result):
            raise ValueError("expected RESP3 map pairs")
        if len({key.lower() for key, _ in result}) != len(result):
            raise ValueError(f"duplicate CONFIG GET key for {patterns!r}: {result!r}")
        return result


def record_event(events, *, stage, mode, resp, selector, passed, diff=None):
    row = {
        "stage": stage,
        "mode": mode,
        "resp": resp,
        "selector": selector,
        "passed": bool(passed),
    }
    if diff is not None:
        row["diff"] = diff
    events.append(row)


def check_private_settings(candidate, oracle, failures, events, *, port, mode="strict"):
    for protocol in (2, 3):
        candidate.hello(protocol)
        oracle.hello(protocol)

        # Boundary valid values for aof-fec-segment-bytes.
        for raw_val, norm_val in (("0", "0"), ("64kb", "65536"), ("16mb", "16777216"), ("4194304", "4194304")):
            reply = candidate.cmd("CONFIG", "SET", "aof-fec-segment-bytes", raw_val)
            got = candidate.config_pairs(protocol, "aof-fec-segment-bytes")
            ok = reply == "OK" and got == [("aof-fec-segment-bytes", norm_val)]
            record_event(events, stage="boundary_segment_size", mode=mode, resp=protocol,
                         selector=f"aof-fec-segment-bytes={raw_val}", passed=ok,
                         diff=None if ok else {"reply": reply, "got": got, "expected": norm_val})
            if not ok:
                failures.append(f"RESP{protocol} boundary aof-fec-segment-bytes={raw_val}: reply={reply!r} got={got!r}")

        for enabled, size, expected in (("yes", "64kb", "65536"), ("no", "4194304", "4194304")):
            if candidate.cmd("CONFIG", "SET", "rdb-fec", enabled,
                             "aof-fec-segment-bytes", size) != "OK":
                failures.append(f"RESP{protocol} rejected FEC settings ({enabled}, {size})")
            for pattern in ("*fec*", "rdb-fe?", "[r]db-fec", r"rdb\-fec", "aof-fec-*",
                            "*threat*", "threat-ledger-*", "no-such-config-key-*"):
                c_pairs = candidate.config_pairs(protocol, pattern)
                o_pairs = oracle.config_pairs(protocol, pattern)
                ok = c_pairs == o_pairs
                record_event(events, stage="wildcard_visibility", mode=mode, resp=protocol,
                             selector=pattern, passed=ok,
                             diff=None if ok else {"oracle": o_pairs, "candidate": c_pairs})
                if not ok:
                    failures.append(
                        f"RESP{protocol} wildcard divergence for {pattern!r} after SET {enabled}: "
                        f"oracle={o_pairs!r} fr={c_pairs!r}"
                    )

            # Overlapping wildcard + repeated mixed-case exact + unknown selector:
            # verify request ordering, duplicate elimination, normalized map membership, and wire type.
            mixed = candidate.config_pairs(
                protocol, "*fec*", "RDB-FEC", "rdb-fec", "aof-fec-segment-bytes", "no-such-config-key"
            )
            expected_mixed = [("RDB-FEC", enabled), ("aof-fec-segment-bytes", expected)]
            ok_mixed = mixed == expected_mixed and dict(mixed) == dict(expected_mixed)
            record_event(events, stage="overlapping_selectors", mode=mode, resp=protocol,
                         selector="*fec*,RDB-FEC,rdb-fec,aof-fec-segment-bytes,no-such-config-key",
                         passed=ok_mixed,
                         diff=None if ok_mixed else {"expected": expected_mixed, "actual": mixed})
            if not ok_mixed:
                failures.append(
                    f"RESP{protocol} overlapping selectors expected {expected_mixed!r}, got {mixed!r}"
                )

            # Exact lookup for threat-ledger-file remains accessible.
            tl = candidate.config_pairs(protocol, "threat-ledger-file")
            expected_tl = [("threat-ledger-file", "" if mode == "strict" else "threat-ledger.jsonl")]
            ok_tl = tl == expected_tl
            record_event(events, stage="private_exact_get", mode=mode, resp=protocol,
                         selector="threat-ledger-file", passed=ok_tl,
                         diff=None if ok_tl else {"expected": expected_tl, "actual": tl})
            if not ok_tl:
                failures.append(f"RESP{protocol} threat-ledger-file expected {expected_tl!r}, got {tl!r}")

            # Invalid value + multi-key failed SET atomicity.
            flipped = "no" if enabled == "yes" else "yes"
            for bad_label, bad_args in (
                ("negative_segment", ("rdb-fec", flipped, "aof-fec-segment-bytes", "-1")),
                ("nonnumeric_segment", ("rdb-fec", flipped, "aof-fec-segment-bytes", "notanumber")),
                ("invalid_bool", ("aof-fec-segment-bytes", "131072", "rdb-fec", "maybe")),
                ("readonly_port", ("rdb-fec", flipped, "port", "1")),
                ("readonly_databases", ("rdb-fec", flipped, "databases", "32")),
            ):
                invalid = candidate.cmd("CONFIG", "SET", *bad_args)
                after = candidate.config_pairs(protocol, "rdb-fec", "aof-fec-segment-bytes")
                ok_atom = (
                    isinstance(invalid, str)
                    and invalid.startswith("ERR:")
                    and dict(after) == {"rdb-fec": enabled, "aof-fec-segment-bytes": expected}
                )
                record_event(events, stage="set_atomicity_and_readonly", mode=mode, resp=protocol,
                             selector=bad_label, passed=ok_atom,
                             diff=None if ok_atom else {"reply": invalid, "after": after})
                if not ok_atom:
                    failures.append(
                        f"RESP{protocol} {bad_label} failed atomicity/rejection: reply={invalid!r} after={after!r}"
                    )

        # ACL rejection check on a separate connection (credentials redacted from reports).
        # These commands must run under python -O too. Never include the
        # authentication arguments in failure reports.
        if candidate.cmd_typed("ACL", "SETUSER", "cfg_denied", "on", ">redacted-test-pw",
                               "-@all", "+ping") != ("+", "OK"):
            raise ValueError(f"RESP{protocol} failed to create restricted CONFIG user")
        with Conn.connect(port, 3, read_timeout=4) as denied:
            denied.hello(protocol)
            if denied.cmd_typed("AUTH", "cfg_denied", "redacted-test-pw") != ("+", "OK"):
                raise ValueError(f"RESP{protocol} failed to authenticate restricted CONFIG user")
            g_err = denied.cmd("CONFIG", "GET", "rdb-fec")
            s_err = denied.cmd("CONFIG", "SET", "rdb-fec", "yes")
            ok_acl = (
                isinstance(g_err, str) and g_err.startswith("ERR:NOPERM")
                and isinstance(s_err, str) and s_err.startswith("ERR:NOPERM")
            )
            record_event(events, stage="acl_rejection", mode=mode, resp=protocol,
                         selector="CONFIG GET/SET rdb-fec (ACL denied)", passed=ok_acl,
                         diff=None if ok_acl else {"get": g_err, "set": s_err})
            if not ok_acl:
                failures.append(f"RESP{protocol} ACL denial failed: get={g_err!r} set={s_err!r}")
        if candidate.cmd_typed("ACL", "DELUSER", "cfg_denied") != (":", 1):
            raise ValueError(f"RESP{protocol} failed to remove restricted CONFIG user")


def check_mode_rewrite_restart(candidate_info, failures, events):
    binary, digest = candidate_info
    for mode, protocol in (("strict", 2), ("hardened", 3)):
        with tempfile.TemporaryDirectory(prefix=f"fr-cfg-{mode}-") as tmp:
            work = Path(tmp)
            conf = work / "fr.conf"
            conf.write_text(f"dir {work}\nsave \"\"\nappendonly no\n", encoding="utf-8")
            try:
                _run_mode_rewrite_restart_cycle(binary, digest, mode, protocol, work, conf, failures, events)
            except Exception as exc:
                redacted = str(exc).replace(str(work), "<tmpdir>")
                if "/fr-candidate-" in redacted:
                    redacted = redacted.split(", see ")[0] + ", see <candidate-log>"
                msg = f"{mode} RESP{protocol} rewrite/restart failed: {redacted}"
                record_event(events, stage="rewrite_restart_exception", mode=mode, resp=protocol,
                             selector="isolated_config_restart", passed=False, diff={"error": redacted})
                failures.append(msg)


def _run_mode_rewrite_restart_cycle(binary, digest, mode, protocol, work, conf, failures, events):
    # Boot 1: verify defaults, opt into FEC settings, rewrite config.
    with ExitStack() as stack:
        _, port = start(
            stack, "candidate", binary, digest, False, None, True,
            data_dir=work, config=str(conf), extra_args=("--mode", mode),
        )
        with Conn.connect(port, 3, read_timeout=4) as c:
            c.hello(protocol)
            tl = c.config_pairs(protocol, "threat-ledger-file")
            expected_tl = "" if mode == "strict" else "threat-ledger.jsonl"
            ok_tl = tl == [("threat-ledger-file", expected_tl)]
            record_event(events, stage="mode_default_private", mode=mode, resp=protocol,
                         selector="threat-ledger-file", passed=ok_tl,
                         diff=None if ok_tl else {"expected": expected_tl, "actual": tl})
            if not ok_tl:
                failures.append(f"{mode} RESP{protocol} threat-ledger-file={tl!r} != {expected_tl!r}")
            if c.config_pairs(protocol, "*threat*") != []:
                failures.append(f"{mode} RESP{protocol} *threat* leaked private parameter")
            if c.cmd("CONFIG", "SET", "rdb-fec", "yes", "aof-fec-segment-bytes", "65536") != "OK":
                failures.append(f"{mode} RESP{protocol} CONFIG SET FEC failed")
            if c.cmd("CONFIG", "REWRITE") != "OK":
                failures.append(f"{mode} RESP{protocol} CONFIG REWRITE (opt-in) failed")

    # Boot 2: verify nondefault FEC values persist, wildcards stay clean, and SAVE emits real sidecars.
    with ExitStack() as stack:
        _, port = start(
            stack, "candidate", binary, digest, False, None, True,
            data_dir=work, config=str(conf), extra_args=("--mode", mode),
        )
        with Conn.connect(port, 3, read_timeout=4) as c:
            c.hello(protocol)
            got = c.config_pairs(protocol, "rdb-fec", "aof-fec-segment-bytes")
            wc = c.config_pairs(protocol, "*fec*")
            ok_boot2 = got == [("rdb-fec", "yes"), ("aof-fec-segment-bytes", "65536")] and wc == []
            record_event(events, stage="rewrite_restart_opt_in", mode=mode, resp=protocol,
                         selector="rdb-fec,aof-fec-segment-bytes,*fec*", passed=ok_boot2,
                         diff=None if ok_boot2 else {"got": got, "wc": wc})
            if not ok_boot2:
                failures.append(f"{mode} RESP{protocol} post-restart FEC mismatch: got={got!r} wc={wc!r}")

            # Guard real RaptorQ recovery artifact emission against accidental disablement.
            if c.cmd_typed("SET", "fec:guard:k", "fec:guard:v") != ("+", "OK"):
                raise ValueError(f"{mode} RESP{protocol} failed to seed sidecar check")
            if c.cmd_typed("SAVE") != ("+", "OK"):
                raise ValueError(f"{mode} RESP{protocol} SAVE failed before sidecar check")
            rdb = work / "dump.rdb"
            env_file = work / "dump.rdb.envelope.json"
            sym_file = work / "dump.rdb.symbols"
            ok_fec = (
                rdb.is_file() and rdb.stat().st_size > 0
                and env_file.is_file() and env_file.stat().st_size > 0
                and sym_file.is_file() and sym_file.stat().st_size > 0
            )
            record_event(events, stage="recovery_sidecar_guard", mode=mode, resp=protocol,
                         selector="SAVE rdb-fec=yes sidecars", passed=ok_fec,
                         diff=None if ok_fec else {
                             "rdb": rdb.is_file(), "envelope": env_file.is_file(), "symbols": sym_file.is_file(),
                         })
            if not ok_fec:
                failures.append(f"{mode} RESP{protocol} SAVE with rdb-fec=yes did not emit sidecars")

            # Reset to defaults and rewrite.
            if c.cmd("CONFIG", "SET", "rdb-fec", "no", "aof-fec-segment-bytes", "4194304") != "OK":
                failures.append(f"{mode} RESP{protocol} CONFIG SET FEC reset failed")
            if c.cmd("CONFIG", "REWRITE") != "OK":
                failures.append(f"{mode} RESP{protocol} CONFIG REWRITE (reset) failed")

    # Boot 3: verify reset values restored and default private directives omitted from config.
    conf_text = conf.read_text(encoding="utf-8")
    with ExitStack() as stack:
        _, port = start(
            stack, "candidate", binary, digest, False, None, True,
            data_dir=work, config=str(conf), extra_args=("--mode", mode),
        )
        with Conn.connect(port, 3, read_timeout=4) as c:
            c.hello(protocol)
            got3 = c.config_pairs(protocol, "rdb-fec", "aof-fec-segment-bytes")
            omitted = ("rdb-fec" not in conf_text) and ("aof-fec-segment-bytes" not in conf_text)
            ok_boot3 = got3 == [("rdb-fec", "no"), ("aof-fec-segment-bytes", "4194304")] and omitted
            record_event(events, stage="rewrite_restart_reset", mode=mode, resp=protocol,
                         selector="rdb-fec,aof-fec-segment-bytes (reset)", passed=ok_boot3,
                         diff=None if ok_boot3 else {"got": got3, "omitted": omitted})
            if not ok_boot3:
                failures.append(
                    f"{mode} RESP{protocol} post-reset restart mismatch: got={got3!r} omitted={omitted}"
                )


# Values that legitimately differ by host/runtime/build environment.
HOST_SPECIFIC = {
    "dir", "logfile", "pidfile", "unixsocket", "unixsocketperm", "bind",
    "port", "tls-port", "requirepass", "masterauth", "masteruser", "save",
    "dbfilename", "appenddirname", "appendfilename", "aclfile",
    "cluster-config-file", "cluster-announce-ip", "cluster-announce-port",
    "cluster-announce-bus-port", "cluster-announce-human-nodename",
    "cluster-announce-tls-port", "replicaof", "slaveof", "syslog-ident",
    # proc-title-template is a FIXED default string (not host-specific) — un-excluded
    # 2026-07-03 after fixing fr's default {laddr}->{listen-addr} to match redis 7.2.4,
    # so the gate now guards it against regression.
    "locale-collate", "io-threads", "server-cpulist",
    "bio-cpulist", "aof-rewrite-cpulist", "bgsave-cpulist", "socket-mark-id",
    "run-id", "maxmemory", "appendonly", "daemonize", "supervised",
    "crash-log-enabled", "crash-memcheck-enabled", "oom-score-adj",
    "syslog-enabled", "tls-cert-file", "tls-key-file", "tls-ca-cert-file",
    "tls-ca-cert-dir", "tls-key-file-pass", "tls-client-cert-file",
    "tls-client-key-file", "tls-client-key-file-pass", "tls-dh-params-file",
    "tls-protocols", "tls-ciphers", "tls-ciphersuites",
    "enable-protected-configs", "enable-debug-command", "enable-module-command",
    "loadmodule", "include", "rdb-key-save-delay", "key-load-delay",
    "watchdog-period",
}

# fr-specific knobs with no upstream equivalent.
FR_ONLY = {"active-expire-enabled"}


def check_dynamic_hz(candidate, oracle, failures, events):
    """Observe the effective clock, including the integer division boundary."""
    def info(c, section):
        tag, body = c.cmd_typed("INFO", section)
        if tag != "$" or not body:
            raise ValueError(f"missing INFO {section}")
        return dict(line.split(":", 1) for line in body.splitlines() if ":" in line)

    # Redis 7.2.4 serverCron: clients / hz > 200. At 401 clients the
    # quotient after the first doubling is still 200. Only 402 gives 201.
    cases = [(200, "yes", 1), (201, "yes", 2), (401, "yes", 2),
             (402, "yes", 4), (402, "no", 1), (402, "yes", 4),
             (201, "yes", 2), (200, "yes", 1), (1, "yes", 1)]
    for mode, engine in (("redis", oracle), ("strict", candidate), ("hardened", candidate)):
        role = "oracle" if mode == "redis" else "candidate"
        extra = () if mode == "redis" else ("--mode", mode)
        with ExitStack() as stack:
            proc, port = start(stack, role, *engine, False, None, False, extra_args=extra)
            c = stack.enter_context(Conn.connect(port, 3, read_timeout=3))
            peers = []
            if c.cmd_typed("CONFIG", "SET", "hz", 1) != ("+", "OK"):
                raise ValueError(f"{mode} cannot set hz")
            setting = None
            for count, dynamic, target in cases:
                # The observer is itself a client. Keep peers idle so only
                # connection count and the selected setting change.
                connect_deadline = time.monotonic() + 10
                while len(peers) + 1 < count:
                    remaining = connect_deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError(f"{mode} failed to connect {count} clients")
                    stream = socket.create_connection(("127.0.0.1", port), timeout=min(remaining, 3))
                    peers.append(stack.enter_context(stream))
                while len(peers) + 1 > count:
                    peers.pop().close()
                # Reapplying CONFIG between counts could hide a server that
                # only recalculates the frequency on a configuration change.
                if setting != dynamic:
                    if c.cmd_typed("CONFIG", "SET", "dynamic-hz", dynamic) != ("+", "OK"):
                        raise ValueError(f"{mode} cannot set dynamic-hz={dynamic}")
                    setting = dynamic
                if c.cmd_typed("CONFIG", "GET", "dynamic-hz") != ("*", ["dynamic-hz", dynamic]):
                    raise ValueError(f"{mode} did not retain dynamic-hz={dynamic}")
                # Redis computes hz on the next cron tick. A stale report
                # can otherwise pass a tie before queued accepts finish.
                deadline = time.monotonic() + 4
                expected = (count, 1, target)
                time.sleep(1.05)
                while True:
                    connected = int(info(c, "clients")["connected_clients"])
                    server = info(c, "server")
                    observed = (connected, int(server["configured_hz"]), int(server["hz"]))
                    if observed == expected or time.monotonic() >= deadline:
                        break
                    time.sleep(0.05)
                selector = f"clients={count} dynamic-hz={dynamic}"
                passed = observed == expected and proc.poll() is None
                record_event(events, stage="dynamic_hz", mode=mode, resp=2, selector=selector,
                             passed=passed, diff=None if passed else {"expected": expected,
                                                                   "observed": observed})
                events[-1].update(connected_clients=observed[0], configured_hz=observed[1],
                                  hz=observed[2], expected_hz=target)
                print(f"{mode} {selector} observed={observed} expected={expected}", flush=True)
                if not passed:
                    failures.append(f"{mode} {selector} expected {expected}, observed {observed}")


def parse_report_arg(argv):
    report_path = None
    remaining = []
    i = 0
    while i < len(argv):
        if argv[i] == "--report" and i + 1 < len(argv):
            report_path = Path(argv[i + 1])
            i += 2
        elif argv[i].startswith("--report="):
            report_path = Path(argv[i].split("=", 1)[1])
            i += 1
        else:
            remaining.append(argv[i])
            i += 1
    return report_path, remaining


def main():
    report_path, passthrough = parse_report_arg(sys.argv[1:])
    check_clock = "--check-dynamic-hz" in passthrough
    if check_clock:
        passthrough.remove("--check-dynamic-hz")
    try:
        candidate, oracle = binaries(passthrough)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    failures = []
    events = []
    matched_count = 0

    with ExitStack() as stack:
        fp_proc, fp = start(stack, "candidate", *candidate, False, None, True)
        rp_proc, rp = start(stack, "oracle", *oracle, False, None, True)
        with (
            Conn.connect(rp, 3, read_timeout=4) as rc,
            Conn.connect(fp, 3, read_timeout=4) as c,
        ):
            oracle_cfg = rc.config_all()
            fr_cfg = c.config_all()

            only_oracle = sorted(set(oracle_cfg) - set(fr_cfg))
            only_fr = sorted(set(fr_cfg) - set(oracle_cfg) - FR_ONLY)
            matched_count = len(set(oracle_cfg) & set(fr_cfg))
            record_event(events, stage="defaults_keyset", mode="strict", resp=2, selector="*",
                         passed=(not only_oracle and not only_fr),
                         diff=None if (not only_oracle and not only_fr) else {
                             "only_oracle": only_oracle, "only_fr": only_fr,
                         })
            for p in only_oracle:
                failures.append(f"missing parameter: {p}")
            for p in only_fr:
                failures.append(f"extra parameter: {p}")

            value_diffs = {}
            for k in sorted(set(oracle_cfg) & set(fr_cfg)):
                if k in HOST_SPECIFIC or oracle_cfg[k] == fr_cfg[k]:
                    continue
                value_diffs[k] = {"redis": oracle_cfg[k], "fr": fr_cfg[k]}
                failures.append(f"{k}: redis={oracle_cfg[k]!r} fr={fr_cfg[k]!r}")
            record_event(events, stage="defaults_values", mode="strict", resp=2, selector="*",
                         passed=not value_diffs, diff=value_diffs or None)

            check_private_settings(c, rc, failures, events, port=fp, mode="strict")
        for role, proc in (("candidate", fp_proc), ("oracle", rp_proc)):
            if proc.poll() is not None:
                failures.append(f"{role} exited early ({proc.returncode})")

    check_mode_rewrite_restart(candidate, failures, events)
    if check_clock:
        check_dynamic_hz(candidate, oracle, failures, events)

    exit_code = 1 if failures else 0
    if report_path is not None:
        report_path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "schema_version": "fr_config_defaults_gate/v2",
            "candidate_sha256": candidate[1],
            "oracle_sha256": oracle[1],
            "matched_default_count": matched_count,
            "check_count": len(events),
            "failure_count": len(failures),
            "exit_code": exit_code,
            "replay_argv": [
                "python3", "scripts/config_defaults_gate.py",
                "--bin", "<candidate-bin>",
                "--redis-bin", "<redis-7.2.4-bin>",
                "--fr-sha256", candidate[1],
                "--redis-sha256", oracle[1],
                *(["--check-dynamic-hz"] if check_clock else []),
            ],
            "events": events,
            "failures": failures,
        }
        report_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    if failures:
        print("FAIL: CONFIG default divergences:")
        for f in failures:
            print(f"  - {f}")
        sys.exit(1)
    print(f"OK: {matched_count} CONFIG parameters match redis 7.2.4 "
          f"compiled defaults (host-specific excluded; {len(events)} checks passed)")


if __name__ == "__main__":
    main()
