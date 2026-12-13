#!/usr/bin/env python3
"""large_pipeline_drain_gate.py — the event loop must fully drain reads that span
multiple recv() buffers, matching redis 7.2.4. Guards frankenredis-apg7r AND the
recv-drain optimization (7af658881).

The mio read path is edge-triggered: a single EPOLLIN must be drained, but only
while each recv() FILLS the 8 KiB buffer (more may be queued) — a partial read
means the socket is drained now (future data raises a fresh EPOLLIN). apg7r is the
correctness-critical case: a >8 KiB pipeline / bulk value delivered in one write
spans several recv() calls; if the loop stops early it STRANDS the tail bytes and
the connection HANGS. 7af658881 added the partial-read short-circuit (skip the
confirming EAGAIN recv) without reintroducing that stranding.

This gate sends, in a single socket write each: (1) a ~70 KB pipeline of 2000 SET
commands, (2) a 200 KB bulk value, (3) a 2000-deep pipeline mixing reads+writes —
and asserts every reply comes back (no hang) with the same results as redis. A
drain regression makes a reply count fall short within the timeout.

Self-launches a clean fr + redis pair. Usage: [--bin FR] [--redis-bin REDIS]
"""
import socket
import sys
import time

from _live_pair import check_cases, live_pair, receive


def send_all(s, data):
    s.sendall(data)


def read_until(s, needle_count, marker=b"\r\n", deadline_s=8.0):
    """Keep the deadline for the whole batch even when replies are fragmented."""
    buf = bytearray()
    end = time.monotonic() + deadline_s
    while buf.count(marker) < needle_count:
        remaining = end - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"pipeline stranded after {buf.count(marker)}/{needle_count} markers")
        s.settimeout(remaining)
        buf.extend(receive(s, 1 << 16))
    s.settimeout(deadline_s)
    return bytes(buf)


def read_get(s):
    # Each GET outside the pipelines must return a non-null ASCII bulk value.
    frame = read_until(s, 2)
    header, value, tail = frame.split(b"\r\n", 2)
    if header != b"$%d" % len(value) or tail:
        raise OSError("invalid GET reply in pipeline drain test")
    return value.decode("latin1")


def scenario(s):
    out = {}

    # (1) ~70 KB pipeline: 2000 SET commands in ONE write (spans many recv bufs).
    pipe = bytearray()
    for i in range(2000):
        k = f"k{i}".encode(); v = f"v{i}".encode()
        pipe += b"*3\r\n$3\r\nSET\r\n$%d\r\n%s\r\n$%d\r\n%s\r\n" % (len(k), k, len(v), v)
    send_all(s, bytes(pipe))
    buf = read_until(s, 2000, b"+OK\r\n")
    out["pipeline_set_oks"] = buf.count(b"+OK\r\n")
    if buf != b"+OK\r\n" * 2000:
        raise OSError("expected exactly 2000 SET acknowledgements")

    # (2) a key from the middle landed correctly.
    send_all(s, b"*2\r\n$3\r\nGET\r\n$5\r\nk1000\r\n")
    out["mid_key"] = read_get(s)

    # (3) 200 KB bulk value in one write (spans many recv bufs).
    val = b"Z" * 200000
    send_all(s, b"*3\r\n$3\r\nSET\r\n$3\r\nbig\r\n$%d\r\n%s\r\n" % (len(val), val))
    out["big_set"] = read_until(s, 1) == b"+OK\r\n"
    send_all(s, b"*2\r\n$6\r\nSTRLEN\r\n$3\r\nbig\r\n")
    r = read_until(s, 1, b"\r\n")
    out["big_strlen"] = r.split(b"\r\n")[0].decode("latin1")

    # (4) 2000-deep mixed read/write pipeline in one write.
    pipe2 = bytearray()
    for i in range(2000):
        if i % 2 == 0:
            pipe2 += b"*2\r\n$4\r\nINCR\r\n$3\r\nctr\r\n"
        else:
            pipe2 += b"*2\r\n$3\r\nGET\r\n$5\r\nk%04d\r\n" % (i % 100)
    send_all(s, bytes(pipe2))
    buf2 = read_until(s, 2000, b"\r\n")
    out["mixed_replies"] = buf2.count(b"\r\n")
    # Odd GETs address zero-padded keys absent from the first pipeline.
    # Both the INCR integer and the nil bulk reply occupy exactly one line.
    if buf2 != b"".join(b":%d\r\n$-1\r\n" % i for i in range(1, 1001)):
        raise OSError("invalid reply sequence in 2000-command mixed pipeline")
    # final INCR value reflects 1000 increments.
    send_all(s, b"*2\r\n$3\r\nGET\r\n$3\r\nctr\r\n")
    out["ctr"] = read_get(s)
    return out


def main():
    with live_pair() as (fp, rp):
        with socket.create_connection(("127.0.0.1", fp), timeout=8) as candidate:
            f = scenario(candidate)
        with socket.create_connection(("127.0.0.1", rp), timeout=8) as oracle:
            r = scenario(oracle)
        check_cases(("pipeline_set_oks", "mid_key", "big_set", "big_strlen", "mixed_replies", "ctr"), f, r)
    diffs = [(k, f.get(k), r.get(k)) for k in r if f.get(k) != r.get(k)]
    for k, a, b in diffs:
        print(f"  [DIFF] {k}: fr={a} rd={b}")
    if diffs:
        print("FAIL — large-pipeline results diverge from redis 7.2.4")
        return 1
    print("PASS — event loop fully drains multi-recv reads (2000-cmd pipeline, 200 KB "
          "value, mixed pipeline) matching redis 7.2.4 — apg7r / recvdrain guarded")
    return 0


if __name__ == "__main__":
    sys.exit(main())
