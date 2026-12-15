# FrankenRedis Threat Model

Per the Security Doctrine in AGENTS.md: "Threat model notes for each major subsystem."

## 1. Network / RESP Protocol (fr-protocol, fr-server)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Oversized bulk strings | `max_bulk_len` = 512 MiB (ParserConfig). Rejects with `MultibulkLengthTooLarge`. | None for well-configured limit. |
| Deeply nested arrays | `max_recursion_depth` = 128. Rejects with `RecursionLimitExceeded`. | None. |
| Array bomb (1M+ elements) | `max_array_len` = 1M elements. | Large arrays within limit can still consume memory. |
| Copying an oversized command into denial evidence | At dispatch, the array, bulk and arity gates charge the canonical RESP2 framing and argument sizes against a 64-byte fingerprint limit before copying. Above it the event reports `unavailable:over-budget`. | The limit bounds diagnostic copying only. It does not bound parsing or identify two requests with the same unavailable marker. |
| Slowloris / partial frame stalling | mio non-blocking I/O with per-tick processing plus configurable idle `timeout` (`CONFIG SET timeout` / `--timeout`, default 0 matching Redis). | Operators must set a non-zero `timeout` on untrusted networks. |
| Pipeline flooding | Client output buffer hard and soft limits (`client-output-buffer-limit` per class: normal/replica/pubsub, including sustained soft-limit window enforcement) plus multi-client `TickBudget` fairness quantum (`128` frames per ready client when multiple clients are active). Clients exceeding limits are disconnected. | Memory pressure before disconnect triggers. |
| Query buffer exhaustion | `client-query-buffer-limit` = 1 GiB. | Large but bounded. |
| Malformed RESP frames | Both buffered (`handle_parse_error`) and streamed (`record_streamed_protocol_error`) TCP parser rejections record `protocol_parse_failure` events into the threat ledger (verified by `scripts/frame_rejection_audit_gate.py` on `98894cde`). | Disk logging depends on mode, path, and successful appends; older prebuilt binaries (`77178c6c` / signed `v0.3.0`) missed TCP parser rejections. |

## 2. Authentication (fr-runtime)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Repeated failed authentication | With `ResourceClamp` allowed in hardened mode, `AUTH` and `HELLO AUTH` share a server-wide table keyed by peer IP, falling back to client ID when no address is available. The fifth failure starts a 250 ms cooldown. Later failures double the delay up to 30 s. Success clears the entry. | Strict mode has no cooldown. Clients behind the same proxy can share a cooldown. |
| Churn across peer addresses | The table holds at most 4,096 entries. A new failure can reclaim one inactive slot. If every cooldown is active, the credential denial stands and `auth.hardened_budget_exhausted_failclosed` records the command form without the account, address or credential. | A previously unseen peer can remain unthrottled while the table is full. Counters below the cooldown threshold can be reclaimed. The table cannot substitute for connection limits. |
| Timing attacks on password comparison | ACL passwords are stored as 64-byte SHA-256 hex digests and compared via constant-time XOR across all 64 bytes (no early exit or plaintext length leakage). | Covered for SHA-256 ACL credentials. |
| Default no-auth | Server starts with no password by default (matches Redis). | Deployment responsibility. Document in security guide. |
| ACL bypass | Check command and category changes in order, then verify key and channel permissions. Test positive and negative cases using the [ACL example](../README.md#how-acl-rule-order-affects-get). | A later category grant can re-enable a command. The signed v0.3.0 binary differs on this sequence. |

## 3. Persistence (fr-persist, fr-fec)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| RDB corruption | Verify version, format and CRC64. | Checksums can detect corruption but cannot authenticate the writer. Keep an independent backup and verify the source. |
| Crafted RDB | The LZF decoder checks size and expansion bounds. Test the exact object types on an isolated host. | Many individually valid values can still exhaust memory. The version ceiling is 11. Private type 100 stores field deadlines. |
| AOF truncation | The replay policy controls whether bounded repair is allowed for the last segment. Preserve the manifest, base and every segment before recovery. | An active tail can contain writes absent from the last sealed checkpoint. Reconcile any missing records. |
| Sidecar drift and bit rot | With `rdb-fec yes`, startup can repair eligible committed primaries from sufficient repair symbols. SHA-256 binds content and HMAC authenticates the generation with a trusted key. | Sidecars are best effort and disabled by default. Keep keys separate from writable data, verify repair receipts and retain the original files. See [recovery steps](../README.md#recovery-with-sidecars). |
| Lost field expiry | With `--enable-hash-field-ttl yes`, `DUMP`/`RESTORE` and `MIGRATE COPY` encode/restore hash field deadlines via private RDB type `100` (verified by `scripts/dump_restore_differ.py --field-ttl` on `72c3551d` and `98894cde`). | Private type `100` is FrankenRedis-specific (incompatible with stock Redis 7.2.4 and Redis 7.4 standard tags `22–25`); older binaries (`77178c6c` / signed `v0.3.0`) dropped field deadlines on `DUMP`/`RESTORE`. |
| Unintended access to files | [File access diagnostics](../README.md#checking-access-to-files-that-hold-credentials-or-data) inspect opened configuration, Sentinel, ACL, RDB and AOF files. Unix warnings cover unexpected ownership, group grants and public access. ACL and configuration replacements start with exclusive private creation. | Advisory only. Each class and reason is rate limited across files. Inspect parent directories, service-group membership, extended ACLs, backups, sidecars and ledgers separately. |
| Interrupted writes | Checkpoint installation uses temporary files, rename and directory synchronization. | Crash recovery depends on the specific write path, filesystem and fsync policy. Test interruption and restart together. |

## 4. Replication (fr-repl, fr-server)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Rogue replica injection | The normal authentication gate applies to replication commands: requirepass/ACL-protected primaries reject unauthenticated `REPLCONF`, `PSYNC`, and `SYNC`. TCP regression coverage freezes this protected-primary behavior. | Redis-compatible no-auth deployments still accept replica handshakes; production deployments should configure auth and network isolation. |
| PSYNC replay attack | PSYNC offset validation against backlog window. Out-of-range offsets trigger FULLRESYNC. | Covered for offset bounds. |
| Snapshot poisoning | Validate the peer independently of the snapshot checksum. | A peer that can replace the snapshot can also recalculate the checksum. |
| Backup or observer credentials sent to the wrong endpoint | Use `--tls` with the expected certificate name and CA. Both operator clients verify the frontend before authentication. Keep the `+info` observer separate from the `+replconf +sync` backup account. | TLS ends at the frontend. Protect the backend connection, credentials, private keys, partial downloads and completed files separately. The backup identity can read all databases through replication. |
| Replication stream injection | Keep backend ports private. Terminate encrypted connections externally and authenticate both peers. | The listener accepts plaintext. The signed v0.3.0 binary accepted nonzero TLS settings. The local binary rejected them. Verify the actual transport before sending credentials. |
| Backlog memory exhaustion | `repl-backlog-size` configurable (default 1 MiB via config). | Bounded. |

## 5. Lua Scripting (fr-command/lua_eval)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| An armed debugger reads another client's command or leaks a write | Only the arming connection can lend its TCP descriptor to an admitted script. Require exclusive read ownership. Run `YES` against a private standalone dataset with copied dispatch permissions and restore thread-local JSON settings. Inspect values without calling Lua metamethods. | Isolation is a bounded copy on the server thread. It can block unrelated clients. Verify ACL failures, AOF and replica visibility before relying on it. Aborting or disconnecting in `SYNC` can leave writes visible. |
| An unresponsive debugger monopolizes the executor | Limit source and input to 1 MiB each, cap argument counts and queued log bytes, and check a 60-second session deadline while waiting and at interpreter stop checks. Bound each socket flush to five seconds. | Cooperative checks cannot preempt a single expensive operation. Snapshot limits apply to estimated dataset size, not peak resident memory. |
| Infinite loops & `SCRIPT KILL` masking | `lua-time-limit` and `SCRIPT KILL`/`FUNCTION KILL` emit structurally uncatchable `LuaAbortReason::{Killed, TimedOut}` aborts that cannot be swallowed by `pcall`, `xpcall`, error handlers, or `coroutine.resume`/`wrap` (an offline `1,000,000` iteration cap applies when no server `busy_hook` is installed). | Live server infinite loops run until `busy-reply-threshold` + `SCRIPT KILL` (matching Redis). |
| Memory exhaustion | Per-script Lua memory accounting (`LuaState::memory_bytes`, 64 MiB default ceiling) aborts covered allocations via uncatchable `LuaAbortReason::MemoryExceeded` and reports tracked KiB in `collectgarbage("count")`/`gcinfo()`. | **Open gap (`frankenredis-rc4-skw3a.2`):** `set_memory_limit_bytes` is not yet clamped against server `maxmemory`, `table.insert` sparse resize & several stdlib/codec paths are under-charged, and the counter does not yet decrement on reclamation. |
| redis.call abuse | Commands executed through normal dispatch with ACL enforcement. | Covered. |
| Coroutine escape | Coroutines (`create`/`resume`/`yield`/`wrap`) execute inside the sandboxed interpreter under the same instruction/time/memory budgets and reject yields across C/metamethod boundaries. | Covered. |
| File system access | No `io`, `os`, or `loadfile` globals are exposed to user scripts (matching Redis 7.2.4's Lua sandbox). | Covered. |
| pcall error masking | `pcall`/`xpcall` catch ordinary Lua runtime errors per Lua 5.1 spec, while terminal VM aborts (`Killed`, `TimedOut`, `MemoryExceeded`) bypass user error handlers. | By design (Lua 5.1 spec + Redis safety boundary). |

## 6. Command-Level Threats (fr-command, fr-store)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Integer overflow (INCR/INCRBY) | Checked arithmetic. Returns error on overflow. | Covered. |
| Memory exhaustion | Configure maxmemory, monitor resident memory and reserve headroom for buffers and persistence. Sparse-write eviction and RESP3 invalidation push ordering fixes landed (`rc3-7xfds.30/.31` closed). | Verify headroom, OOM replies, and `tracking_invalidation_lifecycle_gate.py --eviction` on the exact deployment binary (historical `77178c6c` prebuilt missed sparse-write evictions). |
| Sudden reduction of `maxmemory` | A productive timed pass can admit a write and continue on the server tick. The default 16,384-cycle cap still applies when the timer is disabled. Compare direct, queued, EXEC and script decisions and verify the deletion order across the yield. | Memory can stay above the configured limit during continuation. An exhausted hard cap can leave eligible victims. The [live comparison](../scripts/maxmemory_eviction_differ.py) distinguishes reply, key count and audit failures. |
| Key enumeration timing | KEYS/SCAN iterate all keys. No timing normalization. | Information leakage via timing. Low severity for most deployments. |
| SORT with external key patterns | BY/GET patterns can access arbitrary keys. | By design (matches Redis). Mitigate via ACL key patterns. |
| DEBUG command abuse | DEBUG commands gated by `--enable-debug-command` (`no`/`local`/`yes`). | Restrict via ACL and `--enable-debug-command no` in production. |

## Priority of Remaining Mitigations

1. Verify recovery across interrupted writes, stale generations, missing symbols and unsealed AOF tails. Current writes use RaptorQ 2.x and readers also handle legacy 1.8.1 sidecars.
2. Cover TCP rejections and failed ledger writes in the operator's monitoring. Hardened mode defaults to `threat-ledger.jsonl`. Strict mode needs an explicit file for disk output.
3. Check ownership and permissions for persistence, generation keys, Sentinel configs, ACL files and ledger directories. Test peer authentication, isolated backend access and restart from independent copies.
