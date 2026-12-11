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
| Malformed RESP frames | Parser returns `Err` for all invalid input. Proptest fuzz coverage (40K random inputs, zero panics). | Covered. |

## 2. Authentication (fr-runtime)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Brute force AUTH | In hardened mode (`--mode hardened`), `AuthBackoffTracker` enforces per-peer exponential backoff (`250ms`–`30s` after 5 consecutive failed `AUTH`/`HELLO AUTH` attempts, bounded to 4,096 tracked peers with oldest-entry eviction) and records redacted `AuthPolicyConfusion` threat-ledger entries without leaking credential plaintext. Strict mode preserves Redis 7.2.4's unthrottled `AUTH` behavior for drop-in parity. | Strict mode relies on network isolation or a fronting proxy; hardened mode enforces bounded per-IP throttling. |
| Timing attacks on password comparison | ACL passwords are stored as 64-byte SHA-256 hex digests and compared via constant-time XOR across all 64 bytes (no early exit or plaintext length leakage). | Covered for SHA-256 ACL credentials. |
| Default no-auth | Server starts with no password by default (matches Redis). | Deployment responsibility. Document in security guide. |
| ACL bypass | Per-command ACL enforcement via `is_command_authorized()`. Deny-first precedence. 82 conformance tests. | Covered for implemented surface. |

## 3. Persistence (fr-persist, fr-fec)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| RDB corruption (disk error) | CRC64 checksum validation on load. Rejects mismatched checksums. | Covered. |
| RDB poisoning (crafted file) | Size clamping on LZF decompression (prevents OOM). Magic/version/EOF validation. Proptest fuzz coverage (30K random inputs, zero panics). | Covered. |
| AOF truncation | AOF load replays available records. Partial frame at end is silently skipped. | Truncation loses data but does not crash. |
| Primary/sidecar drift & bitrot | Opt-in RaptorQ (RFC 6330) persistence sidecars (`rdb-fec yes`, default `no`) pair `<path>.generation.json` (HMAC-SHA256 authenticated), `<path>.envelope.json`, and `<path>.symbols` binding primary payload via SHA-256 `source_hash` and per-symbol hashes (`fr-fec`). Explicit offline repair (`frankenredis --repair-rdb` / `--repair-aof` and `fr-fec recover --in-place`) validates decoded bytes against `source_hash` and format decoders, preserving the damaged primary before atomic overwrite. | Recovery requires sufficient intact repair symbols within FEC block bounds; automatic startup sidecar replacement remains disabled (tracked in GitHub Issue #1). |
| File permission attacks | No explicit permission checks on persistence files. | Deployment responsibility. |
| Atomic write safety | AOF/RDB writes use atomic temp-file + rename. Parent directory fsync after rename. | Covered (crash-safe). |

## 4. Replication (fr-repl, fr-server)

| Threat | Mitigation | Residual Risk |
|--------|-----------|---------------|
| Rogue replica injection | The normal authentication gate applies to replication commands: requirepass/ACL-protected primaries reject unauthenticated `REPLCONF`, `PSYNC`, and `SYNC`. TCP regression coverage freezes this protected-primary behavior. | Redis-compatible no-auth deployments still accept replica handshakes; production deployments should configure auth and network isolation. |
| PSYNC replay attack | PSYNC offset validation against backlog window. Out-of-range offsets trigger FULLRESYNC. | Covered for offset bounds. |
| Snapshot poisoning | RDB snapshots validated with CRC64 on replica side. | Covered. |
| Replication stream injection | Wire-level TLS is intentionally out of scope (bead `xzdbc`, closed WONTFIX): `CONFIG SET tls-port` and `--tls-port` fail closed for nonzero ports. | Terminate TLS externally via `stunnel`, `spiped`, WireGuard, or a TLS reverse proxy/mesh for client and replication links. |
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
| Memory exhaustion (APPEND/LPUSH) | maxmemory eviction with configurable policies (allkeys-lru, volatile-lru, etc.). | Covered when maxmemory is configured. |
| Key enumeration timing | KEYS/SCAN iterate all keys. No timing normalization. | Information leakage via timing. Low severity for most deployments. |
| SORT with external key patterns | BY/GET patterns can access arbitrary keys. | By design (matches Redis). Mitigate via ACL key patterns. |
| DEBUG command abuse | DEBUG commands gated by `--enable-debug-command` (`no`/`local`/`yes`). | Restrict via ACL and `--enable-debug-command no` in production. |

## Priority of Remaining Mitigations

1. **High**: Complete RaptorQ 1.8.1 → 2.x migration and checkpoint-segmented rolling AOF FEC recovery hardening (GitHub Issue #1).
2. **Medium**: Enforce explicit permission/ownership warnings on persistence files and `sentinel.conf` / `aclfile` on multi-user hosts.
3. **Low**: Operational deployment hardening guide for external TLS termination (`stunnel`/`spiped`/mTLS mesh) and `timeout` sizing.

*(Note: Wire-level TLS is deliberately excluded — bead `xzdbc`, closed WONTFIX — and fails closed on nonzero `tls-port`. AUTH brute-force backoff in hardened mode, per-script Lua memory limits + uncatchable `SCRIPT KILL`, constant-time SHA-256 password verification, and configurable client idle `timeout` are implemented.)*
