#!/usr/bin/env python3
"""config_persistence_reload_gate.py — CONFIG SET survives DEBUG RELOAD vs redis 7.2.4.

Root-cause gate for frankenredis-hpfey: a runtime CONFIG SET must survive an RDB
round-trip (DEBUG RELOAD, restart-from-RDB, replica full-sync). Upstream never
touches the config on reload; fr resets STORE-level config to compiled defaults
because the RDB-apply path swaps in a fresh Store and preserve_store_load_context
does not carry the encoding thresholds / maxmemory-policy over. That reset is what
makes large collections re-encode to listpack after reload (the visible symptom).

For each tracked param: CONFIG SET a non-default value, DEBUG RELOAD, CONFIG GET,
and confirm the value is unchanged — on BOTH fr and redis. The gate fails if any
tracked parameter resets on fr or if the Redis oracle stops preserving it.

Self-launches a clean fr + redis pair. Usage: [--bin FR] [--redis-bin REDIS]
"""
from contextlib import closing
import sys

from _live_pair import RespClient, check_cases, live_pair, require_ok

# Non-default values to probe. (param, value)
PARAMS = [
    ("list-max-listpack-size", "64"),
    ("hash-max-listpack-entries", "200"),
    ("hash-max-listpack-value", "99"),
    ("set-max-listpack-entries", "99"),
    ("set-max-intset-entries", "999"),
    ("zset-max-listpack-entries", "99"),
    ("zset-max-listpack-value", "99"),
    ("maxmemory-policy", "allkeys-lru"),
    ("maxmemory", "123456789"),
    ("maxmemory-samples", "7"),
    ("hz", "42"),
    ("timeout", "300"),
    ("proto-max-bulk-len", "1234567"),
]


def probe(port):
    with closing(RespClient(port, timeout=8)) as c:
        for k, v in PARAMS:
            require_ok(c, "CONFIG", "SET", k, v)
        require_ok(c, "DEBUG", "RELOAD")
        after = {}
        for k, _ in PARAMS:
            kind, fields = c.cmd("CONFIG", "GET", k)
            if (kind != "*" or not fields or len(fields) != 2 or fields[0] != ("$", k.encode())
                    or fields[1][0] != "$" or fields[1][1] is None):
                raise RuntimeError(f"invalid CONFIG GET {k} on port {port}: {(kind, fields)!r}")
            after[k] = fields[1][1].decode()
        return after


def main():
    with live_pair(debug=True) as (fp, rp):
        rafter, fafter = probe(rp), probe(fp)
        check_cases((k for k, _ in PARAMS), fafter, rafter)

    fr_reset, redis_reset = [], []
    for k, v in PARAMS:
        if rafter.get(k) != v:
            # redis must preserve every config across reload.
            redis_reset.append((k, v, rafter.get(k)))
        if fafter.get(k) != v:
            print(f"  [FR-RESET] {k}: set={v} after_reload={fafter.get(k)}")
            fr_reset.append(k)

    for k, v, g in redis_reset:
        print(f"  [REDIS-UNEXPECTED] {k}: set={v} after_reload={g} (oracle should preserve)")
    if fr_reset or redis_reset:
        print(f"FAIL — {len(fr_reset)} fr config reset(s), "
              f"{len(redis_reset)} oracle anomaly(ies)")
        return 1
    print(f"PASS — CONFIG SET reload-persistence parity vs redis 7.2.4 "
          f"({len(PARAMS)} params)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
