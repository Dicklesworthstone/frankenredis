# FrankenRedis Fuzz Targets

This directory contains fuzz targets for security-critical parser surfaces.

## Targets (33 total)

| Target | Function | Oracle Type |
|--------|----------|-------------|
| `fuzz_acl_rules` | ACL file parsing and canonicalization | Structure-aware round-trip + hostile text stabilization |
| `fuzz_aof_decoder` | AOF file parsing | Crash detector |
| `fuzz_aof_manifest_parser` | Multi-part AOF manifest parsing | Fail-closed manifest validation |
| `fuzz_client_reply` | `CLIENT REPLY` mode parsing and suppression state transitions | Sequence differential against shadow model |
| `fuzz_client_tracking` | `CLIENT TRACKING` option parsing and caching-mode validation | State round-trip + raw argv canonicalization |
| `fuzz_command_option_parsers` | Command option/flag sub-parsers | Crash detector + option boundary invariants |
| `fuzz_command_parse` | Core command parsing and dispatch | Crash detector + error normalization |
| `fuzz_command_parse_advanced` | Extended/complex command parsing | Crash detector + argument invariants |
| `fuzz_config_file` | Redis config file tokenization | Directive parsing + quoted-token hardening |
| `fuzz_differential_runtime` | Runtime command stream differential | State/reply differential invariants |
| `fuzz_dump_restore` | DUMP/RESTORE payload handling | Structure-aware round-trip + hostile payload invariants |
| `fuzz_eventloop_validators` | Event-loop planning and validator invariants | State-machine/model checks + phase-trace replay |
| `fuzz_function_restore` | FUNCTION LOAD/DUMP/RESTORE handling | Structure-aware round-trip + hostile restore atomicity |
| `fuzz_glob_match` | Redis glob pattern matching | Crash detector + termination/matching bounds |
| `fuzz_inline_parser` | Inline wire command parsing | Crash detector + quoting/escape invariants |
| `fuzz_keyspace_events` | `notify-keyspace-events` config parsing | Flag-model validation + canonical string round-trip |
| `fuzz_lua_eval` | Embedded Lua parser and evaluator | Pure-script determinism + OOM/abort containment |
| `fuzz_migrate_request` | `MIGRATE` request parsing | Option-matrix validation + canonical argv round-trip |
| `fuzz_psync_reply` | Replica PSYNC reply parsing | Parser shape validation + raw canonicalization |
| `fuzz_rdb_decoder` | RDB file parsing | Crash detector + hostile payload bounds |
| `fuzz_rdb_encode_round_trip` | RDB encode/decode round-trip | Round-trip value/TTL/type-tag fidelity |
| `fuzz_rdb_structured` | Structured RDB stream synthesis | Type-tag & CRC64 invariants |
| `fuzz_resp_configured_sequences` | Multi-frame RESP parser configs | Limit/mode-split differential invariants |
| `fuzz_resp_parser` | RESP protocol parsing | Crash detector |
| `fuzz_resp_roundtrip` | RESP encode/decode | Round-trip invariant |
| `fuzz_runtime_execute_bytes` | Raw runtime RESP ingress | `execute_bytes` vs `execute_frame` differential |
| `fuzz_runtime_sequence` | Stateful runtime command sequences | Crash detector + store consistency invariants |
| `fuzz_sentinel_parsers` | Sentinel INFO/hello/config parsers | Crash detector + parser invariants |
| `fuzz_store_bitops` | Bitfield/BITOP/BITCOUNT/BITPOS store ops | Scalar vs SIMD parity + bounds invariants |
| `fuzz_store_hll` | HyperLogLog sparse/dense store ops | Encoding promotion & merge invariants |
| `fuzz_store_scan_family` | SCAN/HSCAN/SSCAN/ZSCAN cursor traversal | Cursor termination & completeness invariants |
| `fuzz_store_stream_groups` | Stream consumer groups & PEL state | Group/XCLAIM/XACK state invariants |
| `fuzz_tls_config` | TLS config directive parsing and apply planning | Parser/validator invariants + rewrite/apply determinism |

## Running Fuzz Tests

```bash
# Run RESP parser fuzzer (recommended first target)
cargo +nightly fuzz run fuzz_resp_parser

# Run with specific corpus
cargo +nightly fuzz run fuzz_resp_parser fuzz/corpus/fuzz_resp_parser

# Run AOF decoder fuzzer
cargo +nightly fuzz run fuzz_aof_decoder

# Run RDB decoder fuzzer
cargo +nightly fuzz run fuzz_rdb_decoder

# Run DUMP/RESTORE fuzzer
cargo +nightly fuzz run fuzz_dump_restore

# Run ACL rule parser fuzzer
cargo +nightly fuzz run fuzz_acl_rules

# Run raw runtime ingress fuzzer
cargo +nightly fuzz run fuzz_runtime_execute_bytes

# Run FUNCTION load/restore fuzzer
cargo +nightly fuzz run fuzz_function_restore

# Run PSYNC reply parser fuzzer
cargo +nightly fuzz run fuzz_psync_reply

# Run TLS config parser/planner fuzzer
cargo +nightly fuzz run fuzz_tls_config

# Run Lua parser/evaluator fuzzer
cargo +nightly fuzz run fuzz_lua_eval

# Run CLIENT TRACKING parser/invariant fuzzer
cargo +nightly fuzz run fuzz_client_tracking

# Run CLIENT REPLY state-machine fuzzer
cargo +nightly fuzz run fuzz_client_reply

# Run MIGRATE request parser fuzzer
cargo +nightly fuzz run fuzz_migrate_request

# Run notify-keyspace-events parser fuzzer
cargo +nightly fuzz run fuzz_keyspace_events

# Run event-loop validator/state-machine fuzzer
cargo +nightly fuzz run fuzz_eventloop_validators

# Run Redis config file parser fuzzer
cargo +nightly fuzz run fuzz_config_file

# Run round-trip invariant checker
cargo +nightly fuzz run fuzz_resp_roundtrip
```

## Corpus Management

```bash
# Minimize corpus (removes redundant inputs)
cargo +nightly fuzz cmin fuzz_resp_parser

# Minimize a crash input for debugging
cargo +nightly fuzz tmin fuzz_resp_parser artifacts/fuzz_resp_parser/crash-xxx
```

## CI Integration

The fuzz corpus serves as regression tests. Run the corpus without fuzzing:

```bash
cargo +nightly fuzz run fuzz_resp_parser -- -runs=0
```

## Adding New Targets

1. Create `fuzz_targets/fuzz_<name>.rs`
2. Add `[[bin]]` entry to `Cargo.toml`
3. Create seed corpus in `corpus/fuzz_<name>/`
4. Run initial fuzzing campaign

## Crash Triage

1. Always minimize first: `cargo +nightly fuzz tmin <target> <crash>`
2. Reproduce: run minimized input multiple times
3. Deduplicate: same top-5 stack frames = same bug
4. Fix and add regression test
