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

**Start here** · [Build from source](#from-source) · [Run a server](#quick-start) · [Check compatibility](#which-build-was-tested) · [Plan a migration](#migrating-from-vendored-redis) · [Embed the crates](#parse-and-emit-resp-without-running-a-server)

### Follow a request through the server

| If you're trying to understand… | Start with this example |
|---|---|
| How a client and server stay in sync on a busy socket | [Two commands split across reads](#two-commands-split-across-reads) and [errors inside a transaction](#when-a-transaction-can-fail) |
| How to enumerate keys while the table grows | [A four-bucket SCAN](#a-four-bucket-scan) |
| Why a replica requests the next byte and which write a client waits for | [PSYNC arithmetic](#psync-continuation-a-worked-numeric-example) and [two writers sharing a primary](#two-writers-sharing-a-primary) |
| Why a nearby place can disappear from a sorted result | [Choosing the nearest three locations](#choosing-the-nearest-three-locations) |
| When a cached value becomes stale | [A deadline at the millisecond boundary](#the-last-millisecond-of-a-key) and [an eviction during a read](#when-an-eviction-reaches-the-client) |
| What survives a transfer or restart | [The bytes in DUMP](#the-bytes-in-dump), [field deadlines](#moving-a-hash-with-field-deadlines) and [recovery with sidecars](#recovery-with-sidecars) |
| How to interpret a throughput or tail-latency result | [What a pipeline sample includes](#pipelining) and [what the regression gate compares](#the-regression-gate) |
| Where to look when a server starts but behaves unexpectedly | [Effective configuration](#reading-the-effective-configuration) and [troubleshooting](#troubleshooting) |

### Which build was tested?

The [December 12 comparison](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md) records the inputs and results. The source on `main`, the tag and the two executables below have different evidence. Use `sha256sum` to identify a binary. The version string alone cannot distinguish the two 0.3.0 builds.

| Target | Observed behavior or evidence |
|---|---|
| Redis 7.2.4, commit `d2c8a4b9`, executable `e837dbb2` | Reference for commands and files. The external set test also stops here because its Tcl server dictionary lacks a PID. |
| Tagged source `v0.3.0` at `9ab8fc6c7` | Source snapshot. Rebuilding the tag produces a separate test candidate. |
| Signed Linux x86-64 v0.3.0 download, executable `f6082e1a` | Accepted a nonzero TLS setting while still serving plaintext. Its ACL ordering and broken tracking redirects differ from Redis. A Sentinel monitor in a startup file was absent after boot. |
| Previously built local server `77178c6c` | Passed 72 selected Tcl assertions. The default sequence stopped at 13 of 89 units. Separate tests found errors in tracked eviction, GEO ordering and quoted function imports. |
| Release build `0888822f` (from this revision, vs Redis 7.2.4 `d4c86cf3`) | Passed all 9 live differential gates: GEO `899/899` (`0` `pb7zp` differences), ACL `33/33`, Lua debugger `24/24`, dump/restore `--field-ttl` (`14` keys both ways + private field TTLs), tracking lifecycle + `34` eviction pressure runs + `20/20` probe, `FUNCTION LOAD` (`15` behavioral + `5` round-trip, incl. quoted metadata across RDB/AOF restarts), cluster replica migration `8/8`, and `72/72` selected Tcl assertions. Default upstream Tcl lane stopped at `13/89` units (`623` passed, `0` skipped, `24` ignored, `0` failed, `75` unstarted) on the intentional fail-closed `DEBUG HTSTATS-KEY` error in `unit/type/set`; isolated `89`-unit sweep completed `85/89` units (`2,127` passed, `0` skipped, `177` ignored, `4` failed in `unit/latency-monitor` and `unit/querybuf`; `4` incomplete: `unit/type/set`, `unit/replybufsize`, `unit/introspection`, and `integration/redis-cli`). |
| [Committed full report](artifacts/upstream_redis_tcl_full/report.json) and [raw log](artifacts/upstream_redis_tcl_full/runtest.log) | A different run completed 10 of 89 units with two errors. **Release qualification is still open.** |

The [live gates](scripts/README.md) require executable files and a pinned Redis tree. The local binaries and `legacy_redis_code/redis` used for these observations are outside the tracked sources. A fresh clone alone cannot reproduce those runs.

The [release comparison](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md#which-differences-affect-a-user-of-the-release) also found differences between the two executable hashes.

| Probe | Signed `f6082e1a` | Local `77178c6c` |
|---|---|---|
| Four focused scripting assertions | Passed one, with failures in SORT, random numbers and EVAL errors | Passed all four |
| Tracking | Failed a broken redirect | Reached eviction, then failed pressure and reply ordering cases |
| Deferred free | Failed FLUSHDB ASYNC as well as other cases | Failed set memory and stream counter checks |
| Extra wildcard CONFIG names over Redis | `rdb-fec` | `rdb-fec` and `aof-fec-segment-bytes` |

### Reading the implementation alongside a running build

The source paths below describe the design at `87836fac0`. The two executable hashes above predate that revision. The source and its regression tests explain what to check on a build of that revision. Neither executable verifies it.

| Observable behavior | Where the decision happens | What to check on a server |
|---|---|---|
| A location query stops early | [fr-command](crates/fr-command/src/lib.rs) chooses cells. [fr-store](crates/fr-store/src/lib.rs) walks their sorted-set score ranges. | Compare the members of both the reply and the stored result in [the four-point example](#choosing-the-nearest-three-locations). |
| A small request allocates a large string | The store records allocation growth. [fr-runtime](crates/fr-runtime/src/lib.rs) checks memory pressure and [fr-server](crates/fr-server/src/main.rs) serializes pending pushes. | Run [the tracked eviction case](#when-an-eviction-reaches-the-client) without adding a diagnostic read between the commands. |
| A hash field expires independently of its key | [fr-persist](crates/fr-persist/src/lib.rs) owns the object body. The store adds the DUMP envelope and restores field metadata. | Compare [field deadlines](#moving-a-hash-with-field-deadlines) after a transfer and a restart. |
| A library name contains quotes | [fr-config](crates/fr-config/src/lib.rs) tokenizes the header. The store validates the decoded name. | Try the [quoted library](#a-library-that-tests-more-than-the-checksum) from source and again after restoring a file. |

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
| **Commands** | 242 top-level names including Sentinel, 150 subcommands. | Verify `SCRIPT DEBUG` by reading the [first stop and final reply](#reading-a-lua-debugger-session-on-the-wire). Unavailable internal `DEBUG` diagnostics (`HTSTATS-KEY`, `HTSTATS`, `LEAK`, `AOF-FLUSH-SLEEP`, `SET-SKIP-CHECKSUM-VALIDATION`, `LISTPACK`, `QUICKLIST`, `DROP-CLUSTER-PACKET-FILTER`, `REPLYBUFFER`) fail closed with explicit unsupported errors instead of returning fake `OK` or canned responses. Native Redis C modules and the module ABI are unsupported. |
| **Wire protocol** | RESP2 native; RESP3 inbound parsing with downconversion. | `fr-protocol` enforces upstream `max_bulk_len = 512 MiB`, `max_array_len = 1M`, `max_recursion_depth = 128`, CRLF-injection sanitization on error/string bodies. RESP3 `Map`/`Set` emitted on the reply side when the client negotiates `protocol_version=3` (`HELLO 3`) for `CONFIG GET`, `HGETALL`, `XINFO STREAM/GROUPS/CONSUMERS`. |
| **Persistence** | Multi-part AOF and RDB up to version 11. | Test snapshots, incremental tails and function libraries separately. Some values use private types. A successful checksum alone cannot establish compatibility. |
| **Replication** | TCP end-to-end, both directions. | `--replicaof` and `REPLICAOF`/`SLAVEOF` from clients; `AUTH`/`REPLCONF`/`PSYNC` handshake (including `REPLCONF rdb-only` and `REPLCONF rdb-filter-only functions` for `redis-cli --rdb`/`--functions-rdb`); `FULLRESYNC` snapshot stream; `CONTINUE` backlog replay; `REPLCONF ACK` offset accounting; replica-of-replica chaining; `min-replicas-to-write` / `min-replicas-max-lag` write admission; reconnect with backoff. Integration tests prove legacy → FrankenRedis, password-protected legacy → FrankenRedis, and FrankenRedis → replica → downstream replica. |
| **Sentinel** | `--sentinel` enables peer monitoring, voting and failover. | Verify monitor discovery and quorum after startup. See [Sentinel](#sentinel) for differences between the tested builds. |
| **Lua scripting** | Rust evaluator for Lua 5.1 scripts and functions. | Includes EVAL, FCALL, closures, coroutines, bit, cjson and cmsgpack. Current builds accept quoted `FUNCTION LOAD` header metadata (including RDB/AOF restarts) and match Redis 7.2.4 across all 24 `lua_debug_differ.py` cases; older binaries (`f6082e1a`, `77178c6c`, `72c3551d`, `617d6a5b`) differed on quoted metadata or `repeat` stepping, so verify your exact executable. |
| **ACL** | User, command, key and channel permissions. | Rules update the allowed commands in declaration order. Check the effective result with `ACL DRYRUN` on your exact binary. |
| **Pub/Sub** | Cross-client delivery. | SUBSCRIBE/UNSUBSCRIBE/PSUBSCRIBE/PUNSUBSCRIBE/PUBLISH/PUBSUB plus shard variants SSUBSCRIBE/SUNSUBSCRIBE/SPUBLISH; subscription-mode command restriction; deterministic unsubscribe-all ordering. Keyspace notifications via `CONFIG SET notify-keyspace-events`. |
| **Blocking ops** | Real socket-level blocking. | BLPOP/BRPOP/BLMOVE/BLMPOP/BRPOPLPUSH/BZPOPMIN/BZPOPMAX/BZMPOP/XREAD BLOCK/XREADGROUP BLOCK/WAIT/WAITAOF/CLIENT PAUSE with deadline tracking and session swap-out in the mio loop. |
| **Conformance** | Bespoke differential + upstream Redis tests. | 5,076 fixture cases across 44 suite fixture files (plus manifest/exemption metadata); a pinned Redis 7.2.4 live-oracle parity matrix; a 72-assertion upstream Tcl hard gate; and a dedicated full-suite runner (`scripts/upstream_redis_tcl_full.py`, executed via `/dsr`) that runs every default Redis 7.2.4 `runtest` unit against FrankenRedis in external-server mode and records pass/skip/ignore/error counts plus exact unit completion. |
| **Fuzzing** | 33 `cargo-fuzz` targets. | Parser (RESP, inline), command parse, RDB encode/decode/structured, AOF decoder/manifest, store bitops/HLL/scan/stream-groups, runtime execute_bytes/sequence/eventloop validators, Lua eval, function restore, PSYNC reply, MIGRATE/DUMP, client tracking, keyspace events, glob match, config file, TLS config, ACL rules, sentinel parsers. |
| **Benchmarks** | Checked-in baselines + regression gate. | [`fr-bench`](#what-fr-bench-measures) issues 15 workloads and records HdrHistogram p50/p95/p99/p999. The capture scripts normalize results to `frankenredis_baseline/v1` JSON. `scripts/benchmark_gate.sh` compares four workloads against recorded baselines with tunable thresholds. |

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
| Resident memory, 1M short string keys (fresh process, kernel VmRSS delta) | 1.17x | 2026-09-02 probe (40B `Entry` / 24B `Value` landed; small-collection `PackedBlob` landed in closed `j6rnr.3`; Dec 13 `memory_calibration_gate.py` measured `delta_RssAnon` `0.8915x`, `post_VmRSS` `0.93x–1.09x`) |
| Resident memory, small collections (100k ten-field hashes / 20k fifty-member zsets / 20k fifty-member sets / small streams) | 1.08x–1.24x (down from 2.3x–2.9x in Sep 2026) | Live Dec 2026 probe after `KeyspaceDict` + `CompactStrSet` + `PackedStreamLog`; `PackedBlob` landed (`j6rnr.3` closed; Dec 13 `memory_calibration_gate.py` measured `delta_RssAnon` `0.36x–0.92x`) |
| `SET` with 64 KB–256 KB values | ~0.956x (up from 0.12x–0.42x) | Pre-bridge live probe; `LARGE_READ_SCRATCH` and `DirectBulkAccumulator` landed (`j6rnr.1` closed; quiet-host release-perf ratification tracked in `j6rnr.5` / `vibu6`) |
| Collection `RESTORE` decode | 0.61x | NEGATIVE_EVIDENCE 2026-08-16, with CI and A/A null; single-pass zero-copy decode landed (`j6rnr.2` closed; quiet-host ratification tracked in `j6rnr.5` / `vibu6`) |
| `FCALL` dispatch (instructions per op) | ~1.33x more | perf_negative_evidence_ledger, closed as dispatch layering |

The scorecards' ratcheted matrix reads 7 wins / 6 losses / 2 neutral on its stable cells with a
0.952x geometric mean and a ratchet status of FAIL. A controlled quiet-host re-baseline (bead
`vibu6`) would be required before the pipelined table is quoted as a release number; that bead
is currently **deferred**, so until it is un-defered the pipelined table should be read as a
contention-sandbox measurement, not a release claim.

To capture a local comparison and check a candidate against a fixed historical reference, use a quiet Linux host with a free loopback port and the [benchmark prerequisites](#build-the-bench-harness). Put new measurements in a separate directory so they cannot become their own reference.

```bash
capture=$(mktemp -d) || exit 1
./scripts/record_baselines.sh --out-dir "$capture"

# Compare with the checked-in reference, with explicit percentage limits
FR_BENCH_THROUGHPUT_DROP_PCT=10 FR_BENCH_P99_REGRESSION_PCT=20 \
  ./scripts/benchmark_gate.sh --baseline-prefix frankenredis_v0.1.0
```

The capture runs FrankenRedis and Redis sequentially. The gate runs FrankenRedis against saved data. Neither run by itself establishes a speed advantage over a live competitor. See [the measurement protocol](docs/BENCH_METHODOLOGY.md) for interleaving, profiling, controls and attribution.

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

#### Sizing bulk writes in hardened mode

The [hardened parser limit](crates/fr-config/src/lib.rs) counts **all 1,024 array elements**, including the verb, key and every option. For a command with `f` fixed arguments and `w` arguments per record, a batch can hold at most `floor((1024 - f) / w)` records. Bulk string and byte limits apply independently.

| Request without options | Elements per record | Largest batch by element count | First oversized batch |
|---|---:|---:|---:|
| `SADD key member …` | 1 | 1,022 members | 1,023 |
| `GEOADD key longitude latitude member …` | 3 | 340 points | 341 |

On executable `3b493211` in hardened mode, both oversized batches produced `ERR Protocol error: invalid multibulk length`, closed the connection and left an absent key absent. A writer still sending the payload can see a broken pipe before it reads that error. The threat ledger recorded `protocol_parse_failure`. Strict mode and Redis 7.2.4 `e837dbb2` accepted both batches.

For independent records, send the largest batch followed by a one-record request. Check each reply and confirm the final cardinality with `SCARD` or `ZCARD`. Pipelining saves round trips while retaining a separate array for each request. Other clients can observe a partially completed import. If atomic visibility matters, account for that requirement before splitting the write.

### 3. Differential conformance against the real oracle

There is one behavioral target: Redis 7.2.4. FrankenRedis checks it through several independent evidence classes instead of trusting one home-grown suite. The bespoke `fr-conformance` corpus runs the same fixtures against FrankenRedis and a pinned Redis 7.2.4 oracle and diffs the observable replies. Targeted Python gates probe interop, persistence, replication, RESP behavior, scripting, fuzzed command sequences, and other surfaces. On top of that, FrankenRedis now runs **Redis 7.2.4's own unmodified Tcl tests** through upstream's native external-server mode.

The upstream lane is intentionally separate from the bespoke corpus. `scripts/upstream_redis_tcl_fidelity.py` is a fast hard gate over selected assertions, while `scripts/upstream_redis_tcl_full.py` enumerates every default unit from Redis 7.2.4 `runtest --list-tests`, requires every unit to complete exactly once, preserves upstream `external:skip` decisions, rejects vacuous/partial runs, and emits structured evidence. This gives us an answer to two different questions: “does our differential model think we match?” and “what does Redis's own test suite say when pointed at FrankenRedis?”

A repeating "probe sweep" workflow uses adversarial command sequences to find new divergences, files each one as a beads issue, and closes them one at a time. This pattern is visible across hundreds of commits tagged `(frankenredis-<slug>)`.

### 4. Memory safety as a structural property, not a slogan

Twelve crates set `#![forbid(unsafe_code)]`. The documentation scanner counts matching lines in all tracked source modules, including inline tests. The four crates with matches are `fr-simd` (CPU-specific kernels), `fr-uring` (optional Linux I/O), `fr-command` (locale handling) and `fr-runtime` (Unix process and signal handling).

### 5. Audit-first, repair-second

The runtime records selected policy decisions with fingerprints, a class and a timestamp. The hardened TCP probe on `77178c6c` recorded unauthenticated requests but missed three malformed frames on fresh sockets. See the [reproduction](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md) and [check the parser on your build](#checking-a-parser-incident) before relying on the ledger for incident review.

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
| [`fr-command`](crates/fr-command) | Command dispatch (`dispatch_argv`) for 231 `CommandId` variants (241 default standalone `COMMAND COUNT` / 242 Redis 7.2.4 top-level names including `SENTINEL` + 3 opt-in 7.4 `HEXPIRE`/`HTTL`/`HPERSIST` = 245 `COMMAND_TABLE` rows, 150 subcommands) and a custom Lua 5.1 evaluator (`lua_eval.rs`). Largest crate by far. |
| [`fr-store`](crates/fr-store) | In-memory data engine: `Value::{String,Hash,List,Set,SortedSet,Stream}`; `Entry` with TTL, LFU counter, modification count, encoding-promotion flags; reverse-binary `KeyDict::scan` (`SCAN`/`HSCAN`/`SSCAN`/`ZSCAN`) cursors; hash field TTL storage. |
| [`fr-expire`](crates/fr-expire) | `evaluate_expiry(now_ms, expires_at_ms)` with i64-clamp semantics, used by both lazy access paths and the active-expire cycle. |
| [`fr-persist`](crates/fr-persist) | AOF record codec + manifest, RDB v11 encoder/decoder with LZF and CRC64, standalone listpack decoder for upstream macro-node entries, optional RaptorQ `.envelope.json` / `.symbols` / `.generation.json` sidecar generation, and opt-in startup preflight repair (`rdb-fec yes`, `crates/fr-persist/src/startup_recovery.rs`). |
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

Trace of a single `SET hello world` from the moment its bytes hit the socket until the `+OK\r\n` reply leaves it. The diagram shows the logical stages. The TCP server can borrow command arguments directly from the input buffer and specialize common requests. The general frame API is also available to [embedded callers](#drive-the-runtime-without-owning-a-socket).

```
┌─ 1. Wire bytes arrive on a connection token in mio. ────────────────────────┐
│   *3\r\n$3\r\nSET\r\n$5\r\nhello\r\n$5\r\nworld\r\n                         │
│                                                                              │
│   fr-server reads them into ClientConnection::read_buf (a Vec<u8>            │
│   pre-allocated to 4 KiB). Input and output have separate limits.            │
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
│       · Subscription restrictions depend on the negotiated protocol.        │
│       · Transaction state: queue if in MULTI, dispatch if not.               │
│       · Maxmemory policy can affect reads as well as writes.                │
│   - Lazy expiry checks the key being accessed. The active cycle has         │
│     its own sampling budget.                                                │
│   - Threat-event preflight: if input shape matches a threat class           │
│     (e.g. oversized bulk in hardened mode), record an event and             │
│     decide via DecisionAction.                                               │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 4. fr-command::dispatch_argv. ─────────────────────────────────────────────┐
│   Resolves the command ID and routes SET to its handler.                    │
│   For SET: parses tail options (EX/PX/EXAT/PXAT/KEEPTTL/NX/XX/GET),         │
│   validates arity and selects the store operation for those options.        │
│   Plain SET can pass borrowed key and value slices to the store.            │
└──────────────────────────────────────────────────────────────────────────────┘
              │
              ▼
┌─ 5. fr-store string write. ─────────────────────────────────────────────────┐
│   - Encodes the per-database key (encode_db_key prefix).                    │
│   - Decides String encoding: int / embstr / raw based on payload shape      │
│     and on Entry::force_raw_encoding stickiness.                            │
│   - Updates the value, access metadata and modification state.              │
│     Plain SET clears any existing deadline in the separate TTL index.       │
│   - Bumps the dirty counter (visible in INFO Persistence).                  │
│   - Touches WATCH per-key modification counters (for ABA detection).        │
│   - Memory accounting feeds the eviction policy.                            │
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

### When a transaction can fail

Run this in **one interactive `redis-cli` session** against a disposable database. Opening a connection for each line would put the commands in different sessions.

```text
> MULTI
OK
> SET qty 2
QUEUED
> HSET qty f v
QUEUED
> INCR qty
QUEUED
> EXEC
1) OK
2) (error) WRONGTYPE Operation against a key holding the wrong kind of value
3) (integer) 3
> GET qty
"3"
```

The server can check the number of arguments to `HSET` as soon as it sees the command. The type of `qty` depends on the preceding `SET`, which is still sitting in the queue. At execution time the middle command fails, the increment succeeds, and the client receives one result per queued command in order. **Inspect every element of the EXEC reply.** Retrying the whole transaction on any error can repeat a successful write.

Three outcomes have different implications for a client using [the runtime](crates/fr-runtime/src/lib.rs) over a single connection.

| What happened | What to look for | What to do |
|---|---|---|
| A command has the wrong arity while queuing | An immediate error, then `EXECABORT` at `EXEC` | Correct the command. The queued writes did not execute. |
| A second client changed a watched key before `EXEC` | Null transaction result | Read the new state and recompute the transaction. |
| An individual operation failed during execution | An error inside the result array, as above | Check the successful operations before attempting a retry. |

For an optimistic update, issue `WATCH` **before** reading the value used to make the decision. Another client can move the value from `2` to `9` and back to `2` between reads. Comparing the final bytes misses both writes. A watch lets the server detect the intervening modifications. A connection loss after sending `EXEC` is a separate case. The client may have missed the result of a committed write.

---

## Implementation deep-dives

Opt-in detail for engineers who want to understand the internals (algorithms, data layouts, invariants) rather than just operate the server.

### Data engine internals (`fr-store`)

The keyspace lives in [`KeyDict`](crates/fr-store/src/keyspace_dict.rs), a chaining hash table mapping key bytes to a compact 40-byte `Entry`. Deadlines live in a separate index, so a persistent key needs no timestamp in its entry. The main pieces are shown below.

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

**Why dual-index sorted sets?** Redis uses a hash table (member → score) and a skiplist (ordered by score, then member) for large sorted sets, and a compact listpack for small ones. FrankenRedis's `SortedSet` keeps small sorted sets compact. Larger sets have a member→score map and ordered indexes including `ZRankTreap` in [fr-store](crates/fr-store/src/lib.rs). A score lookup by member is constant time on average. Changing a score also requires moving the member in score order. A rank query can use subtree sizes to skip entire branches, and a range query still has to visit the members it returns.

**Encoding promotion is sticky.** Real Redis promotes encodings one-way: an `intset` that gets a non-integer member promotes to `listpack`, and once promoted it never demotes even if the offending member is removed. FrankenRedis enforces the same sticky contract via representation promotions and packed per-`Entry` `entry_flags` bits. The promotion paths are:

| Type | Initial | First promotion | Second promotion |
|---|---|---|---|
| String | `int` or `embstr` (≤44 B) | `raw` (any in-place mutation) | — |
| Hash | `listpack` (compact inline `HashFieldMap`) | `hashtable` (exceeds `hash-max-listpack-{entries,value}`) | — |
| List | `listpack` (compact `ListValue`) | `quicklist` (exceeds `list-max-listpack-size`) | — |
| Set | `intset` (all-integer members) | `listpack` (first non-integer) | `hashtable` (`CompactStrSet`, exceeds `set-max-listpack-{entries,value}`) |
| SortedSet | `listpack` (small + short values) | `skiplist` (`ZRankTreap`, exceeds `zset-max-listpack-{entries,value}`) | — |

`OBJECT ENCODING` reports the Redis encoding name. It helps explain the cost of a **single-field** lookup. A compact hash can scan a short run of pairs for `HGET`, while a large hash can look up a field by hash. `HGETALL` has to return every pair in either case. The encoding name also differs from the Rust allocation strategy. For instance, a sorted set reporting `skiplist` can use a tree for rank queries.

Try this sequence with a fresh `colors` key and the default thresholds.

| Command | Reply | What it demonstrates |
|---|---|---|
| `SADD colors 1 2` | `2` | Both members fit the integer representation. |
| `OBJECT ENCODING colors` | `intset` | There is no need to store two strings. |
| `SADD colors red` | `1` | One member needs a more general representation. |
| `OBJECT ENCODING colors` | `listpack` | The small mixed set still fits a compact container. |
| `SREM colors red` | `1` | The original two integers remain. |
| `OBJECT ENCODING colors` | `listpack` | Removing the member does not undo this promotion. |

This matters when reproducing memory use. Loading the two final members into an empty set can give a different result from replaying the same sequence of edits.

#### A four-bucket SCAN

The keyspace uses a **reverse-binary cursor**. In [`KeyDict::scan`](crates/fr-store/src/keyspace_dict.rs), the low bits of a key's hash select a bucket. The cursor visits buckets by reversing the bits of a counter. For four buckets, reversing the two-bit values `00 01 10 11` gives `00 10 01 11`.

```text
4 buckets        0       2       1       3
                 |       |       |       |
8 buckets       0 4     2 6     1 5     3 7
```

Suppose the first call finishes bucket 0 and returns cursor 2. Between calls the dictionary doubles. A key from the old bucket 2 can land in either 2 or 6, depending on the next hash bit. Resuming at 2 visits both. The same holds for the remaining pairs. Bucket 4 contains keys from the already visited bucket 0. The order lets the client resume without keeping a snapshot of all the names.

The dictionary stores chain links as arena indices. Resizing rebuilds the bucket heads and links using the new mask. The tests `scan_never_misses_a_present_throughout_key_across_growth` and `scan_never_misses_a_present_throughout_key_across_shrink` exercise the guarantee for keys present throughout an iteration.

* **Stop on returned cursor zero.** A selective `MATCH` can yield an empty batch with a nonzero cursor. Pass that cursor back unchanged.
* **Treat COUNT as a hint.** The dictionary finishes a bucket chain before checking the sample budget and caps a sparse walk at ten times the requested count for positive counts. Small compact collections can return everything in one `HSCAN`, `SSCAN` or `ZSCAN` call.
* **Make the consumer tolerate repeats.** A shrinking table can revisit a bucket. Keys created or removed during the walk may or may not appear. For a point-in-time inventory, use a snapshot.

#### Hash field expiration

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

#### Reading a Lua debugger session on the wire

`SCRIPT DEBUG SYNC` returning `+OK` tells you very little about what the next script will do. In particular, a client that expects to inspect a write before it runs needs to recognize the first stop. Use an expendable database for this check. On a server that only acknowledges the mode, even a script sent after `SCRIPT DEBUG YES` can write to the live database immediately.

Here is the Redis 7.2.4 exchange for a read-only expression. Each request travels as an array of bulk strings on **one connection**. Wait for each reply before sending the next request. The arrows in the source listing are part of the server's reply.

| Request | Expected RESP2 reply in order |
|---|---|
| `SCRIPT DEBUG SYNC` | Simple string `OK` |
| `EVAL "return 7" 0` | Array of two simple strings, `* Stopped at 1, stop reason = step over` and `-> 1   return 7` |
| `continue` | Array containing the simple string `<endsession>`, then integer `7`, then EOF |

The stop precedes execution of the displayed line. With `local n = 4` on line 1, `redis.call('set', 'key', n)` on line 2 and `return n` on line 3, stepping once makes `print n` useful. A breakpoint at line 3 lets you inspect the result **after** the write. On Redis, aborting at that point in `SYNC` mode returns an error but leaves `key` set to `4`. Closing the debugger socket at the first stop also lets the synchronous script finish. Neither action rolls back a write. In `YES` mode the script runs in isolation and a second connection sees no key after completion.

The [live debugger comparison](scripts/lua_debug_differ.py) starts fresh processes for each case. It compares RESP types, source lines, breakpoint markers, local values, the final result and connection closure. A second client tests whether arming leaks across connections and whether the script changed the dataset. The transcript hash covers the ordered actions and observed replies. It excludes process IDs and per-command timings so that two runs can be compared directly.

```bash
python3 -B scripts/lua_debug_differ.py \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

In a 12-case session sample, Redis 7.2.4 (executable SHA-256 prefix `e837dbb2`) passed all 12 cases. FrankenRedis `3b493211` passed the `NO` and invalid-mode controls. It returned the script result immediately on both `EVAL` and `EVAL_RO`, and the `YES` write was visible from the second connection. The comparison exits nonzero on that binary. These checks cover a subset of debugger commands. They do not establish nested frame inspection, concurrent service during a stop, or persistence and replication behavior.

##### Where a loop stops

The line numbers matter when a breakpoint protects a write. Consider stepping through this five-line script with `SCRIPT DEBUG SYNC`.

```lua
local n = 0
repeat
 n = n + 1
until n == 2
return n
```

Redis 7.2.4 stops at lines **1, 3, 4, 3, 4, 5**. At the first stop on line 4, `n` is 1. At the second, it is 2. One more step from line 5 yields `<endsession>`, the integer 2 and a closed connection. A client that stops reading at the marker misses the result.

Lua 5.1 marks the start of `repeat` as a jump destination. The keyword itself emits no instruction. In the [Rust evaluator](crates/fr-command/src/lua_eval.rs), the body owns the entry stop and the condition can stop while the body's local variables are still in scope. A backward jump allows another stop even if both parts share a source line. A return from the body skips the condition entirely. An empty `repeat until true` can step straight to the following statement.

The 24-case wire comparison groups 13 session cases with 11 cases for stepping and console expressions. Each row describes the exact executable sampled, identified by its SHA-256 prefix.

| Executable | Session | Stepping and console | Observed limits |
|---|---:|---:|---|
| Redis 7.2.4 `e837dbb2` | 13/13 | 11/11 | Reference for these scripts |
| FrankenRedis `72c3551d` | 13/13 | 6/11 | Five `repeat` cases differ, including an extra stop at line 2 in the example |
| FrankenRedis `617d6a5b` | 13/13 | 2/11 | Also differs on inline `repeat`, function entry, same-line statements and console evaluation |
| FrankenRedis `0888822f` | 13/13 | 11/11 | Matched Redis 7.2.4 on all 24 wire comparison cases |

Historical executables `72c3551d` and `617d6a5b` failed the complete comparison, whereas `0888822f` passed all 24 cases. An identical final integer can hide a different sequence of stops. Run the comparison against the binary you intend to deploy.

##### Which writes survive a debugging session

The six write cases in the session group follow the same key through a primary, a live replica and a restart from the append-only file. Each case uses an empty data directory. All three executables in the table produced these results.

| Action | What a second connection, the replica and the restarted primary read |
|---|---|
| Disarm with `NO` and run the script normally | `key` contains `4` |
| Step over `SET key 4` in `YES` and read it from the debugger | `key` is absent, even though the debugger read `4` |
| Continue a `SYNC` script to completion | `key` contains `4` |
| Abort `SYNC` after stepping over the write | `key` contains `4` despite the script error |
| Disconnect at the first `SYNC` stop | The script finishes and `key` contains `4` |
| Issue `SET` from the console and execute `RPUSH` in the script | `key` contains `4` and `l` holds exactly `v1`, `v2` in order |

An empty replica could give a misleading pass for `YES`. A separate connection writes a marker before and after the session, waits for one replica acknowledgment with `WAIT`, then reads each marker directly from the replica. The restart runs alone with `appendfsync always` and a fresh snapshot filename. It must recover the final marker even when `key` should be absent. The list check also catches a duplicate replay that a repeated `SET` would hide. This exercise covers an orderly restart. It does not simulate power loss.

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

The [runtime](crates/fr-runtime/src/lib.rs) records an `EvidenceEvent`. The file writer encodes each record as one JSON object with the schema tag `fr_threat_ledger_v1`.

```
EvidenceEvent
├── ts_ms, ts_utc       u64, String            milliseconds and a unix_ms:<value> label
├── packet_id           u64                    process-wide packet sequence number
├── mode, severity      Mode, DriftSeverity    policy in effect at the decision
├── subsystem           &'static str           "protocol" / "persistence" / "replication" / …
├── action              &'static str           "reject" / "clamp" / "downgrade" / …
├── reason_code         &'static str           short machine-readable tag
├── reason              String                 one-line human-readable narrative
├── threat_class        ThreatClass            one of 8 (see table below)
├── input_digest        String                 input fingerprint or availability marker
├── output_digest       String                 reply fingerprint or availability marker
├── state_digest_before, state_digest_after    observed store fingerprints when available
├── replay_cmd          String                 matching regression command when available
├── artifact_refs       Vec<String>            source and test references
├── confidence          Option<f64>            null for an unscored policy decision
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

The [policy](crates/fr-config/src/lib.rs) classifies a decision separately from the wire response.

- **`FailClosed`** is the default when no deviation applies. A slow command can already have completed by the time the runtime records its elapsed time. This label alone cannot establish that the database stayed unchanged.
- **`BoundedDefense`** means hardened mode permits the requested category of defense. Bounded parser diagnostics can still accompany an error and a disconnect.
- **`RejectNonAllowlisted`** means hardened mode disallows the requested deviation. The allowlist contains categories such as `ResourceClamp` and `BoundedParserDiagnostics`.

In strict mode every threat class defaults to `FailClosed` with `DriftSeverity::S0`; strict mode never silently defends.

#### Which inputs can change a decision?

For the paths below, a change in a counter, deadline or configuration can change the action. None of these selectors takes an estimated probability as input. For example, `confidence: null` leaves the policy outcome intact. Neither a missing confidence field nor a score of `1.0` grants permission to bypass an ACL, widen a backlog or accept damaged bytes. A memory estimate in bytes and a deadline in milliseconds have units. Interpreting either as a probability would lose the information needed to replay the decision.

Use the source revision to identify the rule implementation and the executable SHA-256 to identify a live run. `fr_threat_ledger_v1` identifies the record format. Only some paths emit threat records, so the last column also gives the test or observation to use when there is no such record.

| Decision and inputs | Rule and cost of a wrong choice | Where to check |
|---|---|---|
| [Policy](crates/fr-config/src/lib.rs) receives the mode, threat class and optional deviation category | With no category, both modes select `FailClosed/S0`. Hardened mode selects `BoundedDefense/S1` for an allowed category and `RejectNonAllowlisted/S2` for a disallowed one. A false allowance can change the contract. A false refusal can reject useful work. | `strict_mode_decision_is_fail_closed_s0` and `hardened_mode_rejects_non_allowlisted_deviation`. Compare the reply with the recorded action. |
| [Admission](crates/fr-server/src/main.rs) checks connection capacity. The buffered frame loop sees the active client count. | A full server replies with an error before closing the excess connection. One active client can process up to 4,096 frames per pass. With contention, the loop defers remaining frames after 128 so another ready client can run. | `accept_over_maxclients_replies_error_before_close` and `process_buffered_frames_defers_after_per_client_frame_budget`. The frame limit bounds work units, not elapsed time. |
| [Expiration](crates/fr-eventloop/src/lib.rs) sees the cycle kind, pending count, database cursor and sample budget | Take the smaller of the pending count and the selected cycle limit. Rotate the database cursor modulo the database count, treating zero as one. Oversampling delays commands. Undersampling can retain dead keys longer. | `fr_p2c_008_u002_active_expire_cycle_budget_is_deterministic`. Include the cursor and cycle kind when reproducing a sample limit. |
| [Eviction](crates/fr-runtime/src/lib.rs) sees policy, eligible victims, accounted bytes and work limits | A refusal after the last eligible victim has a different cause from spending the work allowance. A second pressure check during a script can also undo admission. Compare the reply with the key that survives and the deletion count. | [Sudden memory pressure](scripts/maxmemory_eviction_differ.py) checks `maxmemory_enforcement`, the reason code, severity and confidence. The fixed-rule expectation is an unscored refusal. |
| [Partial synchronization](crates/fr-repl/src/lib.rs) receives the resolved replication ID, next offset and retained window | Continue only on a matching ID and covered offset. A full synchronization costs bandwidth, but continuing from a gap would lose history. A failed replica connection clears the handshake and schedules a retry after 250 ms. | `fr_p2c_006_u002_psync_rejects_offset_outside_window` and `replica_sync_clears_failed_connection_and_schedules_retry`. Capture the window endpoints before it rotates. |
| [Sentinel](crates/fr-sentinel/src/failover.rs) filters candidates and compares priority, replication offset and run ID | A zero-priority replica is ineligible. Lower priority numbers win before larger offsets. Even a preferred candidate cannot replace required peer votes. Waiting can extend an outage. Promoting without votes can split authority. | `select_slave_prefers_lower_priority` and `a_quorum_that_needs_peer_votes_waits_and_aborts_without_them`. |
| [Replay](crates/fr-persist/src/lib.rs) sees record boundaries and transaction state. [Generation verification](crates/fr-fec/src/lib.rs) checks identity, length and source digest. | A truncated transaction can leave a valid prefix. Complete corruption requires rejection. A missing or mismatched generation binding prevents verified recovery, even when repair symbols exist. Losing availability is preferable to installing the wrong generation. | `aof_eof_recovery_rejects_complete_corruption` and [generation rejection tests](crates/fr-fec/tests/sidecar.rs). Preserve the source and verify the recovery proof separately. |

**A reproducible scheduling boundary.** Set `hz` to 1 and count the observing connection. With `dynamic-hz yes`, [`Runtime::server_hz`](crates/fr-runtime/src/lib.rs) starts at the configured value and doubles it while integer division gives more than 200 clients per tick, up to 500 Hz. At 401 clients the second division yields `401 / 2 = 200`. At 402 it yields 201, so the frequency doubles again. With `dynamic-hz no` the configured frequency wins. This trades more frequent maintenance against the time available for client commands.

```bash
python3 -B scripts/config_defaults_gate.py --check-dynamic-hz \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

The optional check needs room for 402 simultaneous local connections. It reads `connected_clients`, `configured_hz` and `hz` from private servers, allowing time for a cron tick. The setting stays constant across count changes. At 402 clients the probe disables and re-enables scaling, then closes idle sockets to test the way back down. Expected frequencies in order are `1, 2, 2, 4, 1, 4, 2, 1, 1` Hz. Add `--report` with a fresh file path for the per-step observations and binary hashes. This checks the reported frequency. Measuring actual scheduling jitter requires timing the ticks themselves.

### RDB v11 byte layout, walked

The following diagram shows the structure of a standalone FrankenRedis snapshot. An RDB used as an AOF base can carry different auxiliary metadata.

```
+----------------------------------------------------+
| "REDIS" (5 bytes)                                  |
| "0011"  (4 bytes — RDB version 11)                 |
+----------------------------------------------------+
| AUX header opcodes (0xFA <key-string> <val-string>)|
|   "redis-ver"   → "7.2.4"   (REDIS_COMPAT_VERSION) |
|   "frankenredis"→ "true"    (origin marker)        |
|   AOF bases can include redis-bits, ctime,         |
|   used-mem and aof-base=1 instead of the origin    |
|   marker. FUNCTION2 records can precede the DBs.   |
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
| 3  | `RDB_TYPE_ZSET`             | Legacy sorted set with text scores |
| 4  | `RDB_TYPE_HASH`             | Plain hash table |
| 5  | `RDB_TYPE_ZSET_2`           | Sorted set with binary LE double scores |
| 9  | `RDB_TYPE_HASH_ZIPMAP`      | Legacy compact hash |
| 10 | `RDB_TYPE_LIST_ZIPLIST`     | Legacy compact list |
| 11 | `RDB_TYPE_SET_INTSET`       | Intset (all-integer set) |
| 12 | `RDB_TYPE_ZSET_ZIPLIST`     | Legacy compact sorted set |
| 13 | `RDB_TYPE_HASH_ZIPLIST`     | Legacy compact hash |
| 14 | `RDB_TYPE_LIST_QUICKLIST`   | Quicklist with ziplist nodes |
| 15 | `RDB_TYPE_STREAM_LISTPACKS` | First upstream stream layout, also used by legacy private snapshots |
| 16 | `RDB_TYPE_HASH_LISTPACK`    | Hash in listpack form |
| 17 | `RDB_TYPE_ZSET_LISTPACK`    | Sorted set in listpack form |
| 18 | `RDB_TYPE_LIST_QUICKLIST_2` | Quicklist of listpacks |
| 19 | `RDB_TYPE_STREAM_LISTPACKS_2` | Second upstream stream layout |
| 20 | `RDB_TYPE_SET_LISTPACK`     | Set in listpack form |
| 21 | `RDB_TYPE_STREAM_LISTPACKS_3` | Third upstream stream layout, used by Redis 7.2.4 |
| 100| `RDB_TYPE_HASH_WITH_TTLS`   | Private FrankenRedis hash with absolute field deadlines |
| 101 | `RDB_TYPE_STREAM_PRIVATE` | Private stream representation for state that cannot round-trip through type 21 |

**LZF compression.** The [RDB string encoder](crates/fr-persist/src/lib.rs) uses a pure-Rust port of Marc Lehmann's algorithm. With compression enabled, strings longer than 20 bytes are candidates. The encoder budgets at most `input_length - 4` bytes for compressed data and compares the full encoded lengths, including the marker and length fields. It keeps the raw form if compression would waste space. Round-trip checks include `fuzz_rdb_encode_round_trip` and the live RDB corpus harvester.

**CRC64 footer.** The hash covers every byte from the `REDIS` magic through the EOF opcode, using `CRC64_REDIS_POLY`. When checksum verification is enabled, the reader rejects a mismatched nonzero checksum. An all-zero RDB footer means the producer disabled checksumming. Treat that file as unchecked. See [recovery with sidecars](#recovery-with-sidecars) for the separate question of authenticating the generation.

**Function exports.** `FUNCTION DUMP` exports the libraries as FUNCTION2 records followed by a version and CRC64. Use `FUNCTION RESTORE` in an isolated target, check `FUNCTION LIST WITHCODE` and invoke a representative function. Keep the source libraries for rollback. The local binary failed to load a quoted library name that Redis accepted.

#### The bytes in DUMP

The value in the [wire example](#two-commands-split-across-reads) is also a useful small persistence fixture. For `SET hello world`, all three tested executables returned the same **17 bytes** from `DUMP hello`, excluding the outer RESP bulk string framing.

```text
offset   hex                         interpretation
00       00                          RDB string object
01       05                          five payload bytes
02       77 6f 72 6c 64              world
07       0b 00                       RDB version 11, little-endian
09       70 0e 81 f7 2d 36 9b 4b     CRC64 of bytes 0 through 8
```

The key name, database number and key expiration are absent. An RDB file can describe all three around the object. A client passing a DUMP payload to `RESTORE` supplies the destination key and expiration separately, on a connection that has selected the destination database.

Try `SET hello world PX 60000`. The same 17 bytes come back. Restoring those bytes with `RESTORE copy 0 <payload>` gives `GET copy` equal to `world` and `PTTL copy` equal to -1. **Zero in RESTORE means persistent.** The payload contains zero bytes, so keep it in a binary-safe buffer. Shell command substitution can silently drop those bytes.

To keep a key's original deadline across a slow transfer, read its absolute `PEXPIRETIME` and use a positive timestamp with `RESTORE … ABSTTL` on a target with a synchronized clock. Treat -1 and -2 separately. Capture the value and deadline consistently, for example in a transaction on a quiescent copy. Reusing the original relative TTL at the destination extends the key's lifetime by the time spent in transit.

### Replication: offset arithmetic, FSM, and the backlog window

Replication is governed by three small invariants:

```
primary_offset      = total bytes of write-stream emitted so far
replica_ack_offset  = bytes the replica has confirmed receiving
lag_bytes           = primary_offset - replica_ack_offset    (saturating)
```

Offsets count bytes in a particular replication history. Lag uses saturating subtraction to avoid unsigned underflow. The server also remembers a write offset for each client. `WAIT n_replicas timeout_ms` uses that client's last write as the target. `WAITAOF numlocal numreplicas timeout_ms` checks local and replica AOF sync progress and returns two counts. Inspect the returned counts even on a successful command reply. A timeout can leave either count below the requested threshold.

#### Two writers sharing a primary

Imagine that connections A and B write to the same primary, with one replica connected. The replica has sent an acknowledgment through byte 58.

| Step | Event | What follows |
|---|---|---|
| 1 | A's last write ends at 58 | The replica has acknowledged A's write. |
| 2 | B issues a later write | The primary offset advances. The replica has yet to acknowledge B's write. |
| 3 | A issues `WAIT 1 150` | A can receive 1 immediately. |
| 4 | B issues `WAIT 1 150` and no further ACK arrives | B receives 0 after the timeout. The write remains on the primary. |

This sequence returned 1 and 0 respectively on all three tested executables with a test connection speaking the replica protocol. It checks the acknowledgment logic. It makes no claim about a replica persisting those bytes to disk.

For applications using a connection pool, send the write and its wait on **the same connection**. A fresh connection has a different write history. In [fr-runtime](crates/fr-runtime/src/lib.rs), follow `last_write_offset` through the two wait handlers. The target stays fixed even while the server asks replicas for fresh acknowledgments.

#### Replica handshake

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

The primary retains recent replication bytes for reconnecting replicas. [`BacklogWindow`](crates/fr-repl/src/lib.rs) describes the replication ID and the retained offset range. The runtime supplies the bytes for a continuation. `repl-backlog-size` is adjustable via `CONFIG SET`. Shrinking the window can make a disconnected replica's requested byte unavailable.

Replica chaining works because the intermediate replica forwards the upstream byte stream, preserving the database context and offset sequence. Integration tests exercise both `legacy-redis-primary → fr-replica` and `fr-primary → fr-replica → fr-downstream-replica` end-to-end.

### PSYNC continuation: a worked numeric example

Suppose a primary has been running for a while and the backlog window holds bytes from primary offset `300_000` (oldest) through `1_000_000` (newest). A replica disconnects briefly and reconnects:

```
Replica state at reconnect:
  cached_master_repl_id = "5c4b3a..."
  last_applied_offset   = 950_000
  first_missing_byte    = 950_001

Replica sends:
  PSYNC 5c4b3a... 950001

Primary's decide_psync runs two checks (fr-repl::decide_psync):
  1. requested_replid.eq_ignore_ascii_case(backlog.replid)  →  YES
  2. backlog.contains(requested_offset = 950001)             →  YES
     (retained bytes 300000 through 1000000, inclusive)

Primary responds to a PSYNC2-capable replica:
  +CONTINUE <replid>

Primary then streams the 50_000 missing bytes from offset 950001 to 1000000
and resumes normal write propagation. No RDB snapshot is sent.
```

The count is `1,000,000 − 950,001 + 1 = 50,000`. The ID is abbreviated for display. A replica without the PSYNC2 capability can receive plain `+CONTINUE`. With a matching ID and an active backlog, the boundaries are as follows.

| Requested byte | Primary response | Reason |
|---:|---|---|
| 299,999 | Full synchronization | The first needed byte has fallen out of the window. |
| 300,000 | Continue | The oldest retained byte is available. |
| 1,000,000 | Continue | One byte remains. |
| 1,000,001 | Continue | The replica is caught up and the initial replay is empty. |
| 1,000,002 | Full synchronization | The request skips a byte the primary has yet to produce. |

**A wire-level check.** With an initial offset of zero, the first `SET hello world` in a fresh replication session produced a 23-byte `SELECT 0` followed by the [35-byte SET](#two-commands-split-across-reads). The final offset was 58. Requesting byte 24 returned a stream beginning with `*3\r\n`. Requesting byte 25 also got a continuation, but its first bytes were `3\r\n`. The server can validate the byte range without knowing where the replica's command parser left off.

The [replica request code](crates/fr-runtime/src/lib.rs) adds one to the last applied offset. At the other end, [fr-server](crates/fr-server/src/main.rs) subtracts one when calling `encoded_aof_stream_from_offset`, which takes the number of bytes already consumed. This conversion keeps the first byte of the next command in the stream.

Full synchronization is required when the history is unavailable, the requested offset is outside the window, or the replication ID is unknown. A previous ID can still qualify through its cutover offset while those bytes remain available. A full synchronization looks like this.

```
+FULLRESYNC <new-repl-id> 1000000
<RDB snapshot stream>
<resume normal propagation>
```

A continuation transfers the missing suffix. A full synchronization transfers the dataset and catches up on writes produced during synchronization. Size the backlog using **peak replication bytes per second × tolerated disconnect time**. For 2 MiB/s over 30 seconds the starting estimate is 60 MiB. Leave headroom for bursts and reconnect attempts. Measure the stream offset over time so the estimate includes protocol framing and database selection.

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

All scores with a common high-bit prefix lie in one contiguous interval. That prefix describes a geographic cell. Two places on opposite sides of a cell boundary can be meters apart and have very different scores, so a single narrow interval around the center score can miss valid matches. Decoding a score gives the center of the quantized cell.

`GEOSEARCH FROMLONLAT lon lat BYRADIUS r m` works by:

1. Choose a cell size for the search radius and latitude. Longitude degrees cover less ground as the query moves away from the equator.
2. Visit score intervals for the center cell and up to eight neighbors. The radius search can fall back to a full ordered walk for a very wide search. See `geo_radius_cover_steps` and `geo_radius_cell_ranges` in [fr-command](crates/fr-command/src/lib.rs).
3. Decode candidates, use a bounding box to reject obvious misses, then compute the **haversine** great-circle distance for the radius test. A corner of the bounding box can still be outside the circle.

`GEODIST` is just step 3 between two members. The whole module is a few hundred lines of math on top of `fr-store`'s ZSet, with no separate index.

#### Choosing the nearest three locations

A dispatcher needs the three closest pickup points. A different application just needs three places inside its delivery radius. The difference is whether the search may stop at the third match. Try this in an empty database with `redis-cli`.

```text
GEOADD nyc -73.9733487 40.7648057 park -73.9903085 40.7362513 square -74.0131604 40.7126674 tower -73.9564142 40.7480973 east
GEOSEARCH nyc FROMLONLAT -73.9798091 40.7598464 BYRADIUS 10 km ASC WITHDIST
GEOSEARCH nyc FROMLONLAT -73.9798091 40.7598464 BYRADIUS 10 km ASC COUNT 3
GEOSEARCH nyc FROMLONLAT -73.9798091 40.7598464 BYRADIUS 10 km COUNT 3 ANY
GEOSEARCH nyc FROMLONLAT -73.9798091 40.7598464 BYRADIUS 10 km ASC COUNT 3 ANY
```

All four points qualify. In distance order they are `park` (0.7750 km), `east` (2.3651 km), `square` (2.7697 km) and `tower` (5.9530 km).

| Query option | Redis 7.2.4 result on these inputs | Why |
|---|---|---|
| `ASC COUNT 3` | park, east, square | Choose the closest three from the full search. |
| `COUNT 3 ANY` | tower, square, park | Stop after three qualifying hits in cell traversal order. |
| `ASC COUNT 3 ANY` | park, square, tower | Sort those three hits by distance. The search has already stopped. |

**Omit `ANY` when proximity determines who gets picked.** The exact subset chosen by `ANY` depends on traversal. The signed and local builds in the [comparison](#which-build-was-tested) both returned park, east, square for the last query. That difference also persists when the result becomes input to another command.

```text
GEOSEARCHSTORE out nyc FROMLONLAT -73.9798091 40.7598464 BYRADIUS 10 km ASC COUNT 3 ANY STOREDIST
ZRANGE out 0 -1
```

All three servers report a stored count of 3. Reading back the members reveals the difference. With `STOREDIST`, the destination scores are distances in the requested unit. Use the original `nyc` key for further geographic queries.

In the source, `geo_search_in_cell_order` passes a visitor to `zset_try_for_each_in_score_ranges`. A candidate counts only after the radius or box test accepts it. Once the collector reaches the requested limit, `ControlFlow::Break` ends both the current range and the walk over the remaining cells. The collector can then sort the selected members. A nearest-neighbor query without `ANY` has to consider qualifying points in later cells too.

#### Checking which points survived the cutoff

The [GEO comparison](scripts/geo_boundary_gate.py) runs the seven-place New York example from Redis with both insertion orders. It checks the complete reply bytes, then counts occurrences of each member before and after `ASC` and `DESC`. Comparing counts catches a point visited twice through overlapping cells. Comparing only the set of names would lose that information. For a stored search the test also reads the destination with `ZRANGE … WITHSCORES` so that an incorrect score or a different third member is visible even when the stored count agrees.

On the seven-place input, strict executables `3b493211` and `5472ae1b` selected `wtc one`, `union square` and `central park n/q/r` for `COUNT 3 ANY`. Asking for ascending distance reversed their order. A separate polar search from `n1` at 45° E, 65° N visited `n1` before `n2` at 135° W, 85.05° N. Both results match Redis 7.2.4.

The comparison reports two groups. On those historical executables all 510 required wire comparisons matched, while 56 of 389 comparisons tracked separately under `pb7zp` differed (tied distances, antimeridian and very large searches). On release build `0888822f`, all 899/899 comparisons match Redis 7.2.4 with `0` `pb7zp` differences (matching Redis's `geohashCalculateAreasByShapeWGS84` / `membersOfAllNeighbors` cell traversal, `exact180` boundary handling, and stable distance tie-breaking). To inspect one difference, run with `--log-jsonl geo.jsonl` and look up its one-based index in `geo.jsonl.wire.jsonl`. Each row preserves the argument bytes and both RESP replies in hex, including binary names and line endings.

### BITFIELD: atomic multi-counter ops on a single string

`BITFIELD key GET|SET|INCRBY|OVERFLOW type offset [value]` lets you treat a single Redis string as a packed array of fixed-width signed (`i#`) or unsigned (`u#`) integers, and do **multiple operations atomically** in one call:

```
BITFIELD counter SET u8 0 42 INCRBY i16 #1 -3 OVERFLOW SAT INCRBY u4 #2 15
```

- `u8 0`: 8-bit unsigned int starting at byte 0
- `i16 #1`: signed 16-bit int starting at offset `1 * 16 = 16` bits (the `#` prefix multiplies by the type width)
- `u4 #2`: 4-bit unsigned int starting at offset `2 * 4 = 8` bits
- `OVERFLOW {WRAP|SAT|FAIL}` selects what happens on overflow per Redis spec: WRAP (silent two's-complement wrap), SAT (saturate at type min/max), FAIL (return nil)

On a missing key the example returns `[0, -3, 15]`. The first element is the **old** value returned by SET. The other two are the **new** values returned by INCRBY. Reading the underlying string gives four bytes.

```text
byte             0          1          2          3
hex             2a         f0         ff         fd
bits          00101010   11110000   11111111   11111101
field         u8 = 42    u4 = 15    signed i16 = -3
```

Bit zero is the most significant bit of the first byte. The four-bit field therefore fills the high nibble of byte 1, leaving its low four bits unused. `#1` and `#2` refer to different widths here. Writing the same offsets in reverse order would still address the same bits.

For ordinary clients, the starting byte of a field must be below `proto-max-bulk-len`. At the 512 MiB default, valid starting bit offsets run from 0 through 4,294,967,295. Width matters separately. A field can straddle the last byte. The handler applies the active `OVERFLOW` mode to each operation and runs the sequence synchronously, so another client cannot observe the intermediate values.

### Active-expire pulse (the lazy/active hybrid)

Redis uses a two-pronged TTL strategy. **Lazy** expiry checks a key on access. An **active** cycle also reclaims memory from keys that nobody asks for again. On a primary with expiration enabled, [`Store::run_active_expire_cycle`](crates/fr-store/src/lib.rs) does the following work.

```
fn run_active_expire_cycle(now_ms, start_cursor, sample_limit):
  if sample_limit == 0 or no volatile keys: return empty result
  if earliest_deadline > now_ms: return without moving the cursor
  // Start at the cursor, wrap once if necessary, never sample a key twice.
  keys = take_up_to(sample_limit, volatile_keys, start_cursor)

  evicted = 0
  for key in keys:
    if evaluate_expiry(now_ms, entry.expires_at_ms).should_evict:
      emit_keyspace_event("expired", key)
      remove(key)
      evicted += 1

  return sampled count, eviction count, next cursor, deleted DB/key pairs
```

The cursor follows the ordered index of **keys with deadlines**. A million persistent keys therefore don't dilute a sample of ten expiring keys. When the index needs rebuilding, that work is separate from the sample limit. The limit bounds how many keys the cycle checks. The cost of releasing a large value can still vary.

Consider three volatile keys in name order, `a`, `b`, `c`, with deadlines 900, 1,500 and 950 ms. At time 1,000 with a budget of two, the first pass removes `a`, keeps `b` and returns `c` as the next cursor. Starting at `c`, the next pass can remove it and wrap to `b`. Once only `b` remains, the earliest-deadline check can skip the walk until 1,500. An intervening read of `c` can expire it before the second pass.

The cycle returns the logical database and key for each deletion. This gives the runtime the information it needs to propagate the right deletion even if two databases contain the same name. On a replica, the active cycle restricts its candidates to locally expiring keys. Deletions from the primary travel in replication order.

#### The last millisecond of a key

The [expiration predicate](crates/fr-expire/src/lib.rs) takes a clock reading as an argument. You can reason about the exact boundary without racing the network. For an existing deadline of 5,000 ms on a primary, the read path gives these results.

| Clock (ms) | `PTTL` | Read outcome |
|---:|---:|---|
| 4,999 | 1 | The value is visible. |
| 5,000 | 0 | This is the last millisecond in which a read can see it. |
| 5,001 | -2 | The key is absent. |

`-1` has a different meaning. The key exists and has no expiration. Setting a deadline also has its own boundary check. An explicit `PEXPIRE hello 0` on a live key requests immediate deletion. It returns 1 and the next `PTTL hello` returns -2. This distinction matters to callers that turn a remaining duration into a new expiration command.

### LRU / LFU eviction

`maxmemory-policy` selects which keys can leave under memory pressure. The `allkeys-*` policies can select persistent keys. The `volatile-*` policies require a key with a deadline. `noeviction` leaves keys in place and can reject a command that needs memory. A volatile policy with no eligible keys can also produce an out-of-memory error.

1. **LRU, LFU and volatile TTL share a persistent `EVPOOL_SIZE = 16` sorted pool.** `select_eviction_candidate` merges samples into the pool and pops the highest-scoring eligible candidate. The runners-up can compete in the next round. Changing policy clears the pool when it is next populated. The random policies draw directly from their eligible populations.
2. **LFU selection uses the decayed 8-bit frequency.** The counter is tracked per-`Entry` and exposed via `OBJECT FREQ`, using the standard logarithmic increment and minute-resolution decay arithmetic. Ties are resolved by access time and key bytes for deterministic selection.

The LFU counter follows the probabilistic rule in Redis's `evict.c`. After decay, let `c` be the count and `f` the configured `lfu-log-factor`. For an unsaturated counter, the increment probability is approximately

```text
1 / (1 + max(0, c - 5) * f)
```

With the default factor of 10 the counter advances on every eligible touch at 5, on roughly one in eleven at 6, and on roughly one in 101 at 15. It saturates at 255. With a one-minute decay period, three whole idle minutes take a stored count of 15 down to an effective 12. This makes space for a changing working set. `OBJECT FREQ` is useful for ranking keys, but can't tell you the number of reads since startup.

#### Can a write succeed while memory is still over the limit?

Yes. Consider a server full of disposable cache entries. Lowering `maxmemory` can suddenly require thousands of deletions. Finishing all of them before answering the next client would stall the event loop. Redis 7.2.4 checks elapsed time every 16 policy evictions. When a pass runs out of time, Redis schedules more work and can admit the waiting write. When the pass runs out of eligible keys and memory is still over the limit, an allocating command can receive `OOM`.

The distinction matters even with identical data and identical limits. The Redis setting `maxmemory-eviction-tenacity` controls time spent in a pass. For values 0 through 10, the allowance is 50 microseconds per point. The default of 10 gives 500 microseconds. From 11 through 99, the allowance grows by a factor of 1.15 per point, rounded down to whole microseconds after exponentiation. At 100 the timer is disabled. A value of zero still lets the eviction loop reach its first time check.

The [maxmemory comparison](scripts/maxmemory_eviction_differ.py) exercises two workloads. Both start private servers, check the responding process IDs and print the SHA-256 digests of the executables. The sustained workload reads resident memory from Linux `/proc`.

```bash
fr=./target/release-perf/frankenredis
redis=./legacy_redis_code/redis/src/redis-server
python3 -B scripts/maxmemory_eviction_differ.py --fr "$fr" --redis "$redis" \
  --keys 80000 --maxmemory 6291456
python3 -B scripts/maxmemory_eviction_differ.py --fr "$fr" --redis "$redis" \
  --check-budget
```

**Sustained writes.** Every `SET` uses a different key. With no TTLs or other writers, the number of attempted writes must equal `DBSIZE + evicted_keys + refused writes`. The probe samples RSS and `used_memory` under pressure, then lifts the limit so eviction cannot move the counters between reads. It checks the identity for each process and requires actual evictions. A tiny load that fits in memory cannot pass.

In the 6 MiB example, two processes running FrankenRedis `3b493211` each retained 39,936 keys and evicted 40,064. Redis 7.2.4 `e837dbb2` retained 42,890 and evicted 37,110. All three accepted every write. These are binary SHA-256 prefixes. The different key counts reflect different memory accounting. The RSS column includes resident pages beyond the allocations charged against `maxmemory`, which matters when sizing a container.

**A sudden reduction.** The second command sets the limit to one byte just before a write, below even the empty server's footprint. This deliberately makes it impossible to get under the limit. The question is whether the server can keep working on the next batch of victims. Each case starts with a fresh process. The table shows the replies from those same binaries in two runs.

| Policy and initial population | Tenacity | Redis 7.2.4 | FrankenRedis strict and hardened |
|---|---|---|---|
| `noeviction`, 1 key | Default | `OOM` | `OOM` |
| `allkeys-lru`, 8 keys | Default | `OOM` | `OOM` |
| `allkeys-lru`, 64 keys | 0 | `OK` | `OOM` |
| `volatile-lru`, 64 keys with deadlines | 0 | `OK` | `OOM` |
| `allkeys-lru`, 16,383, 16,384 or 16,385 keys | Default | `OK` | `OOM` |
| Same three populations | 100 | `OOM` | `OOM` |

The final three sizes bracket FrankenRedis's 16,384-cycle limit. With the timer disabled and 16,385 eligible keys, Redis removed every key while FrankenRedis left one. The replies alone hide that difference. With the default timer the number of victims Redis can process varies with the host, so the probe compares admission decisions and accounts for each engine's deletions separately.

The volatile case makes the fate of the write unambiguous. The new key has no deadline and cannot be picked as a victim. A second connection subscribes to `__keyevent@0__:evicted` before the limit drops. While the writer stays idle, the listener checks each victim against the 64 seeded names. Polling `DBSIZE` during this interval could itself trigger another eviction pass. After all 64 notifications Redis still held the new value. The tested FrankenRedis processes were empty.

The probe also checks [denial evidence](#threat-event-ledger-format). A refusal must have one matching eviction record. After a successful write, a separate `noeviction` refusal serves as a control so a missing ledger cannot pass silently. On `3b493211` the hardened records classified refusals as `BoundedDefense`. The probe expects `FailClosed` and distinguishes spending the full cycle allowance from finding no candidate. These evidence checks and the admission differences make `--check-budget` exit nonzero on that binary.

**A write inside Lua.** A separate `--check-budget` case seeds 64 keys with ten-minute TTLs and uses `volatile-lru` with tenacity zero. One pipeline lowers the memory limit to one byte, runs `EVAL "return redis.call('SET','admitted','v')" 0` and restores the limit. The limit is deliberately impossible to reach. The interesting question is whether a productive eviction pass yields in time to admit the command, and whether the first write inside the script honors that decision. Recomputing pressure after caching the script can produce a different answer.

The probe checks the reply, `GET admitted` and the identity `DBSIZE + evicted_keys = 64 + successful writes`. Redis `e837dbb2` returned `OK` and kept `v`. Both modes of FrankenRedis `3b493211` returned an `OOM` error carrying the script digest and line number, and the key was absent. The exact victim count can vary with timer scheduling.

#### Can a queued write still fail?

Yes. `QUEUED` means that the server accepted the command into the transaction. A second client can reduce the memory limit before the first client sends `EXEC`. The [memory probe](scripts/maxmemory_eviction_differ.py) makes that timing explicit. The second connection waits for the queue acknowledgement before changing the limit. A `CONFIG SET` on the first connection would join the transaction and test a different sequence.

| What the client does | Queue reply | Result of `EXEC` |
|---|---|---|
| Queue a persistent `SET` while a timed eviction pass can still remove volatile keys | `QUEUED` | A one-element array containing `OK`. Another connection can read the value. |
| Try the same write when `noeviction` already prevents it | `OOM` | `EXECABORT` citing previous errors. The queue is dirty. |
| Queue the write first, then lower the limit under `noeviction` | `QUEUED` | `EXECABORT` citing the memory limit. The key stays absent. |
| Queue a `GET` under the same conditions | `QUEUED` | A one-element array containing the original value. |

Each run starts with 128 keys. In one productive run Redis `e837dbb2` removed 64, then retained 65 keys including the write. FrankenRedis `617d6a5b` removed 32 and retained 97 in both modes. All three accounted for 129 keys. Both modes also matched Redis's admission decisions for the ten direct writes and the script above. A client can rely on the observed transaction result in these cases without assuming that two engines will choose the same number of victims.

**How to check the last deletion.** Three mixed primary and replica pairs start with 64 volatile keys on both sides. A subscriber records each evicted key while the writer stays idle. Once every key has appeared, another write must receive `OOM` because there are no eligible victims left. The writer restores the limit, writes a marker and calls `WAIT`. Waiting on the first successful write alone could leave later background deletions unobserved. The replica must contain exactly the admitted value and the marker, with no local evictions, expirations or resynchronization.

#### When an eviction reaches the client

A client-side cache tracks a small key. The same connection extends a different string by one bit. This is a useful stress test because the command is tiny and the allocation can be large.

The [tracking probe](scripts/tracking_invalidation_lifecycle_gate.py) starts fresh processes and negotiates RESP3 with `HELLO 3`. In its `tracked` case, it enables tracking, allows 102,400 bytes above the initial memory counted for eviction, and chooses `volatile-random`. There is exactly one eligible victim.

| Step | What the client does | Why it matters |
|---|---|---|
| 1 | `SETEX volatile-key 10000 x`, then `GET volatile-key` | The read registers interest in the key. Its long TTL keeps natural expiry out of the way. |
| 2 | `SETBIT big-key 1600000 0` | Bit offsets start at zero. Byte 200,000 requires a 200,001-byte string, even when writing a zero. The new string has no TTL. |
| 3 | `GETBIT big-key 0`, `EXISTS volatile-key`, `PING` | The read gives the server a chance to act on memory pressure. The final reply marks the end of the observation. |

Redis 7.2.4 sends the following frames in step 3. The first is a push. It consumes no outstanding request.

```text
push     invalidate ["volatile-key"]
integer  0                             GETBIT
integer  0                             EXISTS
simple   PONG                          PING
```

Contrast that with the probe's explicit `DEL` under ample headroom. There the deleting client sees the integer reply 1, then the invalidation, then `PONG`. A client that pairs each incoming frame with the next outstanding request will misread the stream. Route push frames separately and preserve their position relative to replies.

**Observation can affect the result.** A separate case inserts `INFO` after the allocation. A memory report can refresh accounting and hide a missed check on the ordinary path. The probe keeps those runs separate and checks the change in `evicted_keys` as well as the victim, number and order of pushes. A missing eviction, a missing push and a late push have different causes.

Two implementation details explain why these are separate checks.

1. **When to measure.** The store caches a heap estimate to avoid walking every value on each request. Counting mutations alone gives the same weight to flipping one existing bit and extending a string by 200,001 bytes. `pending_string_growth` accumulates allocation growth. When the cached total plus that growth reaches the configured limit, the store measures the live heap again. The estimate triggers a measurement. It doesn't directly choose a victim.
2. **When to send.** At command admission, the runtime records how many messages are queued for the current client after eviction. `encode_eviction_pushes_before_reply` drains that prefix before the TCP reply. Messages produced later by the command itself stay in the queue, as do messages for a separate redirect connection. Moving the entire queue ahead of every reply would get the explicit deletion case wrong.

```bash
python3 -B scripts/tracking_invalidation_lifecycle_gate.py --eviction \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

Redis 7.2.4 met the expectations in all 14 pressure cases. The local executable `77178c6c` met six. It missed the eviction in the ordinary tracked case and delivered the push late in the `INFO` case. The signed executable `f6082e1a` met two, diverged in eleven and could not complete one setup. Check the per-case result before relying on client-side caching under pressure.

**Reading a trace.** The last line names an `events.jsonl` file. Each record links to one process's observations. The byte strings in `frames` are hex encoded. For example, `3a300d0a` decodes to `:0\r\n`. In the tracked case, that frame occurs twice. The first zero is the bit value. The second zero answers `EXISTS volatile-key`. A zero bit alone would also be consistent with losing the entire string, so the recorder checks that `STRLEN big-key` still returns 200,001.

With `CLIENT TRACKING ON REDIRECT`, the read replies stay on the original connection and an invalidation arrives as a Pub/Sub message on a second connection. The recorder keeps `redirect_frames` separate. Each socket has its own `PING` barrier. The order in which the observer reads those sockets tells us nothing about which client received its data first. On a single RESP3 connection the byte order does settle that question. FrankenRedis `617d6a5b` and Redis `e837dbb2` both sent the invalidation before the two zeros and passed all 58 assertions in `unit/tracking`.

#### Following an eviction to a replica

The client can receive a correctly ordered invalidation while a replica still serves the old value. To test both outcomes, `--eviction` also starts six fresh pairs. Each engine takes a turn as primary under ordinary eviction, lazy eviction and `noeviction`. The same command sequence runs during `/dsr` pre-release qualification on the staged executables.

The probe first lets a short-lived control key expire. It enables tracking only after that control completes, since polling `EXISTS` on a tracked connection registers an interest of its own. Before allocating the large string, it reads the intended victim from the replica and checks the remaining TTL. This establishes that the replica had the value and that the key was a long way from expiring.

After the pressure event, `WAIT` establishes that the replica acknowledged the primary's offset. A deletion omitted from the replication stream would leave nothing to acknowledge for that deletion. The probe therefore reads the replica directly.

| Replica observation | Ordinary or lazy eviction | `noeviction` |
|---|---|---|
| `STRLEN big-key` | 200,001 | 200,001 |
| `GET volatile-key` | Null | `x` |
| `EXISTS oom-probe` after the primary refused the write | 0 | 0 |
| Local expirations and evictions | 0 | 0 |

The primary must report one full synchronization and no resynchronization during the measurement. Otherwise a replacement snapshot could hide a missing online deletion. On FrankenRedis `3b493211` and Redis 7.2.4 `e837dbb2` (binary SHA-256 prefixes), all 28 standalone runs and six replicated runs passed. The upstream `unit/tracking` suite also passed all 58 assertions on each executable, including the order of the eviction push and read reply.

### Where memory goes after `UNLINK`

An application deletes a large set and immediately recreates the same key. Which value can the background thread free? The event loop takes ownership of the old entry out of the dictionary before replying. The [worker](crates/fr-store/src/lazyfree.rs) receives that detached value. It has no reference to the store and never looks up the name again. A client can see the replacement even while destruction of the original set is in progress. Duplicate names in one `UNLINK` count once.

| Request | How the store chooses what to defer |
|---|---|
| `UNLINK` | Estimate the work to destroy each value. Queue values whose estimated effort exceeds 64. |
| `DEL` | Destroy inline by default. With `lazyfree-lazy-user-del yes` use the same test as `UNLINK`. |
| Expiration | `lazyfree-lazy-expire yes` applies the effort test when cron, a lookup, or an immediate expiration removes a whole key. |
| Memory pressure | `lazyfree-lazy-eviction yes` applies the effort test to victims chosen by the eviction policy. An expired key encountered during the same pass follows the expiration setting. |
| `FLUSHDB` and `FLUSHALL` | An explicit `SYNC` or `ASYNC` wins. An omitted mode follows `lazyfree-lazy-user-flush`. An asynchronous job counts the keys it owns. |
| `SCRIPT FLUSH` and `FUNCTION FLUSH` | The same mode selection applies. The effort threshold is strictly greater than 64 unique scripts or registered functions. |

Effort depends on the representation. A large string can release one buffer. A hash table may need to release thousands of separately allocated fields. The [store](crates/fr-store/src/lib.rs) checks the stored encoding for sets, hashes and sorted sets. For lists it only needs to count up to the 65th quicklist node.

For streams, the current entries-per-node limit says little about an older stream. A byte limit can split a node early, trimming can leave partially filled nodes, and an operator can change the limit between writes. The store uses the first ID of each existing macro node, including nodes in a retained RDB image. With 64 or more IDs the root and leaves alone exceed the threshold. For smaller directories it sorts the IDs as 128-bit numbers and compares the first and last in each group to find their common byte prefix. Each shared path compresses to one node. The first differing byte determines the branches to count recursively. This bounds the work to 16 bytes per ID without decoding the fields. Consumer groups add a separate estimate based on group count and the first group's pending list.

The worker starts on demand. A queue of 64 jobs limits the backlog by job count. A single job can own a whole database, so its byte cost still matters. When the queue is full or the thread cannot start, the event loop drops the value inline and gives it no background completion credit. A flush can also spend time walking keys in a shared dictionary or computing an uncached memory estimate before handoff. The persistence paths retire an idle worker before checking whether a fork is safe. With a busy worker, the single-thread check directs the operation to synchronous persistence.

#### What a cache flush counts

One Lua library can register hundreds of functions. Flushing it can require far more work than dropping one cached script. Redis 7.2.4 counts registrations across all libraries for `FUNCTION FLUSH`. For `SCRIPT FLUSH` it counts distinct cached scripts. Loading the same body twice returns the same digest and adds one entry in total.

| Cache contents | Request | Background completions when the worker accepts the job |
|---|---|---:|
| 64 scripts | `SCRIPT FLUSH ASYNC` | 0 |
| 65 scripts | `SCRIPT FLUSH ASYNC` | 65 |
| One library with 65 functions | `FUNCTION FLUSH ASYNC` | 65 |
| One library with 65 functions | `FUNCTION FLUSH SYNC` | 0 |

The store keeps a running total of the payload bytes in each dictionary. It accounts for script bodies and their digest keys, library source, names, descriptions and flags. Replacing a library removes the old charge. A failed restore leaves the previous totals in place. These estimates exclude compiled Lua chunks and allocator overhead.

At flush time the event loop takes the entire dictionary and its charge in one step. A large asynchronous flush transfers both to the worker. A function flush also invalidates cached callbacks. The next client can immediately reuse the old library name with a different function body. On completion the worker subtracts the old charge without looking up the replacement.

The [lifecycle comparison](scripts/lazyfree_lifecycle_gate.py) reads the cache from a second socket, checks an invalid mode, flushes, then loads the same digest or replaces a function under its old name. It verifies the lookup again after the worker drains. A single `OK` cannot distinguish immediate removal from background destruction. Redis `e837dbb2` reported the counts above. FrankenRedis `72c3551d` and `617d6a5b` both removed the names but reported zero completions for the large asynchronous cases. The cache handoff requires verification on a matching build.

#### What an overwrite costs

Replacing a large set with a three-byte string can put the cost of destroying the set on the client's request path. Redis separates `lazyfree-lazy-server-del`, which covers values discarded while executing another command, from `lazyfree-lazy-user-del`, which controls an explicit `DEL`. With the former enabled and the latter disabled, `SET k new KEEPTTL` can leave the name and deadline intact while handing the previous set to a worker. A failed `SET k new NX` leaves the original set in place and has nothing to hand off.

The unit of work matters for commands that build intermediate sets. For example, start with a hash table containing the integers 0 through 1,023. Redis 7.2.4 uses the size of the remainder to decide which members to move during `SPOP`. The table shows the change in `lazyfreed_objects` after the queue drains with server-side lazy deletion enabled.

| Request on a fresh copy | Work performed by Redis | Completed objects |
|---|---|---:|
| `SPOP k 853` | Five times the 171 survivors exceeds 853. Pop members from the existing table. | 0 |
| `SPOP k 854` | Five times the 170 survivors fits within 854. Move the survivors into a new set and release the old table. | 1 |
| `SPOP k 1024` | Build the reply through the single-input union path, then discard both its temporary set and the source. | 2 |

The [lifecycle probe](scripts/lazyfree_lifecycle_gate.py) runs 31 operations with the two settings opposed, then reverses them. It drains previous work before sampling. For random pops it combines the reply and the surviving members and checks that every original member occurs exactly once. It also checks the reply type, stored value, deadline behavior and completion count. An independent process runs the large-request checks so a failure there still leaves a usable comparison of the 62 operations.

FrankenRedis executables `3b493211` and `5472ae1b` differed from Redis in 19 of the 62 comparisons in each mode. All 19 involved the completion count. For example, replacing the large set with `SET k x` completed one background release on Redis and zero on both executables. On `f6082e1a` the count differed in 22 cases per mode, including explicit `UNLINK`. These measurements identify binaries by SHA-256 prefix.

On `617d6a5b`, all 62 operations matched Redis `e837dbb2` in each mode. The same run exercised all four primary and replica combinations. A useful distinction is where the decision to defer destruction comes from. A primary configured to release values asynchronously on `DEL` can send an ordinary `DEL` to a replica with that setting off. Only the primary then counts a background completion. An explicit `UNLINK` of the same large set counts on both. The two paths leave the same keys visible, so comparing the keyspace alone would miss the difference.

Snapshot recovery answers a separate question. On `3b493211` and Redis `e837dbb2`, a writer replaced a 100,000-member set either directly or after `UNLINK` and immediately requested `BGSAVE`. All four fresh processes loaded exactly one key containing the replacement. Checking the snapshot alone would have missed the difference in how the servers released the old set.

#### Following a deletion across a replication link

The primary and replica can have different policies for `DEL`. To see which behavior crosses the link, enable `lazyfree-lazy-user-del` on the primary alone. Delete a large hash-table set and wait for both queues to drain. The two completion counters make the distinction visible.

| Request | Primary | Replica |
|---|---:|---:|
| `DEL k k missing` | 1 | 0 |
| `UNLINK k k missing` | 1 | 1 |

Both requests return one. The replica applies its own policy to `DEL`, while `UNLINK` asks each server to estimate the work explicitly. With the primary policy disabled, the first row becomes zero on both servers and the second stays the same.

The probe runs all four cases with Redis and FrankenRedis in each role, including same-engine pairs. It first waits until the replica holds all 1,024 members. A second client watches the key on the primary. After the replica sees the deletion, the watcher tries to write a marker in a transaction. `EXEC` must return a null array and the key must stay absent. Only then does the writer reuse the name. The replica must show the replacement without another full or partial synchronization. Checking both intermediate states prevents a later write or snapshot from concealing a missing deletion.

#### Reading the counters together

Use one persistent connection for the write and a second for observation. Record the writer's `CLIENT ID` before sending a large request. From the observer, sample `DBSIZE`, `INFO memory` and `CLIENT LIST ID <writer-id>` immediately after deletion, again after a second, and once more after the writer disconnects.

* **Key visibility** follows dictionary removal. `EXISTS` can return zero while `lazyfree_pending_objects` is positive.
* **Background work** moves from `lazyfree_pending_objects` to `lazyfreed_objects` after destruction. A small job can finish between samples. `CONFIG RESETSTAT` clears the completed counter and leaves outstanding work alone.
* **Connection memory** includes unread bytes in `qbuf` and spare input capacity in `qbuf-free`. The [TCP loop](crates/fr-server/src/main.rs) compacts buffers over 256 KiB when at most 64 KiB of unread data remains. Its idle scan can shrink buffers over 64 KiB toward 4 KiB when the tail fits and at least a second has elapsed since the last large read. Both paths preserve an incomplete next command.
* **Resident memory** also depends on the allocator and the operating system. Releasing a value can leave pages available for reuse inside the process.

Under calibrated memory accounting, pending allocations still count toward memory use. If the worker already owns enough bytes to cover the deficit, the eviction loop waits for a later pressure check. This prevents a second eviction from paying for the same allocation. On a partitioned server, `INFO memory` sums pending and completed objects across the partitions.

One useful control is to send the same 100,000 numeric arguments to `EXISTS` against an empty database. It exercises the connection without creating a set. On executable `77178c6c`, both that control and a `SADD` followed by `UNLINK` left exactly 2,097,152 bytes of spare input capacity after five seconds. In the deletion run, `used_memory` went from 791,397 bytes to 6,841,421 at peak, settled at 2,888,632, then fell to 791,044 when the writer closed. That last step explains why a test that reconnects after every command can miss the problem.

The Redis 7.2.4 `unit/lazyfree` external test passed four of four cases against Redis, four against `72c3551d`, two against `77178c6c` and one against `f6082e1a`. These four tests cover key deletion, database flush and stream metadata. Script and function caches require the separate comparison above.

On `3b493211` in strict mode, all four unmodified `unit/lazyfree` tests passed. In hardened mode the first test stopped at the 100,002-element `SADD`, before `UNLINK` ran. The [lifecycle probe](scripts/lazyfree_lifecycle_gate.py) uses 1,000 members per request so it can observe reclamation in both modes. The [batch limit](#sizing-bulk-writes-in-hardened-mode) also explains why the upstream GEO fuzz case can stop during fixture loading before it compares any search results.

#### What an expiration leaves behind

Suppose database 2 contains `counter = 41`. A client runs `PEXPIRE counter 0` followed by `INCR counter`. The replies are both `1`. The first command removes the old value and the second creates a fresh counter. A replay that loses the deletion would produce `42`. A replay that reverses the order would leave the key missing.

The [command rewriter](crates/fr-command/src/lib.rs) turns a future relative timeout into an absolute `PEXPIREAT` deadline so transport delay cannot extend the key's lifetime. When a primary removes the key immediately, the journal and replication stream carry `DEL counter` by default or `UNLINK counter` with `lazyfree-lazy-expire yes`. Even a small integer freed inline gets the configured verb. The receiver decides how much work to defer locally. The [runtime](crates/fr-runtime/src/lib.rs) keeps the deletion in the selected database and preserves its position inside a script's atomic group.

| What removed the key | Key event | Counter | Latency events that can qualify |
|---|---|---|---|
| An active scan found a passed deadline | `expired` | `expired_keys` | `expire-del` for that deletion and `expire-cycle` for the full scan |
| A lookup found a passed deadline | `expired` | `expired_keys` | `expire-del` |
| A client requested immediate deletion with `PEXPIRE key 0` | `del` | No increase in `expired_keys` | The command itself can qualify |
| The eviction policy chose a live key | `evicted` | `evicted_keys` | `eviction-del` |

#### Reading expiration latency

`INFO stats` and `LATENCY` answer different questions. The runtime sums active cycle durations in microseconds and reports whole milliseconds as `expire_cycle_cpu_milliseconds`. Forty cycles of 500 µs contribute 20 ms to that counter. With `latency-monitor-threshold 20`, none of those individual cycles produces a sample. Conversely, one 25 ms scan can produce an `expire-cycle` sample even when every individual deletion took under a millisecond. When a worker takes the value, the event loop measures the handoff. Background destruction can finish later.

`LATENCY HISTORY expire-cycle` keeps the worst qualifying duration in each sampled second, up to 160 entries. Quiet seconds consume no entries. `LATENCY GRAPH expire-cycle` draws that window. The fourth field of each `LATENCY LATEST` row retains the maximum since the event was reset, so it can exceed every value visible in the graph. `LATENCY RESET EXPIRE-CYCLE` clears the history and its peak. `CONFIG RESETSTAT` clears the cumulative time. A successful in-process dataset reload carries the monitor, its threshold and pending background jobs across the swap.

To distinguish active expiration from a lookup, enable key events on an isolated server with `CONFIG SET notify-keyspace-events Exg`. Subscribe to `__keyevent@0__:expired` and `__keyevent@0__:del` on one connection **before** setting the deadline on another. Wait for the message without reading the key. An `EXISTS` loop can collect the key itself. The [active expiration check](scripts/active_expire_reaping_gate.py) uses a separate control of 50 persistent keys alongside 200 expiring keys.

Cardinality alone predicts little about deletion time. [CompactStrSet](crates/fr-store/src/packed_set.rs) stores member bytes in an arena with integer offsets and an open-addressed index. Dropping the set can release a handful of buffers even when `OBJECT ENCODING` reports `hashtable`. In one run on executable `77178c6c`, a million-member integer set emitted `expired` but produced no 20 ms cycle sample. A 1.5-million-member sorted set on the same executable produced 32 ms samples for both the deletion and the cycle. These observations explain how to interpret an empty graph. The pinned Redis 7.2.4 Tcl assertion still requires the million-member set itself to produce an `expire-cycle` sample.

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

Cross-client delivery walks the subscriber set, pushes one `PubSubMessage::{Message,PMessage,SMessage}` envelope per subscriber into the outbox, and the event loop drains the outbox into each client's `write_buf` (encoding it as `*3\r\n$7\r\nmessage\r\n$<n>\r\n<channel>\r\n$<m>\r\n<payload>\r\n`) before the next `FileDispatch` phase flushes the buffers. The same loop owns the subscriber set and the client outboxes.

### Why a single-threaded mio loop (and not `tokio` / a thread pool)?

Operators ask about this choice often. Three reasons:

1. **Determinism.** Redis's behavior model is "one logical thread, commands execute atomically in arrival order." Multi-threading the data path means giving up that model; Dragonfly and KeyDB both had to invent per-shard sharding or per-connection serialization to recover something like it. FrankenRedis preserves the original semantics by inheriting the original design.
2. **Latency predictability.** One loop owns the live dictionary, so commands can read and write it without a store-wide mutex. Large commands, scheduling delays and inline destruction can still make other clients wait. The measurements in the Performance section describe specific workloads.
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

### Two commands split across reads

Append a 24-byte `GET hello` to the 35-byte request above. Suppose the last four bytes arrive later. The escapes here stand for actual carriage return and line feed bytes.

```text
first 55 bytes  *3\r\n$3\r\nSET\r\n$5\r\nhello\r\n$5\r\nworld\r\n*2\r\n$3\r\nGET\r\n$5\r\nhel
last   4 bytes  lo\r\n
```

| Input available | Complete command | Bytes consumed | Bytes still needed | Reply bytes |
|---|---|---:|---:|---|
| First 55 bytes | `SET hello world` | 35 | 4 for the pending GET | `+OK\r\n` |
| Remaining 20 bytes plus 4 more | `GET hello` | 24 | 0 | `$5\r\nworld\r\n` |

The parser reports how many bytes belong to a complete frame. The caller advances by that amount and keeps the incomplete suffix. Discarding all 55 bytes loses the next command. Replaying all 55 runs the first command twice, which is particularly visible with `INCR`. A client reading both replies from one socket read has the same bookkeeping problem in reverse.

**Lengths count bytes.** The value in `$4\r\na\r\nb\r\n` is the four bytes `61 0d 0a 62`. The middle CRLF is data. Storing that value gives `STRLEN` of 4 and `GET` returns the embedded line break intact. Splitting a TCP stream on newlines would corrupt it.

To follow this in the code, start with `parse_command_args_borrowed_into` in [fr-protocol](crates/fr-protocol/src/lib.rs) and its callers in [fr-server](crates/fr-server/src/main.rs). A borrowed argument can point into the receive buffer while the handler runs. A key that outlives that read needs storage of its own. This is the boundary between avoiding a temporary argument copy and retaining data in the keyspace.

Command fixtures in [fr-conformance](crates/fr-conformance/fixtures) describe arguments and expected replies. A split read also involves socket buffering and scheduling. The [pipeline checks](scripts/large_pipeline_drain_gate.py) exercise the TCP server with a long pipeline, a large value and a mixed sequence.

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

The recording and regression scripts look in `target/release-perf/`. The standalone client can target a server that speaks RESP2. The scripts start their own servers and reset their databases between workloads, so use a dedicated host and an unused port.

```bash
sbh check --need 20G || exit 1
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 \
  --profile release-perf -p fr-server -p fr-bench -p fr-fec
./target/release-perf/fr-bench --help
```

With these binaries already present, `--skip-build` on either shell script reuses them. Recording also requires a built Redis 7.2.4 executable at `legacy_redis_code/redis/src/redis-server`. The gate requires `fr-fec` and the reference files with their envelopes and repair symbols. Both scripts default to hardened mode. Select strict mode with `FRANKENREDIS_MODE=strict` for recording and `--mode strict` for the gate.

### Build the conformance harness

```bash
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build -j 2 --release -p fr-conformance --bins
./target/release/live_oracle_diff command "$PWD/crates/fr-conformance/fixtures/core_strings.json" 127.0.0.1 6390
```

The second command requires the [disposable reference server](#running-alongside-vendored-redis-for-differential-validation). An absolute fixture path works even when the binary was compiled on a worker with a different checkout path. For a build alone, stop after the first command.

### Workspace check / lint / test

Use the [validation commands](#validation-commands). Formatting uses the remote `--job` option because the formatter runs without compiling the project. A remote refusal leaves that check outstanding. Keep local fallback disabled. For a clean overlay include `legacy_redis_code/redis/src/commands` explicitly as described in [AGENTS.md](AGENTS.md).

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

Try a RESP2 or RESP3 client such as `redis-cli`, `iredis`, `hiredis`, `lettuce`, `node-redis`, `go-redis` or `redis-py`. Start with a simple read and write, then test the features your client enables during connection setup.

```bash
redis-cli -p 6379
redis-cli -p 6379 --pipe < commands.txt
redis-cli -p 6379 monitor      # streaming MONITOR
redis-cli -p 6379 latency doctor
redis-cli -p 6379 acl whoami
```

#### Trying a transaction and a binary import

The client treats interactive input and `--pipe` input differently. In a transaction, `MULTI`, the queued commands and `EXEC` all need the same connection. The following example uses a disposable, empty database. The last two replies are both `11`. A separate client can then read the committed value.

```bash
redis-cli -p 6379 -e --raw <<'COMMANDS'
SET counter 10
MULTI
INCR counter
GET counter
EXEC
COMMANDS
redis-cli -p 6379 -3 GET counter
```

For `--pipe`, the contents of `commands.txt` above must be RESP frames. A bulk string's byte count lets a value contain both a zero byte and a CRLF pair. This example sends a five-byte value, waits for both replies and reads the stored bytes back without the client's usual newline.

```bash
printf '*3\r\n$3\r\nSET\r\n$4\r\nblob\r\n$5\r\na\x00\r\nb\r\n*2\r\n$3\r\nGET\r\n$4\r\nblob\r\n' |
  redis-cli -p 6379 --pipe --pipe-timeout 4
redis-cli -p 6379 --raw -D '' GET blob | od -An -tx1
# 61 00 0d 0a 62
```

The client reports `errors: 0, replies: 2` for this input. It sends its own final `ECHO` to recognize the end of the replies. Use this method for a finite batch of ordinary commands. A blocking request can delay the marker, and a connection that suppresses replies can hide it altogether.

The [client smoke test](scripts/redis_cli_smoke_test.sh) starts its own server in a private directory and checks its process ID before writing. It exercises these requests with Redis 7.2.4's client, checks a RESP3 map, and verifies that `-e` returns an error for an invalid increment without altering the list. It requires Bash, Python 3 and `timeout` or `gtimeout`. Supply the executable paths explicitly to select a build.

```bash
bash scripts/redis_cli_smoke_test.sh --mode strict \
  --bin ./target/release/frankenredis --redis-cli ./legacy_redis_code/redis/src/redis-cli
```

---

## Configuration

FrankenRedis reads `--config <path>` in Redis configuration syntax. CLI overrides are available for supported settings. Check the effective values after startup, especially before depending on persistence or transport settings. Acceptance of an option alone says little about what the process is serving.

The following configuration is for a private test directory. Start with an empty directory, replace the example password and choose a writable `dir`. Keep comments on their own lines. The parser can treat trailing text as extra arguments to a directive.

```conf
# ---- Network ----
bind            127.0.0.1
port            6379
tcp-backlog     511

# ---- Auth + ACL ----
# (Compatibility mode itself is a CLI flag: `--mode strict|hardened`,
#  defaulting to strict — no config-file key for it.)
requirepass     "change-me"
# Or load a separately protected users file
# aclfile       /etc/frankenredis/users.acl

# ---- Persistence ----
appendonly      yes
# appendfsync accepts always, everysec or no
appendfsync     everysec
dir             ./
dbfilename      dump.rdb

# Background snapshot triggers (Redis style: <seconds> <changes>)
save            3600 1
save            300 100
save            60  10000

# ---- Memory ----
maxmemory       4gb
# Choose noeviction, allkeys-lru, allkeys-lfu, allkeys-random,
# volatile-lru, volatile-lfu, volatile-ttl or volatile-random
maxmemory-policy allkeys-lru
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

The three `save` lines describe alternative triggers. For example, 100 changes in 300 seconds can justify a snapshot even when the 3,600-second interval has not elapsed. **Check `CONFIG GET save` after startup.** With this exact file and a port override, Redis 7.2.4 and `77178c6c` reported `3600 1 300 100 60 10000`. The signed `f6082e1a` reported only `60 10000`. A successful manual `SAVE` on all three did not reveal the scheduling difference.

### Reading the effective configuration

Use an authenticated connection when `requirepass` is set. `CONFIG GET` reports the server's view. `CONFIG REWRITE` can write back to the file passed via `--config`. Make a copy before testing rewrite and restart. Query both spellings when a client relies on an alias such as `slave-read-only` and `replica-read-only`.

| Probe on a fresh instance | Redis 7.2.4 | Signed `f6082e1a` | Local `77178c6c` |
|---|---|---|---|
| Number of name/value pairs in `CONFIG GET *` | 195 | 196 | 197 |
| `CONFIG GET *fec*` | Empty | `rdb-fec` | `rdb-fec`, `aof-fec-segment-bytes` |
| `CONFIG GET rdb-fec` | Empty | `no` | `no` |
| `CONFIG GET aof-fec-segment-bytes` | Empty | Empty | `4194304` (4 MiB) |

Use an exact lookup when checking a FrankenRedis extension. A wildcard enumerates visible names, which can differ from the settings accepted by name. In a shell, quote patterns such as `'*fec*'` to prevent filename expansion. For durability, verify the files, their generation records and a cold restart as well as the configuration value.

In the [runtime source](crates/fr-runtime/src/lib.rs), `CONFIG_STATIC_HIDDEN_PARAMS` holds the two FEC settings for literal lookup. The server reads their live values for an exact match and omits the names from a pattern scan. This lets a management client request an extension explicitly while tools that enumerate the Redis configuration see the ordinary settings.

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
  --enable-hash-field-ttl {no|yes}    Expose HEXPIRE, HTTL and HPERSIST at boot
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
  --<config-key> <value>              Supported config directive applied at startup
                                      (e.g. --maxmemory-policy allkeys-lru)
  --help, -h                          Show help
```

---

## Command surface

The default server reports 241 via `COMMAND COUNT`. The boot-only `--enable-hash-field-ttl yes` option adds field expiration commands such as `HEXPIRE`, `HTTL` and `HPERSIST`. The default is `no`.

The table groups related operations for lookup. Some rows expand a single command into subcommands or repeat a command under a related topic. To count the top-level names once, use the groups from `COMMAND DOCS`. Redis 7.2.4 and both tested FrankenRedis binaries returned the same distribution.

| Group | Names | Group | Names | Group | Names | Group | Names |
|---|---:|---|---:|---|---:|---|---:|
| Sorted set | 35 | Generic | 29 | Server | 29 | List | 22 |
| String | 22 | Set | 17 | Hash | 16 | Stream | 15 |
| Geo | 10 | Pub/Sub | 9 | Scripting | 8 | Connection | 8 |
| Bitmap | 7 | HyperLogLog | 5 | Transactions | 5 | Cluster | 4 |

For example, the connection group includes `CLIENT` once. `COMMAND INFO CLIENT` describes its 18 subcommands. The existence of a descriptor establishes that the command is discoverable. Test the replies, effects and ordering your client actually uses.

| Family | Count | Highlights |
|---|---|---|
| Strings | 22 | GET, SET (`EX`/`PX`/`EXAT`/`PXAT`/`KEEPTTL`/`NX`/`XX`/`GET`), SETEX, PSETEX, SETNX, APPEND, GETRANGE, SETRANGE, INCR, DECR, INCRBY, DECRBY, INCRBYFLOAT, GETEX, GETDEL, GETSET, MSET, MSETNX, MGET, LCS, SUBSTR, STRLEN |
| Hashes | 16 | HSET, HGET, HGETALL, HMGET, HMSET, HDEL, HINCRBY, HINCRBYFLOAT, HSCAN, HRANDFIELD (`COUNT`/`WITHVALUES`), HSETNX, HVALS, HKEYS, HLEN, HEXISTS, HSTRLEN |
| Lists | 22 | LPUSH, RPUSH, LPUSHX, RPUSHX, LPOP/RPOP (`COUNT`), LRANGE, LTRIM, LINDEX, LINSERT, LLEN, LREM, LSET, LPOS (`RANK`/`COUNT`/`MAXLEN`), LMOVE, RPOPLPUSH, LMPOP, BLPOP, BRPOP, BLMOVE, BLMPOP, BRPOPLPUSH |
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
| Client | 18 | CLIENT SETNAME / GETNAME / ID / LIST / INFO / KILL / PAUSE / UNPAUSE / UNBLOCK / TRACKING / TRACKINGINFO / CACHING / GETREDIR / NO-EVICT / NO-TOUCH / SETINFO / REPLY / HELP |
| Cluster | 20+ | CLUSTER INFO / MYID / SLOTS / SHARDS / NODES / KEYSLOT / RESET / ADDSLOTS / DELSLOTS / FLUSHSLOTS / FAILOVER / REPLICATE / REPLICAS / MEET / FORGET / SET-CONFIG-EPOCH / BUMPEPOCH / SAVECONFIG / LINKS / MYSHARDID / COUNTKEYSINSLOT / GETKEYSINSLOT / COUNT-FAILURE-REPORTS / ADDSLOTSRANGE / DELSLOTSRANGE / SETSLOT (live binary cluster bus gossip, PFAIL/FAIL quorum failover, manual FAILOVER [FORCE\|TAKEOVER], 60s FORGET ban, cross-node PUBLISH/SPUBLISH, MOVED/ASK routing and live slot migration) |
| Connection | 8 | AUTH, HELLO, PING, ECHO, SELECT, QUIT, CLIENT, RESET |
| ACL | 13 | ACL CAT / DELUSER / DRYRUN / GENPASS / GETUSER / HELP / LIST / LOAD / LOG / SAVE / SETUSER / USERS / WHOAMI |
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

### How to tell whether clients made progress during a save

`BGSAVE` returning successfully tells the client that the server accepted the request. The job might already be over when the next command arrives. The [whole-system test](scripts/rc2_whole_system_qualification.py) records the relevant `INFO persistence` flag on both sides of actual work. For a save it reads `rdb_bgsave_in_progress`. For a rewrite it reads `aof_rewrite_in_progress`.

Each job gets a fresh counter starting at zero. One connection pipelines 128 increments while another issues a `GET`. The read can legitimately return any value from 0 to 128. Once the first batch drains, the reader increments the counter and must receive 129. That write gives this connection its own replication offset for `WAIT 1 1000` while the writer sends another 128 increments. The test checks **every integer reply in sequence**. It then waits separately on the writer and reads **257** from the replica. The promoted replica must still have that value after the primary exits.

Stage 3 records ten attempts per job type. A job that finishes before the second observation stays in `persistence_samples` and contributes zero to `persistence_overlap_counts`. Both job types need a complete observed window. Every attempt must advance the job counter once, finish with status `ok`, and meet the 50 ms `GET` and 250 ms interactive `WAIT` limits. The timestamps use a monotonic clock in nanoseconds. They describe the client calls inside the server's reported busy interval. They cannot establish how much CPU time the child received or whether a replica has synced those bytes to disk.

### RDB v11

- Optional LZF compression for strings longer than 20 bytes when the encoded result is smaller.
- Opcodes: `AUX` (0xFA), `SELECTDB` (0xFE), `RESIZEDB` (0xFB), `EXPIRETIME_MS` (0xFC), `EOF` (0xFF).
- CRC64 footer using the Redis polynomial.
- Encoder selects a compact upstream type tag per value shape (listpack/intset/hashtable/skiplist/quicklist).
- The [object type table](#rdb-v11-byte-layout-walked) distinguishes the three upstream stream layouts, legacy containers and private extensions.
- Check the RDB version and object types before importing. A field deadline uses a private object type. A function library can parse differently even with a valid checksum.

### Exporting a live database and checking the entire file

Use the [RDB exporter](scripts/export_rdb.py) to take a point-in-time copy from a running node without shell access to its data directory. The server may need to produce a full snapshot, so allow for that work on a busy primary. The file covers the logical databases served by that node. A cluster with multiple primaries needs separate copies and a plan for writes that cross the capture times.

The command requires Python 3.11 or later on a Unix host and `redis-check-rdb` from Redis 7.2.4. The default transport uses `redis-cli --rdb` from the same release over plain TCP to `127.0.0.1:6379`. Keep plaintext on a trusted local connection or inside a protected tunnel. The exporter looks in `legacy_redis_code/redis/src` and then on `PATH`. Use `--redis-cli` and `--redis-check-rdb` to select explicit paths. For a named ACL user, set `REDISCLI_AUTH` in the client environment and pass `--user`.

```bash
snapshot=$(python3 -B scripts/export_rdb.py --port 6379 --output-dir ./orders-snapshot) || exit 1
printf '%s\n' "$snapshot"
digest=$(printf '%s\n' "$snapshot" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sha256"])')
python3 -B scripts/export_rdb.py --verify ./orders-snapshot/dump.rdb --sha256 "$digest"
```

Choose a fresh directory under an existing, trusted parent. An existing destination stops the export before any download. The exporter creates a private directory and writes `download.part` with owner-only permissions. Redis can send a length or an end marker. Using a named file lets `redis-cli` strip the marker in the second case. The exporter flushes the file to disk, checks it, renames it to `dump.rdb` within the same directory and syncs the directory entries. A failed transfer or validation can leave a partial file for inspection. Use a new directory for the next attempt.

Three checks answer different questions.

| Check | What it establishes |
|---|---|
| RDB structure and CRC64 | The Redis reader can parse the objects and confirms the embedded checksum. A disabled checksum fails this check. |
| Final byte offset | The checksum ends at the physical end of the file. The stock checker accepted a 409-byte input containing two complete snapshots after reading only the first 254 bytes. The exporter rejects that input. |
| SHA-256 | A later `--verify` can compare every byte with the digest saved at export. Keep the expected digest independently of the copy you intend to verify. |

The JSON result gives the path, size in bytes, RDB version, `keys_read` and SHA-256. A deadline stored in an RDB is absolute. A key counted during verification can already be expired when the server starts. The file also omits writes made after the snapshot, the append-only tail, server configuration and local recovery sidecars. Keep the original persistence files through a tested cutover. Private object types such as hash-field deadlines require a compatible reader and can fail the Redis 7.2.4 check.

#### Taking a snapshot through a TLS frontend

Suppose a tunnel delivers traffic to a TLS frontend at `127.0.0.1:6380` and the certificate names `cache.example.org`. Use the local address for the connection and the certificate name for verification. Supply `REDISCLI_AUTH` through the backup job's environment. Keep the backup identity separate from a monitoring account. The grants `+replconf +sync` let this client fetch **all databases on the node**, even with no key patterns granted.

```bash
python3 -B scripts/export_rdb.py --host 127.0.0.1 --port 6380 \
  --tls --server-name cache.example.org --cacert ./ca.pem \
  --user backup --output-dir ./orders-tls
```

The exporter and [status client](#read-only-status-for-operators) share a [Python TLS client context](https://docs.python.org/3/library/ssl.html#ssl.PROTOCOL_TLS_CLIENT). They check the certificate chain and the name before sending Redis credentials. The default name is `--host`. Omitting `--cacert` uses system trust roots. For mutual TLS add `--cert ./client.pem --key ./client.key` together and supply `FR_TLS_KEY_PASSWORD` for an encrypted private key. Neither client prompts for a passphrase or retries in plaintext. Keep the backend isolated and protect the completed backup and any partial file as plaintext data.

With `--tls` the exporter opens the replication connection itself, so a build of `redis-cli` without TLS support works for the local examples. After authentication it advertises `REPLCONF capa eof`, requests `REPLCONF rdb-only 1` and sends `SYNC`. A snapshot-only connection gives the reader a definite stopping point before any subsequent writes. The result includes `server_name`, `tls_version` and `framing`.

| `framing` | How the reader finds the last byte |
|---|---|
| `length` | Copy exactly the announced byte count in chunks of at most 64 KiB. A replication bulk ends with the last data byte, without a trailing RESP line break. |
| `eof` | The server announces a 40-byte delimiter before streaming. Keep the last 39 bytes between reads so a delimiter split across two reads can still match. Write the payload and exclude the delimiter. |

Both paths require the frontend to forward the server's disconnect. A missing delimiter, short read, extra byte or timeout stops publication. The same offline checks then apply to the bytes on disk. A successful handshake alone says nothing about whether the database can be read after a restart.

To rehearse the transfer on disposable data, run the [live client test](scripts/test_live_pair.py) with `openssl` available to create temporary certificates. Two writers, three transports (plaintext, TLS and mutual TLS) and two readers give twelve cold starts on separate copies. The binary value includes 192 KiB of deterministic, hard-to-compress bytes so each transfer spans multiple buffers. The test compares binary bytes and an absolute expiration time, checks the same key name in DB 0 and DB 3, acknowledges a pending stream entry exactly once and commits a transaction after restart. It also checks that a wrong digest, damaged checksum, incomplete transfer, extra bytes or reused destination cannot produce a successful result.

```bash
python3 -B scripts/test_live_pair.py --client-only \
  --bin ./target/release/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

### Checking a function library through two cold starts

A library can load from a client and still fail when the server reads it from a snapshot. To separate those paths, the [migration comparison](scripts/published_binary_persistence_gate.py) asks Redis 7.2.4 to save two libraries in separate databases on disk. They differ in the spelling of the name on the first line. One uses `#!lua name=foo` and the other uses `#!lua name="foo"`. Both register `foo` and return the integer `7`.

For each spelling, Redis and the strict and hardened FrankenRedis readers receive **private copies of the same bytes**. This matters because a reader may reorganize a legacy AOF when opening it. Saving independently for each reader can also produce different snapshots even when the keys match.

| Files at first boot | What the reader must recover |
|---|---|
| `dump.rdb` | Original key and callable function, with no tail marker |
| Single `appendonly.aof` | The same RDB preamble followed by a RESP `SET` that creates the tail marker |
| Multipart AOF | A manifest ordering the RDB base before an incremental file containing the same `SET` |

At each boot the probe compares the original source bytes from `FUNCTION LIST LIBRARYNAME foo WITHCODE` and the result of `FCALL foo 0`. Checking both catches a stale callable and a loader that silently rewrites the library header. On the first boot it selects database 3 and increments a counter. The snapshot case explicitly saves. The AOF cases rely on the append path. After a graceful shutdown a fresh process must recover the library, the original key, the expected tail state and the counter value `1`.

Two negative controls isolate different failure causes. One stores invalid function metadata under a valid CRC64. The other flips one checksum bit in a valid library snapshot. A rejection must happen before readiness. The probe checks the files left by the failed loader and preserves its diagnostics. Redis can move a legacy AOF into a manifest directory before rejecting it. The comparison checks that exact move only on Redis.

The [prebuilt upgrade instructions](scripts/README.md#prebuilt-release-restart-and-upgrade-gate) cover a separate question, whether data written by a different FrankenRedis executable survives an upgrade and another restart. Compare executable hashes as well as version strings. Two builds can share a version number.

### Moving a hash with field deadlines

Suppose a hash contains a short-lived token and a durable account label. Checking only the current values after a migration can leave the token valid indefinitely. On a disposable FrankenRedis instance started with `--enable-hash-field-ttl yes`, try these commands in order.

```text
> HSET h f v keep stable
(integer) 2
> HEXPIRE h 3600 FIELDS 1 f
1) (integer) 1
> HTTL h FIELDS 2 f keep
1) (integer) 3600
2) (integer) -1
> PTTL h
(integer) -1
```

The first field's remaining seconds decrease as time passes. The second field is persistent. The enclosing key also has no deadline. `HPERSIST h FIELDS 1 f` removes the field deadline and leaves both values intact.

The snapshot encoder in [fr-persist](crates/fr-persist/src/lib.rs) can represent all three lifetimes. The ordinary key deadline, when present, precedes the object. Private type 100 stores an RDB length for the field count, then one record per field.

```text
RDB string for field | RDB string for value | 8-byte little-endian deadline
f                    | v                    | absolute Unix milliseconds
keep                 | stable               | ff ff ff ff ff ff ff ff
```

An absolute deadline keeps time spent offline from being added back on restart. The all-ones value marks a persistent field. A hash can change its serialized representation without changing any field names or values. This is why a cached object must be checked after `HEXPIRE` and again after `HPERSIST`.

The [transfer probe](scripts/dump_restore_differ.py) runs two complementary checks. Both commands start disposable servers using the executables you specify.

```bash
python3 -B scripts/dump_restore_differ.py \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server

python3 -B scripts/dump_restore_differ.py --field-ttl \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

| What the probe compares | What happened with `77178c6c` and `f6082e1a` |
|---|---|
| Ordinary values transferred in both directions with Redis 7.2.4 | All 14 keys matched in each direction. The stream check compares entries and length. It doesn't establish consumer group recovery. |
| A hash with a binary field name, dumped once before setting its TTL | Both executables kept emitting the same ordinary type-16 payload after `HEXPIRE`. |
| The independently saved type-100 hash | Both loaded the live deadline on restart. With the command flag off, `HGET` could still read the live value and `HTTL` was hidden. |
| Per-key transfer and replay of the resulting `RESTORE` | `RESTORE`, `MIGRATE COPY` and restart from the destination AOF all showed a persistent field. The deadline was already missing from the source DUMP. |
| Redis 7.2.4 given the private object with a valid checksum and `REPLACE` | Redis returned `ERR Bad data format` and retained the destination's original value. |

The second probe obtains a reference object from a checksummed one-key SAVE file. It removes the encoded key name and constructs the DUMP version and checksum around the remaining type and body. This catches a writer and reader that agree with each other while both silently discard the same metadata. **Keep the original snapshot until the destination passes the field checks.**

In the source, `encode_hash_with_ttls_body` serves both the snapshot writer and the per-key exporter. The decoder returns the number of bytes it consumed. A snapshot reader needs that length to find the next key. The private RESTORE path instead requires the body to end exactly at the version footer. It checks for duplicate fields before replacing the destination.

The [round-trip test](crates/fr-runtime/tests/dump_restore_roundtrip.rs) uses a controlled clock. A nine-second field and a one-second field are created at 100 ms. Restoring at 3,100 ms should give `HTTL` results of 6 for the first, -2 for the elapsed field and -1 for a third persistent field. During historical replay, a later `HPERSIST` record may cancel an earlier deadline. Applying today's clock in the middle of that history could remove a field before its cancellation is read.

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

An empty slot can be reassigned with `CLUSTER SETSLOT <slot> NODE <node-id>` on each primary. A source that still holds keys in the slot refuses the handoff. Successful changes are saved automatically, and blocked key requests on the previous owner wake with the appropriate redirect. To retain an empty primary after moving its final slot, set `CONFIG SET cluster-allow-replica-migration no` on the source. Before relying on automatic conversion, [test the final slot](#following-the-last-slot-and-its-replicas) on the intended build.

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

The live mio Cluster Bus listens on `port + 10000` or `cluster-port`. Keep that port private. `CLUSTER MEET` starts gossip. Peers exchange epochs and slot bitmaps, evaluate quorum failures and elect replicas. To change a replica's primary, issue `CLUSTER REPLICATE <node-id>` on that replica, then verify the assignment on all peers. Save the original node ID for rollback. A successful manual assignment establishes that the replica can follow the chosen primary. Automatic migration also requires the replicas to agree on which one should move.

The [six-node TCP tests](crates/fr-server/tests/tcp_e2e_test.rs) exercise live processes. Of the 10,000 [simulation seeds](crates/fr-conformance/tests/dst_simulation.rs), 100 use full wire transport and 16,384 slots. The remainder use reduced topologies with 300 slots. A simulated restart retains state. Test an actual restart and final-slot movement before resharding.

#### Following the last slot and its replicas

Two operations can look identical in `CLUSTER SLOTS`. A primary can give up its last slot and remain an empty primary, or become a replica of the receiving node. Check `ROLE`, `CLUSTER NODES` and `INFO replication` on the old owner. A `MOVED` reply establishes where a client should retry. It cannot tell you whether the old owner is receiving writes.

**How Redis 7.2.4 chooses a donor.** A primary with slots that loses its last working replica can attract a replacement. Each replica uses its own view of the cluster to find the primaries with the largest number of working replicas. Among replicas of those primaries, the lowest node ID breaks the tie. The donor needs at least two working replicas. The `cluster-migration-barrier` also limits how many can leave. With two healthy replicas, a barrier of one allows one to move and a barrier of two keeps both. A suspected failure (`PFAIL`) reduces the donor's safety margin before the cluster confirms a failure (`FAIL`).

The [Redis cluster code](https://github.com/redis/redis/blob/d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7/src/cluster.c#L4381-L4466) waits for more than five seconds of observed orphan status before a move. Start the clock when the node recognizes the loss. Detection and replication add time on either side of that interval. Different nodes can learn of a failure at different times. The chosen replica changes its upstream while the primary keeps its slots. An election instead promotes a replica and assigns a configuration epoch to settle competing ownership claims.

**Why check the data twice.** The old and new primary can have unrelated replication histories with identical byte offsets. A reconnect to a different history needs a full synchronization. A snapshot can produce a correct initial read even when the live stream never starts. The probe checks a key present before the handoff, writes a second value after it, and checks that the replica left behind still receives its original primary's writes. It also checks `ROLE`, shard ID, the parent's epoch and the redirect for a key outside the new shard.

The [migration probe](scripts/cluster_admin_parity_gate.py) starts isolated loopback clusters with separate configuration files and data directories. Allow about three minutes on a local Linux host. A failing case exits nonzero. Without `--migration`, the same program runs the 62 standalone command checks and 42 memory comparisons used in the `/dsr` live suite. Each memory case checks both the encoding and byte count. The standalone run checks the exact disabled-cluster errors. Only the multi-node run exercises live slot ownership and migration.

```bash
python3 -B scripts/cluster_admin_parity_gate.py --migration \
  --bin ./target/release-perf/frankenredis \
  --redis-bin ./legacy_redis_code/redis/src/redis-server
```

| Case | What the probe establishes |
|---|---|
| `final` | A owns slot 0. A populated slot refuses reassignment. Once empty, it moves to B. A follows B and receives both the snapshot and a subsequent write. |
| `final-off` | With automatic migration disabled, A remains an empty primary. The redirect to B survives a restart. |
| `chain` | D initially follows A. When A follows B, D must also follow B directly. Each node must agree on the slot owner and both parents. |
| `orphan` | B has two replicas. C loses its only replica. The lower-ID replica of B moves to C and replaces its dataset. The other replica continues receiving writes from B. |
| `orphan-rejoin` | B has three replicas. The one with the lowest node ID goes offline before C loses its only replica. Both healthy siblings stay with B. The returning replica attaches to B, then moves to C. |
| `orphan-off`, `orphan-barrier`, `orphan-lone` | After a confirmed failure, the probe observes the donor for eight seconds. Disabling migration, requiring two replicas to remain, or having only one replica even with a zero barrier prevents a move. |

The rejoin case separates two decisions. Redis counts working replicas to rank potential donors, then compares the IDs of **all attached replicas** of the leading donors. Failure changes the count while the failed replica's ID can still win the tie. Both healthy siblings would leave enough coverage for B. Neither substitutes for the missing sibling.

The eighth node in `orphan-rejoin` keeps A covered so C is the only possible destination. This matters when reproducing a migration. Redis can mark a primary as eligible when it receives its first slot if other primaries already have replicas. A restart can load the same relationships in a different order from a rewritten `nodes.conf`. In a seven-node run with A uncovered, the returning replica chose A and its sibling moved to C. Record the parents of **every** replica when diagnosing an unexpected move.

**Before a planned restart**, compare the parent IDs on every node with the records in the former owner's `nodes.conf`. In one Redis 7.2.4 run, D already reported B as its primary while A still recorded D as a replica of A. Restarting A immediately failed because the saved topology contained a replica chain. The probe waits up to 12 seconds for agreement and then restarts the process. That check covers a settled handoff. An interruption mid-transfer remains a separate recovery risk.

The Redis 7.2.4 executable `e837dbb2` passed all eight scenarios. Historical binary `3b493211` passed the four controls and failed final-slot/`orphan`/`orphan-rejoin`, whereas subsequent builds (e.g. `72c3551d` and current `main` `98894cde`) passed all eight scenarios live via `scripts/cluster_admin_parity_gate.py --migration`. Verify the executable intended for deployment with the same command. Replication is asynchronous, so seeing a value after a successful handoff gives no guarantee that every acknowledged write survives a partition.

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

Check `SENTINEL GET-MASTER-ADDR-BY-NAME mymaster` on every peer. The local binary loaded the monitor. The signed release reported no such primary, even when the primary was running. A runtime `SENTINEL MONITOR` worked on both builds. Verify `SENTINEL CKQUORUM mymaster` after peer discovery and again after restart. A prior local three-peer quorum-two failover passed. The [failover exercise](#following-an-acknowledged-write-through-failover) checks split votes and cold restarts separately.

### What a Sentinel majority tells you

Consider three monitors watching one primary. The configured quorum controls how many
monitors must agree that the primary is down. Electing a failover leader also requires
votes from a majority of the known monitors, including the local one. Two votes make
a majority of three even when the configured quorum is one. Taking two monitors
offline leaves a single observer that can detect a failure but cannot authorize a promotion.

| Known monitors | Reachable (including self) | Configured quorum | What `CKQUORUM` should report |
|---|---|---|---|
| 3 | 3 | 4 | `NOQUORUM` because the configured quorum exceeds the group size |
| 3 | 1 | 1 | `NOQUORUM` because the observer lacks a majority |
| 3 | 1 | 2 | `NOQUORUM` for both reasons |
| 3 | 2 | 2 | Enough participants to attempt an election |

The local executable with SHA-256 prefix `77178c6c` reports three usable monitors
ten seconds after two stop in the quorum-one case. Redis 7.2.4 reports one.
Check this case on the binary you intend to run. A successful promotion alone
cannot establish that the monitor count is accurate.

The [operator status command](#checking-whether-sentinel-can-authorize-failover)
can check both thresholds while the primary is still available. On a three-monitor
loopback deployment, Redis 7.2.4 `e837dbb2` and FrankenRedis `617d6a5b` and
`72c3551d` each reported one usable monitor after two stopped. With quorum one,
only majority authorization failed. Raising the configured quorum to two made
both tests fail. The primary continued serving requests throughout this probe.

Peer health and election votes need separate clocks. A monitor should probe its
peers even while the primary is healthy. The first unanswered `PING` starts the timeout.
Retries leave that start time in place. A peer marked subjectively down stays in
the voter set, so losing contact cannot shrink the majority needed to elect a leader.
On a shared connection, probes and `IS-MASTER-DOWN-BY-ADDR` requests require
matching replies in send order. A `PONG` says the peer can answer. A vote names a
candidate and an epoch. Saving the epoch before replying prevents a restarted
monitor from voting twice even if it no longer remembers the candidate.

### Following an acknowledged write through failover

Run the [Sentinel differential test](scripts/sentinel_differ.py) as an unprivileged
user on a host that can execute scripts in its temporary directory. Both binaries
must already exist. The test starts its own loopback processes on ephemeral ports.

```bash
python3 scripts/sentinel_differ.py \
  --bin target/release-perf/frankenredis \
  --redis-bin legacy_redis_code/redis/src/redis-server \
  --topology
```

Without `--topology` the test compares command replies and RESP2/RESP3 types. With
it, each engine runs a manual failover and a separate three-monitor election.
The test records the primary's offset after `SET`, calls `WAIT` on the same connection,
then checks the only replica's offset and reads the value there. With several
replicas a count of one would leave the identity of the acknowledging replica unknown.

During the outage, the test stops two monitors, confirms the surviving monitor
sees the primary down and watches for premature promotion. It restores the peers,
interrupts the elected leader before promotion, and restarts it from its saved
configuration. The next election must use a later epoch. After all monitors agree
on the promoted replica, the test checks the value again. It brings up an empty
server at the old primary's address, checks that it follows the new primary and
rejects direct writes, then verifies a second acknowledged write in the reverse direction.

#### Distinguishing a durable vote from a successful switch

The three monitors first vote for three different candidates in epoch 9.
Each must refuse a second choice for that epoch. The first election must advance
past 9, and the election after the leader interruption must advance again. For
the final leader, count distinct voters whose notifications name both the
winning identity and the winning epoch. A retried notification from the same
monitor contributes one vote. Two different choices from one voter in the
same epoch fail the exercise.

After the switch, all three monitors stop. Each restarts alone from its own
`sentinel.conf` while the other two remain offline. This prevents a live peer
from teaching a restarted monitor the answer before the first observation.
Each process must recover its identity, the promoted address, configuration
epoch, configured quorum and the identities and ports of both other voters.
Every observed voter for the winner receives two more vote requests, one for
the preceding epoch and one for the winning epoch. Both replies must withhold
a fresh vote and retain the saved epoch. Look for `winning-votes` and three
`cold-monitor` records per engine in the run log.

The pre-release command runs both scenarios on the staged binaries and saves
`sentinel.log` alongside `live.log`. Check the `below-quorum` observation, compare
the election epochs on either side of the interruption, then follow the former
primary's `READONLY` reply and the `rejoined` event. A successful role change alone
cannot tell you whether the last acknowledged value survived.

The event log pairs process IDs and monitor identities with monotonic timestamps,
votes, offsets and script arguments. Notification and client reconfiguration hooks
exercise success, permanent failure, retry and timeout. A read-only configuration
directory tests whether a failed `FLUSHCONFIG` leaves the prior file intact.
These scenarios cover parts of Redis 7.2.4's Sentinel base, manual failover and
`CKQUORUM` tests. The upstream `runtest-sentinel` suite and the external-server
Tcl suite have separate results.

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

### Which requests wait during a write pause?

During a planned handoff, the distinction between an invalid write and a valid write waiting for permission to proceed affects both client timeouts and `INFO clients`. The following experiment uses independent connections, an empty database and a user named `viewer` with permission to read `FOO` but no permission to increment it.

On an isolated server, the control connection issues `CLIENT PAUSE 30000 WRITE`. Three other connections each send one command. Using separate connections prevents a queued request from hiding the reply behind it.

| Request during the pause | Redis 7.2.4 before unpause | Signed and local builds before unpause |
|---|---|---|
| An authorized writer sends `SET FOO` with the value missing | Wrong number of arguments | Waiting |
| The authenticated viewer sends `INCR FOO` | `NOPERM` | Waiting |
| An authorized writer sends `INCR FOO` | Waiting | Waiting |
| Control connection checks `blocked_clients` | 1 | 3 |
| Control connection reads `GET FOO` | Missing | Missing |

After `CLIENT UNPAUSE`, the permitted increment returns 1 and all three servers agree on the final value. Both FrankenRedis builds also deliver the two delayed errors. A test that checks only the key afterward would miss the difference.

The ordering question spans [the TCP command handler](crates/fr-server/src/main.rs) and [runtime policy](crates/fr-runtime/src/lib.rs). A server deciding which requests to park needs the command identity, arity and the current user's permissions. A rejected request still needs ordinary error handling, including transaction state and ACL logging. For an operator, a high blocked-client count during a pause can therefore include clients whose writes will never execute.

`can_postpone_client_command` separates this eligibility check from dispatch. The TCP loop checks whether a pause applies before doing the extra work. It also distinguishes a replica connection from an ordinary client, so an acknowledgment can advance replication while application writes are paused. That distinction lets an operator check progress before handing off a primary.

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
    command "$PWD/crates/fr-conformance/fixtures/core_zset.json" 127.0.0.1 6390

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

#### Diagnosing a stop in the external suite

The full run uses one Tcl client. If a test raises an exception, later units may never start. In a failed report, `last_completed_unit` comes from the last numbered completion. `unfinished_unit` comes from a `Testing` line with no matching completion. `first_error_unit` identifies the first unit that printed an assertion error. These can be three different units. An exception can also leave `error_count` at zero.

To compare the two earliest known blockers, supply a built Redis 7.2.4 tree, Tcl, both server executables and a fresh output directory. Both servers run on loopback. Each invocation gets its own port and data directory.

```bash
python3 scripts/upstream_redis_tcl_full.py \
  --upstream legacy_redis_code/redis \
  --redis-bin legacy_redis_code/redis/src/redis-server \
  --fr target/release-perf/frankenredis \
  --diagnose-pair /tmp/redis-tcl-pair --timeout 120

jq -r '.results[] | [.unit, .engine, .status, .passed_assertion_count,
  .error_count, .responsive_after, .log] | @tsv' /tmp/redis-tcl-pair/diagnostics.json
```

The default comparison runs four invocations. Both engines get exactly the same named assertions from the pinned tree. Redis's `--only` filter applies to nested tests too, so the expiry probe selects the graph assertion as well as its parent.

| What the log shows | What to investigate |
|---|---|
| `unit/type/set` stops at `get_child_pid 0` on both engines | The test starts a background save and needs to find its child process. The external Tcl server descriptor contains a host, port, client and configuration. It lacks the PID used by the managed-server helper. The exception interrupts the test before it checks rehashing and sampling. |
| `unit/latency-monitor` completes with an assertion error | Redis's test creates a million-member set, sets a 50 ms expiry and checks `LATENCY LATEST`. Inspect the event name. A slow command used to build the set says nothing about whether an individual active expiry cycle crossed the 20 ms threshold. The nested graph test runs only if the parent reaches it. |
| `timeout` with `responsive_after` true | The Tcl client exceeded its time budget while the original server could still answer `PING` and identify itself through `INFO server`. Read the last successful assertion and the partial transcript. |
| `ignored_only` | Upstream completed the unit without exercising an assertion. For example, `unit/pubsubshard` has two upstream ignores in external mode. |

For whole units, add `--diagnostic-unit unit/geo --diagnostic-unit unit/functions` to the command and use another fresh directory. This selects those units in place of the named probes. Each result records the executable and source hashes, arguments, elapsed time, assertion errors, Tcl exit status and server status before and after teardown. Paths to the raw Tcl logs are relative to `diagnostics.json`. The runner continues after a failed case. Exit 0 means every requested run passed, 1 means completed runs had assertion failures, and 2 means at least one result was incomplete, inconclusive or had an infrastructure failure.

Paired runs, `--unit-isolate` and `--tags` are diagnostic tools. Their output paths must be fresh. Only the complete unfiltered sequential run can qualify a release.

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

#### When the same command has two correct replies

Take an empty `jobs` list and run `BLMOVE jobs running LEFT RIGHT 0.05`. On a normal connection the server registers a waiter. If no job arrives before the deadline, Redis 7.2.4 sends a null **array** in RESP2. Queue that command inside `MULTI` and call `EXEC`. The transaction cannot wait for another client, so the move returns a null **bulk string** inside the transaction's result array. `BRPOPLPUSH` follows the same rules.

| What the client observes | RESP2 bytes | RESP3 bytes |
|---|---|---|
| Deadline expires, or `CLIENT UNBLOCK id TIMEOUT` releases the waiter | `*-1\r\n` | `_\r\n` |
| `EXEC` returns one empty move | `*1\r\n$-1\r\n` | `*1\r\n_\r\n` |
| A producer pushes `v` before the deadline | `$1\r\nv\r\n` | `$1\r\nv\r\n` |

Many client libraries decode both RESP2 nulls to the same host value. The [blocking comparisons](scripts/blocking_fairness_gate.py) keep the wire bytes. For a FIFO test a second connection reads `CLIENT LIST ID` and waits for each client's blocked flag before registering the next waiter. A single push must satisfy the oldest waiter. The probe checks the destination list, unblocks the remaining clients and checks that no waiter leaks into the next case. This separates service order from the order in which the test process happens to read its sockets.

Durability barriers use a different completion path. With no replicas and append-only persistence disabled, `WAIT 1 75` times out with the integer `0`. `WAITAOF 0 1 75` returns two counts, `[0, 0]`. The probe issues a write on the same connection as the barrier so the server uses that writer's offset. A pipelined `PING` checks that the count arrives before `PONG`.

#### Why a watched transaction aborts

Suppose one client watches a key containing `1`. A second client stores `2` before the first queues a write of `3`. The first client still sees `QUEUED`. At `EXEC` it receives a null array, and a third connection reads `2`. This tells the caller to reread the current state before retrying. An unchanged watch commits, as does a write after an explicit `UNWATCH`.

Expiration can invalidate a watch without a second writer. The [transaction probe](scripts/blocking_differ.py) verifies the value while the watch is live, lets its deadline pass and queues a read. An extra lookup after the deadline could delete the key lazily and conceal a missing check at `EXEC`. The probe therefore leaves the key alone until the transaction runs.

The live runner requires the 36 named blocking and transaction comparisons as well as the 185 fixture, timeout and fairness comparisons. For each list move it also sends the move and `PING` together. A server that lets `PONG` overtake a timeout could send both correct replies to the wrong requests. The reader checks the bytes in sequence even when they arrive in a single socket read.

On `617d6a5b` both groups matched Redis `e837dbb2`. On signed v0.3.0 `f6082e1a` the groups reported two and thirteen differences respectively. Both groups exercise the same blocked-move behavior, so those counts overlap.

#### Following a fixture across process boundaries

Three suites need more than a single request and reply. Their dedicated probes run alongside the single-connection matrix. The counts below describe different observations and overlap with the Rust tests.

| Input | Live experiment | What the result establishes |
|---|---|---|
| [119 blocking cases](crates/fr-conformance/fixtures/core_blocking.json) | Replay the original arguments in order. For the 28 empty results, also run a separate wait on the wire. | The fixture's immediate result, the waiter's completion and the contents of the affected keys can each be checked independently. |
| [23 AOF streams](crates/fr-conformance/fixtures/persist_replay.json) | [Start a new process per stream](scripts/aof_appendonly_cli_restart_gate.py) with a multipart manifest, the original records and a distinct final control key. | Finding the control key in the selected database proves the loader reached the tail even when every application key should be absent. Compare terminal values and the dataset digest. The Rust suite checks intermediate deadlines with a simulated clock. |
| [8 handshake traces](crates/fr-conformance/fixtures/fr_p2c_006_replication_handshake.json) | [Exercise the three online sessions](scripts/replication_cross_compat_gate.py) through `FULLRESYNC`, the length-prefixed RDB and the first online `SELECT` and `SET`. | The probe covers authentication and repeated `REPLCONF`. Five other traces describe invalid transitions inside the replica, such as receiving a PSYNC reply before sending a request. The Rust state-machine test covers all eight traces. |

The replication probe also runs a mixed pair in both directions. After the initial snapshot and online writes, it disconnects the replica and increments a counter in database 3. A second full snapshot could conceal a broken backlog, so the full-sync count must stay fixed while the partial-sync count increases. A final increment and `WAIT` on the same writer fence the read. The replica must return `5` in database 3 and an absent key in database 0. A lost or duplicated increment leaves a visible difference that repeating a `SET` could hide.

To reproduce the live comparisons with two existing binaries, run from the repository root.

```bash
fr=target/release-perf/frankenredis
rd=legacy_redis_code/redis/src/redis-server
bash scripts/dsr_quality_gates.sh --verify-live-only "$fr" "$rd"

# Run the focused blocking and WATCH transaction checks separately.
python3 -B scripts/blocking_differ.py --bin "$fr" --redis-bin "$rd"
```

The runner starts isolated loopback servers, checks their process IDs and verifies the executable hashes. It rejects missing cases, duplicate IDs and stale binary selections. The hashes identify what actually ran. Connecting a binary to a source revision also requires its build record.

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

### Read-only status for operators

[`scripts/fr_status.py`](scripts/fr_status.py) turns one server's replies into a JSON line for a terminal, a supervisor or a dashboard. It runs outside the server, uses the Python standard library and the adjacent `_respread.py` module, and opens no listening socket. Run it from the checkout with Python 3.10 or later. For a local trial, start the server in a separate terminal with `./target/release-perf/frankenredis --bind 127.0.0.1 --port 6380`.

```bash
python3 -B scripts/fr_status.py --port 6380
python3 -B scripts/fr_status.py --port 6380 --expect-replicas 1 --watch 2 --count 5
```

The second command treats a primary with no connected replica as degraded. Without a declared minimum, a healthy standalone primary and a primary that has lost its only replica can look identical. Check the replica itself for `primary_link_down`. Check Sentinel separately for its view of the primary. A Sentinel down report alone tells you neither that a quorum voted nor which writes reached a promoted replica.

Use an ACL account with `-@all +info` and no key or channel grants. Add `+cluster|info` on a cluster node. `--user` reads the password from `FR_STATUS_PASSWORD`. Without `--user`, the client skips authentication and ignores that environment variable. The default connection carries plaintext, including the authentication exchange. Use loopback or a trusted local tunnel for this example.

```bash
# Supply FR_STATUS_PASSWORD through the process environment.
python3 -B scripts/fr_status.py --host 127.0.0.1 --port 6380 --user observer \
  --timeout 2 --max-age 15 --watch 5
```

For a TLS frontend, keep `--host` numeric and supply the DNS name on the certificate separately. The [backup example](#taking-a-snapshot-through-a-tls-frontend) describes the shared trust and client certificate options.

```bash
python3 -B scripts/fr_status.py --host 127.0.0.1 --port 6380 --user observer \
  --tls --server-name cache.example.org --cacert ./ca.pem --timeout 2
```

The two-second budget covers connection, handshake and commands together. A certificate mismatch yields `unknown` with reason `tls_verification_failed`. A stalled handshake yields `timeout`. A successful login followed by an ACL refusal of `INFO` yields `restricted`. All three produce empty metrics and exit code 2 for a single poll. A watcher reads the certificate files at startup, so restart it after rotating a client certificate or CA bundle.

Each poll opens a fresh connection, optionally authenticates and requests selected `INFO` sections in one command. A cluster node also receives `CLUSTER INFO`. The client never enumerates keys or retrieves logs. It selects typed fields and omits process identifiers, node addresses, monitored names, credentials, paths and raw errors. The ACL grant itself covers other `INFO` sections too. Protect the account accordingly.

| Field in `fr_status_v1` | Source and interpretation |
|---|---|
| `sampled_ms`, `expires_ms`, `duration_ms` | Client Unix milliseconds at poll start and expiry, plus elapsed time on the monotonic clock. |
| `advertised_version`, `mode`, `role` | Redis protocol compatibility version from the 7.2 series and the reported topology. Identify the actual build separately. |
| `metrics.used_bytes`, `rss_bytes`, `max_bytes`, `memory_used_pct` | Reported memory and resident bytes. The percentage is `100 × used_memory / maxmemory` when both are positive. A zero limit disables this comparison. The percentage is a pressure indicator, not an eviction prediction. |
| `evicted_keys_total`, `commands_per_s`, `get_p99_us`, `set_p99_us` | Current server counters, instantaneous rate and server histogram percentiles in microseconds. A restart or statistics reset can lower a counter. The client never subtracts across samples. |
| `lazyfree_pending_objects`, `lazyfreed_objects` | Objects waiting for background destruction and completed objects since the last counter reset. A batch can account for many objects. |
| `cached_scripts`, `functions`, `libraries` | Live registrations in `INFO memory`. A library may register multiple functions. Detached entries no longer count as live. |
| `offset_bytes`, `backlog_bytes`, `backlog_capacity_bytes` | The node's replication offset, retained history length and configured capacity in bytes. Compare offsets only within one replication history. |
| `max_ack_age_s`, `primary_io_age_s` | Largest reported time since an online replica acknowledged the primary, and seconds since upstream I/O on a replica. Neither measures end-to-end write delay. |
| `monitored_primaries`, `primaries_down`, `tilt`, `queued_scripts` | Local Sentinel counts and tilt flag. Both subjective and objective down reports contribute to the down count. |
| `min_usable_sentinels`, `quorums_unreachable`, `majorities_unreachable` | With `--check-quorum`, the smallest usable voter count across monitored primaries and the number of primaries failing each threshold. One primary can contribute to both counts. |
| `cluster_state`, `assigned_slots` | The contacted node's view of cluster health and assigned slots. |
| `ledger_enabled`, `ledger_last_write_status` | With `--check-ledger`, whether a file is configured and the outcome of the last nonempty write attempt to that destination. |
| `ledger_write_failures`, `ledger_unflushed`, `ledger_dropped_unwritten` | With `--check-ledger`, failed attempts, pending events and events evicted before writing. Without that option the failure count is null. |
| `recovery_outcome` | Unavailable from these replies. Inspect the recovery proof separately. A successful background save cannot establish that a repair succeeded. |

Use `state` and `reasons` together. A fresh complete observation with no detected fault is `healthy` (exit 0). A reported problem such as a failed save, memory at its configured limit, a broken replication link, a syncing replica, Sentinel tilt or failed cluster is `degraded` (exit 1). Denied access, a timeout, lost contact, unsupported versions or missing required measurements produce `unknown` (exit 2). The last sample determines the exit code. Optional or inapplicable measurements can be null or absent. Never substitute zero for them.

For stored rows, require the expected schema and `sampled_ms <= now_ms < expires_ms` before displaying a state. The module's `state_at(sample, now_ms)` performs this check. Expire the display even if the poller stops. The default lifetime is 15 seconds. Each poll shares a two-second deadline across connection, authentication and reads. Each bulk reply is capped at 256 KiB. Use a numeric address to avoid resolver waits. Watch mode sleeps at least one second between polls. Consecutive unknown results double the delay up to 60 seconds or the configured interval, whichever is greater. The next valid observation restores the original interval.

#### Checking whether Sentinel can authorize failover

A reachable primary can have no way to replace it automatically. For example,
one Sentinel watching a healthy primary with quorum two can report `status=ok`
and `NOQUORUM` at the same time. To detect that exposure before an outage,
give the observer `+info` and `+sentinel|ckquorum` on the Sentinel endpoint.
Set `FR_STATUS_PASSWORD` through the process environment. The example uses
loopback. The same [TLS and client certificate options](#taking-a-snapshot-through-a-tls-frontend)
apply when connecting through a frontend.

```bash
python3 -B scripts/fr_status.py --host 127.0.0.1 --port 26379 \
  --user observer --check-quorum --timeout 2
```

The client discovers the monitored names in `INFO`, sends one `SENTINEL CKQUORUM`
per primary over the same connection and returns aggregate counts. Names stay
out of the JSON. The whole poll shares one deadline. Without `--check-quorum`,
an INFO-only account can inspect primary health without the extra requests.

| Three known voters, primary up | Result with `--check-quorum` |
|---|---|
| Three usable, quorum two | `healthy` |
| Three usable, quorum four | `degraded` with `sentinel_no_quorum` |
| One usable, quorum one | `degraded` with `sentinel_no_majority` |
| One usable, quorum two | `degraded` with both reasons |

The configured quorum controls agreement on a failure. The majority threshold
is `floor(known voters / 2) + 1`. The client checks that the usable count and
majority result agree with the voter count in `INFO`. If membership changes and
the two replies conflict, the result is `unknown` with `inconsistent_quorum`.
Denied access, an ordinary data server at the given address, a missing group
or an incomplete round of replies also prevents a healthy verdict. When the
primary goes down as well, `primary_down` can appear alongside either quorum
reason. An affirmative result describes the contacted monitor's view at poll
time. It cannot guarantee that an eligible replica has the latest write.

#### Testing collection through a restart

```bash
python3 -B scripts/test_fr_status.py --bin ./target/release-perf/frankenredis
```

This test starts isolated loopback servers. A separate administrative connection seeds the data and changes permissions. A monitor on the test primary checks which commands the observer actually sends. The test samples replication offsets on either side of a poll so that progress between reads does not look like a measurement error. It stops a replica, rejoins it, then stops the primary and waits for both the replica and Sentinel to report the loss.

One watch process spans the primary restart. Its first three failed samples request delays of 1, 2 and 4 seconds. The first successful sample restores the one-second interval. The test also checks an unassigned cluster node and the same node after it owns all 16,384 slots. Each JSON line on standard output contains a redacted sample, independent reference fields where available, SHA-256 digests and the expected state at expiry. Standard error carries test progress. These checks cover observation and reconnection. They do not prove Sentinel election safety or data durability.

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

The writer batches recorded events in the loop. Rows use `fr_threat_ledger_v1` with timestamps, reason codes, actions and digests. The in-memory window holds at most 10,000 events. A failed open leaves pending events available to the next flush. A long outage can evict unwritten rows. In an embedded runtime, inspect `threat_ledger_write_failures()` and `evidence().dropped_unwritten()` separately. A partial file write followed by a retry can also leave a duplicate or incomplete line.

#### Checking the ledger writer

The server can keep answering `PING` while the ledger file is unwritable. Ask the same process about its writer with an account that can run `INFO`.

```bash
redis-cli -p 6380 INFO frankenredis
python3 -B scripts/fr_status.py --port 6380 --check-ledger
```

The [runtime](crates/fr-runtime/src/lib.rs) emits the `FrankenRedis` section only when explicitly named. Bare `INFO`, `INFO DEFAULT`, `INFO ALL` and `INFO EVERYTHING` keep their ordinary section lists. The poller adds the section to its existing request. Reading it never opens a file, retries an append or returns event text, credentials, paths or operating system errors.

| Observation | State when the other checks pass | Interpretation |
|---|---|---|
| Section unavailable or incomplete | `unknown` | The server cannot supply this check. Redis 7.2.4 and FrankenRedis `72c3551d` return no such section. |
| File disabled | `degraded` | Memory-only recording is valid, but the caller explicitly requires a file writer. |
| Enabled with last status `none` | `unknown` | No nonempty write has tested the current destination. |
| Last status `err` | `degraded` | The writer failed. Check the destination and pending count. |
| Last status `ok` and no lost events | `healthy` | The last append and flush succeeded. This does not certify durability after power loss. |
| Last status `ok` with lost events | `degraded` | The writer recovered, but earlier events left the memory window before they could be written. |

Failed attempts and lost events count different things. If the same event fails to append three times and succeeds on the fourth attempt, the failure counter stays at three, the pending count falls to zero and the lost count stays at zero. Changing the configured destination resets the last result to `none`. The cumulative counters survive that change for the lifetime of the runtime.

The [operator test](scripts/test_fr_status.py) points the writer at a directory and generates a denied write under a one-byte memory limit. It restores the memory limit, redirects the writer to a regular file and checks that the file contains the pending event exactly once. An independent observer uses only `INFO` throughout the sequence. This test exercises an open failure. A partial write has different retry semantics.

#### Checking a parser incident

Use a protected writable directory and an isolated, password-protected test instance. Send an unauthenticated `GET` before and after the test to check that the writer is running. Between the two requests, send `*1\r\n!invalid\r\n` on each of three fresh connections. The escapes stand for actual CR and LF bytes. Wait for the second authentication event before counting rows.

| What to inspect | How to interpret it |
|---|---|
| `auth.noauth_gate_violation` | Two control events establish that the ledger accepted writes on both sides of the test. |
| `protocol_parse_failure` | Expect one event per terminal rejection. A partial frame waiting for another read and a peer closing mid-upload do not establish malformed input. |
| `input_digest` | A buffered rejection records `prefix:<length>:<digest>` over at most 64 bytes through the first newline. Several failures can have the same header. A streamed request whose header has already been consumed records `unavailable:streamed`. |
| `output_digest` | A buffered error fingerprints the response. A malformed direct upload can close the socket without a reply, recorded as `no-reply`. |
| `state_digest_before` and `state_digest_after` | A parser rejection cannot modify a key. When the incremental store digest is stale, the parser records `unavailable` to avoid scanning the database on the error path. For a slow write, check the reply and the dirty count as well. |
| `replay_cmd` | Run the named regression with synthetic inputs. An empty field means the runtime has no mapped scenario for that reason. |

The 64-bit FNV-1a fingerprints help correlate events. They provide no authentication or guarantee of uniqueness. Keep the file private. The [buffered TCP test](crates/fr-server/tests/tcp_e2e_test.rs) checks the replies around the rejection and looks for raw test markers in the file. The [direct-read tests](crates/fr-server/src/main.rs) distinguish a bad bulk terminator from EOF.

In this three-connection probe, executables `77178c6c` and `f6082e1a` each returned three protocol errors in both strict and hardened modes. All four runs wrote both authentication controls and zero parser rows. Verify the expected rows and socket behavior on the exact build you deploy.

#### Following a rejection through a writer outage

The [TCP audit](scripts/frame_rejection_audit_gate.py) runs six combinations of mode and file configuration. In each process it exercises the three malformed requests above, a pipelined error after a successful `AUTH` and `PING`, and an invalid negative bulk length. The pipeline ends with a `SET` whose key must stay absent. An independent authenticated connection writes and reads another key. This verifies that a terminal error stops the offending connection while other clients can still make progress.

| File configuration | Strict mode | Hardened mode |
|---|---|---|
| Default | No file | 5 parser events and 2 authentication controls |
| Explicit path | 5 parser events and 2 authentication controls | 5 parser events and 2 authentication controls |
| Disabled | No file | No file |

For example, the bytes `*1\r\n` produce `prefix:4:e53b16c744d67f93` even if the invalid bytes that follow differ. The audit checks increasing packet IDs, the first framing line, the fingerprint of the actual error reply and the replay target for each rejection. For a pipelined error it excludes the earlier successful replies. The final file is read after the server stops so a late duplicate or truncated line fails the check.

In a separate process the writer initially points at a directory. After one rejection the test redirects it to a regular file and waits for that event **before sending another request**. The second rejection uses a different array length and error. The file must contain the original row unchanged, followed by the second row exactly once. A successful write of only the second row would hide a lost retry.

Set `FR_BIN` and `REDIS_BIN` to the two executable paths and supply their expected SHA-256 digests. Choose a writable parent directory in `RUN_DIR`. The optional work directory must be new and retains synthetic events for inspection.

```bash
python3 -B scripts/frame_rejection_audit_gate.py --self-test
python3 -B scripts/frame_rejection_audit_gate.py \
  --bin "$FR_BIN" --fr-sha256 "$FR_SHA256" \
  --redis-bin "$REDIS_BIN" --redis-sha256 "$REDIS_SHA256" \
  --work-dir "${RUN_DIR:?}/parser" --log-jsonl "$RUN_DIR/parser/results.jsonl"
```

The eight scenarios passed on FrankenRedis `617d6a5b` and `72c3551d`. The Redis 7.2.4 comparison in this audit covers the strict reply and connection behavior for a 2,048-argument array. The file checks exercise FrankenRedis alone. These runs establish the retry behavior after an open failure. They do not measure throughput under sustained rejection or establish power-loss durability.

#### Why a client must check both the reply and the key

A different probe sends a 256 KiB bulk value in two writes and varies the last two bytes. With `\r\n`, every tested server acknowledged the write and stored the key. With only `\r`, every server waited and the key remained absent until the client sent `\n`. Replacing the terminator with `xx` produced the following results in both FrankenRedis modes.

| Executable | `SET` with a malformed terminator | `HSET` with a malformed terminator |
|---|---|---|
| Redis 7.2.4 `e837dbb2` | `+OK` and key present | `:1` and key present |
| FrankenRedis `77178c6c` | Closed without a reply, key absent | Closed without a reply, key absent |
| FrankenRedis `f6082e1a` | Closed without a reply, key absent | `:1` and key present |

Read the first reply immediately. Check `EXISTS` from another connection before retrying. Waiting for EOF on a connection that stays open after a successful write can look like a timeout even when the operation has already taken effect.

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

The [client implementation](crates/fr-bench/src/main.rs) separates workload preparation, timed requests and report generation. Use the same workload, pipeline depth, data size, keyspace, client count and host conditions when comparing two runs.

### What `fr-bench` measures

`fr-bench` is a TCP load generator written specifically for FrankenRedis but speaking standard RESP2, so it works against any Redis-compatible server. For each workload it:

1. Opens `--clients` TCP connections (default: 50) and authenticates if needed.
2. Pre-fills the keyspace where the workload requires it (e.g. `LPOP` needs lists populated).
3. Divides `--requests` total operations (default 100,000) among connections. Worker threads multiplex their sockets with `mio`. Each connection can complete its batches independently.
4. Records a latency sample for each validated reply in a `Histogram<u64>`. The elapsed time uses a monotonic clock and includes client work as described below.
5. At the end, computes `p50`, `p95`, `p99`, `p999`, `max`, `mean`, `samples`, plus `ops_per_sec = requests / total_time_sec`, `bytes_sent`, and `bytes_received`.

`--json-out` produces `fr_bench_report/v2`. The capture scripts retain that report inside a normalized `frankenredis_baseline/v1` document. Use these spellings with `--workload`.

| Workload | Shape |
|---|---|
| `set`   | `SET key value` with a 3-byte payload (configurable via `--datasize`) |
| `get`   | `GET key` (after pre-fill) |
| `incr`  | `INCR key` |
| `lpush` | `LPUSH key value` |
| `lpop`  | `LPOP key` after seeding each list with `ceil(requests / keyspace) + pipeline` elements |
| `hset`  | `HSET key field value` |
| `hget`  | `HGET key field` (after pre-fill) |
| `xadd-maxlen` | `XADD key MAXLEN ~ 1000 * field value` stream append + trim |
| `integer-get` | `GET` against integer values prefilled with `INCRBY` |
| `mixed` | `GET` or `SET` selected by `--read-percent` (default 50) |
| `zrange-withscores` | `ZRANGE key 0 -1 WITHSCORES` over a 64-member sorted set |
| `lrange` | `LRANGE key 0 -1` over a 64-element list |
| `hgetall` | `HGETALL key` over a 64-field hash |
| `smembers` | `SMEMBERS key` over a 64-member set |
| `dump` | `DUMP key` serializes a 64-member sorted set with integer scores |

### Pipelining

`--pipeline N` groups up to N commands on each connection. At depth 16 with 50 clients, up to 800 requests can be outstanding together. A connection refills when it has received all replies to its current batch. The last batch can be shorter.

The worker takes one `Instant` before building the batch. Each request carries that start time. When the client parses and validates a reply, it records the elapsed microseconds for that particular request. For example, four replies completed at 90, 110, 125 and 160 µs contribute **four samples**. Dividing 160 by four gives 40 µs, a throughput calculation that describes none of the observed latencies.

This distinction explains why a deeper pipeline can improve throughput while increasing p99. The sample includes command preparation, socket and server queuing, execution, transfer, parsing and validation. Compare it with server-side measurements such as [SLOWLOG](#slowlog-and-latency) before attributing a slow request to the data structure.

### Why HdrHistogram

Mean and median latency can hide a slow tail. Workers accumulate counts in bounded histograms with three significant digits, then merge those counts before computing percentiles. Averaging the workers' p99 values could give a quiet worker as much influence as a busy one. The standard request path clamps samples to 1 through 60,000,000 µs, so a maximum at the ceiling deserves investigation.

With multiple `--trials`, the standard report sorts trials by throughput and selects the middle trial (the upper middle for an even count). Its latency distribution and byte totals come from that same trial. The throughput samples and bootstrap interval are separate fields. Check `client_cpu_pct` when available and record the client thread count. A load generator running out of CPU can make two servers appear to have the same limit.

### Reading a live comparison

The [SLO runner](scripts/rc2_slo_and_rebaseline.py) starts its own strict-mode server and a Redis 7.2.4 oracle. It checks the running executables, verifies the server PID on the connection used for each database reset, and checks that the database is empty. The receipt includes the benchmark executable's own digest. Each run writes a fresh file. Use `--json-out` to name it explicitly.

```bash
# Inspect command mix, expiration, AOF and replication without the 18-cell matrix.
python3 -B scripts/rc2_slo_and_rebaseline.py --skip-matrix

# Collect a paired matrix on a quiet Linux host.
python3 -B scripts/rc2_slo_and_rebaseline.py --paired --trials 5 --seed 724
```

The first command is useful when a specific budget looks suspect. For example, a no-TTL p95 of 624 µs and a TTL p95 of 792 µs imply `100 × (792 − 624) / 624 = 26.92%` overhead. That exceeds the 8% budget even if the competitor took longer. The AOF comparison likewise uses the server's own no-AOF measurement. The command mix keeps depths 1 and 16 separate. The 150,000 ops/s check uses depth 16. The 1.5 ms p95 limit applies at both depths.

Each cell in the paired matrix fixes a workload and pipeline depth. After one warm-up per engine the runner shuffles three adjacent pairs. Two compare an engine with itself using separate invocations. The third compares the two engines. It repeats the six invocations in reverse order, so an engine that ran first also runs last. Five blocks cost **62 invocations per cell**, including the warm-ups. Each measured invocation runs a single trial. The order and samples are retained even when a control fails.

The runner resamples whole mirrored blocks 20,000 times and computes median log ratios, then converts the results back to ratios. A control median outside `[0.98, 1.02]` invalidates the comparison. The uncertainty band around 1 extends twice as far as the most distant endpoint of either control's 95% interval. If the comparison interval touches the band, the direction is undecidable. The intervals describe individual cells. A geometric mean across cells carries no simultaneous confidence guarantee. See the [benchmark methodology](docs/BENCH_METHODOLOGY.md) for the controls and profiling requirements.

**A successful diagnostic exit means the report was written.** Check `budgets`, `out_of_band_cells` and both CPU snapshots before interpreting a number. The server CPU percentage spans the benchmark subprocess, including startup. `peak_rss_kib` comes from Linux `VmHWM` and covers that server's lifetime. The memory comparison uses the sample after the depth-16 command mix, before the TTL and matrix workloads. A missing historical reference leaves the memory and p99 comparisons unmeasured.

For budget enforcement, supply the approved executable digests, a qualifying historical paired report and a whole-system receipt for the same server and oracle. Use separate files for input and output.

```bash
python3 -B scripts/rc2_slo_and_rebaseline.py --enforce \
  --fr-sha256 "$FR_SHA256" --redis-sha256 "$REDIS_SHA256" --bench-sha256 "$BENCH_SHA256" \
  --reference "$PAIRED_REFERENCE" --qualification "$WHOLE_SYSTEM_REPORT"
```

Enforcement checks Stage 3 overlap, both control medians in every cell, the original CPU set and a 20% per-CPU quietness ceiling at both ends. The reference must match the worker, CPU affinity, thread and trial counts, mode, load generator and oracle. Peak memory and the median of the per-trial p99 values for each workload may increase by at most 10%. Invalid inputs or failed limits produce a nonzero exit. These checks cover performance budgets. The historical regression gate below and full release qualification have their own results.

### The regression gate

`./scripts/benchmark_gate.sh` runs fresh `fr-bench` captures, compares them to the checked-in baselines, and exits non-zero if any workload regresses past the configured thresholds:

```bash
FR_BENCH_THROUGHPUT_DROP_PCT=10 FR_BENCH_P99_REGRESSION_PCT=20 \
  ./scripts/benchmark_gate.sh --baseline-prefix frankenredis_v0.1.0
```

The example allows a 10% throughput drop and a 20% p99 increase. The defaults are 15% and 10% respectively. Set `FR_BENCH_BASELINE_RSS_KB` to a positive reference peak in KiB to enforce a memory budget as well. Without that reference the gate records Linux `VmHWM` for inspection. The default allowed increase is 10% via `FR_BENCH_RSS_REGRESSION_PCT`.

| Question | Tool | Result |
|---|---|---|
| How do two disposable servers handle the same inputs? | [record_baselines.sh](scripts/record_baselines.sh) | Five captures per engine. SET, GET, mixed and INCR at depth 1, plus SET at depth 16. The FrankenRedis filenames include the server's SHA-256. |
| Does a candidate stay inside the historical budgets? | [benchmark_gate.sh](scripts/benchmark_gate.sh) | Four depth-1 workloads. The gate verifies each reference with `fr-fec verify-gate` before using it. |
| Where did a particular delta come from? | [compare_baselines.py](scripts/compare_baselines.py) | Per-metric reference, candidate, absolute difference and percentage difference. Positive throughput means faster. Positive latency means slower. |

Use an explicit baseline prefix for repeatable comparisons. Without one, the gate chooses the newest matching file by modification time for each workload. Recording straight into `baselines/` can therefore change which file is selected. A fresh capture still needs its own verified sidecars before use as a gate reference.

The [launcher](scripts/_live_pair.py) checks the child PID against `INFO server` and checks its parent. On Linux it also checks the executable through `/proc`. It sends `FLUSHALL` on the same connection it checked. A successful `PING` alone could be coming from an unrelated process occupying the requested port.

You can inspect a comparison without starting any process that writes to a database. This example compares two archived GET reports. It demonstrates the report format only.

```bash
python3 -B scripts/compare_baselines.py --json \
  baselines/redis_7.2.4_get.json baselines/frankenredis_v0.1.0_get.json
```

The first file is the reference. Each percentage is `100 × (candidate − reference) / reference`. The reader accepts normalized baselines and raw `fr_bench_report/v1` or `fr_bench_report/v2` files. It checks the workload, client count, request count and pipeline depth. It also compares recorded parameters such as keyspace size and worker count when available on both sides. Inspect missing metadata yourself before interpreting a historical comparison.

Under `artifacts/benchmark/<run-id>/`, start with `summary.md` and `gate_report.json`. Follow `workloads.tsv` to the raw measurements, normalized candidate and comparison files. Keep the executable digests and logs with them. A result from a different host, mode or build needs that context even if the numeric workload parameters match.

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

- **Cluster.** Live bus gossip and quorum elections are implemented. On the [tested binary](#following-the-last-slot-and-its-replicas), automatic replica migration requires operator intervention. Use `CLUSTER REPLICATE` and check every peer.
- **TLS.** The server accepts plaintext. Bind to loopback or a private backend and terminate TLS in a proxy. Restrict backend access to the proxy, validate the certificate and hostname from the client, and verify that clients cannot reach the cleartext port directly. Local binary `77178c6c` rejected a nonzero `tls-port` on startup and at runtime. CLI `--tls-port 0` overrode the file setting. Signed v0.3.0 accepted nonzero settings while continuing to serve plaintext. Never infer encryption from a successful configuration command.
- **Hash-field expiry.** Keep `--enable-hash-field-ttl yes` consistent across restarts and peers using the extension. The local and signed builds kept the deadline across SAVE and reload. With the flag off, HGET still read the value and HTTL returned an unknown-command error. In both builds a DUMP/RESTORE copy changed a 3,600-second TTL to permanent. Avoid object transfers of these hashes, including migration, until the target passes a deadline check. Keep an untouched backup with the original build and flags. Redis 7.4 file interchange is unverified.
- **Maxmemory and tracking.** The [eviction gate](scripts/README.md) found missed evictions after sparse writes and a late invalidation on the local binary. Test headroom, OOM replies and push order before relying on client-side caches.
- **Native modules.** The Redis C module ABI is unsupported. Inventory module-owned data before migration.
- **Lua debugging.** Test [session isolation and line stepping](#reading-a-lua-debugger-session-on-the-wire) on a disposable dataset before debugging scripts that write.
- **RaptorQ persistence sidecars are opt-in (`rdb-fec yes`; default `no`) and protect committed snapshots + sealed incremental AOF checkpoints.** Production `fr-server`/`fr-persist`/`fr-fec` builds link only RFC 6330 `raptorq 2.0.2` (`raptorq-2.x-rfc6330`) and reject legacy `1.8.1` writes. Reading or migrating historical `raptorq-1.8.1` (and pre-`codec_id`) sidecars is confined to the opt-in `legacy-raptorq-v1` Cargo feature and the journaled `fr-fec migrate [--rollback]` workflow (`docs/RAPTORQ_2X_MIGRATION.md`); unknown formats and uncompiled legacy sidecars fail closed. Protected artifacts enforce HMAC-authenticated `.generation.json` binding, startup preflight repair with forensic `.corrupt.*` backups and Committed v2 receipts, and rolling sealed incremental AOF protection (`aof-fec-segment-bytes`). Unsealed active incremental AOF tails fail closed on crash corruption rather than silently rolling back live appends.
- **The complete upstream Redis Tcl lane is evidence, not a blanket claim that every Redis test category is green.** The full external-mode workflow publishes its actual pass/skip/ignore/error counts. Separate upstream cluster, Sentinel, and module-API runners require topology/ABI-specific treatment and are not folded into the external-server count.
- **Pre-1.0 release status.** Workspace version is `0.3.0`; tagged releases are published on GitHub, and `main` remains pre-1.0.

---

## Roadmap

1. **Cluster.** Verify final-slot moves, replica migration and cold restarts under partitions.
2. **Benchmark saturation.** `fr-bench` already supports concurrent clients. Demonstrate spare client capacity at pipeline depth 1 with a live Redis control before drawing a server throughput conclusion.
3. **Sentinel.** Repeat quorum elections with split votes and recover peer state from fresh processes.
4. **Recovery.** Verify legacy and current sidecars across interrupted writes, repair, active-tail replay and a second restart.
5. **Operator visibility.** The [read-only dashboard adapter](#read-only-status-for-operators) consumes existing wire telemetry including `INFO frankenredis` ledger failure/drop counters (`scripts/fr_status.py --check-ledger`); startup recovery outcomes remain an open operator-visibility extension. The [runtime adapter evaluation](docs/planning/UPGRADE_LOG.md) explains why Asupersync and the `fr-runtime::ecosystem` traits are outside the server design.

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
   oracle_dir=$(mktemp -d) || exit 1
   legacy_redis_code/redis/src/redis-server --bind 127.0.0.1 --port 6390 \
       --dir "$oracle_dir" --save "" --appendonly no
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

The [project quality registry](scripts/dsr-repos.yaml) makes the [pre-release script](scripts/dsr_quality_gates.sh) a required `dsr` check. Select it for a single invocation without editing the host's registry.

For the upgrade trial, verify the signature of the [v0.3.0 archive](https://github.com/Dicklesworthstone/frankenredis/releases/tag/v0.3.0) for the build host with [minisign.pub](minisign.pub). Unpack it in a separate directory. Set `FR_PREVIOUS_RELEASE_BIN` to the executable inside. The gate checks its SHA-256 against the executable extracted from each of the four signed release archives. A freshly built executable can report the same version as the published writer.

```bash
export FR_PREVIOUS_RELEASE_BIN=/path/to/unpacked/v0.3.0/frankenredis
DSR_REPOS_FILE="$PWD/scripts/dsr-repos.yaml" \
  dsr quality --tool frankenredis --work-dir "$PWD"
```

Use `--dry-run` to inspect the selected command. A dry run executes no checks. The full command runs the static checks, applies the disk preflight before remote Cargo work, runs the workspace tests and builds the `release-perf` executables. It then runs the live comparisons, whole-system tests and memory calibration, and verifies the committed upstream Tcl evidence. The live-only invocation above can diagnose an existing executable independently of build capacity. It cannot qualify a release.

Each pre-release run prints its own `artifacts/quality.XXXXXXXX` directory. The runner copies both executables into `bin/` there, hashes each copy against its source and makes it read-only. Another build can replace `target/release-perf/frankenredis` while the tests run without changing which server starts at the next stage. The final check compares the executable hashes in `live.log`, the whole-system report and the memory report against those copies. Keep the directory together to investigate a failure.

#### What survives a cold upgrade

The [cold upgrade trial](scripts/cold_upgrade_durability_gate.py) runs the candidate, Redis 7.2.4, the published writer and `fr-fec` from private copies. It checks each server's process ID over the connection before writing any data. To isolate this trial on a host with prebuilt executables, use the same `FR_PREVIOUS_RELEASE_BIN` as above.

```bash
python3 -O -B scripts/cold_upgrade_durability_gate.py \
  --bin target/release-perf/frankenredis \
  --redis-bin legacy_redis_code/redis/src/redis-server \
  --fr-fec target/release-perf/fr-fec \
  --report /tmp/redis-cold-upgrade.json
```

| Input on disk | What a second boot can reveal |
|---|---|
| Redis RDB | The candidate reads the snapshot in strict and hardened modes, writes more data and saves again. A separate copy of the original must remain readable by Redis. |
| Single AOF with an RDB preamble | The final RESP commands carry data absent from the preamble. Both boots must recover the tail. |
| Redis multipart AOF | The writer finishes `BGREWRITEAOF` successfully before writing a marker. A reader that loads just the base file loses that marker. |
| Published v0.3.0 multipart AOF | The candidate has to preserve its own follow-up writes. The old writer must also reopen a copy of the pristine input. This tests rollback using a retained backup. |

Two interruption cases exercise a partial transaction without `EXEC` and an abandoned rewrite file. A third checks that disabling truncated AOF loading rejects an incomplete tail and preserves its bytes. Recovery trials use disposable keys private to each fixture. The test clears `FRANKENREDIS_FEC_AUTH_KEY_FILE` in child processes. It distinguishes missing generation records, missing keys, missing symbols, mismatched generations and symbols truncated beyond recovery. Each must fail for the expected reason. The pre-release run stores the identities and outcomes in `p0_gates/cold_upgrade_durability.json`.

FrankenRedis does **not** use GitHub Actions for CI or releases (GitHub Actions is intentionally disabled). All compilation, verification, quality checks, cross-platform builds, signing, and releases run via fail-closed `rch` (`RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo ...`) and **`/dsr`** (`dsr quality`, `dsr build`, `dsr release`, `dsr fallback`):

- **Fast checks** include the [remote workspace tests](#validation-commands), `python3 scripts/doc_truth_gate.py`, the live-oracle parity matrix and `scripts/upstream_redis_tcl_fidelity.py`. The latter runs 72 selected assertions.
- **Complete upstream Tcl qualification (`scripts/upstream_redis_tcl_full.py`):** verifies the exact Redis 7.2.4 source (commit SHA or non-git content-tree SHA-256), builds Redis's test-support binaries, builds FrankenRedis, and runs every default unit from Redis's own `runtest --list-tests` against FrankenRedis in external-server mode. **Release candidates must run this complete lane via `/dsr` and commit `artifacts/upstream_redis_tcl_full/report.json` and `runtest.log` in-tree; see `AGENTS.md`.**

The bespoke differential corpus and the upstream Tcl lane answer different questions and neither number should be inflated into the other: the bespoke differential corpus measures FrankenRedis's explicit parity model, while the upstream Tcl lane asks Redis's own tests directly.

---

## Operating practices

A few patterns we've found useful for running FrankenRedis in real scenarios.

### Checking access to files that hold credentials or data

The service account needs to read its configuration and recover its data. It also needs to create a sibling file and rename it when publishing an ACL, configuration or snapshot. A writable file in a read-only directory can therefore load successfully and fail on rewrite. Test the read path and the replacement path separately, using a disposable copy under the same service identity, group and umask as production.

On Unix, start with a dedicated service identity, a private directory and owner-only files (`0600`). For a configuration shared with a dedicated service group, `0640` grants that group read access. Check who belongs to the group, including processes outside the service. In particular, inspect the **result** of `ACL SAVE`. A successful response says the server saved the rules. It says nothing about who can read the resulting file.

The `file_access` warning identifies a file class and a reason. The classes are `config`, `sentinel`, `acl` and `persistence`. The server checks the descriptor used for I/O, so a read through a symbolic link checks its target. It reports no filename, user name, numeric ID or file contents in these warnings. Repeating the same reason for the same class produces at most one warning per minute per process. Check all files in that class when one warning appears.

| Reason | What to check |
|---|---|
| `unexpected_owner` | The owner is neither root nor the effective service user. Check the deployment account, volume mapping and restore procedure. |
| `unexpected_group_read` | The file grants group reads to a group other than the process's effective group. Supplementary membership alone does not establish that sharing was intended. |
| `group_write` or `other_write` | Identify who can modify the file. Check the parent directory separately for permission to replace it. |
| `other_read` | Check whether unrelated users can read ACL rules, configuration secrets or application data. |
| `metadata_unavailable` or `unsupported` | Inspect access using the host's native tools. Non-Unix hosts report the platform limitation once per process. |

These are advisory checks. They do not reject a startup or reload, repair file permissions in place, or change ownership. When `ACL SAVE` publishes a replacement, it creates a private sibling exclusively. For a regular destination with matching owner and group it preserves the ordinary access bits, including any broad grants. A new file or a different owner or group gets the private creation mode, subject to the umask. `ACL SAVE` replaces the named entry, including a symlink. Sentinel's configuration rewrite follows an existing symlink and replaces the target alongside it.

Mode bits cover only part of the deployment. Inspect directory access, extended ACLs, mount policy, backups, RaptorQ sidecars and ledger directories independently. In particular, a private snapshot does not imply that every copy of its data is private.

### Verifying a TLS frontend and idle connections

Keep the plaintext listener bound to loopback or an isolated backend. From a client network, check that the TLS endpoint accepts the expected certificate chain and hostname, that the wrong hostname fails, and that a direct connection to the backend port is unavailable. Test each network path separately. A successful encrypted `PING` through a proxy does not establish that other paths are closed.

Check the executable as well as the configuration. In strict and hardened modes the executable with SHA-256 prefix `617d6a5b` refused a nonzero `tls-port` in a file or on the command line before serving requests. An explicit `--tls-port 0` overrode `tls-port 6380` in the file. A subsequent `CONFIG SET tls-port 6380` failed and `CONFIG GET tls-port` still returned zero. The signed v0.3.0 executable `f6082e1a` opened a listener in the first refusal test. Treat the listener as plaintext in either case.

For a disposable instance, read `CONFIG GET timeout` and set `CONFIG SET timeout 1`. Open two ordinary connections, leave one idle and periodically send `PING` on the other. Expect the idle connection to close while the active one continues receiving `PONG`. Restore the original setting afterward. A value of `0` disables the ordinary idle timeout. Pick a production value that allows for the longest legitimate quiet interval in a client pool. A proxy may have a separate idle timer on each side.

In a loopback test, both FrankenRedis `3b493211` and Redis 7.2.4 `e837dbb2` (binary SHA-256 prefixes) returned `PONG` through a TLS 1.3 frontend. The client rejected a mismatched hostname in both runs. The backend ports still accepted local plaintext. With the one-second setting, idle disconnects occurred at about 1.2 and 2.0 seconds respectively. The other connections stayed active throughout the 3.6-second observation. Actual timing depends on scheduling. Redis documents the timer's precision and the distinction between ordinary and subscribed connections in [Client timeouts](https://redis.io/docs/latest/develop/reference/clients/#client-timeouts).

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

#### A restart test that can catch a misplaced write

Two databases can have the correct key counts while one contains the other's data. The following fixture makes that error visible. Each row describes a property to compare after loading a copy and again after restarting the destination.

| Database | Inputs | Readback |
|---|---|---|
| 0 | `shared` contains the bytes `6b 00 ff 0d 0a` | Compare the five bytes, including NUL and CRLF, with a binary-safe client. |
| 0 | Hash `h` has `a=A`, `b=B` and an absolute key deadline one hour ahead | `HMGET h b a` gives B then A. Compare `PEXPIRETIME h` exactly even when the remaining TTL differs. |
| 0 | List `l` contains a, b, c. Set `s` contains z, x, y. | Compare `LRANGE l 0 -1` in order. Sort the members of `SMEMBERS s` before comparison. |
| 0 | `ZADD z 1 b 1 a 3.5 c` | `ZRANGE z 0 -1 WITHSCORES` must break the tie as a then b and preserve the fractional score. |
| 0 | `XADD x 1700000000000-1 kind login` | `XRANGE x - +` must preserve the full ID, field and value. |
| 3 | `SET shared other` and a single `INCR counter` | Read `other` and `1`. A duplicated increment or a lost `SELECT` is observable. |

The database sizes for this fixture are 6 and 2. Run the RDB and multipart AOF experiments separately. For AOF, start with an empty base and append the commands so the counter lives in the incremental file. Preserve the manifest, base and increment together. Compare a digest of the original files with the copy **before** starting the destination. After startup, compare the state. Writers can legitimately create a different byte representation of the same state.

With the [three identified executables](#which-build-was-tested), this fixture matched in both directions between Redis and each FrankenRedis build, for both formats and both boots. Those 16 readbacks cover the values above. Consumer groups, function libraries, protected generations and expiring fields need their own checks.

#### A library that tests more than the checksum

Use the following two lines as **one** `FUNCTION LOAD` argument, preserving the quotes around the library name and the newline after the header.

```lua
#!lua name="prices"
redis.register_function("price", function(keys, args) return 7 end)
```

In an interactive `redis-cli` session on a fresh instance, enter the escaped form below.

```text
FUNCTION LOAD "#!lua name=\"prices\"\nredis.register_function(\"price\", function(keys, args) return 7 end)"
FUNCTION LIST WITHCODE
FCALL price 0
```

Redis 7.2.4 returns the library name `prices` and the call returns 7. Historical binaries `f6082e1a` and `77178c6c` rejected the name, left the library list empty and returned `ERR Function not found` for the call. The quotes are part of the header syntax. Splitting on whitespace alone can leave literal quote bytes in the name. Release build `0888822f` matches Redis 7.2.4 across `FUNCTION LOAD`, `FUNCTION LIST WITHCODE`, `FCALL`, `FUNCTION DUMP`/`RESTORE`, and RDB/AOF restarts.

The source uses `split_redis_args` to tokenize the metadata before `extract_lib_metadata` validates the library name. The tokenizer recognizes a quote that begins partway through a token, as it does after `name=`. A line containing many small quoted arguments also illustrates a memory trade-off. Reserving the entire remaining line for each argument can make total reserved capacity grow quadratically. The metadata path grows each token as needed.

The [persisted library experiment](docs/REALITY_CHECK_AND_BRIDGE_PLAN.md) exercises the same issue through an RDB, an RDB preamble with a RESP tail and a multipart base. Validate the original code with `FUNCTION LIST WITHCODE` and a representative call on the receiving engine. A correct file checksum can coexist with an interpreter that rejects the library.

#### Replication cutover

For replication cutover, keep the old primary authoritative while the replica syncs. Fence writes, compare replication offsets and verify application state before promotion. A healthy link alone cannot show that the last write arrived. If verification fails before opening writes, route back to the original primary. Once the new primary accepts writes, reconcile divergence before rolling back.

### Running alongside vendored Redis for differential validation

The conformance harness is the supported way to run differential checks locally:

```bash
# In one terminal: start vendored Redis on a non-standard port
oracle_dir=$(mktemp -d) || exit 1
legacy_redis_code/redis/src/redis-server --bind 127.0.0.1 --port 6390 \
    --dir "$oracle_dir" --save "" --appendonly no

# Then in another: run a single fixture against both runtimes and diff replies.
# Arguments are <mode> <fixture> [host] [port].
./target/release/live_oracle_diff \
    command "$PWD/crates/fr-conformance/fixtures/core_strings.json" 127.0.0.1 6390
```

The tool compares the in-process runtime with the live Redis server. Failures identify the case name and show the expected Redis reply and actual runtime reply. Use `--case <name>` to narrow a command fixture and `--json-out <path>` to retain the report. A separate TCP test is necessary to exercise socket buffering, connection state and backpressure.

### Backup and disaster recovery

Combine AOF (`appendfsync everysec`) with periodic RDB snapshots (`save 3600 1`) to balance replay time and the cost of syncing writes. These settings describe a sync policy and a snapshot trigger. A busy disk, a failed background save or a missing incremental segment can widen the recovery gap. Check the last successful operations and measure the gap by restoring a copy.

- Check the RDB checksum setting and footer. A disabled checksum cannot detect corruption. Preserve authenticated generation metadata when present.
- The AOF manifest tracks base + history + incremental files so an interrupted `BGREWRITEAOF` doesn't lose the live AOF stream.
- Compare field deadlines after a snapshot restore. The [hash transfer example](#moving-a-hash-with-field-deadlines) explains why per-key migration needs a separate check.

An inexpensive recovery drill is to write a monotonically increasing application sequence number alongside each test batch. Keep the last acknowledged number outside the server. After restoring to a private port, read the recovered number and verify the corresponding data. The difference measures lost acknowledged batches for that run. Measure elapsed time from process start until the application can read the expected state as well.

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

## Troubleshooting

| Symptom | First check | How to interpret it |
|---|---|---|
| The build cannot find Redis command descriptions | Look for `legacy_redis_code/redis/src/commands/get.json` in the build input. | The command metadata is required even if no Redis process is running. Check the [pinned source setup](#from-source) and the worker overlay. |
| Authentication succeeds but a command is denied | Try `ACL DRYRUN` with the same username, command and key. | Check the effective command rule and key pattern separately. See [the ACL example](#how-acl-rule-order-affects-get). |
| A server answers PING but the application expects TLS | Verify the hostname and certificate on the client-facing listener. Check access to the backend separately. | A loopback TLS 1.3 proxy test with both builds returned PONG and rejected a wrong hostname. Direct local connections to the backend still used plaintext. |
| A copied snapshot exists but reads return nil | Check `INFO persistence`, `INFO keyspace`, the selected database and the startup file paths. | An enabled AOF can take precedence. Rehearse on an independent copy with one input format at a time. |
| A replica repeatedly performs full syncs | Compare the history ID and next required byte with the [backlog window](#psync-continuation-a-worked-numeric-example). | Measure bytes produced during the disconnect, including reconnect delays. A bigger backlog helps only if the history is still eligible. |
| A tracked client receives an unexpected frame | Inspect the RESP type before consuming an outstanding request. | A push can arrive before the first reply. Check [the eviction trace](#when-an-eviction-reaches-the-client) for the expected sequence. |
| The benchmark aborts before sending traffic | Check the build preflight, executable paths, port ownership and baseline sidecars. | Use a free loopback port and an explicit reference prefix. Leave an unrelated listener untouched. |

## FAQ

### Is FrankenRedis production-ready?

No. The project is pre-1.0. The complete external Tcl run is still blocked. Cluster has live gossip and quorum failover. The [live migration results](#following-the-last-slot-and-its-replicas) show where an explicit command is necessary on the tested executable. Sentinel, Cluster and native module tests each have separate requirements. See [which build was tested](#which-build-was-tested).

### Does it speak the regular Redis protocol?

Start with RESP2 or negotiate RESP3 with `HELLO 3`. Verify reply types, pipelining, client tracking, redirects and reconnects with the specific client and version you use.

### Will my Lua script work?

Test your scripts with representative inputs. The following outer coroutine yielded 7 then returned 9 on Redis 7.2.4 and both tested FrankenRedis binaries.

```bash
redis-cli EVAL 'local f = coroutine.wrap(function() coroutine.yield(7) return 9 end); return {f(), f()}' 0
```

Nested yields, callbacks and some metamethods have limits. For `SCRIPT DEBUG`, check the [wire transcript for your executable](#reading-a-lua-debugger-session-on-the-wire). An acknowledgment alone cannot tell you whether the script stopped before its first write.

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
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec --job -- cargo fmt --all -- --check
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo check -j 2 --workspace --all-targets
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo clippy -j 2 --workspace --all-targets -- -D warnings

# Unit + conformance tests
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 --workspace
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 -p fr-conformance -- --nocapture

# Phase 2c schema readiness gate (extraction packets)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo run -j 2 -p fr-conformance --bin phase2c_schema_gate -- --optimization-gate

# Benchmarks
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo bench -j 2
capture=$(mktemp -d) || exit 1
./scripts/record_baselines.sh --out-dir "$capture"
./scripts/benchmark_gate.sh --baseline-prefix frankenredis_v0.1.0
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
- `artifacts/optimization/phase2-final/DELTA_REPORT.md` — historical (2026-04-13) Phase 2 performance delta, available only in checkouts retaining the local artifact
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
- **RaptorQ.** RFC 6330, *"RaptorQ Forward Error Correction Scheme for Object Delivery"* (Luby et al., 2011). Used in `crates/fr-fec` for `.envelope.json` / `.symbols` / `.generation.json` durability sidecars.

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

Source counts below use tracked files at `a7daf708c` (2026-12-14). They include inline tests and exclude separate integration tests, examples, benches, generated build outputs and vendored Redis.

| What | Count |
|---|---|
| Crates in the workspace | 16 |
| Rust files under `crates/*/src` including subdirectories | 54 |
| Lines in those tracked Rust files | 552,309 |
| Conformance fixture cases | 5,076 |
| Conformance fixture suite files | 44 |
| Upstream Redis Tcl fast hard gate | 72 selected assertions |
| Complete upstream Redis Tcl lane | 89 expected units, incomplete in the committed report |
| `cargo-fuzz` targets | 33 |
| Default server `COMMAND COUNT` in the three tested binaries | 241 |
| RDB version emitted | 11 |
| `unsafe` sites across all 16 crates | 73: `fr-simd` 46 (SIMD kernels), `fr-command` 11 (libc locale for `SORT ALPHA` + Lua collation), `fr-uring` 5 (io_uring, feature-gated), `fr-runtime` 11 (Unix signals, guarded `fork`, `kill`, `waitpid`, `_exit`) |
| Tagged releases | Pre-1.0 (`v0.3.0` tagged on GitHub) |

The scanner counts matching lines under `src`, including inline tests. The counts measure source occurrences only.

---

## Glossary

| Term | Meaning |
|---|---|
| **AOF** | Append-Only File. A RESP-encoded log of every write command, replayed on startup to reconstruct the in-memory store. |
| **beads** | Local-first issue tracker (the `br` CLI from [`beads_rust`](https://github.com/Dicklesworthstone/beads_rust)) used to file and track parity gaps. Tags like `(frankenredis-xyz)` in commits reference beads issue IDs. |
| **BGSAVE / BGREWRITEAOF** | Background snapshot / AOF rewrite, executed in a forked child process so the live server keeps serving traffic during the rewrite. |
| **CRC64** | The 64-bit cyclic-redundancy-check polynomial Redis uses to fingerprint RDB files and `DUMP`/`RESTORE` payloads. Uses the Redis-specific polynomial. |
| **DLRC** | Deterministic Latency Replication Core. The project's tagline for "strict command semantics + tail-aware scheduling + recoverable persistence." |
| **DUMP / RESTORE** | Single-key serialization commands. `DUMP` returns the object, version and CRC64. `RESTORE` supplies a destination key and TTL. Check [private object types](#moving-a-hash-with-field-deadlines) before transferring between engines. |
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
