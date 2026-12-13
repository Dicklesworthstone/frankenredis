#!/usr/bin/env python3
"""GEOSEARCH/GEORADIUS boundary, COUNT ANY & pole regression gate vs redis 7.2.4.

Stresses the geohash neighbor-cell range scan (frankenredis-7hg0r, 21500496c)
and COUNT ANY selection-before-sort / pole cell ordering (frankenredis-rc3-7xfds.28/.29):
  - Upstream NYC dataset (unit/geo.tcl:293): COUNT 1/3/n/n+1 with ANY unsorted,
    ANY ASC, ANY DESC (verifying sorting preserves the exact selected multiset),
    normal sorted COUNT, absent-COUNT errors, FROMMEMBER vs FROMLONLAT,
    BYRADIUS vs BYBOX, GEORADIUS/_RO/BYMEMBER/_RO/GEOSEARCH/GEOSEARCHSTORE
    including WITHDIST/WITHCOORD/WITHHASH/STORE/STOREDIST and stored ZSET scores.
  - Upstream pole dataset (unit/geo.tcl:342): GEORADIUSBYMEMBER k1 n1 5009431 m
    must match Redis byte-for-byte and return [b"n1", b"n2"].
  - Opposite hemispheres, coincident points, overlapping neighbor boxes (zero
    duplicates), reversed insertion order, missing members, and binary names.
  - Moderate-radius cases are asserted STRICTLY on raw RESP wire bytes; near-global
    antimeridian / symmetric equal-distance tie cases (frankenredis-pb7zp) are
    tracked separately as KNOWN.

Usage:
  geo_boundary_gate.py <oracle_port> <fr_port>
  geo_boundary_gate.py --bin FR --redis-bin REDIS [--fr-sha256 ...] [--redis-sha256 ...] [--log-jsonl PATH]
  geo_boundary_gate.py --self-test
"""
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import time


class RawRespClient:
    """RESP client that captures exact raw wire bytes alongside parsed replies."""

    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=15)
        self.buf = b""

    def close(self):
        self.sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def _line(self):
        while b"\r\n" not in self.buf:
            chunk = self.sock.recv(1 << 20)
            if not chunk:
                raise EOFError("connection closed during GEO reply")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\r\n", 1)
        return line + b"\r\n"

    def _exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(1 << 20)
            if not chunk:
                raise EOFError("connection closed mid-bulk")
            self.buf += chunk
        data, self.buf = self.buf[:n], self.buf[n:]
        return data

    def _read_with_raw(self):
        line = self._line()
        t = line[:1]
        body = line[1:-2]
        if t in (b"+", b":"):
            return body.decode("latin1"), line
        if t == b"-":
            return "ERR:" + body.decode("latin1"), line
        if t == b"$":
            n = int(body)
            if n < 0:
                return None, line
            payload = self._exact(n + 2)
            return payload[:-2], line + payload
        if t in (b"*", b"~", b"%"):
            n = int(body)
            if n < 0:
                return None, line
            count = n * 2 if t == b"%" else n
            items = []
            chunks = [line]
            for _ in range(count):
                val, raw = self._read_with_raw()
                items.append(val)
                chunks.append(raw)
            return items, b"".join(chunks)
        return body.decode("latin1"), line

    def cmd_raw(self, *args):
        parts = [b"*%d\r\n" % len(args)]
        for x in args:
            b = x if isinstance(x, bytes) else str(x).encode("utf-8")
            parts.append(b"$%d\r\n%s\r\n" % (len(b), b))
        self.sock.sendall(b"".join(parts))
        return self._read_with_raw()

    def cmd(self, *args):
        val, _ = self.cmd_raw(*args)
        return val


def km(radius, unit):
    factor = {"m": 0.001, "km": 1.0, "ft": 0.0003048, "mi": 1.609344}.get(unit, 1.0)
    return float(radius) * factor


def _extract_members(reply):
    """Extract member names from flat or WITH* nested GEO replies."""
    if not isinstance(reply, list):
        return []
    out = []
    for item in reply:
        if isinstance(item, list):
            if item:
                out.append(item[0])
        else:
            out.append(item)
    return out


def _check_any_multiset(unsorted_reply, asc_reply, desc_reply):
    """Verify ANY+ASC and ANY+DESC preserve the exact selected multiset and have no duplicates."""
    u = _extract_members(unsorted_reply)
    a = _extract_members(asc_reply)
    d = _extract_members(desc_reply)
    problems = []
    for label, members in (("unsorted", u), ("asc", a), ("desc", d)):
        if len(set(members)) != len(members):
            problems.append(f"duplicate members in {label}: {members!r}")
    if sorted(u) != sorted(a):
        problems.append(f"ASC changed ANY multiset: unsorted={u!r} asc={a!r}")
    if sorted(u) != sorted(d):
        problems.append(f"DESC changed ANY multiset: unsorted={u!r} desc={d!r}")
    return problems


def _check_pole_order(reply):
    if reply != [b"n1", b"n2"]:
        return [f"pole query expected [b'n1', b'n2'], got {reply!r}"]
    return []


def run_suite(od, fd, wire=None):
    new_diffs = []
    known_diffs = []
    query_count = 0
    input_hasher = hashlib.sha256()
    strict_oracle_hasher = hashlib.sha256()
    strict_candidate_hasher = hashlib.sha256()
    known_oracle_hasher = hashlib.sha256()
    known_candidate_hasher = hashlib.sha256()

    def both(known, *args, check_raw=True):
        nonlocal query_count
        query_count += 1
        argv = []
        for a in args:
            b = a if isinstance(a, bytes) else str(a).encode("utf-8")
            input_hasher.update(b"%d:%s|" % (len(b), b))
            if wire is not None:
                argv.append(b.hex())
        o_val, o_raw = od.cmd_raw(*args)
        f_val, f_raw = fd.cmd_raw(*args)
        if wire is not None:
            # Only fixed public fixtures. Preserve binary member names, reply
            # types and ordering without including host paths or addresses.
            wire.write(json.dumps({
                "index": query_count, "argv_hex": argv,
                "comparison": "pb7zp" if known else "strict",
                "oracle_resp_hex": o_raw.hex(), "candidate_resp_hex": f_raw.hex(),
            }, separators=(",", ":")) + "\n")
        if known:
            known_oracle_hasher.update(o_raw)
            known_candidate_hasher.update(f_raw)
        else:
            strict_oracle_hasher.update(o_raw)
            strict_candidate_hasher.update(f_raw)
        mismatch = (o_raw != f_raw) if check_raw else (o_val != f_val)
        if mismatch:
            (known_diffs if known else new_diffs).append((args, o_val, f_val))
        return o_val, f_val

    # 1. Upstream NYC COUNT ANY + normal COUNT + errors + STORE/STOREDIST (unit/geo.tcl:293).
    nyc_extra = [
        ("-73.9733487", "40.7648057", "central park n/q/r"),
        ("-73.9903085", "40.7362513", "union square"),
        ("-74.0131604", "40.7126674", "wtc one"),
        ("-73.7858139", "40.6428986", "jfk"),
        ("-73.9375699", "40.7498929", "q4"),
        ("-73.9564142", "40.7480973", "4545"),
    ]
    for insert_order in ("upstream", "reversed"):
        both(False, "FLUSHALL")
        if insert_order == "upstream":
            both(False, "GEOADD", "nyc", "-73.9454966", "40.747533", "lic market")
            add_args = ["GEOADD", "nyc"]
            for lon, lat, name in nyc_extra:
                add_args.extend([lon, lat, name])
            both(False, *add_args)
        else:
            rev = list(reversed(nyc_extra)) + [("-73.9454966", "40.747533", "lic market")]
            add_args = ["GEOADD", "nyc"]
            for lon, lat, name in rev:
                add_args.extend([lon, lat, name])
            both(False, *add_args)

        # COUNT in (1, 3, n=7, n+1=8) across ANY unsorted, ANY ASC, ANY DESC, and normal ASC/DESC.
        for count in ("1", "3", "7", "8"):
            # GEORADIUS / GEORADIUS_RO / GEOSEARCH (FROMLONLAT + BYRADIUS)
            _, u_rad = both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "COUNT", count, "ANY")
            _, a_rad = both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "COUNT", count, "ANY", "ASC")
            _, d_rad = both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "COUNT", count, "ANY", "DESC")
            for msg in _check_any_multiset(u_rad, a_rad, d_rad):
                new_diffs.append(((f"nyc:{insert_order}:GEORADIUS:COUNT={count}",), "multiset_ok", msg))

            both(False, "GEORADIUS_RO", "nyc", "-73.9798091", "40.7598464", "10", "km", "WITHDIST", "WITHCOORD", "WITHHASH", "COUNT", count, "ANY", "ASC")
            both(False, "GEORADIUS_RO", "nyc", "-73.9798091", "40.7598464", "10", "km", "WITHDIST", "COUNT", count, "ASC")
            both(False, "GEORADIUS_RO", "nyc", "-73.9798091", "40.7598464", "10", "km", "WITHDIST", "COUNT", count, "DESC")

            _, u_sr = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", count, "ANY")
            _, a_sr = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", count, "ANY", "ASC")
            _, d_sr = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", count, "ANY", "DESC")
            for msg in _check_any_multiset(u_sr, a_sr, d_sr):
                new_diffs.append(((f"nyc:{insert_order}:GEOSEARCH:BYRADIUS:COUNT={count}",), "multiset_ok", msg))

            _, u_bx = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYBOX", "20", "20", "km", "COUNT", count, "ANY")
            _, a_bx = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYBOX", "20", "20", "km", "COUNT", count, "ANY", "ASC")
            _, d_bx = both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYBOX", "20", "20", "km", "COUNT", count, "ANY", "DESC")
            for msg in _check_any_multiset(u_bx, a_bx, d_bx):
                new_diffs.append(((f"nyc:{insert_order}:GEOSEARCH:BYBOX:COUNT={count}",), "multiset_ok", msg))

            # FROMMEMBER + GEORADIUSBYMEMBER / _RO
            _, u_mb = both(False, "GEORADIUSBYMEMBER", "nyc", "lic market", "10", "km", "COUNT", count, "ANY")
            _, a_mb = both(False, "GEORADIUSBYMEMBER", "nyc", "lic market", "10", "km", "COUNT", count, "ANY", "ASC")
            _, d_mb = both(False, "GEORADIUSBYMEMBER", "nyc", "lic market", "10", "km", "COUNT", count, "ANY", "DESC")
            for msg in _check_any_multiset(u_mb, a_mb, d_mb):
                new_diffs.append(((f"nyc:{insert_order}:GEORADIUSBYMEMBER:COUNT={count}",), "multiset_ok", msg))
            both(False, "GEORADIUSBYMEMBER_RO", "nyc", "lic market", "10", "km", "WITHDIST", "COUNT", count, "ANY", "DESC")
            both(False, "GEOSEARCH", "nyc", "FROMMEMBER", "lic market", "BYRADIUS", "10", "km", "WITHDIST", "COUNT", count, "ANY", "ASC")
            both(False, "GEOSEARCH", "nyc", "FROMMEMBER", "lic market", "BYBOX", "20", "20", "km", "WITHDIST", "COUNT", count, "ANY", "DESC")

            # STORE / STOREDIST + ZRANGE WITHSCORES exact byte verification
            both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "COUNT", count, "ANY", "ASC", "STORE", "dst_r")
            both(False, "ZRANGE", "dst_r", "0", "-1", "WITHSCORES")
            both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "COUNT", count, "ANY", "DESC", "STOREDIST", "dst_rd")
            both(False, "ZRANGE", "dst_rd", "0", "-1", "WITHSCORES")
            both(False, "GEOSEARCHSTORE", "dst_s", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", count, "ANY", "ASC")
            both(False, "ZRANGE", "dst_s", "0", "-1", "WITHSCORES")
            both(False, "GEOSEARCHSTORE", "dst_sd", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYBOX", "20", "20", "km", "COUNT", count, "ANY", "DESC", "STOREDIST")
            both(False, "ZRANGE", "dst_sd", "0", "-1", "WITHSCORES")

        # Absent COUNT errors, invalid COUNT, and missing member/key errors.
        both(False, "GEORADIUS", "nyc", "-73.9798091", "40.7598464", "10", "km", "ANY")
        both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "ANY")
        both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", "0")
        both(False, "GEOSEARCH", "nyc", "FROMLONLAT", "-73.9798091", "40.7598464", "BYRADIUS", "10", "km", "COUNT", "-1")
        both(False, "GEORADIUSBYMEMBER", "nyc", "no-such-member", "10", "km")
        both(False, "GEOSEARCH", "nyc", "FROMMEMBER", "no-such-member", "BYRADIUS", "10", "km")
        both(False, "GEOSEARCH", "no-such-key", "FROMLONLAT", "0", "0", "BYRADIUS", "10", "km")

    # 2. Upstream pole query (unit/geo.tcl:342).
    both(False, "FLUSHALL")
    both(False, "GEOADD", "k1", "45", "65", "n1", "-135", "85.05", "n2")
    _, pole_fr = both(False, "GEORADIUSBYMEMBER", "k1", "n1", "5009431", "m")
    for msg in _check_pole_order(pole_fr):
        new_diffs.append((("pole:GEORADIUSBYMEMBER",), [b"n1", b"n2"], msg))
    both(False, "GEOSEARCH", "k1", "FROMMEMBER", "n1", "BYRADIUS", "5009431", "m")
    both(False, "GEORADIUSBYMEMBER", "k1", "n1", "5009431", "m", "WITHDIST", "ASC")

    # 3. Opposite hemispheres, coincident points, overlapping neighbor boxes, and binary member names.
    both(False, "FLUSHALL")
    both(False, "GEOADD", "hemi",
         "-120.5", "35.2", "nw_pt",
         "60.5", "-35.2", "se_pt",
         "150.1", "-33.8", "aus_pt",
         "-30.4", "50.1", "atl_pt")
    both(False, "GEOSEARCH", "hemi", "FROMLONLAT", "-120.5", "35.2", "BYRADIUS", "500", "km", "WITHDIST", "ASC")
    both(False, "GEOSEARCH", "hemi", "FROMLONLAT", "60.5", "-35.2", "BYBOX", "200", "200", "km", "WITHDIST", "ASC")
    both(False, "GEOSEARCH", "hemi", "FROMMEMBER", "aus_pt", "BYRADIUS", "500", "km", "WITHCOORD")

    both(False, "GEOADD", "coinc", "13.361389", "38.115556", "dup_a", "13.361389", "38.115556", "dup_b", "13.3614", "38.1156", "near_c")
    _, c_res = both(False, "GEOSEARCH", "coinc", "FROMLONLAT", "13.361389", "38.115556", "BYRADIUS", "1", "km", "WITHDIST", "WITHCOORD", "ASC")
    if len(_extract_members(c_res)) != 3:
        new_diffs.append((("coincident:cardinality",), 3, c_res))
    both(False, "GEOSEARCH", "coinc", "FROMLONLAT", "13.361389", "38.115556", "BYRADIUS", "1", "km", "COUNT", "2", "ANY")

    both(False, "GEOADD", "bin_geo",
         "13.361389", "38.115556", b"bin\x00a\xff",
         "13.365", "38.118", b"bin\x00b\xfe",
         "13.370", "38.120", b"bin\x01c\r\n")
    both(False, "GEOSEARCH", "bin_geo", "FROMLONLAT", "13.361389", "38.115556", "BYRADIUS", "5", "km", "WITHDIST", "ASC")
    both(False, "GEOSEARCH", "bin_geo", "FROMMEMBER", b"bin\x00a\xff", "BYRADIUS", "5", "km", "COUNT", "2", "ANY", "DESC")
    both(False, "GEOSEARCHSTORE", "bin_dst", "bin_geo", "FROMLONLAT", "13.361389", "38.115556", "BYRADIUS", "5", "km", "STOREDIST", "ASC")
    both(False, "ZRANGE", "bin_dst", "0", "-1", "WITHSCORES")

    # Overlapping neighbor boxes around (0,0) and (40.75,-73.95): check deduplication & exact match.
    both(False, "GEOADD", "overlap",
         "0.0001", "0.0001", "q_ne",
         "-0.0001", "0.0001", "q_nw",
         "0.0001", "-0.0001", "q_se",
         "-0.0001", "-0.0001", "q_sw",
         "0.0002", "0.00015", "q_ne2")
    _, ov_res = both(False, "GEOSEARCH", "overlap", "FROMLONLAT", "0.00005", "0.00002", "BYBOX", "2", "2", "km", "ASC")
    ov_members = _extract_members(ov_res)
    if len(set(ov_members)) != len(ov_members):
        new_diffs.append((("overlap:dedup",), "unique", ov_members))

    # 4. Original boundary sets (poles, dateline, equator, cluster) with pb7zp separation.
    sets = {
        "poles": [("0", "85.0", "npole"), ("90", "85.05", "npole_e"), ("-90", "-85.0", "spole"),
                  ("45", "84.9", "ne_hi"), ("-45", "-84.9", "sw_hi")],
        "dateline": [("179.99", "10", "east"), ("-179.99", "10", "west"), ("179.5", "10.5", "e2"),
                     ("-179.5", "9.5", "w2"), ("180", "0", "exact180"), ("-180", "0", "exactneg180")],
        "equator": [("0", "0", "origin"), ("0.001", "0", "e_tiny"), ("-0.001", "0", "w_tiny"),
                    ("0", "0.001", "n_tiny"), ("0", "-0.001", "s_tiny")],
        "cluster": [("%f" % (13.361 + i * 0.0001), "38.115", "m%d" % i) for i in range(40)],
    }
    radii = ["0.001", "1", "50", "500", "5000", "20000", "100000"]
    for sname, members in sets.items():
        both(False, "FLUSHALL")
        args = ["GEOADD", "g"]
        for lon, lat, name in members:
            args += [lon, lat, name]
        both(False, *args)
        # "equator" = symmetric equal-distance ties (undefined qsort order);
        # "dateline" = coincident lon 180/-180 twins (pb7zp WONTFIX class).
        tie_set = sname in ("equator", "dateline")
        for radius in radii:
            for unit in ["m", "km"]:
                kn = tie_set or km(radius, unit) >= 15000.0
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "0", "BYRADIUS", radius, unit, "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "0", "BYRADIUS", radius, unit, "DESC", "WITHCOORD", "WITHDIST", "WITHHASH")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "179.99", "10", "BYRADIUS", radius, unit, "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "-179.99", "10", "BYRADIUS", radius, unit, "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "85", "BYRADIUS", radius, unit, "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "-85", "BYRADIUS", radius, unit, "COUNT", "3", "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "0", "BYRADIUS", radius, unit, "COUNT", "2", "ANY")
        for w in ["1", "100", "1000", "40000"]:
            for h in ["1", "100", "1000", "40000"]:
                kn = tie_set or float(w) >= 25000.0 or float(h) >= 25000.0
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "0", "0", "BYBOX", w, h, "km", "ASC")
                both(kn, "GEOSEARCH", "g", "FROMLONLAT", "179.99", "84", "BYBOX", w, h, "km", "ASC", "WITHCOORD")
        for lon, lat, name in members:
            both(True, "GEOSEARCH", "g", "FROMMEMBER", name, "BYRADIUS", "5000", "km", "ASC")
            both(tie_set, "GEOSEARCH", "g", "FROMMEMBER", name, "BYBOX", "1000", "1000", "km", "ASC", "WITHDIST")
        both(tie_set, "GEORADIUS", "g", "0", "0", "5000", "km", "ASC", "COUNT", "5")
        both(tie_set, "GEOSEARCHSTORE", "dst", "g", "FROMLONLAT", "0", "0", "BYRADIUS", "5000", "km", "ASC")
        both(tie_set, "ZRANGE", "dst", "0", "-1", "WITHSCORES")

    return {
        "new": new_diffs,
        "known": known_diffs,
        "query_count": query_count,
        "input_digest": input_hasher.hexdigest(),
        "expected_digest": strict_oracle_hasher.hexdigest(),
        "actual_digest": strict_candidate_hasher.hexdigest(),
        "known_expected_digest": known_oracle_hasher.hexdigest(),
        "known_actual_digest": known_candidate_hasher.hexdigest(),
    }


def _git_revision():
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True, stderr=subprocess.DEVNULL, timeout=3,
        ).strip()
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def _self_test():
    """Deliberately failing controls for old global-sort COUNT ANY and reversed pole bugs."""
    unsorted_any = [b"wtc one", b"union square", b"central park n/q/r"]
    old_global_sort_asc = [b"central park n/q/r", b"4545", b"union square"]
    bad_multiset = _check_any_multiset(unsorted_any, old_global_sort_asc, unsorted_any)
    if not bad_multiset:
        print("SELF-TEST FAIL: old global-sort COUNT ANY ASC bug was accepted")
        return 1
    bad_pole = _check_pole_order([b"n2", b"n1"])
    if not bad_pole:
        print("SELF-TEST FAIL: reversed pole order [n2, n1] was accepted")
        return 1
    good_multiset = _check_any_multiset(
        unsorted_any,
        [b"central park n/q/r", b"union square", b"wtc one"],
        unsorted_any,
    )
    if good_multiset or _check_pole_order([b"n1", b"n2"]):
        print("SELF-TEST FAIL: valid COUNT ANY / pole results rejected")
        return 1
    print("SELF-TEST PASS: GEO gate catches global-sort COUNT ANY drift and reversed pole order")
    return 0


def _parse_extra_args(argv):
    log_jsonl = None
    remaining = []
    i = 0
    while i < len(argv):
        if argv[i] == "--log-jsonl" and i + 1 < len(argv):
            log_jsonl = Path(argv[i + 1])
            i += 2
        elif argv[i].startswith("--log-jsonl="):
            log_jsonl = Path(argv[i].split("=", 1)[1])
            i += 1
        else:
            remaining.append(argv[i])
            i += 1
    return log_jsonl, remaining


def _emit_report(result, *, log_jsonl=None, wire_path=None, candidate_sha=None,
                 oracle_sha=None, duration_ms=0):
    known = result["known"]
    new = result["new"]
    if result["query_count"] <= 0:
        raise ValueError("GEO boundary suite executed no queries")
    control_caught = _self_test() == 0
    print("=" * 60)
    for a, o, f in known[:5]:
        print(f"KNOWN-pb7zp {' '.join(map(str, a))}")
    for a, o, f in new[:40]:
        print(f"DIVERGE {' '.join(map(str, a))}\n   O={o}\n   F={f}")
    if not known:
        print("NOTE: pb7zp near-global antimeridian edge shows 0 divergences — may be FIXED")
    print("-" * 60)

    if log_jsonl is not None:
        revision = _git_revision()
        records = [
            {
                "schema_version": "fr_testlog_v1",
                "ts_utc": datetime.now(timezone.utc).isoformat(),
                "suite_id": "geo_boundary_gate",
                "test_or_scenario_id": "geo_boundary_count_any_and_pole",
                "mode": "strict",
                "seed": 0,
                "revision": revision,
                "candidate_sha256": candidate_sha,
                "oracle_sha256": oracle_sha,
                "input_digest": result["input_digest"],
                "expected_digest": result["expected_digest"],
                "actual_digest": result["actual_digest"],
                "state_before": {"keys": 0},
                "state_after": {
                    "queries": result["query_count"],
                    "strict_divergences": len(new),
                    "known_pb7zp_exceptions": len(known),
                    "pb7zp_expected_digest": result["known_expected_digest"],
                    "pb7zp_actual_digest": result["known_actual_digest"],
                    "wire_sha256": hashlib.sha256(wire_path.read_bytes()).hexdigest(),
                },
                "duration_ms": duration_ms,
                "outcome": "pass" if not new else "fail",
                "reason_code": "parity_ok" if not new else "geo_divergence",
                "exit_code": 0 if not new else 1,
                "replay_cmd": (
                    f"python3 scripts/geo_boundary_gate.py --bin <candidate-bin> "
                    f"--redis-bin <redis-7.2.4-bin>"
                    + (f" --fr-sha256 {candidate_sha}" if candidate_sha else "")
                    + (f" --redis-sha256 {oracle_sha}" if oracle_sha else "")
                    + f" --log-jsonl {shlex.quote(log_jsonl.name)}"
                ),
                "artifact_refs": [wire_path.name],
            },
            {
                "schema_version": "fr_testlog_v1",
                "ts_utc": datetime.now(timezone.utc).isoformat(),
                "suite_id": "geo_boundary_gate",
                "test_or_scenario_id": "planted_global_sort_and_pole_control",
                "mode": "strict",
                "seed": 0,
                "revision": revision,
                "candidate_sha256": candidate_sha,
                "oracle_sha256": oracle_sha,
                "input_digest": hashlib.sha256(b"planted_geo_controls").hexdigest(),
                "expected_digest": hashlib.sha256(b"caught").hexdigest(),
                "actual_digest": hashlib.sha256(b"caught" if control_caught else b"missed").hexdigest(),
                "state_before": {"expected_failure": True},
                "state_after": {"caught": control_caught},
                "duration_ms": 0,
                "outcome": "pass" if control_caught else "fail",
                "reason_code": "planted_control_caught" if control_caught else "planted_control_missed",
                "exit_code": 0 if control_caught else 1,
                "replay_cmd": "python3 scripts/geo_boundary_gate.py --self-test",
                "artifact_refs": [log_jsonl.name],
            },
        ]
        with log_jsonl.open("w", encoding="utf-8") as fh:
            for rec in records:
                fh.write(json.dumps(rec, separators=(",", ":")) + "\n")

    if not control_caught:
        return 1
    if new:
        print(f"FAIL — {len(new)} NEW GEO boundary / COUNT ANY / pole divergence(s)")
        return 1
    print(
        f"PASS — GEO boundary, COUNT ANY & pole scan strict comparisons vs Redis 7.2.4 "
        f"({result['query_count']} queries, {len(known)} pb7zp differences tracked separately)"
    )
    return 0


def main():
    if sys.argv[1:] == ["--self-test"]:
        return _self_test()

    # Legacy 2-port invocation: geo_boundary_gate.py <oracle_port> <fr_port>
    if len(sys.argv) == 3 and sys.argv[1].isdigit() and sys.argv[2].isdigit():
        t0 = time.monotonic()
        with RawRespClient(int(sys.argv[1])) as od, RawRespClient(int(sys.argv[2])) as fd:
            result = run_suite(od, fd)
        return _emit_report(result, duration_ms=int((time.monotonic() - t0) * 1000))

    from _live_pair import binaries, start
    log_jsonl, passthrough = _parse_extra_args(sys.argv[1:])
    try:
        candidate, oracle = binaries(passthrough)
    except ValueError as exc:
        sys.exit(f"ERROR: {exc}")

    t0 = time.monotonic()
    wire_path = None
    with ExitStack() as stack:
        fp_proc, fp = start(stack, "candidate", *candidate, False, None, False)
        rp_proc, rp = start(stack, "oracle", *oracle, False, None, False)
        wire = None
        if log_jsonl is not None:
            log_jsonl.parent.mkdir(parents=True, exist_ok=True)
            wire_path = log_jsonl.with_name(log_jsonl.name + ".wire.jsonl")
            wire = stack.enter_context(wire_path.open("w", encoding="ascii"))
        with RawRespClient(rp) as od, RawRespClient(fp) as fd:
            result = run_suite(od, fd, wire)
        for role, proc in (("candidate", fp_proc), ("oracle", rp_proc)):
            if proc.poll() is not None:
                raise RuntimeError(f"{role} exited early ({proc.returncode})")
    return _emit_report(
        result,
        log_jsonl=log_jsonl,
        wire_path=wire_path,
        candidate_sha=candidate[1],
        oracle_sha=oracle[1],
        duration_ms=int((time.monotonic() - t0) * 1000),
    )


if __name__ == "__main__":
    sys.exit(main())
