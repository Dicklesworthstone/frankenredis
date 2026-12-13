#!/usr/bin/env python3
"""reload_encoding_survival_gate.py — OBJECT ENCODING must survive DEBUG RELOAD.

This is the regression guard for the RDB *load-path* encoding re-derivation bugs
fixed by frankenredis-hpfey (preserve_store_load_context carries the live
listpack/intset thresholds through reload), frankenredis-63p1s (apply live
encoding thresholds before the RDB rebuild) and frankenredis-39is8 (persist sets
by their actual encoding so a hashtable-encoded set survives the round-trip).

Distinct from the sibling gates:
  - config_persistence_reload_gate.py  checks CONFIG *values* survive reload.
  - encoding_config_boundary_differ.py checks OBJECT ENCODING at live CONFIG SET
    boundaries but never reloads.
This one is the only gate that asserts the *post-reload* OBJECT ENCODING of a
populated keyspace matches redis 7.2.4 byte-for-byte.

Method: lower every listpack/intset threshold so each collection genuinely spans
both sides of its encoding boundary, populate, snapshot OBJECT ENCODING, run
DEBUG RELOAD on both servers, snapshot again. fr fails if (a) it disagrees with
the oracle after reload, or (b) it silently flips its own encoding across reload
while the oracle keeps it stable.

Self-launches both servers (compiled defaults, --enable-debug-command yes).
Exit 0 on parity, 1 on divergence, 2 on harness/setup failure.
"""
from contextlib import closing
import sys

from _live_pair import RespClient, check_cases, live_pair, read_encoding, require_ok

# Thresholds lowered so every collection straddles its encoding boundary.
THRESHOLDS = [
    ("list-max-listpack-size", "8"),
    ("hash-max-listpack-entries", "8"),
    ("hash-max-listpack-value", "16"),
    ("set-max-listpack-entries", "8"),
    ("set-max-intset-entries", "8"),
    ("set-max-listpack-value", "16"),
    ("zset-max-listpack-entries", "8"),
    ("zset-max-listpack-value", "16"),
]


def populate(c):
    """Create keys spanning both sides of every encoding boundary. Returns key list."""
    require_ok(c, "FLUSHALL")
    for k, v in THRESHOLDS:
        require_ok(c, "CONFIG", "SET", k, v)
    keys = []

    def add(name, *cmd):
        c.cmd_ok(*cmd)
        keys.append(name)

    # strings: int / embstr / raw
    add("s_int", "SET", "s_int", "12345")
    add("s_emb", "SET", "s_emb", "short")
    add("s_raw", "SET", "s_raw", "x" * 64)

    # lists: small (listpack) vs over-count (quicklist) vs over-value (quicklist)
    add("l_lp", "RPUSH", "l_lp", "a", "b", "c")
    add("l_ql_cnt", "RPUSH", "l_ql_cnt", *[str(i) for i in range(40)])
    add("l_ql_val", "RPUSH", "l_ql_val", "y" * 64)

    # hashes: small (listpack) vs over-count vs over-value (hashtable)
    add("h_lp", "HSET", "h_lp", "f1", "v1", "f2", "v2")
    big = []
    for i in range(40):
        big += ["f%d" % i, "v%d" % i]
    add("h_ht_cnt", "HSET", "h_ht_cnt", *big)
    add("h_ht_val", "HSET", "h_ht_val", "f", "w" * 64)

    # sets: intset vs listpack vs hashtable(over-count-int) vs hashtable(over-count-str)
    add("set_is", "SADD", "set_is", "1", "2", "3")
    add("set_lp", "SADD", "set_lp", "a", "bb", "ccc")
    add("set_ht_int", "SADD", "set_ht_int", *[str(i) for i in range(40)])
    add("set_ht_str", "SADD", "set_ht_str", *["m%d" % i for i in range(40)])
    add("set_ht_val", "SADD", "set_ht_val", "z" * 64)

    # zsets: small (listpack) vs over-count vs over-value (skiplist)
    add("z_lp", "ZADD", "z_lp", "1", "a", "2", "b")
    zbig = []
    for i in range(40):
        zbig += [str(i), "m%d" % i]
    add("z_sl_cnt", "ZADD", "z_sl_cnt", *zbig)
    add("z_sl_val", "ZADD", "z_sl_val", "1", "q" * 64)

    # stream (single encoding, but must survive the round-trip)
    c.cmd_ok("XADD", "st", "1-1", "f", "v")
    add("st", "XADD", "st", "2-2", "f", "v")
    return keys


def main():
    with live_pair(debug=True) as (fp, rp):
        with closing(RespClient(fp, timeout=8)) as fc, closing(RespClient(rp, timeout=8)) as rc:
            kf, kr = populate(fc), populate(rc)
            if kf != kr:
                print("FAIL: key sets diverged during populate")
                return 2
            pre = {k: (read_encoding(rc, k), read_encoding(fc, k)) for k in kr}
            require_ok(rc, "DEBUG", "RELOAD")
            require_ok(fc, "DEBUG", "RELOAD")
            fr_after = {k: read_encoding(fc, k) for k in kf}
            redis_after = {k: read_encoding(rc, k) for k in kr}
            check_cases(kr, fr_after, redis_after)

    diffs = []
    for k in kr:
        o_pre, f_pre = pre[k]
        o_post, f_post = redis_after[k], fr_after[k]
        if o_post != f_post:
            diffs.append(f"  [post-mismatch] {k}: redis={o_post!r} fr={f_post!r} "
                         f"(pre: redis={o_pre!r} fr={f_pre!r})")
        elif o_pre == o_post and f_pre != f_post:
            diffs.append(f"  [fr-self-flip] {k}: fr {f_pre!r}->{f_post!r} across reload; "
                         f"redis stable {o_pre!r}")

    if diffs:
        print("FAIL: OBJECT ENCODING diverged across DEBUG RELOAD:")
        print("\n".join(diffs))
        return 1
    print(f"OK: {len(kr)} keys — OBJECT ENCODING byte-exact across DEBUG RELOAD vs redis 7.2.4 "
          "(list/hash/set/zset/string boundaries + intset/value-length spans)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
