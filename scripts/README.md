# FrankenRedis fidelity and differential gates

FrankenRedis has several complementary compatibility test layers. They should not be
collapsed into one number: bespoke differential fixtures, targeted live-oracle probes,
cross-version persistence/replication gates, fuzzers, and Redis's own upstream Tcl tests
catch different failure classes.

The compatibility target for V1 is Redis 7.2.4. Release qualification (`/dsr` and local verification harnesses) builds the official 7.2.4 source at
commit `d2c8a4b91e8c0e6aefd1f5bc0bf582cddbe046b7` and verifies that exact SHA before using the
tree as an oracle or upstream-test source.

## Upstream Redis Tcl tests

There are now two upstream-test lanes, both executing the **unmodified Redis 7.2.4 Tcl
tests themselves** through Redis's own `runtest` external-server mechanism.

### Fast blocking upstream slice

`scripts/upstream_redis_tcl_fidelity.py` runs 72 selected client-visible assertions across
strings, integer arithmetic, keyspace semantics, transactions, and protocol behavior on
every main conformance run.

This lane is deliberately anti-vacuous: it fails if the upstream checkout is not the exact
7.2.4 release commit, if a selected test disappears or is skipped, if it executes more than
once, or if the upstream harness returns failure. A green `0/0` run therefore cannot be
mistaken for compatibility evidence.

```sh
python3 scripts/upstream_redis_tcl_fidelity.py \
  --upstream legacy_redis_code/redis \
  --fr target/debug/frankenredis \
  --report /tmp/upstream-redis-tcl.json
```

### Complete upstream external-mode suite

`scripts/upstream_redis_tcl_full.py` asks the pinned Redis 7.2.4 harness for its complete
default unit list (`runtest --list-tests`) and then runs that entire suite against one live
FrankenRedis process with `--host`/`--port`. There is **no FrankenRedis-maintained skip
list**. Redis's own `external:skip` tags remain authoritative, exactly as they are in the
upstream harness.

The full runner strengthens the upstream exit status with anti-vacuity checks: every default
unit returned by `--list-tests` must complete exactly once, at least one upstream assertion
must actually pass, the target port must be unoccupied before launch, the upstream Git SHA
must be exactly 7.2.4, and FrankenRedis must remain alive for the run. Its JSON report records
completed units, pass/skip/ignore/error counts and records, missing/duplicate/unexpected
units, and the upstream suite exit code; the raw upstream log is retained alongside it.

```sh
python3 scripts/upstream_redis_tcl_full.py \
  --upstream legacy_redis_code/redis \
  --fr target/debug/frankenredis \
  --report /tmp/upstream-redis-tcl-full.json \
  --log /tmp/upstream-redis-tcl-full.log
```

Release qualification runs through `/dsr` with the exact release candidate on a Tcl host.
The reader checks the pinned test sources, obtains all 89 default units again, hashes the
executable and raw log, and recomputes the verdict. It rejects a truncated log, errors,
exceptions, timeouts, an early server exit, tagged or isolated runs, and earlier reports
without complete provenance. The two verified files must be committed together under
`artifacts/upstream_redis_tcl_full/` as `report.json` and `runtest.log` before release.
To check a saved pair independently, use the same executable that generated it.

```sh
bash scripts/dsr_quality_gates.sh --verify-tcl-only target/debug/frankenredis \
  /tmp/upstream-redis-tcl-full.json /tmp/upstream-redis-tcl-full.log
```

This command checks only the Tcl evidence. The curated lane and the full default
suite have separate verdicts. Both remain required for release.

## Consolidated differential parity runner

```sh
# Build fr first, then:
python3 scripts/parity_suite.py legacy_redis_code/redis/src/redis-server /tmp/fr_bin
```

`parity_suite.py` is the consolidated **release-readiness / migration-safety runner**. It
launches its own servers and runs the current load-bearing cross-compatibility and semantic
gates, printing a PASS/FAIL scorecard and exiting non-zero on failure. Do not infer its gate
count from old documentation: the runner has grown substantially and its source is the
canonical manifest.

A green run is strong evidence for the surfaces it exercises, especially bidirectional
RDB/AOF/replication interoperability, but it is not by itself proof of every behavior in the
upstream Redis test suite.

## Prebuilt release restart and upgrade gate

`published_binary_persistence_gate.py` exercises supplied, hash-pinned current and
previous FrankenRedis executables through real loopback RESP sockets. It verifies
large string, list, hash, set, transaction, and TTL behavior; fresh RDB persistence;
restart; previous-writer upgrade; and a second restart. The default `rdb-fec=no`
contract and absence of default sidecars are explicit checks. The previous dataset
is copied into a fresh directory and its original RDB hash must remain unchanged.

The startup checks include quoted, escaped and malformed library headers in
checksum-valid RDB, single-file AOF and multipart AOF inputs. For a live
migration trial, also pass `--redis-bin /path/to/redis-server --redis-sha256 <hash>`.
The gate then has Redis 7.2.4 save both plain and quoted libraries. It checks
the original code, function result and tail after import, writes to DB 3 and
checks the state again after a second cold start. A null `redis` field in a
successful report means only the generated fixtures and FrankenRedis upgrade ran.

The candidate and previous writer must have different executable SHA-256 values.
Supplying the same executable under two filenames fails before either process
launches. A shared version string is fine when the digests differ. Include
`--redis-bin` and `--redis-sha256` to run the Redis migration comparison alongside
the previous-writer trials.

The `/dsr` pre-release command also runs the Redis comparison directly on its
staged pair. To reproduce just that part with Python 3.11 or later, set
`FR_BIN` and `REDIS_BIN` to the verified executables. Set `FR_SHA256` and
`REDIS_SHA256` to their expected digests and `FR_VERSION` to the candidate
version without a leading `v`. Choose a fresh directory for `OUTPUT`.

```sh
python3 -B scripts/published_binary_persistence_gate.py --redis-migration-only \
  --binary "$FR_BIN" --sha256 "$FR_SHA256" --version "$FR_VERSION" \
  --redis-bin "$REDIS_BIN" --redis-sha256 "$REDIS_SHA256" --output "$OUTPUT"
```

This command requires Redis and rejects previous-writer arguments. Its report
has `scenario=redis_migration` and `previous=null`. Check `events.jsonl` for the
input file hashes, running executable identity and second-boot results. The
final `/dsr` check binds that stream and the rejection logs to the staged pair.
See [the three layouts](../README.md#checking-a-function-library-through-two-cold-starts).

Verify the downloaded release signatures and unpack the binaries first. Supply
their independently verified **executable** hashes, rather than archive hashes:

```sh
python3 scripts/published_binary_persistence_gate.py \
  --binary /path/to/current/frankenredis --sha256 <current-binary-sha256> \
  --version 0.1.1 \
  --previous-binary /path/to/previous/frankenredis \
  --previous-sha256 <previous-binary-sha256> --previous-version 0.1.0 \
  --output /path/to/new-retained-evidence-directory
```

The output directory must not already exist. Logs, datasets, check events, and a
JSON receipt are retained on success and failure. Missing binaries, hash mismatch,
startup failure, protocol errors, or any failed check return nonzero; there is no
skip-success path. No builds or downloads occur, and only child servers launched
by this invocation are stopped. This gate qualifies the supplied artifacts. It
does not replace signature verification, a current-source build, Redis differential
tests, or the complete upstream Tcl lane.

## Live-oracle fixture matrix

`crates/fr-conformance/fixtures/live_oracle_matrix.json` is the manifest for the Rust
live-oracle orchestrator. `baseline` is a small smoke matrix; `parity` is the broader
Redis-vs-FrankenRedis matrix used by `/dsr` and local parity qualification.

```sh
./scripts/run_live_oracle_diff.sh --host 127.0.0.1 --port 6379 --matrix parity
```

The repository also contains a 5,076-case bespoke conformance corpus (across 44 suite JSON files) spanning the command
surface. That corpus size is useful inventory information; it must not be stated as though
all 5,076 cases are necessarily executed by every `/dsr` or local run unless the selected matrix
and report actually establish that.

## Invocation conventions

The DUMP gate checks value transfer in both directions for 14 ordinary
Redis keys. Add `--field-ttl` to also test the opt-in FrankenRedis format
on separate processes. It checks the expiration of a binary field after
RESTORE, MIGRATE COPY, a snapshot restart and AOF replay. It also checks that a Redis
7.2.4 peer rejects private bytes and retains the original destination.

```sh
python3 -B scripts/dump_restore_differ.py --field-ttl \
  --bin target/release-perf/frankenredis \
  --redis-bin legacy_redis_code/redis/src/redis-server
```

The tracking gate runs six invalidation scenarios followed by isolated
memory-pressure tests on fresh loopback servers. The latter preserve the
order of RESP3 pushes and replies through a PING barrier. Only the separate
diagnostic sample inserts INFO between SETBIT and GETBIT. The last line
identifies an event log with the binary hashes and ordered frame evidence.

```sh
python3 -B scripts/tracking_invalidation_lifecycle_gate.py --eviction \
  --bin target/release-perf/frankenredis \
  --redis-bin legacy_redis_code/redis/src/redis-server
```

Most standalone differential gates take a Redis oracle and a FrankenRedis server in one of
these forms:

| style | invocation |
|-------|------------|
| positional | `gate.py <oracle_port> <fr_port>` |
| argparse | `differ.py --oracle <port> --fr <port>` |
| self-orchestrating | `gate.py <redis-server-bin> <fr-bin> [base_port]` |

Both servers often need `--enable-debug-command yes` because some gates use `DEBUG DIGEST`
as a cross-implementation state oracle. Launch the Redis oracle from a clean working
directory so it cannot load stale `dump.rdb` or append-only state. For SORT/locale gates,
pin the oracle with `LC_ALL=C`.

## Differential gate categories

- **Interop / migration safety** (bidirectional, self-orchestrating): `rdb_cross_compat_gate`, `aof_cross_compat_gate`, `replication_cross_compat_gate`, `dump_byte_equality_gate`, plus `replication_convergence_gate`, `replication_multi_wrap_gate`, `aof_propagation_stream_gate`, `dump_restore_differ`, `reload_dump_determinism_gate`, `restore_encoding_differ`, `config_persistence_reload_gate`.
- **Data types**: `zset_differ`, `hash_differ`, `set_differ`, `list_differ`, `bitmap_differ`, `bitfield_differ`, `geo_differ`, `sort_differ`, `scan_differ`, `stream_*`, `zset_store_bulk_differ`, `multikey_pop_differ`, `copy_command_differ`, `lpos_differ`, `string_growth_differ`, `strlist_encoding_differ`.
- **Semantics / transactions**: `ttl_semantics_differ`, `watch_semantics_differ`, `multi_exec_differ`, `transaction_differ`, `validation_order_differ`, `reset_state_differ`, `object_policy_differ`, `blocking_differ`, `blocking_edge_differ`, `blocking_fairness_gate`, `rare_write_state_gate`.
- **Encoding**: `encoding_differ`, `encoding_config_boundary_differ`, `object_encoding_boundary_gate`, `store_encoding_differ`, `meta_encoding_chain_gate`, `reload_encoding_survival_gate`.
- **Pub/sub & client tracking**: `pubsub_differ`, `subscribe_mode_differ`, `keyspace_notif_differ`, `client_tracking_differential_probe`, `track_crosskey_differ`.
- **Client / connection / limits**: `client_kill_differ`, `monitor_differ`, `large_pipeline_drain_gate`, `strict_limit_gate`.
- **Scripting**: `eval_semantics_differ`, `lua_semantics_differ`, `lua_lib_differ`, `function_fcall_gate`.
- **ACL / cluster / sentinel**: `acl_semantics_gate`, `cluster_admin_parity_gate`, `sentinel_differ`.
- **Stats / introspection**: `info_stats_differ`, `keyspace_accounting_gate`, `cmdstat_keyspace_parity_gate`, `dirty_accounting_gate`, `slowlog_trunc_differ`, `command_getkeys_gate`, `command_introspection_gate`, `resp3_type_fidelity_gate`, `getkeys_flags_differ`, `arity_error_differ`, `introspection_semantics_gate`.
- **Numeric / format / config**: `float_format_differ`, `hexfloat_incr_differ`, `config_defaults_gate`, `config_set_validation_differ`.
- **Randomized fuzzers**: `random_command_differ`, `random_reply_differ`, `random_state_differ`, `random_differential_fuzz`, `fuzz_untrodden_differ`, `option_fuzz_differ`, `edge_sweep_differ`, `edge_sweep2_differ`.
- **Performance**: `large_value_perf_gate`.

## Interpretation notes

- A failing fixture can be a FrankenRedis bug, a bad fixture, or a configuration mismatch;
  reproduce against a bare pinned Redis 7.2.4 oracle before classifying it.
- Non-deterministic replies such as random-member selection, locale-sensitive sort order,
  time-based TTLs, and auto-generated stream IDs need semantic comparison rather than naive
  byte equality.
- Command presence is not behavioral fidelity. “241 commands implemented” and “241 commands
  verified against upstream behavior” are different claims and should stay separate.
- A compatibility claim should always identify the evidence tier: upstream Tcl, live oracle,
  bespoke differential fixture, interop gate, or implementation-surface audit.
