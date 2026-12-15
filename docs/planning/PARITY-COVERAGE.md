# Redis 7.2.4 Parity Coverage

> **Reconciled Snapshot (2026-12-11):** Originally audited at `v0.1.0` (2026-05-25); updated below to reflect the current `v0.3.0` codebase (`KeyspaceDict` reverse-binary `SCAN` cursors, persistent 16-entry `EVPOOL_SIZE` eviction pool, boot-gated `--enable-hash-field-ttl`, static multi-node cluster topology, 5,076 bespoke conformance cases across 44 suite files, and fail-closed `rch` commands). For live upstream Redis 7.2.4 Tcl status and open gaps, see [`README.md`](../../README.md) and [`docs/REALITY_CHECK_AND_BRIDGE_PLAN.md`](../REALITY_CHECK_AND_BRIDGE_PLAN.md).

**Original Audit Date:** 2026-05-25 (reconciled 2026-12-11)  
**Redis Target:** 7.2.4  
**FrankenRedis Version:** 0.3.0

## Summary

| Metric | Count | Percentage |
|--------|-------|------------|
| Base Commands (242 upstream; 241 outside sentinel mode) | 242/242 | **100%** |
| Subcommands (150 upstream) | 150/150 | **100%** |
| Conformance Fixtures | 5,076 (44 suite files) | differential |
| Fuzz Targets | 33 | active |

## Command Coverage

All 241 Redis 7.2.4 base commands are implemented:

### Connection (8)
- [x] AUTH (fr-runtime)
- [x] CLIENT (fr-command + fr-runtime)
- [x] ECHO
- [x] HELLO (fr-runtime)
- [x] PING
- [x] QUIT
- [x] RESET
- [x] SELECT

### Server (30)
- [x] ACL (fr-runtime, 13 subcommands)
- [x] BGREWRITEAOF
- [x] BGSAVE
- [x] COMMAND (7 subcommands)
- [x] CONFIG (5 subcommands)
- [x] DBSIZE
- [x] DEBUG (internal)
- [x] FAILOVER
- [x] FLUSHALL
- [x] FLUSHDB
- [x] INFO
- [x] LASTSAVE
- [x] LATENCY (7 subcommands)
- [x] LOLWUT
- [x] MEMORY (6 subcommands)
- [x] MODULE (5 subcommands)
- [x] MONITOR
- [x] PSYNC
- [x] REPLCONF
- [x] REPLICAOF
- [x] ROLE
- [x] SAVE
- [x] SHUTDOWN
- [x] SLAVEOF (alias for REPLICAOF)
- [x] SLOWLOG (4 subcommands)
- [x] SWAPDB
- [x] SYNC
- [x] TIME
- [x] WAIT
- [x] WAITAOF

### Cluster (5)
- [x] ASKING
- [x] CLUSTER (28 subcommands)
- [x] READONLY
- [x] READWRITE
- [x] RESTORE-ASKING (alias)

### Transactions (5)
- [x] DISCARD (fr-runtime)
- [x] EXEC (fr-runtime)
- [x] MULTI (fr-runtime)
- [x] UNWATCH (fr-runtime)
- [x] WATCH (fr-runtime)

### Scripting (8)
- [x] EVAL
- [x] EVALSHA
- [x] EVALSHA_RO
- [x] EVAL_RO
- [x] FCALL
- [x] FCALL_RO
- [x] FUNCTION (9 subcommands)
- [x] SCRIPT (6 subcommands)

### Strings (22)
- [x] APPEND
- [x] DECR
- [x] DECRBY
- [x] GET
- [x] GETDEL
- [x] GETEX
- [x] GETRANGE
- [x] GETSET
- [x] INCR
- [x] INCRBY
- [x] INCRBYFLOAT
- [x] LCS
- [x] MGET
- [x] MSET
- [x] MSETNX
- [x] PSETEX
- [x] SET
- [x] SETEX
- [x] SETNX
- [x] SETRANGE
- [x] STRLEN
- [x] SUBSTR

### Bitmaps (7)
- [x] BITCOUNT
- [x] BITFIELD
- [x] BITFIELD_RO
- [x] BITOP
- [x] BITPOS
- [x] GETBIT
- [x] SETBIT

### Lists (22)
- [x] BLMOVE
- [x] BLMPOP
- [x] BLPOP
- [x] BRPOP
- [x] BRPOPLPUSH
- [x] LINDEX
- [x] LINSERT
- [x] LLEN
- [x] LMOVE
- [x] LMPOP
- [x] LPOP
- [x] LPOS
- [x] LPUSH
- [x] LPUSHX
- [x] LRANGE
- [x] LREM
- [x] LSET
- [x] LTRIM
- [x] RPOP
- [x] RPOPLPUSH
- [x] RPUSH
- [x] RPUSHX

### Sets (17)
- [x] SADD
- [x] SCARD
- [x] SDIFF
- [x] SDIFFSTORE
- [x] SINTER
- [x] SINTERCARD
- [x] SINTERSTORE
- [x] SISMEMBER
- [x] SMEMBERS
- [x] SMISMEMBER
- [x] SMOVE
- [x] SPOP
- [x] SRANDMEMBER
- [x] SREM
- [x] SSCAN
- [x] SUNION
- [x] SUNIONSTORE

### Sorted Sets (35)
- [x] BZMPOP
- [x] BZPOPMAX
- [x] BZPOPMIN
- [x] ZADD
- [x] ZCARD
- [x] ZCOUNT
- [x] ZDIFF
- [x] ZDIFFSTORE
- [x] ZINCRBY
- [x] ZINTER
- [x] ZINTERCARD
- [x] ZINTERSTORE
- [x] ZLEXCOUNT
- [x] ZMPOP
- [x] ZMSCORE
- [x] ZPOPMAX
- [x] ZPOPMIN
- [x] ZRANDMEMBER
- [x] ZRANGE
- [x] ZRANGEBYLEX
- [x] ZRANGEBYSCORE
- [x] ZRANGESTORE
- [x] ZRANK
- [x] ZREM
- [x] ZREMRANGEBYLEX
- [x] ZREMRANGEBYRANK
- [x] ZREMRANGEBYSCORE
- [x] ZREVRANGE
- [x] ZREVRANGEBYLEX
- [x] ZREVRANGEBYSCORE
- [x] ZREVRANK
- [x] ZSCAN
- [x] ZSCORE
- [x] ZUNION
- [x] ZUNIONSTORE

### Hashes (16)
- [x] HDEL
- [x] HEXISTS
- [x] HGET
- [x] HGETALL
- [x] HINCRBY
- [x] HINCRBYFLOAT
- [x] HKEYS
- [x] HLEN
- [x] HMGET
- [x] HMSET
- [x] HRANDFIELD
- [x] HSCAN
- [x] HSET
- [x] HSETNX
- [x] HSTRLEN
- [x] HVALS

### HyperLogLog (5)
- [x] PFADD
- [x] PFCOUNT
- [x] PFDEBUG
- [x] PFMERGE
- [x] PFSELFTEST

### Geo (10)
- [x] GEOADD
- [x] GEODIST
- [x] GEOHASH
- [x] GEOPOS
- [x] GEORADIUS
- [x] GEORADIUSBYMEMBER
- [x] GEORADIUSBYMEMBER_RO (alias)
- [x] GEORADIUS_RO (alias)
- [x] GEOSEARCH
- [x] GEOSEARCHSTORE

### Streams (15)
- [x] XACK
- [x] XADD
- [x] XAUTOCLAIM
- [x] XCLAIM
- [x] XDEL
- [x] XGROUP (6 subcommands)
- [x] XINFO (4 subcommands)
- [x] XLEN
- [x] XPENDING
- [x] XRANGE
- [x] XREAD
- [x] XREADGROUP
- [x] XREVRANGE
- [x] XSETID
- [x] XTRIM

### Pub/Sub (9)
- [x] PSUBSCRIBE
- [x] PUBLISH
- [x] PUBSUB (6 subcommands)
- [x] PUNSUBSCRIBE
- [x] SPUBLISH
- [x] SSUBSCRIBE
- [x] SUBSCRIBE
- [x] SUNSUBSCRIBE
- [x] UNSUBSCRIBE

### Keys (27)
- [x] COPY
- [x] DEL
- [x] DUMP
- [x] EXISTS
- [x] EXPIRE
- [x] EXPIREAT
- [x] EXPIRETIME
- [x] KEYS
- [x] MIGRATE
- [x] MOVE
- [x] OBJECT (5 subcommands)
- [x] PERSIST
- [x] PEXPIRE
- [x] PEXPIREAT
- [x] PEXPIRETIME
- [x] PTTL
- [x] RANDOMKEY
- [x] RENAME
- [x] RENAMENX
- [x] RESTORE
- [x] SCAN
- [x] SORT
- [x] SORT_RO
- [x] TOUCH
- [x] TTL
- [x] TYPE
- [x] UNLINK

### Sentinel (1)
- [x] SENTINEL (when --sentinel mode)

## Known Behavioral Differences (FR-Superior)

These are intentional divergences where FrankenRedis behavior is more correct or deterministic:

| Command | Difference | Rationale |
|---------|------------|-----------|
| INCRBYFLOAT | Higher precision output | Rust f64 preserves more digits than Redis C sprintf %.17g |
| cjson.encode | Deterministic key order | FR uses sorted BTreeMap; Redis uses Lua hash arbitrary order |
| SCAN cursor | Reverse-binary `KeyspaceDict` cursor | `crates/fr-store/src/keyspace_dict.rs` implements Redis-style incremental two-table rehashing with reverse-binary cursor traversal (no longer always returns 0) |
| Eviction | Persistent 16-entry `EVPOOL_SIZE` pool | `populate_eviction_pool` maintains a 16-entry sorted eviction pool matching upstream Redis |

## Out of Scope / Opt-In (Not Redis 7.2.4 Default)

| Feature | Redis Version | Status |
|---------|---------------|--------|
| HEXPIRE/HTTL/HPERSIST | 7.4 | Wired behind boot-only `--enable-hash-field-ttl yes` (default `no` for 7.2.4 parity) |
| Multi-node cluster | 7.2.4 | Static primary/replica topology, `MOVED`/`ASK`, live slot migration, and cluster-bus gossip/failover/orphan migration shipped (`ri7xn` closed; `cluster_admin_parity_gate.py --migration` green on `72c3551d`/`98894cde`); remaining restart/hostname/reset edge cases tracked in `rc3-7xfds.15/.16` & `rc4-skw3a.19` |
| TLS termination | Transport | Intentionally excluded (`xzdbc` WONTFIX); nonzero `tls-port` fails closed; use `stunnel`/`spiped`/proxy |

## Verification

```bash
# Run conformance tests (fail-closed rch)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 -p fr-conformance

# Run full workspace tests (fail-closed rch)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo test -j 2 --workspace

# List fuzz targets (fail-closed rch)
RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo +nightly fuzz list
```

## Audit Method

1. Extracted 242 Redis 7.2.4 top-level commands (241 default standalone `COMMAND COUNT` + `SENTINEL`, plus 3 opt-in 7.4 `HEXPIRE`/`HTTL`/`HPERSIST` = 245 `COMMAND_TABLE` rows)
2. Cross-referenced against fr-command dispatch table and fr-runtime handlers
3. Verified subcommand coverage (150/150 subcommands across 16 parent commands via `scripts/command_arity_gate.py`)
4. Confirmed aliases: SLAVEOF→REPLICAOF, GEORADIUS_RO→GEORADIUS, RESTORE-ASKING→RESTORE
5. Confirmed fr-runtime handling: AUTH, HELLO, ACL, MULTI/EXEC/DISCARD, WATCH/UNWATCH, SYNC, ASKING
