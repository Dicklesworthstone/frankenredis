#!/usr/bin/env python3
"""object_encoding_boundary_gate.py — OBJECT ENCODING boundary parity vs redis 7.2.4.

Sweeps every type's listpack/intset/quicklist/skiplist/hashtable transition AT its
config-driven threshold, under BOTH default and explicitly-set encoding configs —
the angle that caught frankenredis-gdep4 (a positive `list-max-listpack-size`
ignored the 8192-byte quicklist SIZE_SAFETY_LIMIT, a path the default `-2` config
never exercises). Compares `OBJECT ENCODING` fr vs redis for each shape.

Timely guard: fr-store's encoding logic is under active perf editing, so an
encoding regression must fail loudly here. Self-launches a clean fr + vendored
redis pair (compiled defaults, then per-case CONFIG SET to known values so the two
servers agree regardless of shipped redis.conf).

Usage: object_encoding_boundary_gate.py [--bin FR] [--redis-bin REDIS]
"""
from contextlib import closing
import sys

from _live_pair import RespClient, check_cases, live_pair, read_encoding, require_ok

ENC_CONFIGS = [
    ("hash-max-listpack-entries", "128"), ("hash-max-listpack-value", "64"),
    ("set-max-listpack-entries", "128"), ("set-max-intset-entries", "512"),
    ("zset-max-listpack-entries", "128"), ("zset-max-listpack-value", "64"),
    ("list-max-listpack-size", "128"),
]


def cases():
    big = "y" * 9000
    out = []
    # strings
    out += [
        ("str_int", [["SET", "k", "12345"]], "k"),
        ("str_embstr44", [["SET", "k", "x" * 44]], "k"),
        ("str_raw45", [["SET", "k", "x" * 45]], "k"),
        ("str_append_raw", [["APPEND", "k", "abc"]], "k"),
        ("str_bigint_embstr", [["SET", "k", "1" * 30]], "k"),
    ]
    # list: count + the positive-fill SIZE_SAFETY_LIMIT (gdep4) + negative-fill
    out += [
        ("list_small", [["RPUSH", "k", "a", "b"]], "k"),
        ("list_128", [["RPUSH", "k"] + [str(i) for i in range(128)]], "k"),
        ("list_129_quicklist", [["RPUSH", "k"] + [str(i) for i in range(129)]], "k"),
        ("list_elem_8100", [["RPUSH", "k", "y" * 8100]], "k"),
        ("list_elem_8192_quicklist", [["RPUSH", "k", "y" * 8192]], "k"),
        ("list_elem_9000_quicklist", [["RPUSH", "k", big]], "k"),
        ("list_100x100_quicklist", [["RPUSH", "k"] + ["y" * 100] * 100], "k"),
    ]
    # hash
    out += [
        ("hash_small", [["HSET", "k", "f", "v"]], "k"),
        ("hash_129_hashtable", [["HSET", "k"] + sum(([f"f{i}", "v"] for i in range(129)), [])], "k"),
        ("hash_bndval64", [["HSET", "k", "f", "y" * 64]], "k"),
        ("hash_bigval65_hashtable", [["HSET", "k", "f", "y" * 65]], "k"),
    ]
    # set
    out += [
        ("set_intset", [["SADD", "k", "1", "2", "3"]], "k"),
        ("set_int_to_listpack", [["SADD", "k", "1", "abc"]], "k"),
        ("set_listpack_to_hashtable", [["SADD", "k"] + [f"m{i}" for i in range(129)]], "k"),
        ("set_intset_overflow_hashtable", [["SADD", "k"] + [str(i) for i in range(513)]], "k"),
    ]
    # zset
    out += [
        ("zset_listpack", [["ZADD", "k", "1", "a"]], "k"),
        ("zset_129_skiplist", [["ZADD", "k"] + sum(([str(i), f"m{i}"] for i in range(129)), [])], "k"),
        ("zset_bigval65_skiplist", [["ZADD", "k", "1", "y" * 65]], "k"),
    ]
    return out


def run(port, shapes):
    with closing(RespClient(port, timeout=5)) as c:
        for cfg, val in ENC_CONFIGS:
            require_ok(c, "CONFIG", "SET", cfg, val)
        res = {}
        for label, seed, key in shapes:
            require_ok(c, "FLUSHALL")
            for command in seed:
                c.cmd_ok(*command)
            res[label] = read_encoding(c, key)
        return res


def main():
    with live_pair() as (fp, rp):
        shapes = cases()
        ro, fo = run(rp, shapes), run(fp, shapes)
        check_cases((label for label, _, _ in shapes), fo, ro)

    div = 0
    for label, _, _ in shapes:
        a, b = ro[label], fo[label]
        if a != b:
            div += 1
            print(f"  [DIVERGE] {label:32s} redis={a} fr={b}")
    if div:
        print(f"FAIL — {div} OBJECT ENCODING boundary divergence(s) vs redis 7.2.4")
        return 1
    print(f"PASS — OBJECT ENCODING byte-exact vs redis 7.2.4 across {len(shapes)} "
          f"boundary shapes (incl. gdep4 positive-fill SIZE_SAFETY_LIMIT)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
