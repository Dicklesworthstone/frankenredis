# RaptorQ 1.8.1 → 2.x Persisted Sidecar Migration Plan

Tracking: GitHub Issue #1 / `frankenredis-rc2-raptorq-2x-epic-q3l7y`.

## Status: Dual-Codec Read Compatibility & 2.x Default Encoding SHIPPED

`fr-fec` now ships **Phase 1 (dual-codec read compatibility)** and **Phase 2 (default 2.x RFC 6330 encoding)** simultaneously:

- **`raptorq = "2.0.0"`** is the primary workspace RFC 6330 codec (`CODEC_ID_RAPTORQ_2_RFC6330 = "raptorq-2.x-rfc6330"`).
- **`raptorq_v1 = { package = "raptorq", version = "=1.8.1" }`** is retained as a read-only legacy decoder so all historical `"raptorq-1.8.1"` (and pre-`codec_id` v1) checked-in sidecars and operator archives remain 100% scrubbable and recoverable without breaking changes.
- Every newly written `v1`, chunked `v2`, and HMAC-authenticated `.generation.json` sidecar emits `"codec_id": "raptorq-2.x-rfc6330"`.
- Cross-codec mismatches (`1.8.1` symbols paired with `"raptorq-2.x-rfc6330"`, generation-record vs envelope `codec_id` drift, or unknown `codec_id`) fail closed before accepting decoded bytes.

## Why Dual-Codec Discrimination Was Required

Upstream `raptorq` `2.0.0` fixed RFC 6330 `PayloadId` encoding-symbol-ID assignments
(<https://github.com/cberner/raptorq/releases/tag/v2.0.0>). Repair packets encoded by
`raptorq 1.8.1` cannot be decoded by `raptorq 2.x` without re-encoding or maintaining a
dual-codec decoder.

## Verification Checklist

- [x] Cross-version fixture tests: encode with `1.8.1` and `2.0.0`, verify repair decoding succeeds under dual-codec dispatch and mismatched codec/symbol pairs fail closed (`crates/fr-fec/tests/sidecar.rs::dual_codec_raptorq_1_8_1_and_2x_interop_and_mismatch_fail_closed`).
- [x] Both `v1` single-object and `v2` chunked multi-block layouts tested under `raptorq 2.0.0` and legacy `1.8.1`.
- [x] `fr-fec` generation-binding HMAC tests pass across `codec_id` enforcement and tamper rejection.
- [x] Historical checked-in `1.8.1` sidecars in `artifacts/`, `baselines/`, and `crates/fr-persist/tests/golden/` continue to scrub clean under dual-codec dispatch.
- [x] Checkpoint-segmented rolling RaptorQ v2 FEC for sealed incremental AOF segments (`aof-fec-segment-bytes`, default 4 MiB; plus graceful-stop and rewrite-bridge sealing) verified with live TCP base+incremental corruption recovery drills (`crates/fr-server/tests/tcp_e2e_test.rs::live_server_raptorq_2x_rdb_base_and_sealed_incremental_aof_corruption_recovery_drill`) and unsealed active-tail fail-closed tests (`crates/fr-persist/src/startup_recovery.rs::rolling_segmented_aof_raptorq_v2_recovery_and_unsealed_active_fail_closed`).
- [x] RFC 6330 §5.3 recovery-failure probability upper bounds (`P_fail <= 2^(-8 * extra_symbols)`) and configurable repair-symbol overhead ratio helpers (`fr_fec::rfc6330_recovery_failure_upper_bound`, `fr_fec::repair_symbol_count_for_overhead`) verified in `crates/fr-fec/tests/sidecar.rs::rfc6330_recovery_failure_bounds_and_configurable_overhead_ratio`.
