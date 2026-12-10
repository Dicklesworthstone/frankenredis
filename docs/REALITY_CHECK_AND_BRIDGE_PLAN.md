# FrankenRedis — Comprehensive Reality Check & Bridge Plan

> **Date:** 2026-12-10
> **Baseline Commit:** `21d66be5688b8b716a80cee73c4b5ca8ff4e47bc` (`main` / `master` / `origin/main` / `origin/master`)
> **Latest Shipped Release:** `v0.3.0` (`d4e6747b1`, 2026-11-25 — **122 commits behind `main`**)
> **Beads Snapshot (pre-bridge → post-bridge):** `3,417 closed` / `13 non-closed` (`99.6%` closed) → `3,417 closed` / `52 non-closed` (`+39 rc2 beads`: `7 epics + 32 children`, `0` dependency cycles)
> **Revision:** v5 — Revised **in-place** through Ambition Rounds 1–3 and operationalized into 39 self-contained beads refined across 5 Plan-Space Refinement Rounds (`0` audit flags, `0` cycles)

---

### Ambition Escalation Log (In-Place Revisions)

- **Draft v1 → Ambition Round 1 (Eliminating Defect Classes, Not Patching Symptoms):**
  - Replaced ad-hoc thread-join-before-`fork()` with a **mechanically enforced single-thread `fork()` invariant** (`/proc/self/status` `Threads: == 1` gate + eliminating always-on `WriterPool` background threads from the default event loop in favor of non-blocking `mio`/batched `io_uring` writes + async non-blocking DNS or pre-forked helper).
  - Upgraded the `O(chunks²)` large-SET fix into a **generalized `DirectBulkAccumulator`** covering `SET` with options, pipelined `SET`, `MSET`, `HSET`, `LPUSH`, `RPUSH`, `APPEND`, `RESTORE`, and `SETRANGE`.
  - Upgraded upstream Tcl closure into a **hermetic 89/89 qualification pipeline** supporting both local non-git oracle verification and release-perf + debug CI runs with automated bisect/unit isolation.
- **Ambition Round 1 → Ambition Round 2 (Architectural Leapfrogging):**
  - Upgraded Cluster Bus wiring, Sentinel consensus, and Replication verification with a **FoundationDB/TigerBeetle-style Deterministic Simulation Testing (DST)** harness (`NetSim` + seeded clock/partition/crash/RaptorQ-corruption fault injector) proving linearizability, monotonic epochs, and zero split-brain across 10,000+ fault schedules.
  - Upgraded `fr-eventloop` DLRC from dead library code to a **zero-overhead, batch/epoch-amortized tail-latency fairness governor** wired into `fr-server`, paired with automated `fr-bench` harnesses measuring **all 8 Spec §17 SLOs** (unblocking the 4 blocked SLOs) and a multi-client-thread load generator breaking the 75k ops/s `redis-benchmark` ceiling.
  - Upgraded `INFO memory` `used_memory` into a **mimalloc-size-class-calibrated incremental estimator** kept within `±10%` of real kernel `VmRSS`.
- **Ambition Round 2 → Ambition Round 3 (Algorithmic, Memory & Formal-Verification Alpha):**
  - **Beat Redis 7.2.4 in RAM on every collection (`<= 0.95x VmRSS`)** via single-allocation flex-buffer `PackedBlob` (`Box<[u8]>` with 8-byte inline header prefix, eliminating the `Entry → Box<Enum> → Vec<u8>` double-indirection) + **single-pass zero-copy verified-span `RESTORE` ingestion** driving collection `RESTORE` from `0.61x` to `>= 1.15x` vs Redis 7.2.4.
  - **Hardened Lua 5.1 VM:** Structurally uncatchable `LuaAbort::Killed` variant (impossible for `pcall`/`xpcall` to intercept), incremental byte-exact Lua memory ledger enforcing `lua-memory-limit`, exact `xpcall`/`__len`/`collectgarbage("count")`, and explicit continuation-frame `coroutine.yield` across nested blocks and Lua function calls.
  - **Full-Chain RaptorQ Durability:** 3-phase dual-codec `raptorq 1.8.1 → 2.x` migration + **checkpoint-segmented rolling RaptorQ FEC for `*.incr.aof`** closing the final unprotected persistence window, backed by explicit RFC 6330 recovery-failure probability bounds ($P_{\text{fail}} \le 2^{-8 K_{\text{repair}}}$).
  - **Mechanical Doc-Truth & Provenance CI Gate (`scripts/doc_truth_gate.py`):** AST/filesystem-verified CI gate making README/AGENTS/THREAT_MODEL/scorecard drift impossible to merge.

---

## 1. Executive Reality Check (Brutally Honest Answers)

### Where are we REALLY on FrankenRedis?

FrankenRedis is a genuinely impressive ~522k LOC clean-room Rust reimplementation of Redis 7.2.4 across 16 crates — **far ahead of vaporware**, with real live-verified command parity on huge swaths of Redis, an extraordinary recent surge of 122 commits since `v0.3.0` that dramatically cut small-collection memory (`2.3–2.9x` → `1.08–1.24x` live) and large-value `SET` latency (`0.12–0.42x` → `0.956x` live at 64 KB), fixed major Lua/Tcl bugs, shipped generation-safe chunked v2 RaptorQ recovery, and wired Sentinel config/script execution.

**Yet the project is suffering from a severe "99.6% Bead Completion Illusion" and a broken qualification/release loop.** Only 13 beads remain non-closed, yet **if every single one of those 13 beads were completed tomorrow, FrankenRedis would STILL fail its own core release, safety, CI, cluster, security, and truth-in-documentation contracts.**

### The 5 Phase-1 Questions Answered Directly

1. **What specifically IS working right now (live-verified 2026-12-10)?**
   - **Command surface & arity:** `242/242` top-level Redis 7.2.4 commands and `150/150` subcommands pass `scripts/command_arity_gate.py`.
   - **Error literal coverage:** `208/208` distinct upstream error literals present or accounted (`scripts/error_literal_census.py`: PASS).
   - **Config validation:** `195/195` `CONFIG SET` parameters byte-exact vs live Redis 7.2.4 (`scripts/config_set_validation_differ.py`: 0 divergences).
   - **Client-path protocol parity:** `45/45` vectors agree byte-for-byte with live Redis 7.2.4 (`scripts/protocol_client_parity.py`: PASS).
   - **Lua string library:** `0` divergences across ~900 differential cases (`scripts/lua_string_differential_sweep.py`: PASS), and `0491408fe` fixed `math.random()` persistence, scripted `SORT <set> BY <constant>` ALPHA ordering, `redis.pcall` `failed_calls` accounting, and debug-build 8,000-level deep-reply stack overflow (verified live on `target/debug/frankenredis`).
   - **AOF propagation stream:** `37/37` propagated commands byte-exact vs live Redis 7.2.4 (`scripts/aof_propagation_stream_gate.py`: PASS).
   - **Capability bead triage:** `9/9` tracked shapes agree with Redis 7.2.4 (`scripts/bead_parity_triage.py`).
   - **Bespoke conformance + fuzzing:** `5,076` fixture cases across `44` `cases`-bearing JSON files, `33` `cargo-fuzz` targets, `174/174` published-binary persistence upgrade checks (`v0.2.0 -> v0.3.0`).
   - **Post-`v0.3.0` data-engine & persistence leaps:** Boxed compact collection encodings (`KeyDict` + 40 B `Entry` / 24 B `Value` + `PackedStrMap`/`IntSet`/`PackedStrSet`/`PackedZSet`/`PackedStreamLog`), live RSS deltas now `1.08–1.24x` vs Redis (hashes `1.17x`, zsets `1.12x`, sets `1.24x`, streams `1.08x`), 64 KB `SET` `0.956x`, generation-safe v2 chunked RaptorQ sidecars + authenticated startup preflight recovery + `--repair-rdb`/`--repair-aof` CLI, ACL `%R~`/`%W~`/`%RW~` key selectors & `CLEARSELECTORS`, `INFO` AOF sizing & replication fields, static cluster replicas + `READONLY` + live slot migration, nonblocking Sentinel I/O + `sentinel.conf` loading + `FLUSHCONFIG` + `run_pending_scripts`.

2. **What is NOT working, incomplete, dangerous, or unverified?**
   - **GitHub Actions CI is completely disabled (`{"enabled": false}`):** Zero CI runs since **2026-10-08** (two months and 122+ commits), and the last 20/20 runs before disablement FAILED.
   - **Complete upstream Redis 7.2.4 Tcl suite (`89/89` units) has NEVER passed:** Best committed artifact in tree is `v0.1.2` (`13/89` default, `21/89` `--tags -slow`, 16 errors). `v0.2.0` stopped at `56/89` (no JSON committed). `v0.3.0` committed zero receipts. Current `main` has never been qualified 89/89, `frankenredis-gng9g` (`expire-cycle` latency sample on 1M-member set) STILL fails live today, `tclsh` is missing on this host, and `legacy_redis_code/redis` lacks `.git` so `upstream_redis_tcl_fidelity.py` fails its SHA check locally.
   - **CRITICAL CONCURRENCY HAZARD — Multi-threaded `libc::fork()` without `exec()` under `mimalloc`:** `crates/fr-server/src/main.rs:6658` unconditionally spawns 2 `WriterPool` threads (plus `replica-resolver` DNS threads at `L42572`) sharing `mimalloc::MiMalloc`, while `crates/fr-runtime/src/lib.rs:62028` (`spawn_rdb_bgsave`) and `L62811` (`spawn_aof_rewrite`) call `unsafe { libc::fork() }` under a false `"single-threaded"` safety comment and run full Rust allocations/I/O/LZF/RaptorQ in the child without `exec()`. Any lock held by a worker thread at `fork()` causes permanent child deadlock or heap corruption.
   - **Shipped release `v0.3.0` is 122 commits behind `main`**, and GitHub Issues `#1` and `#3` are out of date.
   - **Dynamic cluster coordination is completely unwired:** `crates/fr-protocol/src/cluster_bus.rs` has **0 production callers**. `CLUSTER MEET`/`FAILOVER` error out, `CLUSTER LINKS` returns `[]`, `CLUSTER COUNT-FAILURE-REPORTS` returns `0`, `CLUSTER FORGET` has no 60s ban/gossip, `CLUSTER BUMPEPOCH` has no consensus, shard pub/sub does not propagate.
   - **Lua scripting security & parity holes:** `SCRIPT KILL` is **swallowed by `pcall`/`xpcall`** (`crates/fr-command/src/lua_eval.rs:11592-11712`); **zero per-script memory limit** (OOM DoS vector); `xpcall` empty-return returns `err_val` instead of `nil`; `userdata` `__len` missing; `gcinfo()`/`collectgarbage("count")` hardcoded `32.0`; `coroutine.yield` fails inside any nested block/function/expression; `SCRIPT DEBUG` is a no-op stub.
   - **Security gaps from `docs/THREAT_MODEL.md`:** Zero `AUTH` brute-force rate limiting/backoff (Threat Model Priority #1 High); `CONFIG SET tls-port <N>` silently replies `+OK` despite wire TLS being permanently excluded (dangerous operator trap).
   - **RaptorQ persistence remaining gaps (Issue #1):** `raptorq` remains stuck at `1.8.1` (3-phase migration in `docs/RAPTORQ_2X_MIGRATION.md` unexecuted); live incremental AOF files (`*.incr.aof`) have no live RaptorQ protection; `COMPREHENSIVE_SPEC §19` says `blake3:` while `fr-fec` uses `sha256:`.
   - **Sentinel notification event coverage:** `run_pending_scripts` works, but only 4 notification sites call `queue_notification_script` — core Sentinel events (`+sdown`, `-sdown`, `+odown`, `-odown`, `+sentinel`, `+slave`, `+reboot`) do not fire notification scripts.
   - **Performance ratchet FAIL & remaining hot-path defects:** Ratcheted matrix in `.bench-history/comprehensive_bench.latest.json` is `7W/6L/2N`, geomean `0.952x`, Ratchet `FAIL`; `vibu6` quiet-host re-baseline is deferred; 4 of 8 Spec §17 SLOs are `BLOCKED`; `92.6%` of KEEP claims lack live-incumbent proof; `78.7%` of perf REJECTs are void; `continue_large_plain_set_read` (`fr-server/src/main.rs:8563-8571`) has an `O(chunks²)` redundant zero-fill bug and misses `SET EX/PX/NX`, pipelined large `SET`, and large `HSET`/`LPUSH`/`APPEND`; collection `RESTORE` decode is still `0.61x` vs Redis; `INFO memory` `used_memory` estimator severely diverges from kernel `VmRSS`.
   - **Architectural dead wood:** `fr-eventloop` 5-phase DLRC model (`TickBudget`, `EventLoopPhase`, `replay_phase_trace`, `validate_ae_barrier_order`, `validate_pending_write_delivery`, `apply_tls_accept_rate_limit`) is dead in `fr-server` (`plan_tick(0, 0, ...)` only returns constant `10 ms`); `fr-runtime::ecosystem` traits are empty/dead; `icu_collator` & `icu_locale_core` are dead production dependencies in `fr-command/Cargo.toml`; 16 `DEBUG` subcommands are stubs and 4 subcommands listed in `DEBUG HELP` return `unknown subcommand`.
   - **Severe documentation & config drift (25 verified factual errors/contradictions across 10+ docs and `.gitignore`).**

3. **What is blocking us from getting there?**
   - **No active CI enforcement** (`actions/permissions` disabled + unconditional-fail workflow bug + debug-build Tcl workflow).
   - **No disciplined bridge backlog** — 99.6% of beads are closed, and the remaining 13 beads are almost exclusively micro-perf/harness items (`12 perf + 1 bug`), leaving critical safety (`fork()`+`WriterPool`), security (`SCRIPT KILL` escape, Lua OOM, AUTH throttling), full 89/89 Tcl closure, RaptorQ 2.x migration, Cluster Bus wiring, DLRC resolution, and release qualification completely untracked!
   - **Missing quiet-host ratification + mixed-workload measurement** (`vibu6`, `g3z6n`, `hgqyu`, `vag28`) preventing honest release-grade performance ratcheting.

4. **If we implemented ALL 13 open/in-progress/blocked/deferred beads, would we close the vision gap completely? Why or why not?**
   - **NO — not even close.** Of the 13 non-closed beads, **12 are performance/harness beads** (`5r1ry`, `6oavn`, `e1w1r`, `g3z6n`, `gu5nf`, `hgqyu`, `pg0t9`, `vag28`, `vibu6`, `xnw5u`, plus `vbacn` stream tombstones and `3hn7d` deferred cluster epic) and **only 1 is a correctness bug** (`gng9g`).
   - Completing all 13 would STILL leave: (a) GitHub Actions CI disabled & broken, (b) upstream Redis 7.2.4 Tcl suite unverified beyond `v0.1.2`/`v0.2.0` stops, (c) multi-threaded `fork()` + `WriterPool` + `mimalloc` deadlock hazard live in production, (d) `SCRIPT KILL` caught by `pcall`/`xpcall` & unbounded Lua memory DoS, (e) zero AUTH rate limiting & silent `CONFIG SET tls-port`, (f) `raptorq` 1.8.1 → 2.x migration & incremental AOF FEC unexecuted, (g) Sentinel notification script events incomplete, (h) `fr-eventloop` DLRC claim & dead `ecosystem`/`icu_*` deps unresolved, (i) `O(chunks²)` large-SET zero-fill & `used_memory` ↔ `VmRSS` divergence unfixed, (j) 25 doc/config contradictions & stale `v0.3.0` release unaddressed.

5. **What vision goals have ZERO bead coverage (`NO_BEAD`)?**
   - See the **13 `NO_BEAD` items** flagged directly in the Vision Checklist below!

---

## 2. Vision Checklist (20 Testable Goals vs Ground Truth)

| # | Goal | Source | Status | Severity | Bead Coverage | Concrete Evidence |
|---|---|---|---|---|---|---|
| 1 | Complete Redis 7.2.4 command surface (242 commands, 150 subcommands) & core protocol parity | README L39,93; SPEC §3 | `WORKING` | — | Closed | Live today: `command_arity_gate` 242/242+150/150 PASS; `config_set_validation` 0/195 div; `error_literal_census` 208/208 PASS; `protocol_client_parity` 45/45 PASS; `lua_string_sweep` 0 div; `aof_propagation_stream` 37/37 PASS |
| 2 | Complete upstream Redis 7.2.4 external-mode Tcl suite green (`89/89` units, `anti_vacuity_ok=true`, durable release receipts) | AGENTS.md L283-313; README L40,1390-1399 | `REGRESSED` / `PARTIAL` | **Critical** | Partial (`gng9g` only; **`NO_BEAD`** for 89/89 closure + local harness SHA/Tcl fix + CI release build) | Issue #3 open; latest committed artifact is `v0.1.2` (`13/89` / `21/89`); `v0.3.0` had no counts; `gng9g` reproduced live today; CI workflow runs debug build and unconditionally fails |
| 3 | Working, green CI gates on `main` (G1–G7 + upstream Tcl) | README L8,1841-1850; SPEC §18 | `REGRESSED` / `NOT_STARTED` | **Critical** | **`NO_BEAD`** | `gh api .../actions/permissions` → `enabled: false`; zero CI runs since Oct 8 (20/20 prior runs red); `upstream-redis-7.2.4-full.yml` ignores `enforce=false`; G5 bench gate never runs on push/PR |
| 4 | Memory safety (`#![forbid(unsafe_code)]` default + sound audited `unsafe` boundaries) | AGENTS.md L122; README L38,210 | `WRONG_APPROACH` (fork hazard) | **Critical** | **`NO_BEAD`** | 12/16 crates `forbid(unsafe_code)`, 73 `unsafe` sites in 4 crates — **CRITICAL:** `spawn_rdb_bgsave`/`spawn_aof_rewrite` call `libc::fork()` without `exec()` while 2 `WriterPool` + resolver threads run under `mimalloc` (`fr-server/src/main.rs:6658`, `fr-runtime/src/lib.rs:62028,62811`) |
| 5 | Shipped release parity & qualification (`v0.3.0` → `v0.4.0` with signed binaries & receipts) | AGENTS.md L290-299; README L1745 | `PARTIAL` | **Critical** | **`NO_BEAD`** | `v0.3.0` is **122 commits behind `main`**; misses post-v0.3.0 Tcl fixes, v2 RaptorQ recovery, static cluster replicas/migration, memory/perf wins, Waves 28-29; Issues #1/#3 stale |
| 6 | Strict vs Hardened dual-mode policy & deterministic JSONL threat-event ledger | README L41,189-198,1501; SPEC §4,§16 | `WORKING` (core) / `PARTIAL` (docs/calibration) | Minor | Closed | `RuntimePolicy::decide`, 8 `ThreatClass`es, 4 allowlisted deviations, `threat-ledger.jsonl` SHA-256 redaction all wired; SPEC §6 Alien-Artifact posterior/loss-matrix controller remains planning prose |
| 7 | Persistence: RDB v11 + multipart AOF + bidirectional Redis 7.2.4 interop | README L95,1124-1144 | `WORKING` (save/load) / `WRONG_APPROACH` (BGSAVE/BGREWRITEAOF fork) | **Critical** (via #4) | Closed (`NO_BEAD` for fork safety) | RDB v11 + LZF + CRC64 + listpack/stream decoders + multipart AOF + `aof_propagation_stream_gate` 37/37 PASS; foreground/child `fork()` unsafe under active `WriterPool` |
| 8 | RaptorQ-Everywhere durability + generation-safe recovery + `raptorq 2.x` migration | AGENTS.md L396-410; Issue #1; `docs/RAPTORQ_2X_MIGRATION.md` | `PARTIAL` | **Major** | **`NO_BEAD`** (Issue #1 open) | Chunked v2 + HMAC `.generation.json` + startup preflight + `--repair-rdb`/`--repair-aof` landed, BUT `raptorq` still pinned at `1.8.1`, incremental `*.incr.aof` unprotected, README contradicts live startup recovery, SPEC §19 `blake3:` vs `sha256:` drift |
| 9 | End-to-end TCP replication (`PSYNC`, `FULLRESYNC`/`CONTINUE`, `WAIT`/`WAITAOF`, `FAILOVER`, interop) | README L96,1173-1202 | `WORKING` | Minor | Closed (`NO_BEAD` for DST & lag SLO) | Bidirectional Redis 7.2.4 interop + chaining + coordinated `FAILOVER` + `INFO` repl fields wired; Spec §17 replication-lag p95 <= 250 ms SLO unmeasured (`BLOCKED`) |
| 10 | Full Sentinel monitoring, quorum consensus, leader election, failover, `sentinel.conf` & scripts | `SENTINEL_SPEC.md`; README L42,97,1276-1309 | `PARTIAL` | **Major** | **`NO_BEAD`** | Nonblocking `sentinel_io.rs`, quorum O_DOWN, epoch leader election, 7-state failover, `sentinel.conf` load+`FLUSHCONFIG`, `run_pending_scripts` ALL wired — BUT only 4 sites enqueue notification scripts (missing `+sdown`/`-sdown`/`+odown`/`-odown`/`+sentinel`/`+slave`), and `README`/`SENTINEL_SPEC` contradict code in 4 places |
| 11 | Multi-node Cluster sharding, gossip discovery, failure detection & automatic failover | README L1203-1273,1739,1751 | `PARTIAL` / `STUB` (bus unwired) | **Major** | Deferred (`frankenredis-3hn7d` P4; no sub-beads) | Static `nodes.conf` + primary/replica + `READONLY` + `MOVED`/`ASK` + live `MIGRATE` work; `fr-protocol::cluster_bus` has **0 production callers**; `CLUSTER MEET`/`FAILOVER` error out, `LINKS` empty, `FORGET` has no ban/gossip, no shard pub/sub propagation |
| 12 | Safe-Rust Lua 5.1 scripting & Redis Functions parity + DoS hardening | README L98,431-474; `docs/THREAT_MODEL.md` L73 | `PARTIAL` | **Major** | **`NO_BEAD`** | Core evaluator + `cjson`/`cmsgpack`/`struct`/`bit` + `lua_string_sweep` 0 div work — BUT `SCRIPT KILL` is swallowed by `pcall`/`xpcall` (`lua_eval.rs:11592-11712`), **0 Lua memory limit**, `xpcall` empty-return bug, missing userdata `__len`, hardcoded `gcinfo()=32.0`, outer-only `coroutine.yield`, `SCRIPT DEBUG` stub |
| 13 | ACL full lifecycle, key selectors & AUTH abuse defense | README L99,1312-1367; `docs/THREAT_MODEL.md` L70 | `PARTIAL` | **Major** | **`NO_BEAD`** | Full ACL + `%R`/`%W`/`%RW` key selectors + `CLEARSELECTORS` + rule-order eval work; **Priority #1 High threat-model item (`AUTH` brute-force throttling/backoff) is `NOT_STARTED`** |
| 14 | Deterministic Latency Replication Core (DLRC) event-loop scheduling & Spec §17 SLOs | AGENTS.md L326-328; README L185-188,475-496; SPEC §17 | `STUB` / `PARTIAL` | **Major** | **`NO_BEAD`** (and `vibu6` deferred) | `fr-server` only uses `validate_read_path`, `validate_accept_path`, `plan_active_expire_cycle`; calls `plan_tick(0,0,...)` for constant `10 ms`; `TickBudget`/`EventLoopPhase`/`replay_phase_trace` are dead in production; 4/8 Spec §17 SLOs `BLOCKED` |
| 15 | Competitive throughput, latency & verified ratcheted performance dominance | README L108-169; `docs/perf_domination_scorecard.md`; `docs/BENCH_METHODOLOGY.md` | `PARTIAL` / `REGRESSED` | **Major** | Partial (`gu5nf`, `vibu6`, `g3z6n`, `e1w1r`, `hgqyu`, `vag28`, `pg0t9`, `xnw5u`, `5r1ry`; **`NO_BEAD`** for large-SET `O(chunks²)` & RESTORE `0.61x` & bench client ceiling) | Ratchet `FAIL` (`0.952x`, 7W/6L/2N); `92.6%` KEEP claims unauthenticated; `78.7%` REJECTs void; single-core `redis-benchmark` ceiling ~75k ops/s; `continue_large_plain_set_read` `O(chunks²)` zero-fill bug; collection `RESTORE` `0.61x`; `FCALL` `1.33x` instr/op |
| 16 | Competitive memory efficiency (`VmRSS <= Redis`) & accurate `INFO memory` accounting | README L156-159; `docs/RELEASE_READINESS_SCORECARD.md` | `PARTIAL` | **Major** | **`NO_BEAD`** | Live Dec 10 RSS improved dramatically to `1.08–1.24x` across small collections (down from `2.3–2.9x`), still above `1.0x` due to double-indirection (`Entry -> Box<Enum> -> Vec`); `used_memory` estimator severely under-reports real `VmRSS` (`0.70x` vs `1.79x`) |
| 17 | Observability (`INFO`, `SLOWLOG`, `LATENCY`, `MONITOR`, `CLIENT LIST`, keyspace notifications) | README L1461-1502 | `PARTIAL` | **Major** | `frankenredis-gng9g` (only 1 item) | `INFO` persistence/repl fields now present; `gng9g` (`expire-cycle` latency sample) STILL fails live; `DEBUG` has 16 stubs + 4 unimplemented `DEBUG HELP` commands; `CONFIG SET tls-port` silently accepts no-op |
| 18 | Clean embeddable crate boundaries & zero dead production dependencies | README L45,268-288,1505-1632 | `PARTIAL` | Minor | **`NO_BEAD`** | 16 crates cleanly layered, EXCEPT dead production deps `icu_collator`/`icu_locale_core` in `fr-command/Cargo.toml`, empty dead `fr-runtime::ecosystem` traits, unwired `fr-protocol::cluster_bus` & `fr-runtime::TlsRuntimeState` |
| 19 | Operator UX & honest, non-contradictory documentation | README.md; AGENTS.md; `docs/*` | `REGRESSED` | **Major** | **`NO_BEAD`** | **25 verified contradictions/factual errors** across `README.md`, `AGENTS.md`, `CHANGELOG.md`, `SENTINEL_SPEC.md`, `docs/THREAT_MODEL.md`, `docs/planning/*`, `docs/BENCH_METHODOLOGY.md`, `UPGRADE_LOG.md`, and `.gitignore:228` |
| 20 | Wire-level TLS & native C Redis modules (`MODULE LOAD`) | README L1710,1740,1757; AGENTS.md L300 | **EXCLUDED (WONTFIX)** | — | Closed (`xzdbc`) | Explicit owner exclusions — BUT `CONFIG SET tls-port` must fail closed or clearly warn rather than silently replying `+OK`, and `docs/THREAT_MODEL.md:44,71` must remove the contradictory TLS priority |

---

## 3. Ambition-Upgraded Bridge Plan (Final v5 — Post-Ambition Rounds 1–3 & 5 Bead Refinement Rounds)

Every gap below specifies concrete files/symbols, target architecture, mathematical/algorithmic strategy, quantitative success criteria, companion tests with structured logging, and dependencies. All items map 1-to-1 to self-contained beads created/updated via `br`.

---

### Pillar A (Critical): Fork Safety, CI Resurrection, 89/89 Upstream Tcl Qualification & `v0.4.0` Release

#### Gap #1 (Critical — `NO_BEAD`): Eliminate Multi-Threaded `libc::fork()` UB Under `WriterPool` + `mimalloc`
- **Current state:** `crates/fr-server/src/main.rs:24,6658` installs `mimalloc::MiMalloc` globally and unconditionally spawns 2 `WriterPool` worker threads (`fr-writer-0`, `fr-writer-1`), plus `replica-resolver` DNS threads (`L42572`). `crates/fr-runtime/src/lib.rs:62028` (`spawn_rdb_bgsave`) and `L62811` (`spawn_aof_rewrite`) invoke `unsafe { libc::fork() }` under a false single-threaded safety comment and run full Rust `mimalloc` allocations, RDB/AOF encoding, LZF compression, and RaptorQ encoding in the child without `exec()`.
- **Target state:** **Mathematically enforced single-threaded `fork()` boundary (`Threads: == 1` in `/proc/self/status`).**
  1. Replace always-on `WriterPool` threads in the default single-threaded `mio` server with non-blocking `mio` incremental write draining (with bounded per-tick fairness quanta) + optional single-thread `io_uring` `BatchWriter`, eliminating permanent background threads completely from the default path.
  2. Replace ad-hoc `replica-resolver` threads during `fork()` windows with either a pre-fork drain+join barrier or a dedicated helper subprocess (`fork`+`exec` or pre-spawned IPC resolver before any keyspace exists).
  3. Add a mandatory pre-fork safety gate (`assert_single_threaded_before_fork()` reading `/proc/self/status` `Threads:` on Linux) that refuses `fork()` (falling back safely or failing closed in tests/debug) if `Threads != 1`, converting silent deadlock UB into a hard, testable invariant.
- **Success criteria:**
  - [ ] `frankenredis` default mode reports `Threads: 1` in `/proc/self/status` during steady-state serving and at every `spawn_rdb_bgsave` / `spawn_aof_rewrite` call.
  - [ ] Stress test: 50 concurrent TCP clients saturating large writes (`64 KiB` replies + slow readers triggering backpressure) while firing 20 consecutive `BGSAVE` + `BGREWRITEAOF` cycles under `mimalloc` completes with 0 deadlocks, 0 hangs, 0 corrupt snapshots, and exact digest parity.
  - [ ] A/B latency/throughput check on `release-perf` proves removing `WriterPool` does not regress `p99` or throughput beyond null band.
- **Complexity:** L | **Vision goals served:** #4, #7.

#### Gap #2 (Critical — Partial `gng9g` + `NO_BEAD`): Close Complete Upstream Redis 7.2.4 External-Mode Tcl Suite (`89/89` Units Green)
- **Current state:** Best committed receipt is `v0.1.2` (`13/89` default, `21/89` `--tags -slow`, 16 errors); `v0.2.0` stopped at `56/89`; `v0.3.0` had no receipts. `0491408fe` fixed 5 `v0.3.0` blockers on `main`, but `frankenredis-gng9g` STILL fails live today (`DBSIZE` hits 0 in 100ms with 0 `expire-cycle` latency samples), local `upstream_redis_tcl_fidelity.py` fails its SHA check because `legacy_redis_code/redis` has no `.git`, and units 57–89 remain completely unqualified.
- **Target state:**
  1. **Diagnose & fix `frankenredis-gng9g`:** Determine whether `DBSIZE` lazily purges expired keys before `run_server_cron_active_expire_cycle` fires or whether fast-cycle expiry drops outside timed bounds; align active-expire cadence + `DBSIZE` behavior + `expire-cycle` latency sampling with upstream `expire.c:311-313` so `unit/latency-monitor.tcl` passes 100%.
  2. **Harden local & CI Tcl runners (`scripts/upstream_redis_tcl_fidelity.py`, `scripts/upstream_redis_tcl_full.py`):** Support verifying Redis 7.2.4 source integrity via either exact git commit SHA (`d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7`) OR a pinned content-tree manifest SHA-256 when `legacy_redis_code/redis` is a non-git checkout (failing closed on any mismatch), plus a `--unit-isolate` triage mode for fast bisection while keeping stock unmodified sequential mode for release qualification.
  3. **Triage & fix every remaining failure across all 89 default units** (both `--tags -slow` external-CI slice and full default 89/89 run) on BOTH `--profile release-perf` and `debug` builds.
  4. **Commit durable receipts** (`artifacts/upstream_redis_tcl_full/report.json`, `runtest.log`, `provenance.json`) with `completed_unit_count == expected_unit_count == 89`, `anti_vacuity_ok == true`, `suite_passed == true`.
- **Success criteria:**
  - [ ] `scripts/upstream_redis_tcl_fidelity.py` passes `72/72` locally and in CI.
  - [ ] `scripts/upstream_redis_tcl_full.py` completes `89/89` units with `anti_vacuity_ok == true` and `suite_passed == true` on `--profile release-perf` and `debug`.
  - [ ] `unit/latency-monitor.tcl` (`LATENCY of expire events` + `LATENCY GRAPH expire-cycle`) passes green.
- **Dependencies:** Gap #1 (fork safety needed for persistence Tcl units), Gap #4 (`SCRIPT KILL` / `xpcall` Tcl tests).
- **Complexity:** XL | **Vision goals served:** #2, #17.

#### Gap #3 (Critical — `NO_BEAD`): Resurrect & Harden GitHub Actions CI + Cut Qualified `v0.4.0` Release
- **Current state:** GitHub Actions is disabled (`enabled: false`); zero runs since Oct 8 (20/20 prior runs red); `.github/workflows/upstream-redis-7.2.4-full.yml:141-174` unconditionally fails even when `enforce=false` and builds debug; `live-conformance-gates.yml` skips G5 benchmark gate on push/PR and has stale comment `2qwr3`; `v0.3.0` is 122 commits behind `main`; Issues `#1` and `#3` are stale.
- **Target state:**
  1. Fix `.github/workflows/upstream-redis-7.2.4-full.yml`: build `--profile release-perf` (with optional debug matrix leg), keep `Verify complete upstream suite verdict` non-blocking when `enforce=false` (publishing full report/log artifacts cleanly) and strictly blocking when `enforce=true`.
  2. Fix `.github/workflows/live-conformance-gates.yml`: remove stale `2qwr3` comment, ensure G1–G7 pass green on `main`, wire `scripts/doc_truth_gate.py`, and run a fast deterministic benchmark smoke/regression gate on PR/push (with full quiet-host ratchet on release dispatch).
  3. Re-enable GitHub Actions on `Dicklesworthstone/frankenredis` (requires repo owner/admin enablement; documented clearly as a prerequisite step) and verify green push runs.
  4. Cut and qualify **`v0.4.0`** (integrating all 122+ post-`v0.3.0` commits + Gaps #1–#2/#4/#5/#11), commit durable `artifacts/upstream_redis_tcl_full/` receipts, and update/reconcile GitHub Issues `#1` and `#3`.
- **Success criteria:**
  - [ ] Both CI workflows pass green on `main` push; `upstream-redis-7.2.4-full.yml` passes with `enforce=true`.
  - [ ] `v0.4.0` release published with signed binaries, `174/174` persistence upgrade checks (`v0.3.0 -> v0.4.0`), committed `89/89` Tcl receipts, and reconciled Issues `#1` & `#3`.
- **Dependencies:** Gaps #1, #2, #4, #5, #11.
- **Complexity:** M | **Vision goals served:** #3, #5.

---

### Pillar B (Major): Lua VM Hardening, Security Defenses & Sentinel Completeness

#### Gap #4 (Major — `NO_BEAD`): Hardened Lua 5.1 VM (`SCRIPT KILL` Uncatchability, Memory Limit, `xpcall`/`__len`/`gcinfo`, Continuation-Frame `yield`)
- **Current state:** `pcall`/`xpcall` (`crates/fr-command/src/lua_eval.rs:11592-11712`) catch `SCRIPT KILL`; zero per-script memory limit (OOM DoS); `xpcall` returns `err_val` instead of `nil` when handler returns nothing (`L11693-11695`); `UnaryOp::Len` (`L7916-7928`) rejects userdata `__len`; `gcinfo()`/`collectgarbage("count")` return hardcoded `32.0` (`L13670,13714`); `coroutine.yield` fails inside nested blocks/functions/expressions (`L6565-6760,12673-12704`).
- **Target state:**
  1. **Typed `LuaError` enum separating `Runtime(LuaValue)` from `Abort(LuaAbortReason::{Killed, TimedOut, MemoryExceeded})`:** Make `pcall`/`xpcall` ONLY catch `LuaError::Runtime`; `LuaError::Abort` unwinds structurally through EVERY frame and cannot be intercepted.
  2. **Incremental byte-accurate Lua memory accounting:** Track every string, table bucket/array resize, closure, upvalue, and coroutine stack in `LuaState::memory_bytes`, enforce configurable `lua-memory-limit` (plus integration with server `maxmemory`), and wire `collectgarbage("count")` & `gcinfo()` to report real tracked KiB.
  3. **Exact Lua 5.1 parity fixes:** Fix `xpcall` empty-handler return (`false, nil`), invoke `__len` metamethod on `LuaValue::Userdata`, and refactor coroutine execution to use explicit resumable evaluation frames so `coroutine.yield` works inside nested `if`/`while`/`for` blocks and Lua helper calls (failing cleanly only across real C-builtin/metamethod boundaries, matching Lua 5.1).
- **Success criteria:**
  - [ ] `EVAL "return pcall(function() while true do end end)" 0` killed via `SCRIPT KILL` returns `-ERR Script killed by user with SCRIPT KILL...` (never `[false, ...]`), both in unit test and live TCP e2e.
  - [ ] Memory-bomb script (`local s='a' for i=1,30 do s=s..s end`) aborts cleanly with OOM error without OOM-killing server; `collectgarbage("count")` scales monotonically with allocated tables/strings.
  - [ ] `xpcall(function() error('x') end, function() end)` returns `[false, nil]`; `newproxy(true)` with `__len` returns metamethod result; nested-block/helper-call `coroutine.yield` passes differential tests against stock Redis 7.2.4.
- **Complexity:** L | **Vision goals served:** #12.

#### Gap #5 (Major — `NO_BEAD`): Security Hardening — `AUTH` Brute-Force Backoff & Fail-Closed `tls-port`
- **Current state:** `docs/THREAT_MODEL.md:70` lists `AUTH` brute-force rate limiting as Priority #1 High (0 code); `crates/fr-runtime/src/lib.rs:60194` silently accepts `CONFIG SET tls-port 6380` with `+OK` despite wire TLS being permanently WONTFIX (`xzdbc`).
- **Target state:**
  1. Implement deterministic, bounded per-IP / per-session exponential backoff / token-bucket throttling on failed `AUTH` and `HELLO ... AUTH` attempts in `Mode::Hardened` (preserving byte-exact strict mode behavior in `Mode::Strict`), recording every throttled attempt as `ThreatClass::AuthPolicyConfusion` in `threat-ledger.jsonl` with zero plaintext password leakage.
  2. Make `CONFIG SET tls-port <nonzero>` (and startup `--tls-port <nonzero>`) fail closed with a clear Redis-format error explaining that wire TLS is delegated to the operational layer (`stunnel`/`spiped`/reverse proxy) while continuing to accept `tls-port 0` for Redis 7.2.4 config compatibility (updating `config_set_validation_differ.py` allowlist explicitly if needed — never silently weakening it!).
- **Success criteria:**
  - [ ] Hardened-mode TCP e2e test shows repeated failed `AUTH` attempts trigger bounded backoff and emit `fr_threat_ledger_v1` rows with redacted digests; strict mode remains 100% parity-compatible.
  - [ ] `CONFIG SET tls-port 6380` fails closed with clear diagnostic; `CONFIG SET tls-port 0` succeeds.
- **Complexity:** S | **Vision goals served:** #6, #13, #20.

#### Gap #8 (Major — `NO_BEAD`): Complete Sentinel Notification Script Event Coverage
- **Current state:** `SentinelState::run_pending_scripts` (`crates/fr-sentinel/src/lib.rs:712-809`) executes scripts, but only 4 sites enqueue notification scripts.
- **Target state:** Wire `queue_notification_script` across the full Redis Sentinel event catalog (`+monitor`, `-monitor`, `+set`, `+reset-master`, `+sdown`, `-sdown`, `+odown`, `-odown`, `+new-epoch`, `+try-failover`, `+elected-leader`, `+failover-state-*`, `+selected-slave`, `+failover-end`, `+switch-master`, `+slave`, `+sentinel`, `+reboot`, `+tilt`, `-tilt`), matching upstream `sentinelEvent()` argument ordering (`<event-type> <event-description>`).
- **Success criteria:**
  - [ ] Unit tests + 3-sentinel quorum-2 TCP e2e failover test capture every emitted notification and client-reconfig script invocation in an append-only log file and assert exact event sequence and arguments.
- **Complexity:** M | **Vision goals served:** #10.

---

### Pillar C (Major): Deterministic Simulation Testing (DST) + Live Cluster Bus Coordination + Full-Chain RaptorQ 2.x

#### Gap #6 (Major — Decomposes Deferred `frankenredis-3hn7d`): Live Cluster Bus Coordination + FoundationDB-Style Deterministic Simulation Testing (DST)
- **Current state:** `crates/fr-protocol/src/cluster_bus.rs` has 0 production callers; `CLUSTER MEET`/`FAILOVER` return unsupported errors; `LINKS` returns `[]`; `FORGET` has no 60s ban/gossip; no shard pub/sub routing; no DST harness for replication/Sentinel/cluster consensus.
- **Target state:**
  1. **Pure-functional Cluster Coordination FSM (`ClusterBusFsm`):** Extract gossip table, `PING`/`PONG`/`MEET`/`UPDATE`/`FAIL`/`FAILOVER_AUTH_REQUEST`/`FAILOVER_AUTH_ACK`/`PUBLISH`/`PUBLISHSHARD` state transitions, `PFAIL` → majority `FAIL` quorum detector, 60s `CLUSTER FORGET` ban table, Raft-style epoch election, and slot-ownership conflict resolution behind a deterministic clock/transport trait.
  2. **Deterministic Simulation Testing (DST) Harness (shared across Cluster Bus, Sentinel, and Replication):** Seeded PRNG network simulator injecting packet loss, reordering, latency spikes, asymmetric partitions, clock skew, and mid-failover node crashes across 10,000+ schedules, asserting: (a) at-most-one primary per slot/epoch (zero split-brain), (b) zero loss of `WAIT`/`WAITAOF`-acknowledged writes across failover, (c) monotonic config epochs, (d) bounded gossip convergence post-heal, (e) deterministic shrinking of any failing seed to a replayable JSON fixture.
  3. **Wire `fr-protocol::cluster_bus` into `fr-server` TCP event loop:** Bind `port + 10000` (or `cluster-bus-port`), maintain non-blocking peer bus links (`CLUSTER LINKS`), implement live `CLUSTER MEET`, `CLUSTER FORGET` (with 60s ban + gossip), `CLUSTER BUMPEPOCH` (consensus), `CLUSTER FAILOVER [FORCE|TAKEOVER]`, `CLUSTER COUNT-FAILURE-REPORTS`, `CLUSTER INFO` live counters, automatic failover after `cluster-node-timeout`, and cross-node `SPUBLISH` shard pub/sub routing.
- **Success criteria:**
  - [ ] 10,000-seed DST suite runs green with 0 invariant violations across Cluster, Sentinel, and Replication.
  - [ ] Multi-node TCP e2e tests prove 3-primary + 3-replica dynamic cluster bootstrap via `CLUSTER MEET`, automatic failover on primary kill, manual `CLUSTER FAILOVER`, `CLUSTER FORGET` 60s ban, and cross-node `SSUBSCRIBE`/`SPUBLISH`.
- **Dependencies:** Gap #1 (fork safety during cluster snapshots), existing `frankenredis-3hn7d` (un-defer & decompose as parent epic).
- **Complexity:** XL | **Vision goals served:** #9, #10, #11.

#### Gap #7 (Major — `NO_BEAD`, Closes Issue #1): Execute `raptorq 1.8.1 → 2.x` Dual-Codec Migration + Segmented Incremental AOF FEC
- **Current state:** `raptorq` pinned at `1.8.1`; 3-phase migration in `docs/RAPTORQ_2X_MIGRATION.md` unexecuted; live `*.incr.aof` files lack live RaptorQ protection; `COMPREHENSIVE_SPEC §19` specifies `blake3:` vs actual `sha256:`.
- **Target state:**
  1. **Execute 3-phase dual-codec `raptorq 1.8.1 → 2.x` migration (`fr-fec`):** Retain `raptorq1` read-only decoder for legacy `raptorq-1.8.1` envelopes while encoding new v2 sidecars with `raptorq 2.x` (RFC 6330 compliant `PayloadId`), verified by cross-version forward/backward scrub and corruption-recovery drills across all 137+ checked-in artifact sidecars + fresh RDB/AOF snapshots.
  2. **Checkpoint-segmented rolling RaptorQ protection for incremental AOF (`*.incr.aof`):** Protect sealed/rotated incremental AOF segments and periodic background checkpoints with non-blocking authenticated `.generation.json` + v2 chunked repair symbols, documenting exact RFC 6330 recovery-failure bounds ($P_{\text{fail}} \le 2^{-8 K_{\text{repair}}}$) and ensuring zero foreground write stalls.
  3. Reconcile `COMPREHENSIVE_SPEC §19` (`sha256:` normalization), `README.md:1145,1743` (honest documentation of live startup preflight recovery vs opt-in `rdb-fec`), and close GitHub Issue `#1`.
- **Success criteria:**
  - [ ] All 4 verification items in `docs/RAPTORQ_2X_MIGRATION.md` pass; legacy `1.8.1` and new `2.x` sidecars both pass scrub & in-place corruption recovery drills.
  - [ ] Crash-injection test corrupts a sealed incremental AOF segment and verifies authenticated recovery restores 100% of committed keys with a `Committed` v2 recovery receipt.
- **Complexity:** L | **Vision goals served:** #8.

---

### Pillar D (Major): Performance Dominance, Sub-Redis Memory, Calibrated `used_memory`, DLRC Tail Governor & Clean Architecture

#### Gap #9 (Major — Connects to `vibu6`, `g3z6n`, `gu5nf`, `hgqyu`, `vag28` + `NO_BEAD`): Eliminate `O(chunks²)` Large-Value Zero-Fill, Single-Pass `RESTORE` (`>= 1.15x`), Sub-Redis Small-Collection RAM (`<= 0.95x`), Calibrated `used_memory`, & Quiet-Host Ratchet Recovery
- **Current state:** Ratcheted matrix `FAIL` (`0.952x`, 7W/6L/2N); `continue_large_plain_set_read` (`fr-server/src/main.rs:8563-8571`) zero-fills up to 256 KiB per short read (`O(chunks²)`) and misses `SET EX/PX/NX`, pipelined `SET`, `HSET`/`LPUSH`/`APPEND`; collection `RESTORE` decode `0.61x`; small collections double-indirected (`1.08–1.24x` VmRSS); `used_memory` diverges sharply from `VmRSS`; 4/8 Spec §17 SLOs blocked; single-core `redis-benchmark` caps P=1 at ~75k ops/s.
- **Target state:**
  1. **Generalized Zero-Re-Zero-Fill `DirectBulkAccumulator` (`fr-server`):** Eliminate `state.value.resize(old_len + want, 0)` + `truncate()` re-zero-filling; read into a fixed reusable 64 KiB scratch buffer and `extend_from_slice` into pre-reserved capacity (or single-pass incremental fill cursor without truncating zeroed tail), generalized across `SET` (all options), pipelined `SET`, `MSET`, `HSET`, `LPUSH`, `RPUSH`, `APPEND`, `SETRANGE`, and `RESTORE`. Target: `64 KB–256 KB SET >= 1.00x` vs Redis 7.2.4!
  2. **Single-Pass Zero-Copy Verified-Span Collection `RESTORE` (`fr-persist` + `fr-store`):** Validate CRC64 + listpack/intset bounds in one linear pass and retain the verified compact buffer directly without intermediate Rust struct unpacking/re-packing, promoting lazily only on mutation. Target: collection `RESTORE` from `0.61x` → **`>= 1.15x`** vs Redis 7.2.4 under dual-null same-invocation A/B!
  3. **Single-Indirection Compact Flex-Buffer `PackedBlob` (`fr-store`):** Collapse `Entry (40B) -> Box<Enum (32-40B)> -> Vec<u8>` into a single `Box<[u8]>` allocation carrying an 8-byte inline header prefix (count, encoding tag, flags) + contiguous packed payload bytes in 100% safe Rust. Target: small-collection `VmRSS <= 0.95x` Redis 7.2.4 across hashes, sets, zsets, lists, and streams!
  4. **Calibrated `used_memory` ↔ `VmRSS` Accounting (`fr-store` + `fr-runtime`):** Model mimalloc size-class allocation overhead + `KeyDict` arena chunks + client/backlog/Lua buffers, validated against `/proc/self/status` `VmRSS` within `±10%` across 6 workload classes so `maxmemory` eviction reliably protects host RAM.
  5. **Multi-Threaded Load Client in `fr-bench` + Quiet-Host `--profile release-perf` Ratchet + Spec §17 All-8-SLOs (`vibu6`, `g3z6n`):** Add `--client-threads` to `fr-bench` to eliminate the 75k ops/s client ceiling; add TTL-sweep, AOF-append, and replication-lag SLO benchmark harnesses to unblock Spec §17 SLOs #3–#6; execute controlled quiet-host `--profile release-perf` re-baseline (`vibu6`) and mixed-workload command-mix telemetry (`g3z6n`), turning the ratcheted matrix from `0.952x FAIL` to **`>= 1.10x PASS`** with 100% ELF-SHA256 + dual-null provenance!
- **Success criteria:**
  - [ ] Same-invocation dual-null A/B vs Redis 7.2.4: `64 KB–256 KB SET >= 1.00x`, collection `RESTORE >= 1.15x`, small-collection `VmRSS <= 0.95x` across all 5 collection families, `used_memory / VmRSS` within `[0.90, 1.10]`.
  - [ ] Quiet-host `--profile release-perf` ratcheted matrix passes `benchmark_gate.sh` with zero regressions and all 8 Spec §17 SLOs measured & passing.
- **Complexity:** XL | **Vision goals served:** #14, #15, #16.

#### Gap #10 (Major — `NO_BEAD`): Wire Genuine Amortized DLRC Tail-Latency Governor, Clean Dead Production Deps (`icu_*`, `ecosystem`), & Reconcile `DEBUG` Surface
- **Current state:** `fr-eventloop` phase/budget model dead in `fr-server` (`plan_tick(0,0,...)` only yields `10 ms`); `icu_collator`/`icu_locale_core` are dead production `[dependencies]` in `fr-command/Cargo.toml:11-12`; `fr-runtime::ecosystem` traits are empty/unused (`L68681-68692`); 4 `DEBUG HELP` commands (`CRASH-AND-RECOVER`, `MALLCTL`, `MALLCTL-STR`, `RESTART`) return `unknown subcommand` and 16 subcommands are undocumented stubs.
- **Target state:**
  1. **Amortized DLRC Governor in `fr-server`:** Wire `TickBudget` accept/read/command/active-expire micro-budgets into `fr-server`'s `mio` tick boundary (zero per-command syscall overhead: check elapsed/count once per connection batch) with fair round-robin yielding so a single pipelined flood client cannot blow out `p99` for interactive clients, and retire/delete truly unused offline validators (or separate them clearly into `fr-eventloop::offline_validators`).
  2. **Dependency & dead-code hygiene:** Move `icu_collator` and `icu_locale_core` from `[dependencies]` to `[dev-dependencies]` in `crates/fr-command/Cargo.toml` (gating `sort_alpha_compare` ICU helpers under `#[cfg(any(test, feature = "bench-reference"))]`); remove dead `fr-runtime::ecosystem` stub traits (documented rejected in `UPGRADE_LOG.md`).
  3. **Reconcile `DEBUG` surface:** Ensure `DEBUG HELP` accurately matches implemented `DEBUG` subcommands, document every intentional stub/no-op in `DEBUG` and `SCRIPT DEBUG`, and wire `DEBUG PAUSE-CRON` / `DEBUG LOG` cleanly where trivial and useful for upstream Tcl.
- **Success criteria:**
  - [ ] Multi-client fairness benchmark proves interactive `GET` `p99` stays bounded under a concurrent `pipeline=128` flood client with zero single-client throughput regression.
  - [ ] `cargo tree -p fr-server` shows zero `icu_collator` / `icu_locale_core` in production build graph.
  - [ ] Every subcommand listed in `DEBUG HELP` either executes or returns an explicit, accurate Redis-compatible diagnostic (zero accidental `unknown subcommand` drift).
- **Complexity:** M | **Vision goals served:** #14, #17, #18.

#### Gap #11 (Major — `NO_BEAD`): Eliminate All 25 Doc/Config Contradictions & Ship Automated `scripts/doc_truth_gate.py` CI Gate
- **Current state:** 25 concrete factual errors/contradictions across `README.md`, `AGENTS.md`, `CHANGELOG.md`, `SENTINEL_SPEC.md`, `docs/THREAT_MODEL.md`, `docs/planning/*`, `docs/BENCH_METHODOLOGY.md`, `UPGRADE_LOG.md`, `fr-simd/src/lib.rs` / `fr-uring/Cargo.toml` comments, and `.gitignore:228` (citing nonexistent `scripts/untracked_compiled_sources_gate.py`).
- **Target state:**
  1. Fix all 25 verified discrepancies in-place (accurate fenced-unsafe badge + exact `unsafe` counts; accurate `[profile.release]`; unified Sentinel/ACL/INFO/RaptorQ/memory/64KB-SET status; remove contradictory TLS Priority #2 & password-padding Priority #5 from `docs/THREAT_MODEL.md`; remove contradictory "zero stubs" / "no exclusions" claims from `FEATURE_PARITY.md` & `PARITY-COVERAGE.md`; consolidate duplicate `UPGRADE_LOG.md`; add mandatory `RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR` to `README.md` validation commands; update `CHANGELOG.md` header and `fr-bench` 15-workload / 5,076-fixture / 16-crate counts; fix `CLIENT LIST` lowercase `b` flag; fix `.gitignore:228` nonexistent script reference).
  2. Ship **`scripts/doc_truth_gate.py`** wired into `.github/workflows/live-conformance-gates.yml` that mechanically verifies: crate count & names vs `Cargo.toml`, `unsafe` site/crate counts vs AST/source scan, `[profile.release]` presence, `fr-bench` workload count, `fuzz/` target count, fixture case/file counts, `SENTINEL`/`THREAT_MODEL` contradiction checks, zero nonexistent script/source path citations across docs & `.gitignore`, and zero new scorecard `KEEP` rows lacking ELF SHA-256 + dual-null CI provenance!
- **Success criteria:**
  - [ ] `python3 scripts/doc_truth_gate.py` passes exit 0 with planted-negative self-tests proving each invariant catches drift.
  - [ ] Zero contradictions remain across all project documentation.
- **Dependencies:** Runs in parallel; final refresh runs after Gaps #1–#10 land before `v0.4.0`.
- **Complexity:** M | **Vision goals served:** #19.

---

## 4. Bridge Dependency Graph

```mermaid
flowchart TD
    G1["Gap #1: Single-Thread Fork Safety (Eliminate WriterPool+mimalloc UB)"]
    G4["Gap #4: Hardened Lua 5.1 VM (SCRIPT KILL, Memory Limit, yield)"]
    G5["Gap #5: Security Hardening (AUTH Backoff + Fail-Closed tls-port)"]
    G8["Gap #8: Complete Sentinel Notification Script Events"]
    G10["Gap #10: DLRC Amortized Governor + Dead Dep/DEBUG Cleanup"]
    G11["Gap #11: Fix 25 Doc/Config Contradictions + doc_truth_gate.py"]

    G2["Gap #2: 89/89 Upstream Redis 7.2.4 Tcl Green + gng9g"]
    G7["Gap #7: RaptorQ 2.x Dual-Codec + Segmented AOF FEC (Issue #1)"]
    G9["Gap #9: Zero-Re-Zero-Fill Bulk + RESTORE>=1.15x + RSS<=0.95x + Ratchet"]
    G6["Gap #6: Live Cluster Bus + 10k-Seed DST Harness (3hn7d)"]

    G3["Gap #3: Re-enable/Repair CI + Release Qualified v0.4.0"]

    G1 --> G2
    G4 --> G2
    G1 --> G7
    G1 --> G6
    G8 --> G6
    G10 --> G9
    G2 --> G3
    G5 --> G3
    G7 --> G3
    G11 --> G3
```

---

## 5. End-to-End Verification Matrix (Release Qualification Criteria)

When all Bridge Plan work is complete, every single box below must be checked with durable, machine-readable receipts:

- [ ] **Fork safety:** `/proc/self/status` `Threads: 1` verified pre-`fork()`; 20-cycle concurrent write + `BGSAVE`/`BGREWRITEAOF` stress test green under `mimalloc`.
- [ ] **Upstream Redis 7.2.4 Tcl (`d2c8a4b9`):** `89/89` units completed, `anti_vacuity_ok == true`, `suite_passed == true`, `gng9g` green, committed under `artifacts/upstream_redis_tcl_full/`.
- [ ] **GitHub Actions CI:** Enabled and green on `main` for both `live-conformance-gates.yml` (including `doc_truth_gate.py`) and `upstream-redis-7.2.4-full.yml` (`enforce=true`).
- [ ] **Lua & Security:** Uncatchable `SCRIPT KILL` across `pcall`/`xpcall`; Lua memory limit stops OOM bomb; hardened `AUTH` brute-force backoff emits redacted `threat-ledger.jsonl`; `CONFIG SET tls-port <nonzero>` fails closed.
- [ ] **Cluster & DST:** 10,000-seed DST suite (Cluster Bus + Sentinel + Replication) passes with 0 linearizability/split-brain violations; 6-node live TCP cluster e2e green.
- [ ] **RaptorQ 2.x (Issue #1 closed):** Legacy `1.8.1` + new `2.x` envelopes + segmented incremental AOF corruption-recovery drills pass with `Committed` receipts.
- [ ] **Performance & Memory:** Quiet-host `--profile release-perf` ratcheted matrix PASS (`>= 1.10x` geomean), `64 KB–256 KB SET >= 1.00x`, collection `RESTORE >= 1.15x`, small-collection `VmRSS <= 0.95x`, `used_memory / VmRSS` within `±10%`, all 8 Spec §17 SLOs measured & passing.
- [ ] **Clean tree & Docs:** `cargo tree -p fr-server` has zero dead `icu_*` deps; `scripts/doc_truth_gate.py` passes exit 0; `v0.4.0` published and Issues `#1`/`#3` closed.

---

## 6. Operationalized Bead Graph, Plan-Space Refinement Log (Rounds 1–5) & `bv` Execution Roadmap

All 11 Bridge Plan gaps are operationalized in `.beads/issues.jsonl` as **39 self-contained `rc2` beads** (`7 Epics + 32 child tasks/bugs/features/companion test suites`) cleanly wired to 4 pre-existing open/deferred beads (`frankenredis-gng9g`, `frankenredis-3hn7d`, `frankenredis-vibu6`, `frankenredis-g3z6n`).

### Complete Bead Map (7 Epics + 32 Children + 4 Wired Legacy Beads)

| Epic / Legacy Bead | Priority | Children / Scope | Blocking Dependencies |
|---|---|---|---|
| **`frankenredis-rc2-fork-safety-epic-5dn6c`** | P0 | `.1` (single-threaded `fork()` boundary: remove `WriterPool` threads + `Threads==1` gate), `.2` (companion 50-client × 20-cycle `BGSAVE`/`BGREWRITEAOF` stress suite) | `.1` ready immediately; `.2` ← `.1` |
| **`frankenredis-rc2-upstream-tcl-ci-v040-epic-6je5y`** | P0 | `.1` (hermetic Tcl runners + CI workflow fixes), `.2` (`89/89` upstream Redis 7.2.4 Tcl green + committed receipts), `.3` (re-enable CI + Issues #1/#3 + signed `v0.4.0`), `.4` (7-stage whole-system integration & chaos qualification E2E gate) | `.1` ready; `.2` ← `gng9g`, `5dn6c.1`, `6ax94.1`, `.1`; `.4` ← all Pillar A/B/D/RaptorQ/Doc companion tests; `.3` ← `.2`, `.4` |
| **`frankenredis-rc2-lua-security-sentinel-epic-6ax94`** | P1 | `.1` (P0 Lua 5.1 VM core: uncatchable `SCRIPT KILL`, byte-tracked memory limit, `xpcall`, `__len`, `gcinfo()`), `.2` (P0 companion Lua tests), `.3` (hardened `AUTH` backoff + fail-closed `tls-port`), `.4` (companion security tests), `.5` (full Sentinel notification script catalog), `.6` (companion 3-sentinel quorum-2 E2E tests), `.7` (resumable coroutine frame stack for nested `coroutine.yield`), `.8` (companion nested `coroutine.yield` tests) | `.1`, `.3`, `.5` ready; `.2`/`.7` ← `.1`; `.8` ← `.7`; `.4` ← `.3`; `.6` ← `.5` |
| **`frankenredis-rc2-cluster-bus-dst-epic-ri7xn`** | P1 | `.1` (FoundationDB-style DST harness for Replication, Sentinel, Cluster & RaptorQ), `.2` (`ClusterBusFsm` + wire `fr-protocol::cluster_bus` into `fr-server`), `.3` (10k-seed Cluster DST + 6-node live TCP cluster E2E) | `.1` ready; `.2` ← `.1`, `5dn6c.1`; `.3` ← `.2`, `6ax94.5`; blocks legacy `frankenredis-3hn7d` |
| **`frankenredis-rc2-raptorq-2x-epic-q3l7y`** | P1 | `.1` (3-phase dual-codec `raptorq 1.8.1 → 2.x` migration), `.2` (checkpoint-segmented rolling RaptorQ v2 FEC for sealed incremental AOF), `.3` (cross-version `1.8.1`/`2.x` + segmented AOF corruption-recovery drills) | `.1` ← `5dn6c.1`; `.2` ← `.1`; `.3` ← `.1`, `.2` |
| **`frankenredis-rc2-perf-memory-dlrc-epic-j6rnr`** | P1 | `.1` (generalized `DirectBulkAccumulator`), `.2` (single-pass `RESTORE >= 1.15x`), `.3` (single-indirection `PackedBlob <= 0.95x VmRSS` + calibrated `used_memory ±10%`), `.4` (amortized DLRC `TickBudget` governor + drop dead `icu_*`/`ecosystem` + reconcile `DEBUG HELP`), `.5` (quiet-host `release-perf` re-baseline + Spec §17 all-8-SLOs + retire 42 unverified KEEP claims), `.6`–`.9` (dedicated companion test suites for `.1`–`.4`), `.10` (`fr-bench --client-threads` + 4 Spec §17 SLO harnesses) | `.1`–`.4`, `.10` ready immediately; `.6`–`.9` ← `.1`–`.4`; `.5` ← `.1`–`.4`, `.6`–`.10`; `.10` blocks legacy `frankenredis-g3z6n`; `.5` blocks legacy `frankenredis-vibu6` |
| **`frankenredis-rc2-doc-truth-epic-b5p7x`** | P1 | `.1` (reconcile all 25 verified doc & `.gitignore` contradictions), `.2` (`scripts/doc_truth_gate.py` with planted-negative `--self-test` + CI wiring) | `.1` ready; `.2` ← `.1` |
| **Wired Pre-Existing Beads** | P0–P4 | `frankenredis-gng9g` (upgraded `P2 → P0` with Dec 10 empirical diagnosis; blocks `6je5y.2`), `frankenredis-3hn7d` (blocked by `ri7xn.3`), `frankenredis-vibu6` (blocked by `j6rnr.5`), `frankenredis-g3z6n` (blocked by `j6rnr.10`) | Zero cycles (`br dep cycles` verified clean) |

### Plan-Space Refinement Log (5 Rounds to Zero-Flag Convergence)

1. **Round 1 (Parallelism & Whole-System Verification):** Split `fr-bench --client-threads` + Spec §17 SLO harness construction (`j6rnr.10`) out of quiet-host ratification (`j6rnr.5`) so harness engineering starts immediately in parallel and unblocks `frankenredis-g3z6n`; added dedicated companion test beads (`.6`–`.9`) for every performance/memory lever; added the 7-stage unified whole-system integration & chaos qualification E2E gate (`6je5y.4`) gating `v0.4.0`.
2. **Round 2 (Priority Hygiene & Release Decoupling):** Upgraded `frankenredis-gng9g` from `P2` to `P0` (eliminating priority inversion under `P0` `6je5y.2`) and appended live Dec 10 reproduction diagnostics; explicitly decoupled Cluster Bus + DST (`ri7xn.*`, `v0.5.0`/`v1.0.0-rc`) from `v0.4.0` release gating (`6je5y.3`) so `v0.4.0` ships promptly once safety, 89/89 Tcl, security, RaptorQ 2.x, and doc-truth gates pass.
3. **Round 3 (Scope Isolation & Atomic CI Rollout):** Split nested-frame `coroutine.yield` (`6ax94.7` + companion `6ax94.8`, P1) out of P0 Lua VM security/Tcl core (`6ax94.1`) so `SCRIPT KILL` uncatchability and Lua memory limits never wait on coroutine frame refactoring; added sequencing guard on `b5p7x.2` requiring `doc_truth_gate.py` CI wiring in the same commit.
4. **Round 4 (Self-Containment, Zero-Placeholder Hygiene & 25th Drift):** Replaced every remaining internal planning placeholder (`T13`, `T14`, `T18`, `T21`, `T22`, `rc2-*` slugs) across 14 beads with canonical `frankenredis-rc2-*` IDs; removed the `nested coroutine.yield` overlap from `6ax94.2` (explicitly referencing `6ax94.8`); added explicit structured logging/telemetry clauses to `6ax94.7`, `j6rnr`, and `j6rnr.1`; added verified drift #25 (`.gitignore:228` referencing nonexistent `scripts/untracked_compiled_sources_gate.py`) to `b5p7x.1` & `b5p7x.2`.
5. **Round 5 (Convergence Verification):** Re-audited all 39 `rc2` beads across descriptions, acceptance criteria, notes, dependency targets, priority monotonicity, structured logging, and cycle freedom (`br dep cycles`): **0 flags, 0 broken targets, 0 priority inversions, 0 cycles.**

### `bv --robot-triage` Recommended Execution Order (Top Actionable Frontier)

Running `bv --robot-triage` on the converged 3,469-node graph (`52` non-closed, `22` immediately actionable, `0` cycles) identifies the highest-leverage immediate starting picks:
1. **`frankenredis-rc2-fork-safety-epic-5dn6c.1` (P0, score 0.485):** Eliminate multi-threaded `libc::fork()` UB (`WriterPool` + `mimalloc`) — PageRank 100%, unblocks fork stress gate, 89/89 Tcl, RaptorQ 2.x, and Cluster Bus.
2. **`frankenredis-rc2-lua-security-sentinel-epic-6ax94.1` (P0, score 0.407):** Harden Lua 5.1 VM core (uncatchable `SCRIPT KILL`, `lua-memory-limit`, `xpcall`/`__len`/`gcinfo()`) — PageRank 71%, unblocks 89/89 Tcl and nested `coroutine.yield`.
3. **Parallel P0 Tcl Readiness:** `frankenredis-gng9g` (`expire-cycle` latency sampling) + `frankenredis-rc2-upstream-tcl-ci-v040-epic-6je5y.1` (hermetic Tcl runners + workflow fixes) — together with #1 and #2, immediately unblock `6je5y.2` (`89/89` Tcl green).
4. **Parallel P1 High-Leverage Tracks:** `6ax94.5` (Sentinel notification script catalog, score 0.298), `j6rnr.10` (`fr-bench --client-threads` + Spec §17 SLO harnesses, score 0.298), `j6rnr.1`–`.4` (bulk streaming, single-pass `RESTORE`, `PackedBlob` RAM, DLRC governor + dead dep cleanup, scores 0.280–0.282), `6ax94.3` (AUTH backoff + fail-closed `tls-port`, score 0.246), `b5p7x.1` (25 doc/config contradictions, score 0.246), and `ri7xn.1` (FoundationDB-style DST harness).
