# FrankenRedis

<div align="center">
  <img src="frankenredis_illustration.webp" alt="FrankenRedis — memory-safe clean-room Redis reimplementation in Rust">
</div>

<p align="center">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <img alt="Rust 2024 (nightly)" src="https://img.shields.io/badge/rust-2024%20edition%20%2F%20nightly-orange">
  <img alt="Workspace 0.3.0" src="https://img.shields.io/badge/workspace-0.3.0-lightgrey">
  <img alt="Unsafe fenced (12/16 forbid)" src="https://img.shields.io/badge/unsafe-12%2F16%20forbid%20%7C%204%20audited-blue">
</p>

> **FrankenRedis is a Rust server targeting Redis 7.2.4.** It speaks RESP2 and RESP3 and supports persistence, replication, Cluster and Sentinel. It is pre-1.0. Test your client, data files and failover procedure on copies before switching traffic.

### Which build was tested?

The [December 12 comparison](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md) records the inputs and results. The source on `main`, the tag and the two executables below have different evidence. Use `sha256sum` to identify a binary. The version string alone cannot distinguish the two 0.3.0 builds.

| Target | Observed behavior or evidence |
|---|---|
| Redis 7.2.4, commit `d2c8a4b9`, executable `e837dbb2` | Reference for commands and files. The external set test also stops here because its Tcl server dictionary lacks a PID. |
| Tagged source `v0.3.0` at `9ab8fc6c7` | Source snapshot. Rebuilding the tag produces a separate test candidate. |
| Signed Linux x86-64 v0.3.0 download, executable `f6082e1a` | Accepted a nonzero TLS setting while still serving plaintext. Its ACL ordering and broken tracking redirects differ from Redis. A Sentinel monitor in a startup file was absent after boot. |
| Previously built local server `77178c6c` | Passed 72 selected Tcl assertions. The default sequence stopped at 13 of 89 units. Separate tests found errors in tracked eviction, GEO ordering and quoted function imports. |
| [Committed full report](artifacts/upstream_redis_tcl_full/report.json) and [raw log](artifacts/upstream_redis_tcl_full/runtest.log) | A different run completed 10 of 89 units with two errors. **Release qualification is still open.** |

The [live gates](scripts/README.md) require executable files and a pinned Redis tree. The local binaries and `legacy_redis_code/redis` used for these observations are outside the tracked sources. A fresh clone alone cannot reproduce those runs.

The [release comparison](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md#which-differences-affect-a-user-of-the-release) also found differences between the two executable hashes.

| Probe | Signed `f6082e1a` | Local `77178c6c` |
|---|---|---|
| Four focused scripting assertions | Passed one, with failures in SORT, random numbers and EVAL errors | Passed all four |
| Tracking | Failed a broken redirect | Reached eviction, then failed pressure and reply ordering cases |
| Deferred free | Failed FLUSHDB ASYNC as well as other cases | Failed set memory and stream counter checks |
| Extra wildcard CONFIG names over Redis | `rdb-fec` | `rdb-fec` and `aof-fec-segment-bytes` |

---

## TL;DR

### The problem

Redis is the de facto in-memory data store, but the canonical implementation is ~250k lines of C. That has real consequences:

- **Memory safety.** Rust restricts unsafe operations to explicit boundaries. Review those boundaries and their callers when evaluating a deployment.
- **No first-class strict-vs-hardened compatibility split.** Stock Redis has one behavior. There is no way to say "be byte-exact with upstream" in one mode and "fail closed on anything ambiguous, log the decision, never bounded-defend silently" in the other.
- **Audit and replay opacity.** Stock Redis does not emit a structured, deterministic ledger of every threat-event, recovery, or policy override; reconstructing what happened after an incident is detective work.
- **No reusable internal model.** You cannot embed Redis's command engine, replication state machine, or RDB codec into a Rust project without bringing the whole server.

### The solution

The `frankenredis` binary combines 16 workspace crates. Twelve forbid unsafe code. Four contain reviewed low-level operations for SIMD, optional io_uring, collation and process management. The default strict mode targets Redis behavior. Hardened mode adds defensive limits. Both have known compatibility gaps.

### Why use FrankenRedis?

| You want… | FrankenRedis gives you |
|---|---|
| **Rust safety boundaries** | 12 of 16 crates forbid unsafe code. Four have low-level code for SIMD, io_uring, locale handling and Unix process control. |
| **Redis 7.2.4 compatibility** | The command inventory covers 242 top-level names and 150 subcommands. The ordinary server reports 241 via `COMMAND COUNT`. Some diagnostics have limited behavior. Three later hash-field TTL commands require a startup opt-in. |
| **Upstream fidelity evidence, not just home-grown tests** | A fast hard gate runs 72 selected upstream Redis 7.2.4 Tcl assertions; a dedicated full-suite runner (`scripts/upstream_redis_tcl_full.py`, invoked via `/dsr`) runs every default unit returned by Redis 7.2.4 `runtest --list-tests` in external-server mode, preserving upstream's own `external:skip` annotations and emitting machine-readable evidence |
| **Two operating modes** | Strict aims for upstream replies. Hardened applies extra policy checks. Test the specific checks and ledger events your deployment requires. |
| **A Sentinel state machine** | The `fr-sentinel` crate implements `__sentinel__:hello` discovery, quorum-based S_DOWN/O_DOWN, epoch leader election, and a 7-state failover machine, matching the conceptual model of Redis Sentinel. Driven live by `frankenredis --sentinel`: the peer vote exchange, leader election, promotion and follower convergence are exercised end to end by the fr-server TCP tests, including a three-sentinel quorum-2 failover. |
| **Differential tests** | The 44 suite files contain 5,076 cases. The live parity matrix selects 4,926 cases from 41 files. Check each run's report for the cases that actually executed. |
| **Reproducible benchmarks and a regression gate** | `fr-bench` + checked-in baseline JSON under `baselines/` + `scripts/benchmark_gate.sh` with tunable p99/throughput thresholds |
| **A clean architectural model to read or embed** | 16 small focused crates with explicit boundaries; the data engine, RESP codec, RDB codec, RaptorQ sidecar codec, replication FSM, and Lua evaluator are each usable independently |

---

## See it in action

Start the server and talk to it with stock `redis-cli`:

```bash
# Terminal A — start FrankenRedis on the standard port
$ ./target/release/frankenredis --port 6379
[fr-server] listening on 127.0.0.1:6379 (mode=strict)

# Terminal B — drive it with the standard Redis client
$ redis-cli
127.0.0.1:6379> SET hello world
OK
127.0.0.1:6379> GET hello
"world"
127.0.0.1:6379> XADD events '*' kind login user 42
"1778889600123-0"
127.0.0.1:6379> XLEN events
(integer) 1
127.0.0.1:6379> EVAL "local v = redis.call('INCR', KEYS[1]); return v * tonumber(ARGV[1])" 1 counter 7
(integer) 7
127.0.0.1:6379> OBJECT ENCODING counter
"int"
127.0.0.1:6379> CLIENT INFO
id=3 addr=127.0.0.1:51294 laddr=127.0.0.1:6379 fd=12 name= age=42 idle=0 flags=N db=0 sub=0 psub=0 ssub=0 multi=-1 …
```

Use the FrankenRedis file flags to enable persistence on both peers.

```bash
# Primary on 6379, replica on 6380, both AOF-enabled
$ ./target/release/frankenredis --port 6379 --aof ./primary.aof --rdb ./primary.rdb
$ ./target/release/frankenredis --port 6380 --aof ./replica.aof --rdb ./replica.rdb \
    --replicaof 127.0.0.1 6379
```

The replica issues `PSYNC` / `FULLRESYNC` against the primary, streams the RDB snapshot, replays the backlog, and acknowledges offsets via `REPLCONF ACK`, exactly like Redis does. You can also point a vendored `redis-server` at FrankenRedis (or vice versa) and they will replicate to each other.

---

## What's implemented today

| Area | State | Detail |
|---|---|---|
| **Commands** | 242 top-level names including Sentinel, 150 subcommands. | `SCRIPT DEBUG` can acknowledge a mode change without opening the interactive Lua debugger. `DEBUG HTSTATS-KEY` can return a fixed “No stats available” response. Native Redis C modules and the module ABI are unsupported. |
| **Wire protocol** | RESP2 native; RESP3 inbound parsing with downconversion. | `fr-protocol` enforces upstream `max_bulk_len = 512 MiB`, `max_array_len = 1M`, `max_recursion_depth = 128`, CRLF-injection sanitization on error/string bodies. RESP3 `Map`/`Set` emitted on the reply side when the client negotiates `protocol_version=3` (`HELLO 3`) for `CONFIG GET`, `HGETALL`, `XINFO STREAM/GROUPS/CONSUMERS`. |
| **Persistence** | Multi-part AOF and RDB up to version 11. | Test snapshots, incremental tails and function libraries separately. Some values use private types. A successful checksum alone cannot establish compatibility. |
| **Replication** | TCP end-to-end, both directions. | `--replicaof` and `REPLICAOF`/`SLAVEOF` from clients; `AUTH`/`REPLCONF`/`PSYNC` handshake (including `REPLCONF rdb-only` and `REPLCONF rdb-filter-only functions` for `redis-cli --rdb`/`--functions-rdb`); `FULLRESYNC` snapshot stream; `CONTINUE` backlog replay; `REPLCONF ACK` offset accounting; replica-of-replica chaining; `min-replicas-to-write` / `min-replicas-max-lag` write admission; reconnect with backoff. Integration tests prove legacy → FrankenRedis, password-protected legacy → FrankenRedis, and FrankenRedis → replica → downstream replica. |
| **Sentinel** | `--sentinel` enables peer monitoring, voting and failover. | Verify monitor discovery and quorum after startup. See [Sentinel](#sentinel) for differences between the tested builds. |
| **Lua scripting** | Rust evaluator for Lua 5.1 scripts and functions. | Includes EVAL, FCALL, closures, coroutines, bit, cjson and cmsgpack. Test imports with the original library source. Quoted library metadata can fail, and the interactive Lua debugger is absent. |
| **ACL** | User, command, key and channel permissions. | Rules update the allowed commands in declaration order. Check the effective result with `ACL DRYRUN` on your exact binary. |
| **Pub/Sub** | Cross-client delivery. | SUBSCRIBE/UNSUBSCRIBE/PSUBSCRIBE/PUNSUBSCRIBE/PUBLISH/PUBSUB plus shard variants SSUBSCRIBE/SUNSUBSCRIBE/SPUBLISH; subscription-mode command restriction; deterministic unsubscribe-all ordering. Keyspace notifications via `CONFIG SET notify-keyspace-events`. |
| **Blocking ops** | Real socket-level blocking. | BLPOP/BRPOP/BLMOVE/BLMPOP/BRPOPLPUSH/BZPOPMIN/BZPOPMAX/BZMPOP/XREAD BLOCK/XREADGROUP BLOCK/WAIT/WAITAOF/CLIENT PAUSE with deadline tracking and session swap-out in the mio loop. |
| **Conformance** | Bespoke differential + upstream Redis tests. | 5,076 fixture cases across 44 suite fixture files (plus manifest/exemption metadata); a pinned Redis 7.2.4 live-oracle parity matrix; a 72-assertion upstream Tcl hard gate; and a dedicated full-suite runner (`scripts/upstream_redis_tcl_full.py`, executed via `/dsr`) that runs every default Redis 7.2.4 `runtest` unit against FrankenRedis in external-server mode and records pass/skip/ignore/error counts plus exact unit completion. |
| **Fuzzing** | 33 `cargo-fuzz` targets. | Parser (RESP, inline), command parse, RDB encode/decode/structured, AOF decoder/manifest, store bitops/HLL/scan/stream-groups, runtime execute_bytes/sequence/eventloop validators, Lua eval, function restore, PSYNC reply, MIGRATE/DUMP, client tracking, keyspace events, glob match, config file, TLS config, ACL rules, sentinel parsers. |
| **Benchmarks** | Checked-in baselines + regression gate. | `crates/fr-bench` issues 15 workloads (`set`, `get`, `incr`, `lpush`, `lpop`, `hset`, `hget`, `xadd_maxlen`, `integer_get`, `mixed`, `zrange_withscores`, `lrange`, `hgetall`, `smembers`, `dump`), records HdrHistogram p50/p95/p99/p999, normalizes to `frankenredis_baseline/v1` JSON, and `scripts/benchmark_gate.sh` compares candidate runs against the checked-in baselines with tunable thresholds. |

---

## Performance
The tables below describe historical workloads. Check the linked run, build profile, host, client count and pipeline depth before using a number for sizing. A comparison needs a live Redis 7.2.4 control in the same invocation.
Vendored `redis-benchmark` drives both engines, so neither side gets a home-field client. Each server
is pinned to its own verified-idle core with the client on a third, arm order alternates every round,
the statistic is the median of per-round ratios, and a second FrankenRedis process is measured in the
same invocation as an A/A null control. Both binaries are identified by ELF SHA-256 in the artifact.
Harness: `scripts/syscall_decomposition.sh`.

| Workload | Pipeline | ops/s FR ÷ Redis 7.2.4 | user instructions/op | CPU ns/op | A/A null (ops/s) |
|---|---|---|---|---|---|
| `SET key val EX 100` | 16 | **1.463** | 0.408 | 0.685 | 0.992 |
| SET                  | 16 | **1.333** | 0.360 | 0.751 | 0.988 |
| INCR                 | 16 | **1.255** | 0.360 | 0.801 | 0.999 |
| GET                  | 16 | **1.029** | 0.428 | 0.932 | 0.979 |
| GET                  | 1  | 0.998 | 0.787 | **0.970** | 0.990 |
| INCR                 | 1  | 0.991 | **0.654** | **0.969** | 0.990 |
| SET                  | 1  | 0.989 | **0.634** | **0.967** | 0.986 |
| `SET key val EX 100` | 1  | 0.986 | **0.614** | **0.969** | 0.989 |

In this historical sample, the depth-16 rows favored FrankenRedis. At depth 1 the client used 100.1% of one core and the server used 83.1%. The similar throughput near 74–75k ops/s cannot establish maximum server capacity. Repeat with multiple clients and confirm spare load-generator capacity before making a saturation claim.

Historical stream-dispatch results follow.

| Workload | ops/s FR ÷ Redis 7.2.4 | bootstrap 95% median CI | A/A null median |
|---|---:|---:|---:|
| `XADD key MAXLEN ~ 1000 * field value` | **1.668x** | **[1.651, 1.770]** | 1.005 |
| `XADD key MAXLEN ~ 1000 LIMIT 100 * field value` | **1.733x** | **[1.727, 1.755]** | 0.992 |

The checked-in `baselines/*.json` are a separate, older capture used by `scripts/benchmark_gate.sh`
as a regression reference; they are not the numbers above. Build with `--profile release-perf` for
benchmarking.

**Where FrankenRedis is behind Redis 7.2.4.** The table above is the pipelined command path; it is not
the whole story, and the repository's own evidence documents (`docs/RELEASE_READINESS_SCORECARD.md`,
`docs/perf_domination_scorecard.md`, `docs/NEGATIVE_EVIDENCE.md`) record these measured losses:

| Surface | FrankenRedis ÷ Redis 7.2.4 | Source |
|---|---:|---|
| Resident memory, 1M short string keys (fresh process, kernel VmRSS delta) | 1.17x | 2026-09-02 probe (40B `Entry` / 24B `Value` landed; small-collection `PackedBlob` tracked in `j6rnr.3`) |
| Resident memory, small collections (100k ten-field hashes / 20k fifty-member zsets / 20k fifty-member sets / small streams) | 1.08x–1.24x (down from 2.3x–2.9x in Sep 2026) | Live Dec 2026 probe after `KeyspaceDict` + `CompactStrSet` + `PackedStreamLog`; `PackedBlob` sub-Redis target (`<= 0.95x`) tracked in `j6rnr.3` |
| `SET` with 64 KB–256 KB values | ~0.956x (up from 0.12x–0.42x) | Pre-bridge live probe; `LARGE_READ_SCRATCH` eliminates `O(chunks^2)` zero-fill, full `DirectBulkAccumulator` + release-perf A/B tracked in `j6rnr.1` |
| Collection `RESTORE` decode | 0.61x | NEGATIVE_EVIDENCE 2026-08-16, with CI and A/A null; single-pass zero-copy decode tracked in `j6rnr.2` |
| `FCALL` dispatch (instructions per op) | ~1.33x more | perf_negative_evidence_ledger, closed as dispatch layering |

The scorecards' ratcheted matrix reads 7 wins / 6 losses / 2 neutral on its stable cells with a
0.952x geometric mean and a ratchet status of FAIL. A controlled quiet-host re-baseline (bead
`vibu6`) would be required before the pipelined table is quoted as a release number; that bead
is currently **deferred**, so until it is un-defered the pipelined table should be read as a
contention-sandbox measurement, not a release claim.

To reproduce locally:

```bash
# Build, run both servers, capture normalized baseline JSON under baselines/
./scripts/record_baselines.sh

# Compare a candidate run against the checked-in baselines
FR_BENCH_THROUGHPUT_DROP_PCT=10 FR_BENCH_P99_REGRESSION_PCT=20 \
  ./scripts/benchmark_gate.sh
```

---

## Design philosophy

### 1. Deterministic Latency Replication Core (DLRC)

Strict command semantics, tail-aware scheduling, and recoverable persistence pipelines are treated as core identity constraints, not best-effort niceties. What is enforced today is the single-threaded, arrival-order execution model and the admission validators that `fr-eventloop` supplies to the server loop on every read and accept (query-buffer limit, `maxclients`). `fr-eventloop` also models the loop as five named phases (`BeforeSleep` → `Poll` → `FileDispatch` → `TimeDispatch` → `AfterSleep`) with per-phase tick budgets; that model is a design and a validator library, and the shipping mio loop does not execute it (see "Event loop discipline" below for exactly what is live).

### 2. Strict vs Hardened mode split

`fr-config` exposes two operating modes, set with `--mode strict` or `--mode hardened`:

| Mode | Posture | When to use |
|---|---|---|
| **Strict** | Aims to match the observable replies and side effects of Redis 7.2.4. | Differential tests and client compatibility rehearsals. |
| **Hardened** | Adds policy checks and bounded recovery on selected paths. Recorded events include an input digest and a decision. A TCP parser error can bypass this path. | Isolated deployments that also enforce transport protection, access controls and resource limits. |

`Runtime::execute_frame` applies runtime policy. The TCP server also parses and validates requests before dispatch, so test failures on both paths.

### 3. Differential conformance against the real oracle

There is one behavioral target: Redis 7.2.4. FrankenRedis checks it through several independent evidence classes instead of trusting one home-grown suite. The bespoke `fr-conformance` corpus runs the same fixtures against FrankenRedis and a pinned Redis 7.2.4 oracle and diffs the observable replies. Targeted Python gates probe interop, persistence, replication, RESP behavior, scripting, fuzzed command sequences, and other surfaces. On top of that, FrankenRedis now runs **Redis 7.2.4's own unmodified Tcl tests** through upstream's native external-server mode.

The upstream lane is intentionally separate from the bespoke corpus. `scripts/upstream_redis_tcl_fidelity.py` is a fast hard gate over selected assertions, while `scripts/upstream_redis_tcl_full.py` enumerates every default unit from Redis 7.2.4 `runtest --list-tests`, requires every unit to complete exactly once, preserves upstream `external:skip` decisions, rejects vacuous/partial runs, and emits structured evidence. This gives us an answer to two different questions: “does our differential model think we match?” and “what does Redis's own test suite say when pointed at FrankenRedis?”

A repeating "probe sweep" workflow uses adversarial command sequences to find new divergences, files each one as a beads issue, and closes them one at a time. This pattern is visible across hundreds of commits tagged `(frankenredis-<slug>)`.

### 4. Memory safety as a structural property, not a slogan

Twelve crates set `#![forbid(unsafe_code)]`. The documentation scanner counts matching lines in all tracked source modules, including inline tests. The four crates with matches are `fr-simd` (CPU-specific kernels), `fr-uring` (optional Linux I/O), `fr-command` (locale handling) and `fr-runtime` (Unix process and signal handling).

### 5. Audit-first, repair-second

The runtime records selected policy decisions with a SHA-256 digest, class and timestamp. The hardened TCP probe recorded unauthenticated requests but missed three malformed frames on fresh sockets. See the [reproduction](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md) before relying on the ledger for incident review.

### 6. Profile-guided optimization with isomorphism proofs

Performance work is gated on showing that observable behavior didn't change. Each round produces an `ISOMORPHISM_PROOF_*.md` artifact next to before/after flamegraphs and `strace` syscall profiles under `artifacts/optimization/`.

---

## Architecture

```
                        ┌──────────────────────────────────────────────┐
   TCP client  ────────▶│  fr-server (binary: `frankenredis`)          │
                        │  mio event loop, ClientConnection registry   │
                        │  - read_buf / write_buf per connection       │
                        │  - blocked-client deadlines, session swap    │
                        │  - replica socket lifecycle, backlog flush   │
                        └────────────────────┬─────────────────────────┘
                                             │  bytes
                                             ▼
                        ┌──────────────────────────────────────────────┐
                        │  fr-runtime :: Runtime                       │
                        │  ┌────────────────────────────────────────┐  │
                        │  │ execute_bytes → parse RESP             │  │
                        │  │ execute_frame:                         │  │
                        │  │   preflight policy (mode, ACL, mem)    │  │
                        │  │   active-expire pulse                  │  │
                        │  │   transaction state (MULTI/EXEC)       │  │
                        │  └────────────────────────────────────────┘  │
                        └─────┬─────────────┬────────────────┬─────────┘
                              │             │                │
              ┌───────────────▼──┐ ┌────────▼────────┐ ┌─────▼─────────┐
              │ fr-command       │ │ fr-store        │ │ fr-persist    │
              │ dispatch (231    │ │ data engine     │ │ AOF + RDB v11 │
              │ commands), Lua   │ │ + hash field    │ │ + LZF + CRC64 │
              │ 5.1 evaluator    │ │ TTL + SCAN      │ │ + listpack    │
              └───────────────┬──┘ └────────┬────────┘ └──────┬────────┘
                              │             │                 │
                              └─────────────┼─────────────────┘
                                            │
                              ┌─────────────▼──────────┐ ┌──────────────────┐
                              │ fr-expire :: TTL eval  │ │ fr-repl :: PSYNC │
                              │ (lazy + active cycle)  │ │ + WAIT/WAITAOF   │
                              └────────────────────────┘ │ + handshake FSM  │
                                                         └──────────────────┘

                        ┌──────────────────────────────────────────────┐
                        │  fr-sentinel  (library + SENTINEL dispatch)  │
                        │  __sentinel__:hello discovery                │
                        │  S_DOWN → quorum O_DOWN → epoch leader vote  │
                        │  7-state failover machine                    │
                        └──────────────────────────────────────────────┘
```

### Crate map

| Crate | Role |
|---|---|
| [`fr-protocol`](crates/fr-protocol) | RESP2 parser/encoder; RESP3 inbound parsing with downconversion; CRLF-injection sanitization; configurable bulk/array/recursion limits. |
| [`fr-command`](crates/fr-command) | Command dispatch (`dispatch_argv`) for 231 distinct commands and a custom Lua 5.1 evaluator (`lua_eval.rs`). Largest crate by far. |
| [`fr-store`](crates/fr-store) | In-memory data engine: `Value::{String,Hash,List,Set,SortedSet,Stream}`; `Entry` with TTL, LFU counter, modification count, encoding-promotion flags; positional `SCAN`/`HSCAN`/`SSCAN`/`ZSCAN` cursors; hash field TTL storage. |
| [`fr-expire`](crates/fr-expire) | `evaluate_expiry(now_ms, expires_at_ms)` with i64-clamp semantics, used by both lazy access paths and the active-expire cycle. |
| [`fr-persist`](crates/fr-persist) | AOF record codec + manifest, RDB v11 encoder/decoder with LZF and CRC64, standalone listpack decoder for upstream macro-node entries, and optional RaptorQ `.envelope.json` / `.symbols` sidecar generation. Primary files are validated without automatic sidecar replacement. |
| [`fr-fec`](crates/fr-fec) | RaptorQ (RFC 6330) forward-error-correction sidecar envelope, primary SHA-256 `source_hash` binding, multi-block repair symbol codec, integrity scrub reports, decode proofs, and `.corrupt` backup preservation. |
| [`fr-repl`](crates/fr-repl) | Replication handshake FSM (`Init → PingSeen → AuthSeen → ReplconfSeen → PsyncSent → Online`), PSYNC decisioning, `ReplProgress` offset/ACK tracking, `WAIT`/`WAITAOF` evaluator. |
| [`fr-config`](crates/fr-config) | `Mode::{Strict,Hardened}`, `ThreatClass` taxonomy with decision actions, TLS configuration, encoding thresholds. |
| [`fr-runtime`](crates/fr-runtime) | The `Runtime` orchestrator: `ServerState`, `ClientSession`, ACL, transactions, threat-event ledger, AOF/replication signal capture, 230+ recognised `CONFIG` keys. |
| [`fr-eventloop`](crates/fr-eventloop) | Deterministic event-loop planning with per-phase tick budgets and phase-replay validators. |
| [`fr-server`](crates/fr-server) | The `frankenredis` binary; mio-based single-threaded TCP server; per-connection read/write buffers; blocked-client session swap; replica socket lifecycle. |
| [`fr-bench`](crates/fr-bench) | TCP benchmark harness for 15 workloads with HdrHistogram percentile reporting. |
| [`fr-conformance`](crates/fr-conformance) | Differential conformance harness + 13 binaries (live oracle diff, budget orchestrator, adversarial triage, schema gate, …). |
| [`fr-sentinel`](crates/fr-sentinel) | Sentinel reimplementation: discovery, health, consensus, failover, `sentinel.conf` parser/formatter, `SENTINEL FLUSHCONFIG`, and full `SENTINEL` command set. |
| [`fr-simd`](crates/fr-simd) | Runtime-dispatched SIMD kernels (popcount, bitwise ops, HyperLogLog register max, CRC64) with scalar reference implementations; the workspace's SIMD `unsafe` lives here. |
| [`fr-uring`](crates/fr-uring) | io_uring batched-write and multishot-receive boundary; optional, behind the `io-uring-writes` feature and the `--io-uring-output` flag. |

---

## How a command flows through the stack

Trace of a single `SET hello world` from the moment its bytes hit the socket until the `+OK\r\n` reply leaves it:

```
┌─ 1. Wire bytes arrive on a connection token in mio. ────────────────────────┐
│   *3\r\n$3\r\nSET\r\n$5\r\nhello\r\n$5\r\nworld\r\n                         │
│                                                                              │
│   fr-server reads them into ClientConnection::read_buf (a Vec<u8>            │
│   pre-allocated to ~4 KiB and grown as needed under output-buffer limits).   │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 2. RESP frame parse (fr-protocol::parse_frame_with_config). ───────────────┐
│   Walks the buffer respecting ParserConfig limits                            │
│   (max_bulk_len = 512 MiB, max_array_len = 1M, max_recursion_depth = 128).   │
│   Emits RespFrame::Array(vec![BulkString("SET"), BulkString("hello"),        │
│                                BulkString("world")]).                        │
│   On `Incomplete`, leave bytes in the buffer and wait for the next read.    │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 3. fr-runtime::Runtime::execute_frame. ────────────────────────────────────┐
│   - Frame → argv conversion (done once, passed down — no re-parsing).       │
│   - Preflight policy:                                                        │
│       · Strict/Hardened mode gate (fr-config::RuntimePolicy).                │
│       · ACL: is_command_allowed_for_argv(argv) — walks the user's            │
│         ordered command rules plus key and channel pattern checks.          │
│       · Subscription mode restriction (only SUBSCRIBE-family allowed).       │
│       · Transaction state: queue if in MULTI, dispatch if not.               │
│       · Maxmemory pressure (skip on reads; eviction tick on writes).         │
│   - Active-expire pulse: scan a bounded number of expiring keys, lazy-      │
│     expire what's due. Bounded by configurable budget.                       │
│   - Threat-event preflight: if input shape matches a threat class           │
│     (e.g. oversized bulk in hardened mode), record an event and             │
│     decide via DecisionAction.                                               │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 4. fr-command::dispatch_argv. ─────────────────────────────────────────────┐
│   Matches the verb against ~231 distinct command-name arms.                  │
│   For SET: parses tail options (EX/PX/EXAT/PXAT/KEEPTTL/NX/XX/GET),         │
│   validates argv arity, calls Store::set with computed expires_at_ms,       │
│   the value bytes, and the option flags.                                     │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 5. fr-store::Store::set. ──────────────────────────────────────────────────┐
│   - Encodes the per-database key (encode_db_key prefix).                    │
│   - Decides String encoding: int / embstr / raw based on payload shape      │
│     and on Entry::force_raw_encoding stickiness.                            │
│   - Constructs/updates Entry { value, expires_at_ms, last_access_ms,        │
│     lfu_freq, lfu_last_touch_min, modification_count++, encoding flags }.    │
│   - Bumps the dirty counter (visible in INFO Persistence).                  │
│   - Touches WATCH per-key modification counters (for ABA detection).        │
│   - If memory pressure, evicts per maxmemory-policy.                        │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 6. Persistence + replication signal capture (runtime). ────────────────────┐
│   - AOF: capture_aof_record(argv) — append the canonical RESP-encoded       │
│     command to the AOF buffer; flushed per appendfsync policy.              │
│   - Replication: advance the primary write offset; queue the bytes into     │
│     the BacklogWindow; mark connected replica sockets WRITABLE so the       │
│     event loop flushes the new backlog tail on the next tick.               │
│   - Keyspace notifications: if notify-keyspace-events is enabled and        │
│     covers strings, publish `__keyspace@0__:hello` / `__keyevent@0__:set`. │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 7. Reply encoding (fr-protocol::encode + fr-server write). ────────────────┐
│   The handler returns RespFrame::SimpleString("OK").                        │
│   The encoder writes "+OK\r\n" to ClientConnection::write_buf.              │
│   Write is coalesced per poll-cycle: all replies queued during this tick    │
│   go out in a single write() syscall (or as many as the kernel accepts);    │
│   anything not drained re-arms Interest::Writable for the next tick.        │
└──────────────────────────────────────────────────────────────────────────────┘
```

The whole path is single-threaded, which is a deliberate choice for determinism. The mio loop is `non-blocking I/O + one CPU core`, and that's where the deterministic-latency contract is actually enforced.

---

## Implementation deep-dives

Opt-in detail for engineers who want to understand the internals (algorithms, data layouts, invariants) rather than just operate the server.

### Data engine internals (`fr-store`)

Every key in FrankenRedis lives in `KeyspaceDict` (`crates/fr-store/src/keyspace_dict.rs`) mapping to a compact 40-byte `Entry` (expirations are kept in a separate per-DB table so non-expiring keys pay zero TTL bytes):

```rust
struct Entry {                   // compile-time asserted == 40 bytes
    value: Value,                // 24 bytes (SmallStr pointer niche absorbs tag)
    modification_count: u64,     // WATCH ABA detection
    last_access_ms: u32,         // OBJECT IDLETIME / LRU eviction (low 32 bits)
    lfu_last_touch_min: u16,     // Redis 16-bit minute clock for LFU decay
    lfu_freq: u8,                // OBJECT FREQ; LFU eviction
    entry_flags: u8,             // packed sticky encoding-promotion & COPY bits
}

enum Value {                     // compile-time asserted == 24 bytes
    String(SmallStr),            // inline <=15 B or Heap(Vec<u8>)
    Integer(i64),                // direct int-encoded strings
    Hash(Box<HashFieldMap>),     // compact inline/listpack or hashed map
    List(Box<ListValue>),        // packed small buffer / VecDeque quicklist
    Set(Box<SetValue>),          // intset / listpack / CompactStrSet (`packed_set.rs`)
    SortedSet(Box<SortedSet>),   // listpack or dict + BTreeMap + ZRankTreap
    Stream(Box<StreamEntries>),  // PackedStreamLog macro-nodes + consumer groups
}
```

**Why dual-index sorted sets?** Redis uses a hash table (member → score) and a skiplist (ordered by score, then member) for large sorted sets, and a compact listpack for small ones. FrankenRedis's `SortedSet` mirrors this directly: small sorted sets stay in a compact `Listpack`, and larger ones promote to a dual-indexed representation (member→score map + ordered index with `ZRankTreap` in `crates/fr-store/src/lib.rs`) providing `O(1)` `ZSCORE`/`ZADD` lookups and `O(log n)` rank/score/lex range queries with `f64::total_cmp` ordering.

**Encoding promotion is sticky.** Real Redis promotes encodings one-way: an `intset` that gets a non-integer member promotes to `listpack`, and once promoted it never demotes even if the offending member is removed. FrankenRedis enforces the same sticky contract via representation promotions and packed per-`Entry` `entry_flags` bits. The promotion paths are:

| Type | Initial | First promotion | Second promotion |
|---|---|---|---|
| String | `int` or `embstr` (≤44 B) | `raw` (any in-place mutation) | — |
| Hash | `listpack` (compact inline `HashFieldMap`) | `hashtable` (exceeds `hash-max-listpack-{entries,value}`) | — |
| List | `listpack` (compact `ListValue`) | `quicklist` (exceeds `list-max-listpack-size`) | — |
| Set | `intset` (all-integer members) | `listpack` (first non-integer) | `hashtable` (`CompactStrSet`, exceeds `set-max-listpack-{entries,value}`) |
| SortedSet | `listpack` (small + short values) | `skiplist` (`ZRankTreap`, exceeds `zset-max-listpack-{entries,value}`) | — |

`OBJECT ENCODING` reports the post-promotion name, which matters because real-world clients sometimes branch on it (e.g., to know whether a `HGETALL` is `O(n)` or `O(1)` in the hash size).

**Keyspace `SCAN` uses Redis-style reverse-binary cursors.** FrankenRedis's keyspace `KeyspaceDict` (`crates/fr-store/src/keyspace_dict.rs`) uses incremental two-table rehashing with reverse-binary cursor traversal (`SCAN` survives table growth/shrink without missing keys), while `HSCAN`/`SSCAN`/`ZSCAN` short-circuit small-encoding values (returning all entries with cursor `0`) just like upstream does.

**Hash field TTL** is an extension. Start with `--enable-hash-field-ttl yes` to expose `HEXPIRE`, `HTTL` and `HPERSIST`. The default is `no`. Millisecond variants such as `HPTTL` remain unavailable. Both tested FrankenRedis executables preserved a field deadline through SAVE and restart. Turning the flag off hid HTTL while HGET still read the live value. **DUMP followed by RESTORE and a separate MIGRATE COPY both lost the deadline on both builds** (`HTTL` changed from 3600 to -1). Avoid per-key migration of expiring fields on those builds. Preserve the source snapshot and check deadlines after a cold restore.

`fr-persist` accepts RDB versions through 11. Its hash-with-deadlines type 100 is private to FrankenRedis. The command opt-in gives no assurance that Redis 7.4 files load here or that Redis can read extended files. Test an export on the receiving engine before cutover.

**LFU is the logarithmic counter from upstream** with `LFU_INIT_VAL = 5` (newly-created objects start at 5 so they aren't immediate eviction candidates) and `lfu-log-factor = 10` controlling counter growth speed; decay is applied via `lfu_last_touch_min` so the counter doesn't grow without bound during long-running cache sessions.

### Lua scripting internals (`fr-command::lua_eval`)

The Lua evaluator is **a clean-room Lua 5.1 interpreter written in safe Rust**: no `mlua`, no `rlua`, no embedded C Lua VM. The entire script runs against this value enum:

```rust
pub enum LuaValue {
    Nil,
    Bool(bool),
    Number(f64),
    Str(Vec<u8>),
    Table(LuaTable),
    Function(LuaFunc),
    RustFunction(String),     // name of a built-in
    Coroutine(LuaCoroutine),
    WrappedCoroutine(LuaCoroutine),
}

pub struct LuaTableInner {
    pub array: Vec<LuaValue>,                       // 1..#t sequence part
    pub string_hash: HashMap<Vec<u8>, LuaValue>,    // string-key fast path
    pub other_hash: Vec<(LuaValue, LuaValue)>,      // boolean/number/table keys
    pub other_keys: HashSet<LuaHashKey>,            // O(1) existence for non-string keys
    pub metatable: Option<LuaTable>,
}
```

A few design notes that matter when porting scripts:

- **Tables have three storage compartments.** The array part for `1..#t`, a string-hash for the overwhelmingly common case of `t.foo`, and a generic kv vector for boolean/number/table keys (with a `HashSet` index to keep existence checks `O(1)`). This is the same shape Lua 5.1 uses internally and is what `pairs`/`ipairs`/`next` walk.
- **Function values are legal table keys.** This is Lua-spec-compliant (a recently closed parity bead).
- **Metamethods that matter for Redis scripts are all implemented.** `__index`/`__newindex` (function or table), `__call`, `__concat`, the arithmetic family (`__add`/`__sub`/`__mul`/`__div`/`__mod`/`__pow`/`__unm`), `__eq`/`__lt`/`__le`, `__tostring`, and `__metatable` protection all match vendored Redis Lua 5.1 semantics including the dispatch ordering between the left and right operands. Lua 5.1 metamethods not exposed today (because Redis scripts essentially never use them under the upstream lua_time_limit budget): `__mode` (weak tables), `__len`, `__gc`.
- **The pattern matcher is full Lua 5.1.** All character classes, all quantifiers (`*`/`+`/`-`/`?`), anchors, captures, and sets, plus the trickier `%b()` balanced match, `%f[set]` frontier, and `%1`–`%9` back-references. The same engine drives `string.match`, `string.gmatch`, `string.gsub`, and `string.find`. (`gmatch` iterators are callable outside `for-in` loops, which matters when scripts pass them as closures.)
- **`cjson` is the bundled upstream encoder/decoder.** `cjson.encode` formats numbers with `%.14g` (the upstream printf format) and escapes `/` exactly the way Redis does. `cjson.decode` strictly rejects trailing commas, missing values, and non-string keys with lua-cjson token wording, and honors `cjson.decode_invalid_numbers` (`NaN`/`Infinity`/`-Infinity`/`+Infinity`).
- **The `redis.*` namespace** carries `redis.call`, `redis.pcall`, `redis.error_reply`, `redis.status_reply`, `redis.sha1hex`, `redis.log`, `redis.replicate_commands`, `redis.set_repl`, `redis.setresp`, `redis.acl_check_cmd`, `redis.breakpoint`, `redis.debug`, plus the `redis.REPL_NONE`/`REPL_AOF`/`REPL_SLAVE`/`REPL_REPLICA`/`REPL_ALL` constants (script-side aliases for the upstream `PROPAGATE_*` C enum) and `redis.LOG_DEBUG`/`LOG_VERBOSE`/`LOG_NOTICE`/`LOG_WARNING` log-level constants. `redis.call` propagates the calling script's context so nested calls keep the same replication / RESP version / ACL identity.
- **Pcall shape is precisely upstream.** When a built-in raises, the message is packaged inside `pcall` exactly the way Redis's vendored Lua does: anonymous template for C-builtin errors, named template for Lua errors, `ERR ` prefix where upstream uses one, callable line tracking for `loadstring` chunks. Most of Phase 11 was iterative closure of this surface, one wording at a time.
- **Coroutines work.** `coroutine.create`/`resume`/`yield`/`wrap` are all live (yields are supported in outer statement contexts); `WrappedCoroutine` exists so `coroutine.wrap` can return a closure that resumes a hidden coroutine without exposing it.
- **Closures with upvalue capture work.** Lexical scoping is real: `local x = 5; local f = function() return x end` captures `x` by upvalue, not by re-evaluation.
- **Redis-bundled Lua libraries and Lua 5.1 globals:** `cmsgpack`, `struct`, `setfenv`/`getfenv`, and `newproxy` are all implemented alongside `cjson` and `bit`. Remaining omitted Lua 5.1 metamethods are `__mode`, `__len`, and `__gc`.

The evaluator is exercised by:
- A dedicated `fuzz_lua_eval` cargo-fuzz target with checked-in seed corpus.
- 272 `core_scripting` conformance fixtures (the fifth-largest fixture family, behind `core_zset` 324, `core_strings` 307, `core_server` 282, and `core_stream` 273).
- A separate `fuzz_function_restore` target covering `FUNCTION DUMP`/`RESTORE` round-trips through the RDB envelope.

### Event loop discipline: DLRC in practice (`fr-eventloop`)

**What the server runs.** The [mio loop](crates/fr-server/src/main.rs) validates accepts and reads and calls the active-expiration planner through the runtime. It passes the deferred listener and token counts to `plan_tick` for the poll timeout. The phase diagram below describes the separate `fr-eventloop::run_tick` model.

The model reads as follows. Each tick goes through five named phases in fixed order:

```rust
pub enum EventLoopPhase {
    BeforeSleep,    // active-expire, AOF flush per appendfsync everysec, ...
    Poll,           // epoll_wait / mio Poll::poll with computed timeout
    FileDispatch,   // process readable / writable connection events
    TimeDispatch,   // process timers (blocked-client deadlines, replication ACKs)
    AfterSleep,     // post-poll bookkeeping
}

pub const EVENT_LOOP_PHASE_ORDER: [EventLoopPhase; 5] = [/* the five above */];
```

The model has a `TickBudget` and trace validators. The TCP loop caps each accept call at 1,000 and processes up to 4,096 frames per connection when alone or 128 under contention. These are local dispatch limits. They provide no bound on the duration of a command or the whole tick.

Blocking commands (BLPOP/BRPOP/BLMOVE/BLMPOP/BZPOPMIN/BZPOPMAX/BZMPOP/XREAD BLOCK/XREADGROUP BLOCK/WAIT/WAITAOF/CLIENT PAUSE) plug into this discipline via the `BlockedState { op, deadline_ms }` field on each `ClientConnection`. When the source key gets data (or the deadline arrives in `TimeDispatch`), the command is re-dispatched with the fresh state. Nothing actually blocks an OS thread; the whole server stays inside its single mio loop.

### Threat-event ledger format

When `Runtime::record_threat_event` runs, it builds an in-memory record with the following fields.

```
ThreatEvent
├── now_ms              u64                    server wall-clock at decision time
├── packet_id           u64                    monotonic per-runtime sequence number
├── subsystem           &'static str           "protocol" / "persistence" / "replication" / …
├── action              &'static str           "reject" / "clamp" / "downgrade" / …
├── reason_code         &'static str           short machine-readable tag
├── reason              String                 one-line human-readable narrative
├── threat_class        ThreatClass            one of 8 (see table below)
├── preferred_deviation Option<HardenedDeviationCategory>
├── input_digest        [u8; 32]               SHA256 of the offending input bytes
├── output              RespFrame              what the server returned to the client
└── decision_action     DecisionAction         FailClosed | BoundedDefense | RejectNonAllowlisted
```

The matching two-round optimization that recovered the April 7 throughput gap is documented in `artifacts/optimization/throughput-gap/ISOMORPHISM_PROOF_LAZY_DIGEST.md`. Round 1 makes `Store::state_digest`, `input_digest`, and `state_digest_before/after` lazy (gated behind `self.policy.emit_evidence_ledger`) so the success path pays zero digest cost; the eager precomputation that previously ran on every command was discarded by the threat-event ledger 99.99% of the time. Round 2 short-circuits ACL category resolution for users whose `denied_categories` and `allowed_categories` are both empty (the default `+@all` user), skipping a per-command scan of every ACL category against the full command table (~5,500 string-splitting iterations per command today, with 23 categories × ~240 commands). Together they moved single-command throughput from ~1.3% to 79-99% of Redis. See the Phase 9 CHANGELOG entry for the wider recovery story.

The eight threat classes are:

| Class | Examples |
|---|---|
| `ParserAbuse` | RESP framing larger than allowed, recursion bombs, CRLF injection in error bodies |
| `MetadataAmbiguity` | RDB AUX fields disagreeing with payload, AOF tail with mid-record CRLF |
| `VersionSkew` | Inbound RESP3 type that downgrades unsafely, RDB version older than supported |
| `ResourceExhaustion` | Bulk size approaching the per-config ceiling, unbounded SCAN MATCH on huge keyspaces |
| `PersistenceTampering` | RDB CRC64 mismatch, truncated AOF chunk |
| `ReplicationOrderAttack` | Out-of-order replication offset, replica reconnect with mismatched run-id |
| `AuthPolicyConfusion` | ACL deny-allow conflict, deprecated user attempting privileged op |
| `ConfigDowngradeAbuse` | Attempt to widen a protected CONFIG without proper authorization |

Decision actions:

- **`FailClosed`**: reply with an error, log the event, do not mutate state.
- **`BoundedDefense`**: apply a contract-preserving repair (e.g., clamp an oversized bulk to the ceiling), log the event, continue.
- **`RejectNonAllowlisted`**: reply normally if the threat class is in the operator's `HARDENED_ALLOWLIST_DEFAULT`, otherwise treat as FailClosed.

In strict mode every threat class defaults to `FailClosed` with `DriftSeverity::S0`; strict mode never silently defends.

### RDB v11 byte layout, walked

A FrankenRedis RDB file from `BGSAVE` looks like this on the wire (annotated to match vendored byte-for-byte):

```
+----------------------------------------------------+
| "REDIS" (5 bytes)                                  |
| "0011"  (4 bytes — RDB version 11)                 |
+----------------------------------------------------+
| AUX header opcodes (0xFA <key-string> <val-string>)|
|   "redis-ver"   → "7.2.4"   (REDIS_COMPAT_VERSION) |
|   "frankenredis"→ "true"    (origin marker)        |
|   (Other AUX fields like "redis-bits", "ctime",    |
|    "used-mem", "aof-base" are also *accepted* on   |
|    decode when produced by vendored Redis but are  |
|    not emitted by FrankenRedis BGSAVE today.)      |
+----------------------------------------------------+
| For each non-empty database:                       |
|   SELECTDB     (0xFE) <db-index>                   |
|   RESIZEDB     (0xFB) <key-count> <expire-count>   |
|   For each key in this db:                         |
|     [EXPIRETIME_MS (0xFC) <8 bytes little-end>]    | optional
|     <RDB_TYPE_*>  (one byte, see table below)      |
|     <key>         (RDB string-length encoded)      |
|     <value>       (per-type, see below)            |
+----------------------------------------------------+
| EOF (0xFF)                                         |
| CRC64 footer (8 bytes, little-endian, Redis poly)  |
+----------------------------------------------------+
```

Type tags currently understood:

| Tag | Name | Meaning |
|---|---|---|
| 0  | `RDB_TYPE_STRING`           | Raw / embstr / int (encoded via length) |
| 1  | `RDB_TYPE_LIST`             | Legacy linked list |
| 2  | `RDB_TYPE_SET`              | Hash-table set |
| 4  | `RDB_TYPE_HASH`             | Plain hash table |
| 5  | `RDB_TYPE_ZSET_2`           | Sorted set with binary LE double scores |
| 11 | `RDB_TYPE_SET_INTSET`       | Intset (all-integer set) |
| 15 | `RDB_TYPE_STREAM_LISTPACKS`   | Stream — FrankenRedis encoding |
| 16 | `RDB_TYPE_HASH_LISTPACK`    | Hash in listpack form |
| 17 | `RDB_TYPE_ZSET_LISTPACK`    | Sorted set in listpack form |
| 18 | `RDB_TYPE_LIST_QUICKLIST_2` | Quicklist of listpacks |
| 19 | `RDB_TYPE_STREAM_LISTPACKS_2` | Stream — upstream 6.2+ |
| 20 | `RDB_TYPE_SET_LISTPACK`     | Set in listpack form |
| 21 | `RDB_TYPE_STREAM_LISTPACKS_3` | Stream — upstream 7.4+ |
| 100| `RDB_TYPE_HASH_WITH_TTLS`   | Private FrankenRedis hash with absolute field deadlines |

**LZF compression.** Strings >20 B are LZF-compressed using a pure-Rust port of Marc Lehmann's algorithm. The wire format is the exact compressed-byte layout vendored emits, verified by round-trip fuzzing through both servers (`fuzz_rdb_encode_round_trip` and the live RDB corpus harvester).

**CRC64 footer.** The hash is computed over every byte of the file from the `"REDIS"` magic through the EOF opcode, using the same `CRC64_REDIS_POLY` polynomial vendored uses. A trailing mismatched CRC fails closed in both strict and hardened mode (it's `PersistenceTampering`).

**Function exports.** `FUNCTION DUMP` exports the libraries as FUNCTION2 records followed by a version and CRC64. Use `FUNCTION RESTORE` in an isolated target, check `FUNCTION LIST WITHCODE` and invoke a representative function. Keep the source libraries for rollback. The local binary failed to load a quoted library name that Redis accepted.

### Replication: offset arithmetic, FSM, and the backlog window

Replication is governed by three small invariants:

```
primary_offset      = total bytes of write-stream emitted so far
replica_ack_offset  = bytes the replica has confirmed receiving
lag_bytes           = primary_offset - replica_ack_offset    (saturating)
```

Offset arithmetic is saturating in both directions, so an ACK that briefly arrives ahead of the primary's local counter (clock drift, retransmit) cannot wrap a `u64`. `WAIT n_replicas timeout_ms` blocks the calling client until at least `n` replicas have an `ack_offset >= primary_offset_at_call_time` or the deadline fires. `WAITAOF` is the same shape but counts replicas whose **fsync'd** offset has caught up, which matters when the operator wants "the data is durable on the local AOF AND on the replica's AOF" semantics.

The handshake FSM on the replica side is:

```
   ┌───────┐  send PING        ┌────────────┐
   │ Init  │ ──────────────────│ PingSeen   │
   └───────┘                   └─────┬──────┘
                                     │  primary needs AUTH?
                                     ▼
                              ┌────────────┐
                              │ AuthSeen   │  (otherwise skipped)
                              └─────┬──────┘
                                    │ send REPLCONF listening-port, capa eof, capa psync2
                                    ▼
                            ┌──────────────┐
                            │ ReplconfSeen │
                            └─────┬────────┘
                                  │ send PSYNC <repl-id> <offset>
                                  ▼
                          ┌────────────────┐
                          │ PsyncSent      │
                          └─────┬──────────┘
                                │ decide_psync():
                                │   - FULLRESYNC <new-id> <offset>  → stream RDB
                                │   - CONTINUE <maybe-new-id>       → backlog replay
                                ▼
                          ┌─────────────┐
                          │ Online      │ ── REPLCONF ACK every ~1s ─┐
                          └─────┬───────┘                            │
                                │                                    │
                                └─────── socket drops? ──────────────┘
                                          reconnect with backoff,
                                          restart from Init.
```

The primary keeps a `BacklogWindow` (a ring of recent write-stream bytes) so that a CONTINUE can serve a reconnecting replica without falling back to FULLRESYNC. `repl-backlog-size` is hot-reloadable via `CONFIG SET`; the window is recomputed without dropping connected replicas.

Replica chaining (replica-of-a-replica) works because the intermediate replica forwards its own primary-write-stream-bytes downstream; the downstream sees a normal primary, just with a different run-id. Integration tests exercise both `legacy-redis-primary → fr-replica` and `fr-primary → fr-replica → fr-downstream-replica` end-to-end.

### PSYNC continuation: a worked numeric example

Suppose a primary has been running for a while and the backlog window holds bytes from primary offset `300_000` (oldest) through `1_000_000` (newest). A replica disconnects briefly and reconnects:

```
Replica state at reconnect:
  cached_master_repl_id = "5c4b3a..."
  last_acked_offset     = 950_000

Replica sends:
  PSYNC 5c4b3a... 950000

Primary's decide_psync runs two checks (fr-repl::decide_psync):
  1. requested_replid.eq_ignore_ascii_case(backlog.replid)  →  YES
  2. backlog.contains(requested_offset = 950000)             →  YES
     (the backlog window is [300000, 1000000], so 950000 is in range)

Primary responds:
  +CONTINUE <replid>
  (no new repl-id needed because the existing one still matches)

Primary then streams the 50_000 missing bytes from offset 950000 to 1000000
and resumes normal write propagation. No RDB snapshot is sent.
```

If any check fails (replica had stale repl-id, or its offset is older than the backlog's oldest byte, or the gap exceeds the configured `repl-backlog-size`), the primary falls back to:

```
+FULLRESYNC <new-repl-id> 1000000
<RDB snapshot stream>
<resume normal propagation>
```

The CONTINUE path is essentially free; the FULLRESYNC path requires forking a child to snapshot the keyspace and streaming the whole dataset. `repl-backlog-size` exists to let operators trade memory for the probability that any given disconnect can recover via CONTINUE. As a rule of thumb, set it to `peak write throughput × tolerable disconnect window`.

---

## Algorithm deep-dives

Redis is a collection of small, well-chosen algorithms, each solving one observable behavior efficiently. FrankenRedis re-implements all of them in safe Rust. The notable ones:

### HyperLogLog (PFADD / PFCOUNT / PFMERGE)

PFADD/PFCOUNT estimate the cardinality of a multiset in 12 KiB of memory with ~0.81% standard error. The math is the Flajolet/Fusy/Gandouet/Meunier 2007 HyperLogLog algorithm, with the Heule et al. 2013 "HyperLogLog in Practice" small-cardinality and bias corrections.

```
For each element x added via PFADD:
  h = murmur3-style 64-bit hash of x
  i = high 14 bits of h        (selects one of 2^14 = 16384 registers)
  w = remaining 50 bits of h
  M[i] = max( M[i], 1 + position_of_first_1_bit_in(w) )

PFCOUNT then estimates cardinality from the 16384 registers using the
HLL harmonic-mean formula plus the small/large cardinality bias corrections.
```

FrankenRedis uses Redis-compatible **sparse** encoding for low-cardinality sketches and promotes to the dense representation (`16389 bytes = 16384 6-bit registers packed into 12 KiB plus a 5-byte HLL_DENSE header`) once the sparse form is no longer efficient. This preserves the memory advantage for workloads with many small HLL keys.

`PFMERGE` produces a union by taking the register-wise max across the inputs. `PFDEBUG GETREG/DECODE/ENCODING/TODENSE` inspect or convert the encoding. `PFSELFTEST` is the upstream-defined self-check covering register bit-packing and hash-distribution invariants.

### Geo (GEOADD / GEOSEARCH / …)

Geo data is stored *inside a sorted set*; there is no separate geo type. The score is a 52-bit interleaved geohash, computed by quantizing latitude and longitude into bit streams and interleaving them:

```
For each (lon, lat) pair:
  lon_bits = quantize(lon, -180..+180, 26 bits)
  lat_bits = quantize(lat, -85.05..+85.05, 26 bits)
  hash    = interleave_bits(lon_bits, lat_bits)   // 52 total bits
  ZADD key hash member
```

This gives two useful properties: (1) **nearby points have similar scores**, so `ZRANGEBYSCORE` over a tight score range is approximately a bounding-box query in geo space; (2) the inverse, `decode_geohash(score) → (lon, lat)`, is exact within the 26-bit quantization.

`GEOSEARCH FROMLONLAT lon lat BYRADIUS r m` works by:

1. Computing a coarse outer bounding geohash range that's guaranteed to contain every point within `r` meters of `(lon, lat)`.
2. Pulling all members whose score is in that range (a `ZRANGEBYSCORE`).
3. For each candidate, computing the **haversine** great-circle distance and discarding those farther than `r`.

`GEODIST` is just step 3 between two members. The whole module is a few hundred lines of math on top of `fr-store`'s ZSet, with no separate index.

### BITFIELD: atomic multi-counter ops on a single string

`BITFIELD key GET|SET|INCRBY|OVERFLOW type offset [value]` lets you treat a single Redis string as a packed array of fixed-width signed (`i#`) or unsigned (`u#`) integers, and do **multiple operations atomically** in one call:

```
BITFIELD counter SET u8 0 42 INCRBY i16 #1 -3 OVERFLOW SAT INCRBY u4 #2 15
```

- `u8 0`: 8-bit unsigned int starting at byte 0
- `i16 #1`: signed 16-bit int starting at offset `1 * 16 = 16` bits (the `#` prefix multiplies by the type width)
- `u4 #2`: 4-bit unsigned int starting at offset `2 * 4 = 8` bits
- `OVERFLOW {WRAP|SAT|FAIL}` selects what happens on overflow per Redis spec: WRAP (silent two's-complement wrap), SAT (saturate at type min/max), FAIL (return nil)

FrankenRedis enforces the upstream **4 GiB bit-offset ceiling** on every operation (a parity fix from the April–May sweep) and clamps overflow per the active `OVERFLOW` mode. The single-call atomicity is real because the operations run inside one synchronous `BITFIELD` handler, so no other client can observe an intermediate state.

### Active-expire pulse (the lazy/active hybrid)

Redis uses a two-pronged TTL strategy: **lazy** expiry (any access to an expired key drops it before returning the not-found reply) plus an **active** background cycle that periodically scans expiring keys. FrankenRedis ships both:

```
fn run_active_expire_cycle(now_ms, start_cursor, sample_limit):
  // Pull `sample_limit` keys starting from the cursor position in
  // the sorted `ordered_keys` index (wrapping around at the end).
  keys = ordered_keys.range(start_cursor..).take(sample_limit).chain(...wraparound...)

  evicted = 0
  for key in keys:
    if evaluate_expiry(now_ms, entry.expires_at_ms).should_evict:
      emit_keyspace_event("expired", key)
      remove(key)
      evicted += 1

  return ActiveExpireCycleResult { sampled, evicted, next_cursor }
```

This is a **deterministic cursor-based scan** rather than the random-sampling-with-25%-recurrence heuristic upstream uses. Every expiring key is eventually visited as the cursor walks the keyspace; the budget bound (`sample_limit`) prevents any one tick from monopolizing the loop. The trade-off versus upstream is more predictable progress and simpler reasoning, at slightly higher cost on workloads where most expirations cluster temporally. The cursor is persisted across ticks so the scan is fair across the keyspace, not biased toward whatever is at the front of the index.

### LRU / LFU eviction

`maxmemory-policy {allkeys-lru, volatile-lru, allkeys-lfu, volatile-lfu, allkeys-random, volatile-random, volatile-ttl, noeviction}` triggers when adding a key would exceed `maxmemory`. Two pieces of FrankenRedis behavior are worth calling out explicitly:

1. **Eviction selection merges samples into a persistent `EVPOOL_SIZE = 16` sorted pool.** `select_eviction_candidate` samples up to `maxmemory-samples` keys each round, merges their idle scores into a sorted 16-entry eviction pool (mirroring upstream `evict.c::evictionPoolPopulate`), and pops the highest-idle candidate while retaining runner-up candidates across rounds.
2. **LFU selection uses the decayed 8-bit frequency.** The counter is tracked per-`Entry` and exposed via `OBJECT FREQ`, using the standard logarithmic increment and minute-resolution decay arithmetic. Ties are resolved by access time and key bytes for deterministic selection.

The LFU counter itself follows upstream `evict.c`: logarithmic increment so a hot key doesn't saturate the 8-bit counter to 255 immediately (it grows roughly like `log_2(access_count)` modulated by `lfu-log-factor`), plus a separate decay (`lfu-decay-time` minutes) so a once-hot-then-cold key doesn't stick forever.

### Glob matching (KEYS, SCAN MATCH, PSUBSCRIBE, ACL `~pattern`, …)

The same `glob_match` engine in `fr-store` powers every place Redis accepts a pattern:

```
*    matches zero or more bytes
?    matches exactly one byte
[ab] matches one byte in the class
[^ab] matches one byte NOT in the class
[a-z] character ranges inside a class
\x   escapes the next character literally
```

It is implemented as a recursive descent matcher with a single-byte lookahead, the same shape as upstream `stringmatchlen()`, chosen because it is straightforward to fuzz to byte-for-byte parity. The `fuzz_glob_match` target keeps it honest against vendored.

### Listpack encoding format

Small hashes, sets, sorted sets, and stream entries are stored in **listpack** form to amortize allocation and cache cost. The on-disk byte layout (what `fr-persist` reads/writes) is:

```
+--------------------------+
| total_bytes (4 bytes)    |  little-endian
| num_elements (2 bytes)   |  little-endian (0xFFFF = "use forward scan")
+--------------------------+
| entry 0                  |
| entry 1                  |
| ...                      |
+--------------------------+
| end_marker (0xFF)        |
+--------------------------+

Each entry:
  encoding byte (1)         high bits select one of:
                              7-bit unsigned int (1 byte total)
                              6-bit length string (1+N bytes)
                              13-bit signed int
                              12-bit length string
                              16/24/32/64-bit signed int
                              16-bit length string
                              32-bit length string
  payload (variable)
  back-pointer (variable)   length encoded in 1-5 bytes; encodes the
                            position to walk backward in O(1)
```

The back-pointer makes listpack a **bidirectional** container; `LRANGE end -1` is as cheap to start from as `LRANGE 0 1`. FrankenRedis's standalone listpack decoder lives in `crates/fr-persist/src/listpack.rs` and is reused by both the RDB decoder (for upstream macro-node entries) and the stream entry parser.

### Pub/Sub fan-out cost model

Channel subscribers are tracked in two hash maps on `ServerState`:

```rust
pubsub_channel_subs: HashMap<Vec<u8>, HashSet<ClientId>>,   // channel → subscribers
pubsub_pattern_subs: HashMap<Vec<u8>, HashSet<ClientId>>,   // glob pattern → subscribers
pubsub_shard_subs:   HashMap<Vec<u8>, HashSet<ClientId>>,   // shard channel → subscribers
```

Cost of `PUBLISH channel msg`:
- Channel lookup: `O(1)`, direct hash hit.
- Per-pattern check: `O(num_patterns × glob_match_cost)`; every registered pattern is tested.
- Total: `O(num_channel_subs + num_pattern_subs)`; every subscriber gets the message appended to a per-client `pubsub_outbox` (a `HashMap<ClientId, Vec<PubSubMessage>>` on `ServerState`) in the same poll tick.

Cross-client delivery walks the subscriber set, pushes one `PubSubMessage::{Message,PMessage,SMessage}` envelope per subscriber into the outbox, and the event loop drains the outbox into each client's `write_buf` (encoding it as `*3\r\n$7\r\nmessage\r\n$<n>\r\n<channel>\r\n$<m>\r\n<payload>\r\n`) before the next `FileDispatch` phase flushes the buffers. There's no inter-thread queue because there's no second thread.

### Why a single-threaded mio loop (and not `tokio` / a thread pool)?

Operators ask about this choice often. Three reasons:

1. **Determinism.** Redis's behavior model is "one logical thread, commands execute atomically in arrival order." Multi-threading the data path means giving up that model; Dragonfly and KeyDB both had to invent per-shard sharding or per-connection serialization to recover something like it. FrankenRedis preserves the original semantics by inheriting the original design.
2. **Latency predictability.** A single-threaded mio loop has no lock contention, no context-switch jitter, no false-sharing across cores. The sub-millisecond p50 latency numbers in the Performance section fall out of that directly.
3. **Cognitive load.** The whole runtime fits in one synchronous mental model: read bytes, parse, dispatch, mutate, encode, write. There is no `tokio::spawn` to reason about, no `Arc<Mutex<...>>` over the store, no `async` color anywhere in the data path. The 5,076 conformance fixtures and 33 fuzz targets are all easier to write because of this. (An experimental per-core reactor mode, `--experimental-sharded-set-get-workers`, exists for single-key workloads; the default server is the single-threaded loop described here.)

The trade-off is that a single-threaded server doesn't scale across cores for raw throughput. Neither does vendored Redis, and the established operational pattern (one Redis process per core, partitioned by application sharding or by cluster) applies unchanged to FrankenRedis.

### Wire trace: `SET hello world` byte for byte

The literal hex of a `SET hello world` request and reply, for grounding:

```
Request                                          (35 bytes on the wire)
00000000  2a 33 0d 0a 24 33 0d 0a  53 45 54 0d 0a 24 35 0d   |*3..$3..SET..$5.|
00000010  0a 68 65 6c 6c 6f 0d 0a  24 35 0d 0a 77 6f 72 6c   |.hello..$5..worl|
00000020  64 0d 0a                                            |d..|

Reply                                              (5 bytes on the wire)
00000000  2b 4f 4b 0d 0a                                      |+OK..|
```

Reading the request:
- `*3\r\n` — RESP array header, 3 elements
- `$3\r\nSET\r\n` — bulk string of length 3 with payload `SET`
- `$5\r\nhello\r\n` — bulk string of length 5 with payload `hello`
- `$5\r\nworld\r\n` — bulk string of length 5 with payload `world`

Reading the reply: `+OK\r\n` is a RESP simple string carrying `OK`.

Every fixture in `fr-conformance` is some variation of this: argv in, expected reply out, then the harness checks the wire bytes against vendored Redis.

---

## Installation

### Prerequisites

- Use the Rust toolchain in `rust-toolchain.toml`, Cargo and a configured remote compilation helper (`rch`) for this workspace. Check disk health with `sbh` before building.
- The `fr-command` build needs the Redis command JSON files even when running without Redis. To run differential tests, also build the pinned Redis tree with a C toolchain. The upstream Tcl runners need Tcl 8.5 or later.

### From source

```bash
git clone https://github.com/Dicklesworthstone/frankenredis
cd frankenredis

# Stop here if the disk preflight fails.
sbh check --need 20G || exit 1

# Fresh checkout only. Leave an existing Redis tree intact and verify it
# separately with the pinned Tcl runner before using it as an oracle.
if [ ! -e legacy_redis_code/redis ]; then
    git clone --depth 1 --branch 7.2.4 https://github.com/redis/redis.git legacy_redis_code/redis || exit 1
    test "$(git -C legacy_redis_code/redis rev-parse HEAD)" = d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7 || exit 1
fi
test -f legacy_redis_code/redis/src/commands/get.json || exit 1
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 --release -p fr-server

./target/release/frankenredis --help
```

The workspace `Cargo.toml` sets `[profile.release]` (`opt-level = 3`, keeping cargo's
default `lto = false`, `codegen-units = 16`, `strip = "none"`). Performance claims are measured on the
dedicated `[profile.release-perf]` profile the workspace root defines
(`inherits = "release"`, `lto = "thin"`, `codegen-units = 1`,
`debug = "line-tables-only"`); build it with `--profile release-perf`.

### Build the bench harness

```bash
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 --release -p fr-bench
./target/release/fr-bench --help
```

### Build the conformance harness

```bash
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 --release -p fr-conformance --bins
./target/release/live_oracle_diff --help
```

### Workspace check / lint / test

Use the [validation commands](#validation-commands). A remote refusal, including an unsupported `cargo fmt` invocation, leaves that check outstanding. Keep local fallback disabled. For a clean overlay include `legacy_redis_code/redis/src/commands` explicitly as described in [AGENTS.md](AGENTS.md).

---

## Quick start

### Standalone server

```bash
mkdir -p ./data
./target/release/frankenredis \
  --bind 127.0.0.1 \
  --port 6379 \
  --mode strict \
  --aof ./data/appendonly.aof \
  --rdb ./data/dump.rdb
```

### Primary + replica + sentinel

```bash
# Primary
./target/release/frankenredis --port 6379 --aof p.aof --rdb p.rdb &

# Replica (connects to primary; FULLRESYNC then CONTINUE)
./target/release/frankenredis --port 6380 --aof r.aof --rdb r.rdb \
  --replicaof 127.0.0.1 6379 &

# An empty Sentinel starts without monitors. Add one for this local demo.
./target/release/frankenredis --port 26379 --sentinel &
redis-cli -p 26379 SENTINEL MONITOR mymaster 127.0.0.1 6379 1
redis-cli -p 26379 SENTINEL SET mymaster down-after-milliseconds 5000
```

### With auth

```bash
# Primary requires password
./target/release/frankenredis --port 6379 --config primary.conf

# Replica authenticates upstream
./target/release/frankenredis --port 6380 \
  --replicaof 127.0.0.1 6379 \
  --masterauth somepassword
```

### Talk to it

Any client that speaks RESP2 or RESP3 works: `redis-cli`, `iredis`, `hiredis`, `lettuce`, `node-redis`, `go-redis`, `redis-py`, etc.

```bash
redis-cli -p 6379
redis-cli -p 6379 --pipe < commands.txt
redis-cli -p 6379 monitor      # streaming MONITOR
redis-cli -p 6379 latency doctor
redis-cli -p 6379 acl whoami
```

---

## Configuration

FrankenRedis reads `--config <path>` in standard `redis.conf` format. The exact same keys you'd use in vendored Redis 7.2.4 are recognised. CLI flags override config-file values.

A minimal annotated config:

```conf
# ---- Network ----
bind            127.0.0.1
port            6379
tcp-backlog     511

# ---- Auth + ACL ----
# (Compatibility mode itself is a CLI flag: `--mode strict|hardened`,
#  defaulting to strict — no config-file key for it.)
requirepass     "change-me"
# Or load a checked-in users file:
# aclfile       /etc/frankenredis/users.acl

# ---- Persistence ----
appendonly      yes
appendfsync     everysec        # always | everysec | no
dir             /var/lib/frankenredis
dbfilename      dump.rdb

# Background snapshot triggers (Redis style: <seconds> <changes>)
save            3600 1
save            300 100
save            60  10000

# ---- Memory ----
maxmemory       4gb
maxmemory-policy allkeys-lru     # noeviction | allkeys-lru | allkeys-lfu |
                                  # allkeys-random | volatile-lru | volatile-lfu |
                                  # volatile-ttl  | volatile-random
maxmemory-samples 5

# ---- Replication ----
replica-read-only yes
repl-backlog-size  1mb
repl-timeout       60
repl-ping-replica-period 10
min-replicas-to-write 0
min-replicas-max-lag  10
# replicaof 10.0.0.1 6379
# masterauth "primary-password"

# ---- Lua scripting ----
lua-time-limit 5000
busy-reply-threshold 5000

# ---- Encoding thresholds (mirror upstream Redis 7.2.4 defaults) ----
hash-max-listpack-entries 512
hash-max-listpack-value    64
set-max-intset-entries    512
set-max-listpack-entries  128
set-max-listpack-value     64
zset-max-listpack-entries 128
zset-max-listpack-value    64
list-max-listpack-size     -2

# ---- Keyspace notifications ----
notify-keyspace-events ""

# ---- Slowlog / Latency ----
slowlog-log-slower-than 10000
slowlog-max-len         128
latency-monitor-threshold 0

# ---- Debug surface (default-deny per Redis 7.2) ----
enable-debug-command no
```

`CONFIG GET '*'` returns 230+ live keys (the static-defaults table in `fr-runtime` carries 232 entries; some are aliases for upstream spellings). `CONFIG REWRITE` writes back to the file passed via `--config`. Slave/replica aliases are emitted on both spellings (e.g. `slave-read-only` and `replica-read-only`).

### CLI flags

```
frankenredis [options]

  --port <PORT>                       Listen port (default: 6379)
  --bind <ADDR>                       Bind address (default: 127.0.0.1)
  --mode {strict|hardened}            Compatibility/security policy mode (default: strict)
  --aof <PATH>                        AOF file (enables AOF)
  --rdb <PATH>                        RDB snapshot file
  --config <PATH>                     redis.conf-compatible config file
  --replicaof <HOST> <PORT>           Become a replica of HOST:PORT
  --masteruser <USER>                 Username for upstream AUTH
  --masterauth <PASS>                 Password for upstream AUTH
  --enable-debug-command {no|local|yes}
                                      Allow DEBUG command surface (default: no;
                                      `local` permits DEBUG only over loopback)
  --sentinel                          Run in Sentinel mode (monitoring, SENTINEL
                                      command dispatch, failover; no keyspace)
  --io-uring-output                   Multishot receive + batched io_uring writes
                                      (needs a build with the `io-uring-writes`
                                      feature; fails closed otherwise)
  --experimental-sharded-set-get-workers <N>
                                      Per-core reactors over a partitioned
                                      keyspace for single-key commands (1-256);
                                      cross-key commands are refused
  --experimental-key-sharded-set-get-workers <N>
                                      Key-affinity variant of the above (mutually
                                      exclusive with it)
  --<config-key> <value>              Any redis.conf key, applied through CONFIG
                                      SET at startup (e.g. --maxmemory-policy
                                      allkeys-lru); an unknown key aborts startup
  --help, -h                          Show help
```

---

## Command surface

The default server reports 241 via `COMMAND COUNT`. Counts below group command names. The boot-only `--enable-hash-field-ttl yes` option adds field expiration commands such as `HEXPIRE`, `HTTL` and `HPERSIST`. The default is `no`.

| Family | Count | Highlights |
|---|---|---|
| Strings | 22 | GET, SET (`EX`/`PX`/`EXAT`/`PXAT`/`KEEPTTL`/`NX`/`XX`/`GET`), SETEX, PSETEX, SETNX, APPEND, GETRANGE, SETRANGE, INCR, DECR, INCRBY, DECRBY, INCRBYFLOAT, GETEX, GETDEL, GETSET, MSET, MSETNX, MGET, LCS, SUBSTR, STRLEN |
| Hashes | 16 | HSET, HGET, HGETALL, HMGET, HDEL, HINCRBY, HINCRBYFLOAT, HSCAN, HRANDFIELD (`COUNT`/`WITHVALUES`), HSETNX, HVALS, HKEYS, HLEN, HEXISTS, HSTRLEN |
| Lists | 22 | LPUSH, RPUSH, LPOP/RPOP (`COUNT`), LRANGE, LTRIM, LINSERT, LPOS (`RANK`/`COUNT`/`MAXLEN`), LMOVE, RPOPLPUSH, LMPOP, BLPOP, BRPOP, BLMOVE, BLMPOP, BRPOPLPUSH |
| Sets | 17 | SADD, SREM, SISMEMBER, SMISMEMBER, SCARD, SMEMBERS, SINTER, SUNION, SDIFF, SINTERSTORE, SUNIONSTORE, SDIFFSTORE, SINTERCARD, SRANDMEMBER (`COUNT`), SPOP (`COUNT`), SSCAN, SMOVE |
| Sorted sets | 35 | ZADD (`NX`/`XX`/`GT`/`LT`/`CH`/`INCR`), ZRANGE (`BYSCORE`/`BYLEX`/`REV`/`LIMIT`/`WITHSCORES`), ZREVRANGE, ZRANGESTORE, ZRANGEBYSCORE/ZREVRANGEBYSCORE, ZRANGEBYLEX/ZREVRANGEBYLEX, ZPOPMIN/ZPOPMAX (`COUNT`), BZPOPMIN, BZPOPMAX, ZMPOP, BZMPOP, ZDIFF/ZUNION/ZINTER + STORE forms, ZINTERCARD, ZRANDMEMBER, ZINCRBY, ZRANK/ZREVRANK (`WITHSCORE`), ZSCORE, ZMSCORE, ZCOUNT, ZLEXCOUNT, ZCARD, ZREM, ZREMRANGEBYRANK/SCORE/LEX, ZSCAN |
| Streams | 15 | XADD, XLEN, XDEL, XTRIM (`MAXLEN`/`MINID`, `~`/`=`), XRANGE/XREVRANGE/XPENDING/XAUTOCLAIM (exclusive `(N` bounds), XREAD (`BLOCK`/`STREAMS`), XREADGROUP, XCLAIM, XACK, XSETID, XINFO, XGROUP |
| Geo | 10 | GEOADD, GEOPOS, GEODIST, GEOHASH, GEORADIUS / GEORADIUS_RO, GEORADIUSBYMEMBER / GEORADIUSBYMEMBER_RO (with `STORE`/`STOREDIST` on the writable variants), GEOSEARCH, GEOSEARCHSTORE |
| HyperLogLog | 5 | PFADD, PFCOUNT, PFMERGE, PFDEBUG (`GETREG`/`DECODE`/`ENCODING`/`TODENSE`), PFSELFTEST |
| Bitmap | 7 | SETBIT, GETBIT, BITCOUNT, BITOP, BITPOS, BITFIELD (full bit field manipulation), BITFIELD_RO |
| Pub/Sub | 9 | SUBSCRIBE, UNSUBSCRIBE, PSUBSCRIBE, PUNSUBSCRIBE, PUBLISH, PUBSUB, SSUBSCRIBE, SUNSUBSCRIBE, SPUBLISH |
| Scripting | 8 | EVAL, EVALSHA, EVAL_RO, EVALSHA_RO, FCALL, FCALL_RO, FUNCTION, SCRIPT |
| Transactions | 5 | MULTI, EXEC, DISCARD, WATCH, UNWATCH |
| Server | 30+ | INFO, CONFIG (GET/SET/RESETSTAT/REWRITE/HELP), DBSIZE, FLUSHDB, FLUSHALL, SAVE, BGSAVE, BGREWRITEAOF, LASTSAVE, SWAPDB, SHUTDOWN, LATENCY, SLOWLOG, MONITOR, ROLE, COMMAND (COUNT/LIST/INFO/DOCS/GETKEYS/GETKEYSANDFLAGS), MEMORY (USAGE/STATS/DOCTOR), MODULE (LIST/LOAD/LOADEX/UNLOAD failure surfaces), LOLWUT, DEBUG, RESET, FAILOVER, WAIT, WAITAOF, TIME, REPLICAOF, SLAVEOF, READONLY, READWRITE, SYNC, PSYNC, REPLCONF, ASKING |
| Client | 19 | CLIENT SETNAME / GETNAME / ID / LIST / INFO / KILL / PAUSE / UNPAUSE / UNBLOCK / TRACKING / TRACKINGINFO / CACHING / GETREDIR / NO-EVICT / NO-TOUCH / SETINFO / REPLY / GET / HELP |
| Cluster | 20+ | CLUSTER INFO / MYID / SLOTS / SHARDS / NODES / KEYSLOT / RESET / ADDSLOTS / DELSLOTS / FLUSHSLOTS / FAILOVER / REPLICATE / REPLICAS / MEET / FORGET / SET-CONFIG-EPOCH / BUMPEPOCH / SAVECONFIG / LINKS / MYSHARDID / COUNTKEYSINSLOT / GETKEYSINSLOT / COUNT-FAILURE-REPORTS / ADDSLOTSRANGE / DELSLOTSRANGE / SETSLOT (live binary cluster bus gossip, PFAIL/FAIL quorum failover, manual FAILOVER [FORCE\|TAKEOVER], 60s FORGET ban, cross-node PUBLISH/SPUBLISH, MOVED/ASK routing and live slot migration) |
| Connection | 8 | AUTH, HELLO, PING, ECHO, SELECT, QUIT, CLIENT, RESET |
| ACL | 13 | All `ACL` subcommands listed above |
| Keys | 24 | DEL, EXISTS, TYPE, EXPIRE, EXPIREAT, PEXPIRE, PEXPIREAT, TTL, PTTL, EXPIRETIME, PEXPIRETIME, PERSIST, KEYS, RANDOMKEY, RENAME, RENAMENX, MOVE, COPY, TOUCH, UNLINK, DUMP, RESTORE, OBJECT (`ENCODING`/`REFCOUNT`/`IDLETIME`/`FREQ`/`HELP`), SCAN (`MATCH`/`COUNT`/`TYPE`) |
| Sort | 2 | SORT, SORT_RO (with `BY`/`GET`/`LIMIT`/`ALPHA`/`STORE` modifiers) |
| Migrate | 1 | MIGRATE (DUMP/RESTORE over TCP) |

---

## Persistence

### AOF

- The incremental log uses RESP commands. Recovery also depends on the base, manifest, selected database and enabled command set.
- Manifest-based multi-part layout: base RDB preamble + history files + incremental AOF files tracked in a manifest.
- `appendfsync everysec` / `always` / `no` (defaults to `everysec`).
- Replay policy: `AofReplayTailRepairPolicy::{Disabled, BoundedFinalSegment { max_tail_bytes }, HardenedNonAllowlisted}` selects how aggressively the server is allowed to recover from a torn tail; `BoundedFinalSegment` carries a `max_tail_bytes` cap so a malicious tail can't trigger unbounded repair.
- On Unix, `BGREWRITEAOF` forks a snapshot writer while the parent keeps serving commands and appending to a fresh incremental file. A durable bridge manifest retains the old base and all incremental files until the parent publishes the completed snapshot. Both RDB and RESP bases preserve writes made during the rewrite; interrupted or failed rewrites keep their recovery chain. Initial AOF enable/recovery establishes its durable baseline synchronously, and non-Unix builds retain a synchronous fallback.
- `INFO persistence` reports the active rewrite and its elapsed time. Concurrent rewrites are rejected, scheduled rewrites wait for other persistence children, and shutdown/reload settle an active child before replacing the dataset.
- AOF replay is fail-closed in strict mode: an unknown command inside a `MULTI` aborts the whole transaction rather than partially applying.

### RDB v11

- LZF compression on strings >20 bytes (pure-Rust port of Marc Lehmann's LZF, byte-for-byte compatible with vendored).
- Opcodes: `AUX` (0xFA), `SELECTDB` (0xFE), `RESIZEDB` (0xFB), `EXPIRETIME_MS` (0xFC), `EOF` (0xFF).
- CRC64 footer using the Redis polynomial.
- Encoder selects a compact upstream type tag per value shape (listpack/intset/hashtable/skiplist/quicklist).
- Decoder handles upstream type tags 11/16/17/18/19/20/21 including the two stream encodings.
- Check the RDB version and object types before importing. A field deadline uses a private object type. A function library can parse differently even with a valid checksum.

### Recovery with sidecars

Set `rdb-fec yes` in the configuration file to request sidecars. The default is `no`. Writes use RaptorQ 2.x and readers also handle legacy 1.8.1 sidecars. After committing a primary the server attempts to protect snapshots, manifests, bases and **sealed** incremental segments. Check for the files and a committed generation. An active tail can contain newer acknowledged writes outside the last checkpoint.

1. Stop writers and preserve a copy of the complete persistence directory, including the active tail, generation records, envelopes and symbols. Preserve the authentication key separately with restricted access. Test on a second copy.
2. Check the [startup recovery implementation](crates/fr-persist/src/startup_recovery.rs). SHA-256 ties decoded bytes to the recorded hash. HMAC authenticates the generation with a trusted key. A checksum alone cannot authenticate a replacement. Startup may repair eligible committed files in place and save a `.corrupt.*` copy.
3. For an offline repair, use `frankenredis --repair-rdb <PATH>` or `frankenredis --repair-aof <PATH>` on a working copy. Verify the receipt, decoded state, last expected writes and restart before cutover. If authentication, symbol coverage or tail replay fails, keep the originals and return to the last verified full backup. Reconcile the missing interval before serving writes.

The [upgrade trial](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md#decisions-under-failure-and-uncertainty) loaded an intact legacy set without authenticated generation records. Corrupting that copy caused startup to fail. A current complete generation relocated successfully and recovered one damaged block, with a matching forensic backup and committed receipt. A missing key blocked startup even for an intact primary with generation metadata. Transfer the full set over a protected channel and deliver the key separately. Never strip metadata to force startup.

Example offline commands on independent working copies follow.

```bash
frankenredis --repair-rdb /data/dump.rdb
frankenredis --repair-aof /data/appendonlydir/appendonly.aof.manifest
frankenredis --repair-aof /data/appendonlydir/appendonly.aof.1.base.rdb
frankenredis --repair-aof /data/appendonlydir/appendonly.aof.1.incr.aof
```

Each repair option runs alone and exits without loading server configuration or starting a listener. It verifies the authenticated generation and decoded length/hash, then validates a complete RDB or the appropriate AOF format before preserving or replacing the primary. AOF validation rejects incomplete frames, unfinished transactions, and RDB preambles in incremental files. A successful command prints the persisted recovery receipt as JSON; a failure exits nonzero with the repair error. Missing primaries are never recreated.

The generic `fr-fec recover --in-place <artifact>` command remains available for artifacts whose format is not RDB/AOF. In-place repair preserves the damaged primary in a collision-free forensic backup and publishes the repaired bytes atomically. Its v2 JSON receipt has a `publication_state`:

- `prepared`: the verified candidate and preserved primary have been recorded before replacement. An interrupted attempt can leave this state either before or after the rename; inspect the primary and authenticated generation before deciding whether the repair completed.
- `committed`: primary replacement and its directory durability barrier completed before the receipt was promoted. This records that repair, not subsequent changes to the file.

Receipt creation, writing, or syncing failure prevents primary replacement. A failure after replacement explicitly reports that the primary changed and retains the receipt for inspection. Retries reserve a fresh receipt instead of overwriting earlier evidence. File syncs are performed on all supported platforms; directory syncs follow the existing Unix persistence contract.

An active incremental AOF writer retains exclusive generation authority with its cached file descriptor. Reopening a protected incremental revokes its older recovery snapshot before appending; sidecar publication and repair refuse a busy writer. Close the writer before offline recovery. Missing or unexpectedly replaced incremental files trigger a fresh base from the live dataset instead of silently recreating history or acknowledging an obsolete descriptor.

### Eviction

`maxmemory-policy` covers `noeviction`, `allkeys-lru`, `allkeys-lfu`, `allkeys-random`, `volatile-lru`, `volatile-lfu`, `volatile-random`, `volatile-ttl`. LFU uses the upstream logarithmic counter with `LFU_INIT_VAL = 5` and a `lfu-log-factor` of 10.

---

## Replication

| Capability | State |
|---|---|
| `--replicaof` CLI bootstrap | ✓ |
| `REPLICAOF` / `SLAVEOF` from clients (incl. `REPLICAOF NO ONE`) | ✓ |
| `PSYNC` handshake (PING → AUTH → REPLCONF → PSYNC) | ✓ |
| `FULLRESYNC` snapshot streaming over TCP | ✓ |
| `CONTINUE` partial backlog replay | ✓ |
| `REPLCONF ACK` offset acknowledgement (no-direct-reply behavior) | ✓ |
| Replica reconnect with backoff | ✓ |
| `min-replicas-to-write` / `min-replicas-max-lag` write admission | ✓ |
| Replica-of-replica chaining | ✓ |
| `WAIT` / `WAITAOF` thresholds with saturating offset arithmetic | ✓ |
| `replica-priority` / `replica-announced` (for sentinel) | ✓ |
| Backlog rotation on `CONFIG SET repl-backlog-size` | ✓ |
| Authenticated upstream via `CONFIG SET masterauth` / `masteruser` | ✓ |

Both directions are exercised end-to-end in integration tests: vendored `redis-server` → FrankenRedis replica, and FrankenRedis primary → FrankenRedis replica → downstream FrankenRedis replica.

### Coordinated primary handoff

`FAILOVER [TO host port [FORCE]] [TIMEOUT milliseconds]` starts an asynchronous handoff. The primary pauses writes, expiration, and eviction while a replica acknowledges the frozen replication offset. It then becomes a replica and requests promotion through `PSYNC ... FAILOVER`, preserving the replication history. `TO` selects a registered replica; without it, the first caught-up replica is eligible. `TIMEOUT` bounds the catch-up phase, and `FORCE` bypasses the acknowledgement requirement only when that deadline expires. `INFO replication` exposes `master_failover_state` as `waiting-for-sync`, `failover-in-progress`, or `no-failover`.

Upstream connection, authentication, handshake, and snapshot reception advance without blocking the client event loop. `FAILOVER ABORT` remains available while the handoff is active, and `CLIENT UNPAUSE` cannot release its write pause. A recognized `CONTINUE` or `FULLRESYNC` commits the role change even if subsequent metadata or snapshot validation fails; recovery then continues as a replica.

If a complete `PSYNC ... FAILOVER` request is sent but its reply is lost or times out, the target may already have promoted. The old primary stays demoted with writes paused and logs that the outcome is unknown; it does not retry the ambiguous promotion automatically. Inspect and reconcile the target's role before using `FAILOVER ABORT`, which restores the old primary's role. This deliberately favors avoiding two writable primaries over automatic recovery from an uncertain handoff.

TCP regression scenarios cover FrankenRedis-only and Redis-only chains and both mixed implementations, checking counter preservation through handoff and replication of subsequent writes.

### Static cluster sharding

Multiple primary processes can serve disjoint portions of Redis's 16,384-slot keyspace. Each process loads the same ownership map from its own `cluster-config-file`, with exactly one record marked `myself`. `CLUSTER SLOTS` and `CLUSTER SHARDS` expose the complete map, and a request sent to the wrong primary receives a `MOVED` response. Transactions and scripts retain their slot and ownership checks, including when commands arrive together in one TCP pipeline.

For example, place this `nodes.conf` in node A's data directory:

```text
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 127.0.0.1:7000@17000,,shard-id=cccccccccccccccccccccccccccccccccccccccc myself,master - 0 0 1 connected 0-8191
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 127.0.0.1:7001@17001,,shard-id=dddddddddddddddddddddddddddddddddddddddd master - 0 0 1 connected 8192-16383
vars currentEpoch 1 lastVoteEpoch 0
```

Node B's `nodes.conf` contains the same records, with `myself` on B instead:

```text
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 127.0.0.1:7000@17000,,shard-id=cccccccccccccccccccccccccccccccccccccccc master - 0 0 1 connected 0-8191
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 127.0.0.1:7001@17001,,shard-id=dddddddddddddddddddddddddddddddddddddddd myself,master - 0 0 1 connected 8192-16383
vars currentEpoch 1 lastVoteEpoch 0
```

Start each process with its own existing data directory:

```bash
./target/release/frankenredis --port 7000 --cluster-enabled yes --dir /srv/frankenredis/a
./target/release/frankenredis --port 7001 --cluster-enabled yes --dir /srv/frankenredis/b
```

The parser accepts healthy `master` and `slave` records with an optional `myself` flag. It rejects conflicting slot ownership, duplicate IDs, unusable peer endpoints, malformed migration markers, unknown replica parents, replica chains, and unsupported failure flags before replacing the configuration. Replicas cannot own slots or migration markers and must share their primary's shard ID. Node identities, IPv4/IPv6 addresses, hostnames, endpoint metadata, epochs, replica relationships and local importing/migrating markers survive rewrites and RDB reloads. `cluster-preferred-endpoint-type` controls both redirects and topology discovery.

An empty slot can be reassigned with `CLUSTER SETSLOT <slot> NODE <node-id>` on each primary. A source that still holds keys in the slot refuses the handoff. Successful changes are saved automatically, and blocked key requests on the previous owner wake with the appropriate redirect. Moving a primary's final slot requires `CONFIG SET cluster-allow-replica-migration no`; automatic conversion into a cluster replica is not implemented.

#### Static replicas and replica reads

A configured replica automatically connects to its primary using the existing replication transport, receives a full snapshot, and follows subsequent writes. To add a replica of node A on port 7002, include this record in every node's configuration, adding `myself,` to its flags only in the replica's own file:

```text
eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee 127.0.0.1:7002@17002,,shard-id=cccccccccccccccccccccccccccccccccccccccc slave aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0 0 1 connected
```

Start the replica with `--port 7002 --cluster-enabled yes --dir /srv/frankenredis/a-replica`. Its configuration supplies the upstream; standalone `REPLICAOF` is unavailable in cluster mode. `CLUSTER REPLICATE <primary-node-id>` changes that relationship and saves it automatically. An empty primary with no slots or configured replicas may become a replica. An existing replica may change primaries while retaining its current dataset until the replacement snapshot arrives.

Connections to a replica receive `MOVED` by default. `READONLY` enables reads of its primary's slots for that connection, including read-only transactions, scripts/functions, and blocking `XREAD`. `READWRITE` restores redirects. Writes still redirect to the primary, and requests for another primary's slots and cross-slot requests retain the usual checks. Replica reads can lag the primary. In cluster mode, `PUBLISH` broadcasts across peers via `CLUSTERMSG_TYPE_PUBLISH` and `SPUBLISH` forwards to shard peers via `CLUSTERMSG_TYPE_PUBLISHSHARD`.

`CLUSTER NODES`, `CLUSTER REPLICAS`, `CLUSTER SLOTS` and `CLUSTER SHARDS` report replica roles and relationships. Readiness and replication offsets come from the local upstream or directly connected downstream replica. Without gossip, a replica belonging to another primary has no observed offset here: `SHARDS` reports it as loading, and `SLOTS` omits it until this node has direct evidence that it is ready. A replica's `CLUSTER RESET` clears its data, becomes a primary, and invalidates the previous replication history so downstream replicas must obtain a fresh snapshot.

#### Live slot migration

A populated slot can move between configured primaries while clients continue using the cluster. Set the destination to `IMPORTING` and the source to `MIGRATING`, then transfer keys with `MIGRATE`. The transfer sends `RESTORE-ASKING` to the destination, preserves values and remaining TTLs, and deletes source keys only after the destination acknowledges them.

The source continues serving keys it holds. Missing keys receive `ASK` redirects to the destination; clients send `ASKING` there before retrying. `ASKING` applies to one completed command or the following transaction, including time spent blocked. Multikey operations whose keys are split across the two nodes return `TRYAGAIN` before making changes. The same admission check covers a complete `EXEC` queue, and scripts inherit the caller's importing permission.

For the two nodes above, `{bar}` keys share slot 5061. A handoff starts with:

```bash
redis-cli -p 7001 CLUSTER SETSLOT 5061 IMPORTING aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
redis-cli -p 7000 CLUSTER SETSLOT 5061 MIGRATING bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
redis-cli -p 7000 CLUSTER GETKEYSINSLOT 5061 100
redis-cli -p 7000 MIGRATE 127.0.0.1 7001 "" 0 5000 KEYS "{bar}:one" "{bar}:two"
```

Use the keys returned by `GETKEYSINSLOT` and repeat in batches until the source's `CLUSTER COUNTKEYSINSLOT 5061` is zero. Then assign ownership on the destination and on every other configured primary:

```bash
redis-cli -p 7001 CLUSTER SETSLOT 5061 NODE bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
redis-cli -p 7000 CLUSTER SETSLOT 5061 NODE bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
```

Successful transitions save the local migration markers automatically. They can resume after a restart alongside data recovered from the configured RDB/AOF persistence. Final ownership clears the relevant markers, redirects blocked clients on the old owner, and unsubscribes its shard-channel subscribers with `SUNSUBSCRIBE` notifications. `CLUSTER SETSLOT <slot> STABLE` clears local transition state without moving keys or changing ownership; reconcile any keys already transferred before using it to abandon a handoff.

The live mio Cluster Bus listens on `port + 10000` or `cluster-port`. Keep that port private. `CLUSTER MEET` starts gossip. Peers exchange epochs and slot bitmaps, evaluate quorum failures and elect replicas. To change a replica's primary, issue `CLUSTER REPLICATE <node-id>` on that replica, then verify the assignment on all peers. Save the original node ID for rollback. Automatic replica migration is still missing.

The [six-node TCP tests](crates/fr-server/tests/tcp_e2e_test.rs) exercise live processes. Of the 10,000 [simulation seeds](crates/fr-conformance/tests/dst_simulation.rs), 100 use full wire transport and 16,384 slots. The remainder use reduced topologies with 300 slots. A simulated restart retains state. Test an actual restart and final-slot movement before resharding.

---

## Sentinel

The `fr-sentinel` crate is a clean-room reimplementation of Redis Sentinel, modeled on the same conceptual layers as `redis/src/sentinel.c`. `frankenredis --sentinel` brings a process up in sentinel mode: no keyspace, the `SENTINEL` command surface, and a monitoring tick that PINGs, INFOs and gossips on every monitored master and every replica it discovers. The failover state machine in `fr-sentinel::failover` is pure; the server loop drives it once a second and performs the `SLAVEOF` writes it asks for (`fr_sentinel::failover::failover_step`), so both `SENTINEL FAILOVER` and automatic failover after O_DOWN promote the best replica, reconfigure the rest, and demote a former master that comes back. Sentinels also exchange `SENTINEL IS-MASTER-DOWN-BY-ADDR` questions over persistent non-blocking links (a blocking ask deadlocks three single-threaded sentinels that ask each other in the same tick), so O_DOWN for a quorum above 1 rests on the peers' answers; the failover is upstream's two-step election (claim an epoch, ask for votes in the same tick, win a majority and at least `quorum` ballots, or abort at the election timeout), and a sentinel that lost learns the new master from the leader's hello on the promoted replica's channel. A replica that reports `role:master` is only converted back once this sentinel's own master looks sane and the role has held for four publish periods, as upstream's convert-to-slave path does; without that grace a follower demoted the replica a peer had just promoted. Startup `sentinel.conf` loading (`sentinel monitor`, `down-after-milliseconds`, `failover-timeout`, `parallel-syncs`, `auth-pass`, `auth-user`, `notification-script`, `client-reconfig-script`, `announce-ip`, `announce-port`, `known-replica`, `known-sentinel`, `current-epoch`, `myid`), atomic `SENTINEL FLUSHCONFIG` rewrites, and bounded `notification-script` / `client-reconfig-script` execution (`run_pending_scripts` across the upstream `LL_WARNING` event catalog with `auth-pass`/`auth-user` redaction) are all wired live.

```
┌──────────────────────────────────────────────────────────────────┐
│ fr-sentinel state                                                │
│                                                                  │
│   myid: [u8; 40]                                                 │
│   current_epoch: u64       (raft-like configuration epoch)       │
│   masters: HashMap<String, SentinelRedisInstance>                │
│                                                                  │
│   per-instance:                                                  │
│     - link, last_pub_time, last_hello_time                       │
│     - s_down_since_time, o_down_since_time, down_after_period    │
│     - role_reported, slave_repl_offset, slave_priority           │
│     - failover_state ∈ {None, WaitStart, SelectSlave,            │
│                         SendSlaveofNoone, WaitPromotion,         │
│                         ReconfSlaves, UpdateConfig}              │
│     - leader, leader_epoch, failover_epoch                       │
└──────────────────────────────────────────────────────────────────┘
```

| Component | Where |
|---|---|
| `__sentinel__:hello` pub/sub discovery (publish/parse `HelloMessage`) | `discovery.rs` |
| Periodic PING/INFO + S_DOWN evaluation | `health.rs` |
| Quorum-voted O_DOWN with vote staleness filtering | `consensus.rs` |
| Epoch-based leader election (`LeaderVote { voter_runid, leader_runid, epoch }`) | `consensus.rs` |
| 7-state failover machine, slave selection by priority → repl_offset → runid | `failover.rs` |
| `SENTINEL` command surface (MYID/MASTERS/MASTER/REPLICAS/SENTINELS/MONITOR/REMOVE/SET/RESET/GET-MASTER-ADDR-BY-NAME/CKQUORUM/FLUSHCONFIG/FAILOVER/PENDING-SCRIPTS/INFO-CACHE/DEBUG/HELP) | `commands.rs` |

Start each peer with its own writable `sentinel.conf` and `--sentinel --config sentinel.conf`. Without configured monitors, `SENTINEL MASTERS` returns an empty list. For a three-peer test use `sentinel monitor mymaster 127.0.0.1 6379 2` with distinct local peer ports. Save each config before changes.

Check `SENTINEL GET-MASTER-ADDR-BY-NAME mymaster` on every peer. The local binary loaded the monitor. The signed release reported no such primary, even when the primary was running. A runtime `SENTINEL MONITOR` worked on both builds. Verify `SENTINEL CKQUORUM mymaster` after peer discovery and again after restart. A prior local three-peer quorum-two failover passed. Split votes and cold restarts from disk need separate verification.

---

## ACL

Use an isolated instance for the example below. Inspect existing users with `ACL USERS`. Back up the configured ACL file before using `ACL SAVE`, which replaces its contents.

| Feature | State |
|---|---|
| Per-command `+cmd` / `-cmd` | ✓ |
| Per-category `+@cat` / `-@cat` | ✓ |
| `allcommands` / `nocommands` / `allkeys` / `allchannels` / `reset` | ✓ |
| Key patterns `~pattern` | ✓ |
| Channel patterns `&pattern` | ✓ |
| Ordered command and category changes | Check your build with the example below |
| ACL log with negative-count clamp | ✓ |
| `ACL SAVE` / `ACL LOAD` against an ACL file | ✓ |
| `%R` / `%W` / `%RW` key selectors (Redis 7.0 feature) | ✓ (enforced at dispatch alongside `~pattern`) |

### How ACL rule order affects GET

On a disposable server with no existing `guide` user, keep the test account disabled and inspect its permissions with `ACL DRYRUN`.

```bash
redis-cli ACL SETUSER guide reset off '~cache:*' '-@all' '-get' '+@read'
redis-cli ACL DRYRUN guide GET cache:foo
redis-cli ACL SETUSER guide '-get'
redis-cli ACL DRYRUN guide GET cache:foo
redis-cli ACL SETUSER guide '+get'
redis-cli ACL DRYRUN guide GET outside
redis-cli ACL DELUSER guide
```

In Redis 7.2.4 and local binary `77178c6c`, the first check returns OK because the later read category grants GET again. The second denies GET. The third denies access to the key outside `cache:*`. The signed v0.3.0 binary denied the first request too. Test each user with both allowed and denied examples on the exact build you plan to deploy.

---

## Conformance harness

FrankenRedis deliberately uses multiple independent fidelity layers. The 5,076-case corpus is strong bespoke differential coverage; it is **not** presented as a substitute for upstream Redis's own tests.

```bash
# Run the in-process conformance suite (FrankenRedis runtime vs declared expectations)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 -p fr-conformance -- --nocapture

# Run a single fixture in `command` mode against a live vendored Redis 7.2.4
# on host:port. The binary takes positional <mode> <fixture> [host] [port]
# plus optional --log-root / --json-out / --run-id / --case flags.
./target/release/live_oracle_diff \
    command crates/fr-conformance/fixtures/core_zset.json 127.0.0.1 6390

# Orchestrate the broader Redis-vs-FrankenRedis parity matrix.
./target/release/live_oracle_orchestrator --matrix parity --host 127.0.0.1 --port 6390
```

### Redis 7.2.4's own upstream Tcl tests

The repository runs the **unmodified upstream Redis 7.2.4 test harness itself** against FrankenRedis. Qualification verifies Redis at the exact release commit `d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7` (or its fail-closed non-git content-tree SHA-256), builds its test-support binaries, and uses upstream's native external-server support (`runtest --host/--port`).

There are two upstream lanes:

- `scripts/upstream_redis_tcl_fidelity.py`: a fast, blocking anti-vacuity gate over 72 selected client-visible assertions spanning strings, integer arithmetic, keyspace semantics, transactions, and protocol behavior.
- `scripts/upstream_redis_tcl_full.py`: the complete default external-mode lane. It obtains the unit inventory from `runtest --list-tests`, schedules every listed unit, requires each one to complete exactly once, preserves Redis's own `external:skip` decisions, detects early FrankenRedis exits/timeouts/partial runs, and emits a structured JSON report plus the raw Tcl log.

Release candidates run `scripts/upstream_redis_tcl_full.py` directly on a Tcl-equipped build host as part of the **`/dsr`** qualification pipeline (never GitHub Actions), requiring **`anti_vacuity_ok == true`**, `completed_unit_count == expected_unit_count`, zero failing assertions, and committing `artifacts/upstream_redis_tcl_full/report.json` and `runtest.log` in-tree as durable release evidence (see `AGENTS.md`).

Redis also ships separate `runtest-cluster`, `runtest-sentinel`, and `runtest-moduleapi` entrypoints. Those are different evidence classes: cluster/Sentinel own multi-process topologies, while module API tests build and load native Redis C modules. They are not silently counted as passing external-server tests.

### What's inside the bespoke corpus

```
crates/fr-conformance/fixtures/
├── core_strings.json          (307 cases)   core_zset.json       (324 cases)
├── core_server.json           (282 cases)   core_stream.json     (273 cases)
├── core_scripting.json        (272 cases)   core_expiry.json     (256 cases)
├── core_generic.json          (232 cases)   core_list.json       (212 cases)
├── core_transaction.json      (192 cases)   core_config.json     (168 cases)
├── core_set.json              (164 cases)   core_connection.json (147 cases)
├── core_errors.json           (144 cases)   core_hash.json       (137 cases)
├── core_acl.json              (130 cases)   core_client.json     (127 cases)
├── core_blocking.json         (119 cases)   core_hyperloglog.json(119 cases)
├── core_object.json           (116 cases)   core_scan.json       (113 cases)
├── core_bitmap.json           (110 cases)   core_copy.json       (102 cases)
├── core_geo.json              (101 cases)   core_debug.json       (97 cases)
├── core_sort.json              (88 cases)   core_function.json    (87 cases)
├── core_cluster.json           (82 cases)   core_pubsub.json      (78 cases)
├── core_replication.json       (76 cases)   core_module_sentinel  (61 cases)
├── core_wait.json              (53 cases)   core_migrate.json     (51 cases)
├── core_pfdebug.json           (50 cases)
└── fr_p2c_*  packet journeys (event-loop, dispatch, ACL,
                                replication x2, cluster, expire/evict,
                                TLS — 8 fixture files)
```

Total: **5,076 cases across 44 suite fixture files** (counted from the JSON on disk; the tree above lists the major families). Each case carries an `argv`, a `now_ms`, and an `ExpectedFrame` (`Simple` / `Error` / `Integer` / `Bulk` / `Array` / `SimplePattern` with `{hex40}` and `{int}` placeholders). Some carry threat-event expectations and structured-log contracts.

### Differential testing

The harness can execute the same case on both FrankenRedis and a live Redis 7.2.4 oracle and compare RESP frames byte-for-byte. Field-ordering canonicalization keeps RESP3 Map/Set replies stable across runs. An exemption audit file (`live_oracle_audit_exemptions.json`, schema `live_oracle_audit_exemptions/v2`) lists fixtures intentionally excluded from a particular live-oracle matrix because they require specialized harnesses (multi-client blocking, dedicated replication-handshake harness, dedicated persist-replay path, TLS-enabled oracle); each exemption records its replacement coverage.

The main conformance workflow pins the oracle to Redis 7.2.4 and runs the broad `parity` matrix. The separate complete-upstream workflow runs Redis's own default Tcl suite and preserves its report as release evidence.

---

## Fuzzing

The workspace tracks 33 `cargo-fuzz` targets under `fuzz/` and seed files in 31 corpus directories. These counts describe the inputs available. Check the execution log for the target, revision, run count and failures.

| Target group | Targets |
|---|---|
| Wire protocol | `fuzz_resp_parser`, `fuzz_resp_roundtrip`, `fuzz_resp_configured_sequences`, `fuzz_inline_parser`, `fuzz_command_parse`, `fuzz_command_parse_advanced`, `fuzz_command_option_parsers` |
| RDB | `fuzz_rdb_encode_round_trip`, `fuzz_rdb_decoder`, `fuzz_rdb_structured` |
| AOF | `fuzz_aof_decoder`, `fuzz_aof_manifest_parser` |
| Data structures | `fuzz_store_bitops`, `fuzz_store_hll`, `fuzz_store_scan_family`, `fuzz_store_stream_groups`, `fuzz_keyspace_events` |
| Runtime + VM | `fuzz_runtime_sequence`, `fuzz_runtime_execute_bytes`, `fuzz_differential_runtime`, `fuzz_eventloop_validators` |
| Scripting | `fuzz_lua_eval`, `fuzz_function_restore` |
| Replication + protocol | `fuzz_psync_reply`, `fuzz_migrate_request`, `fuzz_dump_restore`, `fuzz_client_tracking` |
| Sentinel | `fuzz_sentinel_parsers` |
| Misc | `fuzz_client_reply`, `fuzz_glob_match`, `fuzz_config_file`, `fuzz_tls_config`, `fuzz_acl_rules` |

On a configured worker with cargo-fuzz installed, request a bounded campaign from the workspace. Check the worker result before recording any coverage.

```bash
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo fuzz run fuzz_resp_parser -- -runs=1000
```

---

## Observability

FrankenRedis emits the same observability surface Redis operators are used to, plus a few additions driven by the threat-event ledger.

### `INFO`

`INFO` returns these sections (use `INFO server` etc. to scope, or `INFO all` for everything):

| Section | What's in it |
|---|---|
| `server` | `redis_version` (advertised as `7.2.4` for client compatibility), `run_id`, `tcp_port`, `process_id`, `uptime_in_seconds`, `uptime_in_days`, `arch_bits`, `os`, etc. ~21 fields |
| `clients` | `connected_clients`, `cluster_connections`, `maxclients`, `client_recent_max_input_buffer`, `client_recent_max_output_buffer`, `blocked_clients`, etc. |
| `memory` | `used_memory`, `used_memory_rss` (read from `/proc/self/status`), `used_memory_peak`, `maxmemory`, `maxmemory_policy`, `mem_fragmentation_ratio`, etc. |
| `persistence` | `loading`, `rdb_changes_since_last_save` (dirty counter), `rdb_bgsave_in_progress`, `rdb_last_save_time`, `aof_enabled`, `aof_rewrite_in_progress`, `aof_last_bgrewrite_status`, `aof_last_write_status`, and when `appendonly yes` the AOF sizing group (`aof_current_size`, `aof_base_size`, `aof_pending_rewrite`, `aof_buffer_length`, `aof_pending_bio_fsync`, `aof_delayed_fsync` — with structural zeroes where FrankenRedis's synchronous/non-BIO path has no queued background fsyncs). |
| `stats` | `total_connections_received`, `total_commands_processed`, `instantaneous_ops_per_sec`, `total_net_input_bytes`, `total_net_output_bytes`, `rejected_connections`, `expired_keys`, `evicted_keys`, etc. |
| `cpu` | `used_cpu_sys`, `used_cpu_user`, `used_cpu_sys_children`, `used_cpu_user_children` |
| `replication` | `role`, `connected_slaves`, `min_slaves_good_slaves`, `master_replid`, `master_repl_offset`, plus per-replica lines; on a replica, `master_host`, `master_link_status`, `master_sync_in_progress`, `slave_priority`, `slave_read_only`, `replica_announced`. |
| `commandstats` | per-command `calls`, `usec`, `usec_per_call`, `rejected_calls`, `failed_calls` |
| `errorstats` | per-error-prefix counts (e.g., `errorstat_WRONGTYPE:count=N`) |
| `latencystats` | per-event latency-monitor entries |
| `keyspace` | per-database `keys=N,expires=N,avg_ttl=N` |

### `SLOWLOG` and `LATENCY`

`SLOWLOG GET [n]` returns the last `slowlog-max-len` commands whose execution exceeded `slowlog-log-slower-than` microseconds, each with a unique id, a client name/address, and the full argv. `LATENCY HISTORY <event>` and `LATENCY DOCTOR` work the same way they do upstream and are wired through real timing instrumentation around the dispatch path.

### `MONITOR`

`MONITOR` streams every successful command back to the subscribing client in the canonical `<unix-ts.us> [<db> <client>] <argv...>` format, exactly as Redis does. Use it to debug client traffic in dev; never enable it in production-hot paths.

### `CLIENT LIST` / `CLIENT INFO`

`CLIENT LIST` returns one line per connected client with the standard fields: `id addr laddr fd name age idle flags db sub psub ssub multi qbuf qbuf-free argv-mem multi-mem rbs rbp obl oll omem tot-mem events cmd user redir resp lib-name lib-ver`. The flag string preserves the upstream alphabet (`e` evicted, `T` no-touch, `t` keys-tracking, `b` blocked, `P` pubsub, `r` readonly, `x` MULTI/EXEC, …) so existing dashboards and parsers keep working.

### Keyspace notifications

`CONFIG SET notify-keyspace-events <flags>` (e.g. `AKE` for all-keyspace + all-key-events) wires Redis-style `__keyspace@<db>__:<key>` and `__keyevent@<db>__:<event>` publication. Event names match upstream for `BITOP`, `PFADD`, `*STORE`, `XGROUP`, the blocking-pop family, and the rest, all pinned during the April–May parity sweeps.

### Threat-event ledger

Hardened mode defaults to `threat-ledger.jsonl` in the working directory. Strict mode needs an explicit path for disk output. Set `--threat-ledger-file /path/to/ledger.jsonl` or `CONFIG SET threat-ledger-file <path>`. An empty value disables the writer. Check the exact name with `CONFIG GET threat-ledger-file`.

The writer batches recorded events in the loop. Rows use `fr_threat_ledger_v1` with timestamps, reason codes, actions and digests. The in-memory history is bounded, writes can fail and some paths produce no row. Use a protected writable directory and verify a known event after startup. For example, on a private password-protected test instance, an unauthenticated command produced an `auth.noauth_gate_violation` row. A malformed TCP frame produced an error with no corresponding row.

---

## Embedding `fr-*` crates in your own project

The examples use a sibling checkout named `frankenredis`. Put each Rust snippet inside `fn main() -> Result<(), Box<dyn std::error::Error>>` and finish with `Ok(())`. Use the workspace toolchain and the Redis command inputs described under [installation](#from-source). The snippets have been checked against the source signatures. A remote compile and run is still outstanding.

### Parse and emit RESP without running a server

```toml
# Cargo.toml
[dependencies]
fr-protocol = { path = "../frankenredis/crates/fr-protocol" }
```

```rust
use fr_protocol::{ParseResult, ParserConfig, RespFrame, parse_frame_with_config};

let cfg = ParserConfig {
    max_bulk_len: 16 * 1024 * 1024,   // 16 MiB per bulk
    max_array_len: 1_000_000,
    max_recursion_depth: 32,
    allow_resp3: true,                // opt-in; default is false (fail-closed)
    pre_auth: None,
};

let ParseResult { frame, consumed } =
    parse_frame_with_config(b"*1\r\n$4\r\nPING\r\n", &cfg)?;
assert_eq!(consumed, 14);
assert!(matches!(frame, RespFrame::Array(_)));

// Encoding is a method on RespFrame:
let mut out = Vec::with_capacity(64);
RespFrame::SimpleString("PONG".into()).encode_into(&mut out);
assert_eq!(out, b"+PONG\r\n");
```

This gives you a hardened RESP2/3 codec with CRLF-injection sanitization and configurable limits, useful for proxies, gateways, or anywhere you need to speak RESP without owning a key/value store. The default `ParserConfig::default()` keeps `allow_resp3 = false` to preserve the fail-closed posture on untrusted input.

### Use the data engine as a typed in-memory store

```toml
[dependencies]
fr-store = { path = "../frankenredis/crates/fr-store" }
```

```rust
use fr_store::Store;

let mut store = Store::new();
let now_ms: u64 = 1_778_889_600_000;

// SET hello world (no TTL):
store.set(b"hello".to_vec(), b"world".to_vec(), None, now_ms);
let v = store.get(b"hello", now_ms).unwrap().unwrap();
assert_eq!(v, b"world");

// SET with a 5-second PX TTL:
store.set(b"session:42".to_vec(), b"alice".to_vec(), Some(5_000), now_ms);

// ZSet with full upstream-compatible ordering (total_cmp on f64, lex tie-break):
store
    .zadd(
        b"leaderboard",
        &[(1.0, b"alice".to_vec()), (3.5, b"bob".to_vec())],
        now_ms,
    )
    .unwrap();
let asc = store.zrange(b"leaderboard", 0, -1, now_ms).unwrap();
assert_eq!(asc, vec![b"alice".to_vec(), b"bob".to_vec()]);
```

Most `Store` mutators take a trailing `now_ms: u64` because expiry, LFU decay, and `OBJECT IDLETIME` all consult it. Pass a real wall-clock time in milliseconds, or a deterministic value if you're driving from a test harness.

### Replay RDB or AOF outside the server

```toml
[dependencies]
fr-persist = { path = "../frankenredis/crates/fr-persist" }
```

```rust
use fr_persist::{decode_rdb, decode_aof_stream};

let bytes = std::fs::read("dump.rdb")?;
let (entries, aux) = decode_rdb(&bytes).expect("supported RDB snapshot");
println!("snapshot taken by redis-ver = {:?}", aux.get("redis-ver"));
for entry in entries {
    println!("db={} key={:?} expire_ms={:?}",
             entry.db, entry.key, entry.expire_ms);
}

let aof_bytes = std::fs::read("example.incr.aof")?;
let records = decode_aof_stream(&aof_bytes).expect("complete RESP command stream");
for rec in records {
    println!("argument count = {}", rec.argv.len());
}
```

Use a copy of a supported RDB and a separate RESP-only incremental segment. A manifest and an RDB preamble need their own readers. Decoding a single segment does not reconstruct the full database.

### Drive the runtime without owning a socket

```toml
# Cargo.toml
[dependencies]
fr-runtime = { path = "../frankenredis/crates/fr-runtime" }
fr-config  = { path = "../frankenredis/crates/fr-config" }
fr-protocol = { path = "../frankenredis/crates/fr-protocol" }
```

```rust
use fr_config::RuntimePolicy;
use fr_runtime::Runtime;

let mut rt = Runtime::new(RuntimePolicy::default());          // strict mode
// or:  Runtime::new(RuntimePolicy::hardened())               // hardened mode

let now_ms: u64 = 1_778_889_600_000;
let reply = rt.execute_bytes(
    b"*3\r\n$3\r\nSET\r\n$3\r\nfoo\r\n$3\r\nbar\r\n",
    now_ms,
);
assert!(reply.ends_with(b"+OK\r\n"));
```

`Runtime` exposes `execute_bytes`, `execute_frame`, and `execute_frame_with_unix_time_us` for tests, embedded use, or building alternative front-ends (UDP gateway, Unix-socket-only deployments, HTTP/JSON adapter). `RuntimePolicy::default()` selects strict mode with an empty hardened allowlist; `RuntimePolicy::hardened()` selects hardened mode pre-loaded with `HARDENED_ALLOWLIST_DEFAULT`.

### Build a custom benchmark harness

Build `fr-bench` with the [bench harness command](#build-the-bench-harness). Keep the workload, client count, pipeline depth, host and builds with each result so you can compare equivalent runs.

---

## Benchmarking methodology

The Performance table above is the surface report; this is how the harness actually produces those numbers.

### What `fr-bench` measures

`fr-bench` is a TCP load generator written specifically for FrankenRedis but speaking standard RESP2, so it works against any Redis-compatible server. For each workload it:

1. Opens `--clients` TCP connections (default: 50) and authenticates if needed.
2. Pre-fills the keyspace where the workload requires it (e.g. `LPOP` needs lists populated).
3. Drives `--requests` total operations (default: 100,000) round-robin across the connections.
4. For each request, samples `(send_unix_us, recv_unix_us)` and records `(recv − send)` into a `Histogram<u64>` (HdrHistogram, max value 60 s) at microsecond precision.
5. At the end, computes `p50`, `p95`, `p99`, `p999`, `max`, `mean`, `samples`, plus `ops_per_sec = requests / total_time_sec`, `bytes_sent`, and `bytes_received`.

Results are normalized into the `frankenredis_baseline/v1` JSON schema. Fifteen workload variants ship:

| Workload | Shape |
|---|---|
| `set`   | `SET key value` with a 3-byte payload (configurable via `--datasize`) |
| `get`   | `GET key` (after pre-fill) |
| `incr`  | `INCR key` |
| `lpush` | `LPUSH key value` |
| `lpop`  | `LPOP key` (after pre-fill of `requests / keyspace / pipeline` per key) |
| `hset`  | `HSET key field value` |
| `hget`  | `HGET key field` (after pre-fill) |
| `xadd_maxlen` | `XADD key MAXLEN ~ 1000 * field value` stream append + trim |
| `integer_get` | `GET` against integer-encoded keys |
| `mixed` | 50% `GET` / 50% `SET` blend |
| `zrange_withscores` | `ZRANGE key 0 -1 WITHSCORES` over pre-filled sorted sets |
| `lrange` | `LRANGE key 0 -1` over pre-filled lists |
| `hgetall` | `HGETALL key` over pre-filled hashes |
| `smembers` | `SMEMBERS key` over pre-filled sets |
| `dump` | `DUMP key` RDB serialization over pre-filled keys |

### Pipelining

`--pipeline N` sends `N` RESP commands per round-trip without waiting. That mode produces the `pipeline=16` numbers in the Performance table. Pipelined latency is intentionally higher per-request (the request waits for `N−1` siblings to also clear the queue) but throughput goes up substantially: Redis can do nearly an order of magnitude more ops/sec at `pipeline=16` than at `pipeline=1`.

### Why HdrHistogram

Mean and median latency are misleading for server workloads; the long tail is where user-visible jitter actually comes from. HdrHistogram lets you read `p99`, `p99.9`, and `max` with constant-time queries on a fixed-memory data structure with bounded relative precision. The harness uses microsecond buckets up to 60 s, which is enough headroom that no real request ever clips the top of the histogram (it would mean a 60-second timeout).

### The regression gate

`./scripts/benchmark_gate.sh` runs fresh `fr-bench` captures, compares them to the checked-in baselines, and exits non-zero if any workload regresses past the configured thresholds:

```bash
FR_BENCH_THROUGHPUT_DROP_PCT=10   # fail if throughput drops more than 10%
FR_BENCH_P99_REGRESSION_PCT=20    # fail if p99 grows more than 20%
./scripts/benchmark_gate.sh
```

Each run writes raw per-workload reports, side-by-side comparisons, and an aggregate gate report under `artifacts/benchmark/<run-id>/`. The intent is that any optimization PR can attach the artifacts directory and let a reviewer see "what changed, by how much, and whether it stayed inside the gate."

### Isomorphism proofs

A perf change can be a regression even if every benchmark improves, if it changed observable behavior. Each optimization round therefore produces an `ISOMORPHISM_PROOF_*.md` artifact under `artifacts/optimization/` that argues two things:

1. **Behavior unchanged.** The differential conformance suite still passes against vendored Redis after the change.
2. **The change is the cause.** A before/after `perf record` flamegraph and an `strace` syscall trace show the hotspot moved where the proof says it did.

The lazy `Store::state_digest` + ACL category short-circuit rounds in `artifacts/optimization/throughput-gap/ISOMORPHISM_PROOF_LAZY_DIGEST.md` are a worked example.

---

## Threat model summary

FrankenRedis defends against five concrete attacker postures. The full matrix is in [`docs/planning/SECURITY_COMPATIBILITY_THREAT_MATRIX_V1.md`](docs/planning/SECURITY_COMPATIBILITY_THREAT_MATRIX_V1.md); the abbreviated form:

| Attacker | What they try | What FrankenRedis does |
|---|---|---|
| **Hostile RESP client** | Oversized bulks, deeply nested arrays, recursion bombs, CRLF injection in error bodies, unknown RESP3 type prefixes | Parser enforces `max_bulk_len`/`max_array_len`/`max_recursion_depth` ceilings; error/string bodies are sanitized for CRLF; unknown RESP3 types in strict mode are rejected as `UnsupportedResp3Type` (fail-closed) |
| **Hostile inline command** | Unbalanced quotes, embedded newlines, malformed numeric arguments | Inline parser returns a RESP error for unbalanced quotes; numeric arguments are parsed with strict integer / float parsers that reject whitespace padding and underflow |
| **Persistence tampering** | RDB CRC64 mismatch, AOF tail with mid-record CRLF, LZF payload claiming impossible decompressed size | RDB CRC mismatch fires `PersistenceTampering` → `FailClosed`; AOF tail repair policy is operator-chosen (`Disabled`/`BoundedFinalSegment`/`HardenedNonAllowlisted`); LZF decoder bounds-checks the claimed length before allocating |
| **Replication order attack** | Out-of-order replication offsets from a forged primary; replica that lies about its run-id; backlog payload with a stitched-in command stream | Offset arithmetic is saturating; FSM rejects PSYNC continuations whose `(repl_id, offset)` doesn't match the local backlog window; `min-replicas-to-write` write admission denies writes when fewer than N replicas have ACK'd within `min-replicas-max-lag` |
| **Auth/ACL confusion** | A later category grant can restore a command denied earlier. | Review rule order, run positive and negative `ACL DRYRUN` cases and verify with the actual client. The signed release differs from the local binary. |

Strict mode defaults to `FailClosed` in the policy engine. Hardened mode can allow bounded decisions in selected categories. Check observed behavior per entry point, including whether the ledger writer recorded each event.

### What FrankenRedis does NOT defend against

- **CPU exhaustion via expensive but legal commands.** A determined adversary with `+KEYS` permission can still ask `KEYS '*'` on a giant keyspace; that's a workload problem, not a security problem. Use ACL to scope what each user can do.
- **TLS interception.** Wire-level TLS is delegated to the operational layer (see Limitations); front the server with `stunnel`/`spiped` or terminate at your load balancer. This is a deliberate scope decision — TLS is transport-layer, not Redis protocol parity.
- **Multi-tenant isolation across databases.** `SELECT 0..15` provides Redis-style logical separation but not security separation; an attacker with `+SELECT` can move between databases. Use separate FrankenRedis processes or ACL `~prefix:*` keyspaces for hard isolation.
- **DoS via UDP / ICMP / kernel-level attacks.** That's a network-layer concern; FrankenRedis is a TCP application.

---

## Comparison vs alternatives

| | FrankenRedis | Redis 7.2.4 | KeyDB | Dragonfly | Microsoft Garnet | Valkey |
|---|---|---|---|---|---|---|
| Language | Rust | C | C++ | C++ | C# / .NET | C |
| Memory safety | `#![forbid(unsafe_code)]` in 12/16 crates (73 audited sites) | manual | manual | manual | runtime + GC | manual |
| Drop-in protocol parity goal | Redis 7.2.4 byte-exact | (oracle) | Redis fork | RESP-compatible subset | RESP-compatible subset | Redis fork |
| Threading model | single-threaded mio loop (plus experimental sharded reactor mode) | single-threaded | multi-threaded | multi-threaded shared-nothing | multi-threaded | single-threaded |
| Differential test against canonical Redis | **yes (live diff via `/dsr` + upstream Tcl)** | n/a | no | no | no | implicit |
| First-class strict/hardened mode split | **yes** | no | no | no | no | no |
| Built-in Sentinel | **yes (`fr-sentinel`)** | yes (external binary) | yes | no (Raft built-in) | no | yes |
| Cluster sharding | **yes** (live binary cluster bus, gossip, quorum failover, `MOVED`/`ASK`, live migration) | yes | yes | yes | partial | yes |
| RaptorQ durability sidecar | **yes** (dual-codec `2.x`/`1.8.1`, authenticated generation-bound RDB + segmented AOF preflight repair) | no | no | no | no | no |
| License | MIT | BSD-3 (≤7.2), then dual SSPLv1 / RSALv2 (7.4+) | BSD-3 | BSL 1.1 | MIT | BSD-3 (Linux Foundation Redis 7.2.4 fork) |

**Position.** FrankenRedis prioritizes Redis 7.2.4 byte-exact compatibility, fenced memory safety (12/16 crates `#![forbid(unsafe_code)]`), a real strict/hardened policy split, and an explicit threat-event ledger — while aggressively pursuing performance leadership on the single-threaded path (and exploring an opt-in experimental per-core reactor mode) backed by profile-and-proof discipline and isomorphism proofs. Its internal crates (data engine, RDB codec, replication FSM, Sentinel, Lua evaluator) remain cleanly embeddable into other Rust projects.

---

## Limitations

Honest list of what FrankenRedis does *not* do today. The roadmap below tracks closure.

- **Cluster.** Live bus gossip and quorum elections are implemented. Automatic replica migration still requires operator intervention. Use `CLUSTER REPLICATE` and check every peer.
- **TLS.** The server accepts plaintext. Bind to loopback or a private backend and terminate TLS in a proxy. Restrict backend access to the proxy, validate the certificate and hostname from the client, and verify that clients cannot reach the cleartext port directly. Local binary `77178c6c` rejected a nonzero `tls-port` on startup and at runtime. CLI `--tls-port 0` overrode the file setting. Signed v0.3.0 accepted nonzero settings while continuing to serve plaintext. Never infer encryption from a successful configuration command.
- **Hash-field expiry.** Keep `--enable-hash-field-ttl yes` consistent across restarts and peers using the extension. The local and signed builds kept the deadline across SAVE and reload. With the flag off, HGET still read the value and HTTL returned an unknown-command error. In both builds a DUMP/RESTORE copy changed a 3,600-second TTL to permanent. Avoid object transfers of these hashes, including migration, until the target passes a deadline check. Keep an untouched backup with the original build and flags. Redis 7.4 file interchange is unverified.
- **Maxmemory and tracking.** The [eviction gate](scripts/README.md) found missed evictions after sparse writes and a late invalidation on the local binary. Test headroom, OOM replies and push order before relying on client-side caches.
- **Native modules.** The Redis C module ABI and interactive Lua debugger are unsupported. Inventory module-owned data before migration.
- **RaptorQ persistence sidecars are opt-in (`rdb-fec yes`; default `no`) and protect committed snapshots + sealed incremental AOF checkpoints.** `fr-fec` ships dual-codec RFC 6330 `raptorq-2.x-rfc6330` encoding with legacy `raptorq-1.8.1` read compatibility, HMAC-authenticated `.generation.json` binding, startup preflight repair with forensic `.corrupt.*` backups and Committed v2 receipts, and rolling sealed incremental AOF protection (`aof-fec-segment-bytes`). Unsealed active incremental AOF tails fail closed on crash corruption rather than silently rolling back live appends.
- **The complete upstream Redis Tcl lane is evidence, not a blanket claim that every Redis test category is green.** The full external-mode workflow publishes its actual pass/skip/ignore/error counts. Separate upstream cluster, Sentinel, and module-API runners require topology/ABI-specific treatment and are not folded into the external-server count.
- **Pre-1.0 release status.** Workspace version is `0.3.0`; tagged releases are published on GitHub, and `main` remains pre-1.0.

---

## Roadmap

1. **Cluster.** Verify final-slot moves, replica migration and cold restarts under partitions.
2. **Benchmark saturation.** `fr-bench` already supports concurrent clients. Demonstrate spare client capacity at pipeline depth 1 with a live Redis control before drawing a server throughput conclusion.
3. **Sentinel.** Repeat quorum elections with split votes and recover peer state from fresh processes.
4. **Recovery.** Verify legacy and current sidecars across interrupted writes, repair, active-tail replay and a second restart.
5. **Operator dashboard adapter** for the deployment story. (An Asupersync runtime adapter was evaluated and rejected in `docs/planning/UPGRADE_LOG.md`, and the dead `fr-runtime::ecosystem` stub traits were removed.)

Wire-level TLS is not on this list on purpose: it was decided as a scope exclusion (bead `xzdbc`, closed WONTFIX on 2026-05-25) and stays delegated to the operational layer, as the Limitations section says.

---

## Developer workflow

Patterns we've found work for extending FrankenRedis without breaking parity.

### Adding a new command

1. **Find the upstream behavior first.** Read the relevant block in `legacy_redis_code/redis/src/<family>.c` and any matching `tests/unit/type/<family>.tcl`. The conformance contract is "do whatever vendored does on the same inputs, byte for byte."
2. **Add a match arm in `crates/fr-command/src/lib.rs::dispatch_argv`.** Use `eq_ascii_command(cmd, b"NEWCMD")` and parse the argv tail with the existing option-parser helpers (`parse_signed_int_arg`, `parse_f64_arg`, `parse_key_arg`, and so on).
3. **Add the corresponding `Store` method in `crates/fr-store/src/lib.rs`.** Mutators must take `now_ms: u64`, bump `modification_count`, increment the dirty counter, and trigger `capture_aof_record` from the runtime side. Read-only methods follow the `&self`-or-`&mut self`-with-`record_keyspace_lookup` pattern.
4. **Wire the AOF capture in `fr-runtime`.** If the command mutates state, add the argv to the AOF-records list before returning. If it's read-only, don't.
5. **Add fixtures in `crates/fr-conformance/fixtures/core_<family>.json`.** Each case has an `argv`, a `now_ms`, and an `ExpectedFrame`. Run the case against vendored Redis to capture the expected reply; never hand-write expectations.
6. **Add a fuzz target** if the new command has a non-trivial parser surface (`fuzz/fuzz_targets/fuzz_<family>.rs`).
7. **Run the [validation commands](#validation-commands)** and the live gate for the affected behavior.

### Adding a conformance fixture from observed vendored replies

The discipline for new fixtures is "never invent expectations, observe them." The canonical workflow:

1. Start vendored Redis 7.2.4 on a known port:
   ```bash
   legacy_redis_code/redis/src/redis-server --port 6390 --save "" --appendonly no
   ```
2. Run the case through `redis-cli` (or a small Rust harness) against that
   port and capture the wire reply byte-for-byte.
3. Translate the observed reply into the JSON fixture's `ExpectedFrame`
   shape (`Simple`/`Error`/`Integer`/`Bulk`/`Array`, or `SimplePattern`
   with `{hex40}` / `{int}` placeholders when the reply contains
   run-id-ish substrings).
4. Add the case to the appropriate `core_<family>.json` and re-run
   the remote conformance tests plus a local `live_oracle_diff` against the
   same fixture to confirm the new case passes on both runtimes.

The repeating "probe sweep" workflow (described below) is the automated
form of the same loop.

### Running a probe sweep

A "probe sweep" is the workflow that drove most of Phase 11. The shape:

1. **Generate adversarial command sequences.** Empty argv, wrong arity, mid-multi nested EVAL, oversized bulks, weird option ordering, deprecated synonyms.
2. **Run each sequence against both servers** via `live_oracle_diff`.
3. **For every divergence,** open a beads issue with the argv, both replies, and the suspected root cause:

```bash
br create --type bug --priority 4 --title \
    "BLMPOP returns WRONGTYPE on non-list key (frankenredis-oks10)"
br dep add frankenredis-oks10 frankenredis-probe-sweep-N
```

4. **Close the issue with the fix.** Every commit that closes a parity bead lands with `(frankenredis-<slug>)` in the subject so `git log` traces back to the original divergence.
5. **Document the sweep** with a final `chore(beads): file follow-ups from probe sweep #N` commit listing whatever follow-ups got created from the run.

The CHANGELOG's Phase 11 section is largely the output of this workflow. The methodology is repeatable: every new sweep finds a smaller batch of remaining gaps.

### Debugging cheat-sheet

| Goal | Tool |
|---|---|
| What encoding does this key use? | `OBJECT ENCODING <key>` |
| How idle is this key? | `OBJECT IDLETIME <key>` |
| How often is this key accessed (LFU)? | `OBJECT FREQ <key>` |
| What is in this key (raw value)? | `DEBUG OBJECT <key>` (requires `enable-debug-command yes`) |
| Trace every command flowing through the server | `MONITOR` |
| What was the slowest recent command? | `SLOWLOG GET 10` |
| Where is latency budget spent? | `LATENCY HISTORY <event>` + `LATENCY DOCTOR` |
| What's the actual replication state? | `INFO replication` |
| What's the actual memory pressure? | `INFO memory` and `MEMORY STATS` |
| Force a synchronous save? | `SAVE` (blocks the loop) or `BGSAVE` (forks a child) |
| Reload the AOF without restarting? | `DEBUG LOADAOF` (requires `enable-debug-command yes`) |
| Run a single fixture case against both runtimes | `./target/release/live_oracle_diff --case <case_name> command <fixture.json> 127.0.0.1 6390` |
| Recheck a probe | `./target/release/adversarial_triage --manifest <path>` (see `--help`) |

### Verification & Release Qualification (`/dsr` + fail-closed `rch`)

FrankenRedis does **not** use GitHub Actions for CI or releases (GitHub Actions is intentionally disabled). All compilation, verification, quality checks, cross-platform builds, signing, and releases run via fail-closed `rch` (`RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo ...`) and **`/dsr`** (`dsr quality`, `dsr build`, `dsr release`, `dsr fallback`):

- **Fast checks** include the [remote workspace tests](#validation-commands), `python3 scripts/doc_truth_gate.py`, the live-oracle parity matrix and `scripts/upstream_redis_tcl_fidelity.py`. The latter runs 72 selected assertions.
- **Complete upstream Tcl qualification (`scripts/upstream_redis_tcl_full.py`):** verifies the exact Redis 7.2.4 source (commit SHA or non-git content-tree SHA-256), builds Redis's test-support binaries, builds FrankenRedis, and runs every default unit from Redis's own `runtest --list-tests` against FrankenRedis in external-server mode. **Release candidates must run this complete lane via `/dsr` and commit `artifacts/upstream_redis_tcl_full/report.json` and `runtest.log` in-tree; see `AGENTS.md`.**

The bespoke differential corpus and the upstream Tcl lane answer different questions and neither number should be inflated into the other: the bespoke differential corpus measures FrankenRedis's explicit parity model, while the upstream Tcl lane asks Redis's own tests directly.

---

## Operating practices

A few patterns we've found useful for running FrankenRedis in real scenarios.

### Migrating from vendored Redis

Rehearse on a copy of a Redis 7.2.4 snapshot. Wait for a **new successful** background save on the source. Check the completion timestamp, `rdb_last_bgsave_status` and `rdb_bgsave_in_progress`. Copy the snapshot to a fresh directory, verify its digest and keep the original untouched. Writes after that snapshot are outside this migration.

```bash
# Terminal A, on an isolated host with the copy in ./staging
./target/release/frankenredis --bind 127.0.0.1 --port 6391 --rdb ./staging/dump.rdb

# Terminal B
redis-cli -p 6391 INFO persistence
redis-cli -p 6391 INFO keyspace
redis-cli -p 6391 DBSIZE
```

Omit `--aof` for the first load. An empty AOF can take precedence over the snapshot. Both tested binaries loaded a version-11 Redis snapshot with strings, a hash, databases 0 and 2, and an absolute key deadline. A second boot retained the values and exact deadline. Shutdown can rewrite the working copy. Compare all databases, deadlines, stream groups and functions in your own data before enabling writes. If you enable append-only persistence, verify that a base and manifest exist and survive another restart.

For replication cutover, keep the old primary authoritative while the replica syncs. Fence writes, compare replication offsets and verify application state before promotion. A healthy link alone cannot show that the last write arrived. If verification fails before opening writes, route back to the original primary. Once the new primary accepts writes, reconcile divergence before rolling back.

### Running alongside vendored Redis for differential validation

The conformance harness is the supported way to run differential checks locally:

```bash
# In one terminal: start vendored Redis on a non-standard port
legacy_redis_code/redis/src/redis-server --port 6390 --save "" --appendonly no

# Then in another: run a single fixture against both runtimes and diff replies.
# Arguments are <mode> <fixture> [host] [port].
./target/release/live_oracle_diff \
    command crates/fr-conformance/fixtures/core_strings.json 127.0.0.1 6390
```

The harness reports any wire-byte differences with the case index, the argv, and the two replies side by side, which is exactly what `(frankenredis-<slug>)` commits typically reference.

### Backup and disaster recovery

The combination of AOF (`appendfsync everysec`) and periodic RDB (`save 3600 1`) gives you a 1-second loss bound on the AOF and an hour-bounded full-snapshot for fast cold restore. For DR specifically:

- The RDB CRC64 footer guarantees that a corrupted file fails to load instead of loading partially.
- The AOF manifest tracks base + history + incremental files so an interrupted `BGREWRITEAOF` doesn't lose the live AOF stream.
- Hash field TTLs round-trip through RDB, so per-field expirations survive snapshots.

### Capacity and tuning notes

- **`hz`** (default 10) controls how often the active-expire cycle runs per second. Raise it if you have many short-TTL keys; lower it on memory-constrained hosts that don't care about prompt expiry. The upstream `active-defrag-*` keys are accepted by `CONFIG SET` for parity but FrankenRedis does not yet run an active defragmentation cycle, so they have no observable effect today.
- **`repl-backlog-size`** should be at least `(peak write throughput bytes/sec × tolerable disconnect seconds)`. The default `1mb` is too small for most production workloads.
- **`client-output-buffer-limit`** for replicas should be generous; if a slow replica is killed for OBL overflow you'll see a FULLRESYNC storm next time it reconnects.
- **`maxmemory-samples`** of 5 is sufficient for `allkeys-lru`/`volatile-lru`; raise to 10 for `allkeys-lfu`/`volatile-lfu` where counter accuracy matters more.

### Choosing strict vs hardened

| You're running… | Use |
|---|---|
| Comparing existing client traffic with Redis 7.2.4 | `--mode strict` plus a live control |
| Private service behind an authenticated gateway | Evaluate `--mode hardened` and verify the ledger path |
| Testing a migration | Rehearse with the intended production mode and the exact binary |

---

## FAQ

### Is FrankenRedis production-ready?

No. The project is pre-1.0. The complete external Tcl run is still blocked. Cluster has live gossip and quorum failover, while replica migration requires an explicit command. Sentinel, Cluster and native module tests each have separate requirements. See [which build was tested](#which-build-was-tested).

### Does it speak the regular Redis protocol?

Start with RESP2 or negotiate RESP3 with `HELLO 3`. Verify reply types, pipelining, client tracking, redirects and reconnects with the specific client and version you use.

### Will my Lua script work?

Test your scripts with representative inputs. The following outer coroutine yielded 7 then returned 9 on Redis 7.2.4 and both tested FrankenRedis binaries.

```bash
redis-cli EVAL 'local f = coroutine.wrap(function() coroutine.yield(7) return 9 end); return {f(), f()}' 0
```

Nested yields, callbacks and some metamethods have limits. `SCRIPT DEBUG` can acknowledge a request without opening an interactive debugger.

### Can I replicate from / to vendored Redis?

Integration tests cover Redis as primary with a FrankenRedis replica and FrankenRedis replica chaining. Test the exact direction, credentials, backlog rollover and snapshot format before changing roles.

### How does the strict/hardened mode actually differ?

Strict mode aims to match Redis 7.2.4. Hardened mode adds checks on selected paths. Both modes need transport isolation. Verify rejection and logging independently for each input you care about.

### Why is the binary called `frankenredis` and not `frankenredis-server`?

A workspace decision in `crates/fr-server/Cargo.toml`: the crate is `fr-server`, the binary is `frankenredis`. Saves typing and reads naturally next to `redis-cli`.

### Where do the names come from?

`frankenlibc` and `frankenfs` are sister projects that share the strict-vs-hardened doctrine. The "Franken-" prefix flags clean-room reimplementations whose first virtue is parity rather than novelty.

### Is there a Sentinel binary?

Use `frankenredis --sentinel --port 26379 --config sentinel.conf`. Provide a monitor directive or add one with `SENTINEL MONITOR`. See [Sentinel](#sentinel) for quorum and restart checks.

### How is performance trending?

See the [historical comparisons](#performance). A pipeline-depth-16 result does not predict unpipelined performance. Confirm client headroom, latency distributions and the exact builds before extrapolating.

### Where does the parity bar come from?

Redis 7.2.4 itself. The pinned source tree is used in two complementary ways: as a live behavioral oracle for FrankenRedis's bespoke differential suites, and as the source of the unmodified upstream Tcl tests run directly against FrankenRedis through Redis's external-server harness. The complete upstream workflow verifies the exact 7.2.4 release SHA before running. When you see `(frankenredis-<slug>)` in a commit message, that's a beads issue ID, usually filed by a differential probe sweep that found a divergence against this oracle.

### What does the `CHANGELOG.md` look like?

Organized by date-bounded development phases (Phase 1–15 plus the 2026-08-18/19 repo-janitor docs reorganization) from foundation through current state, with thematic capability sections, live-linked representative commits, and a version timeline table (pre-1.0, currently at `v0.3.0`).

---

## Repository layout

```
frankenredis/
├── AGENTS.md                                    # multi-agent + release-fidelity doctrine
├── CHANGELOG.md                                 # v0.1.0–v0.3.0 releases + Phases 1–15 history
├── README.md                                    # (this file)
├── docs/planning/                               # design spec, porting plan, parity + threat matrices
│
├── Cargo.toml                                   # workspace root
├── rust-toolchain.toml                          # nightly pin
│
├── crates/
│   ├── fr-protocol/                             # RESP2/3 parser + encoder + cluster-bus wire codec
│   ├── fr-command/                              # dispatch + Lua 5.1 evaluator
│   ├── fr-store/                                # data engine
│   ├── fr-expire/                               # TTL evaluation
│   ├── fr-persist/                              # AOF + RDB + listpack + sidecar recovery
│   ├── fr-fec/                                  # RaptorQ (RFC 6330) durability sidecars
│   ├── fr-repl/                                 # replication FSM
│   ├── fr-config/                               # strict/hardened policy, TLS, encoding
│   ├── fr-runtime/                              # Runtime orchestrator
│   ├── fr-eventloop/                            # deterministic event-loop planning
│   ├── fr-server/                               # `frankenredis` binary
│   ├── fr-bench/                                # TCP benchmark harness
│   ├── fr-conformance/                          # differential conformance + orchestrators
│   ├── fr-sentinel/                             # Sentinel reimplementation
│   ├── fr-simd/                                 # runtime-dispatched SIMD kernels (audited unsafe)
│   └── fr-uring/                                # optional io_uring write path (`io-uring-writes` feature)
│
├── legacy_redis_code/redis/                     # local/pinned Redis 7.2.4 oracle checkout
├── baselines/                                   # checked-in baseline JSON
├── artifacts/                                   # optimization proofs, schema gates, durability notes
├── fuzz/                                        # 33 cargo-fuzz targets
├── scripts/                                     # differential + upstream-Tcl + doc-truth runners
└── docs/                                        # THREAT_MODEL.md, BENCH_METHODOLOGY.md, scorecards
```

---

## Validation commands

The set of commands a contributor runs before sending a PR. All Cargo invocations MUST use fail-closed `rch` with `CARGO_TARGET_DIR` unset (`-j 2` on `cargo`), and releases/CI run strictly through **`/dsr`** (never GitHub Actions — see `AGENTS.md`).

```bash
sbh check --need 20G || exit 1
# Formatting, lints and workspace check
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo fmt --check
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo check -j 2 --workspace --all-targets
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo clippy -j 2 --workspace --all-targets -- -D warnings

# Unit + conformance tests
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 --workspace
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 -p fr-conformance -- --nocapture

# Phase 2c schema readiness gate (extraction packets)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo run -j 2 -p fr-conformance --bin phase2c_schema_gate -- --optimization-gate

# Benchmarks
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo bench -j 2
./scripts/record_baselines.sh                    # writes baselines/
./scripts/benchmark_gate.sh                      # gates a candidate run
```

For release candidates, run the complete upstream Redis 7.2.4 external-mode Tcl suite (`scripts/upstream_redis_tcl_full.py`) directly on a Tcl-equipped build host as part of the **`/dsr`** qualification pipeline (never GitHub Actions), inspect `artifacts/upstream_redis_tcl_full/report.json` and the raw Tcl log, and commit both in-tree; exact release requirements are documented in `AGENTS.md`.

---

## Key documents

- [`AGENTS.md`](AGENTS.md) — multi-agent build/coordination conventions and mandatory release-fidelity procedure
- [`scripts/README.md`](scripts/README.md) — fidelity layers, upstream Tcl runners, and differential gate taxonomy
- [`CHANGELOG.md`](CHANGELOG.md) — release notes and date-bounded phase history
- [`docs/planning/FEATURE_PARITY.md`](docs/planning/FEATURE_PARITY.md) — historical V1 per-feature parity matrix
- [`docs/planning/COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md`](docs/planning/COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md) — design spec
- [`docs/planning/SECURITY_COMPATIBILITY_THREAT_MATRIX_V1.md`](docs/planning/SECURITY_COMPATIBILITY_THREAT_MATRIX_V1.md) — threat-class matrix
- [`docs/planning/TEST_LOG_SCHEMA_V1.md`](docs/planning/TEST_LOG_SCHEMA_V1.md) — structured test log contract
- [`docs/THREAT_MODEL.md`](docs/THREAT_MODEL.md) — threat model
- [`artifacts/optimization/phase2-final/DELTA_REPORT.md`](artifacts/optimization/phase2-final/DELTA_REPORT.md) — historical (2026-04-13) Phase 2 performance delta
- [`artifacts/optimization/throughput-gap/ISOMORPHISM_PROOF_LAZY_DIGEST.md`](artifacts/optimization/throughput-gap/ISOMORPHISM_PROOF_LAZY_DIGEST.md) — throughput-recovery proof

---

## References and prior art

Pointers to the literature and to related projects whose decisions FrankenRedis either inherits, contrasts with, or learned from.

### Redis itself

- **Redis source tree.** [`redis/redis`](https://github.com/redis/redis). Redis 7.2.4 is the pinned compatibility target and behavioral oracle. Its own Tcl tests are also executed directly against FrankenRedis through upstream's external-server harness.
- **Redis Streams design note.** Antirez (Salvatore Sanfilippo), *"Streams: A new general purpose data structure in Redis"* (2017). The radix-tree-of-listpacks layout and the consumer-group model originated here.
- **Salvatore Sanfilippo, *"Redis Latency Diagnosis"*.** The documented methodology that informs the `LATENCY` / `SLOWLOG` surface and the latency-monitor budget.

### Algorithms

- **Ordered sorted-set rank index (`ZRankTreap`).** William Pugh, *"Skip Lists: A Probabilistic Alternative to Balanced Trees"* (CACM 1990) inspired Redis's sorted-set layout; FrankenRedis implements an order-statistic treap (`ZRankTreap` in `crates/fr-store/src/lib.rs`) alongside a compact listpack for sorted sets, matching upstream's `O(log n)` ordered access, by-rank lookup, and by-range scan.
- **HyperLogLog.** Flajolet, Fusy, Gandouet, Meunier, *"HyperLogLog: the analysis of a near-optimal cardinality estimation algorithm"* (2007); plus Heule, Nunkesser, Hall, *"HyperLogLog in Practice"* (2013) for the small-cardinality bias correction and the sparse representation.
- **Geohash.** G. M. Morton, *"A computer-oriented geodetic data base and a new technique in file sequencing"* (IBM 1966); the Z-order curve / bit-interleaving idea Redis applies to spatial indexing.
- **CRC64.** Jones polynomial as adapted in `redis/src/crc64.c`; the Reed-Solomon-style polynomial-arithmetic background is covered in Koopman & Chakravarty, *"32-Bit Cyclic Redundancy Codes for Internet Applications"* (DSN 2002).
- **LZF compression.** Marc Lehmann's pure-stream variant (LibLZF). The format predates LZ4 and is what RDB uses on disk.
- **RaptorQ.** RFC 6330, *"RaptorQ Forward Error Correction Scheme for Object Delivery"* (Luby et al., 2011). Used in `crates/fr-fec` for `.raptorq.json` durability sidecars.

### Comparable clean-room reimplementations

- **KeyDB.** Multithreaded Redis fork in C++. Solved scale-up via per-shard threads; FrankenRedis keeps the single-threaded model and goes after memory safety + parity instead.
- **Dragonfly.** C++ shared-nothing multi-threaded Redis-compatible. Re-architected the data layer for multi-core throughput; not a parity project.
- **Microsoft Garnet.** .NET RESP-compatible server with very high throughput. Different language / runtime trade-offs.
- **Valkey.** Linux Foundation Redis fork. Closest to upstream by lineage; FrankenRedis differs by being a clean-room rewrite in Rust.
- **TiKV / FoundationDB.** Distributed KV stores, *not* Redis-compatible. Cited here because they are the canonical examples of "Rust / C++ memory-safe rewrites of a database protocol" and inform some of the testing-discipline choices (differential testing, deterministic simulation, lineage marker artifacts).

### Doctrine

- **`frankenlibc` / `frankenfs`.** Sibling projects in this author's portfolio that share the strict/hardened mode split and the threat-event ledger pattern.
- **`beads_rust` (`br`).** Local-first issue tracker used for parity bookkeeping. Every `(frankenredis-<slug>)` commit tag references a tracked beads issue.
- **Differential testing.** Yang et al., *"Finding and Understanding Bugs in C Compilers"* (PLDI 2011, *Csmith*), the canonical reference for differential testing as a methodology. The FrankenRedis probe-sweep workflow is the same idea applied to a stateful protocol server.

---

## Repository statistics

Source counts below use tracked files at `36e0f4607`. They include inline tests and exclude separate integration tests, examples, benches, generated build outputs and vendored Redis.

| What | Count |
|---|---|
| Crates in the workspace | 16 |
| Rust files under `crates/*/src` including subdirectories | 51 |
| Lines in those tracked Rust files | 538,850 |
| Conformance fixture cases | 5,076 |
| Conformance fixture suite files | 44 |
| Upstream Redis Tcl fast hard gate | 72 selected assertions |
| Complete upstream Redis Tcl lane | 89 expected units, incomplete in the committed report |
| `cargo-fuzz` targets | 33 |
| Default server `COMMAND COUNT` in the three tested binaries | 241 |
| RDB version emitted | 11 |
| `unsafe` sites across all 16 crates | 73: `fr-simd` 46 (SIMD kernels), `fr-command` 11 (libc locale for `SORT ALPHA` + Lua collation), `fr-uring` 5 (io_uring, feature-gated), `fr-runtime` 11 (Unix signals, guarded `fork`, `kill`, `waitpid`, `_exit`) |

The scanner counts matching lines under `src`, including inline tests. The counts measure source occurrences only.
| Tagged releases | Pre-1.0 (`v0.3.0` tagged on GitHub) |

---

## Glossary

| Term | Meaning |
|---|---|
| **AOF** | Append-Only File. A RESP-encoded log of every write command, replayed on startup to reconstruct the in-memory store. |
| **beads** | Local-first issue tracker (the `br` CLI from [`beads_rust`](https://github.com/Dicklesworthstone/beads_rust)) used to file and track parity gaps. Tags like `(frankenredis-xyz)` in commits reference beads issue IDs. |
| **BGSAVE / BGREWRITEAOF** | Background snapshot / AOF rewrite, executed in a forked child process so the live server keeps serving traffic during the rewrite. |
| **CRC64** | The 64-bit cyclic-redundancy-check polynomial Redis uses to fingerprint RDB files and `DUMP`/`RESTORE` payloads. Uses the Redis-specific polynomial. |
| **DLRC** | Deterministic Latency Replication Core. The project's tagline for "strict command semantics + tail-aware scheduling + recoverable persistence." |
| **DUMP / RESTORE** | Single-key serialization commands. `DUMP` returns the RDB-encoded value + CRC64; `RESTORE` injects it into another instance. The on-wire format is byte-compatible with vendored Redis 7.2.4. |
| **embstr** | "Embedded string": a Redis encoding for strings ≤44 bytes where the SDS header lives in the same allocation as the object header. FrankenRedis reports this via `OBJECT ENCODING`. |
| **FCALL / FCALL_RO** | Function call. Invokes a function loaded by `FUNCTION LOAD`. The read-only variant rejects writes. |
| **FrankenRedis modes** | `--mode strict` targets upstream behavior. `--mode hardened` adds policy checks on selected paths. |
| **FULLRESYNC** | The PSYNC response that triggers a full snapshot stream from primary to replica when partial resync isn't possible. |
| **HdrHistogram** | "High dynamic range histogram": a fixed-memory data structure with bounded relative precision used to record latency distributions. |
| **intset** | Redis encoding for sets containing only integers. Stored as a sorted array of fixed-width integers. |
| **listpack** | Redis 7.x replacement for ziplist. A compact, immutable-on-mutation sequential layout used for small hashes, sets, sorted sets, and stream entries. |
| **LZF** | Marc Lehmann's lightweight compression algorithm; used by Redis (and FrankenRedis) for RDB string compression. |
| **mio** | `mio` is the Rust non-blocking I/O abstraction over `epoll`/`kqueue`. fr-server's event loop is built on it. |
| **PSYNC** | Replication handshake command that asks for partial sync if `(repl_id, offset)` is in the primary's backlog window, falling back to FULLRESYNC otherwise. |
| **quicklist** | Redis list encoding: a doubly-linked list of listpack nodes. The compromise between linked-list flexibility and contiguous-memory cache friendliness. |
| **RaptorQ** | A systematic fountain code (RFC 6330) for forward error correction; implemented in `crates/fr-fec` (`raptorq-2.x-rfc6330` with legacy `1.8.1` read support) for RDB, manifest, and segmented incremental AOF durability sidecars, scrub reports, and Committed v2 recovery proofs. |
| **RDB** | Redis Database. A binary point-in-time snapshot of the keyspace. FrankenRedis emits RDB version 11. |
| **RESP / RESP2 / RESP3** | REdis Serialization Protocol. RESP2 is the legacy line/bulk/array/integer/error protocol; RESP3 adds map/set/double/bool/null/big-number types. Negotiated via `HELLO`. |
| **S_DOWN / O_DOWN** | Sentinel subjective-down / objective-down. Subjective = "this Sentinel hasn't heard from the instance in `down-after-milliseconds`"; objective = "at least `quorum` Sentinels agree." |
| **SDS** | Simple Dynamic String. Redis's string type. FrankenRedis stores strings as `SmallStr` (inline ≤15 B or heap `Vec<u8>`) or `Value::Integer(i64)` inside a 40-byte `Entry` / 24-byte `Value`. |
| **skiplist** | Probabilistic ordered data structure Redis uses for the ordered side of large sorted sets. FrankenRedis implements an order-statistic treap (`ZRankTreap` in `crates/fr-store/src/lib.rs`) paired with a compact listpack for small sorted sets. |
| **threat class** | One of eight categories in `fr-config::ThreatClass` describing what kind of misbehavior a request represents. Drives the policy decision in hardened mode. |
| **upstream Tcl lane** | Redis 7.2.4's own unmodified default `runtest` suite executed against FrankenRedis through upstream's external-server mode. |
| **vendored Redis** | The pinned Redis 7.2.4 source/binary used as the canonical live behavioral oracle by the conformance harness. |
| **ziplist** | Legacy Redis compact encoding for small collections. Replaced by listpack in Redis 7.x and not emitted by FrankenRedis. |

---

## About Contributions

Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---

## License

MIT License (with OpenAI/Anthropic Rider). See [`LICENSE`](LICENSE).
