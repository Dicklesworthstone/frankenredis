# Bench & Build Methodology — frankenredis

Rules that are **not optional**. Each one exists because breaking it produced confident,
low-variance, *wrong* numbers that were nearly written into the ledger.

Scope: this file is repo-local. Do **not** copy it into `/data/projects/AGENTS.md`, which is the
operator's shared global file.

---

## 1. The only sanctioned build/bench/test form

```sh
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo <subcommand> ...
```

Use it for **every** `cargo build`, `cargo test`, and `cargo bench`. No exceptions.

**Why `RCH_REQUIRE_REMOTE=1`:** `rch` defaults to *"Strict remote: off"*. When it cannot reserve a
remote slot (`rch diagnose` will show `worker assigned, slots remaining 0, queue policy
queue_when_busy`), it **silently falls back to building LOCALLY**. All 12 workers can be healthy and
an obedient-looking `rch exec -- cargo bench` still becomes a local build. On this host a local
`cargo bench` drains roughly **73 GB/hour**. `RCH_REQUIRE_REMOTE=1` makes `rch` **fail closed**: it
errors instead of quietly building locally.

**If `rch` errors with no remote slot, that is a BLOCKER.** Wait and retry, or do analysis-only work
(ledger-grep, read already-captured profiles, write the ranked frame table, design the lever, save
the patch under `tests/artifacts/perf/` and park it). **Never** fall back to a local build.

**Never run `maturin build` at all** — it fails open to a local build.

## 2. `env -u CARGO_TARGET_DIR` is mandatory

`~/.zshrc` globally exports `CARGO_TARGET_DIR=/data/tmp/cargo-target`. `rch exec` inherits it,
switches into custom-target-dir mode, and bench/build artifact retrieval comes back as
~0 bytes (`Custom CARGO_TARGET_DIR artifacts retrieved: 2 files, 769 bytes`). Unsetting it per
invocation is required; do not merely hope the shell is clean.

Corollary, learned the hard way: **`rch exec` does not COPY BACK the linked binary** — but the
binary does get built, and you can fetch it. This paragraph used to end "cannot be done through
`rch` today", and that overstated it: it turned a retrieval gap into a believed-permanent block,
and work sat behind it.

The cause is configuration, not capability. `rch config show` lists `exclude_patterns` containing
`target/`, `target-*/` and `.rch-target-*/`, and `rch` builds into its own
`.rch-target-<worker>-pool-<hash>/` on the worker — an excluded path — so retrieval comes back as a
handful of metadata files (`5 files, 455 bytes`). Renaming your `--target-dir` does NOT help: the
build still lands in rch's pool dir.

What works (2026-08-08, `frankenredis-k0gwc`): build remotely as usual, read the worker and pool
path out of rch's own `Retrieving artifacts from ... on <worker>` log line, then `scp` the binary:

```sh
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- \
    cargo build --profile release-perf -p fr-server            # note the worker + pool path it logs
scp <worker>:/data/projects/frankenredis/.rch-target-<worker>-pool-<hash>/release-perf/frankenredis \
    frbuild/release-perf/frankenredis
chmod +x frbuild/release-perf/frankenredis
```

This is **not** a local-build fallback — compilation still happens on the worker, so the rule in
section 1 is intact; only the artifact copy is manual. `frbuild/` is gitignored and is deliberately
not named `target-*/`, which would put it back inside the exclude patterns.

Always confirm you are testing what you think: have the server self-report its executing image via
`/proc/<pid>/exe` and hash it. The pool hash is per-project, and the WORKER changes between runs
(hz1 one build, hz2 the next), so re-read the log line each time rather than reusing a path.

Profiling an **already-existing** binary is still fine and needs no Cargo at all.

## 3. A/B substrate

**An A/B split across two `rch` invocations is INVALID.** `rch exec` has no `--worker` flag, picks
workers non-deterministically, and the ORIG/CAND ratio is **not worker-invariant**. Discard any ratio
measured that way.

Instead:

- Bench **both arms in ONE binary and ONE invocation.** Keep the pre-change implementation as a
  **bench-only reference fn** (ideally in the crate that owns the code, behind
  `#[cfg(any(test, feature = "bench-reference"))]`), so it stays faithful to what shipped.
- **Interleave the arms WITHIN a single measured routine.** Criterion group members run
  **sequentially** — `group.bench_with_input` does *not* alternate — so registering two ids in one
  group does **not** cancel drift. Alternate arms round-robin (A,B / B,A) inside one measured loop
  and take min-of-N (the repo's existing convention: "min-of-41 interleaved", "median of 9
  interleaved trials").
- **`black_box` both the inputs and the results.** A reference arm written as
  `match (None::<&()>, from_utf8(l), from_utf8(r))` has a statically-unreachable guarded arm, so LLVM
  is free to **delete the exact work under test**. Pass the discriminating value (e.g. the collator)
  through `black_box` so it is a runtime value, and consume the result.
- Never use the "stash ORIG, bench, pop, bench NEW" recipe: it assumes one machine, and
  `git stash` is forbidden here.

Prefer `instructions:u` over wall-clock. Workers and this host are shared with other agents; wall
time is noise, retired instructions are not.

## 4. Ledger integrity

**Before trusting *or* writing any REJECT: profile-verify that the benchmark actually executes the
function under test, with non-zero self-time attributable to it. Record that self-time in the entry.**

A row whose bench never reached the code is measuring dead code and is **INVALID** — say so in the
ledger, reopen the lever, and re-measure on an input where the function is hot.

Two real instances from this repo:

- Manifest levers **#2/#3** are `fr-persist` RDB-save code but were ranked with a **DUMP-command**
  blast that never calls them. The "`encode_intset` 4.47% self" cited for #3 was
  `fr_store::encode_intset` — a **homonym in a different crate**. Re-measured on `SAVE`, their real
  ceiling is ≤ 0.35% self.
- The **SORT** REJECT row said outright *"needs a profile I couldn't get — `perf record -p` returned
  no samples"*, then asserted a root cause. Profiled properly, the top frame is
  `core::str::converts::from_utf8` at **35.43% self** (20.35% under P16) — a frame nobody had named.

Distinguish two cases when you write the verdict: **never called** on that input (a dead-code
measurement ⇒ INVALID) versus **called but not hot** (a real, small ceiling ⇒ REJECT stands, with the
number recorded).

## 5. Binary provenance — prove the arm you measured contains the hunk

Separate from dead code: the bench can run live code that is **not the code the row is about**. As of
2026-07-10 our ledgers hold **70 REJECT rows; only 3 record a binary `sha256` and only 10 record any
self-time.** Both provenance failures have actually happened here:

- **Measured a copy.** A bench-only ORIG comparator, `#[inline(never)]` and taking the real runtime
  `Option<&CollatorBorrowed>`, still had its `from_utf8` eliminated by LLVM because with `None` the
  results were unobservable. The profile gate caught it (0% `from_utf8` self, 17 samples). The
  repaired harness — symmetric `black_box` barriers on **both** arms — then measured a real 51.82%
  instruction win.
- **Measured identical arms.** A `git status`-clean HEAD worktree sharing `CARGO_TARGET_DIR` with the
  main tree linked the *candidate's* rlib into the "control". Both arms ran the same code and the
  guard read `1.0000`.

So every A/B row must record:

1. the full SHA-256 self-reported by the executing benchmark/server process
   before measurement; under the required one-binary design, the A/A and A/B
   FrankenRedis arms intentionally report the same ELF hash; and
2. a symbol-, selector-, or frame-level check that the one ELF really contains
   and executes both paths — for example, both const-generic arm symbols, a
   measurement-only selector with direct parity coverage, or the changed
   function appearing with non-zero self-time in that ELF's profile.

An external incumbent process is separate provenance: identify the vendored
Redis 7.2.4 executable and hash it in the same invocation. A source hash,
commit hash, post-hoc `sha256sum`, or a hash printed by the outer shell is not
an executing-process self-report.

A heading that says "rejected **and reverted**" must state whether the revert preceded the
measurement.

### Mandatory fields for every REJECT row

A REJECT written without all four is inadmissible and must not be quoted:

| field | why |
|---|---|
| **self-reported executing ELF `sha256`** | proves which one-binary A/A+A/B substrate ran; separately identify a live Redis incumbent arm when present |
| **self-time of the function under test**, on the exact input used | proves the bench reached the code (and separates *never called* from *called but not hot*) |
| **worker identity** | workers are not equal: `hz2` has no `perf`, `ovh-a` runs `perf_event_paranoid=4`, `hz1` works |
| **`cv_pct`** | a ratio without a variance is not a measurement |

Also state the **trigger condition** as part of the input, not just the command. A lever gated on
`CompactFieldMap` with `len <= 128` is not exercised by `SMISMEMBER` on a 100-member set of *short*
members — that set is compact-encoded and never touches `CompactFieldMap` at all. Profiling the
command without the trigger "confirms" a REJECT by measuring a data structure the lever does not use.

## 6. The null control — measure your harness before you trust it

**Before trusting ANY A/B ratio, register the identical arm twice in the same interleaved routine and
measure it.** That A/A ratio is your harness's noise floor.

- A "win" smaller than the null control is **indistinguishable from noise**.
- A REJECT of a lever whose effect is **below the floor** is meaningless — it measured the harness,
  not the lever.

**THE GATE IS THE MEDIAN, NOT THE `cv`.** A paired A/A sweep across `min_sample ∈ {2,10,40} ms ×
min_of ∈ {1,3}` showed `cv < 5%` is **unattainable on this hardware**; gating on it discards valid
measurements. Instead:

1. Take the **median of every independent paired null ratio**. Each median must
   remain within 2% of `1.00` (`0.98..=1.02`) or the invocation is invalid; a
   workload may preregister a tighter guard.
2. Bootstrap each paired A/A **median** and report its 95% confidence interval
   as telemetry. The interval does **not** have to bracket 1.0: greater precision
   can put a sound, tightly clustered null wholly on one side of 1.0.
3. Derive the prespecified decision band from the widest A/A confidence-interval
   radius about 1.0 across all independent nulls (this repo uses twice that
   radius, plus any workload's declared absolute floor).
4. A claim is decidable only when the candidate's bootstrap median CI lies
   wholly outside that decision band. `cv` remains telemetry and never gates.

Report the **null median and bootstrap median CI, the derived band, and the
candidate median and bootstrap median CI together**, plus `cv` as information
(never as a threshold), the executing ELF SHA-256, the self-time, and the
worker id.

**The null floor is per-function and per-size, not global.** Recalibrate it for the function you are
actually measuring.

**Rotation alone does not balance a pair.** With `arm = (k + round) % 3`, arm 1 always executes
exactly one position after arm 0, and later positions in a round run slower (cache and frequency
effects from the preceding arm). That leaked an ~8% systematic bias into a null control — median
`0.917` instead of `1.000` — while *also* depressing the candidate in the same direction. Reverse the
execution order on odd rounds so each pair is position-balanced; the null median then returned to
`0.9938 / 1.0007 / 0.9991`. **A null median outside the 2% gross-bias guard is a harness bug, not
noise: find it.**

This came from `franken_whisper`, which rejected an SDPA BR tile sweep after its null control — the
same arm against itself — measured **1.1163x at cv 29.0%**. Every "win" in that sweep was smaller
than the harness's own noise.

Worked example, from the BITCOUNT popcount kernel on `thinkstation1` (one binary, four arms rotated,
`volatile` sink, min-of-40, microbench
`sha256 = 57aa3fed03425c70e5006551bffc7082a56deaf9e29cf4e3ce26aacfab2fe5fa`):

| arm | GiB/s | cv% |
|---|---:|---:|
| SSE2 SWAR (what fr emits) | 17.25 | 1.65 |
| **SSE2 SWAR again — NULL CONTROL** | 17.27 | 1.46 |
| AVX2 nibble-LUT | 54.47 | 3.84 |
| scalar hardware POPCNT | 30.74 | 2.78 |

```
NULL CONTROL (A/A) = 1.0013x     <- the noise floor
AVX2 / SSE2        = 3.158x      <- ~2400x larger than the floor: real
```

The null control is what licenses the `3.158x`. Without it, the number is an assertion.

### What an unprovenanced REJECT costs — a worked case

`2026-06-21`: a row rejected an `expires_count == 0` fast path for `EXISTS`, on a split-invocation
Criterion wall-clock A/B, with a server-dependent harness that resolved
`<CARGO_TARGET_DIR>/release/frankenredis` — a path `rch` never populates. No sha256, no self-time.

`2026-07-04`: `bd358b400` independently re-derived the *same guard* one level deeper, inside
`drop_if_expired`, and measured **11.4% on SET@1, all callers, byte-exact**.

A bad REJECT hid a double-digit lever for two weeks. Across both ledgers, **70 REJECT rows record 3
binary sha256s and 10 self-times.** Assume the rest are steering the search space until re-verified.

## 7. Campaign output means a live incumbent comparison

A before/after speedup of FrankenRedis against its own previous implementation
is useful maintenance, not a campaign win. Ledger it as:

```text
Claim class: SELF-SPEEDUP
Campaign output: no
```

Put `SELF-SPEEDUP` in the verdict heading and do not quote the result as a
competitive claim.

A campaign win must instead run the actual vendored Redis 7.2.4 server as a
live arm beside FrankenRedis in the same top-level invocation and report a
numeric FrankenRedis/Redis ratio:

```text
Claim class: COMPETITIVE
Campaign output: yes
```

The entry must name the metric and ratio direction, carry the live incumbent
arm's executable provenance, and still satisfy the one-ELF FrankenRedis A/A+A/B
null contract above. A historical Redis number, a separate invocation, or a
self-speedup followed by an unmeasured “beats Redis” inference is not
competitive evidence.

`scripts/perf_candidate_preflight.py check-staged` enforces these fields over
complete added or modified entries in both verdict-bearing ledgers.

## 8. Host-wide scaling requires whole-cpuset exclusivity

A host-wide scaling result is valid only when the harness proves that every
logical CPU in its original process cpuset is quiet. Selecting a few quiet
cores while another benchmark occupies the rest of the host is not
exclusivity.

The trj server-scaling harness therefore samples `/proc/stat` across the full
original cpuset and fails closed when any allowed CPU is missing or exceeds
20% busy:

1. once before the benchmark process narrows its own client affinity;
2. immediately before every measured workload configuration; and
3. immediately after every measured workload configuration.

Each successful check emits `HOST_WIDE_QUIESCENCE` with the phase, allowed and
sampled CPU counts, maximum observed busy percentage, threshold, verdict, and
per-CPU loads. A failed pre- or post-check invalidates the whole configuration;
do not retain its ratios. This mechanical guard supplements, and does not
replace, the exclusive `[trj] CLAIM` / `[trj] RELEASE` booking contract.

## Worker facts (verify, don't assume)

- **Not all rch workers are equal.** `hz2` has no `perf` executable; `ovh-a` runs
  `perf_event_paranoid = 4` (no counters, no sampling); `hz1` completed a full profile + PMU A/B in
  one fail-closed invocation. A perf failure on one worker is **not** a fleet-wide blocker — retry,
  and record which worker produced the number.
- `rch` artifact retrieval **requires `env -u CARGO_TARGET_DIR`** (see Section 2 above). With
  `CARGO_TARGET_DIR` unset, `RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo build
  --profile release-perf -p fr-server` retrieves the linked `target/release-perf/frankenredis`
  binary cleanly. Leaving `CARGO_TARGET_DIR` exported from `~/.zshrc` makes artifact retrieval
  return ~0 bytes, which previously prevented server A/B comparisons until `fb1bbf73d` resolved the
  retrieval path. In-crate benches (`cargo bench -p <crate>`) run directly inside the remote worker.
- This host has `perf_event_paranoid = 1`, so profiling an **already-existing** binary is always
  available and needs no Cargo at all.

---

## Profiling recipe that actually works here

Needs no Cargo and no binary retrieval — profile an existing, symbol-verified binary.

1. **Symbol-verify every binary before benching it.**
   `strings -a <bin> | grep -x <new_fn>` (expect 1 for cand, 0 for ctl) and the inverse for the old
   symbol. Use `grep -x`/`-w`: `grep -c "zset_score_listpack_entry"` false-positives on
   `encode_zset_score_listpack_entry` from another crate. A `git status`-clean worktree sharing a
   `CARGO_TARGET_DIR` once linked the **candidate's** rlib into the "control" — both arms ran
   identical code, and the guard shape read a clean `1.0000`.
2. **Quiesce before attaching perf.** The first perf window after seeding charges **~130.7M
   instructions with zero commands issued** (dict rehash / cron) versus ~551K once quiet — about 16%
   of a DUMP pass, varying with machine load. Sleep ~3 s after seeding, *before* `perf record`
   attaches. This alone took cv from 10–22% down to ≤0.03% and dissolved a phantom "+10.6%
   regression" (the *same* control binary measured 123,622 then 136,700 instr/op across runs).
3. **Attach ≥0.6 s before the measured loop starts**, or the loop begins unmeasured and silently
   drops instructions — an undercount that looks like a win for whichever arm lost the race.
4. **Pipeline the client heavily.** A single unpipelined Python client cannot saturate fr; that is
   why the original SORT row got *"`perf record -p` returned no samples"* and shipped a REJECT with
   no profile at all.
5. **Always include a guard shape** whose code path both arms share. It must land at ~1.000. If it
   does not, the harness is lying, not the lever.
6. Pin the server to one core and the client to others (`taskset -c 2` / `-c 6,7`).

## Workload traps

- **Compact-zset `DUMP` is memoized** (`Store::dump_payload_cache`, keyed by
  `(key, modification_count, zset_max_listpack_*)`). A repeat-DUMP blast is ~49.7x cheaper and
  measures `Vec::clone`, **not the encoder**. Reseed and DUMP each key exactly once.
  `FLUSHALL` *does* clear the cache, so reseed-then-DUMP-once is a valid cold measurement.
  Set / list / hash DUMP are **not** memoized.
- The **shared working tree** may hold a peer's uncommitted WIP. `git add <file>` stages *all* hunks
  in that file, including theirs. Check `git status` immediately before staging, and never straddle a
  peer's dirty file across the two arms of an A/B.
