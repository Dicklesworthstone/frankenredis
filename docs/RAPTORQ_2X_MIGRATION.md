# RaptorQ 1.8.1 → 2.x Persisted Sidecar Convergence & Migration Guide

Tracking: GitHub Issue #1, GitHub Issue #10, `frankenredis-rc2-raptorq-2x-epic-q3l7y`.

## Production Encoder Convergence & Feature Isolation

All production sidecar writers in FrankenRedis are strictly converged onto **`raptorq 2.0.2`** (RFC 6330 compliant, `CODEC_ID_RAPTORQ_2_RFC6330 = "raptorq-2.x-rfc6330"`):

- **Default production build (`fr-fec`, `fr-persist`, `fr-runtime`, `fr-server`):** links **ONLY `raptorq 2.0.2`**. `raptorq 1.8.1` (`raptorq_v1`) is **NOT** in the production dependency graph (`cargo tree -p fr-server -i raptorq` and `cargo tree -p fr-fec -i raptorq` resolve exclusively to `raptorq v2.0.2`).
- **Confined legacy compatibility & migration (`--features legacy-raptorq-v1`):** enables `raptorq_v1::Decoder` ONLY for reading, verifying, recovering, and migrating historical `"raptorq-1.8.1"` (and pre-`codec_id`) sidecars. Production writers (`encode_artifact`, `encode_artifact_with_codec`, `write_sidecar`, `write_sidecar_chunked`, `write_generation_bound_sidecar`, `migrate_sidecar_to_current_codec`) ALWAYS refuse `FecCodec::RaptorQ1_8_1` and emit exclusively `"raptorq-2.x-rfc6330"`.
- **Fixture synthesis (`--features legacy-raptorq-v1-fixtures`):** test/drill-only feature enabling `encode_legacy_v1_fixture`, `write_legacy_v1_sidecar_fixture`, and `write_legacy_v1_generation_bound_sidecar_fixture`. Never enabled by default in production crates.
- **Fail-closed on unknown or disabled dialects:** unknown `codec_id`, unknown `schema_version`, mismatched `v1`/`v2` chunk metadata, invalid OTI parameters, or encountering a legacy `raptorq-1.8.1` sidecar in a pure-2.x build without `--features legacy-raptorq-v1` fail closed with explicit diagnostics before accepting any decoded bytes.
- **Suite crate scope note:** `frankenredis` converges all production RaptorQ writers onto `raptorq 2.0.2` RFC 6330. `asupersync` is intentionally not a workspace dependency of `frankenredis` (see `docs/planning/UPGRADE_LOG.md`), so any future migration from `raptorq 2.0.2` to an `asupersync::raptorq` crate would be a separate workspace-level integration qualified against the same wire dialect contract.

## Wire Dialects & Parameter Encoding

Use `fr_fec::describe_envelope_dialect(&envelope)` or `fr-fec inspect <artifact>` to inspect any sidecar's dialect and OTI parameters.

### 1. Envelope Formats (`.envelope.json`)

| Schema Version | Container Format | `codec_id` Field | Notes |
| --- | --- | --- | --- |
| `frankenredis_fec_envelope/v1` | `SingleObjectV1` (`chunked == None`) | `None` (omitted) | Historical pre-`codec_id` `raptorq 1.8.1` sidecar; requires `legacy-raptorq-v1` to decode/migrate |
| `frankenredis_fec_envelope/v1` | `SingleObjectV1` (`chunked == None`) | `"raptorq-1.8.1"` | Explicit legacy `raptorq 1.8.1` sidecar; requires `legacy-raptorq-v1` to decode/migrate |
| `frankenredis_fec_envelope/v1` | `SingleObjectV1` (`chunked == None`) | `"raptorq-2.x-rfc6330"` | Canonical single-object production sidecar (`raptorq 2.0.2`) |
| `frankenredis_fec_envelope/v2` | `ChunkedV2` (`chunked == Some(...)`) | `"raptorq-2.x-rfc6330"` | Bounded-memory streaming chunked production sidecar (`raptorq 2.0.2`) |

### 2. RFC 6330 12-Byte OTI Parameter Encoding (`envelope.oti: [u8; 12]`)

| Byte Offset | Width | Encoding | RFC 6330 Field | Validation Rule |
| --- | --- | --- | --- | --- |
| `0..5` | 40 bits | Big-endian `u64` | `F` (`transfer_length`, padded bytes) | `F > 0`, `padding <= F` |
| `5` | 8 bits | `u8` | Reserved | Must be `0x00` |
| `6..8` | 16 bits | Big-endian `u16` | `T` (`symbol_size` bytes) | `T > 0`, aligned to `Al` (multiple of 8 when requested >= 64) |
| `8` | 8 bits | `u8` | `Z` (`source_blocks`) | `1..=255`, `ceil(F/T) >= Z`, `ceil(ceil(F/T)/Z) <= 56_403` |
| `9..11` | 16 bits | Big-endian `u16` | `N` (`sub_blocks`) | `1 <= N <= T / Al` |
| `11` | 8 bits | `u8` | `Al` (`symbol_alignment`) | `Al > 0`, `T % Al == 0` |

### 3. `.symbols` Binary Framing & `1.8.1` vs `2.x` Wire Divergence

- **`SingleObjectV1` `.symbols`:** `[u32 LE packet_count]` followed by `packet_count` records of `[u32 LE packet_len][packet_bytes]`.
- **`ChunkedV2` `.symbols`:** 8-byte magic header `b"FRFQ2\0\0\0"` followed by per-chunk `SingleObjectV1` streams at `[chunk.symbol_stream_offset .. +chunk.symbol_stream_bytes]`.
- **Per-packet wire bytes (`packet_bytes`):** `[4-byte PayloadId][T-byte symbol payload]`, where `PayloadId = [u8 SBN][24-bit big-endian ESI]`.
- **Why `1.8.1` and `2.x` cannot cross-decode repair symbols:** upstream `raptorq 2.0.0` fixed RFC 6330 Table 2 extended source-block (`K'`) repair-symbol ESI assignments (<https://github.com/cberner/raptorq/releases/tag/v2.0.0>). Whenever `K != K'`, repair packets emitted by `1.8.1` and `2.0.2` carry incompatible ESI indices and fail closed if paired across codecs.

### 4. Generation-Binding Pointer (`.generation.json`, `frankenredis_fec_generation/v1`)

HMAC-SHA256-authenticated (`hmac-sha256-v1`, directory-local `0o600` `.frankenredis-fec.key`) pointer binding UTF-8 artifact basename (`artifact_id`), monotonic `generation_seq`, unique `generation_id`, `primary_sha256`, `primary_len`, `fec_enabled`, `sidecar_generation_id`, `sidecar_envelope_sha256` (immutable envelope digest), `sidecar_symbols_sha256`, and `codec_id`.

## Crash-Safe Migration Workflow

To upgrade existing legacy `raptorq-1.8.1` sidecars to `raptorq-2.x-rfc6330` without stranding recovery or exposing mixed-generation checkpoints:

```bash
# 1. Inspect dialect & OTI parameters (works in any build)
cargo run --locked -p fr-fec -- inspect /path/to/dump.rdb

# 2. Migrate legacy 1.8.1 sidecars to canonical 2.x (requires legacy-raptorq-v1)
cargo run --locked -p fr-fec --features legacy-raptorq-v1 -- migrate /path/to/dump.rdb

# 3. If cutover was interrupted mid-transition:
#    - Reopen the OLD (legacy 1.8.1) side from preserved synced backups:
cargo run --locked -p fr-fec --features legacy-raptorq-v1 -- migrate --rollback /path/to/dump.rdb
#    - OR resume & commit the NEW (2.x) side:
cargo run --locked -p fr-fec --features legacy-raptorq-v1 -- migrate /path/to/dump.rdb
```

Migration stages and self-verifies the `2.x` sidecar, syncs collision-free `.legacy-v1-backup.*` copies, and writes `<artifact>.migration-journal.json` (`in_progress` → `committed` or `rolled_back`) before mutating active sidecar files. Any mixed mid-cutover state fails closed for ordinary readers until explicitly rolled back or resumed; committed generations refuse rollback.

## Verification Checklist

- [x] Real old (`raptorq-1.8.1` explicit and omitted `codec_id`) and new (`raptorq-2.x-rfc6330` `v1` single-object and `v2` chunked) RDB snapshots and sealed incremental AOF segments recovered byte-for-byte after controlled symbol loss (`crates/fr-persist/tests/raptorq_convergence_test.rs`).
- [x] Wrong format/codec/schema, corrupted v2 magic, tampered OTI/padding/symbol_hashes/HMAC, mixed generations, cross-artifact authority copy, and insufficient repair symbols all fail closed with zero mutation to current checkpoints.
- [x] Interrupted migration tested across all 10 transition steps (`StageSymbols` through `CommitJournal`) on both generation-bound (RDB + chunked sealed AOF) and unversioned fixtures, verifying both pre-transition rollback readability and post-transition resume readability.
- [x] Production encoder dependency tree (`cargo tree -p fr-server -i raptorq`, `cargo tree -p fr-fec -i raptorq`) links ONLY `raptorq 2.0.2`; `raptorq 1.8.1` appears solely under opt-in `--features legacy-raptorq-v1`.
