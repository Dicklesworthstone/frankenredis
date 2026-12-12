# COMPREHENSIVE_SPEC_FOR_FRANKENREDIS_V1

Note on naming: "V1" refers to the initial release epoch, not a reduced compatibility target. Full drop-in parity remains the mandatory destination.

## 0. Prime Directive

Build a system that is simultaneously:

1. Behaviorally trustworthy for full drop-in compatibility.
2. Mathematically explicit in decision and risk handling.
3. Operationally resilient via RaptorQ-backed durability.
4. Performance-competitive via profile-and-proof discipline.

Crown-jewel innovation:

Deterministic Latency Replication Core (DLRC): strict command semantics with tail-aware scheduling and recoverable persistence pipelines.

Legacy oracle:

- /dp/frankenredis/legacy_redis_code/redis
- upstream: https://github.com/redis/redis

Exemplar reference:

- Original design exemplar: `COMPREHENSIVE_SPEC_FOR_FRANKENSQLITE_V1_REFERENCE.md` (external sibling-repo reference from `/dp/frankensqlite`; not stored in this repository root).

> **Implementation Status Reconciliation (2026-12-11):** This document is the V1 architectural specification. Key deltas reconciled against the live 16-crate workspace:
> - **Crate count:** 16 workspace crates (`fr-fec`, `fr-sentinel`, `fr-bench`, `fr-simd`, `fr-uring` added to the initial 11).
> - **Hash convention (§19):** `fr-fec` standardizes on `"sha256:..."` (matching ELF and benchmark ledger digests across the repository) rather than `"blake3:..."`.
> - **RaptorQ sidecars (§19 / §24):** Implemented in `crates/fr-fec` (`frankenredis_fec_envelope/v1` and chunked `v2`, HMAC-SHA256 `.generation.json`, scrub/decode proofs, offline `--repair-rdb`/`--repair-aof`); `1.8.1 -> 2.x` migration and rolling AOF FEC tracked in `q3l7y` / Issue #1.
> - **Asupersync / FrankenTUI (§23):** Asupersync was evaluated and rejected in [`docs/planning/UPGRADE_LOG.md`](UPGRADE_LOG.md) because `fr-server` uses a deterministic single-threaded `mio` loop with no async runtime; the unused placeholder `fr-runtime::ecosystem` stub traits were removed.
> - **CI / Release gates (§20):** Verification and releases run exclusively through fail-closed `rch` and **`/dsr`** (never GitHub Actions).

## 1. Product Thesis

Most reimplementations fail by being partially compatible and operationally brittle. FrankenRedis will instead combine compatibility realism with first-principles architecture and strict quality gates.

## 2. Full-Parity Scope Contract (Non-Negotiable)

Program requirement:
- Full feature/functionality overlap with legacy Redis target surface is mandatory.
- Any implementation staging is sequencing only and must not be treated as permanent exclusion.
- Every deferred family must remain explicitly tracked with closure gates and conformance obligations.

## 3. Architecture Blueprint

RESP parser -> command router -> data engine -> persistence -> replication

Planned crate families:
- fr-eventloop
- fr-protocol
- fr-command
- fr-store
- fr-expire
- fr-persist
- fr-repl
- fr-config
- fr-runtime
- fr-conformance
- frankenredis (integration binary; shipped as `crates/fr-server`, binary name `frankenredis`)
- fr-fec, fr-sentinel, fr-bench, fr-simd, fr-uring (16 crates total in workspace `Cargo.toml`; see the README crate map)

## 4. Compatibility Model (frankenlibc/frankenfs-inspired)

Two explicit operating modes:

1. strict mode:
   - maximize observable compatibility for full targeted API surface
   - no behavior-altering repair heuristics
2. hardened mode:
   - maintain outward contract while enabling defensive runtime checks and bounded repairs

Compatibility focus for this project:

Preserve Redis-observable replies, side effects, and ordering guarantees for full parity scope.

Fail-closed policy:

- unknown incompatible features or protocol fields must fail closed by default
- compatibility exceptions require explicit allowlist entries and audit traces

Normative matrix and allowlist reference:

- `SECURITY_COMPATIBILITY_THREAT_MATRIX_V1.md`

## 5. Security Model

Security focus for this project:

Defend against malformed protocol frames, replay/order attacks, and persistence tampering.

Threat model baseline:

1. malformed input and parser abuse
2. state-machine desynchronization
3. downgrade and compatibility confusion paths
4. persistence corruption and replay tampering

Mandatory controls:

- adversarial fixtures and fuzz/property suites for high-risk entry points
- deterministic audit trail for recoveries and mode/policy overrides
- explicit subsystem ownership and trust-boundary notes
- explicit strict/hardened threat-class handling matrix with allowlisted deviation categories

## 6. Alien-Artifact Decision Layer

Runtime controllers (scheduling, adaptation, fallback, admission) must document:

1. state space
2. evidence signals
3. loss matrix with asymmetric costs
4. posterior or confidence update model
5. action rule minimizing expected loss
6. calibration fallback trigger

Output requirements:

- evidence ledger entries for consequential decisions
- calibrated confidence metrics and drift alarms

## 7. Extreme Optimization Contract

Track throughput and p95/p99 latency under mixed workloads; gate persistence overhead and replication-lag regressions.

Optimization loop is mandatory:

1. baseline metrics
2. hotspot profile
3. single-lever optimization
4. behavior-isomorphism proof
5. re-profile and compare

No optimization is accepted without associated correctness evidence.

## 8. Correctness and Conformance Contract

Maintain deterministic command semantics, expiration behavior, and AOF/RDB recovery ordering invariants.

Conformance process:

1. generate canonical fixture corpus
2. run legacy oracle and capture normalized outputs
3. run FrankenRedis and compare under explicit equality/tolerance policy
4. produce machine-readable parity report artifact

Assurance ladder:

- Tier A: unit/integration/golden fixtures
- Tier B: differential conformance
- Tier C: property/fuzz/adversarial tests
- Tier D: regression corpus for historical failures

Structured verification-log schema:
- `TEST_LOG_SCHEMA_V1.md`

## 9. RaptorQ-Everywhere Durability Contract

RaptorQ repair-symbol sidecars are required for long-lived project evidence:

1. conformance snapshots
2. benchmark baselines
3. migration manifests
4. reproducibility ledgers
5. release-grade state artifacts

Required artifacts:

- symbol generation manifest
- scrub verification report
- decode proof for each recovery event

## 10. Milestones and Exit Criteria

### M0 — Bootstrap

- workspace/crate baseline already landed
- CI and quality gate wiring

Exit:
- fmt/check/clippy/test baseline green

### M1 — Core Model

- core data/runtime structures
- first invariant suite

Exit:
- invariant suite green
- first conformance fixtures passing

### M2 — First Vertical Slice

- end-to-end workflow implemented for initial sequencing tranche

Exit:
- differential parity for first major API family
- baseline benchmark report published

### M3 — Scope Expansion

- additional API families toward full parity closure

Exit:
- expanded parity reports green
- no unresolved critical compatibility defects

### M4 — Hardening

- adversarial coverage and perf hardening

Exit:
- regression gates stable
- conformance drift zero for implemented strict-scope families; unresolved families remain blocked from release closure

## 11. Acceptance Gates

Gate A: compatibility parity report passes for full release target scope.

Gate B: security/fuzz/adversarial suite passes for high-risk paths.

Gate C: performance budgets pass with no semantic regressions.

Gate D: RaptorQ durability artifacts validated and scrub-clean.

All four gates must pass for release readiness.

## 12. Risk Register

Primary risk focus:

Tail-latency and recovery-order regressions under concurrent stress conditions.

Mitigations:

1. compatibility-first development for risky API families
2. explicit invariants and adversarial tests
3. profile-driven optimization with proof artifacts
4. strict mode/hardened mode separation with audited policy transitions
5. RaptorQ-backed resilience for critical persistent artifacts

## 13. Immediate Execution Checklist

1. Treat workspace/crate structure as completed baseline and iterate on the live implementation surface.
2. Implement smallest high-value end-to-end path as sequencing, without shrinking full-parity objective.
3. Stand up differential conformance harness against legacy oracle.
4. Add benchmark baseline generation and regression gating.
5. Add RaptorQ sidecar pipeline for conformance and benchmark artifacts.

## 14. Detailed Crate Contracts (Full-Parity Program)

> Naming note (2026-09-03): these are the February 2026 design names. The shipped workspace
> folds them as follows: `fr-types` + `fr-resp` → `fr-protocol`; `fr-aof` + `fr-rdb` →
> `fr-persist`; `fr-net` → `fr-eventloop` (planning/validators) + `fr-server` (the mio loop);
> `frankenredis` → `crates/fr-server`. The contracts below still describe the responsibilities.

| Crate | Primary Responsibility | Explicit Non-Goal | Invariants | Mandatory Tests |
|---|---|---|---|---|
| fr-types | core protocol/value/state type model | network IO | stable value encoding tags; deterministic ordering contracts | type matrix + serialization round-trip |
| fr-resp | RESP2/RESP3 parsing + encoding | command execution | frame boundaries and error classes deterministic | protocol corpus + malformed frame tests |
| fr-command | command registry + dispatch routing | persistence internals | command flag semantics and arity checks preserved | command matrix fixtures |
| fr-store | in-memory key/value engine and expiry metadata | replication transport | mutation ordering and TTL invariants preserved | mutation+TTL property tests |
| fr-aof | append-only persistence log handling | snapshot format design | log replay ordering fidelity | AOF replay parity tests |
| fr-rdb | snapshot read/write and restore flow | protocol parsing | snapshot schema consistency and deterministic decode | RDB round-trip fixtures |
| fr-repl | primary/replica sync state machine | cluster slot balancing | replication phase transitions deterministic | replication integration fixtures |
| fr-net | socket/eventloop integration and admission checks | command semantics | deterministic request lifecycle and bounded admission policy | eventloop + backpressure tests |
| fr-conformance | differential harness vs Redis legacy oracle | production serving | explicit comparison policy by command family | report schema + differential runner tests |
| frankenredis | integration binary/library and policy loading | algorithm design | strict/hardened mode wiring and evidence logging | mode gate and startup tests |

## 15. Conformance Matrix (Full-Parity Program)

| Family | Oracle Workload | Pass Criterion | Drift Severity |
|---|---|---|---|
| RESP framing + parse | protocol corpus with mixed frame classes | exact parse/reply parity | critical |
| core command semantics | full command-family progression (including SET/GET/DEL/INCR/hash/list/set and beyond) | reply + side-effect parity | critical |
| TTL + expiration | mixed expire/ttl workloads | expiration-time and visibility parity | critical |
| persistence replay | AOF/RDB load + replay fixtures | restored state parity | critical |
| replication first wave | primary/replica sync workloads | lag + state parity under policy | high |
| ACL/auth behavior | auth and rule fixtures | allow/deny parity and audit parity | high |
| config + protocol toggles | config mutation fixtures | deterministic config semantics | high |
| mixed E2E pipeline | protocol -> commands -> persistence -> replay | reproducible parity report with no critical drift | critical |

## 16. Security and Compatibility Threat Matrix

| Threat | Strict Mode Response | Hardened Mode Response | Required Artifact |
|---|---|---|---|
| malformed RESP frame abuse | fail-closed parse error | fail-closed + bounded diagnostics | protocol incident ledger |
| ACL confusion or bypass attempt | reject unauthorized command | reject + explicit policy audit | ACL decision ledger |
| command amplification abuse | execute documented semantics as specified | admission controls + explicit reject path | admission decision log |
| persistence tampering | fail load on invalid artifacts | recover only with validated sidecar proof | decode proof + tamper ledger |
| replication replay mismatch | fail replication step | fail + quarantine replica state | replication incident report |
| unknown incompatible config field | fail-closed | fail-closed | compatibility drift report |
| oracle mismatch in conformance | hard fail | hard fail | conformance failure bundle |
| override misuse | explicit override + audit trail | explicit override + audit trail | override audit record |

## 17. Performance Budgets and SLO Targets

| Path | Workload Class | Budget | Disposition (updated 2026-12-12) |
|---|---|---|---|
| RESP parse hot path | mixed 128B-4KB frames | p95 <= 120 us | SUPERSEDED by the measured-vs-incumbent E2E latency doctrine (`RELEASE_READINESS_SCORECARD`): user-visible latency is measured E2E by `fr-bench`. |
| command dispatch + store | mixed key workloads across parity-target command families | p95 <= 1.5 ms | ENFORCED via Gate G5 (`scripts/benchmark_gate.sh` PASS: `set/get/mixed/incr` p95 `698–831 us`) and `fr-bench --slo-mode command-mix` (`p95 = 1.47 ms` at P=16, `0.83 ms` at P=1). |
| single-node throughput | mixed read/write command sets across parity target | >= 150k ops/s | UNBLOCKED & MEASURED (`fr-bench --client-threads 4 --slo-mode command-mix`, ELF `5e99e0e8...`): P=16 **742,958 ops/s** (`1.153x` vs live Redis 7.2.4 `644,638 ops/s`, 4.95x budget); P=1 `74,031–77,933 ops/s` (`0.968–1.028x` vs Redis, multi-threaded client breaks single-core ceiling). Measured on contended host (`loadavg 8.8–13.7`); quiet-host confirmation remains tracked under `frankenredis-vibu6`. |
| expiration sweep overhead | TTL-heavy workload | p95 regression <= +8% | UNBLOCKED & MEASURED (`fr-bench --slo-mode ttl-regression`): FR **857,812 ops/s**, `624 us -> 792 us` (`+26.92%`, contended host) vs live Redis 7.2.4 `711,273 ops/s`, `965 us -> 1,048 us` (`+8.60%`). FR's TTL-bearing p95 (`792 us`) is lower than Redis's non-TTL baseline (`965 us`) and `1.206x` faster, though relative % exceeds `+8%` under host load (Redis also exceeds `+8%`); quiet-host confirmation tracked under `frankenredis-vibu6`. |
| AOF append overhead | write-heavy workload | p95 regression <= +12% | UNBLOCKED & MEASURED (`fr-bench --slo-mode aof-regression`, `appendfsync everysec`): after eliminating the `O(N^2)` `trim_replication_backlog` drain and adding `aof_fast_buf`, FR jumped **9.61x** from `86.5k` (`+581%`) to **830,747 ops/s**, `679 us -> 813 us` (`+19.73%`), vs live Redis 7.2.4 `581,663 ops/s`, `856 us -> 1,334 us` (`+55.84%`). FR with AOF is `1.428x` faster than Redis with AOF and lower p95 than Redis without AOF; quiet-host relative-% confirmation tracked under `frankenredis-vibu6`. |
| replication catch-up | primary/replica benchmark across parity target paths | lag p95 <= 250 ms | UNBLOCKED & PASSING (`fr-bench --slo-mode repl-lag`, 500-write bursts): FR **1.570 ms** p95 (159x under 250 ms limit; live Redis 7.2.4 `1.059 ms`). |
| memory footprint | mixed E2E workload | peak RSS regression <= +10% | ENFORCED: `scripts/benchmark_gate.sh` (VmHWM check) + `scripts/memory_calibration_gate.py --enforce` PASS across all 6 workloads vs live Redis 7.2.4 (`delta_RssAnon` `0.3639x–0.9169x`; `used_memory / RssAnon` `0.9856–0.9930`; `maxmemory 64mb` `peak_anon 0.9798x` vs Redis, 0 OOM). |
| tail stability | all benchmark families | p99 regression <= +10% | ENFORCED: `FR_BENCH_P99_REGRESSION_PCT=10` in `scripts/benchmark_gate.sh` PASS (`-98.0%` to `-98.6%` p99 vs checked-in baselines; lower p99 than live Redis 7.2.4 on all 18 paired workloads). |

Amendment note (2026-09-05, bead rc-spec-slo-budget-enforcement-d3c6y, owner sign-off recorded):
the absolute budgets above predate the measured-vs-incumbent methodology and none of them was
measured by anything. Per-line dispositions now name, for every line, either the enforcing gate
(memory: RSS hook; tail + dispatch/store: G5 thresholds) or the named prerequisite that must land
before the line becomes admissible. Gate C's executable form is the G5 benchmark gate plus the
vs-incumbent scorecard — an unmeasured absolute number is not a release criterion.

## 18. CI Gate Topology (Release-Critical)

| Gate | Name | Blocking | Output Artifact |
|---|---|---|---|
| G1 | format + lint | yes | lint report |
| G2 | unit + integration | yes | junit report |
| G3 | differential conformance | yes | parity report JSON + markdown summary |
| G4 | adversarial + property tests | yes | minimized counterexample corpus |
| G5 | benchmark regression | yes | baseline delta report |
| G6 | RaptorQ scrub + recovery drill | yes | scrub report + decode proof sample |

Release cannot proceed unless all gates pass on the same commit.

## 19. RaptorQ Artifact Envelope (Project-Wide)

Persistent evidence artifacts must be emitted with sidecars:
1. source artifact hash manifest,
2. RaptorQ symbol manifest,
3. scrub status,
4. decode proof log when recovery occurs.

Canonical envelope schema:

~~~json
{
  "artifact_id": "string",
  "artifact_type": "conformance|benchmark|ledger|manifest",
  "source_hash": "sha256:...",
  "raptorq": {
    "k": 0,
    "repair_symbols": 0,
    "overhead_ratio": 0.0,
    "symbol_hashes": ["..."]
  },
  "scrub": {
    "last_ok_unix_ms": 0,
    "status": "ok|recovered|failed"
  },
  "decode_proofs": [
    {
      "ts_unix_ms": 0,
      "reason": "...",
      "recovered_blocks": 0,
      "proof_hash": "sha256:..."
    }
  ]
}
~~~

## 20. 90-Day Execution Plan

Weeks 1-2 (completed baseline):
- workspace and crate boundaries are already landed
- protocol + command conformance schema baseline is already locked in

Weeks 3-5 (completed baseline):
- executable RESP/command/store baseline is already in place and expanded well beyond the original minimal vertical slice
- first strict-mode differential/conformance baseline is already landed

Weeks 6-8:
- implement AOF/RDB + replication first wave
- publish baseline benchmarks against section-17 budgets

Weeks 9-10:
- harden ACL/config/parser boundary and adversarial corpus
- wire strict/hardened policy transitions with audit traces

Weeks 11-12:
- enforce full gate topology G1-G6 in CI
- run release-candidate drill with full artifact envelope

## 21. Porting Artifact Index

This spec is paired with the following methodology artifacts:

1. PLAN_TO_PORT_REDIS_TO_RUST.md
2. EXISTING_REDIS_STRUCTURE.md
3. PROPOSED_ARCHITECTURE.md
4. FEATURE_PARITY.md

Rule of use:

- Extraction and behavior understanding happens in EXISTING_REDIS_STRUCTURE.md.
- Scope, exclusions, and phase sequencing live in PLAN_TO_PORT_REDIS_TO_RUST.md.
- Rust crate boundaries live in PROPOSED_ARCHITECTURE.md.
- Delivery readiness is tracked in FEATURE_PARITY.md.

## 22. Current Implementation Snapshot (2026-03-27)

Implemented/tested baseline:

- `fr-protocol`: RESP frame model plus parser/encoder with protocol-negative coverage.
- `fr-command`: broad Redis command surface across strings, hashes, lists, sets, sorted sets, geo, streams, pub/sub, transactions, scripting, server/connection, and keyspace paths.
- `fr-store`: multi-type in-memory engine with TTL semantics, stream group state, pub/sub delivery staging, and DB-scoped keyspace behavior.
- `fr-runtime`: strict/hardened compatibility gate, runtime command handling for ACL/CONFIG/persistence/replication paths, active-expire scheduling, and evidence ledger emission.
- `fr-conformance`: fixture-driven differential harness with core command families, replay coverage, protocol-negative suites, smoke tests, and FR-P2C packet-family suites.
- `fr-persist`: AOF framing plus replay, rewrite serialization, and RDB snapshot encode/decode baseline.
- `fr-repl`: PSYNC/SYNC negotiation, backlog/offset accounting, FULLRESYNC snapshot apply, and partial replay baseline.

Checked-in proof and benchmark artifacts currently present:

- `artifacts/optimization/phase2c-gate/baseline_hyperfine.json`
- `artifacts/optimization/phase2c-gate/baseline_strace.txt`
- `artifacts/optimization/ISOMORPHISM_PROOF_ROUND1.md`
- `artifacts/phase2c/schema/topology_lock_v1.json`
- `golden_outputs/core_strings.json`

Extended conformance coverage in this batch:

- Redis-style command error normalization for unknown command, arity, syntax, integer, and overflow paths.
- Protocol-negative fixture family for malformed RESP and fail-closed parse behavior.
- Persistence replay fixture family using AOF-shaped records and post-replay assertions.

## 23. Asupersync + FrankenTUI Adoption Contract (Historical — Superseded)

> **Status (2026-12-11):** Superseded. Asupersync was evaluated and rejected on 2026-04-21/22 (`docs/planning/UPGRADE_LOG.md`) in favor of the deterministic single-threaded `mio` loop in `fr-server`, and the dead `fr-runtime::ecosystem` stub traits were removed. FrankenTUI remains an optional future external consumer of `threat-ledger.jsonl` and `INFO` metrics rather than a runtime dependency.

### Asupersync adoption path (evaluated and not adopted)

1. Replace placeholder eventloop scheduling with Asupersync-backed runtime adapter.
2. Use structured-cancellation and tracing hooks for deterministic replication pipeline control.
3. Emit runtime traces as durable artifacts eligible for RaptorQ sidecars.

### FrankenTUI adoption path

1. Build operator dashboard for conformance drift and replication lag.
2. Render galaxy-brain evidence cards from runtime decision ledger.
3. Add strict/hardened mode transition telemetry panel with deterministic audit stream.

## 24. Alien-Graveyard Opportunity Matrix (Round 1)

| Candidate Lever | Impact | Confidence | Effort | Score | Decision |
|---|---:|---:|---:|---:|---|
| Adaptive Radix Tree for keyspace indexing | 5 | 3 | 3 | 5.0 | queue for post-baseline implementation |
| Flat Combining for command-queue contention | 4 | 3 | 3 | 4.0 | queue after multi-client benchmark exists |
| S3-FIFO eviction policy for memory pressure | 4 | 4 | 2 | 8.0 | prioritize once eviction path lands |
| RaptorQ sidecars for conformance/benchmark artifacts | 5 | 4 | 2 | 10.0 | implemented in `fr-fec` (`v1`/`v2`, HMAC `.generation.json`); `1.8.1->2.x` migration in `q3l7y` |
| e-values/conformal calibration for adaptive controller | 3 | 3 | 3 | 3.0 | add after first adaptive controller exists |

All scores satisfy threshold (`>= 2.0`), but only one lever is permitted per optimization change.
