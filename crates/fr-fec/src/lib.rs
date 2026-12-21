//! # fr-fec — RaptorQ-Everywhere durability sidecar (spec §9/§19)
//!
//! Systematic forward-error-correction envelopes for FrankenRedis evidence
//! artifacts: conformance fixture bundles, benchmark baselines, migration
//! manifests, reproducibility ledgers, and release-grade state artifacts.
//!
//! The codec is the `raptorq` crate (RFC 6330, systematic): source packets
//! retain the original symbols, and each source block also has repair packets.
//! The FEC layer pays off when symbols are lost or corrupted, which is the
//! durability drill (spec §18 G6).
//!
//! Envelope schema follows spec §19 (`frankenredis_fec_envelope/v1`) with one
//! documented normalization: §19's illustrative `"blake3:..."` hash prefix is
//! emitted as `"sha256:..."` — SHA-256 is the repo-wide hash convention
//! (BENCH_METHODOLOGY, ELF identification) and this crate follows it instead
//! of introducing a second digest family.
#![forbid(unsafe_code)]

use raptorq::Encoder;
use raptorq::EncodingPacket;
use raptorq::ObjectTransmissionInformation;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

pub const ENVELOPE_SCHEMA_VERSION: &str = "frankenredis_fec_envelope/v1";
pub const CHUNKED_ENVELOPE_SCHEMA_VERSION: &str = "frankenredis_fec_envelope/v2";
pub const GENERATION_SCHEMA_VERSION: &str = "frankenredis_fec_generation/v1";
pub const IN_PLACE_RECOVERY_SCHEMA_VERSION: &str = "frankenredis_fec_in_place_recovery/v2";
pub const MIGRATION_JOURNAL_SCHEMA_VERSION: &str = "frankenredis_fec_migration_journal/v1";
pub const CODEC_ID_RAPTORQ_1_8_1: &str = "raptorq-1.8.1";
pub const CODEC_ID_RAPTORQ_2_RFC6330: &str = "raptorq-2.x-rfc6330";
pub const DEFAULT_CODEC_ID: &str = CODEC_ID_RAPTORQ_2_RFC6330;
pub const PRODUCTION_ENCODER_CRATE: &str = "raptorq 2.0.2 (RFC 6330)";
pub const LEGACY_RAPTORQ_V1_COMPILED: bool = cfg!(feature = "legacy-raptorq-v1");

/// Supported RaptorQ FEC wire codecs discriminated by `FecEnvelope::codec_id`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FecCodec {
    /// Legacy `raptorq 1.8.1` (pre-2.0 `PayloadId` assignment; confined to the
    /// opt-in `legacy-raptorq-v1` read-only compatibility & migration path).
    #[serde(rename = "raptorq-1.8.1")]
    RaptorQ1_8_1,
    /// RFC 6330-compliant `raptorq 2.x` (canonical encoder for all newly written sidecars).
    #[serde(rename = "raptorq-2.x-rfc6330")]
    RaptorQ2Rfc6330,
}

impl FecCodec {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RaptorQ1_8_1 => CODEC_ID_RAPTORQ_1_8_1,
            Self::RaptorQ2Rfc6330 => CODEC_ID_RAPTORQ_2_RFC6330,
        }
    }

    #[must_use]
    pub const fn is_legacy(self) -> bool {
        matches!(self, Self::RaptorQ1_8_1)
    }

    #[must_use]
    pub const fn decode_supported_in_build(self) -> bool {
        match self {
            Self::RaptorQ2Rfc6330 => true,
            Self::RaptorQ1_8_1 => LEGACY_RAPTORQ_V1_COMPILED,
        }
    }

    pub fn ensure_decode_supported(self) -> Result<(), String> {
        if self.decode_supported_in_build() {
            Ok(())
        } else {
            Err(format!(
                "legacy FEC codec '{CODEC_ID_RAPTORQ_1_8_1}' is disabled in this production build \
                 (compiled with {PRODUCTION_ENCODER_CRATE} only); rebuild with \
                 `--features legacy-raptorq-v1` to read or migrate legacy sidecars \
                 (see docs/RAPTORQ_2X_MIGRATION.md)"
            ))
        }
    }

    pub fn ensure_encode_supported(self) -> Result<(), String> {
        match self {
            Self::RaptorQ2Rfc6330 => Ok(()),
            Self::RaptorQ1_8_1 => Err(format!(
                "refusing to write new sidecars with legacy codec '{CODEC_ID_RAPTORQ_1_8_1}'; \
                 all production writes are converged onto '{CODEC_ID_RAPTORQ_2_RFC6330}' \
                 ({PRODUCTION_ENCODER_CRATE})"
            )),
        }
    }

    pub fn from_envelope_id(codec_id: Option<&str>) -> Result<Self, String> {
        match codec_id {
            None | Some(CODEC_ID_RAPTORQ_1_8_1) => Ok(Self::RaptorQ1_8_1),
            Some(CODEC_ID_RAPTORQ_2_RFC6330) => Ok(Self::RaptorQ2Rfc6330),
            Some(other) => Err(format!(
                "unsupported FEC codec_id '{other}'; supported codecs: '{CODEC_ID_RAPTORQ_1_8_1}', '{CODEC_ID_RAPTORQ_2_RFC6330}' (see docs/RAPTORQ_2X_MIGRATION.md)"
            )),
        }
    }
}

/// Binary container framing of the `.symbols` sidecar file.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SidecarContainerFormat {
    /// Single-object v1 `.symbols` stream: `[u32 LE packet_count]` followed by
    /// `[u32 LE packet_len][4-byte RFC 6330 PayloadId][T-byte symbol]` records.
    SingleObjectV1,
    /// Streaming chunked v2 `.symbols` file: 8-byte `"FRFQ2\0\0\0"` magic header
    /// followed by per-chunk v1 symbol streams indexed by `ChunkedLayout`.
    ChunkedV2,
}

/// Parsed 12-byte RFC 6330 Object Transmission Information (OTI) header:
/// - bytes `0..5`: 40-bit big-endian `transfer_length` (`F`, padded bytes)
/// - byte `5`: reserved (`0x00`)
/// - bytes `6..8`: 16-bit big-endian `symbol_size` (`T`)
/// - byte `8`: 8-bit `source_blocks` (`Z`)
/// - bytes `9..11`: 16-bit big-endian `sub_blocks` (`N`)
/// - byte `11`: 8-bit `symbol_alignment` (`Al`)
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtiParameters {
    pub transfer_length: u64,
    pub symbol_size: u16,
    pub source_blocks: u8,
    pub sub_blocks: u16,
    pub symbol_alignment: u8,
}

impl OtiParameters {
    pub fn from_bytes(oti_bytes: &[u8; 12]) -> Result<Self, String> {
        if oti_bytes[5] != 0 {
            return Err(format!(
                "invalid OTI: reserved byte 5 must be 0x00, got 0x{:02x}",
                oti_bytes[5]
            ));
        }
        let oti = ObjectTransmissionInformation::deserialize(oti_bytes);
        let transfer_length = oti.transfer_length();
        let symbol_size = oti.symbol_size();
        let source_blocks = oti.source_blocks();
        let sub_blocks = oti.sub_blocks();
        let symbol_alignment = oti.symbol_alignment();
        if symbol_size == 0 || source_blocks == 0 || transfer_length == 0 {
            return Err(
                "invalid OTI: zero transfer length, symbol size, or source blocks".to_string(),
            );
        }
        let alignment = u16::from(symbol_alignment);
        if alignment == 0
            || !symbol_size.is_multiple_of(alignment)
            || sub_blocks == 0
            || sub_blocks > symbol_size / alignment
        {
            return Err(
                "invalid OTI: inconsistent symbol alignment or sub-block count".to_string(),
            );
        }
        let source_symbols = transfer_length.div_ceil(u64::from(symbol_size));
        let source_blocks_u64 = u64::from(source_blocks);
        if source_symbols < source_blocks_u64
            || source_symbols.div_ceil(source_blocks_u64) > u64::from(MAX_SOURCE_SYMBOLS_PER_BLOCK)
        {
            return Err("invalid OTI: unsupported source block layout".to_string());
        }
        Ok(Self {
            transfer_length,
            symbol_size,
            source_blocks,
            sub_blocks,
            symbol_alignment,
        })
    }

    #[must_use]
    pub fn to_bytes(self) -> [u8; 12] {
        ObjectTransmissionInformation::new(
            self.transfer_length,
            self.symbol_size,
            self.source_blocks,
            self.sub_blocks,
            self.symbol_alignment,
        )
        .serialize()
    }
}

/// Complete wire-dialect and parameter-encoding summary for an `FecEnvelope`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FecWireDialect {
    pub schema_version: String,
    pub container_format: SidecarContainerFormat,
    pub codec: FecCodec,
    pub codec_id_explicit: bool,
    pub generation_bound: bool,
    pub primary_oti: OtiParameters,
    pub chunk_count: Option<usize>,
    pub legacy_decoder_required: bool,
    pub supported_by_this_build: bool,
    pub production_encoder: String,
}

/// Inspect and validate the wire dialect and RFC 6330 OTI parameters of an
/// `FecEnvelope`, failing closed on unknown schemas, unknown `codec_id`s,
/// mismatched chunk metadata, or malformed OTI fields.
pub fn describe_envelope_dialect(envelope: &FecEnvelope) -> Result<FecWireDialect, String> {
    let codec = FecCodec::from_envelope_id(envelope.codec_id.as_deref())?;
    let (container_format, chunk_count) = match envelope.schema_version.as_str() {
        ENVELOPE_SCHEMA_VERSION => {
            if envelope.chunked.is_some() {
                return Err(format!(
                    "invalid FEC envelope: v1 schema '{}' must not contain chunked layout metadata",
                    envelope.schema_version
                ));
            }
            (SidecarContainerFormat::SingleObjectV1, None)
        }
        CHUNKED_ENVELOPE_SCHEMA_VERSION => {
            let layout = envelope
                .chunked
                .as_ref()
                .ok_or_else(|| "chunked v2 envelope missing chunked layout metadata".to_string())?;
            if layout.chunk_size == 0 || layout.chunks.is_empty() {
                return Err("chunked v2 envelope has empty or zero-sized chunk layout".to_string());
            }
            (SidecarContainerFormat::ChunkedV2, Some(layout.chunks.len()))
        }
        other => {
            return Err(format!("unsupported FEC envelope schema '{other}'"));
        }
    };
    let primary_oti = OtiParameters::from_bytes(&envelope.oti)?;
    Ok(FecWireDialect {
        schema_version: envelope.schema_version.clone(),
        container_format,
        codec,
        codec_id_explicit: envelope.codec_id.is_some(),
        generation_bound: envelope.generation.is_some(),
        primary_oti,
        chunk_count,
        legacy_decoder_required: codec.is_legacy(),
        supported_by_this_build: codec.decode_supported_in_build(),
        production_encoder: PRODUCTION_ENCODER_CRATE.to_string(),
    })
}

/// RFC 6330 §5.3 systematic inactivation-decoding recovery-failure probability
/// upper bound `P_fail <= 2^(-8 * extra_symbols)` when `K + extra_symbols`
/// intact encoding symbols are available (`extra_symbols = N_intact - K`).
#[must_use]
pub fn rfc6330_recovery_failure_upper_bound(extra_symbols: u32) -> f64 {
    if extra_symbols == 0 {
        0.01
    } else {
        let clamped = extra_symbols.min(128) as i32;
        256.0_f64.powi(-clamped)
    }
}

/// Default fractional repair-symbol overhead ratio (12.5% = 1/8 of `K`).
pub const DEFAULT_REPAIR_OVERHEAD_RATIO: f64 = 0.125;

/// Compute the repair-symbol count `K_repair` for `source_symbols` (`K`)
/// given a target fractional overhead ratio (e.g. `0.125` for 12.5% overhead),
/// clamped to `min_repair..=max_repair` (RFC 6330 §5.3).
#[must_use]
pub fn repair_symbol_count_for_overhead(
    source_symbols: usize,
    overhead_ratio: f64,
    min_repair: usize,
    max_repair: usize,
) -> usize {
    let ratio = if overhead_ratio.is_finite() && overhead_ratio > 0.0 {
        overhead_ratio
    } else {
        DEFAULT_REPAIR_OVERHEAD_RATIO
    };
    let desired = ((source_symbols as f64) * ratio).ceil() as usize;
    let hi = max_repair.max(min_repair);
    desired.clamp(min_repair, hi)
}
pub const GENERATION_AUTH_SCHEME_HMAC_SHA256: &str = "hmac-sha256-v1";
pub const DEFAULT_CHUNK_SIZE_BYTES: u64 = 16 * 1024 * 1024;
const V2_SYMBOL_STREAM_MAGIC: &[u8; 8] = b"FRFQ2\0\0\0";

/// Authenticated generation metadata embedded inside an `FecEnvelope`, binding
/// the sidecar to a specific committed primary generation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SidecarGenerationBinding {
    pub generation_id: String,
    pub generation_seq: u64,
    pub primary_len: u64,
    pub auth_scheme: String,
    pub auth_mac: String,
}

/// Per-chunk RaptorQ layout descriptor for bounded-memory streaming `v2` sidecars.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChunkDescriptor {
    pub index: u32,
    pub byte_offset: u64,
    pub byte_len: u64,
    pub source_hash: String,
    pub padding: u32,
    pub symbol_size: u16,
    pub oti: [u8; 12],
    pub k: u32,
    pub repair_symbols: u32,
    pub symbol_stream_offset: u64,
    pub symbol_stream_bytes: u64,
    pub symbol_hash_start: usize,
    pub symbol_hash_count: usize,
}

/// Chunked streaming layout for artifacts encoded under `frankenredis_fec_envelope/v2`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ChunkedLayout {
    pub chunk_size: u64,
    pub total_source_bytes: u64,
    pub chunks: Vec<ChunkDescriptor>,
}

/// Configuration for bounded-memory chunked encoding (`v2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkedEncodeOptions {
    pub chunk_size: u64,
    pub repair_symbols: usize,
    pub symbol_size: u16,
}

/// Authenticated primary generation pointer stored atomically alongside a
/// persisted artifact (`<artifact>.generation.json`).
///
/// The single atomic rename of this record commits the primary generation and
/// (in phase 2) binds the `.envelope.json` and `.symbols` sidecars together.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GenerationRecord {
    pub schema_version: String,
    pub artifact_id: String,
    pub generation_id: String,
    pub generation_seq: u64,
    pub primary_sha256: String,
    pub primary_len: u64,
    pub fec_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_envelope_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidecar_symbols_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_id: Option<String>,
    pub updated_unix_ms: u64,
    pub auth_scheme: String,
    pub auth_mac: String,
}

/// Exclusive authority to change a primary artifact or its recovery generation.
///
/// The lock is attached to a stable sibling file, never to the primary inode
/// that publication replaces. All persistence writers must hold this guard
/// through generation revocation, primary rename, and directory sync. It also
/// serializes sidecar publication, retirement, scrubbing, and in-place repair.
/// Contention fails immediately instead of blocking the server or deadlocking
/// a caller that accidentally attempts a nested mutation.
#[derive(Debug)]
#[must_use = "keep the guard alive until the primary publication is durable"]
pub struct ArtifactGenerationGuard {
    artifact_path: std::path::PathBuf,
    _lock: std::fs::File,
}

impl Drop for ArtifactGenerationGuard {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing the fd so
        // a concurrently forked child process that has not yet reached execve()
        // cannot hold the flock past this guard's lifetime.
        let _ = self._lock.unlock();
    }
}

impl ArtifactGenerationGuard {
    pub fn acquire(artifact_path: impl AsRef<std::path::Path>) -> Result<Self, String> {
        let path = artifact_path.as_ref();
        let name = path
            .file_name()
            .ok_or_else(|| format!("artifact path {} has no filename", path.display()))?;
        let parent = std::fs::canonicalize(artifact_parent_dir(path))
            .map_err(|err| format!("resolve artifact directory {}: {err}", path.display()))?;
        // Hash raw platform bytes, not a lossy UTF-8 representation. A fixed
        // length sibling also works when the primary uses NAME_MAX bytes.
        let name_hash = hex::encode(Sha256::digest(name.as_encoded_bytes()));
        let lock_path = parent.join(format!(".frankenredis-generation-{name_hash}.lock"));
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&lock_path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(&lock_path).map_err(|err| {
                    format!(
                        "inspect artifact generation lock {}: {err}",
                        lock_path.display()
                    )
                })?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(format!(
                        "artifact generation lock {} is not a regular file",
                        lock_path.display()
                    ));
                }
                options.create_new(false).open(&lock_path).map_err(|err| {
                    format!(
                        "open artifact generation lock {}: {err}",
                        lock_path.display()
                    )
                })?
            }
            Err(err) => {
                return Err(format!(
                    "create artifact generation lock {}: {err}",
                    lock_path.display()
                ));
            }
        };
        file.try_lock().map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => {
                format!("artifact generation is busy for {}", path.display())
            }
            std::fs::TryLockError::Error(err) => {
                format!("lock artifact generation {}: {err}", path.display())
            }
        })?;
        let named = std::fs::symlink_metadata(&lock_path)
            .map_err(|err| format!("inspect locked artifact {}: {err}", lock_path.display()))?;
        if !named.is_file() || named.file_type().is_symlink() {
            return Err(format!(
                "artifact generation lock {} changed while acquiring it",
                lock_path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = file.metadata().map_err(|err| {
                format!(
                    "inspect artifact lock handle {}: {err}",
                    lock_path.display()
                )
            })?;
            if named.dev() != opened.dev() || named.ino() != opened.ino() || named.nlink() != 1 {
                return Err(format!(
                    "artifact generation lock {} was replaced or has aliases",
                    lock_path.display()
                ));
            }
        }
        Ok(Self {
            artifact_path: path.to_path_buf(),
            _lock: file,
        })
    }

    /// Revoke older recovery authority while retaining this guard for the
    /// caller's primary replacement and durability barrier.
    pub fn commit_primary_generation(
        &self,
        primary_sha256: &str,
        primary_len: u64,
        fec_enabled: bool,
        auth_key: &[u8],
        now_unix_ms: u64,
    ) -> Result<GenerationRecord, String> {
        commit_primary_generation_locked(
            &self.artifact_path,
            primary_sha256,
            primary_len,
            fec_enabled,
            auth_key,
            now_unix_ms,
        )
    }

    fn ensure_generation_current(
        &self,
        expected: &GenerationRecord,
        auth_key: &[u8],
    ) -> Result<(), String> {
        let current = read_authenticated_generation_record(&self.artifact_path, auth_key)?;
        if current != *expected {
            return Err(format!(
                "primary generation changed for {}; refusing stale publication or recovery",
                self.artifact_path.display()
            ));
        }
        Ok(())
    }
}

/// Verified result of authenticating `<artifact>.generation.json` against its
/// sidecar envelope.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedGenerationBinding {
    pub record: GenerationRecord,
    pub envelope: FecEnvelope,
    pub symbols_file_intact: bool,
}

/// Whether an in-place recovery receipt certifies completed publication.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InPlaceRecoveryPublicationState {
    /// The candidate was decoded and verified, and the corrupt primary was
    /// preserved. This receipt is synced before replacement, so it can survive
    /// a crash either before or after the primary rename. It does NOT certify
    /// publication: inspect the primary and authenticated generation to resolve
    /// an interrupted attempt.
    Prepared,
    /// The verified primary replacement and its directory durability barrier
    /// completed before this receipt was published. This is historical evidence
    /// of that repair, not a claim that no later writer changed the primary.
    Committed,
}

/// Auditable in-place recovery receipt. Only `publication_state == Committed`
/// certifies completed publication; a durable `Prepared` receipt may remain
/// after an interrupted attempt, including one that already replaced the primary.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InPlaceRecoveryProof {
    pub schema_version: String,
    pub publication_state: InPlaceRecoveryPublicationState,
    pub source_artifact: String,
    pub generation_id: String,
    pub generation_seq: u64,
    pub primary_generation_verified: bool,
    pub codec_id: String,
    pub preserved_corrupt_primary_path: String,
    pub preserved_corrupt_primary_sha256: String,
    pub preserved_corrupt_primary_bytes: u64,
    pub recovered_primary_sha256: String,
    pub recovered_primary_bytes: u64,
    pub proof_path: String,
    pub decode_proof: DecodeProof,
}

/// Result of safely retiring superseded sidecar files out of active paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredSidecarPaths {
    pub retired_envelope: Option<std::path::PathBuf>,
    pub retired_symbols: Option<std::path::PathBuf>,
}

/// One recovery event, per spec §19 `decode_proofs[]`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DecodeProof {
    pub ts_unix_ms: u64,
    /// Why recovery ran (e.g. "scrub: 2 source symbols failed hash check").
    pub reason: String,
    pub recovered_blocks: u32,
    /// SHA-256 over the recovered source, binding the proof to the exact
    /// bytes and envelope that produced it.
    pub proof_hash: String,
}

/// Per spec §19 `scrub{}`: `ok` = all symbols hash-verified; `recovered` = a
/// decode ran and the source hash re-verified; `failed` = verification failed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScrubStatus {
    pub last_ok_unix_ms: u64,
    pub status: String,
}

/// Per spec §19 `raptorq{}`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RaptorQSection {
    /// Source symbol count (RFC 6330 `K`).
    pub k: u32,
    pub repair_symbols: u32,
    /// `repair_symbols / k`.
    pub overhead_ratio: f64,
    /// SHA-256 of each serialized symbol in emitted packet order.
    pub symbol_hashes: Vec<String>,
}

/// Per spec §19, with `padding` and `oti` added: RFC 6330 encodes in whole
/// symbols, so the source is zero-padded to a symbol boundary and the decoder
/// must strip exactly `padding` trailing bytes. `oti` is the RFC 6330 Object
/// Transmission Information exactly as the encoder used it (serialized via
/// `ObjectTransmissionInformation::serialize`, 12 bytes), so symbol size and
/// transfer length can never drift between encode and decode.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FecEnvelope {
    pub schema_version: String,
    pub artifact_id: String,
    pub artifact_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<SidecarGenerationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunked: Option<ChunkedLayout>,
    pub padding: u32,
    pub symbol_size: u16,
    pub oti: [u8; 12],
    pub raptorq: RaptorQSection,
    pub scrub: ScrubStatus,
    pub decode_proofs: Vec<DecodeProof>,
}

pub type FecSidecarEnvelope = FecEnvelope;

/// The encoded form of an artifact: the envelope plus every encoding packet.
/// Each source block's source packets are followed by its repair packets.
#[derive(Clone, Debug)]
pub struct EncodedArtifact {
    pub envelope: FecEnvelope,
    pub symbols: Vec<EncodingPacket>,
}

#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("sha256:{}", hex::encode(digest))
}

/// Incremental SHA-256 accumulator formatted identically to [`sha256_hex`].
///
/// Lets streaming snapshot writers compute the primary digest chunk-by-chunk
/// without holding the full serialized artifact in RAM or re-reading it from disk.
#[derive(Clone, Debug, Default)]
pub struct StreamingSha256 {
    inner: Sha256,
}

impl StreamingSha256 {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Sha256::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    #[must_use]
    pub fn finalize_hex(self) -> String {
        format!("sha256:{}", hex::encode(self.inner.finalize()))
    }
}

/// Pure-Rust RFC 2104 HMAC-SHA256 formatted as `"hmac-sha256:<hex>"`.
#[must_use]
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0_u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36_u8; BLOCK_SIZE];
    let mut opad = [0x5c_u8; BLOCK_SIZE];
    for idx in 0..BLOCK_SIZE {
        ipad[idx] ^= key_block[idx];
        opad[idx] ^= key_block[idx];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    format!("hmac-sha256:{}", hex::encode(outer.finalize()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

fn validate_codec_id(codec_id: Option<&str>) -> Result<FecCodec, String> {
    let codec = FecCodec::from_envelope_id(codec_id)?;
    codec.ensure_decode_supported()?;
    Ok(codec)
}

fn effective_codec_id(codec_id: Option<&str>) -> &str {
    codec_id.unwrap_or(CODEC_ID_RAPTORQ_1_8_1)
}

/// Hash a reader with bounded memory, returning the byte count and the same
/// SHA-256 representation as `sha256_hex`. I/O failures are never treated as EOF.
pub fn sha256_reader(mut reader: impl std::io::Read) -> std::io::Result<(u64, String)> {
    let mut digest = Sha256::new();
    let mut length = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        length = length
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("hashed input length overflows u64"))?;
        digest.update(&buffer[..count]);
    }
    Ok((length, format!("sha256:{}", hex::encode(digest.finalize()))))
}

// RFC 6330 source blocks contain at most K'_max symbols. RaptorQ 1.8.1
// stores the number of source blocks in a u8 and each encoding symbol ID
// in 24 bits. Validate these limits before entering its infallible API.
const MAX_SOURCE_SYMBOLS_PER_BLOCK: u32 = 56_403;
const ENCODING_SYMBOL_ID_LIMIT: u32 = 1 << 24;

#[derive(Debug)]
struct EncodingParameters {
    oti: ObjectTransmissionInformation,
    padded_len: usize,
    padding: u32,
    source_symbols: u32,
    repairs_per_block: u32,
    total_repair_symbols: u32,
}

fn encoding_parameters(
    data_len: usize,
    repair_symbols: usize,
    symbol_size: u16,
) -> Result<EncodingParameters, String> {
    if repair_symbols == 0 {
        return Err("repair_symbols must be >= 1".to_string());
    }
    if symbol_size == 0 {
        return Err("symbol_size must be >= 1".to_string());
    }
    let repairs_per_block = u32::try_from(repair_symbols)
        .map_err(|_| "repair_symbols exceeds the RaptorQ encoding symbol ID limit".to_string())?;

    // RaptorQ treats this argument as a maximum packet size and uses
    // eight-byte symbol alignment for packet sizes of at least 64.
    let symbol_size = if symbol_size >= 64 {
        symbol_size - symbol_size % 8
    } else {
        symbol_size
    };
    let symbol_bytes = usize::from(symbol_size);
    let padding = if data_len == 0 {
        // Encode an empty artifact as one zero symbol, then strip it on
        // decode. A zero-length RaptorQ object has zero source blocks.
        symbol_bytes
    } else {
        (symbol_bytes - data_len % symbol_bytes) % symbol_bytes
    };
    let padded_len = data_len
        .checked_add(padding)
        .ok_or_else(|| "artifact length overflows after symbol padding".to_string())?;
    let source_symbols = u32::try_from(padded_len / symbol_bytes)
        .map_err(|_| "artifact source symbol count exceeds the RaptorQ format limit".to_string())?;
    let max_source_symbols = u32::from(u8::MAX) * MAX_SOURCE_SYMBOLS_PER_BLOCK;
    if source_symbols > max_source_symbols {
        return Err(format!(
            "{source_symbols} source symbols exceed the RaptorQ limit of \
             {max_source_symbols} across 255 source blocks"
        ));
    }

    let transfer_length = u64::try_from(padded_len)
        .map_err(|_| "artifact length exceeds the RaptorQ transfer length limit".to_string())?;
    let oti = ObjectTransmissionInformation::with_defaults(transfer_length, symbol_size);
    let source_blocks = u32::from(oti.source_blocks());
    if source_blocks == 0 || source_symbols.div_ceil(source_blocks) > MAX_SOURCE_SYMBOLS_PER_BLOCK {
        return Err("RaptorQ produced an unsupported source block layout".to_string());
    }

    // Repair IDs start at the extended source-block size, not at K.
    // Check the largest block, since the final ID must remain below 2^24.
    let repair_start =
        raptorq::extended_source_block_symbols(source_symbols.div_ceil(source_blocks));
    let max_repairs_per_block = ENCODING_SYMBOL_ID_LIMIT - repair_start;
    if repairs_per_block > max_repairs_per_block {
        return Err(format!(
            "{repairs_per_block} repair symbols per source block exceed the \
             RaptorQ limit of {max_repairs_per_block} for this artifact"
        ));
    }
    let total_repair_symbols = repairs_per_block
        .checked_mul(source_blocks)
        .ok_or_else(|| "total repair symbol count overflows the envelope".to_string())?;
    source_symbols
        .checked_add(total_repair_symbols)
        .ok_or_else(|| "total symbol count overflows the symbol stream".to_string())?;

    Ok(EncodingParameters {
        oti,
        padded_len,
        padding: padding as u32,
        source_symbols,
        repairs_per_block,
        total_repair_symbols,
    })
}

/// Wrap data in a systematic RaptorQ encoding.
///
/// The repair_symbols argument is the repair budget for each source block
/// and must be >= 1. The envelope records the total source and repair counts
/// across all blocks. RaptorQ rounds packet-size limits of 64 or more down
/// to a multiple of eight; the envelope records the actual symbol size.
///
/// Inputs outside the current codec's source-block or encoding-symbol-ID
/// limits return an error before allocating the padded artifact or entering
/// the encoder. Empty artifacts round-trip through one zero-padded symbol.
pub fn encode_artifact(
    artifact_id: &str,
    artifact_type: &str,
    data: &[u8],
    repair_symbols: usize,
    symbol_size: u16,
    now_unix_ms: u64,
) -> Result<EncodedArtifact, String> {
    encode_artifact_with_codec(
        artifact_id,
        artifact_type,
        data,
        repair_symbols,
        symbol_size,
        now_unix_ms,
        FecCodec::RaptorQ2Rfc6330,
    )
}

/// Like [`encode_artifact`], selecting the explicit RaptorQ codec generation.
///
/// All production writes are strictly converged onto [`FecCodec::RaptorQ2Rfc6330`];
/// passing [`FecCodec::RaptorQ1_8_1`] fails closed so legacy 1.8.1 sidecars can
/// never be emitted by production writers.
pub fn encode_artifact_with_codec(
    artifact_id: &str,
    artifact_type: &str,
    data: &[u8],
    repair_symbols: usize,
    symbol_size: u16,
    now_unix_ms: u64,
    codec: FecCodec,
) -> Result<EncodedArtifact, String> {
    codec.ensure_encode_supported()?;
    let parameters = encoding_parameters(data.len(), repair_symbols, symbol_size)?;
    let mut padded = Vec::new();
    padded
        .try_reserve_exact(parameters.padded_len)
        .map_err(|err| format!("allocate padded artifact: {err}"))?;
    padded.extend_from_slice(data);
    padded.resize(parameters.padded_len, 0);

    let encoder = Encoder::new(&padded, parameters.oti);
    let packets = encoder.get_encoded_packets(parameters.repairs_per_block);
    build_encoded_artifact(
        artifact_id,
        artifact_type,
        data,
        &parameters,
        packets,
        Some(codec.as_str().to_string()),
        now_unix_ms,
    )
}

fn build_encoded_artifact(
    artifact_id: &str,
    artifact_type: &str,
    data: &[u8],
    parameters: &EncodingParameters,
    packets: Vec<EncodingPacket>,
    codec_id: Option<String>,
    now_unix_ms: u64,
) -> Result<EncodedArtifact, String> {
    let expected_packets =
        u64::from(parameters.source_symbols) + u64::from(parameters.total_repair_symbols);
    if u64::try_from(packets.len()).ok() != Some(expected_packets) {
        return Err("RaptorQ returned an unexpected source or repair symbol count".to_string());
    }

    let mut symbol_hashes = Vec::with_capacity(packets.len());
    for packet in &packets {
        symbol_hashes.push(sha256_hex(&packet.serialize()));
    }

    Ok(EncodedArtifact {
        envelope: FecEnvelope {
            schema_version: ENVELOPE_SCHEMA_VERSION.to_string(),
            artifact_id: artifact_id.to_string(),
            artifact_type: artifact_type.to_string(),
            source_hash: sha256_hex(data),
            codec_id,
            generation: None,
            chunked: None,
            padding: parameters.padding,
            symbol_size: parameters.oti.symbol_size(),
            oti: parameters.oti.serialize(),
            raptorq: RaptorQSection {
                k: parameters.source_symbols,
                repair_symbols: parameters.total_repair_symbols,
                overhead_ratio: f64::from(parameters.total_repair_symbols)
                    / f64::from(parameters.source_symbols),
                symbol_hashes,
            },
            scrub: ScrubStatus {
                last_ok_unix_ms: now_unix_ms,
                status: "ok".to_string(),
            },
            decode_proofs: Vec::new(),
        },
        symbols: packets,
    })
}

/// Test/migration fixture helper that synthesizes a legacy `raptorq 1.8.1`
/// encoded artifact.
///
/// Strictly gated behind `feature = "legacy-raptorq-v1-fixtures"` so
/// `raptorq_v1::Encoder` is never compiled into production binaries.
#[cfg(feature = "legacy-raptorq-v1-fixtures")]
pub fn encode_legacy_v1_fixture(
    artifact_id: &str,
    artifact_type: &str,
    data: &[u8],
    repair_symbols: usize,
    symbol_size: u16,
    now_unix_ms: u64,
) -> Result<EncodedArtifact, String> {
    let parameters = encoding_parameters(data.len(), repair_symbols, symbol_size)?;
    let mut padded = Vec::new();
    padded
        .try_reserve_exact(parameters.padded_len)
        .map_err(|err| format!("allocate padded artifact: {err}"))?;
    padded.extend_from_slice(data);
    padded.resize(parameters.padded_len, 0);

    let oti_v1 =
        raptorq_v1::ObjectTransmissionInformation::deserialize(&parameters.oti.serialize());
    let encoder = raptorq_v1::Encoder::new(&padded, oti_v1);
    let packets: Vec<EncodingPacket> = encoder
        .get_encoded_packets(parameters.repairs_per_block)
        .into_iter()
        .map(|pkt| EncodingPacket::deserialize(&pkt.serialize()))
        .collect();
    build_encoded_artifact(
        artifact_id,
        artifact_type,
        data,
        &parameters,
        packets,
        Some(CODEC_ID_RAPTORQ_1_8_1.to_string()),
        now_unix_ms,
    )
}

/// Write an unversioned legacy `raptorq 1.8.1` sidecar pair for cross-version
/// compatibility and migration drills. When `omit_codec_id` is `true`, the
/// envelope omits `"codec_id"` to reproduce historical pre-`codec_id` v1 sidecars.
#[cfg(feature = "legacy-raptorq-v1-fixtures")]
pub fn write_legacy_v1_sidecar_fixture(
    artifact_path: impl AsRef<std::path::Path>,
    artifact_type: &str,
    repair_symbols: usize,
    symbol_size: u16,
    omit_codec_id: bool,
    now_unix_ms: u64,
) -> Result<(FecEnvelope, std::path::PathBuf, std::path::PathBuf), String> {
    let path = artifact_path.as_ref();
    let _guard = ArtifactGenerationGuard::acquire(path)?;
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let data = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let mut encoded = encode_legacy_v1_fixture(
        path.to_str().unwrap_or("artifact"),
        artifact_type,
        &data,
        repair_symbols,
        symbol_size,
        now_unix_ms,
    )?;
    if omit_codec_id {
        encoded.envelope.codec_id = None;
    }
    if let Some(parent) = envelope_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let envelope_json = envelope_to_json(&encoded.envelope);
    let symbols_bytes = serialize_symbol_stream(&encoded.symbols);
    write_sidecar_file_atomically(&symbols_path, &symbols_bytes)?;
    write_sidecar_file_atomically(&envelope_path, envelope_json.as_bytes())?;
    Ok((encoded.envelope, envelope_path, symbols_path))
}

/// Write an HMAC-authenticated generation-bound legacy `raptorq 1.8.1` sidecar
/// fixture for recovery and migration drills.
#[cfg(feature = "legacy-raptorq-v1-fixtures")]
pub fn write_legacy_v1_generation_bound_sidecar_fixture(
    artifact_path: impl AsRef<std::path::Path>,
    artifact_type: &str,
    repair_symbols: usize,
    symbol_size: u16,
    omit_codec_id: bool,
    auth_key: &[u8],
    now_unix_ms: u64,
) -> Result<
    (
        GenerationRecord,
        FecEnvelope,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ),
    String,
> {
    if auth_key.len() < 32 {
        return Err("generation auth key must be at least 32 bytes".to_string());
    }
    let path = artifact_path.as_ref();
    authenticated_artifact_basename(path)?;
    let guard = ArtifactGenerationGuard::acquire(path)?;
    let data = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let primary_len = data.len() as u64;
    let primary_sha256 = sha256_hex(&data);
    let mut record = guard.commit_primary_generation(
        &primary_sha256,
        primary_len,
        true,
        auth_key,
        now_unix_ms,
    )?;
    let mut encoded = encode_legacy_v1_fixture(
        path.to_str().unwrap_or("artifact"),
        artifact_type,
        &data,
        repair_symbols,
        symbol_size,
        now_unix_ms,
    )?;
    if omit_codec_id {
        encoded.envelope.codec_id = None;
    }
    let mut binding = SidecarGenerationBinding {
        generation_id: record.generation_id.clone(),
        generation_seq: record.generation_seq,
        primary_len,
        auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
        auth_mac: String::new(),
    };
    binding.auth_mac = compute_envelope_generation_mac(&encoded.envelope, &binding, auth_key);
    encoded.envelope.generation = Some(binding);

    let (envelope_path, symbols_path) = sidecar_paths(path);
    if let Some(parent) = envelope_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let envelope_json = envelope_to_json(&encoded.envelope);
    let symbols_bytes = serialize_symbol_stream(&encoded.symbols);
    let envelope_sha256 = envelope_immutable_sha256(&encoded.envelope);
    let symbols_sha256 = sha256_hex(&symbols_bytes);
    write_sidecar_file_atomically(&symbols_path, &symbols_bytes)?;
    write_sidecar_file_atomically(&envelope_path, envelope_json.as_bytes())?;

    record.sidecar_generation_id = Some(record.generation_id.clone());
    record.sidecar_envelope_sha256 = Some(envelope_sha256);
    record.sidecar_symbols_sha256 = Some(symbols_sha256);
    record.codec_id = if omit_codec_id {
        None
    } else {
        Some(CODEC_ID_RAPTORQ_1_8_1.to_string())
    };
    record.auth_mac = compute_generation_record_mac(&record, auth_key);
    let gen_path = generation_path(path);
    let record_bytes = serde_json::to_vec_pretty(&record)
        .map_err(|err| format!("serialize generation record: {err}"))?;
    write_sidecar_file_atomically(&gen_path, &record_bytes)?;
    Ok((
        record,
        encoded.envelope,
        gen_path,
        envelope_path,
        symbols_path,
    ))
}

/// SCRUB (§9 output 2): every retained symbol is hash-checked against the
/// envelope, and the source is re-decoded and re-hashed.
///
/// `Clean` means every expected packet hash is present, no supplied packet
/// fails its hash check, and the reconstructed source passes its source hash
/// when present. `Recovered` means missing or damaged packets were bypassed
/// using intact packets; the caller persists the recovered source and proof.
/// `Failed` means invalid metadata, insufficient intact packets, or a source
/// hash mismatch prevented verified recovery.
#[derive(Debug)]
pub enum ScrubOutcome {
    Clean,
    Recovered { source: Vec<u8>, proof: DecodeProof },
    Failed { reason: String },
}

struct VerifiedDecode {
    source: Vec<u8>,
    source_hash: String,
    missing: usize,
    damaged: usize,
}

fn decode_verified_symbols(
    envelope: &FecEnvelope,
    symbols: &[EncodingPacket],
) -> Result<VerifiedDecode, String> {
    if envelope.schema_version != ENVELOPE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported FEC envelope schema {}",
            envelope.schema_version
        ));
    }
    if envelope.chunked.is_some() {
        return Err(format!(
            "invalid FEC envelope: v1 schema '{}' must not contain chunked layout metadata",
            envelope.schema_version
        ));
    }
    let codec = validate_codec_id(envelope.codec_id.as_deref())?;
    let parsed_oti = OtiParameters::from_bytes(&envelope.oti)?;
    let oti = ObjectTransmissionInformation::deserialize(&envelope.oti);
    let symbol_size = usize::from(parsed_oti.symbol_size);
    let source_blocks = u64::from(parsed_oti.source_blocks);
    let source_symbols = parsed_oti.transfer_length.div_ceil(symbol_size as u64);
    if source_symbols * symbol_size as u64 > isize::MAX as u64 {
        return Err("decoded artifact exceeds the platform allocation limit".to_string());
    }
    let transfer_length = usize::try_from(parsed_oti.transfer_length)
        .map_err(|_| "decoded artifact length exceeds this platform".to_string())?;
    if u64::from(envelope.padding) > parsed_oti.transfer_length {
        return Err("invalid envelope padding: exceeds the transfer length".to_string());
    }
    let padding = usize::try_from(envelope.padding)
        .map_err(|_| "envelope padding exceeds this platform".to_string())?;
    let minimum_packets = usize::try_from(source_symbols)
        .map_err(|_| "source symbol count exceeds this platform".to_string())?;

    // OTI describes the actual layout. Older envelopes can record the
    // requested packet size or incorrect multi-block counters instead.
    let expected: std::collections::HashSet<&str> = envelope
        .raptorq
        .symbol_hashes
        .iter()
        .map(String::as_str)
        .collect();
    let mut present = std::collections::HashSet::new();
    let mut intact = Vec::new();
    let mut damaged = 0_usize;
    for packet in symbols {
        let digest = sha256_hex(&packet.serialize());
        let Some(&expected_hash) = expected.get(digest.as_str()) else {
            damaged += 1;
            continue;
        };
        // Hash failures are erasures, including damaged packet headers.
        // A known packet that contradicts OTI makes the envelope invalid.
        if packet.data().len() != symbol_size {
            return Err("hash-verified packet length does not match OTI symbol size".to_string());
        }
        if u64::from(packet.payload_id().source_block_number()) >= source_blocks {
            return Err("hash-verified packet source block is outside the OTI layout".to_string());
        }
        if present.insert(expected_hash) {
            intact.push(packet);
        }
    }
    let missing = expected.len().saturating_sub(present.len());
    let undecodable = || {
        format!("undecodable: not enough intact symbols; {missing} missing, {damaged} hash-damaged")
    };
    if intact.len() < minimum_packets {
        return Err(undecodable());
    }

    let mut reconstructed = None;
    match codec {
        FecCodec::RaptorQ2Rfc6330 => {
            let mut decoder = raptorq::Decoder::new(oti);
            for packet in intact {
                if let Some(source) = decoder.decode(packet.clone()) {
                    reconstructed = Some(source);
                    break;
                }
            }
        }
        FecCodec::RaptorQ1_8_1 => {
            #[cfg(feature = "legacy-raptorq-v1")]
            {
                let oti_v1 = raptorq_v1::ObjectTransmissionInformation::deserialize(&envelope.oti);
                let mut decoder = raptorq_v1::Decoder::new(oti_v1);
                for packet in intact {
                    let pkt_v1 = raptorq_v1::EncodingPacket::deserialize(&packet.serialize());
                    if let Some(source) = decoder.decode(pkt_v1) {
                        reconstructed = Some(source);
                        break;
                    }
                }
            }
            #[cfg(not(feature = "legacy-raptorq-v1"))]
            {
                return Err(FecCodec::RaptorQ1_8_1
                    .ensure_decode_supported()
                    .expect_err("legacy-raptorq-v1 is disabled"));
            }
        }
    }
    let Some(mut source) = reconstructed else {
        return Err(undecodable());
    };
    if source.len() != transfer_length {
        return Err("decoded source length does not match OTI transfer length".to_string());
    }
    let source_len = source
        .len()
        .checked_sub(padding)
        .ok_or_else(|| "invalid envelope padding: exceeds the decoded source".to_string())?;
    source.truncate(source_len);
    let source_hash = sha256_hex(&source);
    // Legacy envelopes without a whole-source hash still require every
    // packet admitted to the decoder to match its recorded packet hash.
    if !envelope.source_hash.is_empty() && source_hash != envelope.source_hash {
        return Err(format!(
            "recovered source hash {source_hash} does not match envelope.source_hash {}",
            envelope.source_hash
        ));
    }

    Ok(VerifiedDecode {
        source,
        source_hash,
        missing,
        damaged,
    })
}

pub fn scrub(envelope: &FecEnvelope, symbols: &[EncodingPacket], now_unix_ms: u64) -> ScrubOutcome {
    let decoded = match decode_verified_symbols(envelope, symbols) {
        Ok(decoded) => decoded,
        Err(reason) => return ScrubOutcome::Failed { reason },
    };
    scrub_decoded(envelope, decoded, now_unix_ms)
}

fn scrub_decoded(
    envelope: &FecEnvelope,
    decoded: VerifiedDecode,
    now_unix_ms: u64,
) -> ScrubOutcome {
    if decoded.damaged == 0 && decoded.missing == 0 {
        ScrubOutcome::Clean
    } else {
        let reason = format!(
            "scrub repaired artifact: {} missing intact, {} hash-damaged symbols",
            decoded.missing, decoded.damaged
        );
        let proof = DecodeProof {
            ts_unix_ms: now_unix_ms,
            proof_hash: decoded.source_hash,
            reason,
            recovered_blocks: envelope.raptorq.k,
        };
        ScrubOutcome::Recovered {
            source: decoded.source,
            proof,
        }
    }
}

/// DECODE PROOF (§9 output 3): recover the source using only hash-verified
/// packets, verify it against the envelope, and return the source with a
/// proof ready to append to envelope.decode_proofs before re-persisting it.
pub fn decode_artifact(
    envelope: &FecEnvelope,
    symbols: &[EncodingPacket],
    reason: &str,
    now_unix_ms: u64,
) -> Result<(Vec<u8>, DecodeProof), String> {
    let decoded = decode_verified_symbols(envelope, symbols)?;
    let proof = DecodeProof {
        ts_unix_ms: now_unix_ms,
        reason: reason.to_string(),
        recovered_blocks: envelope.raptorq.k,
        proof_hash: decoded.source_hash,
    };
    Ok((decoded.source, proof))
}

/// Serialize an envelope to the canonical pretty JSON form.
pub fn envelope_to_json(envelope: &FecEnvelope) -> String {
    serde_json::to_string_pretty(envelope).unwrap_or_else(|_| "{}".to_string())
}

/// Parse a canonical envelope JSON.
pub fn envelope_from_json(json: &str) -> Result<FecEnvelope, String> {
    serde_json::from_str(json).map_err(|err| format!("envelope parse: {err}"))
}

/// Serialize one symbol to its on-disk/wire bytes, so artifact classes never
/// touch the `raptorq` types for persistence.
pub fn serialize_symbol(packet: &EncodingPacket) -> Vec<u8> {
    packet.serialize()
}

/// Inverse of [`serialize_symbol`].
pub fn deserialize_symbol(bytes: &[u8]) -> Result<EncodingPacket, String> {
    if bytes.len() < 4 {
        return Err("truncated symbol: cannot read the four-byte payload ID".to_string());
    }
    Ok(raptorq::EncodingPacket::deserialize(bytes))
}

/// Serialize a collection of encoding packets into a self-delimited byte stream.
pub fn serialize_symbol_stream(packets: &[EncodingPacket]) -> Vec<u8> {
    let mut out = Vec::new();
    let count = u32::try_from(packets.len()).unwrap_or(0);
    out.extend_from_slice(&count.to_le_bytes());
    for packet in packets {
        let bytes = packet.serialize();
        let len = u32::try_from(bytes.len()).unwrap_or(0);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&bytes);
    }
    out
}

/// Deserialize a collection of encoding packets from a self-delimited byte stream.
pub fn deserialize_symbol_stream(mut bytes: &[u8]) -> Result<Vec<EncodingPacket>, String> {
    if bytes.len() < 4 {
        return Err("truncated symbol stream: cannot read count header".to_string());
    }
    let count = u32::from_le_bytes(bytes[..4].try_into().map_err(|e| format!("{e}"))?) as usize;
    bytes = &bytes[4..];
    // Each entry needs a four-byte length and a four-byte payload ID.
    // Check the claimed count before allocating from an untrusted header.
    if count > bytes.len() / 8 {
        return Err("invalid symbol stream count: not enough bytes for packet headers".to_string());
    }
    let mut packets = Vec::new();
    packets
        .try_reserve_exact(count)
        .map_err(|err| format!("allocate symbol stream: {err}"))?;
    for idx in 0..count {
        if bytes.len() < 4 {
            return Err(format!("truncated symbol stream at entry {idx}"));
        }
        let len = u32::from_le_bytes(bytes[..4].try_into().map_err(|e| format!("{e}"))?) as usize;
        bytes = &bytes[4..];
        if bytes.len() < len {
            return Err(format!(
                "truncated symbol data for entry {idx} (need {len}, have {})",
                bytes.len()
            ));
        }
        let packet_bytes = &bytes[..len];
        bytes = &bytes[len..];
        packets.push(
            deserialize_symbol(packet_bytes)
                .map_err(|err| format!("invalid symbol stream entry {idx}: {err}"))?,
        );
    }
    if !bytes.is_empty() {
        return Err("trailing bytes after symbol stream".to_string());
    }
    Ok(packets)
}

/// Sidecar file paths for an artifact.
pub fn sidecar_paths(
    artifact_path: impl AsRef<std::path::Path>,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let p = artifact_path.as_ref();
    let envelope = append_path_suffix(p, ".envelope.json");
    let symbols = append_path_suffix(p, ".symbols");
    (envelope, symbols)
}

fn append_path_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

/// Path of the authenticated primary generation pointer for an artifact.
pub fn generation_path(artifact_path: impl AsRef<std::path::Path>) -> std::path::PathBuf {
    append_path_suffix(artifact_path.as_ref(), ".generation.json")
}

/// Path of the directory-local generation HMAC key (`0o600`).
pub fn generation_auth_key_path(dir: impl AsRef<std::path::Path>) -> std::path::PathBuf {
    dir.as_ref().join(".frankenredis-fec.key")
}

/// True when any active sidecar or generation record exists for `artifact_path`.
#[must_use]
pub fn has_sidecar_or_generation(artifact_path: impl AsRef<std::path::Path>) -> bool {
    let path = artifact_path.as_ref();
    let (env, sym) = sidecar_paths(path);
    let gen_p = generation_path(path);
    std::fs::symlink_metadata(&env).is_ok()
        || std::fs::symlink_metadata(&sym).is_ok()
        || std::fs::symlink_metadata(&gen_p).is_ok()
}

fn artifact_parent_dir(path: &std::path::Path) -> &std::path::Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
}

fn resolve_generation_auth_key_path(dir: &std::path::Path) -> std::path::PathBuf {
    if let Some(override_path) = std::env::var_os("FRANKENREDIS_FEC_AUTH_KEY_FILE")
        && !override_path.is_empty()
    {
        return std::path::PathBuf::from(override_path);
    }
    generation_auth_key_path(dir)
}

fn generate_random_32_bytes(seed_context: &str) -> [u8; 32] {
    use std::io::Read;

    static ENTROPY_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut os_buf = [0_u8; 32];
    let got_os = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut os_buf))
        .is_ok();
    let mut hasher = Sha256::new();
    hasher.update(b"frankenredis-fec-key-v1:");
    if got_os {
        hasher.update(os_buf);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        ENTROPY_COUNTER
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_le_bytes(),
    );
    hasher.update(seed_context.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Load an existing generation HMAC key from `dir` without creating one.
pub fn load_existing_generation_auth_key(
    dir: impl AsRef<std::path::Path>,
) -> Result<Vec<u8>, String> {
    let key_path = resolve_generation_auth_key_path(dir.as_ref());
    let meta = std::fs::symlink_metadata(&key_path)
        .map_err(|err| format!("stat generation auth key {}: {err}", key_path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "generation auth key {} is a symlink; refusing to read",
            key_path.display()
        ));
    }
    let bytes = fr_config::SensitiveFile::Key
        .read(&key_path)
        .map_err(|err| format!("read generation auth key {}: {err}", key_path.display()))?;
    if bytes.len() < 32 {
        return Err(format!(
            "generation auth key {} is too short ({} bytes, need >= 32)",
            key_path.display(),
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Load the generation HMAC key for `dir`, atomically provisioning a `0o600`
/// 32-byte key on first use.
pub fn load_or_create_generation_auth_key(
    dir: impl AsRef<std::path::Path>,
) -> Result<Vec<u8>, String> {
    use std::io::Write;

    let dir = dir.as_ref();
    let key_path = resolve_generation_auth_key_path(dir);
    if let Ok(meta) = std::fs::symlink_metadata(&key_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "generation auth key {} is a symlink; refusing to use",
                key_path.display()
            ));
        }
        return load_existing_generation_auth_key(dir);
    }

    if let Some(parent) = key_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let key = generate_random_32_bytes(&key_path.to_string_lossy());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&key_path) {
        Ok(mut file) => {
            file.write_all(&key)
                .and_then(|()| file.sync_all())
                .map_err(|err| {
                    format!(
                        "write and sync generation auth key {}: {err}",
                        key_path.display()
                    )
                })?;
            drop(file);
            #[cfg(unix)]
            sync_recovery_directory(artifact_parent_dir(&key_path))?;
            Ok(key.to_vec())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            load_existing_generation_auth_key(dir)
        }
        Err(err) => Err(format!(
            "create generation auth key {}: {err}",
            key_path.display()
        )),
    }
}

fn generation_record_mac_payload(record: &GenerationRecord) -> String {
    format!(
        "frankenredis-fec-generation-record/v1\n\
         schema={}\n\
         artifact_id={}\n\
         generation_id={}\n\
         generation_seq={}\n\
         primary_sha256={}\n\
         primary_len={}\n\
         fec_enabled={}\n\
         sidecar_generation_id={}\n\
         sidecar_envelope_sha256={}\n\
         sidecar_symbols_sha256={}\n\
         codec_id={}\n\
         updated_unix_ms={}\n\
         auth_scheme={}",
        record.schema_version,
        record.artifact_id,
        record.generation_id,
        record.generation_seq,
        record.primary_sha256,
        record.primary_len,
        record.fec_enabled,
        record.sidecar_generation_id.as_deref().unwrap_or(""),
        record.sidecar_envelope_sha256.as_deref().unwrap_or(""),
        record.sidecar_symbols_sha256.as_deref().unwrap_or(""),
        record.codec_id.as_deref().unwrap_or(""),
        record.updated_unix_ms,
        record.auth_scheme,
    )
}

fn compute_generation_record_mac(record: &GenerationRecord, auth_key: &[u8]) -> String {
    hmac_sha256_hex(auth_key, generation_record_mac_payload(record).as_bytes())
}

fn verify_generation_record_mac(record: &GenerationRecord, auth_key: &[u8]) -> Result<(), String> {
    if record.schema_version != GENERATION_SCHEMA_VERSION {
        return Err(format!(
            "unsupported generation record schema '{}'",
            record.schema_version
        ));
    }
    if record.auth_scheme != GENERATION_AUTH_SCHEME_HMAC_SHA256 {
        return Err(format!(
            "unsupported generation auth scheme '{}'",
            record.auth_scheme
        ));
    }
    let expected = compute_generation_record_mac(record, auth_key);
    if !constant_time_eq(record.auth_mac.as_bytes(), expected.as_bytes()) {
        return Err(format!(
            "generation record authentication failed for {} (generation_id={})",
            record.artifact_id, record.generation_id
        ));
    }
    Ok(())
}

fn authenticated_artifact_basename(path: &std::path::Path) -> Result<&str, String> {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| {
            format!(
                "authenticated artifact {} requires an unambiguous UTF-8 basename",
                path.display()
            )
        })
}

fn verify_generation_target(
    path: &std::path::Path,
    record: &GenerationRecord,
) -> Result<(), String> {
    let expected = authenticated_artifact_basename(path)?;
    let recorded = authenticated_artifact_basename(std::path::Path::new(&record.artifact_id))?;
    if recorded != expected {
        return Err(format!(
            "authenticated generation for {} belongs to artifact basename {recorded:?}, not {expected:?}; refusing cross-artifact authority",
            path.display()
        ));
    }
    Ok(())
}

fn envelope_symbol_hashes_digest(envelope: &FecEnvelope) -> String {
    let mut hasher = Sha256::new();
    for h in &envelope.raptorq.symbol_hashes {
        hasher.update(h.as_bytes());
        hasher.update(b"\n");
    }
    if let Some(chunked) = &envelope.chunked {
        hasher.update(b"chunked:");
        hasher.update(chunked.chunk_size.to_le_bytes());
        hasher.update(chunked.total_source_bytes.to_le_bytes());
        for c in &chunked.chunks {
            hasher.update(c.index.to_le_bytes());
            hasher.update(c.byte_offset.to_le_bytes());
            hasher.update(c.byte_len.to_le_bytes());
            hasher.update(c.source_hash.as_bytes());
            hasher.update(c.oti);
            hasher.update(c.padding.to_le_bytes());
            hasher.update(c.symbol_stream_offset.to_le_bytes());
            hasher.update(c.symbol_stream_bytes.to_le_bytes());
        }
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Canonical SHA-256 over all immutable cryptographic/layout fields of an
/// `FecEnvelope`, excluding only operational scrub telemetry (`scrub` and
/// `decode_proofs`) so `scrub_sidecar` updates never invalidate an authentic
/// generation binding while tampering with any decode-critical field fails closed.
fn envelope_immutable_sha256(envelope: &FecEnvelope) -> String {
    let sym_digest = envelope_symbol_hashes_digest(envelope);
    let mut hasher = Sha256::new();
    hasher.update(b"frankenredis-fec-envelope-immutable/v1\n");
    hasher.update(envelope.schema_version.as_bytes());
    hasher.update(b"\n");
    hasher.update(envelope.codec_id.as_deref().unwrap_or("").as_bytes());
    hasher.update(b"\n");
    hasher.update(envelope.artifact_id.as_bytes());
    hasher.update(b"\n");
    hasher.update(envelope.artifact_type.as_bytes());
    hasher.update(b"\n");
    hasher.update(envelope.source_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(envelope.padding.to_le_bytes());
    hasher.update(envelope.symbol_size.to_le_bytes());
    hasher.update(envelope.oti);
    hasher.update(envelope.raptorq.k.to_le_bytes());
    hasher.update(envelope.raptorq.repair_symbols.to_le_bytes());
    hasher.update(sym_digest.as_bytes());
    hasher.update(b"\n");
    if let Some(binding) = &envelope.generation {
        hasher.update(binding.generation_id.as_bytes());
        hasher.update(b"\n");
        hasher.update(binding.generation_seq.to_le_bytes());
        hasher.update(binding.primary_len.to_le_bytes());
        hasher.update(binding.auth_scheme.as_bytes());
        hasher.update(b"\n");
        hasher.update(binding.auth_mac.as_bytes());
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn compute_envelope_generation_mac(
    envelope: &FecEnvelope,
    binding: &SidecarGenerationBinding,
    auth_key: &[u8],
) -> String {
    let sym_digest = envelope_symbol_hashes_digest(envelope);
    let payload = format!(
        "frankenredis-fec-envelope-generation/v1\n\
         schema={}\n\
         codec_id={}\n\
         artifact_id={}\n\
         generation_id={}\n\
         generation_seq={}\n\
         source_hash={}\n\
         primary_len={}\n\
         k={}\n\
         repair={}\n\
         symbols_digest={}\n\
         auth_scheme={}",
        envelope.schema_version,
        envelope.codec_id.as_deref().unwrap_or(""),
        envelope.artifact_id,
        binding.generation_id,
        binding.generation_seq,
        envelope.source_hash,
        binding.primary_len,
        envelope.raptorq.k,
        envelope.raptorq.repair_symbols,
        sym_digest,
        binding.auth_scheme,
    );
    hmac_sha256_hex(auth_key, payload.as_bytes())
}

fn make_generation_id(seq: u64, now_unix_ms: u64, artifact_id: &str) -> String {
    let nonce = generate_random_32_bytes(artifact_id);
    format!(
        "gen-{seq:016x}-{now_unix_ms:016x}-{}",
        hex::encode(&nonce[..8])
    )
}

/// Read `<artifact>.generation.json` if present.
pub fn read_generation_record(
    artifact_path: impl AsRef<std::path::Path>,
) -> Result<GenerationRecord, String> {
    let gen_path = generation_path(artifact_path.as_ref());
    let json = std::fs::read_to_string(&gen_path)
        .map_err(|err| format!("read generation record {}: {err}", gen_path.display()))?;
    serde_json::from_str(&json)
        .map_err(|err| format!("parse generation record {}: {err}", gen_path.display()))
}

/// Read a generation record and authenticate its schema and HMAC, including
/// records that deliberately disable FEC or have no committed sidecar yet.
///
/// This authenticates the primary generation metadata only. Recovery still
/// requires [`verify_generation_binding`] and validation of the decoded bytes;
/// callers must never treat an unauthenticated `fec_enabled` flag as policy.
///
/// The signed UTF-8 basename identifies the artifact within the auth-key trust
/// domain. Parent paths are deliberately not identity: an entire data directory
/// and its key can be relocated, and relative, absolute, or aliased parent paths
/// remain equivalent. Copying authority to a different basename is rejected,
/// including disabled-FEC records. The v1 text identity cannot unambiguously
/// represent non-UTF-8 basenames, so those require explicit migration before
/// authenticated recovery; unversioned sidecars are unaffected.
pub fn read_authenticated_generation_record(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key: &[u8],
) -> Result<GenerationRecord, String> {
    let path = artifact_path.as_ref();
    let record = read_generation_record(path)?;
    verify_generation_record_mac(&record, auth_key)?;
    verify_generation_target(path, &record)?;
    Ok(record)
}

/// Atomically advance `<artifact>.generation.json` to a new committed primary
/// generation (`sidecar_generation_id = None`), immediately invalidating any
/// older sidecars on disk.
///
/// Called both as Phase 1 before writing fresh FEC sidecars AND on FEC-disabled
/// saves when prior sidecars or generation metadata exist.
pub fn commit_primary_generation(
    artifact_path: impl AsRef<std::path::Path>,
    primary_sha256: &str,
    primary_len: u64,
    fec_enabled: bool,
    auth_key: &[u8],
    now_unix_ms: u64,
) -> Result<GenerationRecord, String> {
    ArtifactGenerationGuard::acquire(artifact_path)?.commit_primary_generation(
        primary_sha256,
        primary_len,
        fec_enabled,
        auth_key,
        now_unix_ms,
    )
}

fn commit_primary_generation_locked(
    path: &std::path::Path,
    primary_sha256: &str,
    primary_len: u64,
    fec_enabled: bool,
    auth_key: &[u8],
    now_unix_ms: u64,
) -> Result<GenerationRecord, String> {
    if auth_key.len() < 32 {
        return Err("generation auth key must be at least 32 bytes".to_string());
    }
    // Reject names that v1's signed text identity would collapse before
    // replacing any existing generation record.
    authenticated_artifact_basename(path)?;
    let gen_path = generation_path(path);
    let prev_seq = read_generation_record(path)
        .map(|r| r.generation_seq)
        .unwrap_or(0);
    let next_seq = prev_seq
        .checked_add(1)
        .ok_or_else(|| "generation sequence overflow".to_string())?;
    let artifact_id = path.to_string_lossy().into_owned();
    let generation_id = make_generation_id(next_seq, now_unix_ms, &artifact_id);
    let mut record = GenerationRecord {
        schema_version: GENERATION_SCHEMA_VERSION.to_string(),
        artifact_id,
        generation_id,
        generation_seq: next_seq,
        primary_sha256: primary_sha256.to_string(),
        primary_len,
        fec_enabled,
        sidecar_generation_id: None,
        sidecar_envelope_sha256: None,
        sidecar_symbols_sha256: None,
        codec_id: None,
        updated_unix_ms: now_unix_ms,
        auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
        auth_mac: String::new(),
    };
    record.auth_mac = compute_generation_record_mac(&record, auth_key);
    let bytes = serde_json::to_vec_pretty(&record)
        .map_err(|err| format!("serialize generation record: {err}"))?;
    write_sidecar_file_atomically(&gen_path, &bytes)?;
    Ok(record)
}

/// Validate chunked encoding options before reading or allocating.
pub fn validate_chunked_options(options: ChunkedEncodeOptions) -> Result<(), String> {
    if options.chunk_size == 0 {
        return Err("chunk_size must be >= 1".to_string());
    }
    let chunk_len = usize::try_from(options.chunk_size)
        .map_err(|_| "chunk_size exceeds platform addressable memory".to_string())?;
    encoding_parameters(chunk_len, options.repair_symbols, options.symbol_size)?;
    Ok(())
}

fn default_chunk_size(primary_len: u64, symbol_size: u16) -> Option<u64> {
    // Tiny symbols can hit the codec's source-block limit before reaching
    // the usual 16 MiB working-set budget.
    let max_source_symbols = u64::from(u8::MAX) * u64::from(MAX_SOURCE_SYMBOLS_PER_BLOCK);
    let budget = DEFAULT_CHUNK_SIZE_BYTES.min(max_source_symbols * u64::from(symbol_size));
    (primary_len > budget).then_some(budget)
}

/// Encode `artifact_path` using bounded-memory chunked streaming (`v2`),
/// writing `.envelope.json` and `.symbols` atomically. Peak RAM is O(`chunk_size`),
/// enabling artifacts larger than RaptorQ 1.8.1's 255-source-block limit (~6.86 GiB).
pub fn write_sidecar_chunked(
    artifact_path: impl AsRef<std::path::Path>,
    artifact_type: &str,
    options: ChunkedEncodeOptions,
    now_unix_ms: u64,
) -> Result<(FecEnvelope, std::path::PathBuf, std::path::PathBuf), String> {
    let _guard = ArtifactGenerationGuard::acquire(artifact_path.as_ref())?;
    write_sidecar_chunked_inner(
        artifact_path.as_ref(),
        artifact_type,
        options,
        None,
        now_unix_ms,
    )
    .map(|(env, env_path, sym_path, _, _)| (env, env_path, sym_path))
}

struct StagedChunkedSidecar {
    envelope: FecEnvelope,
    symbols_staging_path: std::path::PathBuf,
    envelope_sha256: String,
    symbols_sha256: String,
}

fn stage_chunked_sidecar_symbols_and_envelope(
    path: &std::path::Path,
    artifact_type: &str,
    options: ChunkedEncodeOptions,
    generation_ctx: Option<(&GenerationRecord, &[u8])>,
    now_unix_ms: u64,
) -> Result<StagedChunkedSidecar, String> {
    use std::io::{BufWriter, Read, Write};

    validate_chunked_options(options)?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("stat source artifact {}: {err}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "source artifact {} is a symlink; select a regular artifact path",
            path.display()
        ));
    }
    let chunk_size_usize = usize::try_from(options.chunk_size)
        .map_err(|_| "chunk_size exceeds platform addressable memory".to_string())?;
    let (envelope_path, symbols_path) = sidecar_paths(path);
    if let Some(parent) = envelope_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    static NEXT_CHUNK_SYM_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (sym_staging_path, sym_file) =
        create_sidecar_staging_file(&symbols_path, &NEXT_CHUNK_SYM_ID)?;
    let mut sym_writer = BufWriter::new(sym_file);
    sym_writer
        .write_all(V2_SYMBOL_STREAM_MAGIC)
        .map_err(|err| {
            format!(
                "write chunked symbol magic {}: {err}; staging file retained at {}",
                symbols_path.display(),
                sym_staging_path.display()
            )
        })?;
    let mut sym_offset = V2_SYMBOL_STREAM_MAGIC.len() as u64;
    let mut sym_hasher = Sha256::new();
    sym_hasher.update(V2_SYMBOL_STREAM_MAGIC);

    let mut src_file = std::fs::File::open(path)
        .map_err(|err| format!("open source artifact {}: {err}", path.display()))?;
    let mut whole_hasher = Sha256::new();
    let mut total_source_bytes = 0_u64;
    let mut chunk_buf = Vec::new();
    let mut chunk_index = 0_u32;
    let mut chunks = Vec::new();
    let mut all_symbol_hashes = Vec::new();
    let mut total_k = 0_u32;
    let mut total_repair = 0_u32;
    let mut actual_symbol_size = options.symbol_size;

    loop {
        chunk_buf.clear();
        let mut take_reader = (&mut src_file).take(options.chunk_size);
        let mut read_buf = [0_u8; 64 * 1024];
        loop {
            let remaining = chunk_size_usize.saturating_sub(chunk_buf.len());
            if remaining == 0 {
                break;
            }
            let want = remaining.min(read_buf.len());
            match take_reader.read(&mut read_buf[..want]) {
                Ok(0) => break,
                Ok(n) => chunk_buf.extend_from_slice(&read_buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(format!("read source artifact {}: {err}", path.display()));
                }
            }
        }
        if chunk_buf.is_empty() && chunk_index > 0 {
            break;
        }
        let chunk_byte_offset = total_source_bytes;
        let chunk_byte_len = chunk_buf.len() as u64;
        total_source_bytes = total_source_bytes
            .checked_add(chunk_byte_len)
            .ok_or_else(|| "total artifact bytes overflow u64".to_string())?;
        whole_hasher.update(&chunk_buf);

        let encoded_chunk = encode_artifact(
            &format!("{}#chunk-{chunk_index}", path.to_string_lossy()),
            artifact_type,
            &chunk_buf,
            options.repair_symbols,
            options.symbol_size,
            now_unix_ms,
        )?;
        actual_symbol_size = encoded_chunk.envelope.symbol_size;
        let chunk_stream = serialize_symbol_stream(&encoded_chunk.symbols);
        sym_writer.write_all(&chunk_stream).map_err(|err| {
            format!(
                "write chunk {chunk_index} symbols {}: {err}; staging file retained at {}",
                symbols_path.display(),
                sym_staging_path.display()
            )
        })?;
        sym_hasher.update(&chunk_stream);

        let chunk_stream_len = chunk_stream.len() as u64;
        let sym_hash_start = all_symbol_hashes.len();
        let sym_hash_count = encoded_chunk.envelope.raptorq.symbol_hashes.len();
        all_symbol_hashes.extend(encoded_chunk.envelope.raptorq.symbol_hashes);
        total_k = total_k
            .checked_add(encoded_chunk.envelope.raptorq.k)
            .ok_or_else(|| "chunked source symbol count overflows u32".to_string())?;
        total_repair = total_repair
            .checked_add(encoded_chunk.envelope.raptorq.repair_symbols)
            .ok_or_else(|| "chunked repair symbol count overflows u32".to_string())?;

        chunks.push(ChunkDescriptor {
            index: chunk_index,
            byte_offset: chunk_byte_offset,
            byte_len: chunk_byte_len,
            source_hash: encoded_chunk.envelope.source_hash,
            padding: encoded_chunk.envelope.padding,
            symbol_size: encoded_chunk.envelope.symbol_size,
            oti: encoded_chunk.envelope.oti,
            k: encoded_chunk.envelope.raptorq.k,
            repair_symbols: encoded_chunk.envelope.raptorq.repair_symbols,
            symbol_stream_offset: sym_offset,
            symbol_stream_bytes: chunk_stream_len,
            symbol_hash_start: sym_hash_start,
            symbol_hash_count: sym_hash_count,
        });
        sym_offset = sym_offset
            .checked_add(chunk_stream_len)
            .ok_or_else(|| "chunked symbol stream offset overflows u64".to_string())?;
        chunk_index = chunk_index
            .checked_add(1)
            .ok_or_else(|| "chunk count overflows u32".to_string())?;

        if chunk_buf.is_empty() {
            break;
        }
    }

    let sym_file = sym_writer.into_inner().map_err(|err| {
        format!(
            "flush chunked symbol file {}: {}; staging file retained at {}",
            symbols_path.display(),
            err.error(),
            sym_staging_path.display()
        )
    })?;
    sym_file.sync_all().map_err(|err| {
        format!(
            "sync chunked symbol file {}: {err}; staging file retained at {}",
            symbols_path.display(),
            sym_staging_path.display()
        )
    })?;
    drop(sym_file);

    let symbols_sha256 = format!("sha256:{}", hex::encode(sym_hasher.finalize()));
    let whole_source_hash = format!("sha256:{}", hex::encode(whole_hasher.finalize()));
    let first_padding = chunks[0].padding;
    let first_oti = chunks[0].oti;
    let mut envelope = FecEnvelope {
        schema_version: CHUNKED_ENVELOPE_SCHEMA_VERSION.to_string(),
        artifact_id: path.to_string_lossy().into_owned(),
        artifact_type: artifact_type.to_string(),
        source_hash: whole_source_hash,
        codec_id: Some(DEFAULT_CODEC_ID.to_string()),
        generation: None,
        chunked: Some(ChunkedLayout {
            chunk_size: options.chunk_size,
            total_source_bytes,
            chunks,
        }),
        padding: first_padding,
        symbol_size: actual_symbol_size,
        oti: first_oti,
        raptorq: RaptorQSection {
            k: total_k,
            repair_symbols: total_repair,
            overhead_ratio: f64::from(total_repair) / f64::from(total_k.max(1)),
            symbol_hashes: all_symbol_hashes,
        },
        scrub: ScrubStatus {
            last_ok_unix_ms: now_unix_ms,
            status: "ok".to_string(),
        },
        decode_proofs: Vec::new(),
    };

    if let Some((record, auth_key)) = generation_ctx {
        if record.primary_sha256 != envelope.source_hash || record.primary_len != total_source_bytes
        {
            return Err(format!(
                "source artifact {} changed during chunked sidecar publication",
                path.display()
            ));
        }
        let mut binding = SidecarGenerationBinding {
            generation_id: record.generation_id.clone(),
            generation_seq: record.generation_seq,
            primary_len: total_source_bytes,
            auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
            auth_mac: String::new(),
        };
        binding.auth_mac = compute_envelope_generation_mac(&envelope, &binding, auth_key);
        envelope.generation = Some(binding);
    }

    let envelope_sha256 = envelope_immutable_sha256(&envelope);
    Ok(StagedChunkedSidecar {
        envelope,
        symbols_staging_path: sym_staging_path,
        envelope_sha256,
        symbols_sha256,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidecarPairCommitStep {
    AfterPhase1Commit,
    AfterSymbolsPublish,
    AfterEnvelopePublish,
}

fn write_sidecar_chunked_inner(
    path: &std::path::Path,
    artifact_type: &str,
    options: ChunkedEncodeOptions,
    generation_ctx: Option<(&GenerationRecord, &[u8])>,
    now_unix_ms: u64,
) -> Result<
    (
        FecEnvelope,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
    ),
    String,
> {
    write_sidecar_chunked_inner_with_hook(
        path,
        artifact_type,
        options,
        generation_ctx,
        now_unix_ms,
        |_| Ok(()),
    )
}

fn write_sidecar_chunked_inner_with_hook(
    path: &std::path::Path,
    artifact_type: &str,
    options: ChunkedEncodeOptions,
    generation_ctx: Option<(&GenerationRecord, &[u8])>,
    now_unix_ms: u64,
    mut on_step: impl FnMut(SidecarPairCommitStep) -> Result<(), String>,
) -> Result<
    (
        FecEnvelope,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
    ),
    String,
> {
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let staged = stage_chunked_sidecar_symbols_and_envelope(
        path,
        artifact_type,
        options,
        generation_ctx,
        now_unix_ms,
    )?;
    let envelope_json = envelope_to_json(&staged.envelope);
    std::fs::rename(&staged.symbols_staging_path, &symbols_path).map_err(|err| {
        format!(
            "publish chunked symbols {}: {err}; staging file retained at {}",
            symbols_path.display(),
            staged.symbols_staging_path.display()
        )
    })?;
    #[cfg(unix)]
    sync_recovery_directory(artifact_parent_dir(&symbols_path))?;
    on_step(SidecarPairCommitStep::AfterSymbolsPublish)?;
    write_sidecar_file_atomically(&envelope_path, envelope_json.as_bytes())?;
    on_step(SidecarPairCommitStep::AfterEnvelopePublish)?;
    Ok((
        staged.envelope,
        envelope_path,
        symbols_path,
        staged.envelope_sha256,
        staged.symbols_sha256,
    ))
}

/// Publish an authenticated, generation-bound RaptorQ sidecar pair using
/// two-phase atomic commit via `<artifact>.generation.json`:
///
/// 1. Phase 1 commits `G_new` with `sidecar_generation_id: None`, immediately
///    invalidating any older sidecars on disk even if publication crashes mid-way.
/// 2. Sidecars (`.envelope.json` + `.symbols`) are encoded (using streaming `v2`
///    chunked mode for explicit chunk sizes and artifacts larger than the
///    default chunk budget) and atomically published.
/// 3. Phase 2 atomically updates `<artifact>.generation.json` binding both
///    sidecar hashes to `G_new` under an HMAC-SHA256 tag.
pub fn write_generation_bound_sidecar(
    artifact_path: impl AsRef<std::path::Path>,
    artifact_type: &str,
    repair_symbols: usize,
    symbol_size: u16,
    chunk_size_override: Option<u64>,
    auth_key: &[u8],
    now_unix_ms: u64,
) -> Result<
    (
        GenerationRecord,
        FecEnvelope,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ),
    String,
> {
    write_generation_bound_sidecar_with_hook(
        artifact_path.as_ref(),
        artifact_type,
        repair_symbols,
        symbol_size,
        chunk_size_override,
        auth_key,
        now_unix_ms,
        |_| Ok(()),
    )
}

#[allow(clippy::too_many_arguments)]
fn write_generation_bound_sidecar_with_hook(
    path: &std::path::Path,
    artifact_type: &str,
    repair_symbols: usize,
    symbol_size: u16,
    chunk_size_override: Option<u64>,
    auth_key: &[u8],
    now_unix_ms: u64,
    mut on_step: impl FnMut(SidecarPairCommitStep) -> Result<(), String>,
) -> Result<
    (
        GenerationRecord,
        FecEnvelope,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ),
    String,
> {
    if auth_key.len() < 32 {
        return Err("generation auth key must be at least 32 bytes".to_string());
    }
    authenticated_artifact_basename(path)?;
    let guard = ArtifactGenerationGuard::acquire(path)?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("stat source artifact {}: {err}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "source artifact {} is a symlink; select a regular artifact path",
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|err| format!("open source artifact {}: {err}", path.display()))?;
    let (primary_len, primary_sha256) = sha256_reader(file)
        .map_err(|err| format!("hash source artifact {}: {err}", path.display()))?;

    // Keep the bulk source data, encoder state and serialized packets for at
    // most one chunk live. The codec's single-object limit can be several GiB
    // above that budget.
    let chunk_size = chunk_size_override.or_else(|| default_chunk_size(primary_len, symbol_size));
    if let Some(chunk_size) = chunk_size {
        validate_chunked_options(ChunkedEncodeOptions {
            chunk_size,
            repair_symbols,
            symbol_size,
        })?;
    } else {
        encoding_parameters(
            usize::try_from(primary_len).map_err(|_| "source exceeds platform size")?,
            repair_symbols,
            symbol_size,
        )?;
    }

    // Phase 1: commit new primary generation with no sidecar bound yet.
    let mut record = guard.commit_primary_generation(
        &primary_sha256,
        primary_len,
        true,
        auth_key,
        now_unix_ms,
    )?;
    on_step(SidecarPairCommitStep::AfterPhase1Commit)?;

    let published = if let Some(chunk_size) = chunk_size {
        write_sidecar_chunked_inner_with_hook(
            path,
            artifact_type,
            ChunkedEncodeOptions {
                chunk_size,
                repair_symbols,
                symbol_size,
            },
            Some((&record, auth_key)),
            now_unix_ms,
            &mut on_step,
        )?
    } else {
        let (envelope_path, symbols_path) = sidecar_paths(path);
        let data = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let data_sha = sha256_hex(&data);
        if data_sha != primary_sha256 || data.len() as u64 != primary_len {
            return Err(format!(
                "source artifact {} changed during sidecar publication",
                path.display()
            ));
        }
        let mut encoded = encode_artifact(
            path.to_str().unwrap_or("artifact"),
            artifact_type,
            &data,
            repair_symbols,
            symbol_size,
            now_unix_ms,
        )?;
        let mut binding = SidecarGenerationBinding {
            generation_id: record.generation_id.clone(),
            generation_seq: record.generation_seq,
            primary_len,
            auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
            auth_mac: String::new(),
        };
        binding.auth_mac = compute_envelope_generation_mac(&encoded.envelope, &binding, auth_key);
        encoded.envelope.generation = Some(binding);

        if let Some(parent) = envelope_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let envelope_json = envelope_to_json(&encoded.envelope);
        let symbols_bytes = serialize_symbol_stream(&encoded.symbols);
        let envelope_sha256 = envelope_immutable_sha256(&encoded.envelope);
        let symbols_sha256 = sha256_hex(&symbols_bytes);
        write_sidecar_file_atomically(&symbols_path, &symbols_bytes)?;
        on_step(SidecarPairCommitStep::AfterSymbolsPublish)?;
        write_sidecar_file_atomically(&envelope_path, envelope_json.as_bytes())?;
        on_step(SidecarPairCommitStep::AfterEnvelopePublish)?;
        (
            encoded.envelope,
            envelope_path,
            symbols_path,
            envelope_sha256,
            symbols_sha256,
        )
    };

    let (envelope, envelope_path, symbols_path, envelope_sha256, symbols_sha256) = published;
    guard.ensure_generation_current(&record, auth_key)?;
    verify_primary_unchanged(path, &metadata, primary_len, &primary_sha256)?;
    // Phase 2: single atomic commit binding both envelope and symbols to G_new.
    record.sidecar_generation_id = Some(record.generation_id.clone());
    record.sidecar_envelope_sha256 = Some(envelope_sha256);
    record.sidecar_symbols_sha256 = Some(symbols_sha256);
    record.codec_id = Some(DEFAULT_CODEC_ID.to_string());
    record.auth_mac = compute_generation_record_mac(&record, auth_key);
    let gen_path = generation_path(path);
    let record_bytes = serde_json::to_vec_pretty(&record)
        .map_err(|err| format!("serialize generation record: {err}"))?;
    write_sidecar_file_atomically(&gen_path, &record_bytes)?;

    Ok((record, envelope, gen_path, envelope_path, symbols_path))
}

/// Strictly authenticate `<artifact>.generation.json` against the sidecar
/// envelope on disk. Refuses missing/tampered generation records, FEC-disabled
/// generations, interrupted/superseded sidecar pairs, and unsupported codecs.
pub fn verify_generation_binding(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key: &[u8],
) -> Result<VerifiedGenerationBinding, String> {
    let path = artifact_path.as_ref();
    check_active_migration_journal_for_read(path)?;
    let record = read_authenticated_generation_record(path, auth_key)?;
    if !record.fec_enabled {
        return Err(format!(
            "primary generation {} (seq={}) for {} has FEC disabled; refusing stale sidecar recovery",
            record.generation_id,
            record.generation_seq,
            path.display()
        ));
    }
    let Some(bound_gen_id) = record.sidecar_generation_id.as_deref() else {
        return Err(format!(
            "primary generation {} (seq={}) for {} has no committed sidecar (interrupted or pending sidecar update)",
            record.generation_id,
            record.generation_seq,
            path.display()
        ));
    };
    if bound_gen_id != record.generation_id {
        return Err(format!(
            "generation record mismatch for {}: primary generation {} != sidecar generation {}",
            path.display(),
            record.generation_id,
            bound_gen_id
        ));
    }
    validate_codec_id(record.codec_id.as_deref())?;
    let Some(expected_env_sha) = record.sidecar_envelope_sha256.as_deref() else {
        return Err(format!(
            "generation record {} missing sidecar_envelope_sha256",
            record.generation_id
        ));
    };
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let env_raw = std::fs::read(&envelope_path)
        .map_err(|err| format!("read envelope {}: {err}", envelope_path.display()))?;
    let env_str = std::str::from_utf8(&env_raw)
        .map_err(|err| format!("envelope {} is not UTF-8: {err}", envelope_path.display()))?;
    let envelope = envelope_from_json(env_str)?;
    let dialect = describe_envelope_dialect(&envelope)?;
    dialect.codec.ensure_decode_supported()?;
    let actual_env_sha = envelope_immutable_sha256(&envelope);
    if !constant_time_eq(actual_env_sha.as_bytes(), expected_env_sha.as_bytes()) {
        return Err(format!(
            "sidecar envelope {} digest {actual_env_sha} does not match committed generation {} ({expected_env_sha})",
            envelope_path.display(),
            record.generation_id
        ));
    }
    validate_codec_id(envelope.codec_id.as_deref())?;
    let record_codec = effective_codec_id(record.codec_id.as_deref());
    let envelope_codec = effective_codec_id(envelope.codec_id.as_deref());
    if record_codec != envelope_codec {
        return Err(format!(
            "codec_id mismatch for {}: generation record has '{record_codec}', envelope has '{envelope_codec}'",
            envelope_path.display()
        ));
    }
    let Some(binding) = envelope.generation.as_ref() else {
        return Err(format!(
            "envelope {} lacks authenticated generation binding metadata",
            envelope_path.display()
        ));
    };
    if binding.generation_id != record.generation_id
        || binding.generation_seq != record.generation_seq
        || binding.primary_len != record.primary_len
    {
        return Err(format!(
            "sidecar envelope {} belongs to generation {} (seq={}), not committed primary generation {} (seq={})",
            envelope_path.display(),
            binding.generation_id,
            binding.generation_seq,
            record.generation_id,
            record.generation_seq
        ));
    }
    if binding.auth_scheme != GENERATION_AUTH_SCHEME_HMAC_SHA256 {
        return Err(format!(
            "unsupported envelope generation auth scheme '{}'",
            binding.auth_scheme
        ));
    }
    let expected_env_mac = compute_envelope_generation_mac(&envelope, binding, auth_key);
    if !constant_time_eq(binding.auth_mac.as_bytes(), expected_env_mac.as_bytes()) {
        return Err(format!(
            "envelope generation MAC verification failed for {}",
            envelope_path.display()
        ));
    }
    if envelope.source_hash != record.primary_sha256 {
        return Err(format!(
            "envelope source_hash {} does not match committed generation primary_sha256 {}",
            envelope.source_hash, record.primary_sha256
        ));
    }

    let sym_file = std::fs::File::open(&symbols_path)
        .map_err(|err| format!("open symbols {}: {err}", symbols_path.display()))?;
    let (_, actual_sym_sha) = sha256_reader(sym_file)
        .map_err(|err| format!("hash symbols {}: {err}", symbols_path.display()))?;
    let symbols_file_intact = record
        .sidecar_symbols_sha256
        .as_deref()
        .is_some_and(|expected| constant_time_eq(actual_sym_sha.as_bytes(), expected.as_bytes()));

    Ok(VerifiedGenerationBinding {
        record,
        envelope,
        symbols_file_intact,
    })
}

/// Safely move superseded sidecar files out of active paths without deleting
/// forensic evidence. Refuses to retire an active current-generation sidecar.
pub fn retire_superseded_sidecar(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key: &[u8],
) -> Result<RetiredSidecarPaths, String> {
    let path = artifact_path.as_ref();
    let _guard = ArtifactGenerationGuard::acquire(path)?;
    let record = read_authenticated_generation_record(path, auth_key)?;

    if record.fec_enabled
        && record.sidecar_generation_id.as_deref() == Some(&record.generation_id)
        && verify_generation_binding(path, auth_key).is_ok()
    {
        return Err(format!(
            "refusing to retire active current-generation sidecar {} (generation_id={})",
            path.display(),
            record.generation_id
        ));
    }

    let (env_path, sym_path) = sidecar_paths(path);
    let move_aside =
        |src: &std::path::Path, suffix: &str| -> Result<Option<std::path::PathBuf>, String> {
            if std::fs::symlink_metadata(src).is_err() {
                return Ok(None);
            }
            for seq in 0..1024_u32 {
                let dst = append_path_suffix(
                    path,
                    &format!(".superseded.seq{}.{seq}.{suffix}", record.generation_seq),
                );
                if std::fs::symlink_metadata(&dst).is_ok() {
                    continue;
                }
                std::fs::rename(src, &dst).map_err(|err| {
                    format!(
                        "retire superseded sidecar {} -> {}: {err}",
                        src.display(),
                        dst.display()
                    )
                })?;
                return Ok(Some(dst));
            }
            Err(format!(
                "could not allocate collision-free retirement path for {}",
                src.display()
            ))
        };

    let retired_envelope = move_aside(&env_path, "envelope.json")?;
    let retired_symbols = move_aside(&sym_path, "symbols")?;
    #[cfg(unix)]
    if retired_envelope.is_some() || retired_symbols.is_some() {
        sync_recovery_directory(artifact_parent_dir(path))?;
    }
    Ok(RetiredSidecarPaths {
        retired_envelope,
        retired_symbols,
    })
}

/// Conventional path of a forensic backup from earlier recovery tools.
/// Scrubbing and recovery exports never overwrite this backup.
pub fn corrupt_backup_path(artifact_path: impl AsRef<std::path::Path>) -> std::path::PathBuf {
    append_path_suffix(artifact_path.as_ref(), ".corrupt")
}

/// Write sidecar envelope and symbols files alongside an artifact.
///
/// Each file is synced and atomically replaced without following or truncating
/// an existing destination link. The pair is not one atomic generation commit:
/// interrupted publication can leave mismatched sidecars, which verification
/// must reject. Neither sidecar is authority to replace a primary artifact.
/// Source artifact symlinks are rejected: a source link could traverse a
/// sidecar destination that publication is about to replace.
pub fn write_sidecar(
    artifact_path: impl AsRef<std::path::Path>,
    artifact_type: &str,
    repair_symbols: usize,
    symbol_size: u16,
    now_unix_ms: u64,
) -> Result<(FecEnvelope, std::path::PathBuf, std::path::PathBuf), String> {
    let path = artifact_path.as_ref();
    let _guard = ArtifactGenerationGuard::acquire(path)?;
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("stat source artifact {}: {err}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "source artifact {} is a symlink; select a regular artifact path",
            path.display()
        ));
    }
    let data_len = usize::try_from(metadata.len())
        .map_err(|_| format!("artifact {} is too large for this platform", path.display()))?;
    // Reject known unsupported sizes before reading a multi-GiB artifact.
    // encode_artifact validates the bytes again if the file changed.
    encoding_parameters(data_len, repair_symbols, symbol_size)?;
    let data = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let encoded = encode_artifact(
        path.to_str().unwrap_or("artifact"),
        artifact_type,
        &data,
        repair_symbols,
        symbol_size,
        now_unix_ms,
    )?;
    if let Some(parent) = envelope_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let envelope_json = envelope_to_json(&encoded.envelope);
    let symbols_bytes = serialize_symbol_stream(&encoded.symbols);
    write_sidecar_file_atomically(&envelope_path, envelope_json.as_bytes())?;
    write_sidecar_file_atomically(&symbols_path, &symbols_bytes)?;
    Ok((encoded.envelope, envelope_path, symbols_path))
}

fn write_sidecar_file_atomically(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    write_sidecar_file_atomically_with(path, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })
}

/// Retain failed staging files for inspection. A write or sync failure must
/// leave the previous destination intact, including every other hard link to it.
fn write_sidecar_file_atomically_with(
    path: &std::path::Path,
    write_and_sync: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), String> {
    static NEXT_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let (staging_path, mut file) = create_sidecar_staging_file(path, &NEXT_TEMP_ID)?;
    write_and_sync(&mut file).map_err(|err| {
        format!(
            "write and sync sidecar {}: {err}; staging file retained at {}",
            path.display(),
            staging_path.display()
        )
    })?;
    drop(file);
    std::fs::rename(&staging_path, path).map_err(|err| {
        format!(
            "publish sidecar {}: {err}; staging file retained at {}",
            path.display(),
            staging_path.display()
        )
    })?;
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|err| format!("sync sidecar directory {}: {err}", parent.display()))?;
    }
    Ok(())
}

fn create_sidecar_staging_file(
    path: &std::path::Path,
    next_id: &std::sync::atomic::AtomicU64,
) -> Result<(std::path::PathBuf, std::fs::File), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    for _ in 0..128 {
        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let staging_path =
            parent.join(format!(".frankenredis-fec-{}-{id}.tmp", std::process::id()));
        if staging_path.file_name() == path.file_name() {
            continue;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&staging_path) {
            Ok(file) => return Ok((staging_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "create sidecar staging file {}: {err}",
                    staging_path.display()
                ));
            }
        }
    }
    Err(format!(
        "could not create an unused sidecar staging file for {}",
        path.display()
    ))
}

/// Read sidecar envelope and symbols files for an artifact.
pub fn read_sidecar(
    artifact_path: impl AsRef<std::path::Path>,
) -> Result<(FecEnvelope, Vec<EncodingPacket>), String> {
    let path = artifact_path.as_ref();
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let envelope_json = std::fs::read_to_string(&envelope_path)
        .map_err(|err| format!("read envelope {}: {err}", envelope_path.display()))?;
    let envelope = envelope_from_json(&envelope_json)?;
    let symbols_bytes = std::fs::read(&symbols_path)
        .map_err(|err| format!("read symbols {}: {err}", symbols_path.display()))?;
    let symbols = deserialize_symbol_stream(&symbols_bytes)?;
    Ok((envelope, symbols))
}

struct StreamingDecodeStats {
    total_bytes: u64,
    source_hash: String,
    missing: usize,
    damaged: usize,
}

fn decode_chunked_sidecar_to_writer(
    envelope: &FecEnvelope,
    symbols_path: &std::path::Path,
    mut writer: impl std::io::Write,
) -> Result<StreamingDecodeStats, String> {
    use std::io::{Read, Seek, SeekFrom};

    if envelope.schema_version != CHUNKED_ENVELOPE_SCHEMA_VERSION {
        return Err(format!(
            "expected chunked schema {CHUNKED_ENVELOPE_SCHEMA_VERSION}, got {}",
            envelope.schema_version
        ));
    }
    validate_codec_id(envelope.codec_id.as_deref())?;
    let Some(layout) = envelope.chunked.as_ref() else {
        return Err("chunked v2 envelope missing chunked layout metadata".to_string());
    };
    if layout.chunk_size == 0 || layout.chunks.is_empty() {
        return Err("chunked v2 envelope has empty or zero-sized chunk layout".to_string());
    }

    let mut sym_file = std::fs::File::open(symbols_path)
        .map_err(|err| format!("open symbols {}: {err}", symbols_path.display()))?;
    let sym_file_len = sym_file
        .metadata()
        .map_err(|err| format!("stat symbols {}: {err}", symbols_path.display()))?
        .len();
    let mut magic = [0_u8; 8];
    sym_file
        .read_exact(&mut magic)
        .map_err(|err| format!("read v2 symbol header {}: {err}", symbols_path.display()))?;
    if &magic != V2_SYMBOL_STREAM_MAGIC {
        return Err(format!(
            "invalid v2 symbol stream magic in {}",
            symbols_path.display()
        ));
    }

    let mut expected_byte_offset = 0_u64;
    let mut whole_hasher = Sha256::new();
    let mut total_missing = 0_usize;
    let mut total_damaged = 0_usize;

    for (expected_idx, chunk) in layout.chunks.iter().enumerate() {
        if u32::try_from(expected_idx).ok() != Some(chunk.index) {
            return Err(format!("chunked layout index mismatch at {expected_idx}"));
        }
        if chunk.byte_offset != expected_byte_offset {
            return Err(format!(
                "non-contiguous chunk byte_offset at chunk {}: expected {expected_byte_offset}, got {}",
                chunk.index, chunk.byte_offset
            ));
        }
        expected_byte_offset = expected_byte_offset
            .checked_add(chunk.byte_len)
            .ok_or_else(|| "chunk byte_offset overflow".to_string())?;
        let hash_end = chunk
            .symbol_hash_start
            .checked_add(chunk.symbol_hash_count)
            .ok_or_else(|| "chunk symbol hash range overflow".to_string())?;
        if hash_end > envelope.raptorq.symbol_hashes.len() {
            return Err(format!(
                "chunk {} symbol hash range {hash_end} exceeds envelope symbol_hashes ({})",
                chunk.index,
                envelope.raptorq.symbol_hashes.len()
            ));
        }
        let stream_end = chunk
            .symbol_stream_offset
            .checked_add(chunk.symbol_stream_bytes)
            .ok_or_else(|| "chunk symbol stream range overflow".to_string())?;
        if chunk.symbol_stream_offset < V2_SYMBOL_STREAM_MAGIC.len() as u64
            || stream_end > sym_file_len
        {
            return Err(format!(
                "chunk {} symbol stream range {}..{} out of bounds (file len {sym_file_len})",
                chunk.index, chunk.symbol_stream_offset, stream_end
            ));
        }
        let chunk_stream_len = usize::try_from(chunk.symbol_stream_bytes)
            .map_err(|_| format!("chunk {} symbol stream exceeds platform size", chunk.index))?;
        let mut chunk_stream = vec![0_u8; chunk_stream_len];
        sym_file
            .seek(SeekFrom::Start(chunk.symbol_stream_offset))
            .and_then(|_| sym_file.read_exact(&mut chunk_stream))
            .map_err(|err| format!("read chunk {} symbols: {err}", chunk.index))?;
        let packets = deserialize_symbol_stream(&chunk_stream)
            .map_err(|err| format!("chunk {} symbol stream: {err}", chunk.index))?;

        let chunk_envelope = FecEnvelope {
            schema_version: ENVELOPE_SCHEMA_VERSION.to_string(),
            artifact_id: format!("{}#chunk-{}", envelope.artifact_id, chunk.index),
            artifact_type: envelope.artifact_type.clone(),
            source_hash: chunk.source_hash.clone(),
            codec_id: envelope.codec_id.clone(),
            generation: None,
            chunked: None,
            padding: chunk.padding,
            symbol_size: chunk.symbol_size,
            oti: chunk.oti,
            raptorq: RaptorQSection {
                k: chunk.k,
                repair_symbols: chunk.repair_symbols,
                overhead_ratio: f64::from(chunk.repair_symbols) / f64::from(chunk.k.max(1)),
                symbol_hashes: envelope.raptorq.symbol_hashes[chunk.symbol_hash_start..hash_end]
                    .to_vec(),
            },
            scrub: envelope.scrub.clone(),
            decode_proofs: Vec::new(),
        };
        let decoded = decode_verified_symbols(&chunk_envelope, &packets)
            .map_err(|err| format!("chunk {} decode failed: {err}", chunk.index))?;
        if decoded.source.len() as u64 != chunk.byte_len {
            return Err(format!(
                "chunk {} decoded length {} != expected {}",
                chunk.index,
                decoded.source.len(),
                chunk.byte_len
            ));
        }
        writer
            .write_all(&decoded.source)
            .map_err(|err| format!("write decoded chunk {}: {err}", chunk.index))?;
        whole_hasher.update(&decoded.source);
        total_missing = total_missing.saturating_add(decoded.missing);
        total_damaged = total_damaged.saturating_add(decoded.damaged);
    }

    if expected_byte_offset != layout.total_source_bytes {
        return Err(format!(
            "chunked decoded total bytes {expected_byte_offset} != layout.total_source_bytes {}",
            layout.total_source_bytes
        ));
    }
    let whole_hash = format!("sha256:{}", hex::encode(whole_hasher.finalize()));
    if !envelope.source_hash.is_empty() && whole_hash != envelope.source_hash {
        return Err(format!(
            "chunked recovered source hash {whole_hash} does not match envelope.source_hash {}",
            envelope.source_hash
        ));
    }
    Ok(StreamingDecodeStats {
        total_bytes: expected_byte_offset,
        source_hash: whole_hash,
        missing: total_missing,
        damaged: total_damaged,
    })
}

fn decode_sidecar_paths_to_writer(
    envelope: &FecEnvelope,
    symbols_path: &std::path::Path,
    mut writer: impl std::io::Write,
) -> Result<StreamingDecodeStats, String> {
    match envelope.schema_version.as_str() {
        CHUNKED_ENVELOPE_SCHEMA_VERSION => {
            decode_chunked_sidecar_to_writer(envelope, symbols_path, writer)
        }
        ENVELOPE_SCHEMA_VERSION => {
            if envelope.chunked.is_some() {
                return Err(format!(
                    "invalid FEC envelope: v1 schema '{}' must not contain chunked layout metadata",
                    envelope.schema_version
                ));
            }
            validate_codec_id(envelope.codec_id.as_deref())?;
            let symbols_bytes = std::fs::read(symbols_path)
                .map_err(|err| format!("read symbols {}: {err}", symbols_path.display()))?;
            let symbols = deserialize_symbol_stream(&symbols_bytes)?;
            let decoded = decode_verified_symbols(envelope, &symbols)?;
            writer
                .write_all(&decoded.source)
                .map_err(|err| format!("write decoded artifact: {err}"))?;
            Ok(StreamingDecodeStats {
                total_bytes: decoded.source.len() as u64,
                source_hash: decoded.source_hash,
                missing: decoded.missing,
                damaged: decoded.damaged,
            })
        }
        other => Err(format!("unsupported FEC envelope schema '{other}'")),
    }
}

fn decode_sidecar_file_to_writer(
    artifact_path: &std::path::Path,
    envelope: &FecEnvelope,
    writer: impl std::io::Write,
) -> Result<StreamingDecodeStats, String> {
    let (_, symbols_path) = sidecar_paths(artifact_path);
    decode_sidecar_paths_to_writer(envelope, &symbols_path, writer)
}

fn read_envelope_only(artifact_path: &std::path::Path) -> Result<FecEnvelope, String> {
    let (envelope_path, _) = sidecar_paths(artifact_path);
    let envelope_json = std::fs::read_to_string(&envelope_path)
        .map_err(|err| format!("read envelope {}: {err}", envelope_path.display()))?;
    envelope_from_json(&envelope_json)
}

/// Recover a sidecar into a new, private directory for operator inspection.
///
/// The bundle contains `artifact` and `proof.json`. When an authenticated
/// `<artifact>.generation.json` matches the sidecar, `proof.json` records
/// `"primary_generation_verified": true` along with `generation_id` and
/// `generation_seq`; for unversioned or mismatched sidecars it records `false`.
/// Neither the primary nor its sidecars or existing forensic backups are modified.
pub fn recover_sidecar_to_directory(
    artifact_path: impl AsRef<std::path::Path>,
    output_directory: impl AsRef<std::path::Path>,
    now_unix_ms: u64,
) -> Result<DecodeProof, String> {
    use std::io::BufWriter;

    let path = artifact_path.as_ref();
    check_active_migration_journal_for_read(path)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "recovery source artifact {} is a symlink; select a regular artifact path",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("stat source artifact {}: {err}", path.display())),
    }
    let output = output_directory.as_ref();
    let resolved_output = resolve_new_path(output)?;
    let (envelope_path, symbols_path) = sidecar_paths(path);
    let gen_path = generation_path(path);
    for input_path in [
        path,
        envelope_path.as_path(),
        symbols_path.as_path(),
        gen_path.as_path(),
    ] {
        if resolved_output == resolve_new_path(input_path)? {
            return Err(format!(
                "recovery output {} aliases a source artifact or sidecar",
                output.display()
            ));
        }
    }

    // Use the authenticated envelope for both decodes. Looking it up separately
    // could attach a new generation's proof to bytes from an earlier envelope.
    let verified_gen = load_existing_generation_auth_key(artifact_parent_dir(path))
        .ok()
        .and_then(|key| verify_generation_binding(path, &key).ok());
    let unverified_envelope;
    let envelope = if let Some(binding) = &verified_gen {
        &binding.envelope
    } else {
        unverified_envelope = read_envelope_only(path)?;
        &unverified_envelope
    };
    let primary_generation_verified = verified_gen.is_some();
    let reason = if let Some(vg) = &verified_gen {
        format!(
            "verified-generation recovery export (generation_id={}, seq={})",
            vg.record.generation_id, vg.record.generation_seq
        )
    } else {
        "manual recovery export; primary generation has not been authenticated".to_string()
    };

    // Pre-verify full decode before creating the destination directory so an
    // invalid sidecar never creates an output bundle.
    struct SinkWriter;
    impl std::io::Write for SinkWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let preflight_stats = decode_sidecar_file_to_writer(path, envelope, SinkWriter)?;
    if let Some(binding) = &verified_gen
        && (preflight_stats.source_hash != binding.record.primary_sha256
            || preflight_stats.total_bytes != binding.record.primary_len)
    {
        return Err("decoded export does not match authenticated primary generation".to_string());
    }

    let mut directory = std::fs::DirBuilder::new();
    directory.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directory.mode(0o700);
    }
    directory
        .create(&resolved_output)
        .map_err(|err| format!("create new recovery directory {}: {err}", output.display()))?;

    let publish = || -> Result<DecodeProof, String> {
        let artifact_out_path = resolved_output.join("artifact");
        let artifact_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&artifact_out_path)
            .map_err(|err| {
                format!(
                    "create recovery file {}: {err}",
                    artifact_out_path.display()
                )
            })?;
        let mut buffered = BufWriter::new(artifact_file);
        let stats = decode_sidecar_file_to_writer(path, envelope, &mut buffered)?;
        let artifact_file = buffered
            .into_inner()
            .map_err(|err| format!("flush recovery file: {}", err.error()))?;
        artifact_file
            .sync_all()
            .map_err(|err| format!("sync recovery file {}: {err}", artifact_out_path.display()))?;
        if stats.source_hash != preflight_stats.source_hash
            || stats.total_bytes != preflight_stats.total_bytes
        {
            return Err("sidecar changed during recovery export".to_string());
        }

        let proof = DecodeProof {
            ts_unix_ms: now_unix_ms,
            reason,
            recovered_blocks: envelope.raptorq.k,
            proof_hash: stats.source_hash,
        };
        let mut receipt = serde_json::json!({
            "schema_version": "frankenredis_fec_recovery/v1",
            "source_artifact": path.to_string_lossy(),
            "artifact_filename": "artifact",
            "artifact_bytes": stats.total_bytes,
            "artifact_hash": &proof.proof_hash,
            "envelope_source_hash": &envelope.source_hash,
            "codec_id": envelope.codec_id.as_deref().unwrap_or(CODEC_ID_RAPTORQ_1_8_1),
            "primary_generation_verified": primary_generation_verified,
            "decode_proof": &proof,
        });
        if let Some(vg) = &verified_gen {
            receipt["generation_id"] = serde_json::Value::String(vg.record.generation_id.clone());
            receipt["generation_seq"] = serde_json::Value::Number(vg.record.generation_seq.into());
        }
        let receipt_bytes = serde_json::to_vec_pretty(&receipt)
            .map_err(|err| format!("serialize recovery proof: {err}"))?;
        // A proof is emitted only after the complete artifact has been synced.
        write_recovery_file(&resolved_output.join("proof.json"), &receipt_bytes)?;
        #[cfg(unix)]
        {
            sync_recovery_directory(&resolved_output)?;
            if let Some(parent) = resolved_output.parent() {
                sync_recovery_directory(parent)?;
            }
        }
        Ok(proof)
    };
    publish().map_err(|err| {
        format!(
            "{err}; incomplete recovery bundle retained at {}",
            output.display()
        )
    })
}

/// Atomically repair a damaged/corrupt primary artifact in place ONLY when its
/// sidecar is cryptographically authenticated against `<artifact>.generation.json`.
///
/// Guarantees:
/// 1. Refuses symlinks, missing primaries, unversioned sidecars, FEC-disabled
///    generations, tampered HMACs, superseded sidecars, and unsupported codecs.
/// 2. Decodes and verifies SHA-256 into an exclusive synced staging file first.
/// 3. Preserves the existing bad/corrupt/unsupported primary to a collision-free
///    forensic backup (`<artifact>.corrupt.<ts>.<seq>`) and fsyncs it before
///    touching the primary path. Never overwrites existing backups.
/// 4. Exclusively creates a `prepared` recovery receipt and syncs both it and its
///    parent directory BEFORE replacing the primary. Failure to allocate, write,
///    or sync this receipt leaves the primary unchanged.
/// 5. Atomically renames the verified replacement over `artifact_path`, syncs the
///    parent directory, then atomically promotes the receipt to `committed`.
///    A later failure reports that replacement occurred and retains the durable
///    receipt. A `prepared` receipt alone never certifies completed publication.
///
/// Directory durability barriers are performed on Unix, as for sidecar writes.
pub fn recover_sidecar_in_place(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    now_unix_ms: u64,
) -> Result<InPlaceRecoveryProof, String> {
    recover_sidecar_in_place_with_validation(artifact_path, auth_key_override, now_unix_ms, |_| {
        Ok(())
    })
}

/// As [`recover_sidecar_in_place`], with application-level validation of the
/// synced candidate before any forensic backup, replacement or proof is made.
pub fn recover_sidecar_in_place_with_validation(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    now_unix_ms: u64,
    validate: impl FnOnce(&std::path::Path) -> Result<(), String>,
) -> Result<InPlaceRecoveryProof, String> {
    recover_sidecar_in_place_with_publication_hook(
        artifact_path.as_ref(),
        auth_key_override,
        now_unix_ms,
        validate,
        |_| Ok(()),
    )
}

/// Individual I/O boundaries are injectable so failure tests exercise the real
/// decoder, generation guard, forensic backup, and receipt publication path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryPublicationStep {
    PreparedProofWrite,
    PreparedProofSync,
    #[cfg(unix)]
    PreparedDirectorySync,
    PrimaryRename,
    #[cfg(unix)]
    PrimaryDirectorySync,
    CommittedProofPublication,
}

fn recover_sidecar_in_place_with_publication_hook(
    path: &std::path::Path,
    auth_key_override: Option<&[u8]>,
    now_unix_ms: u64,
    validate: impl FnOnce(&std::path::Path) -> Result<(), String>,
    mut before_step: impl FnMut(RecoveryPublicationStep) -> std::io::Result<()>,
) -> Result<InPlaceRecoveryProof, String> {
    use std::io::{BufWriter, Read, Write};

    let guard = ArtifactGenerationGuard::acquire(path)?;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "missing primary artifact {}; refusing to resurrect missing primary in place",
                path.display()
            ));
        }
        Err(err) => return Err(format!("stat primary artifact {}: {err}", path.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "primary artifact {} is a symlink; refusing in-place recovery",
            path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "primary artifact {} is not a regular file; refusing in-place recovery",
            path.display()
        ));
    }

    let owned_key;
    let auth_key = match auth_key_override {
        Some(key) => key,
        None => {
            owned_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
            &owned_key
        }
    };
    let verified = verify_generation_binding(path, auth_key)?;
    let primary_file = std::fs::File::open(path)
        .map_err(|err| format!("open primary artifact {}: {err}", path.display()))?;
    let (original_primary_len, original_primary_hash) = sha256_reader(primary_file)
        .map_err(|err| format!("hash primary artifact {}: {err}", path.display()))?;

    // Step 1: Decode and verify into an exclusive staging file before touching anything.
    static NEXT_RECOVER_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (staging_path, staging_file) = create_sidecar_staging_file(path, &NEXT_RECOVER_ID)?;
    let mut staged_writer = BufWriter::new(staging_file);
    let stats = decode_sidecar_file_to_writer(path, &verified.envelope, &mut staged_writer)
        .map_err(|err| {
            format!(
                "in-place recovery decode failed for {}: {err}; staging file retained at {}",
                path.display(),
                staging_path.display()
            )
        })?;
    let staging_file = staged_writer
        .into_inner()
        .map_err(|err| format!("flush staged recovery {}: {}", path.display(), err.error()))?;
    staging_file
        .sync_all()
        .map_err(|err| format!("sync staged recovery {}: {err}", staging_path.display()))?;
    drop(staging_file);

    if stats.source_hash != verified.record.primary_sha256
        || stats.total_bytes != verified.record.primary_len
    {
        return Err(format!(
            "decoded recovery bytes ({}, {}B) do not match authenticated generation {} ({}, {}B); staging retained at {}",
            stats.source_hash,
            stats.total_bytes,
            verified.record.generation_id,
            verified.record.primary_sha256,
            verified.record.primary_len,
            staging_path.display()
        ));
    }

    validate(&staging_path)?;
    guard.ensure_generation_current(&verified.record, auth_key)?;
    verify_primary_unchanged(path, &meta, original_primary_len, &original_primary_hash)?;

    // Step 2: Preserve the existing bad/unsupported primary to a collision-free forensic backup.
    let mut preserved_path = None;
    let mut backup_file = None;
    for seq in 0..1024_u32 {
        let candidate = append_path_suffix(path, &format!(".corrupt.{now_unix_ms}.{seq}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                preserved_path = Some(candidate);
                backup_file = Some(f);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "create corrupt primary backup {}: {err}",
                    candidate.display()
                ));
            }
        }
    }
    let (preserved_path, mut backup_file) = match (preserved_path, backup_file) {
        (Some(p), Some(f)) => (p, f),
        _ => {
            return Err(format!(
                "could not allocate forensic backup path for {}",
                path.display()
            ));
        }
    };

    let mut existing_primary = std::fs::File::open(path).map_err(|err| {
        format!(
            "open existing primary {} for preservation: {err}",
            path.display()
        )
    })?;
    let mut corrupt_hasher = Sha256::new();
    let mut corrupt_bytes = 0_u64;
    let mut copy_buf = [0_u8; 64 * 1024];
    loop {
        let count = match existing_primary.read(&mut copy_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(format!(
                    "read existing primary {} during preservation: {err}",
                    path.display()
                ));
            }
        };
        backup_file.write_all(&copy_buf[..count]).map_err(|err| {
            format!(
                "write preserved primary backup {}: {err}",
                preserved_path.display()
            )
        })?;
        corrupt_hasher.update(&copy_buf[..count]);
        corrupt_bytes = corrupt_bytes
            .checked_add(count as u64)
            .ok_or_else(|| "corrupt primary length overflow".to_string())?;
    }
    backup_file.sync_all().map_err(|err| {
        format!(
            "sync preserved primary backup {}: {err}",
            preserved_path.display()
        )
    })?;
    drop(backup_file);
    drop(existing_primary);
    #[cfg(unix)]
    sync_recovery_directory(artifact_parent_dir(&preserved_path))?;
    let preserved_corrupt_sha256 = format!("sha256:{}", hex::encode(corrupt_hasher.finalize()));
    if corrupt_bytes != original_primary_len || preserved_corrupt_sha256 != original_primary_hash {
        return Err(format!(
            "primary artifact {} changed during preservation; refusing stale recovery; backup retained at {}",
            path.display(),
            preserved_path.display()
        ));
    }

    // Step 3: Reserve the receipt atomically, then make the prepared audit
    // durable before the primary rename. Never overwrite an existing receipt,
    // follow a symlink, or confuse an inspection error with an available path.
    let mut proof_file = None;
    for seq in 0..1024_u32 {
        let candidate =
            append_path_suffix(path, &format!(".recovery-proof.{now_unix_ms}.{seq}.json"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                proof_file = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "create prepared recovery proof {}: {err}; primary not replaced",
                    candidate.display()
                ));
            }
        }
    }
    let (proof_path, mut proof_file) = proof_file.ok_or_else(|| {
        format!(
            "could not allocate recovery proof path for {}; primary not replaced",
            path.display()
        )
    })?;

    let decode_proof = DecodeProof {
        ts_unix_ms: now_unix_ms,
        reason: format!(
            "authenticated in-place recovery (generation_id={}, seq={}, missing_symbols={}, damaged_symbols={})",
            verified.record.generation_id,
            verified.record.generation_seq,
            stats.missing,
            stats.damaged
        ),
        recovered_blocks: verified.envelope.raptorq.k,
        proof_hash: stats.source_hash.clone(),
    };
    let mut proof = InPlaceRecoveryProof {
        schema_version: IN_PLACE_RECOVERY_SCHEMA_VERSION.to_string(),
        publication_state: InPlaceRecoveryPublicationState::Prepared,
        source_artifact: path.to_string_lossy().into_owned(),
        generation_id: verified.record.generation_id.clone(),
        generation_seq: verified.record.generation_seq,
        primary_generation_verified: true,
        codec_id: verified
            .envelope
            .codec_id
            .unwrap_or_else(|| CODEC_ID_RAPTORQ_1_8_1.to_string()),
        preserved_corrupt_primary_path: preserved_path.to_string_lossy().into_owned(),
        preserved_corrupt_primary_sha256: preserved_corrupt_sha256,
        preserved_corrupt_primary_bytes: corrupt_bytes,
        recovered_primary_sha256: stats.source_hash,
        recovered_primary_bytes: stats.total_bytes,
        proof_path: proof_path.to_string_lossy().into_owned(),
        decode_proof,
    };
    let proof_bytes = serde_json::to_vec_pretty(&proof)
        .map_err(|err| format!("serialize prepared recovery proof: {err}; primary not replaced"))?;
    before_step(RecoveryPublicationStep::PreparedProofWrite)
        .and_then(|()| proof_file.write_all(&proof_bytes))
        .map_err(|err| {
            format!(
                "write prepared recovery proof {}: {err}; primary not replaced",
                proof_path.display()
            )
        })?;
    before_step(RecoveryPublicationStep::PreparedProofSync)
        .and_then(|()| proof_file.sync_all())
        .map_err(|err| {
            format!(
                "sync prepared recovery proof {}: {err}; primary not replaced",
                proof_path.display()
            )
        })?;
    drop(proof_file);
    #[cfg(unix)]
    before_step(RecoveryPublicationStep::PreparedDirectorySync)
        .and_then(|()| std::fs::File::open(artifact_parent_dir(&proof_path))?.sync_all())
        .map_err(|err| {
            format!(
                "sync prepared recovery proof directory {}: {err}; primary not replaced",
                artifact_parent_dir(&proof_path).display()
            )
        })?;

    // Step 4: Only a durable prepared receipt authorizes replacement. The
    // generation and primary checks remain immediately before the rename.
    guard.ensure_generation_current(&verified.record, auth_key)?;
    verify_primary_unchanged(path, &meta, original_primary_len, &original_primary_hash)?;
    before_step(RecoveryPublicationStep::PrimaryRename)
        .and_then(|()| std::fs::rename(&staging_path, path))
        .map_err(|err| {
            format!(
                "atomic replace primary {}: {err}; primary not replaced; staging retained at {}, corrupt backup at {}, prepared recovery proof at {}",
                path.display(),
                staging_path.display(),
                preserved_path.display(),
                proof_path.display()
            )
        })?;
    #[cfg(unix)]
    before_step(RecoveryPublicationStep::PrimaryDirectorySync)
        .and_then(|()| std::fs::File::open(artifact_parent_dir(path))?.sync_all())
        .map_err(|err| {
            format!(
                "primary {} was replaced but directory durability is unconfirmed: {err}; prepared recovery proof at {}; inspect the primary and authenticated generation before retrying",
                path.display(),
                proof_path.display()
            )
        })?;

    // Step 5: A failed promotion leaves the prepared receipt (or, if only its
    // final directory sync failed, the committed successor) as durable evidence.
    // Never truncate the prepared record while trying to mark it committed.
    proof.publication_state = InPlaceRecoveryPublicationState::Committed;
    let finish_proof = (|| -> Result<(), String> {
        let proof_bytes = serde_json::to_vec_pretty(&proof)
            .map_err(|err| format!("serialize committed recovery proof: {err}"))?;
        before_step(RecoveryPublicationStep::CommittedProofPublication)
            .map_err(|err| format!("publish committed recovery proof: {err}"))?;
        write_sidecar_file_atomically(&proof_path, &proof_bytes)
    })();
    finish_proof.map_err(|err| {
        format!(
            "primary {} replacement completed; recovery receipt finalization failed: {err}; receipt retained at {} with prepared or committed state",
            path.display(),
            proof_path.display()
        )
    })?;
    Ok(proof)
}

/// Detect out-of-band replacements as well as in-place writes. Participating
/// writers are excluded by the generation guard; these checks also refuse an
/// observed operator edit instead of replacing it with the decoded snapshot.
fn verify_primary_unchanged(
    path: &std::path::Path,
    expected_metadata: &std::fs::Metadata,
    expected_len: u64,
    expected_hash: &str,
) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("inspect primary before recovery {}: {err}", path.display()))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(format!(
            "primary artifact {} changed during recovery",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != expected_metadata.dev() || metadata.ino() != expected_metadata.ino() {
            return Err(format!(
                "primary artifact {} was replaced during recovery",
                path.display()
            ));
        }
    }
    if metadata.len() != expected_metadata.len()
        || metadata.modified().ok() != expected_metadata.modified().ok()
    {
        return Err(format!(
            "primary artifact {} changed during recovery",
            path.display()
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|err| format!("open primary before recovery {}: {err}", path.display()))?;
    let (len, hash) = sha256_reader(file)
        .map_err(|err| format!("hash primary before recovery {}: {err}", path.display()))?;
    if len != expected_len || hash != expected_hash {
        return Err(format!(
            "primary artifact {} changed during recovery",
            path.display()
        ));
    }
    Ok(())
}

fn resolve_new_path(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    let name = path
        .file_name()
        .ok_or_else(|| format!("path {} must name a file or new directory", path.display()))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let parent = std::fs::canonicalize(parent)
        .map_err(|err| format!("resolve parent of {}: {err}", path.display()))?;
    Ok(parent.join(name))
}

fn write_recovery_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|err| format!("create recovery file {}: {err}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("write and sync recovery file {}: {err}", path.display()))
}

#[cfg(unix)]
fn sync_recovery_directory(path: &std::path::Path) -> Result<(), String> {
    std::fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|err| format!("sync recovery directory {}: {err}", path.display()))
}

struct PrimaryStreamComparer {
    primary: std::fs::File,
    buf: Vec<u8>,
    matched: bool,
    io_error: Option<String>,
}

impl PrimaryStreamComparer {
    fn new(path: &std::path::Path) -> Result<Self, String> {
        let primary = std::fs::File::open(path)
            .map_err(|err| format!("read primary artifact {}: {err}", path.display()))?;
        let meta = primary
            .metadata()
            .map_err(|err| format!("read primary artifact {}: {err}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "read primary artifact {}: not a regular file",
                path.display()
            ));
        }
        Ok(Self {
            primary,
            buf: Vec::new(),
            matched: true,
            io_error: None,
        })
    }

    fn finish(mut self) -> Result<bool, String> {
        use std::io::Read;

        if let Some(err) = self.io_error {
            return Err(err);
        }
        if !self.matched {
            return Ok(false);
        }
        let mut extra = [0_u8; 1];
        match self.primary.read(&mut extra) {
            Ok(0) => Ok(true),
            Ok(_) => Ok(false),
            Err(err) => Err(format!("read primary artifact tail: {err}")),
        }
    }
}

impl std::io::Write for PrimaryStreamComparer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        use std::io::Read;

        if !self.matched || self.io_error.is_some() {
            return Ok(data.len());
        }
        self.buf.resize(data.len(), 0);
        let mut read_total = 0_usize;
        while read_total < data.len() {
            match self.primary.read(&mut self.buf[read_total..]) {
                Ok(0) => {
                    self.matched = false;
                    return Ok(data.len());
                }
                Ok(n) => read_total += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    self.io_error = Some(format!("read primary artifact: {err}"));
                    return Ok(data.len());
                }
            }
        }
        if self.buf != data {
            self.matched = false;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// When either `<artifact>.generation.json` exists or the envelope carries
/// generation-binding metadata, authenticate the generation record strictly so
/// disabled-FEC transitions, interrupted publications, tampered HMACs, or
/// cross-artifact records can never pass `verify_sidecar_gate` or `scrub_sidecar`.
fn verify_optional_generation_authority(
    path: &std::path::Path,
    envelope: &FecEnvelope,
) -> Result<Option<VerifiedGenerationBinding>, String> {
    let gen_path = generation_path(path);
    let generation_exists = match std::fs::symlink_metadata(&gen_path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(format!(
                    "generation record {} is not a regular file",
                    gen_path.display()
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "inspect generation record {}: {err}",
                gen_path.display()
            ));
        }
    };
    if !generation_exists && envelope.generation.is_none() {
        return Ok(None);
    }
    let auth_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
    verify_generation_binding(path, &auth_key).map(Some)
}

/// Scrub a sidecar and record verified symbol recovery without replacing the primary.
///
/// Supports both `v1` single-object and `v2` chunked streaming sidecars.
/// When generation authority is present (`<artifact>.generation.json` or an
/// envelope generation binding), it must authenticate cleanly before scrubbing
/// or updating scrub telemetry. The readable primary must equal the decoded
/// source, including for legacy envelopes without a whole-source hash. Missing
/// and unreadable primaries fail without changing any file.
pub fn scrub_sidecar(
    artifact_path: impl AsRef<std::path::Path>,
    now_unix_ms: u64,
) -> Result<ScrubOutcome, String> {
    let path = artifact_path.as_ref();
    let _guard = ArtifactGenerationGuard::acquire(path)?;
    check_active_migration_journal_for_read(path)?;
    let mut envelope = read_envelope_only(path)?;
    let verified_gen = match verify_optional_generation_authority(path, &envelope) {
        Ok(binding) => binding,
        Err(reason) => return Ok(ScrubOutcome::Failed { reason }),
    };
    if envelope.schema_version == CHUNKED_ENVELOPE_SCHEMA_VERSION {
        let mut comparer = PrimaryStreamComparer::new(path)?;
        let stats = match decode_sidecar_file_to_writer(path, &envelope, &mut comparer) {
            Ok(stats) => stats,
            Err(reason) => return Ok(ScrubOutcome::Failed { reason }),
        };
        if !comparer.finish()? {
            return Ok(ScrubOutcome::Failed {
                reason: format!(
                    "primary artifact {} does not match the sidecar source; \
                     refusing to replace it from an unversioned sidecar",
                    path.display()
                ),
            });
        }
        if let Some(binding) = &verified_gen
            && (stats.total_bytes != binding.record.primary_len
                || stats.source_hash != binding.record.primary_sha256)
        {
            return Ok(ScrubOutcome::Failed {
                reason: "decoded sidecar does not match authenticated primary generation"
                    .to_string(),
            });
        }
        if stats.damaged == 0 && stats.missing == 0 {
            if envelope.scrub.last_ok_unix_ms != now_unix_ms || envelope.scrub.status != "ok" {
                envelope.scrub.last_ok_unix_ms = now_unix_ms;
                envelope.scrub.status = "ok".to_string();
                let (envelope_path, _) = sidecar_paths(path);
                write_sidecar_file_atomically(
                    &envelope_path,
                    envelope_to_json(&envelope).as_bytes(),
                )?;
            }
            return Ok(ScrubOutcome::Clean);
        }
        let proof = DecodeProof {
            ts_unix_ms: now_unix_ms,
            proof_hash: stats.source_hash,
            reason: format!(
                "scrub repaired chunked artifact: {} missing intact, {} hash-damaged symbols",
                stats.missing, stats.damaged
            ),
            recovered_blocks: envelope.raptorq.k,
        };
        envelope.decode_proofs.push(proof.clone());
        envelope.scrub.last_ok_unix_ms = now_unix_ms;
        envelope.scrub.status = "recovered".to_string();
        let (envelope_path, _) = sidecar_paths(path);
        write_sidecar_file_atomically(&envelope_path, envelope_to_json(&envelope).as_bytes())?;
        return Ok(ScrubOutcome::Recovered {
            source: Vec::new(),
            proof,
        });
    }

    let primary = std::fs::read(path)
        .map_err(|err| format!("read primary artifact {}: {err}", path.display()))?;
    let (mut envelope, symbols) = read_sidecar(path)?;
    let decoded = match decode_verified_symbols(&envelope, &symbols) {
        Ok(decoded) => decoded,
        Err(reason) => return Ok(ScrubOutcome::Failed { reason }),
    };
    if primary != decoded.source {
        return Ok(ScrubOutcome::Failed {
            reason: format!(
                "primary artifact {} does not match the sidecar source; \
                 refusing to replace it from an unversioned sidecar",
                path.display()
            ),
        });
    }
    if let Some(binding) = &verified_gen
        && (decoded.source.len() as u64 != binding.record.primary_len
            || sha256_hex(&decoded.source) != binding.record.primary_sha256)
    {
        return Ok(ScrubOutcome::Failed {
            reason: "decoded sidecar does not match authenticated primary generation".to_string(),
        });
    }
    let outcome = scrub_decoded(&envelope, decoded, now_unix_ms);
    match &outcome {
        ScrubOutcome::Clean => {
            if envelope.scrub.last_ok_unix_ms != now_unix_ms || envelope.scrub.status != "ok" {
                envelope.scrub.last_ok_unix_ms = now_unix_ms;
                envelope.scrub.status = "ok".to_string();
                let (envelope_path, _) = sidecar_paths(path);
                let json = envelope_to_json(&envelope);
                write_sidecar_file_atomically(&envelope_path, json.as_bytes())?;
            }
        }
        ScrubOutcome::Recovered { proof, .. } => {
            envelope.decode_proofs.push(proof.clone());
            envelope.scrub.last_ok_unix_ms = now_unix_ms;
            envelope.scrub.status = "recovered".to_string();
            let (envelope_path, _) = sidecar_paths(path);
            let json = envelope_to_json(&envelope);
            write_sidecar_file_atomically(&envelope_path, json.as_bytes())?;
        }
        ScrubOutcome::Failed { .. } => {}
    }
    Ok(outcome)
}

/// Verify that a readable primary matches the source reconstructed from its sidecar.
///
/// Supports both `v1` single-object and `v2` chunked streaming sidecars.
/// When generation authority is present (`<artifact>.generation.json` or an
/// envelope generation binding), authenticated generation binding is also
/// enforced so disabled, interrupted, tampered, or cross-artifact records fail
/// closed even if primary bytes happen to match a stale sidecar.
/// This gate is read-only: it never repairs the primary or updates sidecar metadata.
pub fn verify_sidecar_gate(
    artifact_path: impl AsRef<std::path::Path>,
    _now_unix_ms: u64,
) -> Result<(), String> {
    let path = artifact_path.as_ref();
    check_active_migration_journal_for_read(path)?;
    let envelope = read_envelope_only(path)?;
    let verified_gen = verify_optional_generation_authority(path, &envelope)?;
    let stats = verify_primary_against_envelope(path, &envelope)?;
    if let Some(binding) = verified_gen
        && (stats.total_bytes != binding.record.primary_len
            || stats.source_hash != binding.record.primary_sha256)
    {
        return Err("decoded sidecar does not match authenticated primary generation".to_string());
    }
    Ok(())
}

fn verify_primary_against_envelope(
    path: &std::path::Path,
    envelope: &FecEnvelope,
) -> Result<StreamingDecodeStats, String> {
    let mut comparer = PrimaryStreamComparer::new(path)?;
    let stats = decode_sidecar_file_to_writer(path, envelope, &mut comparer)
        .map_err(|err| format!("RaptorQ scrub gate failed for {}: {err}", path.display()))?;
    if !comparer.finish()? {
        return Err(format!(
            "RaptorQ scrub gate failed for {}: primary artifact does not match the sidecar source; \
             refusing to replace it from an unversioned sidecar",
            path.display()
        ));
    }
    Ok(stats)
}

/// Read-only verification enforcing BOTH authenticated generation binding AND
/// full RaptorQ sidecar decode parity against the primary artifact on disk.
pub fn verify_generation_bound_sidecar_gate(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    _now_unix_ms: u64,
) -> Result<VerifiedGenerationBinding, String> {
    let path = artifact_path.as_ref();
    let owned_key;
    let auth_key = match auth_key_override {
        Some(key) => key,
        None => {
            owned_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
            &owned_key
        }
    };
    let binding = verify_generation_binding(path, auth_key)?;
    let stats = verify_primary_against_envelope(path, &binding.envelope)?;
    if stats.total_bytes != binding.record.primary_len
        || stats.source_hash != binding.record.primary_sha256
    {
        return Err("decoded sidecar does not match authenticated primary generation".to_string());
    }
    Ok(binding)
}

/// Path of the sidecar migration journal (`<artifact>.migration-journal.json`).
pub fn migration_journal_path(artifact_path: impl AsRef<std::path::Path>) -> std::path::PathBuf {
    append_path_suffix(artifact_path.as_ref(), ".migration-journal.json")
}

/// Lifecycle state of an atomic legacy-to-2.x sidecar migration journal.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MigrationJournalState {
    /// Cutover is in progress; active files may be partially switched until
    /// resolved via [`migrate_sidecar_to_current_codec`] (resume) or
    /// [`rollback_interrupted_migration`] (restore preserved legacy sidecars).
    InProgress,
    /// Cutover completed and the canonical `raptorq-2.x-rfc6330` sidecar is current.
    Committed,
    /// An interrupted pre-commit cutover was rolled back to the preserved legacy sidecars.
    RolledBack,
}

/// Durable journal written atomically immediately before mutating any active
/// sidecar file during a legacy-to-2.x migration.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SidecarMigrationJournal {
    pub schema_version: String,
    pub artifact_id: String,
    pub state: MigrationJournalState,
    pub generation_bound: bool,
    pub source_codec_id: String,
    pub target_codec_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_generation_id: Option<String>,
    pub primary_sha256: String,
    pub primary_len: u64,
    pub source_envelope_sha256: String,
    pub source_symbols_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_generation_sha256: Option<String>,
    pub target_envelope_sha256: String,
    pub target_symbols_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_generation_sha256: Option<String>,
    pub backup_envelope_path: String,
    pub backup_symbols_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_generation_path: Option<String>,
    pub staged_envelope_path: String,
    pub staged_symbols_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_generation_path: Option<String>,
    pub updated_unix_ms: u64,
}

/// Options controlling target `raptorq-2.x-rfc6330` encoding during sidecar migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MigrationOptions {
    pub chunk_size_override: Option<u64>,
    pub repair_symbols_override: Option<usize>,
    pub symbol_size_override: Option<u16>,
}

/// Result status returned by [`migrate_sidecar_to_current_codec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationStatus {
    /// Sidecar was already encoded with `raptorq-2.x-rfc6330` and verified clean.
    AlreadyCurrent,
    /// Legacy sidecar was freshly staged, self-verified, backed up, and migrated to `2.x`.
    Migrated,
    /// A previously interrupted `InProgress` migration journal was resumed and committed.
    ResumedAndCommitted,
}

/// Receipt returned by [`migrate_sidecar_to_current_codec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub status: MigrationStatus,
    pub source_codec: FecCodec,
    pub target_codec: FecCodec,
    pub generation_bound: bool,
    pub previous_generation_id: Option<String>,
    pub current_generation_id: Option<String>,
    pub journal_path: Option<std::path::PathBuf>,
    pub backup_envelope_path: Option<std::path::PathBuf>,
    pub backup_symbols_path: Option<std::path::PathBuf>,
    pub backup_generation_path: Option<std::path::PathBuf>,
}

/// Receipt returned by [`rollback_interrupted_migration`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationRollbackOutcome {
    pub restored_codec: FecCodec,
    pub generation_bound: bool,
    pub restored_generation_id: Option<String>,
    pub journal_path: std::path::PathBuf,
}

/// Injectable transition steps for deterministic interrupted-migration testing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationTransitionStep {
    StageSymbols,
    StageEnvelope,
    VerifyStaged,
    StageGeneration,
    BackupLegacySidecars,
    WriteJournal,
    PublishSymbols,
    PublishEnvelope,
    PublishGeneration,
    CommitJournal,
}

/// Read `<artifact>.migration-journal.json` if present.
pub fn read_migration_journal(
    artifact_path: impl AsRef<std::path::Path>,
) -> Result<Option<SidecarMigrationJournal>, String> {
    let jpath = migration_journal_path(artifact_path.as_ref());
    let meta = match std::fs::symlink_metadata(&jpath) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "inspect migration journal {}: {err}",
                jpath.display()
            ));
        }
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!(
            "migration journal {} is not a regular file",
            jpath.display()
        ));
    }
    let raw = std::fs::read_to_string(&jpath)
        .map_err(|err| format!("read migration journal {}: {err}", jpath.display()))?;
    let journal: SidecarMigrationJournal = serde_json::from_str(&raw)
        .map_err(|err| format!("parse migration journal {}: {err}", jpath.display()))?;
    if journal.schema_version != MIGRATION_JOURNAL_SCHEMA_VERSION {
        return Err(format!(
            "unsupported migration journal schema '{}' in {}",
            journal.schema_version,
            jpath.display()
        ));
    }
    Ok(Some(journal))
}

fn file_sha256(path: &std::path::Path) -> Result<String, String> {
    let file =
        std::fs::File::open(path).map_err(|err| format!("open {}: {err}", path.display()))?;
    let (_, hash) = sha256_reader(file).map_err(|err| format!("hash {}: {err}", path.display()))?;
    Ok(hash)
}

fn envelope_file_immutable_sha256(path: &std::path::Path) -> Result<(FecEnvelope, String), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|err| format!("read envelope {}: {err}", path.display()))?;
    let env = envelope_from_json(&raw)?;
    let sha = envelope_immutable_sha256(&env);
    Ok((env, sha))
}

fn check_active_migration_journal_for_read(artifact_path: &std::path::Path) -> Result<(), String> {
    let Some(journal) = read_migration_journal(artifact_path)? else {
        return Ok(());
    };
    if journal.state != MigrationJournalState::InProgress {
        return Ok(());
    }
    let (env_path, sym_path) = sidecar_paths(artifact_path);
    let active_env_sha = envelope_file_immutable_sha256(&env_path)
        .map(|(_, sha)| sha)
        .ok();
    let active_sym_sha = file_sha256(&sym_path).ok();
    let active_gen_sha = if journal.generation_bound {
        file_sha256(&generation_path(artifact_path)).ok()
    } else {
        None
    };

    let matches_source =
        active_env_sha.as_deref().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.source_envelope_sha256.as_bytes())
        }) && active_sym_sha.as_deref().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.source_symbols_sha256.as_bytes())
        }) && match (&journal.source_generation_sha256, &active_gen_sha) {
            (None, None) => !journal.generation_bound,
            (Some(expected), Some(actual)) => {
                constant_time_eq(actual.as_bytes(), expected.as_bytes())
            }
            _ => false,
        };
    let matches_target =
        active_env_sha.as_deref().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.target_envelope_sha256.as_bytes())
        }) && active_sym_sha.as_deref().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.target_symbols_sha256.as_bytes())
        }) && match (&journal.target_generation_sha256, &active_gen_sha) {
            (None, None) => !journal.generation_bound,
            (Some(expected), Some(actual)) => {
                constant_time_eq(actual.as_bytes(), expected.as_bytes())
            }
            _ => false,
        };

    if matches_source || matches_target {
        Ok(())
    } else {
        Err(format!(
            "interrupted sidecar migration journal {} detected mixed cutover state for {}; \
             run rollback_interrupted_migration to reopen the preserved legacy store or \
             migrate_sidecar_to_current_codec to finish cutover",
            migration_journal_path(artifact_path).display(),
            artifact_path.display()
        ))
    }
}

fn allocate_legacy_backup_path(
    artifact_path: &std::path::Path,
    now_unix_ms: u64,
    suffix: &str,
) -> Result<std::path::PathBuf, String> {
    for seq in 0..1024_u32 {
        let candidate = append_path_suffix(
            artifact_path,
            &format!(".legacy-v1-backup.{now_unix_ms}.{seq}.{suffix}"),
        );
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(err) => {
                return Err(format!(
                    "inspect legacy backup candidate {}: {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "could not allocate collision-free legacy backup path for {}",
        artifact_path.display()
    ))
}

fn copy_file_synced(src: &std::path::Path, dst: &std::path::Path) -> Result<String, String> {
    use std::io::{Read, Write};

    let mut input = std::fs::File::open(src)
        .map_err(|err| format!("open {} for backup copy: {err}", src.display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options
        .open(dst)
        .map_err(|err| format!("create backup file {}: {err}", dst.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(format!("read {} during backup copy: {err}", src.display()));
            }
        };
        output
            .write_all(&buf[..n])
            .map_err(|err| format!("write backup file {}: {err}", dst.display()))?;
        hasher.update(&buf[..n]);
    }
    output
        .sync_all()
        .map_err(|err| format!("sync backup file {}: {err}", dst.display()))?;
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

fn write_staged_bytes(
    target_path: &std::path::Path,
    bytes: &[u8],
    counter: &std::sync::atomic::AtomicU64,
) -> Result<std::path::PathBuf, String> {
    use std::io::Write;

    let (staging_path, mut file) = create_sidecar_staging_file(target_path, counter)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| {
            format!(
                "write and sync staged file for {}: {err}; staging file retained at {}",
                target_path.display(),
                staging_path.display()
            )
        })?;
    Ok(staging_path)
}

fn install_file_atomically_from_copy(
    src: &std::path::Path,
    dst: &std::path::Path,
) -> Result<(), String> {
    use std::io::{Read, Write};

    let mut input = std::fs::File::open(src)
        .map_err(|err| format!("open backup {} for restore: {err}", src.display()))?;
    write_sidecar_file_atomically_with(dst, |output| {
        let mut buf = [0_u8; 64 * 1024];
        loop {
            match input.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => output.write_all(&buf[..n])?,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        output.sync_all()
    })
}

fn verify_staged_sidecar_decodes_primary(
    primary_path: &std::path::Path,
    staged_envelope_path: &std::path::Path,
    staged_symbols_path: &std::path::Path,
    expected_primary_len: u64,
    expected_primary_sha256: &str,
) -> Result<(), String> {
    let (staged_env, _) = envelope_file_immutable_sha256(staged_envelope_path)?;
    let dialect = describe_envelope_dialect(&staged_env)?;
    if dialect.codec != FecCodec::RaptorQ2Rfc6330 {
        return Err(format!(
            "staged migration envelope has codec '{}', expected '{CODEC_ID_RAPTORQ_2_RFC6330}'",
            dialect.codec.as_str()
        ));
    }
    let mut comparer = PrimaryStreamComparer::new(primary_path)?;
    let stats = decode_sidecar_paths_to_writer(&staged_env, staged_symbols_path, &mut comparer)?;
    if !comparer.finish()? {
        return Err(format!(
            "staged 2.x sidecar decoded bytes do not match primary {}",
            primary_path.display()
        ));
    }
    if stats.total_bytes != expected_primary_len
        || stats.source_hash != expected_primary_sha256
        || stats.missing != 0
        || stats.damaged != 0
    {
        return Err(format!(
            "staged 2.x sidecar self-verification failed for {} (len={}, expected={}, missing={}, damaged={})",
            primary_path.display(),
            stats.total_bytes,
            expected_primary_len,
            stats.missing,
            stats.damaged
        ));
    }
    Ok(())
}

/// Crash-safe migration of a legacy `raptorq-1.8.1` (or pre-`codec_id`) sidecar
/// to canonical `raptorq-2.x-rfc6330`.
///
/// Guarantees:
/// 1. All new sidecar bytes are encoded exclusively with `raptorq 2.0.2`,
///    fsynced to private staging files, and self-verified by decoding against
///    the primary BEFORE any active sidecar file is touched.
/// 2. Preserved copies of the old legacy sidecars (and `.generation.json` when
///    generation-bound) are fsynced to collision-free backup paths and recorded
///    in `<artifact>.migration-journal.json` before cutover begins.
/// 3. Interruptions before cutover leave the old legacy store 100% untouched.
/// 4. Interruptions mid-cutover fail closed for ordinary readers (preventing
///    mixed-generation reads) and can be either rolled back via
///    [`rollback_interrupted_migration`] (reopening the old legacy side) or
///    resumed cleanly by calling this function again (reopening the new 2.x side).
pub fn migrate_sidecar_to_current_codec(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    options: MigrationOptions,
    now_unix_ms: u64,
) -> Result<MigrationOutcome, String> {
    migrate_sidecar_to_current_codec_with_hook(
        artifact_path,
        auth_key_override,
        options,
        now_unix_ms,
        |_| Ok(()),
    )
}

/// Like [`migrate_sidecar_to_current_codec`], with an injectable transition hook
/// for deterministic crash/interruption testing across every migration phase.
pub fn migrate_sidecar_to_current_codec_with_hook(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    options: MigrationOptions,
    now_unix_ms: u64,
    mut before_step: impl FnMut(MigrationTransitionStep) -> std::io::Result<()>,
) -> Result<MigrationOutcome, String> {
    static NEXT_MIGRATE_STAGE_ID: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    let path = artifact_path.as_ref();
    let guard = ArtifactGenerationGuard::acquire(path)?;
    let primary_meta = std::fs::symlink_metadata(path)
        .map_err(|err| format!("stat primary artifact {}: {err}", path.display()))?;
    if !primary_meta.is_file() || primary_meta.file_type().is_symlink() {
        return Err(format!(
            "primary artifact {} is not a regular non-symlink file; refusing migration",
            path.display()
        ));
    }
    let primary_file = std::fs::File::open(path)
        .map_err(|err| format!("open primary artifact {}: {err}", path.display()))?;
    let (primary_len, primary_sha256) = sha256_reader(primary_file)
        .map_err(|err| format!("hash primary artifact {}: {err}", path.display()))?;

    let (envelope_path, symbols_path) = sidecar_paths(path);
    let gen_path = generation_path(path);
    let jpath = migration_journal_path(path);

    // Resume path if a prior cutover was interrupted while `InProgress`.
    if let Some(mut journal) = read_migration_journal(path)?
        && journal.state == MigrationJournalState::InProgress
    {
        if journal.primary_len != primary_len || journal.primary_sha256 != primary_sha256 {
            return Err(format!(
                "primary artifact {} changed since interrupted migration began; refusing resume",
                path.display()
            ));
        }
        let owned_key;
        let auth_key: Option<&[u8]> = if journal.generation_bound {
            let key = match auth_key_override {
                Some(key) => key,
                None => {
                    owned_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
                    &owned_key
                }
            };
            if key.len() < 32 {
                return Err("generation auth key must be at least 32 bytes".to_string());
            }
            Some(key)
        } else {
            None
        };

        let staged_sym = std::path::PathBuf::from(&journal.staged_symbols_path);
        let staged_env = std::path::PathBuf::from(&journal.staged_envelope_path);
        let staged_gen = journal
            .staged_generation_path
            .as_deref()
            .map(std::path::PathBuf::from);

        let sym_already_published = file_sha256(&symbols_path).ok().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.target_symbols_sha256.as_bytes())
        });
        if !sym_already_published {
            let staged_sha = file_sha256(&staged_sym)?;
            if !constant_time_eq(
                staged_sha.as_bytes(),
                journal.target_symbols_sha256.as_bytes(),
            ) {
                return Err(format!(
                    "staged migration symbols {} digest mismatch during resume",
                    staged_sym.display()
                ));
            }
            before_step(MigrationTransitionStep::PublishSymbols)
                .map_err(|err| format!("resume publish symbols failed: {err}"))?;
            std::fs::rename(&staged_sym, &symbols_path).map_err(|err| {
                format!(
                    "resume rename symbols {} -> {}: {err}",
                    staged_sym.display(),
                    symbols_path.display()
                )
            })?;
            #[cfg(unix)]
            sync_recovery_directory(artifact_parent_dir(&symbols_path))?;
        }

        let env_already_published = envelope_file_immutable_sha256(&envelope_path)
            .ok()
            .is_some_and(|(_, s)| {
                constant_time_eq(s.as_bytes(), journal.target_envelope_sha256.as_bytes())
            });
        if !env_already_published {
            let (_, staged_sha) = envelope_file_immutable_sha256(&staged_env)?;
            if !constant_time_eq(
                staged_sha.as_bytes(),
                journal.target_envelope_sha256.as_bytes(),
            ) {
                return Err(format!(
                    "staged migration envelope {} digest mismatch during resume",
                    staged_env.display()
                ));
            }
            before_step(MigrationTransitionStep::PublishEnvelope)
                .map_err(|err| format!("resume publish envelope failed: {err}"))?;
            std::fs::rename(&staged_env, &envelope_path).map_err(|err| {
                format!(
                    "resume rename envelope {} -> {}: {err}",
                    staged_env.display(),
                    envelope_path.display()
                )
            })?;
            #[cfg(unix)]
            sync_recovery_directory(artifact_parent_dir(&envelope_path))?;
        }

        if journal.generation_bound {
            let key = auth_key.expect("generation_bound requires auth_key");
            let expected_gen_sha =
                journal.target_generation_sha256.as_deref().ok_or_else(|| {
                    "generation-bound migration journal missing target_generation_sha256"
                        .to_string()
                })?;
            let gen_already_published = file_sha256(&gen_path)
                .ok()
                .is_some_and(|s| constant_time_eq(s.as_bytes(), expected_gen_sha.as_bytes()));
            if !gen_already_published {
                let staged_gen_path = staged_gen.as_deref().ok_or_else(|| {
                    "generation-bound migration journal missing staged_generation_path".to_string()
                })?;
                let staged_sha = file_sha256(staged_gen_path)?;
                if !constant_time_eq(staged_sha.as_bytes(), expected_gen_sha.as_bytes()) {
                    return Err(format!(
                        "staged migration generation {} digest mismatch during resume",
                        staged_gen_path.display()
                    ));
                }
                let raw_gen = std::fs::read_to_string(staged_gen_path).map_err(|err| {
                    format!(
                        "read staged generation {}: {err}",
                        staged_gen_path.display()
                    )
                })?;
                let parsed_gen: GenerationRecord =
                    serde_json::from_str(&raw_gen).map_err(|err| {
                        format!(
                            "parse staged generation {}: {err}",
                            staged_gen_path.display()
                        )
                    })?;
                verify_generation_record_mac(&parsed_gen, key)?;
                verify_generation_target(path, &parsed_gen)?;
                before_step(MigrationTransitionStep::PublishGeneration)
                    .map_err(|err| format!("resume publish generation failed: {err}"))?;
                std::fs::rename(staged_gen_path, &gen_path).map_err(|err| {
                    format!(
                        "resume rename generation {} -> {}: {err}",
                        staged_gen_path.display(),
                        gen_path.display()
                    )
                })?;
                #[cfg(unix)]
                sync_recovery_directory(artifact_parent_dir(&gen_path))?;
            }
        }

        before_step(MigrationTransitionStep::CommitJournal)
            .map_err(|err| format!("resume commit migration journal failed: {err}"))?;
        journal.state = MigrationJournalState::Committed;
        journal.updated_unix_ms = now_unix_ms;
        let journal_bytes = serde_json::to_vec_pretty(&journal)
            .map_err(|err| format!("serialize committed migration journal: {err}"))?;
        write_sidecar_file_atomically(&jpath, &journal_bytes)?;

        return Ok(MigrationOutcome {
            status: MigrationStatus::ResumedAndCommitted,
            source_codec: FecCodec::from_envelope_id(Some(&journal.source_codec_id))?,
            target_codec: FecCodec::RaptorQ2Rfc6330,
            generation_bound: journal.generation_bound,
            previous_generation_id: journal.source_generation_id,
            current_generation_id: journal.target_generation_id,
            journal_path: Some(jpath),
            backup_envelope_path: Some(std::path::PathBuf::from(journal.backup_envelope_path)),
            backup_symbols_path: Some(std::path::PathBuf::from(journal.backup_symbols_path)),
            backup_generation_path: journal.backup_generation_path.map(std::path::PathBuf::from),
        });
    }

    // Fresh migration path.
    let generation_bound = match std::fs::symlink_metadata(&gen_path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(format!(
                    "generation record {} is not a regular file",
                    gen_path.display()
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(format!(
                "inspect generation record {}: {err}",
                gen_path.display()
            ));
        }
    };

    let owned_key;
    let (auth_key, old_record, old_envelope): (
        Option<&[u8]>,
        Option<GenerationRecord>,
        FecEnvelope,
    ) = if generation_bound {
        authenticated_artifact_basename(path)?;
        let key = match auth_key_override {
            Some(key) => key,
            None => {
                owned_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
                &owned_key
            }
        };
        if key.len() < 32 {
            return Err("generation auth key must be at least 32 bytes".to_string());
        }
        let verified = verify_generation_binding(path, key)?;
        if verified.record.primary_len != primary_len
            || verified.record.primary_sha256 != primary_sha256
        {
            return Err(format!(
                "primary artifact {} does not match committed generation {}; run in-place recovery before migrating sidecars",
                path.display(),
                verified.record.generation_id
            ));
        }
        (Some(key), Some(verified.record), verified.envelope)
    } else {
        let env = read_envelope_only(path)?;
        (None, None, env)
    };

    let dialect = describe_envelope_dialect(&old_envelope)?;
    dialect.codec.ensure_decode_supported()?;
    // Verify the existing sidecar decodes cleanly and equals the committed primary
    // (this also handles controlled symbol loss in legacy 1.8.1 sidecars).
    let existing_stats = verify_primary_against_envelope(path, &old_envelope)?;
    if existing_stats.total_bytes != primary_len || existing_stats.source_hash != primary_sha256 {
        return Err(format!(
            "existing sidecar for {} does not match primary digest",
            path.display()
        ));
    }

    if dialect.codec == FecCodec::RaptorQ2Rfc6330
        && old_record
            .as_ref()
            .is_none_or(|r| r.codec_id.as_deref() == Some(CODEC_ID_RAPTORQ_2_RFC6330))
    {
        return Ok(MigrationOutcome {
            status: MigrationStatus::AlreadyCurrent,
            source_codec: FecCodec::RaptorQ2Rfc6330,
            target_codec: FecCodec::RaptorQ2Rfc6330,
            generation_bound,
            previous_generation_id: old_record.as_ref().map(|r| r.generation_id.clone()),
            current_generation_id: old_record.map(|r| r.generation_id),
            journal_path: None,
            backup_envelope_path: None,
            backup_symbols_path: None,
            backup_generation_path: None,
        });
    }

    let target_symbol_size = options
        .symbol_size_override
        .unwrap_or_else(|| dialect.primary_oti.symbol_size.max(1));
    let source_blocks = u32::from(dialect.primary_oti.source_blocks).max(1);
    let base_repairs = old_envelope
        .chunked
        .as_ref()
        .and_then(|layout| layout.chunks.first())
        .map_or(old_envelope.raptorq.repair_symbols, |c| c.repair_symbols);
    let default_repairs_per_block =
        usize::try_from((base_repairs / source_blocks).max(1)).unwrap_or(8);
    let target_repair_symbols = options
        .repair_symbols_override
        .unwrap_or(default_repairs_per_block);
    let target_chunk_size = options
        .chunk_size_override
        .or_else(|| old_envelope.chunked.as_ref().map(|c| c.chunk_size))
        .or_else(|| default_chunk_size(primary_len, target_symbol_size));

    let mut new_record = if let Some(ref old_rec) = old_record {
        let next_seq = old_rec
            .generation_seq
            .checked_add(1)
            .ok_or_else(|| "generation sequence overflow during migration".to_string())?;
        let artifact_id = path.to_string_lossy().into_owned();
        let generation_id = make_generation_id(next_seq, now_unix_ms, &artifact_id);
        Some(GenerationRecord {
            schema_version: GENERATION_SCHEMA_VERSION.to_string(),
            artifact_id,
            generation_id,
            generation_seq: next_seq,
            primary_sha256: primary_sha256.clone(),
            primary_len,
            fec_enabled: true,
            sidecar_generation_id: None,
            sidecar_envelope_sha256: None,
            sidecar_symbols_sha256: None,
            codec_id: Some(DEFAULT_CODEC_ID.to_string()),
            updated_unix_ms: now_unix_ms,
            auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
            auth_mac: String::new(),
        })
    } else {
        None
    };

    // Step 1: Stage canonical `raptorq-2.x-rfc6330` symbols without touching active files.
    before_step(MigrationTransitionStep::StageSymbols)
        .map_err(|err| format!("migration stage symbols failed: {err}"))?;
    let (mut new_envelope, staged_symbols_path, target_symbols_sha256) = if let Some(chunk_size) =
        target_chunk_size
    {
        let gen_ctx = new_record.as_ref().zip(auth_key);
        let staged = stage_chunked_sidecar_symbols_and_envelope(
            path,
            &old_envelope.artifact_type,
            ChunkedEncodeOptions {
                chunk_size,
                repair_symbols: target_repair_symbols,
                symbol_size: target_symbol_size,
            },
            gen_ctx,
            now_unix_ms,
        )?;
        (
            staged.envelope,
            staged.symbols_staging_path,
            staged.symbols_sha256,
        )
    } else {
        let data = std::fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
        if data.len() as u64 != primary_len || sha256_hex(&data) != primary_sha256 {
            return Err(format!(
                "primary artifact {} changed during migration staging",
                path.display()
            ));
        }
        let encoded = encode_artifact(
            path.to_str().unwrap_or("artifact"),
            &old_envelope.artifact_type,
            &data,
            target_repair_symbols,
            target_symbol_size,
            now_unix_ms,
        )?;
        let sym_bytes = serialize_symbol_stream(&encoded.symbols);
        let sym_sha = sha256_hex(&sym_bytes);
        let staged_sym = write_staged_bytes(&symbols_path, &sym_bytes, &NEXT_MIGRATE_STAGE_ID)?;
        (encoded.envelope, staged_sym, sym_sha)
    };

    // Attach generation HMAC binding if generation-bound and not already attached (v1 path).
    if let (Some(rec), Some(key)) = (&new_record, auth_key)
        && new_envelope.generation.is_none()
    {
        let mut binding = SidecarGenerationBinding {
            generation_id: rec.generation_id.clone(),
            generation_seq: rec.generation_seq,
            primary_len,
            auth_scheme: GENERATION_AUTH_SCHEME_HMAC_SHA256.to_string(),
            auth_mac: String::new(),
        };
        binding.auth_mac = compute_envelope_generation_mac(&new_envelope, &binding, key);
        new_envelope.generation = Some(binding);
    }

    // Step 2: Stage canonical `raptorq-2.x-rfc6330` envelope.
    before_step(MigrationTransitionStep::StageEnvelope)
        .map_err(|err| format!("migration stage envelope failed: {err}"))?;
    let target_envelope_sha256 = envelope_immutable_sha256(&new_envelope);
    let new_envelope_json = envelope_to_json(&new_envelope);
    let staged_envelope_path = write_staged_bytes(
        &envelope_path,
        new_envelope_json.as_bytes(),
        &NEXT_MIGRATE_STAGE_ID,
    )?;

    // Step 3: Self-verify the staged 2.x sidecar decodes cleanly to the exact primary bytes.
    before_step(MigrationTransitionStep::VerifyStaged)
        .map_err(|err| format!("migration verify staged failed: {err}"))?;
    verify_staged_sidecar_decodes_primary(
        path,
        &staged_envelope_path,
        &staged_symbols_path,
        primary_len,
        &primary_sha256,
    )?;

    // Step 4: Stage new generation record (when generation-bound).
    let (staged_generation_path, target_generation_sha256) =
        if let (Some(rec), Some(key)) = (&mut new_record, auth_key) {
            rec.sidecar_generation_id = Some(rec.generation_id.clone());
            rec.sidecar_envelope_sha256 = Some(target_envelope_sha256.clone());
            rec.sidecar_symbols_sha256 = Some(target_symbols_sha256.clone());
            rec.codec_id = Some(DEFAULT_CODEC_ID.to_string());
            rec.auth_mac = compute_generation_record_mac(rec, key);
            let rec_bytes = serde_json::to_vec_pretty(rec)
                .map_err(|err| format!("serialize staged migration generation record: {err}"))?;
            let rec_sha = sha256_hex(&rec_bytes);
            before_step(MigrationTransitionStep::StageGeneration)
                .map_err(|err| format!("migration stage generation failed: {err}"))?;
            let staged_gen = write_staged_bytes(&gen_path, &rec_bytes, &NEXT_MIGRATE_STAGE_ID)?;
            (Some(staged_gen), Some(rec_sha))
        } else {
            (None, None)
        };

    // Re-verify primary and old generation remain current immediately prior to backup/cutover.
    verify_primary_unchanged(path, &primary_meta, primary_len, &primary_sha256)?;
    if let (Some(old_rec), Some(key)) = (&old_record, auth_key) {
        guard.ensure_generation_current(old_rec, key)?;
    }

    // Step 5: Preserve synced backups of the legacy 1.8.1 sidecars before touching active files.
    before_step(MigrationTransitionStep::BackupLegacySidecars)
        .map_err(|err| format!("migration backup legacy sidecars failed: {err}"))?;
    let source_envelope_sha256 = envelope_immutable_sha256(&old_envelope);
    let backup_envelope_path = allocate_legacy_backup_path(path, now_unix_ms, "envelope.json")?;
    copy_file_synced(&envelope_path, &backup_envelope_path)?;
    let backup_symbols_path = allocate_legacy_backup_path(path, now_unix_ms, "symbols")?;
    let source_symbols_sha256 = copy_file_synced(&symbols_path, &backup_symbols_path)?;
    let (backup_generation_path, source_generation_sha256) = if generation_bound {
        let bgen = allocate_legacy_backup_path(path, now_unix_ms, "generation.json")?;
        let gen_sha = copy_file_synced(&gen_path, &bgen)?;
        (Some(bgen), Some(gen_sha))
    } else {
        (None, None)
    };
    #[cfg(unix)]
    sync_recovery_directory(artifact_parent_dir(path))?;

    // Step 6: Atomically publish the `InProgress` migration journal before mutating active files.
    let mut journal = SidecarMigrationJournal {
        schema_version: MIGRATION_JOURNAL_SCHEMA_VERSION.to_string(),
        artifact_id: path.to_string_lossy().into_owned(),
        state: MigrationJournalState::InProgress,
        generation_bound,
        source_codec_id: dialect.codec.as_str().to_string(),
        target_codec_id: CODEC_ID_RAPTORQ_2_RFC6330.to_string(),
        source_generation_id: old_record.as_ref().map(|r| r.generation_id.clone()),
        target_generation_id: new_record.as_ref().map(|r| r.generation_id.clone()),
        primary_sha256: primary_sha256.clone(),
        primary_len,
        source_envelope_sha256,
        source_symbols_sha256,
        source_generation_sha256,
        target_envelope_sha256,
        target_symbols_sha256,
        target_generation_sha256,
        backup_envelope_path: backup_envelope_path.to_string_lossy().into_owned(),
        backup_symbols_path: backup_symbols_path.to_string_lossy().into_owned(),
        backup_generation_path: backup_generation_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        staged_envelope_path: staged_envelope_path.to_string_lossy().into_owned(),
        staged_symbols_path: staged_symbols_path.to_string_lossy().into_owned(),
        staged_generation_path: staged_generation_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        updated_unix_ms: now_unix_ms,
    };
    let journal_bytes = serde_json::to_vec_pretty(&journal)
        .map_err(|err| format!("serialize migration journal: {err}"))?;
    before_step(MigrationTransitionStep::WriteJournal)
        .map_err(|err| format!("migration write journal failed: {err}"))?;
    write_sidecar_file_atomically(&jpath, &journal_bytes)?;

    // Step 7: Atomic cutover of symbols -> envelope -> generation record -> journal commit.
    before_step(MigrationTransitionStep::PublishSymbols)
        .map_err(|err| format!("migration publish symbols failed: {err}"))?;
    std::fs::rename(&staged_symbols_path, &symbols_path).map_err(|err| {
        format!(
            "publish migrated symbols {} -> {}: {err}",
            staged_symbols_path.display(),
            symbols_path.display()
        )
    })?;
    #[cfg(unix)]
    sync_recovery_directory(artifact_parent_dir(&symbols_path))?;

    before_step(MigrationTransitionStep::PublishEnvelope)
        .map_err(|err| format!("migration publish envelope failed: {err}"))?;
    std::fs::rename(&staged_envelope_path, &envelope_path).map_err(|err| {
        format!(
            "publish migrated envelope {} -> {}: {err}",
            staged_envelope_path.display(),
            envelope_path.display()
        )
    })?;
    #[cfg(unix)]
    sync_recovery_directory(artifact_parent_dir(&envelope_path))?;

    if let Some(staged_gen_path) = &staged_generation_path {
        before_step(MigrationTransitionStep::PublishGeneration)
            .map_err(|err| format!("migration publish generation failed: {err}"))?;
        std::fs::rename(staged_gen_path, &gen_path).map_err(|err| {
            format!(
                "publish migrated generation {} -> {}: {err}",
                staged_gen_path.display(),
                gen_path.display()
            )
        })?;
        #[cfg(unix)]
        sync_recovery_directory(artifact_parent_dir(&gen_path))?;
    }

    before_step(MigrationTransitionStep::CommitJournal)
        .map_err(|err| format!("migration commit journal failed: {err}"))?;
    journal.state = MigrationJournalState::Committed;
    journal.updated_unix_ms = now_unix_ms;
    let committed_bytes = serde_json::to_vec_pretty(&journal)
        .map_err(|err| format!("serialize committed migration journal: {err}"))?;
    write_sidecar_file_atomically(&jpath, &committed_bytes)?;

    Ok(MigrationOutcome {
        status: MigrationStatus::Migrated,
        source_codec: dialect.codec,
        target_codec: FecCodec::RaptorQ2Rfc6330,
        generation_bound,
        previous_generation_id: old_record.map(|r| r.generation_id),
        current_generation_id: new_record.map(|r| r.generation_id),
        journal_path: Some(jpath),
        backup_envelope_path: Some(backup_envelope_path),
        backup_symbols_path: Some(backup_symbols_path),
        backup_generation_path,
    })
}

/// Roll back an interrupted pre-commit sidecar migration using the durable
/// legacy backups recorded in `<artifact>.migration-journal.json`, restoring
/// full readability and recoverability on the pre-transition (legacy) side.
///
/// Refuses to roll back a migration that has already committed the new
/// generation (for generation-bound artifacts) or completed cutover (for
/// unversioned artifacts).
pub fn rollback_interrupted_migration(
    artifact_path: impl AsRef<std::path::Path>,
    auth_key_override: Option<&[u8]>,
    now_unix_ms: u64,
) -> Result<MigrationRollbackOutcome, String> {
    let path = artifact_path.as_ref();
    let _guard = ArtifactGenerationGuard::acquire(path)?;
    let jpath = migration_journal_path(path);
    let mut journal = read_migration_journal(path)?.ok_or_else(|| {
        format!(
            "no migration journal found at {} for rollback",
            jpath.display()
        )
    })?;
    if journal.state != MigrationJournalState::InProgress {
        return Err(format!(
            "migration journal {} is in state {:?}, not in_progress; refusing rollback",
            jpath.display(),
            journal.state
        ));
    }

    let (envelope_path, symbols_path) = sidecar_paths(path);
    let gen_path = generation_path(path);

    // Refuse rollback if cutover has already committed the target state.
    if journal.generation_bound {
        if let Some(target_gen_sha) = journal.target_generation_sha256.as_deref()
            && file_sha256(&gen_path)
                .ok()
                .is_some_and(|s| constant_time_eq(s.as_bytes(), target_gen_sha.as_bytes()))
        {
            return Err(format!(
                "migration for {} already committed generation {:?}; refusing to roll back committed generation",
                path.display(),
                journal.target_generation_id
            ));
        }
    } else if envelope_file_immutable_sha256(&envelope_path)
        .ok()
        .is_some_and(|(_, s)| {
            constant_time_eq(s.as_bytes(), journal.target_envelope_sha256.as_bytes())
        })
        && file_sha256(&symbols_path).ok().is_some_and(|s| {
            constant_time_eq(s.as_bytes(), journal.target_symbols_sha256.as_bytes())
        })
    {
        return Err(format!(
            "unversioned migration for {} already completed cutover; refusing rollback",
            path.display()
        ));
    }

    // Authenticate and digest-verify every legacy backup before installing.
    let backup_sym = std::path::PathBuf::from(&journal.backup_symbols_path);
    let backup_env = std::path::PathBuf::from(&journal.backup_envelope_path);
    let backup_sym_sha = file_sha256(&backup_sym)?;
    if !constant_time_eq(
        backup_sym_sha.as_bytes(),
        journal.source_symbols_sha256.as_bytes(),
    ) {
        return Err(format!(
            "legacy backup symbols {} digest mismatch; refusing rollback",
            backup_sym.display()
        ));
    }
    let (_, backup_env_sha) = envelope_file_immutable_sha256(&backup_env)?;
    if !constant_time_eq(
        backup_env_sha.as_bytes(),
        journal.source_envelope_sha256.as_bytes(),
    ) {
        return Err(format!(
            "legacy backup envelope {} digest mismatch; refusing rollback",
            backup_env.display()
        ));
    }

    let backup_gen = if journal.generation_bound {
        let owned_key;
        let auth_key = match auth_key_override {
            Some(key) => key,
            None => {
                owned_key = load_existing_generation_auth_key(artifact_parent_dir(path))?;
                &owned_key
            }
        };
        if auth_key.len() < 32 {
            return Err("generation auth key must be at least 32 bytes".to_string());
        }
        let bgen_path = journal
            .backup_generation_path
            .as_deref()
            .map(std::path::PathBuf::from)
            .ok_or_else(|| {
                "generation-bound migration journal missing backup_generation_path".to_string()
            })?;
        let expected_src_gen_sha =
            journal.source_generation_sha256.as_deref().ok_or_else(|| {
                "generation-bound migration journal missing source_generation_sha256".to_string()
            })?;
        let actual_bgen_sha = file_sha256(&bgen_path)?;
        if !constant_time_eq(actual_bgen_sha.as_bytes(), expected_src_gen_sha.as_bytes()) {
            return Err(format!(
                "legacy backup generation {} digest mismatch; refusing rollback",
                bgen_path.display()
            ));
        }
        let raw_bgen = std::fs::read_to_string(&bgen_path)
            .map_err(|err| format!("read backup generation {}: {err}", bgen_path.display()))?;
        let parsed_bgen: GenerationRecord = serde_json::from_str(&raw_bgen)
            .map_err(|err| format!("parse backup generation {}: {err}", bgen_path.display()))?;
        verify_generation_record_mac(&parsed_bgen, auth_key)?;
        verify_generation_target(path, &parsed_bgen)?;
        Some(bgen_path)
    } else {
        None
    };

    install_file_atomically_from_copy(&backup_sym, &symbols_path)?;
    install_file_atomically_from_copy(&backup_env, &envelope_path)?;
    if let Some(bgen_path) = &backup_gen {
        install_file_atomically_from_copy(bgen_path, &gen_path)?;
    }

    journal.state = MigrationJournalState::RolledBack;
    journal.updated_unix_ms = now_unix_ms;
    let rolled_back_bytes = serde_json::to_vec_pretty(&journal)
        .map_err(|err| format!("serialize rolled-back migration journal: {err}"))?;
    write_sidecar_file_atomically(&jpath, &rolled_back_bytes)?;

    Ok(MigrationRollbackOutcome {
        restored_codec: FecCodec::from_envelope_id(Some(&journal.source_codec_id))?,
        generation_bound: journal.generation_bound,
        restored_generation_id: journal.source_generation_id,
        journal_path: jpath,
    })
}

#[cfg(test)]
mod sidecar_publication_tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const NOW: u64 = 1_788_700_000_000;

    #[test]
    fn automatic_chunks_respect_working_set_and_codec_limits() {
        let budget = DEFAULT_CHUNK_SIZE_BYTES;
        assert_eq!(default_chunk_size(budget, 512), None);
        assert_eq!(default_chunk_size(budget + 1, 512), Some(budget));
        assert_eq!(default_chunk_size(u64::MAX, 512), Some(budget));
        let codec_limit = u64::from(u8::MAX) * u64::from(MAX_SOURCE_SYMBOLS_PER_BLOCK);
        assert_eq!(default_chunk_size(codec_limit, 1), None);
        assert_eq!(default_chunk_size(codec_limit + 1, 1), Some(codec_limit));
    }

    #[test]
    fn generation_bound_sidecar_interrupted_pair_commit_fails_closed_at_every_step() {
        let crash_steps = [
            SidecarPairCommitStep::AfterPhase1Commit,
            SidecarPairCommitStep::AfterSymbolsPublish,
            SidecarPairCommitStep::AfterEnvelopePublish,
        ];
        for chunk_size in [None, Some(256_u64)] {
            for crash_at in crash_steps {
                let dir = directory("interrupted-pair-commit");
                let primary = dir.join("dump.rdb");
                let gen1_bytes: Vec<u8> = (0..700_usize)
                    .map(|i| ((i * 19 + 3) & 0xff) as u8)
                    .collect();
                let gen2_bytes: Vec<u8> = (0..820_usize)
                    .map(|i| ((i * 29 + 11) & 0xff) as u8)
                    .collect();
                std::fs::write(&primary, &gen1_bytes).expect("write gen1 primary");
                let key = load_or_create_generation_auth_key(&dir).expect("provision key");
                let (gen1_rec, ..) =
                    write_generation_bound_sidecar(&primary, "state", 4, 64, chunk_size, &key, NOW)
                        .expect("commit gen1 sidecar");
                assert_eq!(gen1_rec.generation_seq, 1);

                // Advance primary to gen2 and inject a crash mid-pair-commit.
                std::fs::write(&primary, &gen2_bytes).expect("write gen2 primary");
                let err = write_generation_bound_sidecar_with_hook(
                    &primary,
                    "state",
                    4,
                    64,
                    chunk_size,
                    &key,
                    NOW + 10,
                    |step| {
                        if step == crash_at {
                            Err(format!("injected crash at {step:?}"))
                        } else {
                            Ok(())
                        }
                    },
                )
                .expect_err("injected crash must abort pair commit");
                assert!(err.contains("injected crash"), "{err}");

                // Primary remains untouched at gen2, and Phase 1 already cleared
                // sidecar_generation_id so every read/verify/scrub/recover path
                // fails closed even when .symbols/.envelope.json were partially or
                // fully replaced before Phase 2.
                assert_eq!(std::fs::read(&primary).expect("read gen2"), gen2_bytes);
                let rec_after_crash =
                    read_authenticated_generation_record(&primary, &key).expect("gen2 phase1 rec");
                assert_eq!(rec_after_crash.generation_seq, 2);
                assert_eq!(rec_after_crash.sidecar_generation_id, None);

                let (env_path, _) = sidecar_paths(&primary);
                let env_before_scrub = std::fs::read(&env_path).expect("read env before scrub");

                let bind_err = verify_generation_binding(&primary, &key)
                    .expect_err("interrupted pair commit must fail generation binding");
                assert!(bind_err.contains("no committed sidecar"), "{bind_err}");

                let gate_err = verify_sidecar_gate(&primary, NOW + 20)
                    .expect_err("verify_sidecar_gate must fail closed on interrupted pair commit");
                assert!(gate_err.contains("no committed sidecar"), "{gate_err}");

                let gen_gate_err =
                    verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 20)
                        .expect_err("generation-bound gate must fail closed");
                assert!(
                    gen_gate_err.contains("no committed sidecar"),
                    "{gen_gate_err}"
                );

                let scrub_outcome =
                    scrub_sidecar(&primary, NOW + 25).expect("scrub interrupted pair commit");
                match scrub_outcome {
                    ScrubOutcome::Failed { reason } => {
                        assert!(reason.contains("no committed sidecar"), "{reason}");
                    }
                    other => panic!("expected ScrubOutcome::Failed, got {other:?}"),
                }
                assert_eq!(
                    std::fs::read(&env_path).expect("env untouched by failed scrub"),
                    env_before_scrub
                );

                let recover_err = recover_sidecar_in_place(&primary, Some(&key), NOW + 30)
                    .expect_err("in-place recovery must refuse interrupted pair commit");
                assert!(
                    recover_err.contains("no committed sidecar"),
                    "{recover_err}"
                );
                assert_eq!(
                    std::fs::read(&primary).expect("primary unchanged"),
                    gen2_bytes
                );

                // Retiring the interrupted/superseded sidecars succeeds cleanly, and
                // retrying write_generation_bound_sidecar establishes a clean gen3.
                let retired =
                    retire_superseded_sidecar(&primary, &key).expect("retire interrupted sidecars");
                assert!(retired.retired_envelope.is_some() || retired.retired_symbols.is_some());

                let (gen3_rec, ..) = write_generation_bound_sidecar(
                    &primary,
                    "state",
                    4,
                    64,
                    chunk_size,
                    &key,
                    NOW + 40,
                )
                .expect("retry generation-bound sidecar commit");
                assert_eq!(gen3_rec.generation_seq, 3);
                verify_sidecar_gate(&primary, NOW + 50).expect("gate passes after clean retry");
                verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 50)
                    .expect("generation-bound gate passes after clean retry");
                assert!(matches!(
                    scrub_sidecar(&primary, NOW + 55).expect("scrub clean retry"),
                    ScrubOutcome::Clean
                ));
            }
        }
    }

    fn directory(label: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "fr-fec-publish-{}-{id}-{label}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).expect("create private test directory");
        directory
    }

    #[test]
    fn in_place_recovery_failures_preserve_primary_or_prepared_receipt() {
        let failures = [
            RecoveryPublicationStep::PreparedProofWrite,
            RecoveryPublicationStep::PreparedProofSync,
            #[cfg(unix)]
            RecoveryPublicationStep::PreparedDirectorySync,
            RecoveryPublicationStep::PrimaryRename,
            #[cfg(unix)]
            RecoveryPublicationStep::PrimaryDirectorySync,
            RecoveryPublicationStep::CommittedProofPublication,
        ];
        for failure in failures {
            let dir = directory("recovery-publication-failure");
            let primary = dir.join("snapshot.rdb");
            let original = b"authenticated primary recovered through real RaptorQ decoding";
            let corrupt = b"damaged primary must remain available for forensic inspection";
            let key = [0x5a_u8; 32];
            std::fs::write(&primary, original).expect("write authenticated primary");
            let (generation, _, _, _, _) =
                write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
                    .expect("publish authenticated generation");
            std::fs::write(&primary, corrupt).expect("damage primary");
            let proof_path =
                append_path_suffix(&primary, &format!(".recovery-proof.{}.0.json", NOW + 1));

            let error = recover_sidecar_in_place_with_publication_hook(
                &primary,
                Some(&key),
                NOW + 1,
                |_| Ok(()),
                |step| {
                    if matches!(
                        step,
                        RecoveryPublicationStep::PrimaryRename
                            | RecoveryPublicationStep::CommittedProofPublication
                    ) {
                        let receipt: InPlaceRecoveryProof = serde_json::from_slice(
                            &std::fs::read(&proof_path).expect("receipt precedes replacement"),
                        )
                        .expect("parse complete prepared receipt");
                        assert_eq!(
                            receipt.publication_state,
                            InPlaceRecoveryPublicationState::Prepared
                        );
                        assert_eq!(receipt.generation_id, generation.generation_id);
                        assert_eq!(receipt.recovered_primary_sha256, sha256_hex(original));
                        assert_eq!(
                            std::fs::read(&receipt.preserved_corrupt_primary_path)
                                .expect("read preserved primary before publication"),
                            corrupt
                        );
                    }
                    if step != failure {
                        return Ok(());
                    }
                    if step == RecoveryPublicationStep::PreparedProofWrite {
                        // A short write can leave an invalid receipt, but must
                        // never allow the primary replacement to proceed.
                        std::fs::write(&proof_path, b"{partial")?;
                    }
                    Err(std::io::Error::other(
                        "injected recovery publication failure",
                    ))
                },
            )
            .expect_err("injected I/O failure must fail recovery");

            let replaced = failure == RecoveryPublicationStep::CommittedProofPublication;
            #[cfg(unix)]
            let replaced = replaced || failure == RecoveryPublicationStep::PrimaryDirectorySync;
            assert_eq!(
                std::fs::read(&primary).expect("read primary after failure"),
                if replaced {
                    original.as_slice()
                } else {
                    corrupt
                },
                "publication state after {failure:?}: {error}"
            );
            if replaced {
                assert!(
                    error.contains("was replaced") || error.contains("replacement completed"),
                    "a post-rename failure must disclose the replaced primary: {error}"
                );
            } else {
                assert!(error.contains("primary not replaced"), "{error}");
            }
            let retained = std::fs::read(&proof_path).expect("read failed-attempt receipt");
            if failure == RecoveryPublicationStep::PreparedProofWrite {
                assert_eq!(retained, b"{partial");
            } else {
                let receipt: InPlaceRecoveryProof =
                    serde_json::from_slice(&retained).expect("read complete prepared receipt");
                assert_eq!(
                    receipt.publication_state,
                    InPlaceRecoveryPublicationState::Prepared,
                    "an incomplete attempt cannot certify committed publication"
                );
                assert_eq!(
                    receipt.preserved_corrupt_primary_sha256,
                    sha256_hex(corrupt)
                );
            }
            assert_eq!(
                read_generation_record(&primary).expect("generation remains intact"),
                generation
            );

            let committed = recover_sidecar_in_place(&primary, Some(&key), NOW + 1)
                .expect("retry with the same timestamp must reserve a different receipt");
            assert_eq!(
                committed.publication_state,
                InPlaceRecoveryPublicationState::Committed
            );
            assert_ne!(std::path::Path::new(&committed.proof_path), proof_path);
            assert_eq!(
                std::fs::read(&proof_path).expect("earlier attempt remains auditable"),
                retained
            );
            assert_eq!(std::fs::read(&primary).expect("repaired primary"), original);
        }
    }

    #[test]
    fn sidecar_publication_preserves_primary_through_hard_link_destinations() {
        for target_symbols in [false, true] {
            let dir = directory("hard-link");
            let primary = dir.join("snapshot.rdb");
            let bytes = b"durably committed primary bytes\0\xff";
            std::fs::write(&primary, bytes).expect("write primary");
            let (envelope, symbols) = sidecar_paths(&primary);
            let target = if target_symbols { &symbols } else { &envelope };
            std::fs::hard_link(&primary, target).expect("link sidecar path to primary");

            write_sidecar(&primary, "state", 4, 128, NOW).expect("publish sidecars");

            assert_eq!(std::fs::read(&primary).expect("read primary"), bytes);
            verify_sidecar_gate(&primary, NOW).expect("sidecars match the untouched primary");
            assert_ne!(std::fs::read(target).expect("read sidecar"), bytes);
        }
    }

    #[test]
    #[cfg(unix)]
    fn sidecar_publication_replaces_symlinks_without_following_them() {
        use std::os::unix::fs::symlink;

        for target_symbols in [false, true] {
            let dir = directory("symlink");
            let primary = dir.join("snapshot.rdb");
            let bytes = b"committed primary must survive auxiliary publication";
            std::fs::write(&primary, bytes).expect("write primary");
            let (envelope, symbols) = sidecar_paths(&primary);
            let target = if target_symbols { &symbols } else { &envelope };
            symlink(&primary, target).expect("symlink sidecar path to primary");

            write_sidecar(&primary, "state", 4, 128, NOW).expect("publish sidecars");

            assert_eq!(std::fs::read(&primary).expect("read primary"), bytes);
            assert!(
                std::fs::symlink_metadata(target)
                    .expect("stat replaced sidecar")
                    .is_file()
            );
            verify_sidecar_gate(&primary, NOW).expect("new sidecars verify");
        }
    }

    #[test]
    #[cfg(unix)]
    fn sidecar_publication_rejects_primary_symlinks_through_a_destination() {
        use std::os::unix::fs::symlink;

        for target_symbols in [false, true] {
            for chained in [false, true] {
                let dir = directory("primary-symlink");
                let primary = dir.join("snapshot.rdb");
                let bytes = b"primary content stored at a conflicting destination";
                let (envelope, symbols) = sidecar_paths(&primary);
                let target = if target_symbols { &symbols } else { &envelope };
                let other = if target_symbols { &envelope } else { &symbols };
                if chained {
                    let source = dir.join("source.rdb");
                    std::fs::write(&source, bytes).expect("write terminal primary target");
                    symlink(&source, target).expect("link sidecar destination to source");
                } else {
                    std::fs::write(target, bytes).expect("write primary target");
                }
                symlink(target, &primary).expect("symlink primary to destination");

                let error = write_sidecar(&primary, "state", 4, 128, NOW)
                    .expect_err("publication would replace source bytes");

                assert!(error.contains("is a symlink"), "{error}");
                assert_eq!(std::fs::read(&primary).expect("read primary"), bytes);
                assert_eq!(std::fs::read(target).expect("read primary target"), bytes);
                assert!(
                    !other.exists(),
                    "no sidecar may be published on alias failure"
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn sidecar_scrub_preserves_linked_envelopes_when_clean_or_recovered() {
        use std::os::unix::fs::symlink;

        for damage in [false, true] {
            for symbolic_link in [false, true] {
                let dir = directory("scrub-links");
                let primary = dir.join("snapshot.rdb");
                let bytes = b"primary data used by the real RaptorQ decoder";
                std::fs::write(&primary, bytes).expect("write primary");
                let (_, envelope, symbols_path) =
                    write_sidecar(&primary, "state", 4, 128, NOW).expect("write sidecars");
                let retained = dir.join("retained-envelope.json");
                if symbolic_link {
                    std::fs::rename(&envelope, &retained).expect("retain original envelope");
                    symlink(&retained, &envelope).expect("link published envelope");
                } else {
                    std::fs::hard_link(&envelope, &retained).expect("retain envelope hard link");
                }
                let original = std::fs::read(&retained).expect("read retained envelope");
                if damage {
                    let (_, mut packets) = read_sidecar(&primary).expect("read symbols");
                    packets.remove(0);
                    std::fs::write(&symbols_path, serialize_symbol_stream(&packets))
                        .expect("erase one source symbol");
                }

                let outcome = scrub_sidecar(&primary, NOW + 1_000).expect("scrub sidecars");

                assert_eq!(
                    matches!(outcome, ScrubOutcome::Recovered { .. }),
                    damage,
                    "unexpected scrub outcome: {outcome:?}"
                );
                assert_eq!(std::fs::read(&primary).expect("read primary"), bytes);
                assert_eq!(std::fs::read(&retained).expect("read retained"), original);
                let (updated, _) = read_sidecar(&primary).expect("read updated sidecars");
                assert_eq!(updated.scrub.last_ok_unix_ms, NOW + 1_000);
                assert_eq!(updated.decode_proofs.len(), usize::from(damage));
                verify_sidecar_gate(&primary, NOW + 2_000).expect("scrubbed sidecars verify");
            }
        }
    }

    #[test]
    fn sidecar_staging_failures_retain_previous_file_and_failed_bytes() {
        for partial in [true, false] {
            let dir = directory("staging-failure");
            let target = dir.join("snapshot.rdb.envelope.json");
            let previous = b"previous complete envelope";
            std::fs::write(&target, previous).expect("write previous destination");
            let attempted = if partial {
                &b"partial"[..]
            } else {
                &b"complete replacement awaiting sync"[..]
            };

            let error = write_sidecar_file_atomically_with(&target, |file| {
                file.write_all(attempted)?;
                Err(std::io::Error::other(if partial {
                    "injected write failure"
                } else {
                    "injected sync failure"
                }))
            })
            .expect_err("failed staging cannot publish");

            assert!(error.contains("staging file retained"), "{error}");
            assert_eq!(std::fs::read(&target).expect("read previous"), previous);
            let staging: Vec<_> = std::fs::read_dir(&dir)
                .expect("list retained files")
                .map(|entry| entry.expect("directory entry").path())
                .filter(|path| path != &target)
                .collect();
            assert_eq!(staging.len(), 1);
            assert_eq!(
                std::fs::read(&staging[0]).expect("read failed staging"),
                attempted
            );

            write_sidecar_file_atomically(&target, b"successful retry").expect("retry publication");
            assert_eq!(
                std::fs::read(&target).expect("read retry"),
                b"successful retry"
            );
            assert_eq!(
                std::fs::read(&staging[0]).expect("retained failure"),
                attempted
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn sidecar_staging_skips_existing_files_links_and_the_destination_name() {
        use std::os::unix::fs::symlink;

        let dir = directory("staging-collisions");
        let candidate = |id| dir.join(format!(".frankenredis-fec-{}-{id}.tmp", std::process::id()));
        let primary = dir.join("snapshot.rdb");
        std::fs::write(&primary, b"committed primary").expect("write primary");
        std::fs::write(candidate(0), b"unrelated staging file").expect("seed collision");
        symlink(&primary, candidate(1)).expect("seed symlink collision");
        let destination = candidate(2);

        let (staging, file) =
            create_sidecar_staging_file(&destination, &AtomicU64::new(0)).expect("unused staging");

        assert_eq!(staging, candidate(3));
        assert!(
            !destination.exists(),
            "staging must not expose the destination"
        );
        assert_eq!(
            std::fs::read(candidate(0)).expect("read collision"),
            b"unrelated staging file"
        );
        assert!(
            std::fs::symlink_metadata(candidate(1))
                .expect("stat collision")
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(&primary).expect("read primary"),
            b"committed primary"
        );
        drop(file);
    }

    #[test]
    fn sidecar_publication_failure_preserves_existing_directory() {
        let dir = directory("rename-failure");
        let target = dir.join("snapshot.rdb.symbols");
        std::fs::create_dir(&target).expect("create existing directory");
        let sentinel = target.join("operator-data");
        std::fs::write(&sentinel, b"retain this file").expect("write sentinel");

        let error = write_sidecar_file_atomically(&target, b"complete symbols")
            .expect_err("cannot replace a directory with a file");

        assert!(error.contains("publish sidecar"), "{error}");
        assert!(error.contains("staging file retained"), "{error}");
        assert_eq!(
            std::fs::read(sentinel).expect("read sentinel"),
            b"retain this file"
        );
        let staging: Vec<_> = std::fs::read_dir(&dir)
            .expect("list retained files")
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| path != &target)
            .collect();
        assert_eq!(staging.len(), 1);
        assert_eq!(
            std::fs::read(&staging[0]).expect("read staging"),
            b"complete symbols"
        );
    }

    #[test]
    #[cfg(unix)]
    fn sidecar_paths_preserve_non_utf8_artifact_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = directory("non-utf8");
        let lossy = dir.join("snapshot-\u{fffd}.rdb");
        let (unrelated_envelope, unrelated_symbols) = sidecar_paths(&lossy);
        std::fs::write(&unrelated_envelope, b"unrelated envelope").expect("write sentinel");
        std::fs::write(&unrelated_symbols, b"unrelated symbols").expect("write sentinel");

        let first = dir.join(OsString::from_vec(b"snapshot-\x80.rdb".to_vec()));
        let second = dir.join(OsString::from_vec(b"snapshot-\x81.rdb".to_vec()));
        for (path, bytes) in [
            (&first, &b"first dataset"[..]),
            (&second, &b"second dataset"[..]),
        ] {
            std::fs::write(path, bytes).expect("write non-UTF8 primary");
            write_sidecar(path, "state", 4, 128, NOW).expect("write independent sidecars");
        }

        assert_ne!(sidecar_paths(&first), sidecar_paths(&second));
        verify_sidecar_gate(&first, NOW).expect("first sidecars verify");
        verify_sidecar_gate(&second, NOW).expect("second sidecars verify");
        assert_eq!(
            std::fs::read(unrelated_envelope).expect("read sentinel"),
            b"unrelated envelope"
        );
        assert_eq!(
            std::fs::read(unrelated_symbols).expect("read sentinel"),
            b"unrelated symbols"
        );
        assert_eq!(
            corrupt_backup_path(&first).file_name(),
            Some(OsString::from_vec(b"snapshot-\x80.rdb.corrupt".to_vec()).as_os_str())
        );
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    const NOW: u64 = 1_788_700_000_000;

    #[test]
    fn reader_hash_matches_empty_short_and_multi_buffer_sources() {
        for data in [Vec::new(), b"abc".to_vec(), vec![0x5a; 150_000]] {
            let (length, hash) = sha256_reader(data.as_slice()).expect("hash reader");
            assert_eq!(length, data.len() as u64);
            assert_eq!(hash, sha256_hex(&data));
        }
        let (_, hash) = sha256_reader(&b"abc"[..]).expect("known SHA-256 vector");
        assert_eq!(
            hash,
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn reader_hash_retries_interruptions_and_propagates_read_errors() {
        struct InterruptOnce {
            interrupted: bool,
            remaining: &'static [u8],
        }
        impl std::io::Read for InterruptOnce {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                std::io::Read::read(&mut self.remaining, output)
            }
        }
        let (length, hash) = sha256_reader(InterruptOnce {
            interrupted: false,
            remaining: b"complete input",
        })
        .expect("retry interrupted read");
        assert_eq!(length, 14);
        assert_eq!(hash, sha256_hex(b"complete input"));

        struct BrokenReader;
        impl std::io::Read for BrokenReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::PermissionDenied.into())
            }
        }
        let error = sha256_reader(BrokenReader).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn preflight_checks_both_sides_of_the_255_source_block_limit() {
        let max_len = 14_382_765_usize * 512;
        let parameters = encoding_parameters(max_len, 4, 512).expect("largest supported layout");

        assert_eq!(parameters.oti.source_blocks(), 255);
        assert_eq!(parameters.oti.transfer_length(), max_len as u64);
        assert_eq!(parameters.source_symbols, 14_382_765);
        assert_eq!(parameters.total_repair_symbols, 1_020);
        assert_eq!(parameters.padding, 0);

        let error = encoding_parameters(max_len + 1, 4, 512).unwrap_err();
        assert!(error.contains("255 source blocks"), "{error}");
        assert!(encoding_parameters(max_len + 512, 4, 512).is_err());
    }

    #[test]
    fn preflight_uses_the_aligned_symbol_size_at_the_block_limit() {
        let max_len = 14_382_765_usize * 64;
        let parameters = encoding_parameters(max_len, 4, 65).expect("aligned supported layout");

        assert_eq!(parameters.oti.symbol_size(), 64);
        assert_eq!(parameters.oti.source_blocks(), 255);
        assert_eq!(parameters.source_symbols, 14_382_765);
        assert_eq!(parameters.padding, 0);

        let error = encoding_parameters(max_len + 1, 4, 65).unwrap_err();
        assert!(error.contains("255 source blocks"), "{error}");
    }

    #[test]
    fn preflight_counts_the_repair_budget_for_every_source_block() {
        let parameters =
            encoding_parameters(56_404 * 8, 4, 8).expect("two source blocks without encoding");

        assert_eq!(parameters.oti.source_blocks(), 2);
        assert_eq!(parameters.source_symbols, 56_404);
        assert_eq!(parameters.repairs_per_block, 4);
        assert_eq!(parameters.total_repair_symbols, 8);
        assert_eq!(parameters.padding, 0);
    }

    #[test]
    fn preflight_checks_the_last_24_bit_repair_id() {
        // A one-symbol source block extends to K'=10. Repair IDs start
        // there, so 2^24-10 repairs end exactly at the largest valid ID.
        let max_repairs = (1_usize << 24) - 10;
        let parameters =
            encoding_parameters(1, max_repairs, 1).expect("largest supported repair budget");

        assert_eq!(parameters.source_symbols, 1);
        assert_eq!(parameters.repairs_per_block as usize, max_repairs);
        assert_eq!(parameters.total_repair_symbols as usize, max_repairs);
        assert!(encoding_parameters(1, max_repairs + 1, 1).is_err());
    }

    #[test]
    fn preflight_rejects_padding_overflow_and_invalid_parameters() {
        assert!(encoding_parameters(usize::MAX, 4, 512).is_err());
        assert!(encoding_parameters(1, usize::MAX, 128).is_err());
        assert!(encoding_parameters(1, 0, 128).is_err());
        assert!(encoding_parameters(1, 4, 0).is_err());

        // These public calls must return errors without reaching the
        // codec's assertions or allocating the requested repair budget.
        assert!(encode_artifact("large-budget", "test", b"x", usize::MAX, 128, NOW).is_err());
        assert!(encode_artifact("zero-budget", "test", b"x", 0, 128, NOW).is_err());
        assert!(encode_artifact("zero-symbol", "test", b"x", 4, 0, NOW).is_err());
    }

    #[test]
    fn empty_artifact_round_trips_through_the_real_codec() {
        let encoded = encode_artifact("empty", "test", b"", 4, 128, NOW).expect("encode empty");

        assert_eq!(encoded.envelope.padding, 128);
        assert_eq!(encoded.envelope.raptorq.k, 1);
        assert_eq!(encoded.envelope.raptorq.repair_symbols, 4);
        assert_eq!(encoded.symbols.len(), 5);
        assert!(encoded.envelope.raptorq.overhead_ratio.is_finite());
        assert!(matches!(
            scrub(&encoded.envelope, &encoded.symbols, NOW),
            ScrubOutcome::Clean
        ));

        let (source, proof) = decode_artifact(&encoded.envelope, &encoded.symbols, "empty", NOW)
            .expect("decode empty");
        assert!(source.is_empty());
        assert_eq!(proof.proof_hash, sha256_hex(b""));
    }

    #[test]
    fn unaligned_packet_limit_records_actual_symbol_size_and_round_trips() {
        let data = vec![0xa5; 66];
        let encoded =
            encode_artifact("aligned", "test", &data, 4, 65, NOW).expect("encode aligned symbols");
        let oti = ObjectTransmissionInformation::deserialize(&encoded.envelope.oti);

        assert_eq!(encoded.envelope.symbol_size, 64);
        assert_eq!(oti.symbol_size(), 64);
        assert_eq!(oti.transfer_length(), 128);
        assert_eq!(encoded.envelope.padding, 62);
        assert_eq!(encoded.envelope.raptorq.k, 2);
        assert_eq!(encoded.envelope.raptorq.repair_symbols, 4);
        assert_eq!(encoded.symbols.len(), 6);
        assert!(
            encoded
                .symbols
                .iter()
                .all(|packet| packet.data().len() == 64)
        );

        let (source, _) =
            decode_artifact(&encoded.envelope, &encoded.symbols, "aligned", NOW).expect("decode");
        assert_eq!(source, data);
    }

    #[test]
    fn streaming_sha256_matches_one_shot_across_chunk_splits() {
        let payload: Vec<u8> = (0..4096_u32).map(|i| i.wrapping_mul(31) as u8).collect();
        let expected = sha256_hex(&payload);
        for chunk_size in [1usize, 7, 63, 64, 65, 513] {
            let mut hasher = StreamingSha256::new();
            for chunk in payload.chunks(chunk_size) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize_hex(), expected);
        }
    }
}
