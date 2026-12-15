# RaptorQ Durability Status (Updated 2026-12-14)

Current status: **dual-codec RFC 6330 RaptorQ `2.x` (`raptorq = "2.0.0"` locked at `2.0.2`, codec `raptorq-2.x-rfc6330`) + read-only legacy `raptorq_v1 = "=1.8.1"` (`raptorq-1.8.1`), authenticated generation-safe startup repair, and rolling segmented AOF FEC have shipped** (`frankenredis-z6nnf` and `frankenredis-rc2-raptorq-2x-epic-q3l7y` closed).

What is implemented:
- `crates/fr-fec` provides dual-codec RFC 6330 RaptorQ encoding/decoding, SHA-256 `source_hash` binding, per-symbol digests, HMAC `.generation.json` binding, scrub reports, and committed `v2` decode-proof receipts.
- With `rdb-fec yes`, startup preflight repair (`crates/fr-persist/src/startup_recovery.rs`) recovers corrupted RDB snapshots and sealed incremental/base AOF segments in place with forensic `.corrupt.*` backups and full format validation before atomic publication.
- Checked-in artifact sidecar pairs (`.envelope.json` + `.symbols`) protect `baselines/`, `crates/fr-conformance/fixtures/` (including `log_contract_v1/`), `crates/fr-persist/tests/golden/`, and `artifacts/evidence/`.

What remains open:
- Expanding `raptorq_artifact_gate` to scan `crates/fr-conformance/fixtures/phase2c` (not empty `artifacts/phase2c`), scrub all checked-in repo sidecars (not only one golden file), align Spec §19 `artifact_type` taxonomy, protect release Tcl receipts and `docs/perf_negative_evidence_ledger.md`, and measure/bound inline rolling AOF-FEC rotation latency is tracked in `frankenredis-rc4-skw3a.15` / `.16`.
- Active unsealed incremental AOF tails remain outside the sealed-segment guarantee until rotation, `BGREWRITEAOF`, or clean shutdown (`docs/THREAT_MODEL.md`).
