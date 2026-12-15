# FrankenRedis — Comprehensive Reality Check & Bridge Plan

## Decision on 2026-12-14 (`rc4` — End-to-End Audit at `HEAD f361a107f`)

**HOLD THE RELEASE — AND FIX `main` COMPILATION IMMEDIATELY.** FrankenRedis made real, verifiable engineering progress between 2026-12-12 (`b11e691bf`) and 2026-12-14 (`f361a107f`): Linux fork safety is genuinely fixed, RaptorQ 2.x dual-codec + rolling segmented AOF FEC shipped (`q3l7y`), live 3-monitor Sentinel topology failover (`sentinel_differ.py --topology`) and multi-node Cluster replica migration (`cluster_admin_parity_gate.py --migration`) both pass against Redis 7.2.4, memory calibration passes anonymous-RSS bounds (`0.36x–0.92x`), and major P0/P1 defects (quoted functions, GEO `COUNT ANY`, tracking evictions, `DUMP`/`RESTORE` field TTLs, `CONFIG` defaults, blocking list timeouts, `CLIENT PAUSE` basics) moved substantially forward.

**Yet the project is NOT release-ready — and currently does NOT even compile cleanly across all workspace targets on `main`.** Four separate realities diverge sharply:

| Layer | Identity / SHA-256 | Ground-Truth Status on 2026-12-14 |
|---|---|---|
| **Shipped release `v0.3.0`** | Tag `9ab8fc6c7` / published ELF `f6082e1a…` | **292 commits behind `main`**. Lacks RaptorQ 2.x, fork guard, quoted-function fix, Lua debugger, cluster bus migration, Sentinel consensus hardening, and all RC2/RC3 fixes. |
| **Local prebuilt `release-perf` binary** | `target/release-perf/frankenredis` `72c3551d40dc6d9cce474e40b54b216153b5461952a538c7f726a8e3888320bf` (built Dec 13 22:48 from `c5925fa18`, **17 commits behind `HEAD`**) | **Passes 17 live/static gates** (incl. `sentinel_differ --topology`, `cluster_admin_parity_gate --migration`, `raptorq_artifact_gate` 81/81, `dump_restore_differ --field-ttl`, `blocking_fairness_gate` 185/185, `geo_boundary_gate`, `config_defaults_gate`, `client_pause_lifecycle_gate`, `hardened_budget_boundary_gate`, `file_access_diagnostics_gate`, `redis_cli_smoke_test` 33/33). **Fails 4 live gates** (`lua_debug_differ` 5 repeat cases, `frame_rejection_audit_gate` `partial_mset_client_limit`, `lazyfree_lifecycle_gate` 10 strict + 10 hardened `cache-flush` diffs, `test_fr_status` `ledger-disabled`). |
| **Source `main` `HEAD`** | `f361a107f63f9a121aa18eb6b210989e45acce66` (**16 crates**, **54** tracked `src/*.rs` files, **552,309 LOC**; **388** crate `.rs` files / **678,949 LOC**) | **FAILS `cargo check -j 2 --workspace --all-targets` via fail-closed `rch`** (exit 101 on worker `vmi1152480`): commit `5fcf8d441` added a test at `crates/fr-runtime/src/lib.rs:124371-124372` calling `Store::new()` and `preserve_store_load_context(...)` without importing them into `mod tests` (`E0433`, `E0425`). Zero compiled binaries or remote `cargo test` runs exist for any of the 17 commits `c5925fa18..f361a107f`. |
| **Disk/tracked qualification receipts (`artifacts/`)** | **4 different ELF SHA-256s**: `319d8dad` (Oct 2 Tcl `v0.1.0`), `5e99e0e8` (Dec 12 invalid SLO), `77178c6c` (Dec 12 qual), `3b493211` (Dec 13 memory) | **ZERO receipts match `HEAD` (`f361a107f`) or even `72c3551d`.** Tracked `artifacts/upstream_redis_tcl_full/report.json` is still Oct 2 (`10/89` units, 2 errors, `suite_passed: false`). `tclsh` is absent on this host. |

### Honest Answers to the Five Phase-1 Reality-Check Questions

1. **Where does the project genuinely stand relative to its full stated vision?**
   Roughly **75–80% of the functional core is genuinely built and working**, **~30% of the release-qualification, security-boundary, and statistical-integrity envelope is hollow or broken**, and **`main` HEAD currently fails to compile its own test suite**. The gap between "impressive engineering prototype passing targeted probes" and "bulletproof, audited, drop-in Redis 7.2.4 replacement with honest release qualification and verified performance" is concentrated in seven specific fault lines documented below.
2. **Are there `NO_BEAD` gaps? Which ones?**
   **YES — 16 substantive `NO_BEAD` gaps (including 3 P0 safety/build/release gaps and 8 P1 defects)** were absent from the 39 non-closed beads (`3,479` closed / `15` open / `16` in_progress / `2` blocked / `6` deferred; `br ready` = **0**!). Highlights:
   - `HEAD` compilation failure in `fr-runtime/src/lib.rs:124371-124372` (`E0433`/`E0425`, commit `5fcf8d441`) and 17-commit unbuilt/untested backlog.
   - **Critical Lua 5.1 OOM bomb & memory-accounting bypass** (`lua_eval.rs:15103-15116`: `table.insert(t, 1e8, 1)` charges 32 bytes then allocates GiBs; `rawset`/`string.gsub`/`string.format`/`cjson`/`cmsgpack`/`struct`/`redis.call` uncharged; monotonic-only counter never decrements and `collectgarbage("collect")` is a `0.0` stub; `set_memory_limit_bytes` has zero non-test callers, contradicting `THREAT_MODEL.md:58`'s `maxmemory` clamp claim; `os` table completely absent, contradicting `THREAT_MODEL.md:61`).
   - **TLS silent plaintext downgrade hole**: all 19 non-`tls-port` `tls-*` settings (`tls-replication yes`, `tls-cluster yes`, `tls-cert-file`, ...) and `cluster-announce-tls-port 6380` return `+OK` while serving plaintext (and advertising `tls-port=6380` in cluster metadata!), while `Runtime::apply_tls_config` (`fr-runtime/src/lib.rs:14148`) is dead outside tests so `tls-port` rejection writes zero threat-ledger events.
   - **Per-tick 5 MiB threat-ledger CPU/RAM storm & durability gaps**: `flush_threat_ledger()` (`fr-runtime/src/lib.rs:10981-11018`) serializes up to 10,000 events *before* `open()` on every event-loop tick inside the `eventloop_duration_aof_sum` timer (`fr-server/src/main.rs:7702-7712`); no `0600` mode, no `sync_data`, torn-write retry duplication, unbounded hardened disk growth, silent RAM drop past 10k events, and `file_access` warnings globally suppressing a second insecure file for 60s while ignoring `threat-ledger.jsonl`, `nodes.conf`, parent dirs, and HMAC/RaptorQ keys.
   - **`maxmemory-clients` `< 8192`-byte prefix bypass** (`fr-server/src/main.rs:10545-10664`, regressed in `104175979`): a 30-byte header `*3\r\n$4\r\nMSET\r\n$1\r\na\r\n$4194304\r\n` pauses before starting the direct reader, charging ~30 B instead of 4 MiB and evading eviction.
   - **Live `CONFIG GET` hardcode bugs & `DEBUG CLIENT-EVICTION` lie**: `CONFIG GET lazyfree*` (`fr-runtime/src/lib.rs:58829-58841`) hardcodes `"no"` for all 5 keys ignoring `CONFIG SET`; `CONFIG GET maxmemory*` (`58794-58798`) hardcodes `"10"` for `maxmemory-eviction-tenacity`; duplicate `("dynamic-hz", "yes")` at `2344` & `2399`; `DEBUG CLIENT-EVICTION` (`fr-command/src/lib.rs:30898-30909`) hardcodes `ERR maxmemory-clients is disabled.` even when active.
   - **Forked child panic-unwind hazard & `retire_if_idle()` race** (`fr-runtime/src/lib.rs:63308,64197`): forked BGSAVE/BGREWRITEAOF children lack `std::panic::catch_unwind` before `libc::_exit(1)` (a panic runs parent-inherited destructors!); Linux `pthread_join` vs `/proc/self/status` `nr_threads` race causes spurious sync fallbacks.
   - **Four "Closed-Bead / Green-Verifier Illusions"** (below): Phase 2C 9/474 row theater (`rc3-7xfds.38/.39` closed while 465/474 rows remain `blocked`); missing real G1–G6 verdict assembler + missing G4 (33 fuzz targets + 15 committed crash/leak artifacts!) + missing G5 (`fr-bench` built and never run!) + silent exit-0 `protocol_client_parity.py` in active Stage 7 `/dsr`; Spec §6 6/16 nonexistent symbol names + synthetic Python Brier check + 3/6 missing UZ-007 prefixes (`repl`, `cluster`, `tlscfg`) + `dispatch.*` overwriting true reason codes; `fr-bench` `within_2pct_band` ignoring 95% CI (`[0.882, 1.031]` marked `true`!) + scorecard `KEEP` on contaminated `5e99e0e8` passing `doc_truth_gate.py` R9!
   - **RaptorQ Artifact Gate G6 defects**: `raptorq_artifact_gate.rs:551` scans empty `artifacts/phase2c` instead of `crates/fr-conformance/fixtures/phase2c`, scrubs only 1 checked-in repo sidecar (freshly encoding temps for the other 80), hardcodes non-Spec-§19 `artifact_type`, leaves release Tcl receipts & negative perf ledger unprotected, and rolling AOF FEC blocks the event-loop thread inline every 4 MiB; private RDB tags `100` & `101` break cross-engine RDB/DUMP interop.
   - **Downstream product gaps hidden behind `rc3-7xfds.1`**: `rdb-key-save-delay` (unimplemented no-op) and `DEBUG HTSTATS-KEY` (hardcoded `"No stats available"` stub) will still fail `unit/type/set` even after external Tcl `pid` is resolved.
   - **Pre-pause, Auth-backoff, Sentinel, Cluster, Event-loop, Sharded/io_uring, Dead-code & Doc-drift gaps**: `can_postpone_client_command` missing `-READONLY` and RESP2 Pub/Sub rejections; `AuthBackoffTracker` 4097th-IP full-table bypass + pre-threshold instant eviction + Threat Matrix §5 reply contradiction; Sentinel missing `known-replica` auto-flush, `-script-error`/`-script-timeout`/`+slave` events, and dead `SENTINEL SIMULATE-FAILURE`; Cluster Bus IP-only outbound connect + `CLUSTER RESET` minority-fence re-arm edge case; `active_client_count()` counting idle sockets; `--io-uring-output` `--help` lie + `abort()`/fd-teardown traps; sharded modes lacking `maxclients`/active-expire/128-frame fairness; unused deps (`memchr`, `fr-store` `libc`, `fr-command` `sha2`, `icu_locale_core`, `fr-sentinel` `proptest`), dead `WriterPool`, orphaned `.worktrees/*`, and 10+ contradicted docs.
3. **Would finishing all 39 existing non-closed beads close the vision gap? Why/why not?**
   **NO — definitively not.** First, **`br ready` is 0** because 16 beads are stuck `in_progress` (including `frankenredis-gu5nf`, whose 33+ children are all closed, and 12 verification-blocked beads behind the uncompiled `HEAD`!) and 2 are `blocked`. Second, `j6rnr.5` (quiet-host re-baseline) is **not even wired as a blocker on `6je5y.3` (`v0.4.0` release)**. Third, closing all 39 non-closed beads would STILL leave all 16 `NO_BEAD` gaps untouched — including the Lua OOM bomb, TLS plaintext downgrade, `CONFIG GET lazyfree*`/`maxmemory*` hardcodes, 465/474 unproven Phase 2C rows, 15 un-replayed `fuzz/artifacts/*` crash reproducers, missing G4/G5 enforcement in `/dsr`, silent exit-0 Stage 7 `protocol_client_parity.py`, broken `fr-bench` `within_2pct_band`, 6 nonexistent Spec §6 symbols, 3 missing UZ-007 families, `raptorq_artifact_gate` skipping checked-in sidecars and Phase 2C packets, and 10+ doc contradictions!
4. **What has been "closed" prematurely or left under-verified?**
   - **`frankenredis-rc3-7xfds.38` & `.39` (CLOSED):** Claimed Phase 2C traceability verification, yet `phase2c_traceability_gate.py:1015-1040` only proves 1 row per packet (9/474 total), asserts all 9 packets stay `blocked`, and exits 0.
   - **Dec 12 `5e99e0e8` `KEEP` in `RELEASE_READINESS_SCORECARD.md:1469`, `perf_domination_scorecard.md:1525`, and `COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md:302-307`:** Published despite 17/18 out-of-band A/A nulls, `host_quiet=false` (loadavg 13.3, 16/16 CPUs >20%), TTL `+26.92%` FAIL, and AOF `+19.73%` FAIL.
   - **Dec 13–14 unbuilt commits (`c5925fa18..f361a107f`):** 17 commits pushed while `rch` was disrupted, leaving `fr-runtime` unit tests broken at `HEAD` (`5fcf8d441`) and 12 `in_progress` beads unverified on a compiled binary.
   - **`frankenredis-gu5nf` (still `in_progress` with all 33+ children closed)** and **`artifacts/durability/RAPTORQ_DEFERRED_NOTE.md` / `UPGRADE_LOG.md` / `SENTINEL_SPEC.md:331` / `FEATURE_PARITY.md` / `README.md`** still echoing months-old closed claims.
5. **What is the concrete, high-ambition, sequenced bridge to an honest `v0.4.0` release and full V1 vision?**
   Execute the **7-track RC4 Bridge Plan** below — starting with restoring `main` compilation and unblocking the stuck `br ready == 0` queue (Wave 0), closing the P0 security/correctness/qualification illusions (Waves 1–2), proving real Phase 2C/RaptorQ/Spec-§6/UZ-007/Doc-Truth invariants (Wave 3), achieving honest quiet-host performance ratification + 89/89 Tcl disposition (Wave 4), and hardening operational/event-loop/Sentinel/Cluster/hygiene depth (Wave 5).

---

### Updated 32-Item Vision Checklist (2026-12-14 at `HEAD f361a107f`)

| # | Vision Promise | Dec 12 Status | Dec 14 Status (`HEAD` vs `72c3551d`) | Ground-Truth Evidence & Exact Remaining Gap |
|---|---|---|---|---|
| 1 | RESP2/3 & core operations | pass on probes | **pass on probes** | Live RESP2/3, MULTI/EXEC, binary NUL, TTL, `redis_cli_smoke_test` 33/33 pass on `72c3551d`. |
| 2 | Redis 7.2.4 command surface | partial | **partial** | `COMMAND_TABLE` = 245 (241 default + `sentinel` + 3 opt-in 7.4), `SUBCOMMAND_TABLE` = 150/150 across 16 parents (`command_arity_gate`, `error_literal_census` pass). Live 4,926-case `live_oracle_orchestrator` & `parity_suite.py` still unwired in `/dsr`. |
| 3 | Defaults & extension isolation | failed | **partial (2 live `CONFIG GET` bugs)** | `config_defaults_gate.py` (195/195) passes on `72c3551d`, **BUT** `CONFIG GET lazyfree*` (`fr-runtime/src/lib.rs:58829-58841`) hardcodes `"no"`, `CONFIG GET maxmemory*` (`58794-58798`) hardcodes `"10"` for `maxmemory-eviction-tenacity`, duplicate `dynamic-hz` at `2344`/`2399`, `dsr_quality_gates.sh:49` omits `--check-dynamic-hz`, and 56 mutable + 18 immutable params are no-ops. |
| 4 | Lua 5.1 & Functions | partial | **FAILED (OOM bomb & memory bugs)** | `SCRIPT KILL` uncatchability (`pcall`/`xpcall`/coroutine) & coroutine frame stack work well, **BUT** `table.insert(t, 1e8, 1)` (`lua_eval.rs:15103-15116`) charges 32B and allocates GiBs; `rawset`/`string.gsub`/`string.format`/`cjson`/`cmsgpack`/`struct`/`redis.call` uncharged; counter never decrements (`collectgarbage` returns `0.0`); `set_memory_limit_bytes` never clamped to `maxmemory`; `os` table absent (`THREAT_MODEL.md:58,61` false). |
| 5 | Interactive Lua debugger (`SCRIPT DEBUG`) | absent | **partial (unbuilt fixes + stalls loop)** | Debugger implemented (`debugger.rs` + `isolation.rs`). Prebuilt `72c3551d` fails 5 `repeat` cases; fixes landed in unbuilt `d7fe1d7d4`+`48c7b1873` (`rc3-7xfds.18`). Still freezes the single-threaded event loop up to 60s instead of forking, rejects `EVALSHA`/`EVALSHA_RO` & Unix sockets, and `lua_debug_differ.py:276` leaks 12 `/tmp` dirs/run. |
| 6 | ACLs & Transport (TLS boundary) | partial | **FAILED (TLS plaintext downgrade)** | ACL ordered rules match Redis. `tls-port <nonzero>` fails closed, **BUT** `CONFIG SET tls-replication yes`, `tls-cluster yes`, `tls-cert-file`, and `cluster-announce-tls-port 6380` return `+OK` while serving plaintext! `Runtime::apply_tls_config` (`fr-runtime/src/lib.rs:14148`) is dead outside tests (0 ledger events on TLS rejection). `file_access` warnings globally suppress second insecure files for 60s, omit filenames, and ignore `threat-ledger.jsonl`/`nodes.conf`/HMAC keys. |
| 7 | Strict/hardened evidence & TCP frame audit | failed | **partial (storm + `<8KiB` bypass + unbuilt)** | Buffered + streamed parse rejections & `INFO frankenredis` landed in source (`2e981419b`, `104175979`; prebuilt `72c3551d` fails `frame_rejection_audit_gate` & `test_fr_status`). **3 defects remain:** (a) `flush_threat_ledger` serializes up to 5 MiB *before* `open()` on every tick inside `eventloop_duration_aof_sum`; (b) no `0600` mode, no `sync_data`, no rotation cap, silent drop past 10k; (c) `< 8192`-byte MSET/SET prefix bypasses `maxmemory-clients` announced-bulk charge! |
| 8 | Spec §6 Alien-Artifact decision layer | partial | **THEATER / ILLUSION #3** | 0 live runtime calibrated controllers (`decide_calibrated_or_fallback`/`AsymmetricLossTable`/`RiskSignal`/`decide_fixed_audited` have 0 prod callers; `confidence: None` everywhere). **6 of 16 symbol names in `CONSEQUENTIAL_DECISION_SITES` (`fr-config/src/lib.rs:674-850`) do not exist!** `policy_controller_gate.py:396` tests 14 hardcoded synthetic Python rows. |
| 9 | RDB & multipart AOF persistence | partial | **pass on core / interop caveat** | RDB & multipart AOF + cold upgrade drills work; private RDB type `101` stream fallback breaks stock Redis RDB reads when triggered; `rdb-key-save-delay` unimplemented no-op. |
| 10 | Hash field TTL (`HEXPIRE`/`HTTL`/`HPERSIST`) | partial | **partial (round-trip pass / private tag 100)** | `dump_restore_differ.py --field-ttl` passes on `72c3551d` (DUMP/RESTORE/MIGRATE COPY/SAVE/AOF preserve field TTLs). Uses FrankenRedis-private tag `100` (incompatible with Redis 7.4 standard tags 22–25). |
| 11 | RaptorQ durability & artifact gate (G6 / §9 / §19) | partial | **partial (live repair real / Gate G6 flawed)** | Dual-codec `raptorq 2.0.2` + `raptorq_v1 1.8.1` + startup recovery + rolling segmented AOF FEC shipped (`q3l7y`). **4 Gate/Design gaps:** (a) `raptorq_artifact_gate.rs:551` scans empty `artifacts/phase2c` instead of `crates/fr-conformance/fixtures/phase2c`; (b) scrubs only 1 checked-in repo sidecar (other 80 are temp-encoded and scrubbed!); (c) violates Spec §19 `artifact_type` enum; (d) rolling AOF FEC blocks the event-loop thread inline every 4 MiB, and `artifacts/upstream_redis_tcl_full/*` + `perf_negative_evidence_ledger.md` have 0 sidecars. |
| 12 | Replication (`PSYNC`/`WAIT`) | pass on probes | **pass on probes** | Bidirectional full/partial PSYNC, WAIT, restart drills pass; `PSYNC FAILOVER` in cluster mode explicitly unimplemented; `repl-diskless-sync*` stored unread. |
| 13 | Event loop, fairness & background `fork()` | partial | **partial (fork safe / child panic + fairness bugs)** | Linux `Threads == 1` fork guard + `WriterPool = None` eliminates multi-threaded fork UB! **Gaps:** (a) forked children lack `catch_unwind` before `_exit(1)`; (b) `pthread_join` vs `/proc/self/status` race causes spurious sync fallbacks; (c) macOS/BSD always falls back sync; (d) `active_client_count()` counts idle sockets (1 idle socket drops active pipeliner from 4096 to 128); (e) most `fr-eventloop` validators are dead in `fr-server`; (f) `--io-uring-output` `--help` lies about standard multishot recv and has `abort()`/fd-teardown traps; (g) sharded modes skip `maxclients`, active expire, and 128-frame fairness. |
| 14 | Cluster Bus, gossip & automatic replica migration | partial | **improved (`--migration` PASS on `72c3551d`!)** | `cluster_admin_parity_gate.py --migration` PASSED ALL live multi-node orphan/chain/rejoin/barrier/lone scenarios vs Redis 7.2.4 on `72c3551d`! Durable vote persistence & cooldowns landed in `8b5c1264f`/`4601fda2e`/`5fcf8d441`/`f361a107f` (unbuilt; `5fcf8d441` broke `fr-runtime` tests and has `CLUSTER RESET` minority-fence re-arm edge case). Outbound bus still drops hostnames (`ip.parse::<IpAddr>()`). |
| 15 | Sentinel HA, consensus & cold restart | partial | **improved (`--topology` PASS on `72c3551d`!)** | `sentinel_differ.py --topology` PASSED live 3-monitor manual+auto failover + restart vote-replay vs Redis 7.2.4 on `72c3551d`! Ballot expiry & queue retention landed in `d86648e38`/`93bc84f81` (unbuilt). **Remaining gaps:** `discover_replicas_from_info` doesn't flush `sentinel.conf` (lost on crash); `-script-error`/`-script-timeout`/`+slave` never emitted; `SENTINEL SIMULATE-FAILURE` is a dead write-only stub. |
| 16 | Complete 89/89 Upstream Redis 7.2.4 Tcl fidelity | blocked | **BLOCKED (10/89 committed; 2 P0 blockers + no `tclsh`)** | Committed receipt is still Oct 2 (`10/89`, `v0.1.0`). Blockers: (1) `rc3-7xfds.1` external Tcl `pid` defect PLUS unimplemented `rdb-key-save-delay` & `DEBUG HTSTATS-KEY`; (2) `gng9g` `unit/latency-monitor:122` (`CompactStrSet` frees 1M members in <1 ms vs Redis 95 ms, needs owner disposition); (3) `tclsh` not installed on this host. |
| 17 | Differential & adversarial testing (G3/G4) | partial | **partial (G4 fuzz completely unwired + 15 crash artifacts!)** | 44 suites / 5,076 cases (41 / 4,926 in `live_oracle_matrix`), 33 `cargo-fuzz` targets (2 lack corpus dirs: `fuzz_command_parse_advanced`, `fuzz_resp_configured_sequences`), **15 historical crash/leak artifacts** in `fuzz/artifacts/` + `fuzz/fuzz/artifacts/` NEVER replayed by `/dsr`! |
| 18 | Latency, throughput, memory & Spec §17 SLOs (G5) | unproven | **FAILED / ILLUSION #4** | `memory_calibration_gate.py` passes (`delta_RssAnon` `0.36x–0.92x`), **BUT** scorecards + Spec §17 retain invalid `KEEP` on `5e99e0e8` (17/18 A/A nulls out of band, `host_quiet=false`, loadavg 13.3, TTL `+26.92%` FAIL, AOF `+19.73%` FAIL, all 3 P=1 cells slower than Redis); `fr-bench` `within_2pct_band` (`crates/fr-bench/src/main.rs:1097,1154`) ignores 95% CI width and defaults `true`; `dsr_quality_gates.sh:216` builds `fr-bench` and never runs it; `j6rnr.5` isn't even wired to block `6je5y.3`! |
| 19 | Documentation truth & embedding guidance | partial | **FAILED (10+ docs contradict HEAD)** | `doc_truth_gate.py` passes with 0 violations while `README.md` (10 contradictions), `SENTINEL_SPEC.md:331,308`, `UPGRADE_LOG.md:3`, `THREAT_MODEL.md:16,36,58,61,69`, `AGENTS.md:227-281,561,692,711,753`, `CHANGELOG.md:1842-1844`, `FEATURE_PARITY.md:3,20,25,28`, `PARITY-COVERAGE.md` (4 miscounted headers + 150 vs 130), `COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md:25,30,302-307,452`, `scripts/README.md`, `fuzz/README.md`, and `RAPTORQ_DEFERRED_NOTE.md` all contain verifiable falsehoods! |
| 20 | Reproducible `/dsr` release qualification (G1–G6) | blocked | **FAILED / ILLUSION #2** | `dsr_quality_gates.sh --mode pre-release` NEVER assembles/verifies a real `dsr_v1_verdict.py --verify` receipt (only `--self-test`), omits G4 & G5 & `upstream_redis_tcl_fidelity.py` & `test_upstream_redis_tcl_receipt.py`, executes `protocol_client_parity.py` (silent exit-0 on missing binary!), fails to stage `fr-fec`/`phase2c_schema_gate`/`raptorq_artifact_gate` into `$RUN_DIR/bin/`, and leaves ~15 `p0_gates/*` reports unbound to candidate SHA-256. |
| 21 | Persisted functions (quoted library names) | failed | **FIXED & VERIFIED** | Closed `rc3-7xfds.26/.27`; `function_fcall_gate.py` & `cluster_admin_parity_gate.py` pass on `72c3551d`. |
| 22 | GEO selection & ordering | failed | **FIXED & VERIFIED** | Closed `rc3-7xfds.28/.29`; `geo_boundary_gate.py` (899 queries; 56 WONTFIX antimeridian/tie deltas documented) passes on `72c3551d`. |
| 23 | Eviction & RESP3 tracking invalidation | failed | **FIXED (pending remote `fr-runtime` tests for `pw7gt`)** | Closed `rc3-7xfds.30/.31`; `pw7gt` timed eviction yield passed live `maxmemory_eviction_differ.py --check-budget` on `c5925fa18`, pending remote Rust tests. |
| 24 | Paused clients (`CLIENT PAUSE`) | failed | **partial (missing `-READONLY` & RESP2 Pub/Sub pre-pause checks)** | `client_pause_lifecycle_gate.py` (16/16 strict+hardened) passes on `72c3551d`. `can_postpone_client_command` (`fr-runtime/src/lib.rs:55118-55131`) still misses Redis `server.c:4057-4082` pre-pause rejections for read-only replicas and RESP2 Pub/Sub mode. |
| 25 | Deferred free (`UNLINK`/`FLUSH*`) & memory reporting | partial | **partial (unbuilt cache-flush fix + `CONFIG GET lazyfree*` bug)** | `lazyfree.rs` worker + `pwzzi` server-del + `4fba01f07` `SCRIPT`/`FUNCTION FLUSH` landed in source (prebuilt `72c3551d` still fails `cache-flush` 10+10 diffs). Live `CONFIG GET lazyfree*` hardcodes `"no"`! |
| 26 | Nonempty differential execution & `GATE_VALIDITY` | failed | **FAILED (active Stage 7 silent exit-0 + hardcoded ports + `sleep+recv`)** | `protocol_client_parity.py:189-192` (ACTIVE Stage 7 `/dsr` gate!) exits 0 on missing binary; 4 standalone scripts do too; `lua_string_differential_sweep.py` ignores `--redis` & hardcodes ports `7891/7892`; `config_set_validation_differ.py` hardcodes ports `16399/16400`; 6 scripts have truncating `sleep(); recv()`; 4 scripts use bare `assert` vulnerable to `python3 -O`; 2 new scripts leak `/tmp` dirs. |
| 27 | Phase 2C contract traceability (474 rows) | unproven | **THEATER / ILLUSION #1 (`rc3-7xfds.38/.39` prematurely closed)** | `phase2c_traceability_gate.py:1015-1040` tests 9/474 rows (1 per packet), asserts all 9 packets stay `blocked`, and exits 0! 465/474 rows have zero live/unit evidence join. |
| 28 | UZ-007 hardened budget exhaustion (6 families) | unproven | **PARTIAL / 3 OF 6 MISSING** | `auth.*` & `expireevict.*` wired (with `AuthBackoffTracker` 4097th-IP bypass); `dispatch.*` is a 64B diagnostic-hash cap that overwrites the true rejection reason code; `repl.*`, `cluster.*`, and `tlscfg.*` have **0 Rust occurrences**. |
| 29 | Clean `main` compilation & unblocked work graph | *(new)* | **FAILED (`HEAD` broken + `br ready == 0`)** | `fr-runtime/src/lib.rs:124371-124372` fails `cargo check --workspace --all-targets`; 17 unbuilt commits; 16 stuck `in_progress` beads (incl. `gu5nf` with all children closed) leave `br ready == 0`. |
| 30 | Lua live-bytes accounting & OOM-bomb immunity | *(new)* | **FAILED (trivial multi-GiB OOM bypass)** | `table.insert(t, 1e8, 1)` bypasses 64 MiB limit; only 9 `charge_lua_memory` sites; counter never decrements; `collectgarbage` stub; never clamped to `maxmemory`. |
| 31 | Fail-closed TLS, threat-ledger & auth-backoff security | *(new)* | **FAILED (multiple fail-open holes)** | 20 TLS knobs accept plaintext `+OK`; `flush_threat_ledger` 5 MiB/tick open-after-serialize storm + no `0600`/rotation/`sync_data`; `AuthBackoffTracker` 4097th-IP bypass; `< 8192`B `maxmemory-clients` bypass. |
| 32 | Operational completeness, `DEBUG`/Sentinel/Cluster/hygiene | *(new)* | **partial** | `DEBUG CLIENT-EVICTION` lies; `DEBUG HTSTATS-KEY` & `rdb-key-save-delay` unimplemented; Sentinel misses `known-replica` flush, `-script-error`/`-script-timeout`/`+slave`, and `SIMULATE-FAILURE`; Cluster Bus drops hostnames; 5 unused/misplaced deps; dead `WriterPool`; 3 orphaned `.worktrees/*` dirs. |

---

### RC4 Bridge Plan & Three Ambition Rounds (2026-12-14)

#### Baseline Plan (What Safe Incrementalism Would Do — Insufficient Alone)
Patch `fr-runtime/src/lib.rs:124371`, patch `table.insert` charge, fix `CONFIG GET lazyfree*`, change `protocol_client_parity.py` exit code, downgrade `5e99e0e8` in scorecards, and fix individual doc typos. **Why this fails:** it leaves the structural illusions intact — gates stay green while skipping G4/G5/465 Phase 2C rows/80 checked-in RaptorQ sidecars, Lua still has 10+ uncharged allocation paths and a monotonic counter, TLS still downgrades via 19 knobs, and docs immediately drift again.

#### Ambition Round 1 — Zero-Illusion Qualification & Unblocked Release Pipeline
Elevate from "patching individual broken scripts" to **eliminating the green-verifier illusion class**:
1. **Wave 0 — Restore `main` Compilation, Rebuild `release-perf`, Clear Stuck Queue:** Fix `fr-runtime/src/lib.rs:124371-124372` (`use crate::{Store, preserve_store_load_context}` or qualified paths), run fail-closed `rch` `cargo check`/`clippy`/`test` across the 17 unbuilt commits, rebuild a fresh `HEAD` `release-perf` binary (`frankenredis`, `fr-bench`, `fr-fec`, `phase2c_schema_gate`, `raptorq_artifact_gate`), rerun the 4 failing live gates (`lua_debug_differ`, `frame_rejection_audit_gate`, `lazyfree_lifecycle_gate`, `test_fr_status`), audit/close `frankenredis-gu5nf` (all children already closed), and wire `j6rnr.5` to block `6je5y.3` (`v0.4.0` release).
2. **Real Single-Candidate V1 §18 G1–G6 Verdict Assembler in `/dsr`:** Add `--assemble` to `scripts/dsr_v1_verdict.py` and make `scripts/dsr_quality_gates.sh --mode pre-release` stage ALL 5 binaries read-only into `$RUN_DIR/bin/`, enforce ALL 6 gates (G1 static/lint, G2 JUnit + `tests_executed > 0`, G3 live pairs + `parity_suite` + `live_oracle_orchestrator` + `config_defaults_gate --check-dynamic-hz`, G4 33 fuzz target inventory + replay of all 15 committed `fuzz/artifacts/*` crash reproducers + missing 2 corpus dirs + `adversarial_triage`, G5 `benchmark_gate.sh` expanded to all 6 Spec §18 p99 families + enforced `VmHWM` peak-RSS, G6 full checked-in sidecar scrub + cold upgrade), run `upstream_redis_tcl_fidelity.py` + `test_upstream_redis_tcl_receipt.py`, bind EVERY report (`p0_gates/*`, `tracking.log`, `sentinel.log`, `cluster_migration.log`) to candidate SHA-256, and **enforce `dsr_v1_verdict.py --verify` fail-closed**. Eliminate ALL silent exit-0 scripts (`protocol_client_parity.py`, `bead_parity_triage.py`, `misconf_obey_client_repro.py`, `slowlog_trunc_differ.py`, `bench_vs_redis.py`), hardcoded ports/ignored `--redis` (`lua_string_differential_sweep.py`, `config_set_validation_differ.py`), truncating `sleep(); recv()` reads (6 scripts), bare `assert`s (4 scripts), and `/tmp` leaks (2 scripts).
3. **Close Phase 2C Traceability Theater (9/474 → 474/474):** Build a real Phase 2C evidence collector joining deterministic receipts from `cargo test`, `fr-conformance` journeys, and live TCP/restart/topology gates across all 9 packets `FR-P2C-001..009` (explicitly tagging any deferred rows rather than silently passing `blocked`), and enforce `--require-all-proven` on release candidates.

#### Ambition Round 2 — Bulletproof Safety, Live-Bytes Lua Isolation & Statistical Rigor
Elevate from "point bugfixes" to **eliminating entire security, concurrency, and benchmarking defect classes**:
1. **True Live-Bytes Lua Memory Ledger & Adversarial OOM Suite:** Replace the monotonic-only counter in `crates/fr-command/src/lua_eval.rs` with balanced live-bytes accounting (charge + release on overwrite/remove/drop/GC sweep), implement real `collectgarbage("collect")` cycle reclamation, charge ALL allocation paths (`table.insert` resize delta, `rawset`, `string.gsub`/`format`/`sub`/`lower`/`upper`/`reverse`/`char`, `cjson`, `cmsgpack`, `struct`, `loadstring` ASTs, `newproxy`, `redis.call` return values, coroutine captured `Env`/varargs), wire `set_memory_limit_bytes` clamped against `store.maxmemory_bytes_live`, reconcile `os.clock` vs `THREAT_MODEL.md:61`, and lock it with a live adversarial OOM-bomb suite (including `table.insert(t, 1e8, 1)` and benign 100k-iteration GC loop).
2. **Unified Fail-Closed Security & Resource Boundary:**
   - Reject ALL active TLS-enabling directives (`tls-replication yes`, `tls-cluster yes`, `cluster-announce-tls-port <nonzero>`, cert/key files when native TLS is absent) fail-closed through `Runtime::apply_tls_config` so every refusal writes a threat-ledger `EvidenceEvent`.
   - Fix `flush_threat_ledger()`: open before serializing (killing the 5 MiB/tick storm), move out of `eventloop_duration_aof_sum`, enforce `0600` permissions, bounded rotation (`threat-ledger-max-bytes`), atomic line append + `sync_data` error handling, explicit stderr/metric alert on 10k-event drop; upgrade `file_access` warnings to per-path rate-limiting with filenames covering `threat-ledger.jsonl`, `nodes.conf`, parent dirs, and HMAC/RaptorQ keys.
   - Fix `AuthBackoffTracker` full-table 4097th-IP bypass (LRU/oldest-active eviction or global degraded throttle), protect 1–4 failure entries from zero-deadline eviction, reconcile throttled reply semantics with Threat Matrix §5, and fix `< 8192`-byte announced-bulk `maxmemory-clients` charging for both direct and buffered large commands!
   - Wrap forked `BGSAVE`/`BGREWRITEAOF` child closures in `std::panic::catch_unwind` -> `libc::_exit(1)` and add bounded post-`join()` `nr_threads` settle check so fork safety never unwinds parent destructors or spuriously falls back.
3. **Bulletproof Performance & Statistical Ratchet:** Immediately retract the invalid Dec 12 `5e99e0e8` `KEEP` verdicts across `RELEASE_READINESS_SCORECARD.md`, `perf_domination_scorecard.md`, and `COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md`; fix `crates/fr-bench/src/main.rs:1097,1154` so `within_2pct_band` enforces BOTH median AND 95% CI (and fails closed for `sample_count < 3`); wire `j6rnr.5` to block `6je5y.3` (`v0.4.0` release).

#### Ambition Round 3 — Architectural Honesty, Mechanized Zero-Drift Truth & Operator Durability
Elevate from "cleaning up stale docs" to **making drift and theater structurally impossible**:
1. **Mechanized Cross-Doc Truth & Symbol Resolution (`doc_truth_gate.py` v2):** Fix all 10+ contradicted docs (`README.md`, `SENTINEL_SPEC.md`, `UPGRADE_LOG.md`, `THREAT_MODEL.md`, `AGENTS.md`, `CHANGELOG.md`, `FEATURE_PARITY.md`, `PARITY-COVERAGE.md`, `COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md`, `scripts/README.md`, `fuzz/README.md`, `RAPTORQ_DEFERRED_NOTE.md`) AND expand `doc_truth_gate.py` with: `R9` parsed A/A-null `[0.98, 1.02]` + `host_quiet=true` + SLO-budget validation on every `KEEP` entry; `R11` live `committed_inventory` file/LOC/crate/command/subcommand verification; `R12` stale-claim enforcement across `docs/planning/`, `SENTINEL_SPEC.md`, `UPGRADE_LOG.md`, `scripts/README.md`, `fuzz/README.md`, and `artifacts/durability/`; `R13` live symbol-existence verification for every `CONSEQUENTIAL_DECISION_SITES` entry!
2. **Honest Spec §6 & Complete 6-Family UZ-007 Contract:** Fix all 6 nonexistent symbol names in `CONSEQUENTIAL_DECISION_SITES`, eliminate offline synthetic Python theater (either wire one real runtime calibrated operational controller with real holdout replay & deterministic fallback OR formally classify Spec §6 as fixed deterministic rules and retire dead library APIs), implement the 3 missing UZ-007 families (`repl.*`, `cluster.*`, `tlscfg.*`), and fix `dispatch.*` so it stops overwriting the real rejection `reason_code`.
3. **True RaptorQ Gate G6 & RDB/AOF Operational Depth:** Fix `raptorq_artifact_gate.rs` to scan `crates/fr-conformance/fixtures/phase2c`, scrub ALL checked-in `.envelope.json`/`.symbols` across `baselines/`, `fixtures/`, `artifacts/evidence/`, and `crates/fr-persist/tests/golden/`, emit Spec §19 `artifact_type` values, protect release Tcl receipts & negative perf ledger with checked-in sidecars, measure/offload inline 4 MiB AOF-FEC rotation tail spikes, and plan/document Redis 7.4 standard field-TTL RDB tag (`22–25`) compatibility vs private tag `100` & stream fallback `101`.
4. **89/89 Tcl Unblockers, Operational Completeness & Code Hygiene:** Implement real `rdb-key-save-delay` and real `DEBUG HTSTATS-KEY` metrics (unblocking the downstream `unit/type/set` product failures behind `rc3-7xfds.1`), fix `CONFIG GET lazyfree*`/`maxmemory*` & `DEBUG CLIENT-EVICTION`, close pre-pause `-READONLY`/RESP2 Pub/Sub gaps (`rc3-7xfds.32`), close Sentinel crash-durability & observability gaps (`known-replica` auto-flush, `-script-error`/`-script-timeout`/`+slave`, `SENTINEL SIMULATE-FAILURE`), harden Cluster Bus hostname resolution & `CLUSTER RESET` rejoin-fence cleanup, fix `active_client_count()` (contending vs idle clients), harden `--io-uring-output` & sharded-mode safety guards, and prune verified unused deps/dead `WriterPool` (while flagging `.worktrees/*` & root temp clutter for explicit user deletion permission per RULE 1).

---

### RC4 Bead Execution Map & Plan-Space Refinement Log (`reality-check-20261214`)

Operationalized exclusively via `br` under parent epic **`frankenredis-rc4-skw3a`** (`P0`, 23 child beads `.1`–`.23`, label `reality-check-20261214`), cross-linked into existing RC2/RC3 release gates (`6je5y.2`, `6je5y.3`, `j6rnr.5`, `rc3-7xfds.12`, `rc3-7xfds.16`, `rc3-7xfds.20`). Note: `frankenredis-rc2-perf-memory-dlrc-epic-j6rnr.5` is now explicitly wired to block `6je5y.3` (`v0.4.0` release).

| Bead ID | Pri | Type | Scope | Blocked By | Blocks |
|---|---|---|---|---|---|
| `frankenredis-rc4-skw3a` | P0 | epic | RC4 umbrella: fix `HEAD` build, eliminate 4 qualification illusions, harden Lua/TLS/ledger/fork/config safety, ratify `v0.4.0` | — | *(parent of `.1`–`.23`)* |
| `frankenredis-rc4-skw3a.1` | P0 | bug | **Wave 0 (READY #1):** Fix `fr-runtime/src/lib.rs:124371-124372` (`E0433`/`E0425`, commit `5fcf8d441`), rebuild `release-perf` via fail-closed `rch`, rerun 4 failing live gates across 17 unbuilt commits, audit `gu5nf` | — | `.2`, `.4`, `.5`, `.7`, `.10`, `.12`, `.14`, `.15`, `.18`, `.19`, `.20`, `.22`, `.23` |
| `frankenredis-rc4-skw3a.2` | P0 | bug | Lua 5.1 live-bytes accounting, plug OOM bombs (`table.insert(t,1e8,1)` + 10 paths), `collectgarbage`, `maxmemory` clamp, `EVALSHA` debug + Linux single-thread fork for `SCRIPT DEBUG YES` | `.1` | `.3` |
| `frankenredis-rc4-skw3a.3` | P0 | task | Companion E2E gate (`lua_memory_isolation_gate.py`): 6 OOM bombs, benign >128 MiB churn loop, live `maxmemory` clamp, `EVALSHA` & non-stalling `SCRIPT DEBUG YES` | `.2` | `rc3-7xfds.12`, `6je5y.3` |
| `frankenredis-rc4-skw3a.4` | P0 | bug | Close TLS silent plaintext downgrade across all 20 `tls-*`/`cluster-announce-tls-port` directives & wire `Runtime::apply_tls_config` threat-ledger events | `.1` | `.6`, `.17` |
| `frankenredis-rc4-skw3a.5` | P0 | bug | Fix `flush_threat_ledger` 5 MiB/tick open-after-serialize storm, decouple from `eventloop_duration_aof_sum`, enforce `0600`/rotation/`sync_data`/drop alerts, harden per-path `file_access` | `.1` | `.6` |
| `frankenredis-rc4-skw3a.22` | P0 | bug | Fix `< 8192`-byte announced-bulk `maxmemory-clients` charge bypass (`MSET`/`SET`/`SADD`/`SETEX`) & `AuthBackoffTracker` 4,097th-IP saturation / pre-threshold eviction / Threat Matrix §5 reply | `.1` | `.6` |
| `frankenredis-rc4-skw3a.6` | P0 | task | Companion E2E security suite for `.4` + `.5` + `.22` (strict+hardened sockets, `fr_testlog_v1` JSONL) | `.4`, `.5`, `.22` | `rc3-7xfds.12`, `6je5y.3` |
| `frankenredis-rc4-skw3a.7` | P0 | bug | Fix live `CONFIG GET lazyfree*`/`maxmemory*` hardcodes, deduplicate `dynamic-hz`, wire `DEBUG CLIENT-EVICTION`, forked-child `catch_unwind` + `retire_if_idle` settle, pre-pause `-READONLY`/PubSub | `.1` | `.8` |
| `frankenredis-rc4-skw3a.8` | P0 | task | Companion live differential verification for `.7` (`config_defaults_gate`, `DEBUG CLIENT-EVICTION`, `UNLINK`->`BGSAVE`, `client_pause_lifecycle_gate`) | `.7` | `6je5y.2`, `6je5y.3` |
| `frankenredis-rc4-skw3a.9` | P0 | bug | **Wave 2 (READY #3):** Real `dsr_v1_verdict.py --assemble` + `--verify` in `/dsr`, stage all 5 helper binaries, enforce G4 (33 fuzz + 15 committed crash artifacts + 2 missing corpus dirs + `adversarial_triage`) & G5 (6-family `benchmark_gate.sh` + `VmHWM`), bind all `p0_gates/*` SHA-256s, wire `upstream_redis_tcl_fidelity` & `test_upstream_redis_tcl_receipt`, purge 5 silent exit-0 scripts, 2 hardcoded-port Stage 7 scripts, 6 `sleep+recv` scripts, 4 bare-`assert` scripts & 2 `mkdtemp` leaks | — | `.10` |
| `frankenredis-rc4-skw3a.10` | P0 | task | Companion verification for `.9`: single-candidate G1–G6 assembly (stale Tcl fail-closed + isolated valid bundle pass), 15-crash-artifact replay, `python3 -O` & missing-binary negatives | `.1`, `.9` | `rc3-7xfds.12`, `6je5y.3` |
| `frankenredis-rc4-skw3a.11` | P0 | bug | **Wave 2 (READY #2):** Retract invalid Dec 12 `5e99e0e8` `KEEP` in both scorecards + V1 Spec §17, fix `fr-bench` `within_2pct_band` CI blindness, reconcile 10+ contradicted docs, upgrade `doc_truth_gate.py` v2 (`R9`/`R11`/`R12`) | — | `.12`, `.17` |
| `frankenredis-rc4-skw3a.12` | P1 | task | Companion verification for `.11`: `doc_truth_gate.py --self-test` (`R9`/`R11`/`R12`) & `fr-bench` wide-CI `[0.882, 1.031]` / `sample_count < 3` unit tests | `.1`, `.11` | `j6rnr.5`, `6je5y.3` |
| `frankenredis-rc4-skw3a.13` | P1 | feature | **Wave 3 (READY #4):** Replace Phase 2C 9/474-row theater with automated 474-row evidence collector across `FR-P2C-001..009` + explicit retired-scope dispositions + `--require-all-proven` gate | — | `.14` |
| `frankenredis-rc4-skw3a.14` | P1 | task | Companion verification for `.13`: 9/9 packet promotion under `--require-all-proven` + missing-1-row / 9-row / stale-hash negative controls | `.1`, `.13` | `rc3-7xfds.12`, `6je5y.3` |
| `frankenredis-rc4-skw3a.15` | P1 | bug | Fix `raptorq_artifact_gate` scan path (`crates/fr-conformance/fixtures/phase2c`), scrub 100% of checked-in sidecars (dual-codec 1.8.1+2.x), emit Spec §19 `artifact_type`, protect release ledgers, measure/bound AOF-FEC rotation latency & expose private RDB Type 100/101 counters | `.1` | `.16` |
| `frankenredis-rc4-skw3a.16` | P1 | task | Companion corruption-injection scrub proof across all checked-in sidecars, Phase 2C discovery, AOF-FEC rotation latency & Type 21/100/101 RDB telemetry | `.15` | `rc3-7xfds.12`, `6je5y.3` |
| `frankenredis-rc4-skw3a.17` | P1 | feature | Fix 6/16 nonexistent Spec §6 symbols in `CONSEQUENTIAL_DECISION_SITES` + `doc_truth_gate.py` `R13`, replace 14-row Python theater with real Rust calibrated operational controller + fallback, implement all 6 UZ-007 `hardened_budget_exhausted_failclosed` families cleanly without clobbering `dispatch` reason codes | `.4`, `.11` | `.21` |
| `frankenredis-rc4-skw3a.21` | P1 | task | Companion verification for `.17`: `R13` symbol resolution + planted phantom-symbol negative, Rust `evaluate_calibration_holdout` + live drift fallback, all 6 UZ-007 families live | `.17` | `rc3-7xfds.12`, `rc3-7xfds.20`, `6je5y.3` |
| `frankenredis-rc4-skw3a.18` | P0 | feature | Implement real `rdb-key-save-delay` per-key RDB serialization delay & real `DEBUG HTSTATS`/`HTSTATS-KEY [full]` store metrics (downstream product requirements behind blocked `rc3-7xfds.1`) | `.1` | `6je5y.2` |
| `frankenredis-rc4-skw3a.19` | P2 | bug | Sentinel crash-durability & observability (`known-replica` auto-flush, `+slave`, `-script-error`, `-script-timeout`, `SIMULATE-FAILURE`, vote-flush audit) + Cluster Bus hostnames & `CLUSTER RESET` rejoin-fence | `.1` | `rc3-7xfds.16` |
| `frankenredis-rc4-skw3a.20` | P2 | task | Contending-client fairness (`active_client_count`), `--io-uring-output` `--help`/fd-teardown/`abort()` hardening, sharded-mode `maxclients`/fairness/active-expire, unused deps & dead `WriterPool` cleanup | `.1` | — |
| `frankenredis-rc4-skw3a.23` | P2 | bug | Live `MEMORY STATS` (`replication.backlog`, `cluster.links`, `aof.buffer`, `overhead.hashtable.slot-to-keys`), `DEBUG CLUSTERLINK KILL`, `cluster-link-sendbuf-limit` & `jemalloc` `DEBUG MALLCTL` parity | `.1` | — |

#### Five-Pass Plan-Space Refinement Convergence Log (2026-12-14)
- **Pass 1 (`br lint` + priority monotonicity + ordering check):** Caught 10 RC4 `br lint` template warnings (added `## Success Criteria` to epic and `## Steps to Reproduce` to all 9 bugs), fixed 4 priority inversions (promoted `.5`, `.7`, `.8`, `.18` to `P0`; created P1 companion verification bead `.21` replacing the P1->P2 inversion `6je5y.3 -> rc3-7xfds.20`), and moved `R13_DECISION_SITE_SYMBOLS` atomically from `.11` (`P0`) to `.17` (`P1`) so `.11` lands green without waiting on `.17`'s phantom-symbol fixes.
- **Pass 2 (execution-trap, granularity & completeness check):** Split monolithic `.5` into `.5` (threat-ledger storm/durability + `file_access`) + `.22` (`< 8 KiB` `maxmemory-clients` + `AuthBackoffTracker`); carved out `.23` (`MEMORY STATS` zeros, `DEBUG CLUSTERLINK KILL`, `cluster-link-sendbuf-limit`, `jemalloc` `MALLCTL`); elevated `.2`/`.3` to include Linux single-thread fork for `SCRIPT DEBUG YES` eliminating the 60s server stall; clarified `.9`/`.10` so verdict-assembler verification proves stale Oct 2 Tcl fails closed AND passes an isolated valid bundle without deadlocking on `6je5y.2`; wired `fr-runtime` compile prereq `.1` onto `.4`, `.5`, `.7`, `.22`, `.23`.
- **Pass 3 (compile-prereq consistency, telemetry coverage & cross-bead awareness):** Caught remaining `fr-runtime`-touching beads (`.2`, `.15`) and wired them onto `.1`; updated epic count (`23` children), `.6` references (`.4`+`.5`+`.22`), and `.16` live `rdb_private_type100_writes` assertion; added factual Dec 14 cross-link comments via `br comments add` on 10 existing active/blocked beads (`rc3-7xfds.1/.7/.9/.11/.14/.15/.19/.32`, `gng9g`, `gu5nf`).
- **Pass 4 (transitive reduction & coordination audit):** Removed 6 redundant transitive edges (`.3/.6/.8/.16/.21 -> .1` and `rc3-7xfds.20 -> .17`), wired missing `rc3-7xfds.12 -> .3` (so release orchestration verifies the Lua OOM gate), and wired `.17 -> .11` (preventing parallel conflict in `scripts/doc_truth_gate.py`).
- **Pass 5 (convergence verification):** **0 RC4 `br lint` warnings**, **0 cycles** (`br dep cycles`), **0 global priority inversions** across all 63 non-closed beads, **0 RC4 transitive redundancies**, **4 parallel zero-conflict `br ready` tracks** (`.1`, `.9`, `.11`, `.13`) with `bv --robot-triage` ranking `frankenredis-rc4-skw3a.1` #1 (PageRank 100%, directly unblocks 10 downstream issues; critical path `.1 -> .4 -> .17 -> .21`). **Zero further defects found — converged.**

---

## Decision on 2026-12-12

**Hold the release.** There is enough working software for a serious Redis 7.2.4
compatibility trial. A client can transact, replicate and move real data between
the two servers. A user cannot yet rely on full substitution, complete audit trails,
or the advertised performance envelope. The first obstacle to release is in the
upstream external test harness. There are also independent product failures.

The reference point is `main` at `b11e691bff25c0f53d2ad0545ce34b60d22b17ad`.
The newest tag found on the remote, `v0.3.0`, peels to `9ab8fc6c7`, 174 commits
behind that point. A checkout, a local executable and a published archive are
three different things. The expanded review at `62e4430cd` also tested the
signed Linux x86-64 v0.3.0 archive. No candidate has qualified for release.
**Keep the Redis source files intact when trialling a migration.** Both
FrankenRedis readers exited on a valid library named with double quotes,
including on an otherwise readable Redis snapshot.

Before this review, 3,453 of 3,469 issues were closed. Seven were open, two in
progress, one blocked and six deferred. **Finishing all 16 would still leave
gaps.** Even counting the five remaining RC2 items, the queue covered running Tcl,
publishing, latency sampling, remeasurement and specialist performance work.
It lacked explicit acceptance for the external process failure, matching the
raw log to the receipt, private CONFIG names, TCP parser evidence, calibrated
decisions, and several operator-facing claims. A deferred cluster umbrella
didn't define a restart or automatic migration test. Closed issues include
some narrower achievements than their titles imply.

### What a user can do

The target combines the README's user journeys with the
[V1 spec](planning/COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1.md) §§2, 4, 6, 9,
11 and 16–19. The port plan, nine Phase 2C packet plans, threat matrix, test log
schema and RaptorQ migration plan supply the invariants. Historical parity tables
describe milestones. They cannot establish current behavior. A **pass** below
is bounded by the stated inputs. **Partial** means a real path with known limits.
**Unproven** means evidence is insufficient. **Absent** means the runtime path
is missing or does nothing. File positions refer to the inspected working tree.

| # | Promise and status | Evidence and remaining gap |
|---|---|---|
| 1 | RESP2/3 and ordinary operations · pass on probes | Live HELLO 3 and HGETALL returned a map. MULTI, binary SET/GET and EXEC preserved an embedded NUL. PTTL reached −2 and GET returned nil after a 25 ms TTL. No inference about every split frame or eviction policy follows. |
| 2 | Redis command surface · partial | The live metadata gate matched 241 visible commands after normalization. Static arity covered 242 commands and 150 subcommands. The separate 129-subcommand check excludes Sentinel. Reply text, side effects, order and state still require execution. |
| 3 | Defaults and extension isolation · **failed** | The defaults gate reported two extra names. In both RESP2 and RESP3 Redis returned nothing for `CONFIG GET *fec*`. FrankenRedis returned `rdb-fec=no` and `aof-fec-segment-bytes=4194304`. See `fr-runtime/src/lib.rs` near 58844 and the exact-only ledger key for comparison. Preserve explicit administration of both settings. |
| 4 | Lua and functions · partial | The 26-step FCALL gate and a nested coroutine probe returning `[1,7,1,6]` passed. The runtime has KILL and memory guards. Existing local evidence covers interruption. That does not establish full Lua 5.1 semantics. |
| 5 | Lua debugging · **absent** | After `SCRIPT DEBUG SYNC` both servers said OK. On the same connection `EVAL 'return 7' 0` stopped at line 1 in Redis and returned `:7` immediately in FrankenRedis. The handler in `fr-command/src/lib.rs:29716` never arms the debugger. The closure of `bbtv` covered the mode surface. |
| 6 | ACLs and transport · partial | In both live servers the ordered rules `-@all -get +@read` permitted GET via ACL DRYRUN. A blanket denial-precedence description misleads. TLS termination is external by decision `xzdbc`. The server rejects nonzero tls-port. The threat model still asks for permission warnings. |
| 7 | Strict/hardened evidence · **failed** | The TCP parser emits a protocol error and closes before runtime event recording in `fr-server/src/main.rs:42811`. Controls and redaction requirements are below. |
| 8 | Decision quality · partial | `fr-config/src/lib.rs:131` has concrete rules. Near `fr-runtime/src/lib.rs:67591`, the event builder reuses one state digest, assigns confidence 1.0 and prints a generic packet test filter. A policy decision needs genuine state boundaries and reproducible evidence. §6 calibration, fallback and observed losses remain unproven. |
| 9 | RDB and multipart AOF · partial | Four directional transfers matched on two DBs and six value families. The release trial below covers a subset of upgrades. Goal 21 breaks migration. Rewrite crash boundaries and every DUMP form still need tests. `vbacn` tracks physical stream tombstones separately from observable values. |
| 10 | Hash field TTL · partial | Boot opt-in commands are distinct from file interchange. The RDB reader in `fr-persist/src/lib.rs` near 2174, 2230 and 8097 caps the version at 11 and knows a private type 100. That code cannot justify promising arbitrary Redis 7.4 files will load. |
| 11 | Repair and provenance · partial | Read-only `fr-fec verify-gate` succeeded for 51 top-level fixture primaries and 13 baseline primaries. Dual-codec startup and sealed AOF repair have separate local drill evidence. The active tail stays outside the sealed guarantee. The artifact gate's enumeration omits classes such as release evidence, migration manifests and reproducibility ledgers. |
| 12 | Replication · pass on probes | Bidirectional full and partial PSYNC, WAIT acknowledgements, DB selection, exactly-once INCR and digest comparison passed the cross-compatibility gate. Reconnect under sustained load and published upgrades need candidate evidence. |
| 13 | Event loop and background saves · partial | `fr-server/src/main.rs:7104,10940` uses real deferrals, a poll plan and 128 versus 4096 frame budgets. A modeled five-phase scheduler does not describe the whole loop. `fr-runtime/src/lib.rs:247,62929,63817` guards Linux fork with a thread check and has a synchronous fallback. The existing 60-PING probe doesn't demonstrate overlap throughout a flood or save. |
| 14 | Cluster · partial | Bus dispatch, gossip and failover are wired in `fr-server`. See `tcp_e2e_test.rs:14001` and `fr-conformance/tests/dst_simulation.rs:1344,1659`. Of 10,000 simulation seeds, 100 use full wire and 16,384 slots. The reduced runs use 300 slots and mixed transport. Simulated restarts retain state. Automatic replica migration and final-slot behavior still need work. |
| 15 | Sentinel · partial | Peer voting, config persistence and script paths exist. A prior local three-Sentinel quorum-two run passed. A fresh process restart from persisted state, split votes and upstream topology runners are separate proof obligations. |
| 16 | Full fidelity · **blocked** | 72/72 curated assertions passed. The unfiltered run stopped at 13/89 units. One focused failure also reproduced against stock Redis. A second differed. Neither the curated pass nor isolated runs can replace the default run. |
| 17 | Differential and adversarial testing · partial | 44 case files contain 5,076 cases. The live matrix names 41 with 4,926 cases. Reconcile `core_blocking`, `fr_p2c_006_replication_handshake` and `persist_replay` via appropriate topologies. These are inventory counts. For 33 fuzz targets 31 have same-name corpus directories. No current continuous-run proof was established. |
| 18 | Latency, throughput and memory · **unproven** | A prior noisy measurement missed both TTL and AOF relative p95 budgets. Its executable differs from the one probed here. Anonymous RSS calibration and peak process RSS answer different questions. |
| 19 | Embedding and operating guidance · partial | Parser, store, replay and runtime APIs exist. Examples need compile and execution checks. The cluster FAQ, Lua limits, field TTL files, ACL ordering, recovery, benchmark client and repository counts disagree across sections despite all nine doc checks passing. The README roadmap's dashboard adapter remains outstanding. |
| 20 | Reproducible release · **blocked** | The tracked full report completes 10/89. The historical v0.1.2 default report completes 13/89. No qualifying pair for the inspected candidate was established. The checked-in pre-release wrapper cannot establish all six §18 gates on one commit. |
| 21 | Persisted functions · **failed** | README scripting and persistence, packets 003/005. Quoted library metadata breaks live load and three Redis migration paths. A valid unquoted library survives all three. |
| 22 | GEO selection and order · **failed** | README lines 696–716. COUNT ANY membership changes with ASC or DESC. A separate pole-crossing query reverses the reply. |
| 23 | Eviction and RESP3 tracking · **failed** | README lines 345, 757 and packet 008. Both readers retained the sole volatile key in the upstream pressure scenario. No invalidation arrived. |
| 24 | Paused clients · **failed** | README blocking model, packets 001/003. A malformed write waits in the pause queue before reporting its arity error. |
| 25 | Deferred free and memory reporting · **partial** | README memory management and INFO, packets 001/004. UNLINK removes visibility. The observable memory and lazy-free counters diverge. |
| 26 | Nonempty differential execution · **failed** | V1 §18. Six scripts return zero with a missing candidate and also with a missing oracle. A success exit alone cannot qualify a comparison. |
| 27 | Traceability of contracts · **unproven** | Nine Phase 2C plans and TEST_LOG_SCHEMA_V1. A packet pass label does not identify which requirements ran in which process or mode. |
| 28 | Exhaustion of hardened allowances · **unproven** | EXISTING_REDIS_STRUCTURE §21.3 UZ-007 and contract tables 003, 004, 006–009 require six reason codes and strict outcomes. Neither the per-family accounting nor those events are demonstrated. |

### Diagnostic evidence and reproducibility

The workspace already contained changes in runtime, store, tests and two
verification scripts. Disk admission failed. No rebuild, full workspace test,
fresh benchmark, release, or change to a golden, threshold or upstream test was
made. Local prebuilt binaries were exercised in isolated working directories.
Their source commits are unverified. Distinguish the following SHA-256 identities.

| Executable or source | SHA-256 |
|---|---|
| [Published v0.3.0](https://github.com/Dicklesworthstone/frankenredis/releases/tag/v0.3.0) Linux x86-64 GNU archive | `a2a4adeb3fd2f72e3ddffc1b7d691c68efc5b737c0bb91289c798d0e698a4a5e` |
| Published executable | `f6082e1ae4ac6395478eba52d2e0db0f752dea1425b2936b9f6fe3283e5e6495` |
| `target/release-perf/frankenredis` | `77178c6cc0d365adaefde4d5437faa9efb93d141b0adf940d0e12bd5dd670dc3` |
| `legacy_redis_code/redis/src/redis-server` | `e837dbb2556cff6b777245f944c5f5601c144859ad9ea926d89c6596b6e32ec7` |
| Pinned 205-file Tcl tree for `d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7` | `5a8e1a7bad4534e11fc5dfbb408a302ce410330ef417a7fc02bcf94924672c48` |

**TCP and persistence.** The live probes used the repository's
`command_introspection_gate.py`, `function_fcall_gate.py`,
`config_defaults_gate.py` and `replication_cross_compat_gate.py` under `scripts/`.
For each file transfer, use fresh source and destination processes, disable
automatic snapshots, and enable DEBUG locally for comparison. Use SAVE for RDB
or `appendonly yes` with `appendfsync always` for the multipart tree. Write
`s=hello\0world` with an actual NUL, hash `h f x`, list `l a b`, set `set x y`,
sorted set `z 1.5 f`, stream `stream 1-0 k v` and `ttl=v PX 120000`.
In DB 3 set `s=db3` and increment `n`. Both readers in both directions
returned seven DB 0 keys, a positive TTL, correct DB 3 reads and DEBUG DIGEST
`21f1d9f836445dc87c04f1fa991c6bd55d1a4599`.

**Source checks.** The arity, subcommand coverage, error literal census and
documentation gates passed. The source scan counted 51 tracked Rust files
under crate `src` directories, 539,017 lines in the working tree. The doc
gate classified 12 crates as forbidding unsafe code and four with explicit
unsafe sites. AST searches for `todo!` and `unimplemented!` under `crates/`
returned no matches. The debugger example explains why this scan alone
cannot establish that a feature works.

**Hardened mode.** On fresh sockets send `*1\r\n!invalid\r\n`. The client
receives `ERR Protocol error: expected '$', got '!'`. No default ledger
appeared. With an explicit ledger and password protection, three repetitions
between unauthenticated controls produced three `auth.noauth_gate_violation`
rows including preflight and zero parse rows. The writer demonstrably worked.
An incomplete frame waiting for more bytes should produce no rejection event.

**Tcl.** For the full and focused diagnostics run the pinned `runtest` with
`--host 127.0.0.1 --port PORT --clients 1
--ignore-encoding --ignore-digest --no-latency --dont-clean --dont-pre-clean`.
Use an isolated directory and a fresh server with snapshots and AOF disabled
and DEBUG enabled. These diagnostics used upstream tests unchanged, the
curated script's selections and the full script's parser. The two cleanup
flags preserve files. This is diagnostic evidence only.

* The curated run omitted `--ignore-digest` and `--no-latency`, started
  with `--save ""` and used the curated script's individual selections.
  Passes by unit were 14 string, 11 incr, 13 keyspace, 19 multi and 15
  protocol, each selected assertion exactly once.
* No tags or isolation in the default sequence. Of 89 listed units, 13
  finished, 623 assertions passed, 24 were ignored, zero skipped and zero
  assertion errors parsed. Exit was 1 with the server alive. Both
  `anti_vacuity_ok` and `suite_passed` were false. The 76 unfinished units
  include the one that raised an exception.
* Add `--single unit/type/set --only 'SRANDMEMBER with a dict containing long chain'`.
  Both servers hit `key "pid" not known in dictionary`. The test calls
  `get_child_pid` (`tests/unit/type/set.tcl:1055,1074`,
  `tests/support/util.tcl:625`). External setup in
  `tests/support/server.tcl:343` lacks the Tcl-local PID. A server reply
  cannot populate that dictionary. Preserve the failing run and seek a
  supported invocation or an explicit upstream/owner resolution.
* Add `--single unit/latency-monitor --only 'LATENCY of expire events are correctly collected'`.
  This still runs with `--no-latency`. Redis passed. FrankenRedis returned
  only a 1,267 ms command event. The test expects `expire-cycle` at a 20 ms
  threshold after expiring one million members. Prior observations in
  `gng9g` suggest genuinely faster destruction. Time unlink, drop and deferred
  work separately before attributing the difference. Never manufacture a
  latency sample, slow the server, or silently excuse the assertion.

### What blocks the long-chain set test

The paired single-test logs for `frankenredis-rc3-7xfds.1` both end with
`[exception]: Executing test client: key "pid" not known in dictionary.`
The upstream `--host` option sets `::external`. In `tests/support/server.tcl`,
the branch at line 463 returns before managed startup records the PID at
line 615. The other PID assignment at line 773 belongs to managed restart.
`tests/test_helper.tcl:188` reads the local dictionary directly. An INFO
reply cannot fill this field. The pinned external path offers no supported
PID argument. The release owner needs an upstream-supported way to run
this case with real child ownership. Keep the release blocked and preserve
the default inventory, the source pin and the original skip decisions.

Two independent checks show what else needs attention after that exception.
On fresh loopback servers with DEBUG enabled and automatic saves and AOF
disabled, select DB 9, set `set-max-listpack-entries` to 0, insert 1,024
distinct strings into one set and add seven string keys. Repeat on fresh
servers with `rdb-key-save-delay` set to 0 and 100000 microseconds. Check
the setting by exact name, then observe BGSAVE through INFO persistence,
the server's own child list and the RDB file until the child exits.

| Executable | Delay read back | First observed completion | DEBUG HTSTATS-KEY myset full |
|---|---:|---:|---|
| Redis `e837dbb2` | 0 | 22 ms | 1,024 elements and chain statistics |
| Redis `e837dbb2` | 100000 | 830 ms | 1,024 elements and chain statistics |
| FrankenRedis `77178c6c` | 0 | 11 ms | No stats available |
| FrankenRedis `77178c6c` | 100000 | 11 ms | No stats available |

These are functional observations at roughly 10 ms polling intervals.
All four saves spawned a real child and produced an RDB. Redis calls
`debugDelay` per key in `src/rdb.c:1161`. The local binary accepted the
setting but finished before even one requested delay. Also,
`fr-command` returns a constant string for this debug query. It cannot
expose the `rehashing target` transition required by
`tests/unit/type/set.tcl:1005`. Verify actual rehash state and snapshot
behavior independently before attributing a later failure to the harness.

### Released behavior and the rest of the upstream suite

The archive and SHA256SUMS both verified with Minisign against the repository
key. The archive matched the signed checksum. The published executable and the
local one both identify as 0.3.0. Use the hashes above. All comparisons here
used loopback and separate data directories. The two binaries bracket a change
in behavior. Pinning a source revision for that change still requires a build.

**File compatibility.** `published_binary_persistence_gate.py` passed 174
checks. Only a simple previous-version SET and SAVE crosses the upgrade
boundary in that test. In a separate run the published server wrote RDB,
RDB with old sidecars, explicit `--aof legacy.aof` and `--appendonly yes`.
Both AOF layouts actually contained a manifest. Both binaries read copies,
wrote again and restarted. All 16 observations matched across binary bytes
including NUL and FF, a hash, list, sorted set, stream and pending entry,
an absolute expiry, a function returning 17, overlapping keys across DB 0
and 3 and a counter advancing from 1 to 2. Source hashes stayed fixed.
The old intact sidecar set passed offline verification. A separate one-byte
mutation to the primary failed startup with InvalidFrame. These old files
lacked authenticated generation metadata. Do not promise automatic repair
for them or infer a failure of generation-bound repair from that test.

**Reproduce the migration blocker.** On Redis 7.2.4 load the exact bytes
below with FUNCTION LOAD, set a marker and SAVE. Use separate copies for
an RDB, one manifest-free `appendonly.aof` consisting of that RDB followed
by a RESP SET, and a multipart base with a SET in its increment. Start each
reader with just the selected input. Check the original marker, the AOF tail
where applicable, and `FCALL foo 0`.

```lua
#!lua name="foo"
redis.register_function('foo',function() return 7 end)
```

Redis returned 7 on all three. Both FrankenRedis binaries exited 1 with
InvalidFrame on all three. Changing only the header to `#!lua name=foo`
gave nine successful reads. Live load also diverged on single quotes, uppercase
NAME and malformed headers. Compare `fr-store/src/lib.rs:45004–45111`
(split on whitespace, literal prefix) with `src/functions.c:896–950` in the
oracle (argument parsing and case-insensitive key comparison). Unify load
and metadata validation before checking replay. Preserve source bytes.
An independent replacement control initialized the old function to return
41. Redis accepted the quoted replacement, returned 7 and preserved the
exact code in LIST WITHCODE. Both FrankenRedis binaries retained 41. With
an empty registry they returned Function not found after the failed load.
All three retained 41 after an unterminated quote. This separates failure
to accept a valid program from loss of the previous definition.

**Beyond the first exception.** Starting each of 22 upstream units separately
with the flags above and `--single` produced 1,385 passing assertions, 34
ignored, zero skipped and seven failed assertions. Nineteen units finished.
Of 16 with exit zero, pubsubshard ran zero assertions and ignored two.
The six problematic units all passed individually on the stock control.
Never add isolated counts to 13/89 or use them to change default ordering.

| Unit | Local observation | Redis control and next inspection |
|---|---|---|
| functions | 91 passed, one error and an exception | 95 passed. Check empty engine and quoted library metadata at functions.tcl lines 1173 and 1200. |
| geo | 62 passed, two errors | 64 passed. With geo.tcl's NYC data the ANY subset contains wtc one, union square and central park n/q/r. Sorting the result introduces other members. At the pole Redis returns n1 then n2. Inspect candidate traversal in `fr-command/src/lib.rs:8799`. |
| tracking | 32 passed, failed eviction ordering, then OOM | 58 passed. Retest after isolating the budget. The exception after a failed cleanup is insufficient evidence of a separate defect. |
| pause | 13 passed, stopped at 75 seconds | 16 passed. The next test pauses writes for 100 seconds before an arity error. Check `fr-server/src/main.rs:9034,42438` on both fresh and deferred dispatch. |
| lazyfree | Two passed, set memory and stream counter failed | Four passed. INFO in `fr-command/src/lib.rs:19594` emits two literal zeros. Trace both `execute_plain_unlink_borrowed` and the general path. |
| latency-monitor | 14 passed, missing expire-cycle | 16 passed. Keep the existing `gng9g` measurement obligation. Check the measured interval at `fr-runtime/src/lib.rs:6297`. |

**Targeted controls.** Three fresh trials per executable produced the same
outcomes on each of the following probes.

* With HELLO 3 and tracking enabled, use volatile-random and maxmemory
  equal to used_memory minus mem_not_counted_for_evict plus 102400, as in
  tracking.tcl:466. SETEX and GET the sole volatile key. Issue
  `SETBIT big-key 1600000 0`, then `GETBIT big-key 0`, EXISTS and PING.
  Raw replies through PONG show Redis evicted one, pushed invalidate before
  the GETBIT integer and returned EXISTS 0. Both FrankenRedis binaries evicted
  zero, sent no push and returned EXISTS 1. Check budget units and read-side
  enforcement at `fr-runtime/src/lib.rs:55101` before changing push order.
  The ordinary tracking lifecycle test passes on both binaries.
* During `CLIENT PAUSE 8000 WRITE`, issue `SET FOO` on a second connection.
  Redis replied within the 450 ms observation and reported zero blocked.
  Both FrankenRedis servers counted one blocked and returned the identical
  arity error only after UNPAUSE. The bound is diagnostic. The decisive
  observation is the relative order and the blocked count.
* Replay list regression 593 with two pipelined BRPOPLPUSH requests from a
  to b, a second client moving b to c, barriers at one and two blocked,
  LPUSH a, then disconnect both. All three returned PONG, reached zero
  blocked within a second and left lengths 0, 0, 1. This covers one schedule.

For one fresh 100,000-member SADD and UNLINK on each server, all returned
EXISTS 0. Local used_memory was 803,248 before, 6,853,273 at peak and
2,906,375 after one second. Published readings were 0, 3,200,112 and
3,200,112. Redis reported 930,864, 3,311,432 and 994,720. Only Redis
showed pending then completed work. Separate live values, retained connection
capacity and allocator behavior before diagnosing a leak.

### Which differences affect a user of the release

The following comparisons reused the same 7.2.4 executable and script for
each binary. Eleven of the twelve paired checks passed on both. Each row
describes the scope of the comparison. Counts have different units.

| Comparison | Published and local outcomes | Boundary |
|---|---|---|
| ACL, SORT, FUNCTION, stream group reload | Both passed 33, 29, 26 and 9 respectively | The FUNCTION cases never exposed the quoted-name defect. |
| Command introspection, GETKEYS and GETKEYSANDFLAGS | Both passed normalized 241-command metadata and key extraction | The key extraction script exceeded an initial 45-second diagnostic limit on both. Both completed under a 310-second ceiling. |
| RESP3 types and command/keyspace statistics | Both passed 36 probes and 46 command rows with 37 hits and 20 misses | Reply shapes and sampled counters only |
| SCAN, multi-waiter fairness and tracking lifecycle | Both passed | SCAN includes post-reload and filters. Tracking did not cover the pressure case above. |
| CONFIG defaults | Both failed | Published exposed rdb-fec. Local also exposed aof-fec-segment-bytes. This is a regression in the observed wildcard surface. |

On four isolated scripting assertions, stock and local passed all four.
Published passed only SORT BY constant with GET. It failed plain SORT BY
constant, random numbers and EVAL error reporting. In tracking it stopped
earlier on a broken redirect. It also failed FLUSHDB ASYNC in lazyfree.
The local reruns of lazyfree and latency agreed with their initial runs.
The pause harness also timed out at 95 seconds on published
and 100 seconds on local. All three pause probes still answered PING.
These differences matter for the release notes even if the next build
passes the focused tests.

**A missing comparison can look green.** Run each script with `--bin`
pointing to an absent path and `--redis-bin` pointing to Redis, then
reverse which executable is missing. All 12 explicit launches printed
SKIP and exited zero across `acl_semantics`, `sort_semantics`,
`large_pipeline_drain`, `active_expire_reaping`, `config_persistence_reload`
and `object_encoding_boundary` (all under `scripts/` with suffix `_gate.py`).
In contrast, stream reload, FCALL, introspection and CONFIG defaults
returned nonzero with the missing candidate. The index-range and reload
encoding scripts have separate zero-exit branches when auto-discovery finds
nothing. Those branches were inspected only. This experiment targets the
individual programs. It does not show that /dsr currently calls every one.
Declare the required set before execution, bind actual child identities to
each run and reject missing, empty, skipped or orphaned mandatory results.

### How much the packet tests establish

The nine implementation plans specify **126 distinct U identifiers and 125
E identifiers**. These are intended scenarios, not observed executions. All
nine parity reports say READY_FOR_IMPL and mark both modes pass. Of 84
evidence strings, 74 match a Rust function name under crates. Nine name
optimization levers or reports. The other, `fr_p2c_003_u005_unknown_command_parity`,
appears as a log fixture's case label in `fr-conformance/src/lib.rs:5321`.
The presence or absence of that exact name cannot establish behavior.

The smoke tests at `fr-conformance/tests/smoke.rs:2697–2775` check fixture
totals and failures. The generic runner in `src/lib.rs:379` constructs a
runtime and invokes execute_frame. The parity report reader in
`src/phase2c_schema.rs:990` validates fields and readiness. Neither provides
the link from every contract row to a nonempty live observation. Case counts
below were read from fixture JSON and need not equal scenario counts.

| Packet and scope | Planned U / E | Fixture cases | Additional observation needed for the claim |
|---|---|---|---|
| 001 Event loop | 11 / 10 | 5 | Time progress on real sockets through write barriers, pause, saturation and expiration. E008 is absent from the plan's list. Preserve actual IDs. |
| 002 Protocol | 13 / 13 | 22 | Split input at each frame boundary and prove exact consumption, disconnect and ledger behavior. |
| 003 Dispatch | 18 / 18 | 8 | Compare error precedence, deferred effects, ACL order, GEO membership and function registration. |
| 004 Auth | 14 / 14 | 16 | Start with real users and recheck selectors, subscriber revocation and rollback on invalid reload. |
| 005 Persistence | 14 / 14 | 23 | Restart on real manifest chains. Cover incomplete MULTI, nonfinal corruption, quoted code and sync transition. |
| 006 Replication | 14 / 14 | 19 plus 8 handshake | Break a real stream across backlog limits, compare WAIT and WAITAOF offsets, roles and post-restart state. |
| 007 Cluster | 14 / 14 | 20 | Trace MOVED, ASK, blocked owner loss, epoch collisions and final-slot transfer on persistent nodes. |
| 008 Expire and evict | 14 / 14 | 16 | Measure deadline, pressure, victim and invalidation order under the same applied budget. |
| 009 TLS and config | 14 / 14 | 13 | Config model tests set listener flags at `fr-runtime/src/lib.rs:99374`. The real server rejects nonzero tls-port. Record external termination under xzdbc and test config rollback. Never convert model coverage into a native handshake claim. |

Use the contract and threat rows, actual test identity, mode, seed, input
hash, observation type and raw result as a join. Allow many-to-many links.
Fail an affected claim on a missing or empty required execution. Mark a
retired obligation with its explicit scope decision. Keep unrelated future
work outside the candidate's required set. The historical analysis and
structure documents supply risk questions, including UZ-001 through UZ-007.
The SQLite reference supplies an example format. It creates no Redis gate.

**Budget exhaustion.** The dispatch, auth, repl, cluster, expireevict and
tlscfg contract tables require the corresponding prefix followed by
`.hardened_budget_exhausted_failclosed`. A Rust source search found no
literal suffix. Frame scheduling budgets have a different purpose. First
trace any dynamically composed reasons, identify the allowed defense,
accounting unit, scope and reset rule, and force a real boundary. For
reachable paths compare strict mode with exhausted hardened mode on the same
bytes and pre-state. Preserve replies, order, fail-closed behavior and
redaction. An unreachable TLS listener requires a documented disposition.

### What would make the release evidence credible

**Protect the distinction between a test failure and an invalid run.**
The full parser in `scripts/upstream_redis_tcl_full.py:195–222` already detects
unit set differences. It still returned `error_count=1` and `suite_passed=true`
on this synthetic control with exit 0, server alive and one expected unit.

```text
[ok]: control (1 ms)
[err]: failure
[1/1 done]: unit/one (1 seconds)
```

This demonstrates a contradiction the parser accepts. It doesn't establish
that a real upstream process would exit 0 here. At the pinned HEAD the
`scripts/dsr_quality_gates.sh` reader looks for optional `fr_binary_sha256`.
The producer writes `frankenredis_binary_sha256`. The uncommitted reader
already addresses that mismatch. Both readers accept truthy flags and check
for log existence without reconstructing the verdict from the log. Neither
requires `release_qualifying=true`, which excludes tagged and isolated runs.
The source verifier checks the content manifest for a vendored tree but
checks HEAD alone for a Git checkout. Check actual test bytes in both cases.
Reconcile exact unit IDs, errors, process status and hashes before signing.
Keep the full sequential failure visible while isolated diagnostics progress.

**Separate current observations from earlier reports.** Two local, untracked
reports identify the same server hash as the TCP probes. The seven stages in
`rc2_whole_system_qualification_report.json` include a quorum-two Sentinel
failover, 40 WAIT keys, ten persistence cycles, Lua memory/KILL and sealed
incremental and RDB recovery. All stages report success. All six scale-one
workloads in `memory_calibration_gate_report.json` report success. Neither
was rerun for this review. A clean checkout needs reproducible evidence for
the chosen candidate including time overlap and peak process memory.

**Do not use the reported speed ratio as a release argument.**
`artifacts/rc2_slo_rebaseline_report.json` is local evidence from
`5e99e0e8c125a754088ff8e94795b7551554e7250c3273c8af45730c40116ae8`.
Its host failed the quiet check. The reported 14 wins, two losses, two
neutral cells and 1.3697× geomean are directional observations. In 17 of 18
cells at least one reported A/A median was outside [0.98, 1.02]. Even the
remaining cell, `set@p16`, needs independent controls. `fr-bench/src/main.rs:1090`
splits trials by parity. `scripts/rc2_slo_and_rebaseline.py` measures each
engine in sequence, divides summaries and exits successfully after writing
a report. These summaries cannot reconstruct paired confidence intervals.

| V1 §17 measure | What the existing data support | Next acceptance |
|---|---|---|
| RESP parser p95 | Superseded by end-to-end measurement per the spec amendment | State this disposition explicitly |
| Dispatch/store p95 | Spec cites 1.47 ms at pipeline 16. The historical comparison at `benchmark_gate.sh:420` checks throughput and p99 | Verify ≤1.5 ms on the specified mix |
| Throughput | 742,958 ops/s at pipeline 16, roughly 74–78k at pipeline 1 | Show pipeline and client headroom at the 150k target |
| Expiration p95 | 624 to 792 µs, **+26.92%** | ≤+8% against its own no-TTL arm |
| Every-second AOF p95 | 679 to 813 µs, **+19.73%** | ≤+12% against its own no-AOF arm |
| Replication | 1.570 ms p95 on 500-write bursts | Repeat against ≤250 ms with offsets and acknowledged state |
| Peak memory | Anonymous delta and accounting calibration available | Require actual peak RSS, ≤+10% regression |
| Tail | Historical self-comparisons available | Check ≤+10% p99 regression for every family |

Use the [benchmark methodology](BENCH_METHODOLOGY.md) on a qualifying
host. Record the original CPU set, server and client utilization, measured
executables, trial order, raw paired samples and independent nulls for both
engines. Reject any invalid null. Bootstrap the medians and require the
candidate interval wholly beyond the prespecified band derived from the
widest null interval. Retain losses and undecidable outcomes. Reproduce
performance changes in a single interleaved invocation with profile evidence,
one lever at a time. Keep G5 regression, live comparison, and the aspirational
1.10× target on separate lines. No additional speedup requirement for a release.

### Decisions under failure and uncertainty

**Recovery across an upgrade.** The local reader saved a new protected
RDB after loading the v0.3.0 data. On copies of this new generation, a
relocated complete set started successfully. Omitting the authentication
key while retaining generation metadata blocked even a clean primary.
An intact primary alone loaded as an ordinary RDB. That last trial gives
no generation assurance. Never strip metadata as a recovery procedure.

On fresh copies, flip one bit of byte 20 of the new RDB and leave the
sidecars alone. With the full set, the restored SHA-256 matched the clean
file, the single forensic backup matched the damaged file, and the v2
receipt reported committed, verified generation and one recovered block
using raptorq-2.x-rfc6330. The next start preserved the single backup and
receipt. Both starts returned the binary value, FCALL 17 and DB 3 counter 2.
Omitting either the key or symbols instead produced two failed starts each
with unchanged fixture files. Lock and diagnostic files were excluded.
The source set remained intact. This is a useful recovery result for one
RDB generation. It leaves interruption during publication, mixed-generation
sets, AOF rotation, and multi-block losses open.

**How to qualify the remaining cases.** Extend the existing harnesses with
these decision rules. None of the following proposals counts as a pass.

1. For each file type record the last acknowledged transaction, persisted
   offset, generation, manifest and checksums outside the server. Stop the
   process on either side of data sync, rename, directory sync, manifest
   switch and proof publication. Restart twice on copies. Compare with
   legal histories under the selected fsync policy. Reject mixed generations,
   partial transactions, duplicate increments and rollback of a guaranteed
   write. Rehearse restoring preserved source copies before traffic cutover.
2. Record client send, acceptance, state change, notification, reply, offset
   and disconnect as a partial order. Enumerate short interleavings of two
   clients and an observer, suppressing permutations only for independent
   events. Vary close before and after wake, timeout versus UNPAUSE and
   promotion versus WAIT. Require one legal Redis history per completed trial.
   Reduce a failure to the shortest retained input and schedule. A timing
   bound alone cannot prove ordering, exclusivity or eventual progress.
3. Keep the paired trial as the resampling unit. Estimate throughput ratios
   from paired log differences and preserve whole time blocks for correlated
   samples. Report simultaneous uncertainty for an all-workload claim and
   individual intervals for per-workload claims. Predeclare sample count,
   warmup, exclusions and stopping rule. As an illustration, even zero
   failures in three independent trials gives a one-sided 95% upper failure
   bound of `1 − 0.05^(1/3) ≈ 63.2%`. Repeated identical schedules may be
   correlated. Three matching observations cannot certify reliability.

### Bridge plan and ownership

The new epic is **`frankenredis-rc3-7xfds`**. Suffixes below are its child
IDs. Each pair goes from implementation to a separate regression task.
The prior-coverage column assesses the original 16 issues against the whole
outcome. Size is a planning estimate for each pair, from a localized change
(S) to cross-process or VM work (XL). It excludes waiting for infrastructure
or an upstream decision.

| Priority · size | Goals | Prior coverage | Owner and exit test |
|---|---|---|---|
| P0 · L | 16 | Partial | `.1 → .2` Tcl harness. Resolve process ownership and compare controls on both engines before certifying the full run. |
| P0 · M | 16, 20 | None | `.3 → .4` Tcl producer and /dsr verifier. Reject a swapped log, an isolated pass, stale executable and contradictory counters through the real entry point. |
| P0 · L | 4, 9, 16, 21 | General suite only | `.26 → .27` Store and persistence. Parse headers once, preserve payload bytes, replay real files and reject malformed replacement atomically. |
| P0 · M | 2, 16, 22 | General suite only | `.28 → .29` GEO. Match Redis cell traversal, stop ANY at COUNT before sorting, exercise both poles and STORE variants. |
| P0 · L | 1, 13, 16, 23 | General suite only | `.30 → .31` Runtime and server. Align measured and enforced memory, isolate eviction from push order and test both at the wire. |
| P0 · M | 1, 13, 16, 24 | General suite only | `.32 → .33` Pause. Align validation and queue admission, preserve valid write barriers and drain or disconnect exactly once. |
| P0 · L | 13, 16, 18, 25 | General suite only | `.34 → .35` Store and INFO. Account for retained buffers, observe real deferred destruction and verify completion and reset statistics. |
| P1 · S | 2, 3 | None | `.5 → .6` Runtime CONFIG. Compare wildcard results to Redis, then verify exact names, SET, REWRITE and restart across RESP versions. |
| P1 · M | 6–8 | None | `.7 → .8` TCP and runtime. Exercise fragmented and rejected requests, event counts, confidentiality, replay and failed writes. |
| P1 · L | 12, 13, 18 | Partial | `.9 → .10` Benchmark driver. Reject invalid controls, require concurrent flood and background work, recompute decisions from raw trials before remeasurement. |
| P1 · L | 1–4, 6, 9–13, 16–18, 20 | Partial | `.11 → .12` Qualification. Bind G1–G6 on one candidate. Test empty, mixed, stale, corrupt and missing evidence for each stage. |
| P1 · M | 2, 17, 20, 26 | No specific negative launch tests | `.36 → .37` Differential scripts. Refuse missing executables, distinguish optional diagnostics, require real comparisons and propagate failure through the release entry point. |
| P1 · L | 6–17, 20, 27 | No row-level proof task | `.38 → .39` Conformance. Join plans to actual test cases and receipts, reject wrong-mode or empty claims, and distinguish in-process checks from real topologies. |
| P1 · L | 4, 9–12, 20, 21 | Partial | `.42` Upgrade qualification after `.27`. Prove both-generation recovery and interrupted publishing on copies before the signed release task. |
| P1 · M | 2–6, 9–15, 17–20 | None | `.13 → .14` Documentation. Run the examples and migration paths, verify opt-ins and ensure contradictory claims fail in tracked-input tests. |
| P2 · L | 7, 8, 28 | None | `.40 → .41` Policy and runtime. Exercise each allowed budget through exhaustion, compare strict outcomes, and record scoped exclusions. |
| P2 · XL | 14 | Partial | `.15 → .16` Cluster. Implement final-slot and automatic migration transitions and compare live persistent restarts with a stock topology. |
| P2 · XL | 4, 5 | None | `.17 → .18` Lua, runtime and server. Stop, step, resume and abort on a real client. Check session isolation and effects in YES, SYNC and NO. |
| P2 · L | 7, 8, 13 | None | `.19 → .20` Policy. Separate fixed rules from estimates. Measure held-out loss, trigger drift fallback and preserve ordering and permissions. |
| P2 · M | 6, 9, 15 | None | `.21 → .22` File handling. Verify actionable ownership and permission warnings across reload and rewrite without exposing secrets. |
| P2 · L | 12, 15 | None | `.25` Sentinel qualification. Recreate real processes, interrupt election and script delivery, verify persisted votes and acknowledged offsets. |
| P3 · M | 19 | None | `.23 → .24` Operator adapter. Independently validate a read-only view that marks missing, stale or denied metrics as unknown. |

**Start now.** The harness, receipt and five product investigations can
start independently alongside `frankenredis-gng9g`. The latter blocks the unmodified assertion even if
correct timing explains the behavior. Preserve evidence of any mismatch.
Use `br show frankenredis-rc3-7xfds.3` for the verifier contract and
`br ready --json` for the current queue. Coordinate edits to the shared
Tcl runner between the test and verifier owners. Prioritize `.26` for the
user-facing startup failure. Investigate `.30` and `.34` on separate
processes before sharing any memory-accounting fix.

**Qualification order.** The existing
`frankenredis-rc2-upstream-tcl-ci-v040-epic-6je5y.2` owns the debug and
release-perf 89-unit runs after `.2`, `.4`, `.27`, `.29`, `.31`, `.33`, `.35`
and `gng9g`. Its sibling
`6je5y.3` owns signing and release after that run, `.12`, `.14` and `.42`.
Set the version before final verification and compare each unpacked
executable with the digest actually tested for its platform. Require canonical
`report.json` and `runtest.log` under `artifacts/upstream_redis_tcl_full/`,
verify the raw pair against the release executable and keep the other profile
distinct. Include v0.3.0 RDB, legacy and multipart AOF, functions and both
sidecar generations. A successful receipt validator by itself proves no
server behavior. Never tag on this review's diagnostics.

**Scanner scope.** UBS has no Markdown or JSONL scanner. An additional
scan of the two existing verification scripts flagged executable selection at
`upstream_redis_tcl_full.py:293`. This passes an argument list directly. The
unit name is an argument and the operator selects the upstream directory.
The relevant trust boundary is the executed test tree, including local
modifications, covered by `.3` and `.4`. The warning about `cd` at
`dsr_quality_gates.sh:18` overlooks the script's prior `set -euo pipefail`.
Neither script was changed during this audit.

**Initial handoff at `62e4430cd`.** The review added 26 records including
the epic, updated six existing records and closed none. That graph contained
3,495 issues with 42 non-closed. All new records passed `br lint`.
`br dep cycles` and an independent topological traversal found no cycles.
The full `bv` graph exceeds its cycle-analysis cutoff. The scoped
`bv --robot-insights --label reality-check-20261212` run computed zero cycles.
Triage ranked the receipt verifier first and the plan highlighted the
external PID investigation. The release join runs through `.12` after
`.4`, `.6`, `.8` and `.11`, plus `.14` and the separate full-suite proof.
For each closure preserve the scenario ID, seed, mode, binary and input
digests, expectation, actual result, durations, reason, replay command and
redacted evidence paths per [the test log schema](planning/TEST_LOG_SCHEMA_V1.md).
An isolated negative control must fail for the intended reason before a
positive verifier test can be trusted.

**Performance and later milestones.** `frankenredis-rc2-perf-memory-dlrc-epic-j6rnr.5`
retains the quiet-host rerun and audit of 42 historical claims, with
`vibu6` downstream. Keep `gu5nf`, `vag28 → hgqyu`, `pg0t9`, `5r1ry`,
`6oavn` and `xnw5u` scoped to their profiling and scaling questions.
`3hn7d` receives the live migration proof. The broader V1 work does not
block a scoped release unless a required test or a claimed feature depends
on it. Native module loading, built-in TLS and the retired runtime adapter
stay outside this plan. Keep topology and native ABI results separate from
external Tcl accounting.

### Review sequence and final handoff

The expanded review adds 17 children and updates 16 existing records.
Across both passes there are now 43 records under the review label, including
the epic. No issue was closed. There are 3,512 issues overall, 3,453 closed,
50 open, two in progress, one blocked and six deferred. The old queue
did not specify the five product regressions, negative launches, row-level
proof or UZ-007 acceptance. The suite umbrella would have surfaced only
some of these, and only if execution advanced beyond the first exception.

| Phase | Result of the review |
|---|---|
| 1 · Compare the promises with behavior | Extended the checklist from 20 to 28 goals. Compared the signed release, a local executable and Redis. Retained the failed unfiltered run and 43 distinct isolated Tcl invocations including controls and reruns. |
| 2 · Plan the bridge | Assigned each goal to a priority, size, implementation boundary and observable exit test. Kept operator decisions, release blockers and future capabilities separate. |
| 3a · Create the first tasks | Added `.26–.35` for five demonstrated differences. Each has a separate regression owner and blocks the complete-suite proof through its regression. |
| 4 · First revision | Expanded a missing-candidate check to both executable roles across six gates. Separated upgrade, focused scripting, ordinary cases and new regressions by binary hash. |
| 4 · Second revision | Compared all nine packet plans, fixtures and parity reports. Separated proof classes and identified six unresolved exhaustion events. |
| 4 · Third revision | Tested relocation and damaged generations. Added interrupted publication, partial-order checks, and uncertainty estimates for repeat measurements. |
| 3a · Update the tasks | Added `.36–.42`, expanded earlier tasks and linked the verification and upgrade work. Beads is available, so the alternative 3b path for a short list without a tracker does not apply. |
| 5 · First pass | Separated verifier acceptance from candidate success, checked versioning order and joined the two existing release tasks to their prerequisites. |
| 5 · Second pass | Added all-ignored, timeout, malformed-frame reader, stale definition and retained-buffer controls. |
| 5 · Third pass | Repeated replacement with distinct return values. Added key handling, recovery re-entry, vote persistence and acknowledgement versus durability checks. |
| 5 · Fourth pass | Checked task overlap and priorities. Assigned shared accounting, artifact identity and policy coordination without serializing independent investigations. |
| 5 · Fifth pass | No further task changes. Verified all goal links, task priorities, 20 implementation and regression pairs, standalone Sentinel and upgrade proofs, and release dependencies. |

`br ready` lists 21 children ready to start. `bv --robot-triage` ranks
`.26`, `.3` and `.7` first. The plan highlights `.1`. The two independent
joins are the full Tcl run above and `.12` after `.4`, `.6`, `.8`, `.11`,
`.37` and `.39`. The cold upgrade can proceed after `.27`. All 43 records
passed lint. The scoped graph computed zero cycles and the full dependency
check was clean. The automated forecast's average confidence was 0.49.
It cannot support a ship date, particularly while the upstream harness
decision and build capacity remain unresolved.

**Exit condition.** Keep the release on hold until the candidate evidence
is complete. Closing all planned work would cover the known gaps only if
each closure includes the specified evidence. More failures can emerge in
the unfinished units. Every new difference needs a reproducer and an explicit
disposition before any claim of full parity.

---

## Historical review from 2026-12-10

The snapshot below preserves the earlier reasoning and IDs. Its counts, task
states, release instructions and checklists are superseded by the review above
and current AGENTS.md. In particular only `/dsr` is authorized for release work.

> **Date:** 2026-12-10
> **Baseline Commit:** `21d66be5688b8b716a80cee73c4b5ca8ff4e47bc` (`main`)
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
   - **Automated release/verification pipeline uses `/dsr` ONLY (GitHub Actions intentionally disabled & forbidden):** Per explicit operator policy (`AGENTS.md`), FrankenRedis NEVER uses GitHub Actions for CI or releases (`enabled: false` is intentional) and ONLY uses **`/dsr`** (`dsr`) + fail-closed `rch`. However, the `/dsr` qualification gate has not yet been driven end-to-end for `v0.4.0` or integrated with `89/89` Tcl + `doc_truth_gate.py`.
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
   - **Unwired `/dsr` pre-release verification loop** (GitHub Actions is intentionally disabled and forbidden; verification must run locally / via `rch` and `/dsr` without stale `.github/workflows/*` dependencies).
   - **No disciplined bridge backlog** — 99.6% of beads are closed, and the remaining 13 beads are almost exclusively micro-perf/harness items (`12 perf + 1 bug`), leaving critical safety (`fork()`+`WriterPool`), security (`SCRIPT KILL` escape, Lua OOM, AUTH throttling), full 89/89 Tcl closure, RaptorQ 2.x migration, Cluster Bus wiring, DLRC resolution, and release qualification completely untracked!
   - **Missing quiet-host ratification + mixed-workload measurement** (`vibu6`, `g3z6n`, `hgqyu`, `vag28`) preventing honest release-grade performance ratcheting.

4. **If we implemented ALL 13 open/in-progress/blocked/deferred beads, would we close the vision gap completely? Why or why not?**
   - **NO — not even close.** Of the 13 non-closed beads, **12 are performance/harness beads** (`5r1ry`, `6oavn`, `e1w1r`, `g3z6n`, `gu5nf`, `hgqyu`, `pg0t9`, `vag28`, `vibu6`, `xnw5u`, plus `vbacn` stream tombstones and `3hn7d` deferred cluster epic) and **only 1 is a correctness bug** (`gng9g`).
   - Completing all 13 would STILL leave: (a) `/dsr` pre-release verification & `89/89` Tcl qualification unrun, (b) upstream Redis 7.2.4 Tcl suite unverified beyond `v0.1.2`/`v0.2.0` stops, (c) multi-threaded `fork()` + `WriterPool` + `mimalloc` deadlock hazard live in production, (d) `SCRIPT KILL` caught by `pcall`/`xpcall` & unbounded Lua memory DoS, (e) zero AUTH rate limiting & silent `CONFIG SET tls-port`, (f) `raptorq` 1.8.1 → 2.x migration & incremental AOF FEC unexecuted, (g) Sentinel notification script events incomplete, (h) `fr-eventloop` DLRC claim & dead `ecosystem`/`icu_*` deps unresolved, (i) `O(chunks²)` large-SET zero-fill & `used_memory` ↔ `VmRSS` divergence unfixed, (j) 25 doc/config contradictions & stale `v0.3.0` release unaddressed.

5. **What vision goals have ZERO bead coverage (`NO_BEAD`)?**
   - See the **13 `NO_BEAD` items** flagged directly in the Vision Checklist below!

---

## 2. Vision Checklist (20 Testable Goals vs Ground Truth)

| # | Goal | Source | Status | Severity | Bead Coverage | Concrete Evidence |
|---|---|---|---|---|---|---|
| 1 | Complete Redis 7.2.4 command surface (242 commands, 150 subcommands) & core protocol parity | README L39,93; SPEC §3 | `WORKING` | — | Closed | Live today: `command_arity_gate` 242/242+150/150 PASS; `config_set_validation` 0/195 div; `error_literal_census` 208/208 PASS; `protocol_client_parity` 45/45 PASS; `lua_string_sweep` 0 div; `aof_propagation_stream` 37/37 PASS |
| 2 | Complete upstream Redis 7.2.4 external-mode Tcl suite green (`89/89` units, `anti_vacuity_ok=true`, durable release receipts) | AGENTS.md L283-313; README L40,1390-1399 | `REGRESSED` / `PARTIAL` | **Critical** | Partial (`gng9g` only; **`NO_BEAD`** for 89/89 closure + local harness SHA/Tcl fix + CI release build) | Issue #3 open; latest committed artifact is `v0.1.2` (`13/89` / `21/89`); `v0.3.0` had no counts; `gng9g` reproduced live today; CI workflow runs debug build and unconditionally fails |
| 3 | Working `/dsr` + `rch` verification & release gates on `main` (NO GitHub Actions — `/dsr` ONLY) | AGENTS.md; SPEC §18 | `PARTIAL` | **Critical** | **`NO_BEAD`** | GitHub Actions is intentionally disabled & forbidden (`enabled: false`); verification/release gates must run cleanly via `/dsr` (`dsr quality`/`build`/`release`) and fail-closed `rch` scripts rather than stale `.github/workflows/*` |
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

#### Gap #3 (Critical — `NO_BEAD`): Harden `/dsr` Release Qualification Pipeline + Cut Qualified `v0.4.0` Release (NO GitHub Actions)
- **Current state:** GitHub Actions is intentionally disabled & forbidden (`AGENTS.md`: NEVER use GitHub Actions — ONLY ever use `/dsr`); `v0.3.0` is 122 commits behind `main`; Issues `#1` and `#3` are stale; stale README/AGENTS references still point to `.github/workflows/*`.
- **Target state:**
  1. Wire all quality & conformance gates (`rch` build/test, `scripts/upstream_redis_tcl_full.py` on `--profile release-perf`, `scripts/doc_truth_gate.py`, persistence upgrade checks) into the `/dsr` pre-release verification flow (zero GitHub Actions usage).
  2. Cut and qualify **`v0.4.0`** via **`/dsr`** (`dsr quality` / `dsr build` / `dsr signing` / `dsr release`), commit durable `artifacts/upstream_redis_tcl_full/` receipts, and update/reconcile GitHub Issues `#1` and `#3`.
- **Success criteria:**
  - [ ] `/dsr` quality, build, signing, and `v0.3.0 -> v0.4.0` persistence upgrade checks pass green on `main`; `scripts/upstream_redis_tcl_full.py` passes `89/89` (`anti_vacuity_ok=true`).
  - [ ] `v0.4.0` release published via `/dsr` with signed binaries, committed `89/89` Tcl receipts, and reconciled Issues `#1` & `#3`.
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

    G3["Gap #3: /dsr Verification Pipeline + Release Qualified v0.4.0"]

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
- [ ] **`/dsr` Release Qualification (NO GitHub Actions):** `dsr quality`, `dsr build`, `dsr signing`, `v0.3.0 -> v0.4.0` persistence upgrade checks, and `scripts/doc_truth_gate.py` all green on `main`.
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
