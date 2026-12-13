# FrankenRedis Threat Model

Per the Security Doctrine in AGENTS.md: "Threat model notes for each major subsystem."

## 1. Network / RESP Protocol (fr-protocol, fr-server)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Oversized bulk strings | `max_bulk_len` = 512 MiB (ParserConfig). Rejects with `MultibulkLengthTooLarge`. | None for well-configured limit. |
| Deeply nested arrays | `max_recursion_depth` = 128. Rejects with `RecursionLimitExceeded`. | None. |
| Array bomb (1M+ elements) | `max_array_len` = 1M elements. | Large arrays within limit can still consume memory. |
| Slowloris / partial frame stalling | mio non-blocking I/O with per-tick processing plus configurable idle `timeout` (`CONFIG SET timeout` / `--timeout`, default 0 matching Redis). | Operators must set a non-zero `timeout` on untrusted networks. |
| Pipeline flooding | Client output buffer hard and soft limits (`client-output-buffer-limit` per class: normal/replica/pubsub, including sustained soft-limit window enforcement) plus multi-client `TickBudget` fairness quantum (`128` frames per ready client when multiple clients are active). Clients exceeding limits are disconnected. | Memory pressure before disconnect triggers. |
| Query buffer exhaustion | `client-query-buffer-limit` = 1 GiB. | Large but bounded. |
| Malformed RESP frames | The TCP parser rejected a malformed array on each of three fresh connections in the [hardened-mode probe](REALITY_CHECK_AND_BRIDGE_PLAN.md). | The ledger recorded the authentication controls but missed all three parser rejections. Disk logging depends on mode, path and successful appends. |

## 2. Authentication (fr-runtime)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Brute force AUTH | In hardened mode (`--mode hardened`), `AuthBackoffTracker` enforces per-peer exponential backoff (`250ms`–`30s` after 5 consecutive failed `AUTH`/`HELLO AUTH` attempts, bounded to 4,096 tracked peers with oldest-entry eviction) and records redacted `AuthPolicyConfusion` threat-ledger entries without leaking credential plaintext. Strict mode preserves Redis 7.2.4's unthrottled `AUTH` behavior for drop-in parity. | Strict mode relies on network isolation or a fronting proxy; hardened mode enforces bounded per-IP throttling. |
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
| Lost field expiry | With the extension enabled, check absolute field deadlines on the destination. | A tested DUMP/RESTORE copy silently removed the expiry on both local and signed builds. Avoid these transfers until verified. |
| Unintended access to files | [File access diagnostics](../README.md#checking-access-to-files-that-hold-credentials-or-data) inspect opened configuration, Sentinel, ACL, RDB and AOF files. Unix warnings cover unexpected ownership, group grants and public access. ACL and configuration replacements start with exclusive private creation. | Advisory only. Each class and reason is rate limited across files. Inspect parent directories, service-group membership, extended ACLs, backups, sidecars and ledgers separately. |
| Interrupted writes | Checkpoint installation uses temporary files, rename and directory synchronization. | Crash recovery depends on the specific write path, filesystem and fsync policy. Test interruption and restart together. |

## 4. Replication (fr-repl, fr-server)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Rogue replica injection | The normal authentication gate applies to replication commands: requirepass/ACL-protected primaries reject unauthenticated `REPLCONF`, `PSYNC`, and `SYNC`. TCP regression coverage freezes this protected-primary behavior. | Redis-compatible no-auth deployments still accept replica handshakes; production deployments should configure auth and network isolation. |
| PSYNC replay attack | PSYNC offset validation against backlog window. Out-of-range offsets trigger FULLRESYNC. | Covered for offset bounds. |
| Snapshot poisoning | Validate the peer independently of the snapshot checksum. | A peer that can replace the snapshot can also recalculate the checksum. |
| Replication stream injection | Keep backend ports private. Terminate encrypted connections externally and authenticate both peers. | The listener accepts plaintext. The signed v0.3.0 binary accepted nonzero TLS settings. The local binary rejected them. Verify the actual transport before sending credentials. |
| Backlog memory exhaustion | `repl-backlog-size` configurable (default 1 MiB via config). | Bounded. |

## 5. Lua Scripting (fr-command/lua_eval)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Infinite loops & `SCRIPT KILL` masking | Iteration limit (1,000,000 iterations), `lua-time-limit`, and `SCRIPT KILL`/`FUNCTION KILL` emit structurally uncatchable `LuaAbortReason::{Killed, TimedOut}` aborts that cannot be swallowed by `pcall`, `xpcall`, error handlers, or `coroutine.resume`/`wrap`. | Covered. |
| Memory exhaustion | Byte-tracked per-script Lua memory accounting (`LuaState::memory_bytes`, 64 MiB default ceiling, clamped against server `maxmemory`) aborts OOM bombs via uncatchable `LuaAbortReason::MemoryExceeded` and reports live tracked KiB in `collectgarbage("count")`/`gcinfo()`. | Accounting tracks Lua VM allocations; host memory outside Lua remains governed by `maxmemory`. |
| redis.call abuse | Commands executed through normal dispatch with ACL enforcement. | Covered. |
| Coroutine escape | Coroutines (`create`/`resume`/`yield`/`wrap`) execute inside the sandboxed interpreter under the same instruction/time/memory budgets and reject yields across C/metamethod boundaries. | Covered. |
| File system access | No `io`, `os.execute`, `loadfile` exposed. Only `os.clock`. | Covered. |
| pcall error masking | `pcall`/`xpcall` catch ordinary Lua runtime errors per Lua 5.1 spec, while terminal VM aborts (`Killed`, `TimedOut`, `MemoryExceeded`) bypass user error handlers. | By design (Lua 5.1 spec + Redis safety boundary). |

## 6. Command-Level Threats (fr-command, fr-store)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Integer overflow (INCR/INCRBY) | Checked arithmetic. Returns error on overflow. | Covered. |
| Memory exhaustion | Configure maxmemory, monitor resident memory and reserve headroom for buffers and persistence. | The [tracking gate](../scripts/README.md) found missed evictions after sparse writes on a prebuilt local server. |
| Key enumeration timing | KEYS/SCAN iterate all keys. No timing normalization. | Information leakage via timing. Low severity for most deployments. |
| SORT with external key patterns | BY/GET patterns can access arbitrary keys. | By design (matches Redis). Mitigate via ACL key patterns. |
| DEBUG command abuse | DEBUG commands gated by `--enable-debug-command` (`no`/`local`/`yes`). | Restrict via ACL and `--enable-debug-command no` in production. |

## Priority of Remaining Mitigations

1. Verify recovery across interrupted writes, stale generations, missing symbols and unsealed AOF tails. Current writes use RaptorQ 2.x and readers also handle legacy 1.8.1 sidecars.
2. Cover TCP rejections and failed ledger writes in the operator's monitoring. Hardened mode defaults to `threat-ledger.jsonl`. Strict mode needs an explicit file for disk output.
3. Check ownership and permissions for persistence, generation keys, Sentinel configs, ACL files and ledger directories. Test peer authentication, isolated backend access and restart from independent copies.
