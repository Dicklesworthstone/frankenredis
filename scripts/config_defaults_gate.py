#!/usr/bin/env python3
"""config_defaults_gate.py — CONFIG defaults parity vs vendored redis 7.2.4.

A config-less redis and a freshly-started frankenredis both expose their
COMPILED-IN defaults, so `CONFIG GET *` should agree on (a) the full set of
parameter names and (b) every default value except parameters whose value is
legitimately host/runtime specific (paths, bind/port, cpulists, run-id, ...).

This gate launches its own clean fr instance (so prior CONFIG SETs from other
probes can't pollute it) and diffs it against a config-less redis oracle. Every
non-host-specific default drift or missing/extra parameter is a hard failure.

Former allowlist entries both landed and are re-verified byte-exact, so every
non-host-specific parameter is checked directly:
  - always-show-logo            frankenredis-zbpg6 (fixed: fr now 'no') CLOSED
  - client-output-buffer-limit  frankenredis-8sb0l (fixed: per-class spec) CLOSED

Both servers are launched fresh by the gate (config-less) so a stray CONFIG SET
from another probe can never pollute the comparison.

Usage: config_defaults_gate.py [--bin PATH] [--redis-bin PATH]
Exit 0 if defaults match (modulo host-specific fields), else 1.
"""
import sys

from _live_pair import Connection, live_pair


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

    def parse(self):
        l = self._line()
        t, r = l[:1], l[1:]
        if t == b"$":
            n = int(r)
            return None if n < 0 else self._rn(n).decode("latin1")
        if t == b":":
            return int(r)
        if t == b"+":
            return r.decode()
        if t == b"-":
            return "ERR:" + r.decode()
        if t == b"*":
            n = int(r)
            return None if n < 0 else [self.parse() for _ in range(n)]
        if t == b"%":
            # Keep ordered pairs to catch duplicates before converting to dict.
            return [(self.parse(), self.parse()) for _ in range(int(r))]
        raise ValueError(l)

    def cmd(self, *a):
        out = b"*%d\r\n" % len(a)
        for x in a:
            x = x if isinstance(x, bytes) else str(x).encode()
            out += b"$%d\r\n%s\r\n" % (len(x), x)
        self.s.sendall(out)
        return self.parse()

    def config_all(self):
        pairs = self.config_pairs(2, "*")
        if not pairs:
            raise ValueError("empty CONFIG GET *")
        return dict(pairs)

    def config_pairs(self, protocol, *patterns):
        result = self.cmd("CONFIG", "GET", *patterns)
        if not isinstance(result, list):
            raise ValueError(f"unexpected CONFIG GET reply: {result!r}")
        if protocol == 2:
            result = list(zip(result[::2], result[1::2], strict=True))
        if any(not isinstance(pair, tuple) for pair in result):
            raise ValueError("expected RESP3 map")
        if len({key.lower() for key, _ in result}) != len(result):
            raise ValueError(f"duplicate CONFIG GET key for {patterns!r}")
        return result


def check_private_settings(candidate, oracle, failures):
    for protocol in (2, 3):
        if protocol == 3:
            for connection in (candidate, oracle):
                if dict(connection.cmd("HELLO", 3)).get("proto") != 3:
                    raise ValueError("HELLO did not negotiate RESP3")
        for enabled, size, expected in (("yes", "64kb", "65536"), ("no", "4194304", "4194304")):
            if candidate.cmd("CONFIG", "SET", "rdb-fec", enabled,
                             "aof-fec-segment-bytes", size) != "OK":
                failures.append(f"RESP{protocol} rejected FEC settings")
            for pattern in ("*fec*", "rdb-fe?", "[r]db-fec", r"rdb\-fec", "aof-fec-*"):
                if candidate.config_pairs(protocol, pattern) != oracle.config_pairs(protocol, pattern):
                    failures.append(f"RESP{protocol} wildcard divergence for {pattern!r} after SET {enabled}")
            mixed = candidate.config_pairs(protocol, "*fec*", "RDB-FEC", "rdb-fec",
                                           "aof-fec-segment-bytes")
            if dict(mixed) != {"RDB-FEC": enabled, "aof-fec-segment-bytes": expected}:
                failures.append(f"RESP{protocol} overlapping selectors returned {mixed!r}")
            invalid = candidate.cmd("CONFIG", "SET", "rdb-fec", "no" if enabled == "yes" else "yes",
                                    "aof-fec-segment-bytes", "-1")
            if not isinstance(invalid, str) or not invalid.startswith("ERR:"):
                failures.append(f"RESP{protocol} invalid FEC size accepted")
            after = candidate.config_pairs(protocol, "rdb-fec", "aof-fec-segment-bytes")
            if dict(after) != {"rdb-fec": enabled, "aof-fec-segment-bytes": expected}:
                failures.append(f"RESP{protocol} invalid SET changed FEC state: {after!r}")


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


def main():
    failures = []
    with (
        live_pair(defaults=True) as (fp, rp),
        Conn.connect(rp, 3, read_timeout=4) as rc,
        Conn.connect(fp, 3, read_timeout=4) as c,
    ):
        oracle = rc.config_all()
        fr = c.config_all()

        only_oracle = sorted(set(oracle) - set(fr))
        only_fr = sorted(set(fr) - set(oracle) - FR_ONLY)
        for p in only_oracle:
            failures.append(f"missing parameter: {p}")
        for p in only_fr:
            failures.append(f"extra parameter: {p}")

        for k in sorted(set(oracle) & set(fr)):
            if k in HOST_SPECIFIC or oracle[k] == fr[k]:
                continue
            failures.append(f"{k}: redis={oracle[k]!r} fr={fr[k]!r}")
        check_private_settings(c, rc, failures)

    if failures:
        print("FAIL: CONFIG default divergences:")
        for f in failures:
            print(f"  - {f}")
        sys.exit(1)
    print(f"OK: {len(set(oracle) & set(fr))} CONFIG parameters match redis 7.2.4 "
          "compiled defaults (host-specific excluded)")


if __name__ == "__main__":
    main()
