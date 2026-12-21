#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(feature = "upstream-stream-rdb")]
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fr_config::SensitiveFile::Persistence;
use fr_protocol::{RespFrame, RespParseError};

pub mod listpack;
#[allow(dead_code)]
pub(crate) mod rdb_stream;
pub use rdb_stream::{StreamListpacks3Writer, StreamOut, UpstreamStreamSkeleton};
pub mod startup_recovery;
pub mod ziplist;

/// Render `value`'s decimal ASCII RIGHT-aligned into `dst`, returning the start index.
///
/// (frankenredis-qj6jn) The in-place form. `decimal_i64_scratch` returns `([u8; 20], usize)` BY
/// VALUE, so its only listpack caller — which stores that buffer straight into a struct field —
/// paid for the 28-byte return slot and the move out of it, plus a call frame, on EVERY integer
/// entry decoded. Callgrind charged `decimal_i64_scratch` 6,000 instr/key, 20.00 per element, on
/// a 300-integer list RESTORE, for work that is a zero-fill and a call to `write_u64_digits`.
/// Writing into the caller's buffer removes the return slot; the buffer that will be KEPT is the
/// buffer that gets written.
pub(crate) fn decimal_i64_into(dst: &mut [u8; 20], value: i64) -> usize {
    if (0..10).contains(&value) {
        dst[19] = b'0' + value as u8;
        return 19;
    }
    let end = dst.len();
    let mut start = fr_protocol::write_u64_digits(dst, end, value.unsigned_abs());
    if value < 0 {
        start -= 1;
        dst[start] = b'-';
    }
    start
}

pub(crate) fn decimal_i64_scratch(value: i64) -> ([u8; 20], usize) {
    let mut scratch = [0u8; 20];
    let start = decimal_i64_into(&mut scratch, value);
    (scratch, start)
}

#[inline]
pub(crate) const fn decimal_u64_len(n: u64) -> usize {
    if n < 10 {
        1
    } else if n < 100 {
        2
    } else if n < 1_000 {
        3
    } else if n < 10_000 {
        4
    } else if n < 100_000 {
        5
    } else if n < 1_000_000 {
        6
    } else if n < 10_000_000 {
        7
    } else if n < 100_000_000 {
        8
    } else if n < 1_000_000_000 {
        9
    } else if n < 10_000_000_000 {
        10
    } else if n < 100_000_000_000 {
        11
    } else if n < 1_000_000_000_000 {
        12
    } else if n < 10_000_000_000_000 {
        13
    } else if n < 100_000_000_000_000 {
        14
    } else if n < 1_000_000_000_000_000 {
        15
    } else if n < 10_000_000_000_000_000 {
        16
    } else if n < 100_000_000_000_000_000 {
        17
    } else if n < 1_000_000_000_000_000_000 {
        18
    } else if n < 10_000_000_000_000_000_000 {
        19
    } else {
        20
    }
}

#[inline]
#[must_use]
pub const fn decimal_i64_len(value: i64) -> usize {
    (value < 0) as usize + decimal_u64_len(value.unsigned_abs())
}

pub(crate) fn decimal_i64_bytes(value: i64) -> Vec<u8> {
    if (0..10).contains(&value) {
        return vec![b'0' + value as u8];
    }
    let (scratch, start) = decimal_i64_scratch(value);
    scratch[start..].to_vec()
}

thread_local! {
    static LZF_SCRATCH: RefCell<LzfScratch> = const { RefCell::new(LzfScratch::new()) };
    static LZF_OUT_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofRecord {
    pub argv: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofReplayRecord {
    pub record: AofRecord,
    pub start_offset: usize,
    pub end_offset: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AofReplayStream {
    pub rdb_preamble: Option<RdbDecodeResult>,
    pub records: Vec<AofReplayRecord>,
}

/// A live incremental writer and its exclusive recovery-generation authority.
///
/// Keep this session for as long as its append descriptor is cached. Sidecar
/// publication and in-place recovery must not snapshot or replace an active
/// incremental between flushes. Acquiring the guard and revoking older recovery
/// authority happens once per open, not once per command or append batch.
#[derive(Debug)]
pub struct AofAppendSession {
    path: PathBuf,
    file: std::fs::File,
    generation_guard: fr_fec::ArtifactGenerationGuard,
}

impl AofAppendSession {
    /// Open an existing committed incremental. A missing or replaced file must
    /// cause the caller to publish a fresh base; recreating it would discard
    /// writes that its manifest still promises to replay.
    pub fn open(path: &Path, expected_len: u64) -> Result<Self, PersistError> {
        let generation_guard = fr_fec::ArtifactGenerationGuard::acquire(path)
            .map_err(|error| PersistError::Io(std::io::Error::other(error)))?;
        let named = std::fs::symlink_metadata(path)?;
        if !named.is_file() || named.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "incremental AOF is not a regular file",
            )
            .into());
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)?;
        Persistence.inspect(&file);
        let session = Self {
            path: path.to_path_buf(),
            file,
            generation_guard,
        };
        session.verify_current(expected_len)?;
        // Only a pre-existing generation record needs a hash or durable
        // revocation. Holding the guard prevents another encoder from binding
        // a snapshot to this mutable file until the writer is closed.
        invalidate_recovery_generation_before_mutation(path, &session.generation_guard, || {
            fr_fec::sha256_reader(&session.file)
        })?;
        Ok(session)
    }

    /// Reject a cached descriptor after an out-of-band replacement or length
    /// change. In particular, fsync of an unlinked old inode cannot certify the
    /// current manifest's incremental file.
    pub fn verify_current(&self, expected_len: u64) -> Result<(), PersistError> {
        let named = std::fs::symlink_metadata(&self.path)?;
        let opened = self.file.metadata()?;
        if !named.is_file()
            || named.file_type().is_symlink()
            || !opened.is_file()
            || named.len() != expected_len
            || opened.len() != expected_len
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "incremental AOF changed while its append writer was active",
            )
            .into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if named.dev() != opened.dev() || named.ino() != opened.ino() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "incremental AOF was replaced while its append writer was active",
                )
                .into());
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn file(&self) -> &std::fs::File {
        &self.file
    }

    pub fn file_mut(&mut self) -> &mut std::fs::File {
        &mut self.file
    }
}

/// A validated EOF recovery boundary, staged separately from replay so callers
/// can reject semantic command errors before modifying the source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofTailTruncation {
    pub path: PathBuf,
    pub original_length: u64,
    pub valid_length: u64,
    /// SHA-256 of the exact bytes from which the recovery boundary was derived.
    /// Length alone cannot distinguish a replacement or an in-place rewrite.
    pub source_hash: String,
    /// Complete records in the unfinished MULTI, beginning with MULTI itself.
    /// The runtime must validate their command metadata without executing them
    /// before truncation; an unknown command is corruption, not an EOF.
    pub discarded_records: Vec<AofRecord>,
}

impl AofTailTruncation {
    /// Publish the recovered prefix only if the opened file still contains the
    /// exact bytes validated by the loader. Hash through that same descriptor
    /// before truncating it, then sync before any client can append to it.
    pub fn apply_truncation(&self) -> Result<(), PersistError> {
        if self.valid_length >= self.original_length {
            return Err(PersistError::InvalidFrame);
        }
        let generation_guard = fr_fec::ArtifactGenerationGuard::acquire(&self.path)
            .map_err(|error| PersistError::Io(std::io::Error::other(error)))?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)?;
        Persistence.inspect(&file);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != self.original_length {
            return Err(PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AOF changed after its recovery boundary was validated",
            )));
        }
        // A bounded reader also detects an append without following an
        // ever-growing file. Streaming keeps recovery memory independent of
        // AOF size, and a read error leaves the source untouched.
        let (length, source_hash) =
            fr_fec::sha256_reader((&mut file).take(self.original_length.saturating_add(1)))?;
        if length != self.original_length
            || source_hash != self.source_hash
            || file.metadata()?.len() != self.original_length
        {
            return Err(PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AOF changed after its recovery boundary was validated",
            )));
        }
        // A truncated legacy/base AOF can already have authenticated sidecars.
        // Revoke them before shortening it, or a later repair could resurrect
        // the discarded transaction/torn tail. Hash the prefix only when a
        // generation record exists, without allocating the entire AOF.
        invalidate_recovery_generation_before_mutation(&self.path, &generation_guard, || {
            std::io::Seek::rewind(&mut file)?;
            let identity = fr_fec::sha256_reader((&mut file).take(self.valid_length))?;
            if identity.0 != self.valid_length {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "AOF changed before its recovery boundary could be published",
                ));
            }
            Ok(identity)
        })?;
        file.set_len(self.valid_length)?;
        file.sync_all()?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofReplayTransactionTrim {
    pub records: Vec<AofReplayRecord>,
    pub truncated_from_offset: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AofReplaySegmentPosition {
    Final,
    NonFinal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AofReplayTailRepairPolicy {
    Disabled,
    BoundedFinalSegment { max_tail_bytes: usize },
    HardenedNonAllowlisted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AofReplayTailFailure {
    Parse(RespParseError),
    InvalidFrame,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofReplayTailRepair {
    pub records: Vec<AofReplayRecord>,
    pub truncated_from_offset: usize,
    pub truncated_bytes: usize,
    pub failure: AofReplayTailFailure,
    pub reason_code: &'static str,
    pub policy_reason_code: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofReplayTailFatal {
    pub records: Vec<AofReplayRecord>,
    pub failure_offset: usize,
    pub trailing_bytes: usize,
    pub failure: AofReplayTailFailure,
    pub reason_code: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AofReplayTailRepairOutcome {
    Clean { records: Vec<AofReplayRecord> },
    Repaired(AofReplayTailRepair),
    Fatal(AofReplayTailFatal),
}

#[derive(Debug)]
pub enum PersistError {
    InvalidFrame,
    Parse(RespParseError),
    Io(std::io::Error),
    ManifestParseViolation { line: usize, reason: &'static str },
    ManifestPathViolation { line: usize, file_name: String },
}

impl PartialEq for PersistError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::InvalidFrame, Self::InvalidFrame) => true,
            (Self::Parse(a), Self::Parse(b)) => a == b,
            (Self::Io(_), Self::Io(_)) => false, // I/O errors are not structurally comparable
            (
                Self::ManifestParseViolation {
                    line: left_line,
                    reason: left_reason,
                },
                Self::ManifestParseViolation {
                    line: right_line,
                    reason: right_reason,
                },
            ) => left_line == right_line && left_reason == right_reason,
            (
                Self::ManifestPathViolation {
                    line: left_line,
                    file_name: left_file_name,
                },
                Self::ManifestPathViolation {
                    line: right_line,
                    file_name: right_file_name,
                },
            ) => left_line == right_line && left_file_name == right_file_name,
            _ => false,
        }
    }
}

impl Eq for PersistError {}

impl From<RespParseError> for PersistError {
    fn from(value: RespParseError) -> Self {
        Self::Parse(value)
    }
}

impl From<std::io::Error> for PersistError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AofManifestFileType {
    Base,
    History,
    Incremental,
}

impl AofManifestFileType {
    fn from_manifest_token(token: &str, line: usize) -> Result<Self, PersistError> {
        let bytes = token.as_bytes();
        if bytes.len() != 1 {
            return Err(manifest_parse_error(line, "invalid file type"));
        }

        match bytes[0] {
            b'b' => Ok(Self::Base),
            b'h' => Ok(Self::History),
            b'i' => Ok(Self::Incremental),
            _ => Err(manifest_parse_error(line, "unknown file type")),
        }
    }

    const fn as_manifest_char(self) -> char {
        match self {
            Self::Base => 'b',
            Self::History => 'h',
            Self::Incremental => 'i',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AofManifestEntry {
    pub file_name: String,
    pub file_seq: u64,
    pub file_type: AofManifestFileType,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AofManifest {
    pub base: Option<AofManifestEntry>,
    pub history: Vec<AofManifestEntry>,
    pub incremental: Vec<AofManifestEntry>,
    pub curr_base_file_seq: u64,
    pub curr_incr_file_seq: u64,
}

impl AofManifest {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.base.is_none() && self.history.is_empty() && self.incremental.is_empty()
    }

    pub fn replay_entries(&self) -> impl Iterator<Item = &AofManifestEntry> {
        self.base.iter().chain(self.incremental.iter())
    }
}

const AOF_MANIFEST_MAX_LINE: usize = 1024;

fn manifest_parse_error(line: usize, reason: &'static str) -> PersistError {
    PersistError::ManifestParseViolation { line, reason }
}

#[must_use]
pub fn is_aof_manifest_basename(file_name: &str) -> bool {
    !file_name.is_empty()
        && !matches!(file_name, "." | "..")
        && !file_name.contains('/')
        && !file_name.contains('\\')
        && !file_name
            .bytes()
            .any(|byte| byte == 0 || byte.is_ascii_control())
}

pub fn parse_aof_manifest(input: &str) -> Result<AofManifest, PersistError> {
    let mut manifest = AofManifest::default();
    let mut max_incr_seq = 0_u64;
    // A repeated active filename would apply the same AOF commands twice,
    // potentially corrupting non-idempotent updates during restart.
    let mut replay_files = std::collections::HashSet::new();
    let mut saw_physical_line = false;

    for (index, raw_line) in input.lines().enumerate() {
        let line_number = index + 1;
        saw_physical_line = true;

        if raw_line.len() > AOF_MANIFEST_MAX_LINE {
            return Err(manifest_parse_error(line_number, "line too long"));
        }

        let line = raw_line.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'));
        if line.is_empty() || line.as_bytes().first() == Some(&b'#') {
            continue;
        }

        let argv = split_manifest_args(line)
            .ok_or_else(|| manifest_parse_error(line_number, "invalid manifest quoting"))?;
        if argv.len() < 6 || !argv.len().is_multiple_of(2) {
            return Err(manifest_parse_error(line_number, "invalid field count"));
        }

        let entry = parse_aof_manifest_entry(&argv, line_number)?;
        if entry.file_type != AofManifestFileType::History
            && !replay_files.insert(entry.file_name.clone())
        {
            return Err(manifest_parse_error(line_number, "duplicate replay file"));
        }
        match entry.file_type {
            AofManifestFileType::Base => {
                if manifest.base.is_some() {
                    return Err(manifest_parse_error(line_number, "duplicate base file"));
                }
                manifest.curr_base_file_seq = entry.file_seq;
                manifest.base = Some(entry);
            }
            AofManifestFileType::History => {
                manifest.history.push(entry);
            }
            AofManifestFileType::Incremental => {
                if entry.file_seq <= max_incr_seq {
                    return Err(manifest_parse_error(
                        line_number,
                        "non-monotonic incremental sequence",
                    ));
                }
                max_incr_seq = entry.file_seq;
                manifest.curr_incr_file_seq = entry.file_seq;
                manifest.incremental.push(entry);
            }
        }
    }

    if !saw_physical_line {
        return Err(manifest_parse_error(0, "empty manifest"));
    }

    // Reject manifests that contained only blank/comment lines and no actual entries.
    // Such manifests format to empty strings which then fail to reparse.
    if manifest.base.is_none() && manifest.history.is_empty() && manifest.incremental.is_empty() {
        return Err(manifest_parse_error(0, "empty manifest"));
    }

    Ok(manifest)
}

/// Read the committed manifest without substituting an adjacent FEC sidecar.
/// Sidecars are best-effort writes and may describe a superseded generation;
/// their hash binds their own source bytes, not the current primary's identity.
pub fn read_aof_manifest_file(path: &Path) -> Result<AofManifest, PersistError> {
    match Persistence.read(path) {
        Ok(bytes) => {
            let contents = std::str::from_utf8(&bytes).map_err(|_| PersistError::InvalidFrame)?;
            parse_aof_manifest(contents)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(AofManifest::default()),
        Err(error) => Err(PersistError::Io(error)),
    }
}

/// A loaded multi-part AOF (redis 7 `appendonlydir`): the base RDB payload
/// (present only when the base file is RDB-format) plus the ordered AOF command
/// records from an AOF-format base file followed by every incremental file.
/// (frankenredis-nvcby)
#[derive(Debug, Clone, Default)]
pub struct MultipartAofLoad {
    pub base_rdb_entries: Vec<RdbEntry>,
    pub base_rdb_functions: Vec<Vec<u8>>,
    pub records: Vec<AofRecord>,
    pub tail_truncation: Option<AofTailTruncation>,
}

/// Load a redis 7 multi-part AOF from its manifest file. Data files named in
/// the manifest are resolved relative to the manifest's directory; `history`
/// entries are skipped (they are superseded). The base format is detected by
/// content: RDB (including legacy AOF preambles) or a RESP command stream.
/// Incrementals are AOF streams. The result preserves replay
/// order: base RDB first, then base-AOF records (if any), then incr records.
/// Invalid primaries fail without modification: unversioned sidecars cannot
/// prove they belong to the committed AOF generation.
pub fn read_aof_manifest_dir(manifest_path: &Path) -> Result<MultipartAofLoad, PersistError> {
    read_aof_manifest_dir_with_truncation(manifest_path, false)
}

/// Read a multipart AOF, optionally staging recovery of an incomplete final
/// segment. Redis also permits recovery of a base file when it is the only
/// replay file. Missing files, damaged RDB data, malformed frames and incomplete
/// nonfinal segments remain fatal. This function never changes a file.
pub fn read_aof_manifest_dir_with_truncation(
    manifest_path: &Path,
    allow_truncated: bool,
) -> Result<MultipartAofLoad, PersistError> {
    let manifest = read_aof_manifest_file(manifest_path)?;
    let dir = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf);
    let mut out = MultipartAofLoad::default();
    let mut entries = manifest.replay_entries().peekable();
    while let Some(entry) = entries.next() {
        let entry_path = dir.join(&entry.file_name);
        let data = Persistence.read(&entry_path)?;
        if data.is_empty() {
            continue;
        }
        // Redis detects old-style RDB preambles by their bytes. A migrated
        // manifest may keep the legacy base filename "appendonly.aof".
        let allow_tail = allow_truncated && entries.peek().is_none();
        let decoded = decode_aof_for_recovery(
            &data,
            allow_tail,
            entry.file_type == AofManifestFileType::Base,
        )?;
        if let Some(preamble) = decoded.replay.rdb_preamble {
            out.base_rdb_entries = preamble.entries;
            out.base_rdb_functions = preamble.functions;
        }
        if let Some(valid_length) = decoded.truncate_at {
            out.tail_truncation = Some(aof_tail_truncation_plan(
                &entry_path,
                &data,
                valid_length,
                decoded.discarded_records,
            )?);
        }
        out.records
            .extend(decoded.replay.records.into_iter().map(|entry| entry.record));
    }
    Ok(out)
}

/// Encoded base of a Redis 7 multipart AOF. The format is explicit because an
/// empty RESP base is valid and its filename must still end in `.base.aof`.
#[derive(Debug, Clone, Copy)]
pub enum AofBase<'a> {
    Rdb(&'a [u8]),
    Resp(&'a [u8]),
}

impl<'a> AofBase<'a> {
    #[must_use]
    pub const fn bytes(self) -> &'a [u8] {
        match self {
            Self::Rdb(bytes) | Self::Resp(bytes) => bytes,
        }
    }

    const fn suffix(self) -> &'static str {
        match self {
            Self::Rdb(_) => "rdb",
            Self::Resp(_) => "aof",
        }
    }
}

/// A background rewrite's reserved generation and the manifest that keeps it
/// recoverable while its base is being written. Only the parent publishes the
/// final manifest; a child may write the reserved base but must never replace
/// the live history or the incremental file receiving new commands.
#[derive(Debug, Clone)]
pub struct AofRewriteGeneration {
    directory: PathBuf,
    basename: String,
    bridge_manifest: AofManifest,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AofRewriteSizes {
    pub base_bytes: u64,
    pub incremental_bytes: u64,
}

impl AofRewriteGeneration {
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[must_use]
    pub fn basename(&self) -> &str {
        &self.basename
    }

    #[must_use]
    pub fn incremental_path(&self) -> PathBuf {
        self.directory
            .join(format!("{}.{}.incr.aof", self.basename, self.sequence))
    }

    fn base_path(&self, rdb_preamble: bool) -> PathBuf {
        let suffix = if rdb_preamble { "rdb" } else { "aof" };
        self.directory
            .join(format!("{}.{}.base.{suffix}", self.basename, self.sequence))
    }

    /// Reserved base path for this AOF rewrite generation.
    #[must_use]
    pub fn target_base_path(&self, rdb_preamble: bool) -> PathBuf {
        self.base_path(rdb_preamble)
    }

    /// Verify that the live manifest still matches this rewrite's bridge lease.
    pub fn check_manifest_lease(&self) -> Result<(), PersistError> {
        self.validate_manifest_lease()
    }

    fn validate_manifest_lease(&self) -> Result<(), PersistError> {
        let manifest_path = self.directory.join(format!("{}.manifest", self.basename));
        if read_aof_manifest_file(&manifest_path)? != self.bridge_manifest {
            return Err(PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AOF manifest changed while its background rewrite was running",
            )));
        }
        Ok(())
    }

    /// Write only the new base, using the dataset captured when the parent
    /// rotated the incremental file. Sidecar generation runs here too, keeping
    /// the potentially large repair-symbol work out of the parent's event loop.
    pub fn write_base(
        &self,
        base: AofBase<'_>,
        with_sidecar: bool,
        now_unix_ms: u64,
    ) -> Result<(), PersistError> {
        self.validate_manifest_lease()?;
        let path = self.base_path(matches!(base, AofBase::Rdb(_)));
        write_rdb_bytes_atomically(&path, base.bytes())?;
        if with_sidecar {
            write_sidecar_best_effort(&path, base.bytes(), now_unix_ms);
        }
        Ok(())
    }

    /// Publish the child's completed base together with the parent's current
    /// incremental file. The caller must first flush all effects preceding the
    /// publication boundary to that incremental file and confirm child success.
    ///
    /// A failed publication can leave either manifest on disk. Both name the
    /// same current incremental file, so the parent can keep appending to it;
    /// it must retain older files until a publication is known to have succeeded.
    pub fn complete(
        &self,
        rdb_preamble: bool,
        with_sidecar: bool,
        now_unix_ms: u64,
    ) -> Result<AofRewriteSizes, PersistError> {
        self.complete_with_sync(
            rdb_preamble,
            with_sidecar,
            now_unix_ms,
            std::fs::File::sync_all,
        )
    }

    fn complete_with_sync(
        &self,
        rdb_preamble: bool,
        with_sidecar: bool,
        now_unix_ms: u64,
        sync_incremental: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> Result<AofRewriteSizes, PersistError> {
        self.validate_manifest_lease()?;
        let base_path = self.base_path(rdb_preamble);
        let base_file = Persistence.open(&base_path)?;
        let base_metadata = base_file.metadata()?;
        let incremental = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.incremental_path())?;
        Persistence.inspect(&incremental);
        let incremental_metadata = incremental.metadata()?;
        if !base_metadata.is_file() || !incremental_metadata.is_file() {
            return Err(PersistError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AOF rewrite requires regular base and incremental files",
            )));
        }
        base_file.sync_all()?;
        sync_incremental(&incremental)?;
        // The sync may block. Recheck the generation before changing its
        // authority so an intervening rewrite/reload cannot be overwritten.
        self.validate_manifest_lease()?;
        let suffix = if rdb_preamble { "rdb" } else { "aof" };
        let manifest = AofManifest {
            base: Some(AofManifestEntry {
                file_name: format!("{}.{}.base.{suffix}", self.basename, self.sequence),
                file_seq: self.sequence,
                file_type: AofManifestFileType::Base,
            }),
            history: Vec::new(),
            incremental: vec![AofManifestEntry {
                file_name: format!("{}.{}.incr.aof", self.basename, self.sequence),
                file_seq: self.sequence,
                file_type: AofManifestFileType::Incremental,
            }],
            curr_base_file_seq: self.sequence,
            curr_incr_file_seq: self.sequence,
        };
        let manifest_bytes = format_aof_manifest(&manifest);
        publish_aof_manifest(
            &self.directory,
            &self.basename,
            manifest_bytes.as_bytes(),
            std::fs::File::sync_all,
        )?;
        if with_sidecar {
            let path = self.directory.join(format!("{}.manifest", self.basename));
            write_sidecar_best_effort(&path, manifest_bytes.as_bytes(), now_unix_ms);
        }
        Ok(AofRewriteSizes {
            base_bytes: base_metadata.len(),
            incremental_bytes: incremental_metadata.len(),
        })
    }
}

/// Reserve a fresh incremental file and durably add it to the current
/// manifest before a background snapshot starts. The old base and every old
/// incremental remain loadable until the parent publishes the completed base.
/// Repeated failed rewrites therefore preserve the complete ordered history.
///
/// No existing file is truncated, including orphan files from a prior failed
/// attempt. The returned sequence may exceed `minimum_sequence`. An absent
/// manifest is supported for a rewrite requested while persistence is disabled;
/// callers enabling persistence must establish a durable baseline before
/// acknowledging writes, since the new base does not exist yet.
pub fn rotate_aof_incremental(
    dir: &Path,
    basename: &str,
    minimum_sequence: u64,
) -> Result<AofRewriteGeneration, PersistError> {
    rotate_aof_incremental_with_sidecar(dir, basename, minimum_sequence, false, 0)
}

/// Like [`rotate_aof_incremental`], and when `with_sidecar` is true seals all
/// now-immutable prior incremental segments (if non-empty and not already bound
/// to an enabled generation) plus the updated AOF manifest with authenticated
/// RaptorQ v2 (`raptorq-2.x-rfc6330`) sidecars (spec §9/§19).
///
/// The caller must drop any open [`AofAppendSession`] on the previous
/// incremental before calling so exclusive generation authority transfers
/// cleanly to the sidecar encoder.
pub fn rotate_aof_incremental_with_sidecar(
    dir: &Path,
    basename: &str,
    minimum_sequence: u64,
    with_sidecar: bool,
    now_unix_ms: u64,
) -> Result<AofRewriteGeneration, PersistError> {
    if !is_aof_manifest_basename(basename) || matches!(basename, "." | "..") {
        return Err(PersistError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid AOF rewrite basename",
        )));
    }
    std::fs::create_dir_all(dir)?;
    let manifest_path = dir.join(format!("{basename}.manifest"));
    let previous_manifest = read_aof_manifest_file(&manifest_path)?;
    let mut manifest = previous_manifest.clone();
    let maximum_sequence = manifest
        .base
        .iter()
        .chain(manifest.history.iter())
        .chain(manifest.incremental.iter())
        .map(|entry| entry.file_seq)
        .max()
        .unwrap_or(0);
    let sequence_overflow = || {
        PersistError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "AOF rewrite sequence exhausted",
        ))
    };
    let mut sequence = maximum_sequence
        .checked_add(1)
        .ok_or_else(sequence_overflow)?
        .max(minimum_sequence);
    loop {
        // Orphan data and recovery metadata both reserve their sequence. A
        // missing primary can still have authenticated sidecars: recreating an
        // empty incremental at that path would make the old stream recoverable
        // again before the first append revokes its authority.
        let mut generation_exists = false;
        for suffix in ["base.rdb", "base.aof", "incr.aof"] {
            let artifact_path = dir.join(format!("{basename}.{sequence}.{suffix}"));
            let generation_path = fr_fec::generation_path(&artifact_path);
            for occupied_path in [artifact_path, generation_path] {
                match std::fs::symlink_metadata(occupied_path) {
                    Ok(_) => generation_exists = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if generation_exists {
            sequence = sequence.checked_add(1).ok_or_else(sequence_overflow)?;
            continue;
        }
        let file_name = format!("{basename}.{sequence}.incr.aof");
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&file_name))
        {
            Ok(file) => {
                Persistence.inspect(&file);
                file.sync_all()?;
                if read_aof_manifest_file(&manifest_path)? != previous_manifest {
                    return Err(PersistError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "AOF manifest changed while reserving a new incremental file",
                    )));
                }
                manifest.incremental.push(AofManifestEntry {
                    file_name,
                    file_seq: sequence,
                    file_type: AofManifestFileType::Incremental,
                });
                manifest.curr_incr_file_seq = sequence;
                let manifest_bytes = format_aof_manifest(&manifest);
                publish_aof_manifest(
                    dir,
                    basename,
                    manifest_bytes.as_bytes(),
                    std::fs::File::sync_all,
                )?;
                if with_sidecar {
                    // Commit the manifest first; sealing now-immutable previous
                    // incrementals and refreshing the manifest sidecar is best
                    // effort so auxiliary I/O never rolls back a committed rotation.
                    for prior in &previous_manifest.incremental {
                        let prior_path = dir.join(&prior.file_name);
                        let _ = seal_incremental_aof_if_unsealed(&prior_path, now_unix_ms);
                    }
                    write_sidecar_best_effort(
                        &manifest_path,
                        manifest_bytes.as_bytes(),
                        now_unix_ms,
                    );
                }
                return Ok(AofRewriteGeneration {
                    directory: dir.to_path_buf(),
                    basename: basename.to_string(),
                    bridge_manifest: manifest,
                    sequence,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                sequence = sequence.checked_add(1).ok_or_else(sequence_overflow)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Seal a closed incremental AOF segment with an authenticated RaptorQ v2
/// (`raptorq-2.x-rfc6330`) generation-bound sidecar using the default 12.5%
/// repair-symbol overhead ratio. Returns `Ok(false)` if the segment is empty
/// (no bytes to encode).
///
/// The caller must release any [`AofAppendSession`] lock on `incr_path` before
/// calling; active append writers hold the same exclusive generation guard.
pub fn seal_incremental_aof_with_sidecar(
    incr_path: &Path,
    now_unix_ms: u64,
) -> Result<bool, String> {
    seal_incremental_aof_with_sidecar_overhead(
        incr_path,
        fr_fec::DEFAULT_REPAIR_OVERHEAD_RATIO,
        now_unix_ms,
    )
}

/// Like [`seal_incremental_aof_with_sidecar`] with an explicit fractional
/// repair-symbol overhead ratio (e.g. `0.25` for 25% repair overhead).
pub fn seal_incremental_aof_with_sidecar_overhead(
    incr_path: &Path,
    overhead_ratio: f64,
    now_unix_ms: u64,
) -> Result<bool, String> {
    let meta = std::fs::symlink_metadata(incr_path).map_err(|error| {
        format!(
            "inspect incremental AOF {} before sealing: {error}",
            incr_path.display()
        )
    })?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(format!(
            "incremental AOF {} is not a regular file",
            incr_path.display()
        ));
    }
    let byte_len = meta.len();
    if byte_len == 0 {
        return Ok(false);
    }
    let symbol_size = 512_u16;
    let k = (byte_len as usize).div_ceil(symbol_size as usize);
    let repair_symbols = fr_fec::repair_symbol_count_for_overhead(k, overhead_ratio, 8, 128);
    let parent = incr_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let auth_key = fr_fec::load_or_create_generation_auth_key(parent)?;
    fr_fec::write_generation_bound_sidecar(
        incr_path,
        "state",
        repair_symbols,
        symbol_size,
        None,
        &auth_key,
        now_unix_ms,
    )?;
    Ok(true)
}

fn seal_incremental_aof_if_unsealed(incr_path: &Path, now_unix_ms: u64) -> Result<bool, String> {
    let meta = std::fs::symlink_metadata(incr_path).map_err(|error| {
        format!(
            "inspect incremental AOF {} before sealing: {error}",
            incr_path.display()
        )
    })?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() == 0 {
        return Ok(false);
    }
    let parent = incr_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (envelope_path, symbols_path) = fr_fec::sidecar_paths(incr_path);
    if let Ok(auth_key) = fr_fec::load_existing_generation_auth_key(parent)
        && let Ok(record) = fr_fec::read_authenticated_generation_record(incr_path, &auth_key)
        && record.fec_enabled
        && record.primary_len == meta.len()
        && envelope_path.is_file()
        && symbols_path.is_file()
    {
        return Ok(false);
    }
    seal_incremental_aof_with_sidecar(incr_path, now_unix_ms)
}

/// Write a redis 7 multi-part AOF (`appendonlydir`) into `dir`: a base RDB
/// snapshot or RESP command stream, an incremental AOF file, and their manifest.
///
/// Files are named `<basename>.<seq>.base.rdb` (or `.base.aof` for RESP),
/// `<basename>.<seq>.incr.aof`,
/// and `<basename>.manifest` — exactly the layout redis-server loads and the
/// inverse of [`read_aof_manifest_dir`]. The data files are written (atomically,
/// temp + rename + parent fsync) before the manifest, so a concurrent reader
/// never sees a manifest referencing a not-yet-present file. (frankenredis-aofw1)
pub fn write_aof_manifest_dir(
    dir: &Path,
    basename: &str,
    seq: u64,
    base: AofBase<'_>,
    incr_records: &[AofRecord],
) -> Result<(), PersistError> {
    std::fs::create_dir_all(dir).map_err(PersistError::Io)?;
    let base_file = format!("{basename}.{seq}.base.{}", base.suffix());
    let incr_file = format!("{basename}.{seq}.incr.aof");

    let base_path = dir.join(&base_file);
    write_file_atomically_without_dir_sync(&base_path, base.bytes())?;
    let empty_slice: &[u8] = &[];
    let incr_bytes = if incr_records.is_empty() {
        empty_slice
    } else {
        &encode_aof_stream(incr_records)
    };
    write_file_atomically_without_dir_sync(&dir.join(&incr_file), incr_bytes)?;

    let manifest = AofManifest {
        base: Some(AofManifestEntry {
            file_name: base_file,
            file_seq: seq,
            file_type: AofManifestFileType::Base,
        }),
        history: Vec::new(),
        incremental: vec![AofManifestEntry {
            file_name: incr_file,
            file_seq: seq,
            file_type: AofManifestFileType::Incremental,
        }],
        curr_base_file_seq: seq,
        curr_incr_file_seq: seq,
    };
    let manifest_bytes = format_aof_manifest(&manifest);
    publish_aof_manifest(
        dir,
        basename,
        manifest_bytes.as_bytes(),
        std::fs::File::sync_all,
    )?;
    Ok(())
}

/// Like [`write_aof_manifest_dir`] but generates RFC 6330 RaptorQ
/// durability sidecars (`.envelope.json` and `.symbols`) for the RDB or RESP base
/// and the AOF manifest (spec §9/§19).
pub fn write_aof_manifest_dir_with_sidecar(
    dir: &Path,
    basename: &str,
    seq: u64,
    base: AofBase<'_>,
    incr_records: &[AofRecord],
    now_unix_ms: u64,
) -> Result<(), PersistError> {
    std::fs::create_dir_all(dir).map_err(PersistError::Io)?;
    let base_file = format!("{basename}.{seq}.base.{}", base.suffix());
    let incr_file = format!("{basename}.{seq}.incr.aof");
    let base_path = dir.join(&base_file);

    write_rdb_bytes_atomically(&base_path, base.bytes())?;
    let empty_slice: &[u8] = &[];
    let incr_bytes = if incr_records.is_empty() {
        empty_slice
    } else {
        &encode_aof_stream(incr_records)
    };
    write_file_atomically_without_dir_sync(&dir.join(&incr_file), incr_bytes)?;

    let manifest = AofManifest {
        base: Some(AofManifestEntry {
            file_name: base_file,
            file_seq: seq,
            file_type: AofManifestFileType::Base,
        }),
        history: Vec::new(),
        incremental: vec![AofManifestEntry {
            file_name: incr_file,
            file_seq: seq,
            file_type: AofManifestFileType::Incremental,
        }],
        curr_base_file_seq: seq,
        curr_incr_file_seq: seq,
    };
    let manifest_path = dir.join(format!("{basename}.manifest"));
    let manifest_bytes = format_aof_manifest(&manifest);
    publish_aof_manifest(
        dir,
        basename,
        manifest_bytes.as_bytes(),
        std::fs::File::sync_all,
    )?;
    // Commit the complete AOF generation before attempting auxiliary writes.
    // Sidecar failures must not prevent the runtime advancing its current sequence.
    write_sidecar_best_effort(&base_path, base.bytes(), now_unix_ms);
    write_sidecar_best_effort(&manifest_path, manifest_bytes.as_bytes(), now_unix_ms);
    Ok(())
}

fn publish_aof_manifest(
    dir: &Path,
    basename: &str,
    manifest_bytes: &[u8],
    sync_generation_dir: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> Result<(), PersistError> {
    // Persist creation of the appendonly directory itself, then its base/incr
    // entries. sync_parent_dir(dir) alone syncs the directory ABOVE it: it
    // cannot make either data filename durable before the manifest is replaced.
    sync_parent_dir(dir)?;
    let generation_dir = std::fs::File::open(dir)?;
    sync_generation_dir(&generation_dir)?;
    // Publishing the manifest must follow the data-directory barrier. Otherwise
    // a crash can leave the new manifest durable while its data files are absent,
    // losing access even to the previously committed generation.
    write_rdb_bytes_atomically(&dir.join(format!("{basename}.manifest")), manifest_bytes)
}

#[must_use]
pub fn format_aof_manifest(manifest: &AofManifest) -> String {
    let mut out = String::new();
    if let Some(base) = &manifest.base {
        push_manifest_entry(&mut out, base);
    }
    for entry in &manifest.history {
        push_manifest_entry(&mut out, entry);
    }
    for entry in &manifest.incremental {
        push_manifest_entry(&mut out, entry);
    }
    out
}

fn parse_aof_manifest_entry(
    argv: &[String],
    line: usize,
) -> Result<AofManifestEntry, PersistError> {
    let mut file_name = None;
    let mut file_seq = None;
    let mut file_type = None;

    for pair in argv.as_chunks::<2>().0 {
        let key = pair[0].as_str();
        let value = pair[1].as_str();
        if key.eq_ignore_ascii_case("file") {
            if file_name.replace(value.to_string()).is_some() {
                return Err(manifest_parse_error(line, "duplicate file field"));
            }
        } else if key.eq_ignore_ascii_case("seq") {
            if file_seq
                .replace(parse_manifest_sequence(value, line)?)
                .is_some()
            {
                return Err(manifest_parse_error(line, "duplicate seq field"));
            }
        } else if key.eq_ignore_ascii_case("type")
            && file_type
                .replace(AofManifestFileType::from_manifest_token(value, line)?)
                .is_some()
        {
            return Err(manifest_parse_error(line, "duplicate type field"));
        }
    }

    let file_name = file_name.ok_or_else(|| manifest_parse_error(line, "missing file field"))?;
    if !is_aof_manifest_basename(&file_name) {
        return Err(PersistError::ManifestPathViolation { line, file_name });
    }

    Ok(AofManifestEntry {
        file_name,
        file_seq: file_seq.ok_or_else(|| manifest_parse_error(line, "missing seq field"))?,
        file_type: file_type.ok_or_else(|| manifest_parse_error(line, "missing type field"))?,
    })
}

fn parse_manifest_sequence(value: &str, line: usize) -> Result<u64, PersistError> {
    if value.is_empty()
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err(manifest_parse_error(line, "invalid seq field"));
    }
    let seq = value
        .parse::<u64>()
        .map_err(|_| manifest_parse_error(line, "invalid seq field"))?;
    if seq == 0 {
        return Err(manifest_parse_error(line, "invalid seq field"));
    }
    Ok(seq)
}

#[cfg_attr(feature = "bench-reference", inline(never))]
fn split_manifest_args(line: &str) -> Option<Vec<String>> {
    let bytes = line.as_bytes();
    let mut args = Vec::new();
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == bytes.len() {
            break;
        }

        let plain_start = cursor;
        while cursor < bytes.len()
            && bytes[cursor].is_ascii()
            && !bytes[cursor].is_ascii_whitespace()
            && !matches!(bytes[cursor], b'\'' | b'"' | b'\\')
        {
            cursor += 1;
        }
        if cursor == bytes.len() || bytes[cursor].is_ascii_whitespace() {
            args.push(line[plain_start..cursor].to_owned());
            continue;
        }
        cursor = plain_start;

        let mut arg = if matches!(bytes[cursor], b'\'' | b'"' | b'\\') {
            // The manifest reader caps each source line, so reserving its remaining bytes is
            // bounded. Historical non-ASCII expansion can still grow normally past this reserve.
            String::with_capacity(bytes.len() - plain_start)
        } else {
            String::new()
        };
        let mut quote = None;
        while cursor < bytes.len() {
            let clean_start = cursor;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                let is_boundary = if let Some(quote_byte) = quote {
                    byte == quote_byte || byte == b'\\' || !byte.is_ascii()
                } else {
                    byte.is_ascii_whitespace()
                        || matches!(byte, b'\'' | b'"' | b'\\')
                        || !byte.is_ascii()
                };
                if is_boundary {
                    break;
                }
                cursor += 1;
            }
            if cursor != clean_start {
                // Every byte in the run is ASCII, so both slice boundaries are exact UTF-8
                // boundaries. Non-ASCII bytes retain the byte-to-char fallback below.
                arg.push_str(&line[clean_start..cursor]);
                continue;
            }

            let byte = bytes[cursor];
            if let Some(quote_byte) = quote {
                if byte == quote_byte {
                    quote = None;
                    cursor += 1;
                    continue;
                }
                if byte == b'\\' {
                    cursor += 1;
                    let escaped = *bytes.get(cursor)?;
                    arg.push(unescape_manifest_byte(escaped));
                    cursor += 1;
                    continue;
                }
                arg.push(char::from(byte));
                cursor += 1;
                continue;
            }

            if byte.is_ascii_whitespace() {
                break;
            }
            if matches!(byte, b'\'' | b'"') {
                quote = Some(byte);
                cursor += 1;
                continue;
            }
            if byte == b'\\' {
                cursor += 1;
                let escaped = *bytes.get(cursor)?;
                arg.push(unescape_manifest_byte(escaped));
                cursor += 1;
                continue;
            }
            arg.push(char::from(byte));
            cursor += 1;
        }

        if quote.is_some() {
            return None;
        }
        args.push(arg);
    }

    Some(args)
}

#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_split_manifest_args_candidate(line: &str) -> Option<Vec<String>> {
    split_manifest_args(line)
}

#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_split_manifest_args_reference(line: &str) -> Option<Vec<String>> {
    let bytes = line.as_bytes();
    let mut args = Vec::new();
    let mut cursor = 0usize;

    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == bytes.len() {
            break;
        }

        let plain_start = cursor;
        while cursor < bytes.len()
            && bytes[cursor].is_ascii()
            && !bytes[cursor].is_ascii_whitespace()
            && !matches!(bytes[cursor], b'\'' | b'"' | b'\\')
        {
            cursor += 1;
        }
        if cursor == bytes.len() || bytes[cursor].is_ascii_whitespace() {
            args.push(line[plain_start..cursor].to_owned());
            continue;
        }
        cursor = plain_start;

        let mut arg = String::new();
        let mut quote = None;
        while cursor < bytes.len() {
            let clean_start = cursor;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                let is_boundary = if let Some(quote_byte) = quote {
                    byte == quote_byte || byte == b'\\' || !byte.is_ascii()
                } else {
                    byte.is_ascii_whitespace()
                        || matches!(byte, b'\'' | b'"' | b'\\')
                        || !byte.is_ascii()
                };
                if is_boundary {
                    break;
                }
                cursor += 1;
            }
            if cursor != clean_start {
                arg.push_str(&line[clean_start..cursor]);
                continue;
            }

            let byte = bytes[cursor];
            if let Some(quote_byte) = quote {
                if byte == quote_byte {
                    quote = None;
                    cursor += 1;
                    continue;
                }
                if byte == b'\\' {
                    cursor += 1;
                    let escaped = *bytes.get(cursor)?;
                    arg.push(unescape_manifest_byte(escaped));
                    cursor += 1;
                    continue;
                }
                arg.push(char::from(byte));
                cursor += 1;
                continue;
            }

            if byte.is_ascii_whitespace() {
                break;
            }
            if matches!(byte, b'\'' | b'"') {
                quote = Some(byte);
                cursor += 1;
                continue;
            }
            if byte == b'\\' {
                cursor += 1;
                let escaped = *bytes.get(cursor)?;
                arg.push(unescape_manifest_byte(escaped));
                cursor += 1;
                continue;
            }
            arg.push(char::from(byte));
            cursor += 1;
        }

        if quote.is_some() {
            return None;
        }
        args.push(arg);
    }

    Some(args)
}

fn unescape_manifest_byte(byte: u8) -> char {
    match byte {
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        other => char::from(other),
    }
}

fn push_manifest_entry(out: &mut String, entry: &AofManifestEntry) {
    out.push_str("file ");
    out.push_str(&format_manifest_file_name(&entry.file_name));
    out.push_str(" seq ");
    let mut buf = [0u8; 20];
    let pos = fr_protocol::write_u64_digits(&mut buf, 20, entry.file_seq);
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
    out.push_str(" type ");
    out.push(entry.file_type.as_manifest_char());
    out.push('\n');
}

fn format_manifest_file_name(file_name: &str) -> std::borrow::Cow<'_, str> {
    if file_name
        .bytes()
        .all(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b'"' | b'\'' | b'\\'))
    {
        return std::borrow::Cow::Borrowed(file_name);
    }

    let mut out = String::from("\"");
    for byte in file_name.bytes() {
        match byte {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            other => out.push(char::from(other)),
        }
    }
    out.push('"');
    std::borrow::Cow::Owned(out)
}

impl AofRecord {
    #[must_use]
    pub fn to_resp_frame(&self) -> RespFrame {
        let args = self
            .argv
            .iter()
            .map(|arg| RespFrame::BulkString(Some(arg.clone())))
            .collect();
        RespFrame::Array(Some(args))
    }

    /// Byte length of this record's RESP multibulk wire encoding, computed
    /// WITHOUT materializing the frame or the encoded bytes. Exactly equals
    /// `self.to_resp_frame().to_bytes().len()` (asserted in tests). The hot
    /// AOF/replication propagation path only needs this length for offset
    /// accounting; the prior `to_resp_frame().to_bytes().len()` cloned EVERY
    /// argument's bytes into a `Vec<RespFrame>` AND allocated+encoded the full
    /// wire `Vec<u8>` per write — for a replicated/AOF 256 KiB SET that is
    /// ~2× the value bytes copied solely to be counted and dropped. This is
    /// O(argc) arithmetic, zero allocation. (frankenredis-cc aofreclen)
    #[must_use]
    pub fn encoded_resp_len(&self) -> usize {
        // Decimal digit count, matching `push_usize`'s output width.
        fn decimal_len(n: usize) -> usize {
            if n == 0 { 1 } else { n.ilog10() as usize + 1 }
        }
        // Header: `*<argc>\r\n`
        let mut len = 1 + decimal_len(self.argv.len()) + 2;
        // Each element: `$<len>\r\n<bytes>\r\n`
        for arg in &self.argv {
            len += 1 + decimal_len(arg.len()) + 2 + arg.len() + 2;
        }
        len
    }

    pub fn from_resp_frame(frame: &RespFrame) -> Result<Self, PersistError> {
        let RespFrame::Array(Some(items)) = frame else {
            return Err(PersistError::InvalidFrame);
        };
        if items.is_empty() {
            return Err(PersistError::InvalidFrame);
        }
        let mut argv = Vec::with_capacity(items.len());
        for item in items {
            match item {
                RespFrame::BulkString(Some(bytes)) => argv.push(bytes.clone()),
                RespFrame::SimpleString(text) => argv.push(text.as_bytes().to_vec()),
                // `into_bytes()` reuses the `String`'s buffer (one alloc), matching
                // the owned twin's Integer arm; `as_bytes().to_vec()` allocated twice.
                RespFrame::Integer(n) => argv.push(n.to_string().into_bytes()),
                _ => return Err(PersistError::InvalidFrame),
            }
        }
        Ok(Self { argv })
    }

    /// Same as [`from_resp_frame`](Self::from_resp_frame) but CONSUMES the frame,
    /// MOVING each `BulkString`'s bytes into `argv` instead of cloning them. The
    /// AOF/replay decode path owns the freshly-parsed frame and drops it
    /// immediately, so cloning every argument out of it — on top of the copy the
    /// RESP parser already made into the frame — doubled the per-record byte copy
    /// on load (a 256 KiB SET value was copied twice). Byte-for-byte identical argv
    /// to `from_resp_frame`. (frankenredis-cc aofdec)
    pub fn from_resp_frame_owned(frame: RespFrame) -> Result<Self, PersistError> {
        let RespFrame::Array(Some(items)) = frame else {
            return Err(PersistError::InvalidFrame);
        };
        if items.is_empty() {
            return Err(PersistError::InvalidFrame);
        }
        let mut argv = Vec::with_capacity(items.len());
        for item in items {
            match item {
                RespFrame::BulkString(Some(bytes)) => argv.push(bytes),
                RespFrame::SimpleString(text) => argv.push(text.into_bytes()),
                RespFrame::Integer(n) => argv.push(n.to_string().into_bytes()),
                _ => return Err(PersistError::InvalidFrame),
            }
        }
        Ok(Self { argv })
    }
}

/// Encode a single command argv slice as a RESP multibulk record directly into `out`.
pub fn encode_aof_argv_into(out: &mut Vec<u8>, argv: &[Vec<u8>]) {
    fr_protocol::encode_aggregate_header(argv.len(), false, out);
    for arg in argv {
        fr_protocol::encode_bulk_string_slice(Some(arg), false, out);
    }
}

#[must_use]
pub fn encode_aof_stream(records: &[AofRecord]) -> Vec<u8> {
    // (CrimsonHawk) Encode each record's argv DIRECTLY as a RESP multibulk into `out`
    // via the borrow-encode helpers, instead of `record.to_resp_frame().to_bytes()`
    // which cloned every arg into a `RespFrame`, allocated a fresh `to_bytes` Vec, then
    // copied it into `out` (3 allocs+copies per record). Byte-identical to the
    // RespFrame::Array(BulkString…) form. Measured -67.6% (3.1x) on a 10k-record AOF
    // rewrite chunk (isolated A/B).
    // (aofpresize REJECTED 2026-07-12) Pre-sizing `out` to sum(encoded_resp_len) MEASURED a
    // regression (~0.8x, below null p5): mimalloc reallocs the growing buffer cheaply (often
    // in-place), so the sizing pass costs more than the elided reallocs save. Left growing.
    let mut out = Vec::new();
    for record in records {
        fr_protocol::encode_aggregate_header(record.argv.len(), false, &mut out);
        for arg in &record.argv {
            fr_protocol::encode_bulk_string_slice(Some(arg), false, &mut out);
        }
    }
    out
}

/// Encode only the LAST `tail_bytes` bytes of `encode_aof_stream(records)`,
/// walking from the END so the cost is O(records in the tail), NOT O(backlog).
/// Byte-for-byte identical to
/// `encode_aof_stream(records)[len-tail_bytes..]` (asserted in tests).
///
/// The replica feed re-derived the tail every event-loop iteration by encoding the
/// ENTIRE backlog and slicing — O(backlog) work to ship O(one record) when a
/// caught-up replica is one write behind, i.e. O(n²) across a replicated write
/// stream. Replication offsets advance by whole records (alloc-free
/// `encoded_resp_len`), so summing record lengths backward until they cover
/// `tail_bytes` finds the start record in O(tail) — O(1) for a caught-up replica
/// — and only those records are encoded. (frankenredis-cc aoftail)
#[must_use]
pub fn encode_aof_stream_tail_bytes(records: &[AofRecord], tail_bytes: usize) -> Vec<u8> {
    // Walk back from the end, accumulating alloc-free per-record lengths until they
    // cover `tail_bytes`. `records[idx..]` then holds at least `tail_bytes` bytes.
    let mut acc = 0usize;
    let mut idx = records.len();
    while idx > 0 && acc < tail_bytes {
        idx -= 1;
        acc += records[idx].encoded_resp_len();
    }
    let mut out = Vec::new();
    for record in &records[idx..] {
        fr_protocol::encode_aggregate_header(record.argv.len(), false, &mut out);
        for arg in &record.argv {
            fr_protocol::encode_bulk_string_slice(Some(arg), false, &mut out);
        }
    }
    // `records[idx..]` may overshoot the requested tail at the front (the start
    // record boundary sits before `len-tail_bytes`); drop the overshoot so the
    // bytes match a raw `[len-tail_bytes..]` slice exactly.
    let overshoot = acc.saturating_sub(tail_bytes);
    if overshoot >= out.len() {
        out.clear();
    } else if overshoot > 0 {
        out.drain(..overshoot);
    }
    out
}

pub fn decode_aof_stream(input: &[u8]) -> Result<Vec<AofRecord>, PersistError> {
    Ok(decode_aof_stream_with_offsets(input)?
        .into_iter()
        .map(|entry| entry.record)
        .collect())
}

const AOF_MAX_BULK_LEN: usize = 1024 * 1024 * 1024;
const AOF_MAX_ARRAY_LEN: usize = 10 * 1024 * 1024;
// Recursion depth limit for nested RESP arrays. 64 is plenty for any
// valid Redis command while preventing stack overflow from malicious
// deeply-nested input (the parser recurses before checking depth).
const AOF_MAX_RECURSION_DEPTH: usize = 64;

fn aof_parser_config() -> fr_protocol::ParserConfig {
    fr_protocol::ParserConfig {
        max_bulk_len: AOF_MAX_BULK_LEN,
        max_array_len: AOF_MAX_ARRAY_LEN,
        max_recursion_depth: AOF_MAX_RECURSION_DEPTH,
        ..fr_protocol::ParserConfig::default()
    }
}

// Redis reads annotation lines with fgets(buf, 1024), leaving room for NUL.
const AOF_ANNOTATION_LINE_MAX_LEN: usize = 1024;

/// Parse one persisted command or annotation. Redis's AOF reader skips a
/// `fgets` chunk beginning with '#', including an unterminated final chunk.
/// Keep that 1023-byte read bound and require bulk strings for every command
/// argument; generic RESP reply frames must never become persisted commands.
fn parse_aof_item(
    input: &[u8],
    parser_config: &fr_protocol::ParserConfig,
) -> Result<(Option<AofRecord>, usize), PersistError> {
    if input.first() == Some(&b'#') {
        let limit = input.len().min(AOF_ANNOTATION_LINE_MAX_LEN - 1);
        let consumed = input[..limit]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(limit, |index| index + 1);
        return Ok((None, consumed));
    }
    let parsed = fr_protocol::parse_frame_with_config(input, parser_config)?;
    let RespFrame::Array(Some(items)) = parsed.frame else {
        return Err(PersistError::InvalidFrame);
    };
    if items.is_empty() {
        return Err(PersistError::InvalidFrame);
    }
    let mut argv = Vec::with_capacity(items.len());
    for item in items {
        let RespFrame::BulkString(Some(bytes)) = item else {
            return Err(PersistError::InvalidFrame);
        };
        argv.push(bytes);
    }
    Ok((Some(AofRecord { argv }), parsed.consumed))
}

pub fn decode_aof_stream_with_offsets(input: &[u8]) -> Result<Vec<AofReplayRecord>, PersistError> {
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let parser_config = aof_parser_config();
    while cursor < input.len() {
        let (record, consumed) = parse_aof_item(&input[cursor..], &parser_config)?;
        let start_offset = cursor;
        let end_offset = cursor.saturating_add(consumed);
        if let Some(record) = record {
            out.push(AofReplayRecord {
                record,
                start_offset,
                end_offset,
            });
        }
        cursor = end_offset;
    }
    Ok(out)
}

/// Decode an AOF segment and classify final-tail repair eligibility.
#[must_use]
pub fn classify_aof_replay_tail_repair(
    input: &[u8],
    segment_position: AofReplaySegmentPosition,
    policy: AofReplayTailRepairPolicy,
) -> AofReplayTailRepairOutcome {
    let mut cursor = 0usize;
    let mut records = Vec::new();
    let parser_config = aof_parser_config();

    while cursor < input.len() {
        let (record, consumed) = match parse_aof_item(&input[cursor..], &parser_config) {
            Ok(item) => item,
            Err(error) => {
                return classify_aof_tail_failure(
                    records,
                    cursor,
                    input.len().saturating_sub(cursor),
                    aof_tail_failure_from_persist_error(error),
                    segment_position,
                    policy,
                );
            }
        };

        let start_offset = cursor;
        let end_offset = cursor.saturating_add(consumed);
        if let Some(record) = record {
            records.push(AofReplayRecord {
                record,
                start_offset,
                end_offset,
            });
        }
        cursor = end_offset;
    }

    AofReplayTailRepairOutcome::Clean { records }
}

fn aof_tail_failure_from_persist_error(error: PersistError) -> AofReplayTailFailure {
    match error {
        PersistError::Parse(error) => AofReplayTailFailure::Parse(error),
        PersistError::InvalidFrame
        | PersistError::Io(_)
        | PersistError::ManifestParseViolation { .. }
        | PersistError::ManifestPathViolation { .. } => AofReplayTailFailure::InvalidFrame,
    }
}

fn classify_aof_tail_failure(
    records: Vec<AofReplayRecord>,
    failure_offset: usize,
    trailing_bytes: usize,
    failure: AofReplayTailFailure,
    segment_position: AofReplaySegmentPosition,
    policy: AofReplayTailRepairPolicy,
) -> AofReplayTailRepairOutcome {
    if segment_position == AofReplaySegmentPosition::NonFinal {
        return AofReplayTailRepairOutcome::Fatal(AofReplayTailFatal {
            records,
            failure_offset,
            trailing_bytes,
            failure,
            reason_code: "persist.replay.nonfinal_truncation_fatal",
        });
    }

    match policy {
        AofReplayTailRepairPolicy::BoundedFinalSegment { max_tail_bytes }
            if trailing_bytes <= max_tail_bytes =>
        {
            AofReplayTailRepairOutcome::Repaired(AofReplayTailRepair {
                records,
                truncated_from_offset: failure_offset,
                truncated_bytes: trailing_bytes,
                failure,
                reason_code: "persist.replay.tail_truncate_recover",
                policy_reason_code: "persist.replay.repair_policy_applied",
            })
        }
        AofReplayTailRepairPolicy::BoundedFinalSegment { .. } => {
            AofReplayTailRepairOutcome::Fatal(AofReplayTailFatal {
                records,
                failure_offset,
                trailing_bytes,
                failure,
                reason_code: "persist.replay.tail_repair_bound_exceeded",
            })
        }
        AofReplayTailRepairPolicy::HardenedNonAllowlisted => {
            AofReplayTailRepairOutcome::Fatal(AofReplayTailFatal {
                records,
                failure_offset,
                trailing_bytes,
                failure,
                reason_code: "persist.hardened_nonallowlisted_rejected",
            })
        }
        AofReplayTailRepairPolicy::Disabled => {
            AofReplayTailRepairOutcome::Fatal(AofReplayTailFatal {
                records,
                failure_offset,
                trailing_bytes,
                failure,
                reason_code: "persist.replay.frame_parse_invalid",
            })
        }
    }
}

/// Decode a Redis replay stream that is either RESP-only or RDB preamble + RESP tail.
pub fn decode_aof_replay_stream(input: &[u8]) -> Result<AofReplayStream, PersistError> {
    if input.starts_with(b"REDIS") {
        let rdb_preamble = decode_rdb_prefix(input)?;
        let mut records = decode_aof_stream_with_offsets(&input[rdb_preamble.consumed..])?;
        for record in &mut records {
            record.start_offset += rdb_preamble.consumed;
            record.end_offset += rdb_preamble.consumed;
        }

        return Ok(AofReplayStream {
            rdb_preamble: Some(rdb_preamble),
            records,
        });
    }

    Ok(AofReplayStream {
        rdb_preamble: None,
        records: decode_aof_stream_with_offsets(input)?,
    })
}

/// Decode an AOF and optionally recover only an incomplete final frame or
/// unfinished MULTI transaction. A returned offset is absolute, including an
/// RDB preamble, and identifies the exact byte length of the retained prefix.
/// RDB corruption and malformed complete records are never recoverable here.
pub fn decode_aof_replay_stream_with_truncation(
    input: &[u8],
    allow_truncated: bool,
) -> Result<(AofReplayStream, Option<usize>), PersistError> {
    let decoded = decode_aof_for_recovery(input, allow_truncated, true)?;
    Ok((decoded.replay, decoded.truncate_at))
}

struct AofRecoveryDecode {
    replay: AofReplayStream,
    truncate_at: Option<usize>,
    discarded_records: Vec<AofRecord>,
}

fn decode_aof_for_recovery(
    input: &[u8],
    allow_truncated: bool,
    allow_rdb_preamble: bool,
) -> Result<AofRecoveryDecode, PersistError> {
    let rdb_preamble = if allow_rdb_preamble && input.starts_with(b"REDIS") {
        Some(decode_rdb_prefix(input)?)
    } else {
        None
    };
    let mut cursor = rdb_preamble
        .as_ref()
        .map_or(0, |preamble| preamble.consumed);
    // An annotation advances the input cursor but does not commit a command.
    // Preserve an intact RDB preamble even if its first RESP command is torn.
    let mut valid_up_to = cursor;
    let mut records: Vec<AofReplayRecord> = Vec::new();
    let mut multi_start = None;
    let mut truncate_at = None;
    let parser_config = aof_parser_config();

    while cursor < input.len() {
        let (record, consumed) = match parse_aof_item(&input[cursor..], &parser_config) {
            Ok(item) => item,
            Err(PersistError::Parse(RespParseError::Incomplete)) if allow_truncated => {
                validate_incomplete_aof_command(&input[cursor..])?;
                truncate_at = Some(valid_up_to);
                break;
            }
            Err(error) => return Err(error),
        };
        let end_offset = cursor + consumed;
        let Some(record) = record else {
            cursor = end_offset;
            continue;
        };
        let command = record.argv.first().ok_or(PersistError::InvalidFrame)?;
        if command.eq_ignore_ascii_case(b"MULTI") {
            if record.argv.len() != 1 || multi_start.is_some() {
                return Err(PersistError::InvalidFrame);
            }
            multi_start = Some((records.len(), valid_up_to));
        } else if command.eq_ignore_ascii_case(b"EXEC") || command.eq_ignore_ascii_case(b"DISCARD")
        {
            if record.argv.len() != 1 || multi_start.is_none() {
                return Err(PersistError::InvalidFrame);
            }
            multi_start = None;
        }
        records.push(AofReplayRecord {
            record,
            start_offset: cursor,
            end_offset,
        });
        cursor = end_offset;
        valid_up_to = end_offset;
    }

    let discarded_records = if let Some((index, offset)) = multi_start {
        if !allow_truncated {
            return Err(PersistError::InvalidFrame);
        }
        truncate_at = Some(offset);
        records
            .split_off(index)
            .into_iter()
            .map(|entry| entry.record)
            .collect()
    } else {
        Vec::new()
    };
    Ok(AofRecoveryDecode {
        replay: AofReplayStream {
            rdb_preamble,
            records,
        },
        truncate_at,
        discarded_records,
    })
}

/// An incomplete generic RESP frame can already contain invalid AOF syntax:
/// a non-array prefix, a non-bulk argument, or an impossible length prefix.
/// Redis's AOF reader rejects wrong array and argument prefixes immediately.
/// Preserve our strict length and CRLF checks for partial frames as well, so
/// corruption cannot be hidden by a later short read on this cold recovery path.
fn validate_incomplete_aof_command(input: &[u8]) -> Result<(), PersistError> {
    if input.first() != Some(&b'*') {
        return Err(PersistError::InvalidFrame);
    }
    let mut cursor = 1;
    let Some(argc) = read_aof_length_prefix(input, &mut cursor, AOF_MAX_ARRAY_LEN, false)? else {
        return Ok(());
    };
    for _ in 0..argc {
        match input.get(cursor) {
            None => return Ok(()),
            Some(b'$') => cursor += 1,
            Some(_) => return Err(PersistError::InvalidFrame),
        }
        let Some(length) = read_aof_length_prefix(input, &mut cursor, AOF_MAX_BULK_LEN, true)?
        else {
            return Ok(());
        };
        let end = cursor
            .checked_add(length)
            .ok_or(PersistError::InvalidFrame)?;
        if end > input.len() {
            return Ok(());
        }
        match input.get(end) {
            None => return Ok(()),
            Some(b'\r') => {}
            Some(_) => return Err(PersistError::InvalidFrame),
        }
        match input.get(end + 1) {
            None => return Ok(()),
            Some(b'\n') => cursor = end + 2,
            Some(_) => return Err(PersistError::InvalidFrame),
        }
    }
    // The generic parser reported Incomplete, so only a genuinely unfinished
    // command may authorize truncation; a complete scan cannot justify repair.
    Err(PersistError::InvalidFrame)
}

/// Return a complete canonical unsigned length, or None only when the bytes
/// seen so far can still be completed into a valid bounded length and CRLF.
fn read_aof_length_prefix(
    input: &[u8],
    cursor: &mut usize,
    maximum: usize,
    allow_zero: bool,
) -> Result<Option<usize>, PersistError> {
    let start = *cursor;
    let mut length = 0usize;
    loop {
        match input.get(*cursor) {
            None => return Ok(None),
            Some(b'\r') if *cursor > start => match input.get(*cursor + 1) {
                None => return Ok(None),
                Some(b'\n') => {
                    *cursor += 2;
                    return Ok(Some(length));
                }
                Some(_) => return Err(PersistError::InvalidFrame),
            },
            Some(byte) if byte.is_ascii_digit() => {
                if (*cursor > start && input[start] == b'0')
                    || (*cursor == start && *byte == b'0' && !allow_zero)
                {
                    return Err(PersistError::InvalidFrame);
                }
                length = length
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(usize::from(*byte - b'0')))
                    .filter(|&value| value <= maximum)
                    .ok_or(PersistError::InvalidFrame)?;
                *cursor += 1;
            }
            Some(_) => return Err(PersistError::InvalidFrame),
        }
    }
}

fn aof_tail_truncation_plan(
    path: &Path,
    original: &[u8],
    valid_length: usize,
    discarded_records: Vec<AofRecord>,
) -> Result<AofTailTruncation, PersistError> {
    Ok(AofTailTruncation {
        path: path.to_path_buf(),
        original_length: u64::try_from(original.len()).map_err(|_| PersistError::InvalidFrame)?,
        valid_length: u64::try_from(valid_length).map_err(|_| PersistError::InvalidFrame)?,
        source_hash: fr_fec::sha256_hex(original),
        discarded_records,
    })
}

/// Read a legacy AOF or RDB-preamble AOF without modifying it. A missing legacy
/// file is a legitimate first start. Referenced multipart files instead remain
/// mandatory in [`read_aof_manifest_dir_with_truncation`].
pub fn read_aof_file_for_replay(
    path: &Path,
    allow_truncated: bool,
) -> Result<(AofReplayStream, Option<AofTailTruncation>), PersistError> {
    let input = match Persistence.read(path) {
        Ok(input) => input,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(PersistError::Io(error)),
    };
    let decoded = decode_aof_for_recovery(&input, allow_truncated, true)?;
    let truncation = decoded
        .truncate_at
        .map(|valid_length| {
            aof_tail_truncation_plan(path, &input, valid_length, decoded.discarded_records)
        })
        .transpose()?;
    Ok((decoded.replay, truncation))
}

/// Require complete transaction boundaries within one persisted AOF segment.
///
/// A RESP-valid tail can still contain an incomplete transaction. Accepting it
/// would leave replay in MULTI and allow later appends to become part of that
/// abandoned transaction on the next restart. Validate each persisted segment
/// separately: transactions must not cross AOF file boundaries.
/// This check never truncates the source. Recovery must explicitly choose and
/// durably publish a validated prefix before accepting further writes.
pub fn validate_aof_replay_transactions(records: &[AofRecord]) -> Result<(), PersistError> {
    let mut in_transaction = false;
    for record in records {
        let Some(command) = record.argv.first() else {
            return Err(PersistError::InvalidFrame);
        };
        if command.eq_ignore_ascii_case(b"MULTI") {
            if record.argv.len() != 1 || in_transaction {
                return Err(PersistError::InvalidFrame);
            }
            in_transaction = true;
        } else if command.eq_ignore_ascii_case(b"EXEC") || command.eq_ignore_ascii_case(b"DISCARD")
        {
            if record.argv.len() != 1 || !in_transaction {
                return Err(PersistError::InvalidFrame);
            }
            in_transaction = false;
        }
    }
    if in_transaction {
        Err(PersistError::InvalidFrame)
    } else {
        Ok(())
    }
}

/// Return the replay-safe prefix, trimming a terminal unmatched MULTI block.
#[must_use]
pub fn trim_incomplete_multi_replay(records: &[AofReplayRecord]) -> AofReplayTransactionTrim {
    let mut multi_start_index = None;

    for (index, replay_record) in records.iter().enumerate() {
        let Some(command) = replay_record.record.argv.first() else {
            continue;
        };

        if command.eq_ignore_ascii_case(b"MULTI") {
            if multi_start_index.is_none() {
                multi_start_index = Some(index);
            }
        } else if multi_start_index.is_some()
            && (command.eq_ignore_ascii_case(b"EXEC") || command.eq_ignore_ascii_case(b"DISCARD"))
        {
            multi_start_index = None;
        }
    }

    if let Some(index) = multi_start_index {
        return AofReplayTransactionTrim {
            records: records[..index].to_vec(),
            truncated_from_offset: Some(records[index].start_offset),
        };
    }

    AofReplayTransactionTrim {
        records: records.to_vec(),
        truncated_from_offset: None,
    }
}

/// Convert a list of command argv vectors (from `Store::to_aof_commands()`)
/// into `AofRecord` entries suitable for encoding.
#[must_use]
pub fn argv_to_aof_records(commands: Vec<Vec<Vec<u8>>>) -> Vec<AofRecord> {
    commands
        .into_iter()
        .map(|argv| AofRecord { argv })
        .collect()
}

/// Write AOF records to a file at the given path.
///
/// Writes atomically by first writing to a temporary file, then renaming.
/// This prevents corruption if the process crashes mid-write.
pub fn write_aof_file(path: &Path, records: &[AofRecord]) -> Result<(), PersistError> {
    let encoded = encode_aof_stream(records);
    write_rdb_bytes_atomically(path, &encoded)
}

/// Read and decode AOF records from a file at the given path.
///
/// Returns an empty vector if the file does not exist.
pub fn read_aof_file(path: &Path) -> Result<Vec<AofRecord>, PersistError> {
    match Persistence.read(path) {
        Ok(data) => {
            if data.is_empty() {
                return Ok(Vec::new());
            }
            let records = decode_aof_stream(&data)?;
            validate_aof_replay_transactions(&records)?;
            Ok(records)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(PersistError::Io(e)),
    }
}

// ── RDB Snapshot Persistence ──────────────────────────────────────────

/// Redis RDB file format version we emit.
const RDB_VERSION: u32 = 11;

/// RDB file header bytes: "REDIS" magic followed by 4-digit version (e.g. "REDIS0011").
const RDB_MAGIC_HEADER: [u8; 9] = [
    b'R',
    b'E',
    b'D',
    b'I',
    b'S',
    b'0' + ((RDB_VERSION / 1000) % 10) as u8,
    b'0' + ((RDB_VERSION / 100) % 10) as u8,
    b'0' + ((RDB_VERSION / 10) % 10) as u8,
    b'0' + (RDB_VERSION % 10) as u8,
];

/// RDB opcodes.
const RDB_OPCODE_AUX: u8 = 0xFA;
const RDB_OPCODE_SELECTDB: u8 = 0xFE;
const RDB_OPCODE_RESIZEDB: u8 = 0xFB;
const RDB_OPCODE_EXPIRETIME_MS: u8 = 0xFC;
const RDB_OPCODE_EOF: u8 = 0xFF;
/// RDB_OPCODE_FUNCTION2 (245): a function-library payload written by redis
/// 7.0+ at the head of the RDB (one opcode per registered library), each
/// followed by a single raw string holding the library source code. We must
/// consume it — failing here discarded the ENTIRE dump (every key after the
/// functions was lost) whenever `FUNCTION LOAD` had been used.
/// (br-frankenredis-rdb-function2)
const RDB_OPCODE_FUNCTION2: u8 = 0xF5;

/// Pre-size cap for collection element vectors during RDB decode. `count` comes
/// from an untrusted RDB header, so the speculative reservation is bounded to
/// avoid OOM amplification from a hostile small-header/huge-count payload — but at
/// the prior 1024 any collection in its hashtable/skiplist/full encoding (hash >
/// 512 fields, set > 128, etc.) grew its outer Vec ~log2(count/1024) realloc+copy
/// times during load. 65536 pre-sizes the overwhelming majority of real large
/// collections in one allocation while keeping the worst-case speculative reserve
/// bounded (~1.5–3 MiB of element structs). Capacity never affects content.
/// (frankenredis-cc lzfcap sibling)
const RDB_COLLECTION_PRESIZE_CAP: usize = 1 << 16;

/// RDB value type tags.
const RDB_TYPE_STRING: u8 = 0;
const RDB_TYPE_LIST: u8 = 1;
const RDB_TYPE_SET: u8 = 2;
const RDB_TYPE_ZSET: u8 = 3; // Legacy zset: ASCII-string double scores (redis ≤ 6.2)
const RDB_TYPE_ZSET_2: u8 = 5; // Binary LE double scores (our encoding)
const RDB_TYPE_HASH: u8 = 4;
/// FrankenRedis-private type tag for hashes that carry at least one
/// per-field TTL. Kept in a private high-numbered range so upstream's
/// RDB_TYPE_STREAM_LISTPACKS_3 (21) can be decoded as a Redis stream.
/// The RDB entry has a key after this tag. DUMP omits the key. Both
/// then use the same length-prefixed body with absolute field deadlines.
/// (br-frankenredis-th7q)
pub const RDB_TYPE_HASH_WITH_TTLS: u8 = 100;
/// Tag 15: upstream's RDB_TYPE_STREAM_LISTPACKS (Redis 5.0-6.2), and also what fr's private
/// stream encoding was written under before it moved to `RDB_TYPE_STREAM_PRIVATE`. The loader
/// tries the upstream reading first.
const RDB_TYPE_STREAM_LISTPACKS_V1_OR_LEGACY_PRIVATE: u8 = 15;
/// FrankenRedis-private stream encoding (only written when a stream cannot be encoded as
/// upstream STREAM_LISTPACKS_3 losslessly). Kept in the private high range beside
/// `RDB_TYPE_HASH_WITH_TTLS` so it never collides with an upstream type tag.
const RDB_TYPE_STREAM_PRIVATE: u8 = 101;
/// Upstream Redis compact-encoding type tags. fr-persist decodes these so a
/// dump.rdb produced by `redis-server` (which prefers compact forms for
/// small data structures) can be loaded without truncation. Encoder side
/// for these tags lives in fr-store::dump_key (DUMP/RESTORE).
/// (br-frankenredis-aqgx)
const RDB_TYPE_SET_INTSET: u8 = 11;
/// Legacy ziplist/zipmap encodings written by redis ≤ 6.2 (and the old
/// quicklist whose nodes are ziplists). Modern redis upgrades these to listpack
/// on load; fr-persist decodes them via the `ziplist` module so dumps from older
/// redis releases load instead of failing closed. (br-frankenredis-rdb-ziplist)
const RDB_TYPE_HASH_ZIPMAP: u8 = 9;
const RDB_TYPE_LIST_ZIPLIST: u8 = 10;
const RDB_TYPE_ZSET_ZIPLIST: u8 = 12;
const RDB_TYPE_HASH_ZIPLIST: u8 = 13;
const RDB_TYPE_LIST_QUICKLIST: u8 = 14;
const RDB_TYPE_HASH_LISTPACK: u8 = 16;
const RDB_TYPE_ZSET_LISTPACK: u8 = 17;
const RDB_TYPE_LIST_QUICKLIST_2: u8 = 18;
const RDB_TYPE_SET_LISTPACK: u8 = 20;
/// Upstream Redis stream RDB type tags. Numbers overlap with our
/// internal type 15 (FrankenRedis stream encoding). Type 19 and 21 are
/// routed through the upstream stream decoder by the top-level RDB path.
/// (br-frankenredis-hjub, br-frankenredis-qi6z)
#[allow(dead_code)]
pub const UPSTREAM_RDB_TYPE_STREAM_LISTPACKS: u8 = 15;
#[allow(dead_code)]
pub const UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_2: u8 = 19;
#[allow(dead_code)]
pub const UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3: u8 = 21;
const RDB_CHECKSUM_LEN: usize = 8;
const CRC64_REDIS_POLY: u64 = 0xAD93_D235_94C9_35A9;
const CRC64_REDIS_REFLECTED_POLY: u64 = reflect_u64(CRC64_REDIS_POLY);
const CRC64_REDIS_TABLE: [u64; 256] = build_crc64_redis_table();

/// A key-value entry for RDB serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbEntry {
    pub db: usize,
    pub key: Vec<u8>,
    pub value: RdbValue,
    pub expire_ms: Option<u64>,
}

/// Borrowed string-only RDB entry for snapshot paths that can prove all values
/// are plain strings and preserve the canonical `(db, key)` order upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdbStringEntryRef<'a> {
    pub db: usize,
    pub key: &'a [u8],
    pub value: &'a [u8],
    pub expire_ms: Option<u64>,
}

/// Decoded RDB payload plus the byte offset immediately after the checksum.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbDecodeResult {
    pub entries: Vec<RdbEntry>,
    pub aux: BTreeMap<String, String>,
    pub consumed: usize,
    /// Function-library source payloads (RDB_OPCODE_FUNCTION2), in file
    /// order. Empty unless the dump registered `FUNCTION`/`FCALL` libraries.
    /// Captured so the runtime can re-register them; their presence no longer
    /// aborts the whole load.
    pub functions: Vec<Vec<u8>>,
}

/// Stream entry: (ms, seq, fields).
pub type StreamEntry = EncodableStreamEntry<Vec<u8>, Vec<u8>>;
pub type EncodableStreamEntry<F, V> = (u64, u64, Vec<(F, V)>);

/// A stream entry whose field names and values BORROW the decompressed
/// macro-node listpack they were decoded from.
///
/// `Cow` rather than `&[u8]` because a field packed as a listpack integer has to
/// be rendered to its canonical decimal, which needs somewhere to live; every
/// other field is a borrowed range. `Cow<[u8]>` implements `AsRef<[u8]>`, so these
/// feed `PackedStreamLog::from_sorted_entries` with no conversion.
pub type BorrowedStreamEntry<'a> =
    EncodableStreamEntry<std::borrow::Cow<'a, [u8]>, std::borrow::Cow<'a, [u8]>>;

/// A pending entry in a consumer group (PEL entry).
#[derive(Debug, Clone, PartialEq)]
pub struct RdbStreamPendingEntry {
    pub entry_id_ms: u64,
    pub entry_id_seq: u64,
    pub consumer: Vec<u8>,
    pub deliveries: u64,
    pub last_delivered_ms: u64,
}

/// A single consumer within a persisted consumer group, carrying the
/// per-consumer timestamps redis stores in the RDB (STREAM_LISTPACKS_2 adds
/// `seen_time`, _3 adds `active_time`). `active_time_ms` is `None` for the
/// upstream `-1` sentinel ("never actively consumed"). (frankenredis-sq4ov)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdbStreamConsumer {
    pub name: Vec<u8>,
    pub seen_time_ms: u64,
    pub active_time_ms: Option<u64>,
}

impl RdbStreamConsumer {
    /// Construct a consumer whose `seen_time`/`active_time` are unknown
    /// (defaults to 0 / never-active). Convenience for callers/tests that only
    /// have the name.
    #[must_use]
    pub fn named(name: Vec<u8>) -> Self {
        Self {
            name,
            seen_time_ms: 0,
            active_time_ms: None,
        }
    }
}

/// A consumer group persisted in an RDB snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbStreamConsumerGroup {
    pub name: Vec<u8>,
    pub last_delivered_id_ms: u64,
    pub last_delivered_id_seq: u64,
    pub entries_read: Option<u64>,
    pub consumers: Vec<RdbStreamConsumer>,
    pub pending: Vec<RdbStreamPendingEntry>,
}

/// Upstream stream RDB payload retained for exact file-level re-emission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdbStreamMetadata {
    pub upstream_type_byte: u8,
    pub upstream_payload: Vec<u8>,
}

/// Value types supported in our RDB format.
#[derive(Debug, Clone, PartialEq)]
pub enum RdbValue {
    String(Vec<u8>),
    List(Vec<Vec<u8>>),
    /// A list carried as Redis-shaped QUICKLIST_2 PACKED listpack node blobs,
    /// verbatim, in both directions.
    ///
    /// (frankenredis-qj6jn) This began as an encode-only fast path for lists
    /// that already held such nodes in memory, and DECODING returned `List` --
    /// every element as its own owned `Vec<u8>`. Upstream does not do that:
    /// `rdbLoadObject` installs the saved listpack AS the quicklist node
    /// (`quicklistAppendListpack`). Decoding now returns this variant for an
    /// all-PACKED payload so the store can install the blobs through the same
    /// retained-span constructor `RESTORE` uses. A payload containing any PLAIN
    /// node (container 1) still decodes to `List`, because a plain node carries
    /// a bare element with no listpack to retain.
    ListQuicklist2Packed(Vec<Vec<u8>>),
    /// A list RETAINED in its on-disk form: the `RDB_TYPE_LIST_QUICKLIST_2` record
    /// BODY, verbatim -- node count, container tags, and each node's RDB-encoded
    /// string with its length prefix and LZF framing.
    ///
    /// (BlackThrush 2026-08-27) Fourth arm of the lever, and the second where the
    /// HALF-MEASURE was already shipped: [`RdbValue::ListQuicklist2Packed`]
    /// (`frankenredis-qj6jn`) carries the DECOMPRESSED node listpacks, which spares
    /// the per-element decode but leaves the save calling `rdb_encode_string` on each
    /// node -- and that IS `lzf_compress`, 1,513,200 Ir/op, the largest frame in the
    /// list reload arm.
    ///
    /// `nodes` rides along ONLY as far as the apply side, which needs the decompressed
    /// listpacks to compute the list's derived totals (`lp_bytes`,
    /// `forced_quicklist`) through the one builder that is allowed to compute them
    /// (`frankenredis-c92f6` refused re-deriving those by a second rule). It drops
    /// them and keeps `raw`.
    ListQuicklist2Retained {
        /// The record body, exactly as it appeared after the type byte and key.
        raw: Vec<u8>,
        /// The same node listpacks [`RdbValue::ListQuicklist2Packed`] would carry,
        /// already decompressed by the decode that had to happen anyway.
        nodes: Vec<Vec<u8>>,
    },
    Set(Vec<Vec<u8>>),
    /// A canonical, sorted intset decoded from `RDB_TYPE_SET_INTSET`.
    ///
    /// Carrying the values as integers lets the RDB load path install the
    /// store's native intset without first formatting every value to decimal
    /// bytes and having `SADD` parse those bytes back to integers.
    IntSet(Vec<i64>),
    /// A set that is HASHTABLE-encoded (upstream `RDB_TYPE_SET`, the plain
    /// count-prefixed member list). Distinct from `Set` (which re-derives
    /// intset/listpack/hashtable from content+thresholds) so a sticky hashtable
    /// set whose final content happens to fit listpack still round-trips as
    /// `hashtable` across a whole-DB save/load — upstream saves by ENCODING, not
    /// by re-deriving from content. (frankenredis-39is8)
    SetHashtable(Vec<Vec<u8>>),
    /// (BlackThrush 2026-08-26) A set already encoded as its RDB `SET_LISTPACK`
    /// blob, built on the SAVE side straight from the store's own borrowed bytes.
    ///
    /// The save-direction twin of [`RdbValue::HashListpack`]. Building
    /// `RdbValue::Set` meant materialising one owned `Vec<u8>` per member for the
    /// encoder to copy into a listpack and drop -- 8,200 allocations per 200-key
    /// DEBUG RELOAD, counted, 42 pct of every allocation in the operation, out of
    /// `Cow::Borrowed`s that already pointed at the store's own buffer.
    ///
    /// The blob IS the wire form here, so producing it from borrowed members
    /// eliminates a walk and those allocations rather than DEFERRING them. That
    /// is what separates this from the zset load-side blob experiment, which only
    /// moved the decode and measured -0.8 pct.
    SetListpack(Vec<u8>),
    /// A set RETAINED in its on-disk form: the RDB-encoded string that followed the
    /// `RDB_TYPE_SET_LISTPACK` type byte, verbatim -- length prefix, LZF framing and
    /// all.
    ///
    /// (BlackThrush 2026-08-27) The LOAD-direction twin of [`RdbValue::SetListpack`],
    /// and the exact shape [`RdbValue::ZsetListpackRetained`] took the zset reload arm
    /// from 2.3747x to 0.8261x with (3f6e8c0b9). The RAW string rather than the
    /// decompressed listpack ON PURPOSE: carrying the decompressed blob would still
    /// leave the save re-running `rdb_encode_string` over it, and that is
    /// `lzf_compress` -- 1,513,200 Ir/op, the single largest frame in the set reload
    /// arm. The bytes on disk are the bytes to write back.
    ///
    /// `member_count` and `max_member_len` are taken at DECODE time from the
    /// decompressed listpack (see [`listpack::set_listpack_shape`]), so the apply side
    /// picks its encoding and sets the sticky flags WITHOUT decompressing anything.
    SetListpackRetained {
        /// The RDB-encoded string, exactly as it appeared after the type byte.
        raw: Vec<u8>,
        member_count: usize,
        max_member_len: usize,
    },
    Hash(Vec<(Vec<u8>, Vec<u8>)>),
    /// (frankenredis-aqkvk) A hash still in its RDB `HASH_LISTPACK` blob form.
    ///
    /// Decoding a listpack-encoded hash used to allocate one `Vec<u8>` per
    /// entry and then hand those to the store, which copies the bytes into
    /// `PackedStrMap`'s flat arena and frees them again — two copies and an
    /// alloc/free pair per element for data that is already contiguous in the
    /// decompressed blob. Carrying the blob lets the apply side build straight
    /// from borrowed spans, the way `Store::restore_key` already does for the
    /// RESTORE command. Same shape as the existing `IntSet` variant, which
    /// exists so intset loads skip a decimal round trip.
    HashListpack(Vec<u8>),
    /// A hash RETAINED in its on-disk form: the RDB-encoded string that followed the
    /// `RDB_TYPE_HASH_LISTPACK` type byte, verbatim -- length prefix, LZF framing and
    /// all.
    ///
    /// (BlackThrush 2026-08-27) The third arm of the lever that took zset reload
    /// 2.3747x -> 0.8261x (`3f6e8c0b9`) and set reload 2.3404x -> 0.9524x
    /// (`f8fa7dd6c`), and the one where the HALF-MEASURE was already in place:
    /// [`RdbValue::HashListpack`] carries the DECOMPRESSED blob (`frankenredis-aqkvk`),
    /// which spares the per-field decode but leaves the save calling
    /// `rdb_encode_string` over it -- and that IS `lzf_compress`, 4,225,400 Ir/op, the
    /// single largest frame in the hash reload arm. The bytes on disk are the bytes to
    /// write back.
    ///
    /// `pair_count` and `max_entry_len` are taken at DECODE time from the decompressed
    /// listpack (see [`listpack::hash_listpack_shape`]), so the store applies its
    /// threshold and encoding decisions WITHOUT decompressing anything.
    HashListpackRetained {
        /// The RDB-encoded string, exactly as it appeared after the type byte.
        raw: Vec<u8>,
        pair_count: usize,
        /// Longest entry, fields and values alike -- the threshold predicate.
        max_entry_len: usize,
    },
    /// Redis 7.4 hash with per-field TTLs. Each tuple is
    /// (field, value, Some(abs_deadline_ms)) for a TTL'd field or
    /// (field, value, None) for a field without a TTL. Encoded via
    /// RDB_TYPE_HASH_WITH_TTLS (100). (br-frankenredis-th7q)
    HashWithTtls(Vec<RdbHashWithTtlField>),
    SortedSet(Vec<(Vec<u8>, f64)>),
    /// (BlackThrush 2026-08-26) A sorted set already encoded as its RDB
    /// `ZSET_LISTPACK` blob, built on the SAVE side from the store's own borrowed
    /// bytes. Exact mirror of [`RdbValue::SetListpack`].
    ///
    /// `SortedSet::iter_asc` yields `(&[u8], f64)` straight out of the packed
    /// buffer, and building `RdbValue::SortedSet` called `.to_vec()` on every
    /// member so the encoder could copy it into a listpack and drop it.
    ///
    /// NOTE this is a SAVE-side spelling only: decoding `RDB_TYPE_ZSET_LISTPACK`
    /// still yields `SortedSet`. Carrying the blob in the LOAD direction was built
    /// and REJECTED at -0.8 pct, because `PackedZSet` is not a listpack so the
    /// blob only defers the decode. Here the blob IS the wire form.
    ZsetListpack(Vec<u8>),
    /// A sorted set RETAINED in its on-disk form: the RDB-encoded string that
    /// followed the `RDB_TYPE_ZSET_LISTPACK` type byte, verbatim -- length prefix,
    /// LZF framing and all.
    ///
    /// (BlackThrush 2026-08-27) The LOAD-direction twin of [`RdbValue::ZsetListpack`],
    /// and deliberately the RAW string rather than the decompressed listpack.
    /// Carrying the decompressed blob would still leave the save side re-running
    /// `rdb_encode_string` over it -- and that is `lzf_compress`, 2,118,400 Ir/op,
    /// the single largest frame in the zset reload arm (7dc624cea). The bytes on
    /// disk are the bytes to write back, so a reload that neither reads nor writes
    /// the value never compresses, never encodes and never decodes it. This is what
    /// took stream reload from 2.5495x to 0.8790x (5d06ac9aa), where
    /// [`RdbValue::StreamSkeleton`] plays the same role.
    ///
    /// `pair_count` and `max_member_len` are taken at DECODE time from the
    /// decompressed listpack (see [`listpack::zset_listpack_shape`]), so the apply
    /// side can pick its encoding and set the sticky skiplist flag WITHOUT
    /// decompressing anything. A payload whose members repeat, or one the store's
    /// thresholds send to a skiplist, never reaches this variant / is handed back
    /// by the store and decoded then.
    ZsetListpackRetained {
        /// The RDB-encoded string, exactly as it appeared after the type byte.
        raw: Vec<u8>,
        pair_count: usize,
        max_member_len: usize,
    },
    /// (BlackThrush 2026-08-26) A stream already encoded as its upstream
    /// `STREAM_LISTPACKS_3` payload, built on the SAVE side from the store's own
    /// BORROWED field and value bytes.
    ///
    /// The save-direction twin of [`RdbValue::SetListpack`] and
    /// [`RdbValue::ZsetListpack`], on the type where it is worth the most.
    /// Building [`RdbValue::Stream`] means `fields.to_pairs()` per entry, cloning
    /// every field AND value: counted at 32,000 of the 103,681 allocations a
    /// 200-key x 40-entry DEBUG RELOAD makes, against zset's 10,867 for the whole
    /// operation.
    ///
    /// SAVE-SIDE SPELLING ONLY -- decoding a stream still yields
    /// [`RdbValue::Stream`], so nothing downstream of the decoder sees this.
    StreamListpacks3(Vec<u8>),
    /// A stream whose macro-node listpacks are decompressed but whose ENTRIES are
    /// not yet decoded.
    ///
    /// Emitted by the RDB FILE loader only. `Stream` forces the decoder to
    /// materialise every entry as `Vec<(Vec<u8>, Vec<u8>)>` -- 201 allocations per
    /// key, 73 pct of every allocation a stream DEBUG RELOAD makes -- purely so the
    /// entries can outlive the blob they were decoded from and cross this enum.
    /// Carrying the skeleton instead moves the decode to the point of USE, where it
    /// can borrow the blobs the skeleton owns, exactly as the RESTORE command
    /// already does (b020ef2a4). Consumers that want owned entries call
    /// [`UpstreamStreamSkeleton::owned_entries`].
    StreamSkeleton(Box<rdb_stream::UpstreamStreamSkeleton>),
    /// Stream: entries + optional watermark + consumer groups + raw upstream
    /// metadata (for byte-exact replay) + entries-added counter +
    /// max-deleted-entry-id watermark (`None` == `0-0`, i.e. nothing deleted).
    Stream(
        Vec<StreamEntry>,
        Option<(u64, u64)>,
        Vec<RdbStreamConsumerGroup>,
        Option<RdbStreamMetadata>,
        Option<u64>,
        Option<(u64, u64)>,
    ),
}

/// Borrowed RDB entry for snapshot paths that can borrow store keys and string values directly.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbEntryRef<'a> {
    pub db: usize,
    pub key: &'a [u8],
    pub value: RdbValueRef<'a>,
    pub expire_ms: Option<u64>,
}

impl<'a> RdbEntryRef<'a> {
    #[must_use]
    pub fn into_owned(self) -> RdbEntry {
        RdbEntry {
            db: self.db,
            key: self.key.to_vec(),
            value: self.value.into_owned(),
            expire_ms: self.expire_ms,
        }
    }
}

/// Borrowed field-value pair for hash encoding.
pub type RdbHashPairRef<'a> = (std::borrow::Cow<'a, [u8]>, std::borrow::Cow<'a, [u8]>);

/// Owned field, value and optional absolute expiry in milliseconds.
pub type RdbHashWithTtlField = (Vec<u8>, Vec<u8>, Option<u64>);

/// Borrowed field-value-ttl tuple for hash-with-ttls encoding.
pub type RdbHashWithTtlFieldRef<'a> = (
    std::borrow::Cow<'a, [u8]>,
    std::borrow::Cow<'a, [u8]>,
    Option<u64>,
);

/// Stream payload data for RDB representation.
#[derive(Debug, Clone, PartialEq)]
pub struct RdbStreamValue {
    pub entries: Vec<StreamEntry>,
    pub watermark: Option<(u64, u64)>,
    pub groups: Vec<RdbStreamConsumerGroup>,
    pub metadata: Option<RdbStreamMetadata>,
    pub entries_added: Option<u64>,
    pub max_deleted: Option<(u64, u64)>,
}

/// Borrowed value types supported in our RDB format.
#[derive(Debug, Clone, PartialEq)]
pub enum RdbValueRef<'a> {
    String(&'a [u8]),
    Integer(i64),
    List(Vec<std::borrow::Cow<'a, [u8]>>),
    ListQuicklist2Packed(Vec<std::borrow::Cow<'a, [u8]>>),
    ListQuicklist2Retained {
        raw: std::borrow::Cow<'a, [u8]>,
    },
    Set(Vec<std::borrow::Cow<'a, [u8]>>),
    IntSet(std::borrow::Cow<'a, [i64]>),
    SetHashtable(Vec<std::borrow::Cow<'a, [u8]>>),
    SetListpack(Vec<u8>),
    SetListpackRetained {
        raw: std::borrow::Cow<'a, [u8]>,
        member_count: usize,
        max_member_len: usize,
    },
    Hash(Vec<RdbHashPairRef<'a>>),
    HashListpack(Vec<u8>),
    HashListpackRetained {
        raw: std::borrow::Cow<'a, [u8]>,
        pair_count: usize,
        max_entry_len: usize,
    },
    HashWithTtls(Vec<RdbHashWithTtlFieldRef<'a>>),
    SortedSet(Vec<(std::borrow::Cow<'a, [u8]>, f64)>),
    ZsetListpack(Vec<u8>),
    ZsetListpackRetained {
        raw: std::borrow::Cow<'a, [u8]>,
        pair_count: usize,
        max_member_len: usize,
    },
    StreamListpacks3(std::borrow::Cow<'a, [u8]>),
    StreamSkeleton(Box<rdb_stream::UpstreamStreamSkeleton>),
    Stream(Box<RdbStreamValue>),
}

impl<'a> RdbValueRef<'a> {
    #[must_use]
    pub fn into_owned(self) -> RdbValue {
        match self {
            Self::String(v) => RdbValue::String(v.to_vec()),
            Self::Integer(val) => {
                let mut digits = [0u8; 20];
                let (neg, uval) = if val < 0 {
                    (true, (val as i128).unsigned_abs() as u64)
                } else {
                    (false, val as u64)
                };
                let mut pos = fr_protocol::write_u64_digits(&mut digits, 20, uval);
                if neg {
                    pos -= 1;
                    digits[pos] = b'-';
                }
                RdbValue::String(digits[pos..].to_vec())
            }
            Self::List(items) => RdbValue::List(
                items
                    .into_iter()
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            ),
            Self::ListQuicklist2Packed(nodes) => RdbValue::ListQuicklist2Packed(
                nodes
                    .into_iter()
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            ),
            Self::ListQuicklist2Retained { raw } => RdbValue::ListQuicklist2Retained {
                raw: raw.into_owned(),
                nodes: Vec::new(),
            },
            Self::Set(members) => RdbValue::Set(
                members
                    .into_iter()
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            ),
            Self::IntSet(members) => RdbValue::IntSet(members.into_owned()),
            Self::SetHashtable(members) => RdbValue::SetHashtable(
                members
                    .into_iter()
                    .map(std::borrow::Cow::into_owned)
                    .collect(),
            ),
            Self::SetListpack(blob) => RdbValue::SetListpack(blob),
            Self::SetListpackRetained {
                raw,
                member_count,
                max_member_len,
            } => RdbValue::SetListpackRetained {
                raw: raw.into_owned(),
                member_count,
                max_member_len,
            },
            Self::Hash(fields) => RdbValue::Hash(
                fields
                    .into_iter()
                    .map(|(f, v)| (f.into_owned(), v.into_owned()))
                    .collect(),
            ),
            Self::HashListpack(blob) => RdbValue::HashListpack(blob),
            Self::HashListpackRetained {
                raw,
                pair_count,
                max_entry_len,
            } => RdbValue::HashListpackRetained {
                raw: raw.into_owned(),
                pair_count,
                max_entry_len,
            },
            Self::HashWithTtls(fields) => RdbValue::HashWithTtls(
                fields
                    .into_iter()
                    .map(|(f, v, ttl)| (f.into_owned(), v.into_owned(), ttl))
                    .collect(),
            ),
            Self::SortedSet(members) => RdbValue::SortedSet(
                members
                    .into_iter()
                    .map(|(m, score)| (m.into_owned(), score))
                    .collect(),
            ),
            Self::ZsetListpack(blob) => RdbValue::ZsetListpack(blob),
            Self::ZsetListpackRetained {
                raw,
                pair_count,
                max_member_len,
            } => RdbValue::ZsetListpackRetained {
                raw: raw.into_owned(),
                pair_count,
                max_member_len,
            },
            Self::StreamListpacks3(blob) => RdbValue::StreamListpacks3(blob.into_owned()),
            Self::StreamSkeleton(s) => RdbValue::StreamSkeleton(s),
            Self::Stream(stream) => RdbValue::Stream(
                stream.entries,
                stream.watermark,
                stream.groups,
                stream.metadata,
                stream.entries_added,
                stream.max_deleted,
            ),
        }
    }
}

/// Encode a Redis 7.2+ STREAM_LISTPACKS_3 payload for DUMP/RESTORE values.
///
/// The returned bytes start after the type byte and before the DUMP trailer.
#[must_use]
pub fn encode_upstream_stream_listpacks3_payload<F, V>(
    entries: &[EncodableStreamEntry<F, V>],
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) -> Option<Vec<u8>>
where
    F: AsRef<[u8]> + Clone,
    V: AsRef<[u8]> + Clone,
{
    rdb_stream::encode_upstream_stream_listpacks3(
        entries,
        watermark,
        groups,
        entries_added,
        max_deleted,
    )
}

/// Encode a Redis 7.2+ STREAM_LISTPACKS_3 payload directly from a sorted iterator of
/// `((ms, seq), fields_iter)` entries without materializing per-entry `Vec`s.
#[must_use]
pub fn encode_upstream_stream_listpacks3_payload_from_iter<'a, I, FIter>(
    entries: I,
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = ((u64, u64), FIter)>,
    FIter: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    rdb_stream::encode_upstream_stream_listpacks3_from_iter(
        entries,
        false,
        watermark,
        groups,
        entries_added,
        max_deleted,
    )
}

/// Append a Redis 7.2+ STREAM_LISTPACKS_3 payload directly into `out` via a push
/// callback (`StreamListpacks3Writer`), avoiding nested iterator combinators and
/// per-entry `Vec` allocations.
#[must_use]
pub fn encode_upstream_stream_listpacks3_payload_into_with<'a, F>(
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
    out: &mut Vec<u8>,
    feed: F,
) -> Option<()>
where
    F: FnOnce(&mut StreamListpacks3Writer<'a, '_>) -> Option<()>,
{
    rdb_stream::encode_upstream_stream_listpacks3_into_with(
        false,
        watermark,
        groups,
        entries_added,
        max_deleted,
        out,
        feed,
    )
}

/// Append a Redis 7.2+ STREAM_LISTPACKS_3 payload directly into `out` from a sorted
/// iterator of `((ms, seq), fields_iter)` entries, eliminating intermediate `Vec` copies.
#[must_use]
pub fn encode_upstream_stream_listpacks3_payload_into_from_iter<'a, I, FIter>(
    entries: I,
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
    out: &mut Vec<u8>,
) -> Option<()>
where
    I: IntoIterator<Item = ((u64, u64), FIter)>,
    FIter: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    rdb_stream::encode_upstream_stream_listpacks3_into_from_iter(
        entries,
        false,
        watermark,
        groups,
        entries_added,
        max_deleted,
        out,
    )
}

/// Bench-only selector for the stream-ID materialization strategy.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[must_use]
pub fn bench_encode_upstream_stream_listpacks3_payload<const DIRECT_IDS: bool, F, V>(
    entries: &[EncodableStreamEntry<F, V>],
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) -> Option<Vec<u8>>
where
    F: AsRef<[u8]> + Clone,
    V: AsRef<[u8]> + Clone,
{
    rdb_stream::bench_encode_upstream_stream_listpacks3::<DIRECT_IDS, _, _>(
        entries,
        watermark,
        groups,
        entries_added,
        max_deleted,
    )
}

/// Decode an upstream stream DUMP payload starting after the type byte.
///
/// Returns `(value, consumed)` so callers can verify the payload boundary.
#[must_use]
pub fn decode_upstream_stream_payload(type_byte: u8, data: &[u8]) -> Option<(RdbValue, usize)> {
    rdb_stream::decode_upstream_stream_skeleton(type_byte, data).ok()
}

/// Decode an upstream stream DUMP payload WITHOUT materializing owned entries.
///
/// `build` is handed the record's entries with their field names and values
/// borrowed out of the decompressed macro-node listpacks, and whatever it returns
/// is passed back to the caller. This exists for RESTORE and RDB load, which
/// immediately rebuild a store-side representation and then drop the entries: the
/// owned form allocates twice per field (once for the name, once for the value)
/// and copies both, purely so the entries can outlive the blob they came from.
///
/// The other returns are the record's non-entry parts, in the same order and with
/// the same meanings as `RdbValue::Stream`'s trailing fields, plus the number of
/// bytes consumed so callers can verify the payload boundary.
#[must_use]
pub fn decode_upstream_stream_payload_borrowed<R>(
    type_byte: u8,
    data: &[u8],
    build: impl FnOnce(&StreamOut<std::borrow::Cow<'_, [u8]>>) -> R,
) -> Option<(R, DecodedStreamRest, usize)> {
    let (skeleton, consumed) = rdb_stream::UpstreamStreamSkeleton::decode(type_byte, data).ok()?;
    let watermark = skeleton.watermark();
    let entries_added = skeleton.entries_added();
    let max_deleted = skeleton.max_deleted();
    let built = {
        let entries = skeleton.flat_entries().ok()?;
        build(&entries)
        // `entries` borrows `skeleton`; the borrow has to end before the groups
        // can be moved out of it below.
    };
    Some((
        built,
        DecodedStreamRest {
            watermark,
            groups: skeleton.into_groups(),
            entries_added: Some(entries_added),
            max_deleted,
        },
        consumed,
    ))
}

/// The non-entry parts of a decoded upstream stream record, with the same
/// meanings as the trailing fields of `RdbValue::Stream`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedStreamRest {
    pub watermark: Option<(u64, u64)>,
    pub groups: Vec<RdbStreamConsumerGroup>,
    pub entries_added: Option<u64>,
    pub max_deleted: Option<(u64, u64)>,
}

/// Encode an RDB length using Redis's variable-length encoding.
#[inline]
fn rdb_encode_length(buf: &mut Vec<u8>, len: usize) {
    if len < 64 {
        buf.push(len as u8);
    } else if len < 16384 {
        buf.push(0x40 | ((len >> 8) as u8));
        buf.push((len & 0xFF) as u8);
    } else if len <= u32::MAX as usize {
        buf.push(0x80);
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    } else {
        buf.push(0x81);
        buf.extend_from_slice(&(len as u64).to_be_bytes());
    }
}

/// Encode the body of a private hash object for snapshots and DUMP.
/// The only reserved deadline is u64::MAX, denoting a persistent field.
pub fn encode_hash_with_ttls_body<'a>(
    buf: &mut Vec<u8>,
    fields: impl ExactSizeIterator<Item = (&'a [u8], &'a [u8], Option<u64>)>,
    compress: bool,
) {
    rdb_encode_length(buf, fields.len());
    for (field, value, deadline) in fields {
        rdb_encode_string_with(buf, field, compress);
        rdb_encode_string_with(buf, value, compress);
        buf.extend_from_slice(&deadline.unwrap_or(u64::MAX).to_le_bytes());
    }
}

/// Number of bytes `rdb_encode_length` would emit for the given length.
/// Used by `rdb_encode_string` to decide whether the LZF wire form is
/// strictly smaller than the raw form. (br-frankenredis-1uin)
#[inline]
fn rdb_length_size(len: usize) -> usize {
    if len < 64 {
        1
    } else if len < 16384 {
        2
    } else if len <= u32::MAX as usize {
        5
    } else {
        9
    }
}

/// Encode a length-prefixed string (RDB string encoding).
///
/// For inputs longer than 20 bytes, attempts LZF compression first and
/// emits the `0xC3 [comp_len:rdb_length] [orig_len:rdb_length] [payload]`
/// special encoding when the compressed wire form is strictly smaller
/// than the raw form. Mirrors upstream's `rdbSaveLzfStringObject` policy
/// (rdbcompression on) so dump.rdb files emitted by fr-persist
/// round-trip through `redis-server --loadrdb` even when long strings
/// are present. (br-frankenredis-1uin)
/// (frankenredis-qj6jn) Upstream reads `server.rdb_compression` inside the RDB string writer,
/// so the switch is a process-global there too — this mirrors that rather than threading a flag
/// through the 99 `rdb_encode_string` call sites.
///
/// Found by differential probe: `CONFIG SET rdbcompression no` was ACCEPTED and IGNORED. At
/// `list-max-listpack-size -1` with 256 elements, redis emitted 4,374 bytes with compression
/// off and fr emitted 1,338 — the same bytes it emits with compression on. The payloads still
/// cross-RESTOREd and the elements matched, so this was a config-honouring gap, not corruption.
static RDB_COMPRESSION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Set by the runtime when `rdbcompression` is applied, at startup and on CONFIG SET.
pub fn set_rdb_compression(enabled: bool) {
    RDB_COMPRESSION.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[must_use]
pub fn rdb_compression_enabled() -> bool {
    RDB_COMPRESSION.load(std::sync::atomic::Ordering::Relaxed)
}

/// Process-global mirror of Redis `server.rdb_checksum`. When disabled, RDB
/// encoding writes an 8-byte zero trailer and RDB decoding skips CRC64
/// verification (matching `rdb.c: if (server.rdb_checksum) ...`).
static RDB_CHECKSUM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Set by the runtime when `rdbchecksum` is applied, at startup and on CONFIG SET.
pub fn set_rdb_checksum(enabled: bool) {
    RDB_CHECKSUM.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[must_use]
pub fn rdb_checksum_enabled() -> bool {
    RDB_CHECKSUM.load(std::sync::atomic::Ordering::Relaxed)
}

/// True if an RDB-encoded string carries the `0xC3` LZF special encoding.
///
/// A holder of a RETAINED rdb string needs this to know whether splicing it back
/// verbatim still spells what `rdb_encode_string` would spell under the CURRENT
/// `rdb-compression` setting.
#[must_use]
pub fn rdb_string_is_lzf_framed(raw: &[u8]) -> bool {
    raw.first() == Some(&0xC3)
}

#[inline]
fn rdb_encode_string(buf: &mut Vec<u8>, data: &[u8]) {
    // Fast path: strings <= 20 bytes never compress in upstream Redis, so skip the atomic
    // load of RDB_COMPRESSION entirely.
    if let Ok(len) = u8::try_from(data.len())
        && len <= 20
    {
        buf.push(len);
        buf.extend_from_slice(data);
        return;
    }
    rdb_encode_string_with(buf, data, rdb_compression_enabled());
}

/// The flag is a parameter here so tests can exercise BOTH arms without mutating the process
/// global — `feedback_shared_oracle_config_pollution` is on record about a test that flips a
/// shared setting racing every other test in the binary.
#[inline]
fn rdb_encode_string_with(buf: &mut Vec<u8>, data: &[u8], compress: bool) {
    // Upstream skips LZF below this threshold because even a run of
    // repeated bytes cannot compress enough to beat the wire overhead.
    if let Ok(len @ 0..=20) = u8::try_from(data.len()) {
        buf.push(len);
        buf.extend_from_slice(data);
        return;
    }

    // Upstream gates the whole LZF attempt on `server.rdb_compression`; with it off the raw
    // form is emitted even when the string would have compressed well.
    if !compress {
        rdb_encode_length(buf, data.len());
        buf.extend_from_slice(data);
        return;
    }

    // Upstream's compressed-fits budget: `out_len = in_len - 4`.
    // lzf_compress_into_buf returns 0 if it can't fit within that.
    let budget = data.len() - 4;
    let compressed_emitted = LZF_OUT_SCRATCH.with(|out_cell| {
        let mut out = out_cell.borrow_mut();
        let written = lzf_compress_into_buf::<true>(data, budget, &mut out);
        if written > 0 {
            let raw_size = rdb_length_size(data.len()) + data.len();
            let lzf_size = 1 + rdb_length_size(written) + rdb_length_size(data.len()) + written;
            if lzf_size < raw_size {
                buf.push(0xC3);
                rdb_encode_length(buf, written);
                rdb_encode_length(buf, data.len());
                buf.extend_from_slice(&out[..written]);
                if out.capacity() > 64 * 1024 {
                    out.truncate(64 * 1024);
                    out.shrink_to(64 * 1024);
                }
                return true;
            }
        }
        if out.capacity() > 64 * 1024 {
            out.truncate(64 * 1024);
            out.shrink_to(64 * 1024);
        }
        false
    });
    if compressed_emitted {
        return;
    }
    rdb_encode_length(buf, data.len());
    buf.extend_from_slice(data);
}

const fn reflect_u64(mut data: u64) -> u64 {
    let mut reflected = data & 1;
    let mut bit = 1;
    while bit < 64 {
        data >>= 1;
        reflected = (reflected << 1) | (data & 1);
        bit += 1;
    }
    reflected
}

const fn crc64_redis_table_entry(index: u8) -> u64 {
    let mut crc = index as u64;
    let mut bit = 0;
    while bit < 8 {
        if (crc & 1) != 0 {
            crc = (crc >> 1) ^ CRC64_REDIS_REFLECTED_POLY;
        } else {
            crc >>= 1;
        }
        bit += 1;
    }
    crc
}

const fn build_crc64_redis_table() -> [u64; 256] {
    let mut table = [0_u64; 256];
    let mut index = 0;
    while index < 256 {
        table[index] = crc64_redis_table_entry(index as u8);
        index += 1;
    }
    table
}

/// Slice-by-16 acceleration tables for `crc64_redis`. `table[0]` is the standard
/// byte table; `table[k][n]` folds `table[0][n]` through `k` additional byte
/// steps. This is the const-built equivalent of Redis `crcspeed`'s little-endian
/// table init, extended from slice-by-8 to slice-by-16 so the main loop consumes
/// 16 input bytes per iteration via two little-endian word loads + sixteen table
/// lookups. Halving the iteration count (and exposing two independent word loads
/// for ILP) measured -10.5% time on 1MB/4KB and -28% on 64B payloads vs the
/// slice-by-8 form, interleaved isolated A/B — CRC runs over the full payload on
/// every DUMP/RESTORE/RDB checksum, so fr now beats Redis 7.2.4's slice-by-8.
/// (frankenredis-3qhkr; slice-by-16 CrimsonHawk)
const fn build_crc64_redis_slice() -> [[u64; 256]; 16] {
    let mut tables = [[0_u64; 256]; 16];
    tables[0] = CRC64_REDIS_TABLE;
    let mut n = 0;
    while n < 256 {
        let mut crc = tables[0][n];
        let mut k = 1;
        while k < 16 {
            crc = tables[0][(crc & 0xff) as usize] ^ (crc >> 8);
            tables[k][n] = crc;
            k += 1;
        }
        n += 1;
    }
    tables
}

static CRC64_REDIS_SLICE: [[u64; 256]; 16] = build_crc64_redis_slice();

/// Redis CRC-64 (Jones reflected polynomial). Large buffers fold through
/// `fr_simd::crc64` (PCLMULQDQ carry-less multiply, ~an order of magnitude past the table on the
/// checksum-heavy DUMP/RDB path); everything else stays on the slice-by-16 table below, which is
/// already faster than the table for short inputs. `fr_simd::crc64` is proven bit-identical to this
/// table impl (see `crc64_pclmul_matches_slice_table`), so DUMP/RESTORE/RDB checksums are
/// unchanged. `fr-simd` isolates the narrow `unsafe`; `fr-persist` keeps `#![forbid(unsafe_code)]`.
/// (frankenredis-3qhkr slice-by-16 CrimsonHawk; pclmul cc_fr)
pub fn crc64_redis(data: &[u8]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // Threshold 1 KiB: null-gated A/B (fr-simd `crc64` bench) puts the pclmul-vs-table crossover
        // near 384 B; below ~512 B the fold's fixed reduction cost loses to the slice-by-16 table,
        // and the table is measured against slice-by-8 so the real crossover vs *this* table is a
        // little higher. 1 KiB stays safely on the winning side (≥1.6x vs slice-by-16 there, rising
        // to ~4.9x at 1 MiB) with no regression on small DUMPs.
        // Threshold 512: the pclmul kernel is now fold-by-4 (four independent accumulators,
        // fr-simd 990cfe75c), which shifted the pclmul-vs-slice-by-16 crossover down from the
        // fold-by-1 era. A same-binary A/B (`benches/crc64_threshold.rs`, fold4 vs this table,
        // null-gated) placed the crossover below 512 B; 512 keeps margin while capturing the
        // common medium-collection DUMP/RESTORE payload band (512..1024 B) that the old 1024
        // threshold left on the slower table. Byte-identical either side (fold4 == table for all
        // lengths, gated by `crc64_pclmul_matches_slice_table`).
        if data.len() >= 512 && std::arch::is_x86_feature_detected!("pclmulqdq") {
            return fr_simd::crc64(data);
        }
    }
    crc64_redis_slice_table(data)
}

/// Incremental Redis CRC-64/Jones update over `data`, continuing from `initial_crc`.
///
/// Byte-for-byte identical to [`crc64_redis`] across arbitrary chunk boundaries.
#[must_use]
pub fn crc64_redis_update(mut crc: u64, data: &[u8]) -> u64 {
    let (chunks, remainder) = data.as_chunks::<16>();
    for chunk in chunks {
        let one = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]) ^ crc;
        let two = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        crc = CRC64_REDIS_SLICE[15][(one & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[14][((one >> 8) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[13][((one >> 16) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[12][((one >> 24) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[11][((one >> 32) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[10][((one >> 40) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[9][((one >> 48) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[8][((one >> 56) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[7][(two & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[6][((two >> 8) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[5][((two >> 16) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[4][((two >> 24) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[3][((two >> 32) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[2][((two >> 40) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[1][((two >> 48) & 0xff) as usize]
            ^ CRC64_REDIS_SLICE[0][((two >> 56) & 0xff) as usize];
    }
    for &byte in remainder {
        crc = (crc >> 8) ^ CRC64_REDIS_SLICE[0][((crc as u8) ^ byte) as usize];
    }
    crc
}

/// Streaming Redis CRC-64/Jones accumulator for bounded chunk-by-chunk RDB writers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Crc64Hasher {
    crc: u64,
}

impl Crc64Hasher {
    #[must_use]
    pub const fn new() -> Self {
        Self { crc: 0 }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.crc = crc64_redis_update(self.crc, data);
    }

    #[must_use]
    pub const fn finalize(self) -> u64 {
        self.crc
    }
}

/// Slice-by-16 table CRC-64/Jones — the `< threshold` / no-`pclmulqdq` arm of [`crc64_redis`], and
/// the ORIG reference for the pclmul-vs-table threshold A/B in `benches/crc64_threshold.rs`.
/// Byte-identical to [`crc64_redis`] (and to `fr_simd::crc64`) for every input.
#[doc(hidden)]
#[must_use]
pub fn crc64_redis_slice_table(data: &[u8]) -> u64 {
    crc64_redis_update(0, data)
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = std::fs::File::open(parent)?;
    dir.sync_all()?;
    Ok(())
}

/// Compact-encoding thresholds for `encode_rdb_with_options`. When
/// `Some`, the encoder selects upstream-compatible compact RDB type
/// tags (`RDB_TYPE_SET_INTSET=11`, `_SET_LISTPACK=20`,
/// `_HASH_LISTPACK=16`, `_ZSET_LISTPACK=17`, `_LIST_QUICKLIST_2=18`)
/// for shapes whose cardinality / per-element byte size fits within
/// the matching threshold. When `None`, the encoder always emits the
/// canonical (non-compact) tags 1/2/4/5 — preserving the historical
/// `encode_rdb` behavior. Defaults mirror Redis 7.2 vanilla.
/// (br-frankenredis-91kt)
#[derive(Debug, Clone, Copy)]
pub struct CompactRdbThresholds {
    pub hash_max_listpack_entries: usize,
    pub hash_max_listpack_value: usize,
    pub set_max_intset_entries: usize,
    pub set_max_listpack_entries: usize,
    pub set_max_listpack_value: usize,
    pub zset_max_listpack_entries: usize,
    pub zset_max_listpack_value: usize,
    /// Upper bound on the listpack body emitted for an
    /// `RDB_TYPE_LIST_QUICKLIST_2` PACKED node (mirrors upstream
    /// `list-max-listpack-size`'s byte interpretation, default 8 KiB).
    pub list_max_listpack_size: usize,
}

impl Default for CompactRdbThresholds {
    fn default() -> Self {
        Self {
            // (frankenredis-0o5hj) Upstream Redis 7.2.4 default is 512
            // (config.c:3215). Prior comment claiming 128 was wrong.
            hash_max_listpack_entries: 512,
            hash_max_listpack_value: 64,
            set_max_intset_entries: 512,
            set_max_listpack_entries: 128,
            set_max_listpack_value: 64,
            zset_max_listpack_entries: 128,
            zset_max_listpack_value: 64,
            list_max_listpack_size: 8192,
        }
    }
}

/// Options for `encode_rdb_with_options`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RdbEncodeOptions {
    /// When `Some`, emit compact RDB type tags for shapes within the
    /// supplied thresholds. When `None`, always emit canonical tags.
    pub compact: Option<CompactRdbThresholds>,
}

/// Encode a complete RDB file using the supplied encoding options.
#[must_use]
pub fn encode_rdb_with_options(
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    options: RdbEncodeOptions,
) -> Vec<u8> {
    encode_rdb_internal(entries, aux, &[], options)
}

/// Encode a complete RDB file including FUNCTION library payloads.
///
/// Each entry of `functions` is a library's source code, emitted as a
/// `RDB_OPCODE_FUNCTION2` record at the head of the file (after aux, before the
/// keyspace) exactly as redis writes it, so the libraries survive a save/load
/// round-trip. (frankenredis-tm139)
#[must_use]
pub fn encode_rdb_with_functions(
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
) -> Vec<u8> {
    encode_rdb_internal(
        entries,
        aux,
        functions,
        RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        },
    )
}

/// Encode a complete RDB file including FUNCTION libraries, choosing compact
/// type tags against the supplied (live) thresholds rather than the compiled
/// defaults. (frankenredis-2j9wz) The snapshot path must save each collection by
/// its ACTUAL in-memory encoding: a listpack set/hash that fits only because the
/// runtime raised `*-max-listpack-entries` above the default would otherwise be
/// emitted as the plain `RDB_TYPE_SET`/`RDB_TYPE_HASH` and reload with a
/// different (hashtable) encoding, breaking DUMP byte-stability across DEBUG
/// RELOAD. Passing the live thresholds keeps the saved tag in lock-step with the
/// in-memory encoding the thresholds produced.
#[must_use]
pub fn encode_rdb_with_functions_and_thresholds(
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
    thresholds: CompactRdbThresholds,
) -> Vec<u8> {
    encode_rdb_internal(
        entries,
        aux,
        functions,
        RdbEncodeOptions {
            compact: Some(thresholds),
        },
    )
}

/// (frankenredis-rc-info-persistence-aof-fields-2qwr3) Encode an RDB AUX field.
///
/// Upstream Redis 7.2.4 (`rdbSaveInfoAuxFields` / `rdbSaveAuxFieldStrInt`) writes the
/// standard metadata fields (`redis-bits`, `aof-base`, `ctime`, `used-mem`) with
/// integer encodings rather than raw length-prefixed strings:
/// - `redis-bits` and `aof-base` are written as 8-bit integers (`0xC0` opcode + 1 byte value).
/// - `ctime` and `used-mem` are written as 32-bit little-endian integers (`0xC2` opcode + 4 bytes).
///
/// All other fields (e.g. `redis-ver`, `repl-id`, arbitrary custom keys) and values that
/// do not parse as integers are emitted as standard length-prefixed strings via `rdb_encode_string`.
fn encode_rdb_aux_field(buf: &mut Vec<u8>, key: &str, value: &str, compress: bool) {
    buf.push(RDB_OPCODE_AUX);
    rdb_encode_string_with(buf, key.as_bytes(), compress);
    match key {
        "redis-bits" | "aof-base" => {
            if let Ok(num) = value.parse::<i8>() {
                buf.push(0xC0);
                buf.push(num as u8);
                return;
            }
        }
        "ctime" | "used-mem" => {
            if let Ok(num) = value.parse::<i64>() {
                buf.push(0xC2);
                buf.extend_from_slice(&(num as i32).to_le_bytes());
                return;
            }
        }
        _ => {}
    }
    rdb_encode_string_with(buf, value.as_bytes(), compress);
}

/// Encode a complete RDB file from borrowed entries including FUNCTION libraries,
/// choosing compact type tags against the supplied (live) thresholds rather than
/// the compiled defaults.
///
/// Callers must pass entries sorted by `(db, key)`; debug builds assert that contract.
#[must_use]
pub fn encode_rdb_borrowed_with_functions_and_thresholds<'a>(
    entries: &[RdbEntryRef<'a>],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
    thresholds: CompactRdbThresholds,
) -> Vec<u8> {
    encode_rdb_borrowed_internal(
        entries,
        aux,
        functions,
        RdbEncodeOptions {
            compact: Some(thresholds),
        },
    )
}

/// Single-pass streaming RDB encoder that serializes sorted entries straight into
/// the output buffer using reusable scratch buffers instead of materializing an
/// intermediate `Vec<RdbEntryRef>` and per-collection heap blobs.
///
/// Produces bit-for-bit identical output to
/// [`encode_rdb_borrowed_with_functions_and_thresholds`]. (frankenredis-gu5nf.33)
pub struct RdbStreamEncoder {
    buf: Vec<u8>,
    lp_scratch: Vec<u8>,
    score_scratch: Vec<u8>,
    options: RdbEncodeOptions,
    compress: bool,
}

impl RdbStreamEncoder {
    #[must_use]
    pub fn new(
        expected_entries: usize,
        aux: &[(&str, &str)],
        functions: &[&[u8]],
        thresholds: CompactRdbThresholds,
    ) -> Self {
        let initial_cap = 128usize.saturating_add(expected_entries.saturating_mul(40));
        let mut buf = Vec::with_capacity(initial_cap);
        buf.extend_from_slice(&RDB_MAGIC_HEADER);

        let compress = rdb_compression_enabled();
        for (key, value) in aux {
            encode_rdb_aux_field(&mut buf, key, value, compress);
        }
        for code in functions {
            buf.push(RDB_OPCODE_FUNCTION2);
            rdb_encode_string_with(&mut buf, code, compress);
        }

        Self {
            buf,
            lp_scratch: Vec::with_capacity(256),
            score_scratch: Vec::with_capacity(32),
            options: RdbEncodeOptions {
                compact: Some(thresholds),
            },
            compress,
        }
    }

    pub fn begin_db(&mut self, db: usize, key_count: usize, expires_count: usize) {
        self.buf.push(RDB_OPCODE_SELECTDB);
        rdb_encode_length(&mut self.buf, db);
        self.buf.push(RDB_OPCODE_RESIZEDB);
        rdb_encode_length(&mut self.buf, key_count);
        rdb_encode_length(&mut self.buf, expires_count);
    }

    #[inline]
    fn write_expire_prefix(&mut self, expire_ms: Option<u64>) {
        if let Some(ms) = expire_ms {
            self.buf.push(RDB_OPCODE_EXPIRETIME_MS);
            self.buf.extend_from_slice(&ms.to_le_bytes());
        }
    }

    #[inline]
    pub fn write_string(&mut self, key: &[u8], value: &[u8], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_STRING);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        rdb_encode_string_with(&mut self.buf, value, self.compress);
    }

    #[inline]
    pub fn write_integer(&mut self, key: &[u8], val: i64, expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_STRING);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        if (0..10).contains(&val) {
            self.buf.push(1);
            self.buf.push(b'0' + val as u8);
        } else {
            let mut digits = [0u8; 20];
            let (neg, uval) = if val < 0 {
                (true, (val as i128).unsigned_abs() as u64)
            } else {
                (false, val as u64)
            };
            let mut pos = fr_protocol::write_u64_digits(&mut digits, 20, uval);
            if neg {
                pos -= 1;
                digits[pos] = b'-';
            }
            self.buf.push((20 - pos) as u8);
            self.buf.extend_from_slice(&digits[pos..]);
        }
    }

    #[inline]
    pub fn write_list_quicklist2_retained(
        &mut self,
        key: &[u8],
        raw: &[u8],
        expire_ms: Option<u64>,
    ) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.extend_from_slice(raw);
    }

    #[inline]
    pub fn write_set_listpack_retained(&mut self, key: &[u8], raw: &[u8], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_SET_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.extend_from_slice(raw);
    }

    #[inline]
    pub fn write_hash_listpack_retained(&mut self, key: &[u8], raw: &[u8], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_HASH_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.extend_from_slice(raw);
    }

    #[inline]
    pub fn write_zset_listpack_retained(&mut self, key: &[u8], raw: &[u8], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_ZSET_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.extend_from_slice(raw);
    }

    #[inline]
    pub fn write_stream_listpacks3(&mut self, key: &[u8], raw: &[u8], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        self.buf.push(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.extend_from_slice(raw);
    }

    pub fn write_intset(&mut self, key: &[u8], members: &[i64], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        let width = intset_width(members);
        if encode_sorted_intset_blob_into(&mut self.lp_scratch, members, width) {
            self.buf.push(RDB_TYPE_SET_INTSET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        } else {
            self.buf.push(RDB_TYPE_SET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_length(&mut self.buf, members.len());
            let mut scratch = [0u8; 20];
            for member in members {
                let start = decimal_i64_into(&mut scratch, *member);
                rdb_encode_string_with(&mut self.buf, &scratch[start..], self.compress);
            }
        }
    }

    pub fn write_intset_i16(&mut self, key: &[u8], members: &[i16], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        if encode_sorted_i16_intset_blob_into(&mut self.lp_scratch, members) {
            self.buf.push(RDB_TYPE_SET_INTSET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        } else {
            self.buf.push(RDB_TYPE_SET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_length(&mut self.buf, members.len());
            let mut scratch = [0u8; 20];
            for &member in members {
                let start = decimal_i64_into(&mut scratch, i64::from(member));
                rdb_encode_string_with(&mut self.buf, &scratch[start..], self.compress);
            }
        }
    }

    pub fn write_intset_i32(&mut self, key: &[u8], members: &[i32], expire_ms: Option<u64>) {
        self.write_expire_prefix(expire_ms);
        if encode_sorted_i32_intset_blob_into(&mut self.lp_scratch, members) {
            self.buf.push(RDB_TYPE_SET_INTSET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        } else {
            self.buf.push(RDB_TYPE_SET);
            rdb_encode_string_with(&mut self.buf, key, self.compress);
            rdb_encode_length(&mut self.buf, members.len());
            let mut scratch = [0u8; 20];
            for &member in members {
                let start = decimal_i64_into(&mut scratch, i64::from(member));
                rdb_encode_string_with(&mut self.buf, &scratch[start..], self.compress);
            }
        }
    }

    pub fn try_write_hash_listpack<'a, I>(
        &mut self,
        key: &[u8],
        iter: I,
        pair_count: usize,
        expire_ms: Option<u64>,
    ) -> bool
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    {
        let Some(thresholds) = self.options.compact.as_ref() else {
            return false;
        };
        if pair_count > thresholds.hash_max_listpack_entries {
            return false;
        }
        let max_val = thresholds.hash_max_listpack_value;
        self.lp_scratch.clear();
        self.lp_scratch.extend_from_slice(&[0u8; 6]);
        for (f, v) in iter {
            if f.len() > max_val || v.len() > max_val {
                return false;
            }
            encode_listpack_entry(&mut self.lp_scratch, f);
            encode_listpack_entry(&mut self.lp_scratch, v);
        }
        if !finish_listpack_blob_in_place(&mut self.lp_scratch, pair_count.saturating_mul(2)) {
            return false;
        }
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_HASH_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        true
    }

    pub fn try_write_set_listpack<'a, I>(
        &mut self,
        key: &[u8],
        iter: I,
        member_count: usize,
        expire_ms: Option<u64>,
    ) -> bool
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        let Some(thresholds) = self.options.compact.as_ref() else {
            return false;
        };
        if member_count > thresholds.set_max_listpack_entries {
            return false;
        }
        let max_val = thresholds.set_max_listpack_value;
        let mut all_ints = member_count <= thresholds.set_max_intset_entries && member_count > 0;
        self.lp_scratch.clear();
        self.lp_scratch.extend_from_slice(&[0u8; 6]);
        for m in iter {
            if m.len() > max_val {
                return false;
            }
            if all_ints
                && (!matches!(m.first(), Some(&b) if b.is_ascii_digit() || b == b'-')
                    || parse_listpack_integer(m).is_none())
            {
                all_ints = false;
            }
            encode_listpack_entry(&mut self.lp_scratch, m);
        }
        if all_ints || !finish_listpack_blob_in_place(&mut self.lp_scratch, member_count) {
            return false;
        }
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_SET_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        true
    }

    pub fn try_write_zset_listpack<'a, I>(
        &mut self,
        key: &[u8],
        iter: I,
        member_count: usize,
        expire_ms: Option<u64>,
    ) -> bool
    where
        I: IntoIterator<Item = (&'a [u8], f64)>,
    {
        let Some(thresholds) = self.options.compact.as_ref() else {
            return false;
        };
        if member_count > thresholds.zset_max_listpack_entries {
            return false;
        }
        let max_val = thresholds.zset_max_listpack_value;
        self.lp_scratch.clear();
        self.lp_scratch.extend_from_slice(&[0u8; 6]);
        for (member, score) in iter {
            if member.len() > max_val || score.is_nan() {
                return false;
            }
            encode_zset_score_listpack_entry_with_scratch(
                &mut self.lp_scratch,
                member,
                score,
                &mut self.score_scratch,
            );
        }
        if !finish_listpack_blob_in_place(&mut self.lp_scratch, member_count.saturating_mul(2)) {
            return false;
        }
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_ZSET_LISTPACK);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        true
    }

    /// Encode a non-empty list that fits inside a single PACKED quicklist2 node
    /// directly via `lp_scratch` with zero heap allocations. Returns `false` if
    /// the list requires multiple nodes or a PLAIN node so the caller falls back
    /// to the general multi-node encoder.
    pub fn try_write_list_single_packed_node<'a, I>(
        &mut self,
        key: &[u8],
        iter: I,
        item_count: usize,
        expire_ms: Option<u64>,
    ) -> bool
    where
        I: IntoIterator<Item = &'a [u8]>,
    {
        const QUICKLIST_PACKED_THRESHOLD: usize = 1 << 30;
        let Some(thresholds) = self.options.compact.as_ref() else {
            return false;
        };
        if item_count == 0 {
            return false;
        }
        let budget = thresholds.list_max_listpack_size;
        self.lp_scratch.clear();
        self.lp_scratch.extend_from_slice(&[0u8; 6]);
        for item in iter {
            if item.len() > budget || item.len() >= QUICKLIST_PACKED_THRESHOLD {
                return false;
            }
            encode_listpack_entry(&mut self.lp_scratch, item);
            if item_count > 1 && self.lp_scratch.len() + 1 > budget {
                return false;
            }
        }
        if !finish_listpack_blob_in_place(&mut self.lp_scratch, item_count) {
            return false;
        }
        self.write_expire_prefix(expire_ms);
        self.buf.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string_with(&mut self.buf, key, self.compress);
        self.buf.push(1); // 1 quicklist node
        self.buf.push(2); // QUICKLIST_NODE_CONTAINER_PACKED
        rdb_encode_string_with(&mut self.buf, &self.lp_scratch, self.compress);
        true
    }

    pub fn write_entry_ref(&mut self, entry: &RdbEntryRef<'_>) {
        encode_rdb_entry_borrowed(&mut self.buf, entry, &self.options, self.compress);
    }

    /// Construct a bounded streaming encoder sized for `chunk_cap` rather than
    /// pre-allocating a buffer for the entire keyspace.
    #[must_use]
    pub fn new_streaming(
        chunk_cap: usize,
        aux: &[(&str, &str)],
        functions: &[&[u8]],
        thresholds: CompactRdbThresholds,
        compress: bool,
    ) -> Self {
        let initial_cap = chunk_cap.clamp(128, 1024 * 1024);
        let mut buf = Vec::with_capacity(initial_cap);
        buf.extend_from_slice(&RDB_MAGIC_HEADER);

        for (key, value) in aux {
            encode_rdb_aux_field(&mut buf, key, value, compress);
        }
        for code in functions {
            buf.push(RDB_OPCODE_FUNCTION2);
            rdb_encode_string_with(&mut buf, code, compress);
        }

        Self {
            buf,
            lp_scratch: Vec::with_capacity(256),
            score_scratch: Vec::with_capacity(32),
            options: RdbEncodeOptions {
                compact: Some(thresholds),
            },
            compress,
        }
    }

    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    #[must_use]
    pub fn buffer_memory_bytes(&self) -> usize {
        self.buf
            .capacity()
            .saturating_add(self.lp_scratch.capacity())
            .saturating_add(self.score_scratch.capacity())
    }

    /// Flush currently buffered RDB bytes to `sink`, clearing `buf` and capping
    /// retained scratch capacity to `max_retain_cap` (floored at 4 KiB).
    pub fn flush_buffer_into<E>(
        &mut self,
        max_retain_cap: usize,
        mut sink: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<usize, E> {
        if self.buf.is_empty() {
            return Ok(0);
        }
        let written = self.buf.len();
        sink(&self.buf)?;
        self.buf.clear();
        let retain = max_retain_cap.max(4096);
        if self.buf.capacity() > retain {
            self.buf.shrink_to(retain);
        }
        if self.lp_scratch.capacity() > retain {
            self.lp_scratch.clear();
            self.lp_scratch.shrink_to(retain);
        }
        Ok(written)
    }

    /// Release all internal encoder buffers so live temporary memory drops to zero.
    pub fn release_buffers(&mut self) {
        self.buf = Vec::new();
        self.lp_scratch = Vec::new();
        self.score_scratch = Vec::new();
    }

    /// Build the final 9-byte RDB EOF + little-endian CRC-64 trailer given the
    /// running CRC-64 over all bytes written prior to EOF.
    #[must_use]
    pub fn rdb_eof_trailer(checksum_enabled: bool, running_crc: u64) -> [u8; 9] {
        let crc_with_eof = crc64_redis_update(running_crc, &[RDB_OPCODE_EOF]);
        let final_crc = if checksum_enabled { crc_with_eof } else { 0 };
        let le = final_crc.to_le_bytes();
        [
            RDB_OPCODE_EOF,
            le[0],
            le[1],
            le[2],
            le[3],
            le[4],
            le[5],
            le[6],
            le[7],
        ]
    }

    #[must_use]
    pub fn finish(mut self) -> Vec<u8> {
        self.buf.push(RDB_OPCODE_EOF);
        let checksum = if rdb_checksum_enabled() {
            crc64_redis(&self.buf)
        } else {
            0
        };
        self.buf.extend_from_slice(&checksum.to_le_bytes());
        self.buf
    }
}

/// Encode a complete RDB file for an already-sorted, string-only keyspace.
///
/// This mirrors `encode_rdb_with_functions` for `RdbValue::String` entries but
/// avoids materializing `RdbEntry`/`RdbValue` vectors when the runtime can borrow
/// store keys and values directly. Callers must pass entries sorted by `(db, key)`;
/// debug builds assert that contract.
#[must_use]
pub fn encode_rdb_string_entries_with_functions(
    entries: &[RdbStringEntryRef<'_>],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
) -> Vec<u8> {
    debug_assert!(entries.windows(2).all(|pair| {
        pair[0].db < pair[1].db || (pair[0].db == pair[1].db && pair[0].key <= pair[1].key)
    }));

    let initial_cap = 128usize.saturating_add(entries.len().saturating_mul(32));
    let mut buf = Vec::with_capacity(initial_cap);

    buf.extend_from_slice(&RDB_MAGIC_HEADER);

    let compress = rdb_compression_enabled();

    for (key, value) in aux {
        encode_rdb_aux_field(&mut buf, key, value, compress);
    }

    for code in functions {
        buf.push(RDB_OPCODE_FUNCTION2);
        rdb_encode_string_with(&mut buf, code, compress);
    }

    let (first_db, is_single_db, single_db_expires) = if entries.is_empty() {
        (0, true, 0)
    } else if entries.len() == 1 {
        (
            entries[0].db,
            true,
            usize::from(entries[0].expire_ms.is_some()),
        )
    } else {
        let first_db = entries[0].db;
        let is_single = first_db == entries[entries.len() - 1].db;
        let expires = if is_single {
            entries.iter().filter(|e| e.expire_ms.is_some()).count()
        } else {
            0
        };
        (first_db, is_single, expires)
    };

    if is_single_db {
        if !entries.is_empty() {
            let db = first_db;
            let db_expires = single_db_expires;

            buf.push(RDB_OPCODE_SELECTDB);
            rdb_encode_length(&mut buf, db);
            buf.push(RDB_OPCODE_RESIZEDB);
            rdb_encode_length(&mut buf, entries.len());
            rdb_encode_length(&mut buf, db_expires);

            for entry in entries {
                if let Some(ms) = entry.expire_ms {
                    buf.push(RDB_OPCODE_EXPIRETIME_MS);
                    buf.extend_from_slice(&ms.to_le_bytes());
                }

                buf.push(RDB_TYPE_STRING);
                rdb_encode_string_with(&mut buf, entry.key, compress);
                rdb_encode_string_with(&mut buf, entry.value, compress);
            }
        }
    } else {
        let mut group_start = 0usize;
        while group_start < entries.len() {
            let db = entries[group_start].db;
            let mut group_end = group_start;
            let mut db_expires = 0usize;
            while group_end < entries.len() && entries[group_end].db == db {
                if entries[group_end].expire_ms.is_some() {
                    db_expires += 1;
                }
                group_end += 1;
            }

            buf.push(RDB_OPCODE_SELECTDB);
            rdb_encode_length(&mut buf, db);
            buf.push(RDB_OPCODE_RESIZEDB);
            rdb_encode_length(&mut buf, group_end - group_start);
            rdb_encode_length(&mut buf, db_expires);

            for entry in &entries[group_start..group_end] {
                if let Some(ms) = entry.expire_ms {
                    buf.push(RDB_OPCODE_EXPIRETIME_MS);
                    buf.extend_from_slice(&ms.to_le_bytes());
                }

                buf.push(RDB_TYPE_STRING);
                rdb_encode_string_with(&mut buf, entry.key, compress);
                rdb_encode_string_with(&mut buf, entry.value, compress);
            }
            group_start = group_end;
        }
    }

    buf.push(RDB_OPCODE_EOF);
    let checksum = if rdb_checksum_enabled() {
        crc64_redis(&buf)
    } else {
        0
    };
    buf.extend_from_slice(&checksum.to_le_bytes());

    buf
}

/// Encode a complete RDB file from a set of entries.
///
/// Convenience wrapper around `encode_rdb_with_options` using upstream
/// Redis's default compact-encoding thresholds. Small lists, sets,
/// hashes, and sorted sets therefore re-emit with the compact type tags
/// Redis itself would choose (`LIST_QUICKLIST_2`, `SET_INTSET`,
/// `SET_LISTPACK`, `HASH_LISTPACK`, `ZSET_LISTPACK`) instead of the
/// canonical-only tags.
#[must_use]
pub fn encode_rdb(entries: &[RdbEntry], aux: &[(&str, &str)]) -> Vec<u8> {
    encode_rdb_internal(
        entries,
        aux,
        &[],
        RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        },
    )
}

fn encode_rdb_internal(
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
    options: RdbEncodeOptions,
) -> Vec<u8> {
    let initial_cap = 128usize.saturating_add(entries.len().saturating_mul(64));
    let mut buf = Vec::with_capacity(initial_cap);

    // Magic + version
    buf.extend_from_slice(&RDB_MAGIC_HEADER);

    let compress = rdb_compression_enabled();

    // Auxiliary fields (metadata like redis-ver, ctime, etc.)
    for (key, value) in aux {
        encode_rdb_aux_field(&mut buf, key, value, compress);
    }

    // FUNCTION libraries are written after aux and before the keyspace, one
    // RDB_OPCODE_FUNCTION2 record (the library source) each.
    for code in functions {
        buf.push(RDB_OPCODE_FUNCTION2);
        rdb_encode_string_with(&mut buf, code, compress);
    }

    let (first_db, is_single_db, is_sorted, single_db_expires) = if entries.is_empty() {
        (0, true, true, 0)
    } else if entries.len() == 1 {
        (
            entries[0].db,
            true,
            true,
            usize::from(entries[0].expire_ms.is_some()),
        )
    } else {
        let first_db = entries[0].db;
        let mut single_db = true;
        let mut sorted = true;
        let mut expires = usize::from(entries[0].expire_ms.is_some());
        for pair in entries.windows(2) {
            if pair[1].expire_ms.is_some() {
                expires += 1;
            }
            if single_db && pair[1].db != first_db {
                single_db = false;
            }
            if sorted {
                if single_db {
                    if pair[0].key > pair[1].key {
                        sorted = false;
                    }
                } else if pair[0].db > pair[1].db
                    || (pair[0].db == pair[1].db && pair[0].key > pair[1].key)
                {
                    sorted = false;
                }
            }
        }
        (first_db, single_db, sorted, expires)
    };

    if is_sorted {
        if is_single_db {
            if !entries.is_empty() {
                let db = first_db;
                let db_expires = single_db_expires;
                buf.push(RDB_OPCODE_SELECTDB);
                rdb_encode_length(&mut buf, db);
                buf.push(RDB_OPCODE_RESIZEDB);
                rdb_encode_length(&mut buf, entries.len());
                rdb_encode_length(&mut buf, db_expires);

                for entry in entries {
                    encode_rdb_entry(&mut buf, entry, &options, compress);
                }
            }
        } else {
            let mut group_start = 0usize;
            while group_start < entries.len() {
                let db = entries[group_start].db;
                let mut group_end = group_start;
                let mut db_expires = 0usize;
                while group_end < entries.len() && entries[group_end].db == db {
                    if entries[group_end].expire_ms.is_some() {
                        db_expires += 1;
                    }
                    group_end += 1;
                }

                buf.push(RDB_OPCODE_SELECTDB);
                rdb_encode_length(&mut buf, db);
                buf.push(RDB_OPCODE_RESIZEDB);
                rdb_encode_length(&mut buf, group_end - group_start);
                rdb_encode_length(&mut buf, db_expires);

                for entry in &entries[group_start..group_end] {
                    encode_rdb_entry(&mut buf, entry, &options, compress);
                }
                group_start = group_end;
            }
        }
    } else {
        let mut sorted_entries: Vec<&RdbEntry> = entries.iter().collect();
        if is_single_db {
            sorted_entries.sort_unstable_by(|left, right| left.key.cmp(&right.key));

            if !sorted_entries.is_empty() {
                let db = first_db;
                let db_expires = single_db_expires;
                buf.push(RDB_OPCODE_SELECTDB);
                rdb_encode_length(&mut buf, db);
                buf.push(RDB_OPCODE_RESIZEDB);
                rdb_encode_length(&mut buf, sorted_entries.len());
                rdb_encode_length(&mut buf, db_expires);

                for &entry in &sorted_entries {
                    encode_rdb_entry(&mut buf, entry, &options, compress);
                }
            }
        } else {
            sorted_entries.sort_unstable_by(|left, right| {
                left.db
                    .cmp(&right.db)
                    .then_with(|| left.key.cmp(&right.key))
            });

            let mut group_start = 0usize;
            while group_start < sorted_entries.len() {
                let db = sorted_entries[group_start].db;
                let mut group_end = group_start;
                let mut db_expires = 0usize;
                while group_end < sorted_entries.len() && sorted_entries[group_end].db == db {
                    if sorted_entries[group_end].expire_ms.is_some() {
                        db_expires += 1;
                    }
                    group_end += 1;
                }

                buf.push(RDB_OPCODE_SELECTDB);
                rdb_encode_length(&mut buf, db);
                buf.push(RDB_OPCODE_RESIZEDB);
                rdb_encode_length(&mut buf, group_end - group_start);
                rdb_encode_length(&mut buf, db_expires);

                for &entry in &sorted_entries[group_start..group_end] {
                    encode_rdb_entry(&mut buf, entry, &options, compress);
                }
                group_start = group_end;
            }
        }
    }

    // EOF
    buf.push(RDB_OPCODE_EOF);
    let checksum = if rdb_checksum_enabled() {
        crc64_redis(&buf)
    } else {
        0
    };
    buf.extend_from_slice(&checksum.to_le_bytes());

    buf
}

fn encode_rdb_borrowed_internal<'a>(
    entries: &[RdbEntryRef<'a>],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
    options: RdbEncodeOptions,
) -> Vec<u8> {
    let initial_cap = 128usize.saturating_add(entries.len().saturating_mul(64));
    let mut buf = Vec::with_capacity(initial_cap);

    // Magic + version
    buf.extend_from_slice(&RDB_MAGIC_HEADER);

    let compress = rdb_compression_enabled();

    // Auxiliary fields (metadata like redis-ver, ctime, etc.)
    for (key, value) in aux {
        encode_rdb_aux_field(&mut buf, key, value, compress);
    }

    // FUNCTION libraries are written after aux and before the keyspace, one
    // RDB_OPCODE_FUNCTION2 record (the library source) each.
    for code in functions {
        buf.push(RDB_OPCODE_FUNCTION2);
        rdb_encode_string_with(&mut buf, code, compress);
    }

    debug_assert!(entries.windows(2).all(|pair| {
        pair[0].db < pair[1].db || (pair[0].db == pair[1].db && pair[0].key <= pair[1].key)
    }));

    let (first_db, is_single_db, single_db_expires) = if entries.is_empty() {
        (0, true, 0)
    } else if entries.len() == 1 {
        (
            entries[0].db,
            true,
            usize::from(entries[0].expire_ms.is_some()),
        )
    } else {
        let first_db = entries[0].db;
        let is_single = first_db == entries[entries.len() - 1].db;
        let expires = if is_single {
            entries.iter().filter(|e| e.expire_ms.is_some()).count()
        } else {
            0
        };
        (first_db, is_single, expires)
    };

    if is_single_db {
        if !entries.is_empty() {
            let db = first_db;
            let db_expires = single_db_expires;
            buf.push(RDB_OPCODE_SELECTDB);
            rdb_encode_length(&mut buf, db);
            buf.push(RDB_OPCODE_RESIZEDB);
            rdb_encode_length(&mut buf, entries.len());
            rdb_encode_length(&mut buf, db_expires);

            for entry in entries {
                encode_rdb_entry_borrowed(&mut buf, entry, &options, compress);
            }
        }
    } else {
        let mut group_start = 0usize;
        while group_start < entries.len() {
            let db = entries[group_start].db;
            let mut group_end = group_start;
            let mut db_expires = 0usize;
            while group_end < entries.len() && entries[group_end].db == db {
                if entries[group_end].expire_ms.is_some() {
                    db_expires += 1;
                }
                group_end += 1;
            }

            buf.push(RDB_OPCODE_SELECTDB);
            rdb_encode_length(&mut buf, db);
            buf.push(RDB_OPCODE_RESIZEDB);
            rdb_encode_length(&mut buf, group_end - group_start);
            rdb_encode_length(&mut buf, db_expires);

            for entry in &entries[group_start..group_end] {
                encode_rdb_entry_borrowed(&mut buf, entry, &options, compress);
            }
            group_start = group_end;
        }
    }

    // EOF
    buf.push(RDB_OPCODE_EOF);
    let checksum = if rdb_checksum_enabled() {
        crc64_redis(&buf)
    } else {
        0
    };
    buf.extend_from_slice(&checksum.to_le_bytes());

    buf
}

fn encode_rdb_entry(
    buf: &mut Vec<u8>,
    entry: &RdbEntry,
    options: &RdbEncodeOptions,
    compress: bool,
) {
    // Expiry
    if let Some(ms) = entry.expire_ms {
        buf.push(RDB_OPCODE_EXPIRETIME_MS);
        buf.extend_from_slice(&ms.to_le_bytes());
    }

    // Type + key + value
    match &entry.value {
        RdbValue::String(v) => {
            buf.push(RDB_TYPE_STRING);
            rdb_encode_string_with(buf, &entry.key, compress);
            rdb_encode_string_with(buf, v, compress);
        }
        RdbValue::List(items) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(payload) = encode_compact_list_quicklist2(items, thresholds)
            {
                buf.push(RDB_TYPE_LIST_QUICKLIST_2);
                rdb_encode_string_with(buf, &entry.key, compress);
                buf.extend_from_slice(&payload);
            } else {
                buf.push(RDB_TYPE_LIST);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_length(buf, items.len());
                for item in items {
                    rdb_encode_string_with(buf, item, compress);
                }
            }
        }
        RdbValue::ListQuicklist2Packed(nodes) => {
            buf.push(RDB_TYPE_LIST_QUICKLIST_2);
            rdb_encode_string_with(buf, &entry.key, compress);
            encode_quicklist2_packed_payload_into(buf, nodes, compress);
        }
        // VERBATIM, one level deeper: this is the ENCODED record body, so it
        // is spliced in whole. The arm above re-runs `rdb_encode_string` per
        // node to reproduce bytes already sitting in the value.
        RdbValue::ListQuicklist2Retained { raw, .. } => {
            buf.push(RDB_TYPE_LIST_QUICKLIST_2);
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(raw);
        }
        // VERBATIM: the save side already built exactly the bytes the
        // listpack arm below would have produced, from borrowed members.
        RdbValue::SetListpack(blob) => {
            buf.push(RDB_TYPE_SET_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        // VERBATIM, one level deeper: this blob is the ENCODED string, not
        // the listpack, so it is spliced in whole. `rdb_encode_string` here
        // would re-run `lzf_compress` to reproduce bytes already in the value.
        RdbValue::SetListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_SET_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(raw);
        }
        RdbValue::Set(members) => {
            if let Some(thresholds) = options.compact.as_ref() {
                if let Some(payload) = encode_compact_set_intset(members, thresholds) {
                    buf.push(RDB_TYPE_SET_INTSET);
                    rdb_encode_string_with(buf, &entry.key, compress);
                    buf.extend_from_slice(&payload);
                } else if let Some(blob) = encode_compact_set_listpack_blob(members, thresholds) {
                    buf.push(RDB_TYPE_SET_LISTPACK);
                    rdb_encode_string_with(buf, &entry.key, compress);
                    rdb_encode_string_with(buf, &blob, compress);
                } else {
                    buf.push(RDB_TYPE_SET);
                    rdb_encode_string_with(buf, &entry.key, compress);
                    rdb_encode_length(buf, members.len());
                    for member in members {
                        rdb_encode_string_with(buf, member, compress);
                    }
                }
            } else {
                buf.push(RDB_TYPE_SET);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_length(buf, members.len());
                for member in members {
                    rdb_encode_string_with(buf, member, compress);
                }
            }
        }
        RdbValue::IntSet(members) => {
            // `IntSet` is produced only from a canonical RDB intset;
            // retain that wire representation without decimal-string
            // materialization when the decoded entry is re-emitted.
            let width = intset_width(members);
            if let Some(blob) = encode_sorted_intset_blob(members, width) {
                buf.push(RDB_TYPE_SET_INTSET);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                // An RDB value cannot practically exceed `u32::MAX`
                // entries, but preserve set semantics rather than
                // emitting a malformed intset if one is constructed
                // programmatically beyond that wire limit.
                buf.push(RDB_TYPE_SET);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_length(buf, members.len());
                let mut scratch = [0u8; 20];
                for member in members {
                    let start = decimal_i64_into(&mut scratch, *member);
                    rdb_encode_string_with(buf, &scratch[start..], compress);
                }
            }
        }
        RdbValue::SetHashtable(members) => {
            // (frankenredis-39is8) A hashtable-encoded set always emits
            // the plain RDB_TYPE_SET, regardless of whether its content
            // would otherwise fit intset/listpack — matching upstream's
            // save-by-encoding so the encoding survives a save/load.
            buf.push(RDB_TYPE_SET);
            rdb_encode_string_with(buf, &entry.key, compress);
            rdb_encode_length(buf, members.len());
            for member in members {
                rdb_encode_string_with(buf, member, compress);
            }
        }
        RdbValue::Hash(fields) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(blob) = encode_compact_hash_listpack_blob(fields, thresholds)
            {
                buf.push(RDB_TYPE_HASH_LISTPACK);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                buf.push(RDB_TYPE_HASH);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_length(buf, fields.len());
                for (field, value) in fields {
                    rdb_encode_string_with(buf, field, compress);
                    rdb_encode_string_with(buf, value, compress);
                }
            }
        }
        // (frankenredis-aqkvk) A hash carried in blob form re-encodes
        // VERBATIM. That is not just cheaper than re-deriving a listpack
        // from decoded pairs — it is the more faithful round trip, since
        // upstream saves by ENCODING rather than by re-deriving from
        // content, the same reason `SetHashtable` exists separately from
        // `Set`.
        RdbValue::HashListpack(blob) => {
            buf.push(RDB_TYPE_HASH_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        // VERBATIM, one level deeper: this blob is the ENCODED string, not
        // the listpack, so it is spliced in whole. `rdb_encode_string` here
        // would re-run `lzf_compress` to reproduce bytes already in the value.
        RdbValue::HashListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_HASH_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(raw);
        }
        RdbValue::HashWithTtls(fields) => {
            buf.push(RDB_TYPE_HASH_WITH_TTLS);
            rdb_encode_string_with(buf, &entry.key, compress);
            encode_hash_with_ttls_body(
                buf,
                fields
                    .iter()
                    .map(|(f, v, t)| (f.as_slice(), v.as_slice(), *t)),
                compress,
            );
        }
        // VERBATIM: the save side already built exactly the bytes the
        // listpack arm below would have produced, from borrowed members.
        RdbValue::ZsetListpack(blob) => {
            buf.push(RDB_TYPE_ZSET_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        // VERBATIM, one level deeper: this blob is the ENCODED string, not
        // the listpack, so it is spliced in whole. `rdb_encode_string` here
        // would re-run `lzf_compress` to reproduce bytes that are already
        // sitting in the value -- the largest single frame in the arm.
        RdbValue::ZsetListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_ZSET_LISTPACK);
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(raw);
        }
        RdbValue::SortedSet(members) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(blob) = encode_compact_zset_listpack_blob(members, thresholds)
            {
                buf.push(RDB_TYPE_ZSET_LISTPACK);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                buf.push(RDB_TYPE_ZSET_2);
                rdb_encode_string_with(buf, &entry.key, compress);
                rdb_encode_length(buf, members.len());
                for (member, score) in members {
                    rdb_encode_string_with(buf, member, compress);
                    // ZSET2 encoding: 8-byte LE double
                    buf.extend_from_slice(&score.to_le_bytes());
                }
            }
        }
        // VERBATIM: the save side already built exactly the payload the
        // upstream arm inside `encode_stream_rdb_value` would produce.
        RdbValue::StreamListpacks3(blob) => {
            buf.push(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(blob);
        }
        // VERBATIM, same reasoning: a skeleton still holds the exact
        // upstream record body it was decoded from, so a loaded stream
        // re-saves byte-for-byte without re-deriving a payload from
        // entries it has not even decoded.
        RdbValue::StreamSkeleton(skeleton) => {
            buf.push(skeleton.upstream_type_byte());
            rdb_encode_string_with(buf, &entry.key, compress);
            buf.extend_from_slice(skeleton.upstream_payload());
        }
        RdbValue::Stream(
            stream_entries,
            watermark,
            groups,
            metadata,
            entries_added,
            max_deleted,
        ) => {
            encode_stream_rdb_value(
                buf,
                &entry.key,
                StreamRdbValueParts {
                    entries: stream_entries,
                    watermark: *watermark,
                    groups,
                    metadata,
                    entries_added: *entries_added,
                    max_deleted: *max_deleted,
                },
            );
        }
    }
}

fn encode_rdb_entry_borrowed(
    buf: &mut Vec<u8>,
    entry: &RdbEntryRef<'_>,
    options: &RdbEncodeOptions,
    compress: bool,
) {
    // Expiry
    if let Some(ms) = entry.expire_ms {
        buf.push(RDB_OPCODE_EXPIRETIME_MS);
        buf.extend_from_slice(&ms.to_le_bytes());
    }

    // Type + key + value
    match &entry.value {
        RdbValueRef::String(v) => {
            buf.push(RDB_TYPE_STRING);
            rdb_encode_string_with(buf, entry.key, compress);
            rdb_encode_string_with(buf, v, compress);
        }
        RdbValueRef::Integer(val) => {
            buf.push(RDB_TYPE_STRING);
            rdb_encode_string_with(buf, entry.key, compress);
            if (0..10).contains(val) {
                buf.push(1);
                buf.push(b'0' + *val as u8);
            } else {
                let mut digits = [0u8; 20];
                let (neg, uval) = if *val < 0 {
                    (true, (*val as i128).unsigned_abs() as u64)
                } else {
                    (false, *val as u64)
                };
                let mut pos = fr_protocol::write_u64_digits(&mut digits, 20, uval);
                if neg {
                    pos -= 1;
                    digits[pos] = b'-';
                }
                buf.push((20 - pos) as u8);
                buf.extend_from_slice(&digits[pos..]);
            }
        }
        RdbValueRef::List(items) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(payload) = encode_compact_list_quicklist2(items, thresholds)
            {
                buf.push(RDB_TYPE_LIST_QUICKLIST_2);
                rdb_encode_string_with(buf, entry.key, compress);
                buf.extend_from_slice(&payload);
            } else {
                buf.push(RDB_TYPE_LIST);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_length(buf, items.len());
                for item in items {
                    rdb_encode_string_with(buf, item.as_ref(), compress);
                }
            }
        }
        RdbValueRef::ListQuicklist2Packed(nodes) => {
            buf.push(RDB_TYPE_LIST_QUICKLIST_2);
            rdb_encode_string_with(buf, entry.key, compress);
            encode_quicklist2_packed_payload_into(buf, nodes, compress);
        }
        RdbValueRef::ListQuicklist2Retained { raw } => {
            buf.push(RDB_TYPE_LIST_QUICKLIST_2);
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(raw.as_ref());
        }
        RdbValueRef::SetListpack(blob) => {
            buf.push(RDB_TYPE_SET_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        RdbValueRef::SetListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_SET_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(raw.as_ref());
        }
        RdbValueRef::Set(members) => {
            if let Some(thresholds) = options.compact.as_ref() {
                if let Some(payload) = encode_compact_set_intset(members, thresholds) {
                    buf.push(RDB_TYPE_SET_INTSET);
                    rdb_encode_string_with(buf, entry.key, compress);
                    buf.extend_from_slice(&payload);
                } else if let Some(blob) = encode_compact_set_listpack_blob(members, thresholds) {
                    buf.push(RDB_TYPE_SET_LISTPACK);
                    rdb_encode_string_with(buf, entry.key, compress);
                    rdb_encode_string_with(buf, &blob, compress);
                } else {
                    buf.push(RDB_TYPE_SET);
                    rdb_encode_string_with(buf, entry.key, compress);
                    rdb_encode_length(buf, members.len());
                    for member in members {
                        rdb_encode_string_with(buf, member.as_ref(), compress);
                    }
                }
            } else {
                buf.push(RDB_TYPE_SET);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_length(buf, members.len());
                for member in members {
                    rdb_encode_string_with(buf, member.as_ref(), compress);
                }
            }
        }
        RdbValueRef::IntSet(members) => {
            let width = intset_width(members.as_ref());
            if let Some(blob) = encode_sorted_intset_blob(members.as_ref(), width) {
                buf.push(RDB_TYPE_SET_INTSET);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                buf.push(RDB_TYPE_SET);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_length(buf, members.len());
                let mut scratch = [0u8; 20];
                for member in members.iter() {
                    let start = decimal_i64_into(&mut scratch, *member);
                    rdb_encode_string_with(buf, &scratch[start..], compress);
                }
            }
        }
        RdbValueRef::SetHashtable(members) => {
            buf.push(RDB_TYPE_SET);
            rdb_encode_string_with(buf, entry.key, compress);
            rdb_encode_length(buf, members.len());
            for member in members {
                rdb_encode_string_with(buf, member.as_ref(), compress);
            }
        }
        RdbValueRef::Hash(fields) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(blob) = encode_compact_hash_listpack_blob(fields, thresholds)
            {
                buf.push(RDB_TYPE_HASH_LISTPACK);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                buf.push(RDB_TYPE_HASH);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_length(buf, fields.len());
                for (field, value) in fields {
                    rdb_encode_string_with(buf, field.as_ref(), compress);
                    rdb_encode_string_with(buf, value.as_ref(), compress);
                }
            }
        }
        RdbValueRef::HashListpack(blob) => {
            buf.push(RDB_TYPE_HASH_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        RdbValueRef::HashListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_HASH_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(raw.as_ref());
        }
        RdbValueRef::HashWithTtls(fields) => {
            buf.push(RDB_TYPE_HASH_WITH_TTLS);
            rdb_encode_string_with(buf, entry.key, compress);
            encode_hash_with_ttls_body(
                buf,
                fields.iter().map(|(f, v, t)| (f.as_ref(), v.as_ref(), *t)),
                compress,
            );
        }
        RdbValueRef::ZsetListpack(blob) => {
            buf.push(RDB_TYPE_ZSET_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            rdb_encode_string_with(buf, blob, compress);
        }
        RdbValueRef::ZsetListpackRetained { raw, .. } => {
            buf.push(RDB_TYPE_ZSET_LISTPACK);
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(raw.as_ref());
        }
        RdbValueRef::SortedSet(members) => {
            if let Some(thresholds) = options.compact.as_ref()
                && let Some(blob) = encode_compact_zset_listpack_blob(members, thresholds)
            {
                buf.push(RDB_TYPE_ZSET_LISTPACK);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_string_with(buf, &blob, compress);
            } else {
                buf.push(RDB_TYPE_ZSET_2);
                rdb_encode_string_with(buf, entry.key, compress);
                rdb_encode_length(buf, members.len());
                for (member, score) in members {
                    rdb_encode_string_with(buf, member.as_ref(), compress);
                    buf.extend_from_slice(&score.to_le_bytes());
                }
            }
        }
        RdbValueRef::StreamListpacks3(blob) => {
            buf.push(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(blob.as_ref());
        }
        RdbValueRef::StreamSkeleton(skeleton) => {
            buf.push(skeleton.upstream_type_byte());
            rdb_encode_string_with(buf, entry.key, compress);
            buf.extend_from_slice(skeleton.upstream_payload());
        }
        RdbValueRef::Stream(stream) => {
            encode_stream_rdb_value(
                buf,
                entry.key,
                StreamRdbValueParts {
                    entries: &stream.entries,
                    watermark: stream.watermark,
                    groups: &stream.groups,
                    metadata: &stream.metadata,
                    entries_added: stream.entries_added,
                    max_deleted: stream.max_deleted,
                },
            );
        }
    }
}

// ── Compact-shape selection (br-frankenredis-91kt) ─────────────────
//
// Each helper below returns `Some(payload)` if the input fits the
// supplied threshold and the encoded form is well-formed, or `None`
// to signal "fall back to the canonical (non-compact) RDB type tag."
// `payload` does NOT include the leading type byte or the key — those
// are emitted by `encode_rdb_internal` per-value-kind.

fn encode_compact_set_intset<T: AsRef<[u8]>>(
    members: &[T],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if members.len() > thresholds.set_max_intset_entries {
        return None;
    }
    // Every member must parse as an i64 with a canonical decimal
    // representation matching itself (rejects "+1", "01", " 1", etc.
    // which upstream's intset path also refuses). Use the shared allocation-free
    // canonical parser instead of formatting a String per candidate member.
    let mut values = Vec::with_capacity(members.len());
    for raw in members {
        let b = raw.as_ref();
        if !matches!(b.first(), Some(&c) if c.is_ascii_digit() || c == b'-') {
            return None;
        }
        let value = parse_listpack_integer(b)?;
        values.push(value);
    }
    let width = intset_width(&values);
    let blob = encode_intset_blob(values, width)?;
    let mut out = Vec::with_capacity(blob.len() + 4);
    rdb_encode_length(&mut out, blob.len());
    out.extend_from_slice(&blob);
    Some(out)
}

fn encode_compact_set_listpack_blob<T: AsRef<[u8]>>(
    members: &[T],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if members.len() > thresholds.set_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.set_max_listpack_value;
    let mut total_bytes = 0usize;
    for m in members {
        let len = m.as_ref().len();
        if len > max_val {
            return None;
        }
        total_bytes += len;
    }
    let cap = LISTPACK_BLOB_OVERHEAD + total_bytes + members.len() * 11;
    let mut encoded = listpack_blob_with_header(cap);
    for member in members {
        encode_listpack_entry(&mut encoded, member.as_ref());
    }
    finish_listpack_blob(encoded, members.len())
}

/// Borrowed-member twin of [`encode_set_listpack_blob`], with the eligibility
/// tests the encoder applies folded in so the caller never materialises owned
/// members.
///
/// Returns `None` for every shape that would NOT have been written as
/// `RDB_TYPE_SET_LISTPACK`, and the caller then falls through to the owned form
/// -- which is what the encoder would have produced anyway. That is what keeps
/// the emitted RDB type byte identical, and it is deliberately CONSERVATIVE:
/// declining a set the intset arm would itself have refused costs one owned
/// rebuild and cannot change a byte.
#[must_use]
pub fn encode_set_listpack_blob_borrowed(
    members: &[&[u8]],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if members.len() > thresholds.set_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.set_max_listpack_value;
    let check_intset = members.len() <= thresholds.set_max_intset_entries && !members.is_empty();
    let mut all_ints = check_intset;
    let mut total_bytes = 0usize;
    for m in members {
        let len = m.len();
        if len > max_val {
            return None;
        }
        total_bytes += len;
        if all_ints
            && (!matches!(m.first(), Some(&b) if b.is_ascii_digit() || b == b'-')
                || parse_listpack_integer(m).is_none())
        {
            all_ints = false;
        }
    }
    if all_ints {
        return None;
    }
    let cap = LISTPACK_BLOB_OVERHEAD + total_bytes + members.len() * 11;
    let mut encoded = listpack_blob_with_header(cap);
    for member in members {
        encode_listpack_entry(&mut encoded, member);
    }
    finish_listpack_blob(encoded, members.len())
}

/// Streaming twin of [`encode_set_listpack_blob_borrowed`] that encodes directly from
/// any iterator of `&[u8]` without materializing an intermediate vector.
///
/// Avoids materializing an intermediate `Vec<&[u8]>` per set on the RDB/BGSAVE
/// serialization path when the set is generically encoded.
#[must_use]
pub fn encode_set_listpack_blob_from_iter<'a, I>(
    iter: I,
    member_count: usize,
    total_bytes: Option<usize>,
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = &'a [u8]>,
{
    if member_count > thresholds.set_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.set_max_listpack_value;
    let check_intset = member_count <= thresholds.set_max_intset_entries && member_count > 0;
    let mut all_ints = check_intset;
    let cap = match total_bytes {
        Some(tb) => LISTPACK_BLOB_OVERHEAD + tb + member_count.saturating_mul(11),
        None => LISTPACK_BLOB_OVERHEAD + member_count.saturating_mul(max_val + 11),
    };
    let mut encoded = listpack_blob_with_header(cap);
    for m in iter {
        if m.len() > max_val {
            return None;
        }
        if all_ints
            && (!matches!(m.first(), Some(&b) if b.is_ascii_digit() || b == b'-')
                || parse_listpack_integer(m).is_none())
        {
            all_ints = false;
        }
        encode_listpack_entry(&mut encoded, m);
    }
    if all_ints {
        return None;
    }
    finish_listpack_blob(encoded, member_count)
}

#[cfg(test)]
fn encode_set_listpack_blob<T: AsRef<[u8]>>(members: &[T]) -> Option<Vec<u8>> {
    // Pre-size to a safe upper bound (each listpack string entry is <= len + ~10 of
    // type-header + backlen; int-encoded entries are shorter) so the blob is built in ONE
    // allocation instead of growing from empty (≈log2(size) realloc+copies per key on the
    // bulk RDB-save path). Under-estimates are harmless (Vec just grows); output is
    // byte-identical. (frankenredis perf: presize listpack blob, code-first batch-test pending)
    let cap = LISTPACK_BLOB_OVERHEAD + members.iter().map(|m| m.as_ref().len() + 11).sum::<usize>();
    let mut encoded = listpack_blob_with_header(cap);
    for member in members {
        encode_listpack_entry(&mut encoded, member.as_ref());
    }
    finish_listpack_blob(encoded, members.len())
}

fn encode_compact_hash_listpack_blob<T: AsRef<[u8]>>(
    fields: &[(T, T)],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if fields.len() > thresholds.hash_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.hash_max_listpack_value;
    let mut total_bytes = 0usize;
    for (f, v) in fields {
        let flen = f.as_ref().len();
        let vlen = v.as_ref().len();
        if flen > max_val || vlen > max_val {
            return None;
        }
        total_bytes += flen + vlen;
    }
    let cap = LISTPACK_BLOB_OVERHEAD + total_bytes + fields.len() * 22;
    let mut encoded = listpack_blob_with_header(cap);
    for (field, value) in fields {
        encode_listpack_entry(&mut encoded, field.as_ref());
        encode_listpack_entry(&mut encoded, value.as_ref());
    }
    finish_listpack_blob(encoded, fields.len().saturating_mul(2))
}

#[cfg(test)]
fn encode_hash_listpack_blob<T: AsRef<[u8]>>(fields: &[(T, T)]) -> Option<Vec<u8>> {
    // Pre-size to a safe upper bound (two entries per field, each <= len + ~10) so the blob
    // is built in one allocation. Under-estimates are harmless; output byte-identical.
    // (frankenredis perf: presize listpack blob, code-first batch-test pending)
    let cap = LISTPACK_BLOB_OVERHEAD
        + fields
            .iter()
            .map(|(f, v)| f.as_ref().len() + v.as_ref().len() + 22)
            .sum::<usize>();
    let mut encoded = listpack_blob_with_header(cap);
    for (field, value) in fields {
        encode_listpack_entry(&mut encoded, field.as_ref());
        encode_listpack_entry(&mut encoded, value.as_ref());
    }
    finish_listpack_blob(encoded, fields.len().saturating_mul(2))
}

/// (frankenredis-aqkvk) Borrowed twin of [`encode_hash_listpack_blob`] plus the
/// threshold test, returning the RAW listpack blob for `RdbValue::HashListpack`.
///
/// The save side used to materialise one owned `Vec<u8>` per field and value —
/// 80 allocations for a 40-field hash — solely so the encoder could read their
/// bytes and copy them into a listpack it built itself. The store already holds
/// those bytes contiguously; this reads them in place, so the whole hash costs
/// the blob allocation and nothing per field.
///
/// Byte-identical to `encode_compact_hash_listpack` minus its `rdb_encode_string`
/// wrapper, which the `HashListpack` encoder arm applies instead — same
/// thresholds, same entry encoding, same order.
#[must_use]
pub fn encode_hash_listpack_blob_borrowed(
    fields: &[(&[u8], &[u8])],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if fields.len() > thresholds.hash_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.hash_max_listpack_value;
    let mut total_bytes = 0usize;
    for (f, v) in fields {
        let flen = f.len();
        let vlen = v.len();
        if flen > max_val || vlen > max_val {
            return None;
        }
        total_bytes += flen + vlen;
    }
    let cap = LISTPACK_BLOB_OVERHEAD + total_bytes + fields.len() * 22;
    let mut encoded = listpack_blob_with_header(cap);
    for (field, value) in fields {
        encode_listpack_entry(&mut encoded, field);
        encode_listpack_entry(&mut encoded, value);
    }
    finish_listpack_blob(encoded, fields.len().saturating_mul(2))
}

/// Streaming twin of [`encode_hash_listpack_blob_borrowed`] that encodes directly from
/// any iterator of `(&[u8], &[u8])` without materializing an intermediate vector.
///
/// Avoids materializing an intermediate `Vec<(&[u8], &[u8])>` per hash on the RDB/BGSAVE
/// serialization path when the fields are in native insertion order.
#[must_use]
pub fn encode_hash_listpack_blob_from_iter<'a, I>(
    iter: I,
    pair_count: usize,
    total_bytes: Option<usize>,
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    if pair_count > thresholds.hash_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.hash_max_listpack_value;
    let cap = match total_bytes {
        Some(tb) => LISTPACK_BLOB_OVERHEAD + tb + pair_count.saturating_mul(22),
        None => LISTPACK_BLOB_OVERHEAD + pair_count.saturating_mul(max_val.saturating_mul(2) + 22),
    };
    let mut encoded = listpack_blob_with_header(cap);
    for (f, v) in iter {
        if f.len() > max_val || v.len() > max_val {
            return None;
        }
        encode_listpack_entry(&mut encoded, f);
        encode_listpack_entry(&mut encoded, v);
    }
    finish_listpack_blob(encoded, pair_count.saturating_mul(2))
}

fn encode_compact_zset_listpack_blob<T: AsRef<[u8]>>(
    members: &[(T, f64)],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if members.len() > thresholds.zset_max_listpack_entries {
        return None;
    }
    // Reject oversized members and NaN scores — upstream's zset listpack path uses
    // `d2string` which doesn't represent NaN; the wire form would be
    // unparseable on the read side.
    let max_val = thresholds.zset_max_listpack_value;
    let mut total_member_bytes = 0usize;
    for (m, score) in members {
        let len = m.as_ref().len();
        if len > max_val || score.is_nan() {
            return None;
        }
        total_member_bytes += len;
    }

    if zset_members_are_sorted(members) {
        encode_zset_score_listpack_blob_from_members(members, total_member_bytes)
    } else {
        let mut sorted_members: Vec<(&[u8], f64)> = members
            .iter()
            .map(|(member, score)| (member.as_ref(), *score))
            .collect();
        sorted_members.sort_unstable_by(|left, right| zset_member_cmp(*left, *right));
        encode_zset_score_listpack_blob(&sorted_members, total_member_bytes)
    }
}

fn zset_member_cmp(left: (&[u8], f64), right: (&[u8], f64)) -> std::cmp::Ordering {
    left.1
        .partial_cmp(&right.1)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| left.0.cmp(right.0))
}

/// Borrowed-member twin of [`encode_compact_zset_listpack`]'s eligibility tests
/// plus its blob build, so the save side never materialises owned members.
///
/// Returns `None` for every shape that would NOT have been written as
/// `RDB_TYPE_ZSET_LISTPACK` -- over the entry or value thresholds, or carrying a
/// NaN score, which upstream's `d2string` cannot represent -- and the caller then
/// falls through to the owned form, which is what the encoder would have produced
/// anyway. That is what keeps the emitted RDB type byte identical.
#[must_use]
pub fn encode_zset_listpack_blob_borrowed(
    members: &[(&[u8], f64)],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if members.len() > thresholds.zset_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.zset_max_listpack_value;
    let mut total_member_bytes = 0usize;
    for (m, score) in members {
        let len = m.len();
        if len > max_val || score.is_nan() {
            return None;
        }
        total_member_bytes += len;
    }

    // `iter_asc` hands these over in ascending order already, but check rather
    // than assume: the predicate is the same one the owned path applies, and a
    // caller that ever passes an unordered slice still gets the sorted blob.
    if borrowed_zset_members_are_sorted(members) {
        encode_zset_score_listpack_blob(members, total_member_bytes)
    } else {
        let mut sorted: Vec<(&[u8], f64)> = members.to_vec();
        sorted.sort_unstable_by(|left, right| zset_member_cmp(*left, *right));
        encode_zset_score_listpack_blob(&sorted, total_member_bytes)
    }
}

/// Streaming twin of [`encode_zset_listpack_blob_borrowed`] that encodes directly from
/// an already sorted iterator of `(&[u8], f64)` without materializing an intermediate vector.
///
/// Avoids materializing an intermediate `Vec<(&[u8], f64)>` per zset on the RDB/BGSAVE
/// serialization path when the iterator is already in ascending score/member order.
#[must_use]
pub fn encode_zset_listpack_blob_from_sorted_iter<'a, I>(
    iter: I,
    member_count: usize,
    total_bytes: Option<usize>,
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = (&'a [u8], f64)>,
{
    if member_count > thresholds.zset_max_listpack_entries {
        return None;
    }
    let max_val = thresholds.zset_max_listpack_value;
    let cap = match total_bytes {
        Some(tb) => LISTPACK_BLOB_OVERHEAD + tb + member_count.saturating_mul(43),
        None => LISTPACK_BLOB_OVERHEAD + member_count.saturating_mul(max_val + 43),
    };
    let mut encoded = listpack_blob_with_header(cap);
    let mut scratch = Vec::with_capacity(32);
    for (member, score) in iter {
        if member.len() > max_val || score.is_nan() {
            return None;
        }
        encode_zset_score_listpack_entry_with_scratch(&mut encoded, member, score, &mut scratch);
    }
    finish_listpack_blob(encoded, member_count.saturating_mul(2))
}

/// Borrowed twin of [`zset_members_are_sorted`]; same comparator, same predicate.
fn borrowed_zset_members_are_sorted(members: &[(&[u8], f64)]) -> bool {
    members
        .windows(2)
        .all(|pair| zset_member_cmp(pair[0], pair[1]) != std::cmp::Ordering::Greater)
}

fn zset_members_are_sorted<T: AsRef<[u8]>>(members: &[(T, f64)]) -> bool {
    members.windows(2).all(|pair| {
        zset_member_cmp(
            (pair[0].0.as_ref(), pair[0].1),
            (pair[1].0.as_ref(), pair[1].1),
        ) != std::cmp::Ordering::Greater
    })
}

fn encode_zset_score_listpack_blob_from_members<T: AsRef<[u8]>>(
    sorted_members: &[(T, f64)],
    total_member_bytes: usize,
) -> Option<Vec<u8>> {
    let cap = LISTPACK_BLOB_OVERHEAD + total_member_bytes + sorted_members.len().saturating_mul(43);
    let mut encoded = listpack_blob_with_header(cap);
    let mut scratch = Vec::with_capacity(32);
    for (member, score) in sorted_members {
        encode_zset_score_listpack_entry_with_scratch(
            &mut encoded,
            member.as_ref(),
            *score,
            &mut scratch,
        );
    }
    finish_listpack_blob(encoded, sorted_members.len().saturating_mul(2))
}

fn encode_zset_score_listpack_blob(
    sorted_members: &[(&[u8], f64)],
    total_member_bytes: usize,
) -> Option<Vec<u8>> {
    let cap = LISTPACK_BLOB_OVERHEAD + total_member_bytes + sorted_members.len().saturating_mul(43);
    let mut encoded = listpack_blob_with_header(cap);
    let mut scratch = Vec::with_capacity(32);
    for (member, score) in sorted_members {
        encode_zset_score_listpack_entry_with_scratch(&mut encoded, member, *score, &mut scratch);
    }
    finish_listpack_blob(encoded, sorted_members.len().saturating_mul(2))
}

/// Emit `member` then `score` as upstream `zzlInsertAt` would: `d2string(score)` fed through
/// `lpAppend`'s int-vs-string decision.
///
/// This used to format the score with Rust's `{}`, which NEVER uses scientific notation, so the
/// saved RDB diverged from redis 7.2.4 byte-for-byte: `1e-7` was written as `"0.0000001"`,
/// `1.5e300` as a 301-digit decimal (then LZF-compressed), and `5e18` as `"5000000000000000000"`
/// — which re-parsed as an i64 and became an *integer* entry where upstream stores the string
/// `"5e+18"`. It also used a `±1e18` gate rather than `double2ll`'s real `±2^62` window.
/// Both are fixed by deferring to the shared `fr_protocol` classifier.
// (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: called once per
// ELEMENT on the RDB save/load path, and the plain hint is DECLINED by LLVM for
// bodies this size -- 9d7be9b44 measured it moving the ratio 0.1 pct with the call
// count byte-for-byte unchanged.
#[inline(always)]
fn encode_zset_score_listpack_entry_with_scratch(
    encoded: &mut Vec<u8>,
    member: &[u8],
    score: f64,
    scratch: &mut Vec<u8>,
) {
    encode_listpack_entry(encoded, member);
    match fr_protocol::zset_score_listpack_entry(score) {
        fr_protocol::ZsetScoreListpackEntry::Int(score) => {
            encode_listpack_integer_entry(encoded, score);
        }
        fr_protocol::ZsetScoreListpackEntry::Str => {
            scratch.clear();
            fr_protocol::push_redis_double_ascii(scratch, score);
            encode_listpack_string_entry(encoded, scratch);
        }
        fr_protocol::ZsetScoreListpackEntry::Reparse => {
            scratch.clear();
            fr_protocol::push_redis_double_ascii(scratch, score);
            encode_listpack_entry(encoded, scratch);
        }
    }
}

#[cfg(test)]
#[inline(always)]
fn encode_zset_score_listpack_entry(encoded: &mut Vec<u8>, member: &[u8], score: f64) {
    let mut scratch = Vec::with_capacity(32);
    encode_zset_score_listpack_entry_with_scratch(encoded, member, score, &mut scratch);
}

fn encode_compact_list_quicklist2<T: AsRef<[u8]>>(
    items: &[T],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    // Upstream lists are ALWAYS quicklist-encoded (RDB_TYPE_LIST_QUICKLIST_2):
    // items are split into PACKED listpack nodes each bounded by
    // list_max_listpack_size (default 8192 B), with an over-budget single item
    // emitted as a PLAIN node (container=1). Build the multi-node form, tracking
    // each node's listpack byte size incrementally so packing stays O(n) and the
    // node boundaries match the DUMP encoder (encode_dump_quicklist2 /
    // frankenredis-list-dump-quicklist-reencode-q5ody).
    if items.is_empty() {
        return None;
    }
    let budget = thresholds.list_max_listpack_size;
    // (cc_fr) Compute each item's listpack-encoded length ONCE. The node count must
    // precede the node bytes in the RDB stream, so the count is needed up front — but
    // the pre-count walk previously recomputed `listpack_entry_encoded_len` for every
    // item (which parses each as a candidate integer via `parse_listpack_integer`),
    // then the pack loop recomputed the SAME length again: 2N length computations.
    // Memoize into `lens` and feed both the count and the pack loop — N computations.
    // Byte-identical: the same per-item lengths produce the same node boundaries. The
    // saving is real when the parse is non-trivial (integer / short-string items,
    // where the length is a comparable cost to LZF per node); long-string items reject
    // in `parse_listpack_integer` on `len >= 21` so it is a wash for them, never worse.
    let mut total_lens = 0usize;
    let mut lens = Vec::with_capacity(items.len());
    for it in items {
        let el = listpack_entry_encoded_len(it.as_ref());
        total_lens = total_lens.saturating_add(el);
        lens.push(el);
    }
    let node_count = quicklist2_node_count_with_lens(items, &lens, budget);
    let estimated_cap = total_lens
        .saturating_add(node_count.saturating_mul(16))
        .saturating_add(32);
    let mut buf = Vec::with_capacity(estimated_cap);
    rdb_encode_length(&mut buf, node_count);
    // Keep a borrowed slice roster for each PACKED node and let the shared
    // listpack encoder build the node payload. A direct streaming encoder was
    // measured slower on the focused quicklist RDB gate, so the buffered path
    // remains the production path while the 1 GiB threshold below preserves
    // Redis-compatible PLAIN/PACKED classification.
    let mut packed: Vec<&[u8]> = Vec::with_capacity(items.len().min(128));
    let mut packed_bytes = LISTPACK_BLOB_OVERHEAD;
    // (frankenredis-qj6jn) `packed_bytes` is not just the node-boundary accumulator: at the
    // moment of a flush it IS the finished blob length, because it starts at
    // LISTPACK_BLOB_OVERHEAD (the 6-byte header plus the 1-byte terminator) and adds
    // exactly `lens[i]` per entry — the same per-entry byte count `encode_listpack_entry`
    // writes. So the encoder can be handed its exact capacity for free, and the buffer
    // never reallocates. Passing 0 restores the grow-from-empty arm for measurement.
    let flush = |packed: &mut Vec<&[u8]>, buf: &mut Vec<u8>, node_bytes: usize| -> Option<()> {
        if !packed.is_empty() {
            let capacity = if quicklist_node_capacity_enabled() {
                node_bytes
            } else {
                0
            };
            let lp = encode_listpack_strings_blob_with_capacity(packed, capacity)?;
            debug_assert_eq!(
                lp.len(),
                node_bytes,
                "packed_bytes must equal the finished listpack node length"
            );
            rdb_encode_length(buf, 2); // PACKED
            rdb_encode_string(buf, &lp);
            packed.clear();
        }
        Some(())
    };
    const QUICKLIST_PACKED_THRESHOLD: usize = 1 << 30;
    for (i, item) in items.iter().enumerate() {
        let item = item.as_ref();
        if item.len() >= QUICKLIST_PACKED_THRESHOLD {
            // (frankenredis-1z4ba) Upstream marks a node PLAIN only when
            // isLargeElement(sz) = sz >= packed_threshold (1<<30, 1 GiB). A merely
            // over-budget element (>budget but <1 GiB) is NOT plain — it becomes its OWN
            // 1-element PACKED listpack node (handled by the budget-flush in the packing
            // path below; node_count counts an over-budget element as its own node either
            // way, so the count stays consistent). Previously `item.len() > budget` made
            // any >8 KiB element a PLAIN node, diverging from redis's DUMP bytes.
            flush(&mut packed, &mut buf, packed_bytes)?;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
            rdb_encode_length(&mut buf, 1); // PLAIN
            rdb_encode_string(&mut buf, item);
            continue;
        }
        let entry_bytes = lens[i];
        if !packed.is_empty() && packed_bytes + entry_bytes > budget {
            flush(&mut packed, &mut buf, packed_bytes)?;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
        }
        packed.push(item);
        packed_bytes += entry_bytes;
    }
    flush(&mut packed, &mut buf, packed_bytes)?;
    Some(buf)
}

/// [`quicklist2_node_count`] but reading pre-memoized per-item listpack lengths from
/// `lens` (`lens[i] == listpack_entry_encoded_len(items[i])`) instead of recomputing
/// them. Same node-boundary logic; byte-identical count.
fn quicklist2_node_count_with_lens<T: AsRef<[u8]>>(
    items: &[T],
    lens: &[usize],
    budget: usize,
) -> usize {
    let mut node_count = 0;
    let mut packed_has_items = false;
    let mut packed_bytes = LISTPACK_BLOB_OVERHEAD;
    for (i, item) in items.iter().enumerate() {
        if item.as_ref().len() > budget {
            if packed_has_items {
                node_count += 1;
                packed_has_items = false;
                packed_bytes = LISTPACK_BLOB_OVERHEAD;
            }
            node_count += 1;
            continue;
        }
        let entry_bytes = lens[i];
        if packed_has_items && packed_bytes + entry_bytes > budget {
            node_count += 1;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
        }
        packed_has_items = true;
        packed_bytes += entry_bytes;
    }
    if packed_has_items {
        node_count += 1;
    }
    node_count
}

/// Bench-only baseline: the pre-memoization `encode_compact_list_quicklist2` that
/// pre-walks `quicklist2_node_count` (recomputing `listpack_entry_encoded_len` per
/// item) and then recomputes the same length again in the pack loop — 2N length
/// computations. Byte-identical output to `encode_compact_list_quicklist2`; exists
/// only so a same-binary A/B can isolate the memoization. Not on any production path.
#[doc(hidden)]
pub fn encode_compact_list_quicklist2_orig(
    items: &[Vec<u8>],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    if items.is_empty() {
        return None;
    }
    let budget = thresholds.list_max_listpack_size;
    let mut buf = Vec::new();
    rdb_encode_length(&mut buf, quicklist2_node_count(items, budget));
    let mut packed: Vec<&[u8]> = Vec::new();
    let mut packed_bytes = LISTPACK_BLOB_OVERHEAD;
    let flush = |packed: &mut Vec<&[u8]>, buf: &mut Vec<u8>| -> Option<()> {
        if !packed.is_empty() {
            let lp = encode_listpack_strings_blob(packed)?;
            rdb_encode_length(buf, 2);
            rdb_encode_string(buf, &lp);
            packed.clear();
        }
        Some(())
    };
    const QUICKLIST_PACKED_THRESHOLD: usize = 1 << 30;
    for item in items {
        if item.len() >= QUICKLIST_PACKED_THRESHOLD {
            flush(&mut packed, &mut buf)?;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
            rdb_encode_length(&mut buf, 1);
            rdb_encode_string(&mut buf, item);
            continue;
        }
        let entry_bytes = listpack_entry_encoded_len(item);
        if !packed.is_empty() && packed_bytes + entry_bytes > budget {
            flush(&mut packed, &mut buf)?;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
        }
        packed.push(item.as_slice());
        packed_bytes += entry_bytes;
    }
    flush(&mut packed, &mut buf)?;
    Some(buf)
}

/// Bench-only shim exposing the production memoized `encode_compact_list_quicklist2`.
#[doc(hidden)]
pub fn encode_compact_list_quicklist2_new(
    items: &[Vec<u8>],
    thresholds: &CompactRdbThresholds,
) -> Option<Vec<u8>> {
    encode_compact_list_quicklist2(items, thresholds)
}

fn quicklist2_node_count(items: &[Vec<u8>], budget: usize) -> usize {
    let mut node_count = 0;
    let mut packed_has_items = false;
    let mut packed_bytes = LISTPACK_BLOB_OVERHEAD;
    for item in items {
        if item.len() > budget {
            if packed_has_items {
                node_count += 1;
                packed_has_items = false;
                packed_bytes = LISTPACK_BLOB_OVERHEAD;
            }
            node_count += 1;
            continue;
        }
        let entry_bytes = listpack_entry_encoded_len(item);
        if packed_has_items && packed_bytes + entry_bytes > budget {
            node_count += 1;
            packed_bytes = LISTPACK_BLOB_OVERHEAD;
        }
        packed_has_items = true;
        packed_bytes += entry_bytes;
    }
    if packed_has_items {
        node_count += 1;
    }
    node_count
}

fn listpack_blob_header_matches(blob: &[u8]) -> bool {
    if blob.len() < listpack::LISTPACK_HEADER_SIZE + 1
        || blob.last() != Some(&listpack::LISTPACK_EOF)
    {
        return false;
    }
    let total = u32::from_le_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    total == blob.len()
}

fn encode_quicklist2_packed_payload_into<T: AsRef<[u8]>>(
    buf: &mut Vec<u8>,
    nodes: &[T],
    compress: bool,
) {
    debug_assert!(!nodes.is_empty());
    debug_assert!(
        nodes
            .iter()
            .all(|node| listpack_blob_header_matches(node.as_ref()))
    );
    rdb_encode_length(buf, nodes.len());
    for node in nodes {
        buf.push(2);
        rdb_encode_string_with(buf, node.as_ref(), compress);
    }
}

struct StreamRdbValueParts<'a> {
    entries: &'a [StreamEntry],
    watermark: Option<(u64, u64)>,
    groups: &'a [RdbStreamConsumerGroup],
    metadata: &'a Option<RdbStreamMetadata>,
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
}

/// Build the upstream `STREAM_LISTPACKS_3` payload for a stream whose field and
/// value bytes are BORROWED, or `None` when this stream cannot be written in that
/// form losslessly.
///
/// (BlackThrush 2026-08-26) The encoder was already generic over the field and
/// value types -- `encode_upstream_stream_listpacks3<F, V> where F/V: AsRef<[u8]>`
/// -- and its own comment notes the DUMP caller already hands it borrowed slices.
/// The only thing forcing the RDB save path to materialise owned bytes was the
/// `RdbValue::Stream` boundary, so this lets the caller skip it entirely.
///
/// Declining here is not a fallback so much as the SAME decision
/// `encode_stream_rdb_value` makes below: a stream that fails the lossless gate
/// goes to `encode_private_stream_rdb_value`, which needs the owned form. The
/// caller must build that form when this returns `None`.
#[must_use]
pub fn encode_stream_listpacks3_blob_borrowed<F, V>(
    entries: &[EncodableStreamEntry<F, V>],
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) -> Option<Vec<u8>>
where
    F: AsRef<[u8]> + Clone,
    V: AsRef<[u8]> + Clone,
{
    #[cfg(feature = "upstream-stream-rdb")]
    {
        if !can_encode_upstream_stream_losslessly(entries, watermark, groups) {
            return None;
        }
        rdb_stream::encode_upstream_stream_listpacks3(
            entries,
            watermark,
            groups,
            entries_added,
            max_deleted,
        )
    }
    #[cfg(not(feature = "upstream-stream-rdb"))]
    {
        let _ = (entries, watermark, groups, entries_added, max_deleted);
        None
    }
}

/// Zero-allocation iterator twin of [`encode_stream_listpacks3_blob_borrowed`] for
/// RDB snapshot/BGSAVE streams whose entries are already yielded in ascending ID order.
#[must_use]
pub fn encode_stream_listpacks3_blob_from_iter<'a, I, FIter>(
    entries: I,
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = ((u64, u64), FIter)>,
    FIter: IntoIterator<Item = (&'a [u8], &'a [u8])>,
{
    #[cfg(feature = "upstream-stream-rdb")]
    {
        if watermark.is_none() || !groups.iter().all(consumer_group_is_lossless_type21) {
            return None;
        }
        rdb_stream::encode_upstream_stream_listpacks3_from_iter(
            entries,
            true,
            watermark,
            groups,
            entries_added,
            max_deleted,
        )
    }
    #[cfg(not(feature = "upstream-stream-rdb"))]
    {
        let _ = (entries, watermark, groups, entries_added, max_deleted);
        None
    }
}

fn encode_stream_rdb_value(buf: &mut Vec<u8>, key: &[u8], stream: StreamRdbValueParts<'_>) {
    if let Some(metadata) = stream.metadata {
        buf.push(metadata.upstream_type_byte);
        rdb_encode_string(buf, key);
        buf.extend_from_slice(&metadata.upstream_payload);
        return;
    }

    #[cfg(feature = "upstream-stream-rdb")]
    {
        if can_encode_upstream_stream_losslessly(stream.entries, stream.watermark, stream.groups)
            && let Some(payload) = rdb_stream::encode_upstream_stream_listpacks3(
                stream.entries,
                stream.watermark,
                stream.groups,
                stream.entries_added,
                stream.max_deleted,
            )
        {
            buf.push(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);
            rdb_encode_string(buf, key);
            buf.extend_from_slice(&payload);
            return;
        }
    }

    encode_private_stream_rdb_value(
        buf,
        key,
        stream.entries,
        stream.watermark,
        stream.groups,
        stream.entries_added,
        stream.max_deleted,
    );
}

#[cfg(feature = "upstream-stream-rdb")]
fn can_encode_upstream_stream_losslessly<F, V>(
    stream_entries: &[EncodableStreamEntry<F, V>],
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
) -> bool {
    if watermark.is_none() {
        return false;
    }

    if stream_entries.windows(2).any(|pair| {
        let left = (pair[0].0, pair[0].1);
        let right = (pair[1].0, pair[1].1);
        left >= right
    }) {
        return false;
    }

    groups.iter().all(consumer_group_is_lossless_type21)
}

#[cfg(feature = "upstream-stream-rdb")]
fn consumer_group_is_lossless_type21(group: &RdbStreamConsumerGroup) -> bool {
    let mut pending_ids = BTreeSet::new();
    for pending in &group.pending {
        if !group
            .consumers
            .iter()
            .any(|consumer| consumer.name.as_slice() == pending.consumer.as_slice())
        {
            return false;
        }
        if !pending_ids.insert((pending.entry_id_ms, pending.entry_id_seq)) {
            return false;
        }
    }

    let mut encoded_order = Vec::with_capacity(group.pending.len());
    for consumer in &group.consumers {
        encoded_order.extend(
            group
                .pending
                .iter()
                .filter(|pending| pending.consumer.as_slice() == consumer.name.as_slice()),
        );
    }

    encoded_order.into_iter().eq(group.pending.iter())
}

fn encode_private_stream_rdb_value(
    buf: &mut Vec<u8>,
    key: &[u8],
    stream_entries: &[StreamEntry],
    watermark: Option<(u64, u64)>,
    groups: &[RdbStreamConsumerGroup],
    entries_added: Option<u64>,
    max_deleted: Option<(u64, u64)>,
) {
    buf.push(RDB_TYPE_STREAM_PRIVATE);
    rdb_encode_string(buf, key);
    let (wm_ms, wm_seq) = watermark.unwrap_or((0, 0));
    buf.extend_from_slice(&wm_ms.to_le_bytes());
    buf.extend_from_slice(&wm_seq.to_le_bytes());
    let entries_added =
        entries_added.unwrap_or(u64::try_from(stream_entries.len()).unwrap_or(u64::MAX));
    buf.extend_from_slice(&entries_added.to_le_bytes());
    // max-deleted-entry-id watermark (frankenredis-fplrm); 0-0 == nothing deleted.
    let (md_ms, md_seq) = max_deleted.unwrap_or((0, 0));
    buf.extend_from_slice(&md_ms.to_le_bytes());
    buf.extend_from_slice(&md_seq.to_le_bytes());
    rdb_encode_length(buf, stream_entries.len());
    for (ms, seq, fields) in stream_entries {
        buf.extend_from_slice(&ms.to_le_bytes());
        buf.extend_from_slice(&seq.to_le_bytes());
        rdb_encode_length(buf, fields.len());
        for (fname, fval) in fields {
            rdb_encode_string(buf, fname);
            rdb_encode_string(buf, fval);
        }
    }
    // Consumer groups
    rdb_encode_length(buf, groups.len());
    for group in groups {
        rdb_encode_string(buf, &group.name);
        buf.extend_from_slice(&group.last_delivered_id_ms.to_le_bytes());
        buf.extend_from_slice(&group.last_delivered_id_seq.to_le_bytes());
        buf.extend_from_slice(&group.entries_read.unwrap_or(u64::MAX).to_le_bytes());
        rdb_encode_length(buf, group.consumers.len());
        for consumer in &group.consumers {
            rdb_encode_string(buf, &consumer.name);
            // Per-consumer seen_time (u64 LE) + active_time (i64 LE, -1 == None),
            // so fr's native stream RDB round-trips them too. (frankenredis-sq4ov)
            buf.extend_from_slice(&consumer.seen_time_ms.to_le_bytes());
            buf.extend_from_slice(
                &consumer
                    .active_time_ms
                    .map_or(-1i64, |v| v as i64)
                    .to_le_bytes(),
            );
        }
        rdb_encode_length(buf, group.pending.len());
        for pe in &group.pending {
            buf.extend_from_slice(&pe.entry_id_ms.to_le_bytes());
            buf.extend_from_slice(&pe.entry_id_seq.to_le_bytes());
            rdb_encode_string(buf, &pe.consumer);
            buf.extend_from_slice(&pe.deliveries.to_le_bytes());
            buf.extend_from_slice(&pe.last_delivered_ms.to_le_bytes());
        }
    }
}

/// Decode an RDB length. Returns `(length, bytes_consumed)` or `None` on
/// insufficient data. Note: this function returns `None` for special encodings (type 3)
/// since they represent string values, not lengths.
/// Decode an upstream-encoded Redis intset (as it appears wrapped inside an
/// RDB string for `RDB_TYPE_SET_INTSET`). The wire format is
/// `[encoding:u32 LE][len:u32 LE][element:encoding-bytes × len]` with
/// `encoding ∈ {2, 4, 8}` selecting the per-element width in bytes
/// (mirrors `intset.h`). Returns the elements as their canonical decimal
/// integer form so the RDB loader can install the native `SetValue::Int`
/// directly. (frankenredis-y6zqo)
fn decode_intset_values(data: &[u8]) -> Option<Vec<i64>> {
    if data.len() < 8 {
        return None;
    }
    let encoding = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let len = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let width = match encoding {
        2 => 2,
        4 => 4,
        8 => 8,
        _ => return None,
    };
    let expected_len = 8usize.checked_add(len.checked_mul(width)?)?;
    if data.len() != expected_len {
        return None;
    }
    let mut values = Vec::with_capacity(len);
    let mut cursor = 8;
    for _ in 0..len {
        let value = match width {
            2 => {
                let raw = i16::from_le_bytes(data[cursor..cursor + 2].try_into().ok()?);
                cursor += 2;
                i64::from(raw)
            }
            4 => {
                let raw = i32::from_le_bytes(data[cursor..cursor + 4].try_into().ok()?);
                cursor += 4;
                i64::from(raw)
            }
            8 => {
                let raw = i64::from_le_bytes(data[cursor..cursor + 8].try_into().ok()?);
                cursor += 8;
                raw
            }
            _ => unreachable!("width is one of 2, 4, 8"),
        };
        values.push(value);
    }
    Some(values)
}

// ── Compact-encoding emitters (br-frankenredis-91kt) ────────────────
//
// Mirror the encoder helpers in `fr-store::dump_key` (DUMP/RESTORE
// path) so RDB blobs emitted by `fr-persist::encode_rdb_with_options`
// can pick the same compact RDB type tags upstream's `redis-server`
// would have chosen for shapes within the listpack/intset thresholds.
// fr-store can't be a dep of fr-persist (the dep arrow goes the other
// way), so the helpers are duplicated here. Both sides round-trip
// through the shared `decode_listpack` / `decode_intset_values`
// readers.

/// Encode a sorted-ascending intset blob (8-byte header + per-element
/// little-endian fixed-width values). Returns `None` when any value
/// exceeds the i64 range or `len > u32::MAX`.
fn intset_width(values: &[i64]) -> u32 {
    if values.iter().all(|value| i16::try_from(*value).is_ok()) {
        2
    } else if values.iter().all(|value| i32::try_from(*value).is_ok()) {
        4
    } else {
        8
    }
}

fn encode_intset_blob(mut values: Vec<i64>, width: u32) -> Option<Vec<u8>> {
    // Take the parsed values by value and sort in place — the sole caller
    // (encode_compact_set_intset) builds this Vec fresh and discards it, so owning it lets us
    // skip the extra `to_vec()` allocation+copy per intset DUMP/RDB-save. Sorting the owned Vec
    // vs a copy yields the identical canonical order => byte-identical output.
    // (frankenredis perf: intset encode sorts in place, code-first batch-test pending)
    debug_assert!(matches!(width, 2 | 4 | 8));
    values.sort_unstable();
    encode_sorted_intset_blob(&values, width)
}

fn encode_sorted_intset_blob_into(out: &mut Vec<u8>, values: &[i64], width: u32) -> bool {
    debug_assert!(matches!(width, 2 | 4 | 8));
    let Ok(len) = u32::try_from(values.len()) else {
        return false;
    };
    out.clear();
    let needed = 8usize.saturating_add(values.len() * width as usize);
    if out.capacity() < needed {
        out.reserve(needed);
    }
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    match width {
        2 => {
            for value in values {
                let Ok(narrow) = i16::try_from(*value) else {
                    return false;
                };
                out.extend_from_slice(&narrow.to_le_bytes());
            }
        }
        4 => {
            for value in values {
                let Ok(narrow) = i32::try_from(*value) else {
                    return false;
                };
                out.extend_from_slice(&narrow.to_le_bytes());
            }
        }
        8 => {
            for value in values {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        _ => unreachable!("width is one of 2, 4, 8"),
    }
    true
}

fn encode_sorted_i16_intset_blob_into(out: &mut Vec<u8>, values: &[i16]) -> bool {
    let Ok(len) = u32::try_from(values.len()) else {
        return false;
    };
    out.clear();
    let needed = 8usize.saturating_add(values.len().saturating_mul(2));
    if out.capacity() < needed {
        out.reserve(needed);
    }
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    for &value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    true
}

fn encode_sorted_i32_intset_blob_into(out: &mut Vec<u8>, values: &[i32]) -> bool {
    let Ok(len) = u32::try_from(values.len()) else {
        return false;
    };
    let fits_i16 = match (values.first(), values.last()) {
        (Some(&min), Some(&max)) => i16::try_from(min).is_ok() && i16::try_from(max).is_ok(),
        _ => true,
    };
    let width = if fits_i16 { 2u32 } else { 4u32 };
    out.clear();
    let needed = 8usize.saturating_add(values.len().saturating_mul(width as usize));
    if out.capacity() < needed {
        out.reserve(needed);
    }
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    if fits_i16 {
        for &value in values {
            out.extend_from_slice(&(value as i16).to_le_bytes());
        }
    } else {
        for &value in values {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
    true
}

fn encode_sorted_intset_blob(values: &[i64], width: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    encode_sorted_intset_blob_into(&mut out, values, width).then_some(out)
}

// (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: called once per
// ELEMENT on the RDB save/load path, and the plain hint is DECLINED by LLVM for
// bodies this size -- 9d7be9b44 measured it moving the ratio 0.1 pct with the call
// count byte-for-byte unchanged.
#[allow(dead_code)]
#[inline]
fn encode_listpack_backlen(buf: &mut Vec<u8>, len: usize) {
    if len <= 127 {
        buf.push(len as u8);
    } else {
        encode_listpack_backlen_multibyte(buf, len);
    }
}

#[cold]
#[inline(never)]
fn encode_listpack_backlen_multibyte(buf: &mut Vec<u8>, len: usize) {
    if len < 16_383 {
        buf.push((len >> 7) as u8);
        buf.push(((len & 0x7F) as u8) | 0x80);
    } else if len < 2_097_151 {
        buf.push((len >> 14) as u8);
        buf.push((((len >> 7) & 0x7F) as u8) | 0x80);
        buf.push(((len & 0x7F) as u8) | 0x80);
    } else if len < 268_435_455 {
        buf.push((len >> 21) as u8);
        buf.push((((len >> 14) & 0x7F) as u8) | 0x80);
        buf.push((((len >> 7) & 0x7F) as u8) | 0x80);
        buf.push(((len & 0x7F) as u8) | 0x80);
    } else {
        buf.push((len >> 28) as u8);
        buf.push((((len >> 21) & 0x7F) as u8) | 0x80);
        buf.push((((len >> 14) & 0x7F) as u8) | 0x80);
        buf.push((((len >> 7) & 0x7F) as u8) | 0x80);
        buf.push(((len & 0x7F) as u8) | 0x80);
    }
}

fn parse_listpack_integer(entry: &[u8]) -> Option<i64> {
    if entry.is_empty() || entry.len() >= 21 {
        return None;
    }
    if entry.len() == 1 && entry[0].is_ascii_digit() {
        return Some((entry[0] - b'0') as i64);
    }
    // Accept only the CANONICAL decimal form (exactly what the prior
    // `value.to_string() == entry` round-trip accepted), but WITHOUT allocating a
    // String per element — this runs once per element on every listpack RDB encode.
    // Canonical = optional leading '-', no '+', no redundant leading zero, not "-0".
    let (neg, digits): (bool, &[u8]) = match entry.first() {
        Some(b'-') => (true, &entry[1..]),
        _ => (false, entry),
    };
    if digits.is_empty() {
        return None;
    }
    // (cc_fr) Fuse the canonical check into the single accumulate pass instead of
    // scanning the digits twice (previously: `listpack_int_bytes_are_canonical` ran
    // `all(is_ascii_digit)` + the canonical predicates, THEN this loop re-scanned to
    // accumulate). The leading-zero / "-0" rejections need only the first digit:
    // "007"/"00" are non-canonical (redundant leading zero), and "-0" is too
    // (`to_string(0)` == "0"). Only "0" itself may begin with '0'. Byte-identical
    // acceptance and the same `checked_*` out-of-range rejection; the per-digit
    // `is_ascii_digit` gate below replaces the old `all(...)` scan. Build in the
    // NEGATIVE direction so `i64::MIN` fits.
    if digits[0] == b'0' && (digits.len() > 1 || neg) {
        return None;
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_sub((b - b'0') as i64)?;
    }
    if neg { Some(acc) } else { acc.checked_neg() }
}

/// Bench-only baseline: the pre-fuse two-pass `parse_listpack_integer` (canonical
/// check scan + accumulate scan). Byte-identical result to `parse_listpack_integer`;
/// exists only so a same-binary A/B can isolate the single-pass fusion. Not on any
/// production path.
#[doc(hidden)]
pub fn parse_listpack_integer_orig(entry: &[u8]) -> Option<i64> {
    if entry.is_empty() || entry.len() >= 21 {
        return None;
    }
    if !listpack_int_bytes_are_canonical(entry) {
        return None;
    }
    let (neg, digits): (bool, &[u8]) = match entry.first() {
        Some(b'-') => (true, &entry[1..]),
        _ => (false, entry),
    };
    let mut acc: i64 = 0;
    for &b in digits {
        acc = acc.checked_mul(10)?.checked_sub((b - b'0') as i64)?;
    }
    if neg { Some(acc) } else { acc.checked_neg() }
}

/// Bench-only shim exposing the production single-pass parser.
#[doc(hidden)]
pub fn parse_listpack_integer_new(entry: &[u8]) -> Option<i64> {
    parse_listpack_integer(entry)
}

/// True iff `entry` is the canonical base-10 text of some integer — i.e. equal to
/// `n.to_string().as_bytes()` for the `n` it parses to. Allocation-free.
fn listpack_int_bytes_are_canonical(entry: &[u8]) -> bool {
    let digits = match entry.first() {
        Some(b'-') => &entry[1..],
        Some(_) => entry,
        None => return false,
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    // Redundant leading zero ("007", "00") — only "0" itself may start with '0'.
    if digits[0] == b'0' && digits.len() > 1 {
        return false;
    }
    // "-0" is non-canonical (to_string yields "0").
    if entry[0] == b'-' && digits == b"0" {
        return false;
    }
    true
}

// (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: called once per
// ELEMENT on the RDB save/load path, and the plain hint is DECLINED by LLVM for
// bodies this size -- 9d7be9b44 measured it moving the ratio 0.1 pct with the call
// count byte-for-byte unchanged.
#[inline(always)]
fn encode_listpack_integer_entry(buf: &mut Vec<u8>, value: i64) {
    if (0..=127).contains(&value) {
        buf.push(value as u8);
        buf.push(1);
    } else if (-4096..=4095).contains(&value) {
        let encoded = if value < 0 {
            ((1_i64 << 13) + value) as u16
        } else {
            value as u16
        };
        buf.push(((encoded >> 8) as u8) | 0xC0);
        buf.push((encoded & 0xFF) as u8);
        buf.push(2);
    } else if let Ok(value) = i16::try_from(value) {
        buf.push(0xF1);
        buf.extend_from_slice(&value.to_le_bytes());
        buf.push(3);
    } else if (-8_388_608..=8_388_607).contains(&value) {
        let bytes = (value as i32).to_le_bytes();
        buf.push(0xF2);
        buf.extend_from_slice(&bytes[..3]);
        buf.push(4);
    } else if let Ok(value) = i32::try_from(value) {
        buf.push(0xF3);
        buf.extend_from_slice(&value.to_le_bytes());
        buf.push(5);
    } else {
        buf.push(0xF4);
        buf.extend_from_slice(&value.to_le_bytes());
        buf.push(9);
    }
}

// (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: called once per
// ELEMENT on the RDB save/load path, and the plain hint is DECLINED by LLVM for
// bodies this size -- 9d7be9b44 measured it moving the ratio 0.1 pct with the call
// count byte-for-byte unchanged.
#[inline(always)]
fn encode_listpack_entry(buf: &mut Vec<u8>, entry: &[u8]) {
    let looks_numeric = matches!(entry.first(), Some(&b) if b.is_ascii_digit() || b == b'-');
    if let Some(value) = looks_numeric
        .then(|| parse_listpack_integer(entry))
        .flatten()
    {
        encode_listpack_integer_entry(buf, value);
        return;
    }

    encode_listpack_string_entry(buf, entry);
}

/// `encode_listpack_entry` for bytes already known not to be a canonical i64 decimal.
// (BlackThrush 2026-08-26) `#[inline(always)]`, not `#[inline]`: called once per
// ELEMENT on the RDB save/load path, and the plain hint is DECLINED by LLVM for
// bodies this size -- 9d7be9b44 measured it moving the ratio 0.1 pct with the call
// count byte-for-byte unchanged.
#[inline(always)]
fn encode_listpack_string_entry(buf: &mut Vec<u8>, entry: &[u8]) {
    if entry.len() < 64 {
        let len = entry.len() as u8;
        buf.push(0x80 | len);
        buf.extend_from_slice(entry);
        buf.push(len + 1);
    } else if entry.len() < 4096 {
        let len = entry.len();
        buf.push(0xE0 | ((len >> 8) as u8 & 0x0F));
        buf.push((len & 0xFF) as u8);
        buf.extend_from_slice(entry);
        let data_len = len + 2;
        if data_len <= 127 {
            buf.push(data_len as u8);
        } else {
            encode_listpack_backlen_multibyte(buf, data_len);
        }
    } else {
        let len = entry.len();
        buf.push(0xF0);
        buf.extend_from_slice(&(len as u32).to_le_bytes());
        buf.extend_from_slice(entry);
        let data_len = len + 5;
        encode_listpack_backlen_multibyte(buf, data_len);
    }
}

/// Encode a flat list of byte-strings as an upstream-compatible
/// listpack body (header + entries + 0xFF terminator). Canonical
/// integer-looking strings are emitted with the same compact integer
/// encodings `lpAppend` would choose upstream. Returns `None` when
/// the total wire size doesn't fit in a u32.
/// Listpack frame overhead: 6-byte header (4 total-bytes + 2 element count) +
/// 1-byte 0xFF terminator. Matches `encode_listpack_strings_blob`.
const LISTPACK_BLOB_OVERHEAD: usize = 7;

/// O(1) encoded byte length of one listpack entry — must EXACTLY equal the bytes
/// `encode_listpack_entry` appends for `entry` (header/payload + backlen), so a
/// running sum reproduces `encode_listpack_strings_blob(..).len()` without
/// encoding. Used to pack quicklist nodes incrementally in O(n).
/// (frankenredis-qj6jn) Exposed so `fr-store` can PIN its own copy of this rule against it.
/// `fr_store::list_lp_entry_bytes` is an independent implementation of the same listpack entry
/// layout, and two shipped levers add its result straight into a chunk's `lp_bytes`, which
/// decides quicklist node boundaries and therefore DUMP bytes. Nothing kept the two in step
/// but a comment; `list_lp_entry_bytes_matches_fr_persist_twin_qj6jn` does now.
#[doc(hidden)]
pub fn listpack_entry_encoded_len(entry: &[u8]) -> usize {
    fn backlen_len(len: usize) -> usize {
        if len <= 127 {
            1
        } else if len < 16_383 {
            2
        } else if len < 2_097_151 {
            3
        } else if len < 268_435_455 {
            4
        } else {
            5
        }
    }
    // (frankenredis-qj6jn) FIRST-BYTE PRE-FILTER, ported from the fr-store twin
    // (`list_lp_entry_bytes`), which has always had it while this copy called the parser for every
    // entry including obviously non-numeric ones.
    //
    // It cannot change the result: `parse_listpack_integer` returns `Some` only for a canonical
    // decimal, and a canonical decimal necessarily begins with an ASCII digit or `-`. So the
    // pre-filter only skips calls that were going to return `None`.
    //
    // This is the SYMMETRIC half of `15b146e10`, which ported the single-pass fold the other way
    // after `ac77762d8` fused it here and fr-store kept the two-pass shape. Auditing a duplicated
    // rule in one direction only leaves the other copy behind; both copies now carry both
    // improvements.
    let looks_numeric = matches!(entry.first(), Some(&b) if b.is_ascii_digit() || b == b'-');
    let data_len = if let Some(value) = looks_numeric
        .then(|| parse_listpack_integer(entry))
        .flatten()
    {
        if (0..=127).contains(&value) {
            1
        } else if (-4096..=4095).contains(&value) {
            2
        } else if i16::try_from(value).is_ok() {
            3
        } else if (-8_388_608..=8_388_607).contains(&value) {
            4
        } else if i32::try_from(value).is_ok() {
            5
        } else {
            9
        }
    } else {
        let header = if entry.len() < 64 {
            1
        } else if entry.len() < 4096 {
            2
        } else {
            5
        };
        header + entry.len()
    };
    if data_len <= 127 {
        data_len + 1
    } else {
        data_len + backlen_len(data_len)
    }
}

/// Encode an ordered list of byte-strings into a standard listpack blob
/// (`[u32 total_bytes][u16 entry_count][entries...][0xFF]`). Returns `None` only
/// if the total would overflow `u32` (>4 GiB), which never happens for a bounded
/// chunk. Public so the in-memory `ChunkedList` can SEAL a full `Owned` chunk
/// into the compact `Listpack` representation (frankenredis-99fwc).
pub fn encode_listpack_strings_blob(entries: &[&[u8]]) -> Option<Vec<u8>> {
    encode_listpack_strings_blob_with_capacity(entries, 0)
}

/// [`encode_listpack_strings_blob`] for a caller that ALREADY KNOWS the finished size.
///
/// (frankenredis-qj6jn) The blob buffer used to start at capacity 6 and grow by doubling,
/// so a list RDB-save reallocated ~7 times per node — each one a fresh mimalloc block and
/// a memcpy of everything written so far. The obvious fix, pre-sizing by summing
/// `listpack_entry_encoded_len` inside this function, was MEASURED AND REJECTED: that sum
/// re-runs `parse_listpack_integer` on every entry — the same probe `encode_listpack_entry`
/// then runs again — so it costs O(n) against an O(log n) realloc saving and INVERTS to a
/// +1.87 pct regression at 200 entries. See the rejection row in the negative-evidence
/// ledger.
///
/// This is that row's retry predicate, and it holds because the caller is not guessing:
/// `encode_compact_list_quicklist2` already memoizes per-item lengths in `lens` and already
/// accumulates them into `packed_bytes` to decide node boundaries. At the moment it flushes
/// a node, `packed_bytes` IS the finished blob length. Passing it costs nothing — the sizing
/// pass disappears rather than moving — and leaves only the realloc saving.
///
/// `capacity == 0` means "unknown", which reproduces the grow-from-empty behaviour exactly.
/// A wrong non-zero capacity is a performance bug, never a correctness one: `Vec` grows if
/// the hint was short and the emitted bytes are identical either way.
pub fn encode_listpack_strings_blob_with_capacity(
    entries: &[&[u8]],
    capacity: usize,
) -> Option<Vec<u8>> {
    let mut encoded = listpack_blob_with_header(capacity);
    for entry in entries {
        encode_listpack_entry(&mut encoded, entry);
    }
    finish_listpack_blob(encoded, entries.len())
}

/// (frankenredis-qj6jn) Is the quicklist packer allowed to hand the blob encoder the size
/// it already computed? Production: always, compiled to a constant. Under
/// `perf-ab-quicklist-node-capacity` a control process sets
/// `FR_PERF_AB_QUICKLIST_NODE_CAPACITY_ORIG=1` to restore the grow-from-empty buffer, so
/// both arms live in ONE ELF.
#[cfg(feature = "perf-ab-quicklist-node-capacity")]
#[inline]
fn quicklist_node_capacity_enabled() -> bool {
    static ORIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*ORIG.get_or_init(
        || match std::env::var("FR_PERF_AB_QUICKLIST_NODE_CAPACITY_ORIG") {
            Ok(value) => value == "1",
            Err(_) => false,
        },
    )
}

#[cfg(not(feature = "perf-ab-quicklist-node-capacity"))]
#[inline(always)]
const fn quicklist_node_capacity_enabled() -> bool {
    true
}

/// Finish a listpack blob built IN PLACE: `buf` must already start with a 6-byte
/// header placeholder (written by [`listpack_blob_with_header`]) followed by the
/// encoded entries. Appends the `0xFF` terminator and backpatches the
/// `[u32 total_bytes][u16 entry_count]` header. This replaces the prior
/// build-entries-then-allocate-a-second-buffer-and-copy form, removing one
/// allocation and one full-blob memcpy per collection encode (every DUMP /
/// RDB-save listpack node). Output bytes are identical. (frankenredis-cc lpblob1)
#[inline]
fn finish_listpack_blob_in_place(buf: &mut Vec<u8>, entry_count: usize) -> bool {
    buf.push(0xFF);
    let Ok(total_bytes) = u32::try_from(buf.len()) else {
        return false;
    };
    buf[0..4].copy_from_slice(&total_bytes.to_le_bytes());
    let entry_count = u16::try_from(entry_count).unwrap_or(u16::MAX);
    buf[4..6].copy_from_slice(&entry_count.to_le_bytes());
    true
}

fn finish_listpack_blob(mut buf: Vec<u8>, entry_count: usize) -> Option<Vec<u8>> {
    finish_listpack_blob_in_place(&mut buf, entry_count).then_some(buf)
}

/// A fresh listpack output buffer with `capacity` reserved and the 6-byte header
/// placeholder already written. Entries are appended after it; [`finish_listpack_blob`]
/// backpatches the header.
#[inline]
fn listpack_blob_with_header(capacity: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(capacity.max(6));
    buf.extend_from_slice(&[0u8; 6]);
    buf
}

fn rdb_decode_length(data: &[u8]) -> Option<(usize, usize)> {
    let first = *data.first()?;
    let encoding = (first & 0xC0) >> 6;
    match encoding {
        0 => Some(((first & 0x3F) as usize, 1)),
        1 => {
            let second = *data.get(1)?;
            let len = (((first & 0x3F) as usize) << 8) | (second as usize);
            Some((len, 2))
        }
        2 => {
            if first == 0x80 {
                if data.len() < 5 {
                    return None;
                }
                let len = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
                Some((len, 5))
            } else if first == 0x81 {
                if data.len() < 9 {
                    return None;
                }
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&data[1..9]);
                let len = u64::from_be_bytes(bytes) as usize;
                Some((len, 9))
            } else {
                None // Unhandled special encodings
            }
        }
        _ => None, // Special encodings (type 3) are handled by rdb_decode_string
    }
}

/// LZF compressor. Pure-Rust port of upstream `lzf_c.c::lzf_compress`
/// (Marc Lehmann's LZF, BSD/GPL dual-licensed). Mirrors the wire
/// format `lzf_decompress` already accepts:
///
/// ```text
/// 000LLLLL <L+1 octets>           ; literal run, L+1 = 1..32 bytes
/// LLLooooo oooooooo              ; backref, copy_len = L+2 (3..8), off = (top5<<8 | low8) + 1
/// 111ooooo LLLLLLLL oooooooo     ; backref, copy_len = L+9 (9..264), off as above
/// ```
///
/// Returns `None` if the encoded stream would not fit in `out_budget`
/// bytes (caller's signal that compression isn't worth it). Upstream
/// uses `outlen = in_len - 4` as the budget — we follow the same
/// convention so a "compressed-fits" check guarantees ≥ 5 bytes saved
/// after the 0xC3 + length prefix overhead is folded in.
///
/// (br-frankenredis-1uin)
pub fn lzf_compress(input: &[u8], out_budget: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if lzf_compress_into(input, out_budget, &mut out) {
        Some(out)
    } else {
        None
    }
}

/// Compress `input` into `out` with budget `out_budget`. Returns `true` if compression
/// succeeded and output fits within budget. `out` is cleared before writing.
pub fn lzf_compress_into(input: &[u8], out_budget: usize, out: &mut Vec<u8>) -> bool {
    let written = lzf_compress_into_buf::<true>(input, out_budget, out);
    out.truncate(written);
    written > 0
}

/// Compress `input` into a reusable pre-sized `out` buffer without per-byte `Vec::push`
/// capacity checks or clearing the buffer on every call. Returns the number of compressed
/// bytes written to `out[..written]`, or `0` if compression did not fit within `out_budget`.
fn lzf_compress_into_buf<const SIMD: bool>(
    input: &[u8],
    out_budget: usize,
    out: &mut Vec<u8>,
) -> usize {
    let in_len = input.len();
    if in_len == 0 || out_budget == 0 || in_len >= u32::MAX as usize {
        return 0;
    }
    // LZF emits at most `in_len + (in_len / 32) + 2` bytes; capping the slice allocation
    // at `+ 8` avoids over-allocating when a caller passes a huge budget (e.g. `usize::MAX`),
    // while never triggering an early bail that `out_budget` would not have triggered.
    let eff_budget = out_budget.min(in_len.saturating_add(in_len / 32).saturating_add(8));
    let Some(needed) = eff_budget.checked_add(4) else {
        return 0;
    };
    if out.len() < needed {
        out.resize(needed, 0);
    }
    let dst = &mut out[..needed];
    LZF_SCRATCH.with(|scratch_cell| {
        let mut scratch = scratch_cell.borrow_mut();
        let wide_tag = in_len < (1 << 16);
        let generation = scratch.begin_call(LZF_HSIZE, in_len, wide_tag);
        if scratch.use_packed {
            if wide_tag
                && let Ok(table) = <&mut [u32; LZF_HSIZE]>::try_from(scratch.packed.as_mut_slice())
            {
                return lzf_compress_slice_core::<SIMD, _>(
                    input,
                    &mut LzfPacked16Table::<true>(table),
                    generation,
                    dst,
                );
            }
            if let Ok(table) = <&mut [u32; LZF_HSIZE]>::try_from(scratch.packed.as_mut_slice()) {
                return lzf_compress_slice_core::<SIMD, _>(
                    input,
                    &mut LzfPackedTable::<true>(table),
                    generation,
                    dst,
                );
            }
        } else if let Ok(table) =
            <&mut [LzfHashSlot; LZF_HSIZE]>::try_from(scratch.htab.as_mut_slice())
        {
            return lzf_compress_slice_core::<SIMD, _>(
                input,
                &mut LzfWideTable(table),
                generation,
                dst,
            );
        }
        lzf_compress_slice_core::<SIMD, _>(input, &mut LzfDynTable(&mut scratch), generation, dst)
    })
}

/// Zero-spill slice-writing LZF compressor (faithful port of upstream `deps/lzf/lzf_c.c`
/// with `HLOG=16`, `VERY_FAST=1`, `ULTRA_FAST=0`).
///
/// Marked `#[inline(never)]` so each monomorphised table variant (`LzfPacked16Table`,
/// `LzfPackedTable`, `LzfWideTable`) gets its own dedicated register allocation instead of
/// all variants inlining into one giant function and spilling the hash-table pointer and
/// loop bounds onto the stack. Writing into a fixed `&mut [u8]` slice (`dst.len() ==
/// out_budget + 4`) with a local `op` cursor eliminates every per-byte and per-match
/// `Vec::push` capacity check, `ptr` reload, `len` store, and `lit_hdr_pos` variable.
#[inline(never)]
fn lzf_compress_slice_core<const SIMD: bool, T: LzfHashTable>(
    input: &[u8],
    table: &mut T,
    generation: u32,
    dst: &mut [u8],
) -> usize {
    const MAX_LIT: usize = 1 << 5; // 32
    const MAX_OFF: usize = 1 << 13; // 8192
    const MAX_REF: usize = (1 << 8) + (1 << 3); // 264

    let in_len = input.len();
    let out_budget = dst.len().saturating_sub(4);
    if in_len == 0 || out_budget == 0 {
        return 0;
    }

    let mut ip: usize = 0;
    let mut op: usize = 1; // reserve dst[0] for the opening literal-run header
    let mut lit: usize = 0;

    let mut hval: u32 = if in_len >= 2 {
        ((input[0] as u32) << 8) | (input[1] as u32)
    } else {
        0
    };

    if in_len >= 3 {
        let in_end_m2 = in_len - 2;
        while ip < in_end_m2 {
            let b2 = input[ip + 2];
            let prev_hval = hval;
            hval = (prev_hval << 8) | (b2 as u32);
            // `((hval >> 8) - hval * 5) & (HSIZE - 1)`: `(hval >> 8) & 0xFFFF == prev_hval & 0xFFFF`.
            let h =
                ((prev_hval.wrapping_sub(hval.wrapping_mul(5))) & (LZF_HSIZE as u32 - 1)) as usize;
            let stored = table.get(h, generation);
            table.set(h, generation, (ip as u32) + 1);

            let r = stored.wrapping_sub(1) as usize;
            if r < ip
                && ip - r - 1 < MAX_OFF
                && r != 0
                && input[r + 2] == b2
                && input[r..r + 2] == input[ip..ip + 2]
            {
                let off = ip - r - 1;
                let maxlen = std::cmp::min(MAX_REF, in_end_m2 - ip);
                let mut len = 2usize;
                'matchloop: {
                    if maxlen > 16 {
                        if input[r + 3] != input[ip + 3] {
                            len = 3;
                            break 'matchloop;
                        }
                        let r_win: &[u8; 16] = input[r + 3..r + 19].try_into().unwrap();
                        let i_win: &[u8; 16] = input[ip + 3..ip + 19].try_into().unwrap();
                        let r0 = u64::from_le_bytes(r_win[0..8].try_into().unwrap());
                        let i0 = u64::from_le_bytes(i_win[0..8].try_into().unwrap());
                        let d0 = r0 ^ i0;
                        if d0 != 0 {
                            len = 3 + (d0.trailing_zeros() / 8) as usize;
                            break 'matchloop;
                        }
                        let r1 = u64::from_le_bytes(r_win[8..16].try_into().unwrap());
                        let i1 = u64::from_le_bytes(i_win[8..16].try_into().unwrap());
                        let d1 = r1 ^ i1;
                        if d1 != 0 {
                            len = 11 + (d1.trailing_zeros() / 8) as usize;
                            break 'matchloop;
                        }
                        len = 18;
                    }
                    if len + 1 < maxlen {
                        let a = &input[r + len + 1..r + maxlen];
                        let b = &input[ip + len + 1..ip + maxlen];
                        len += 1 + lzf_match_tail_len::<SIMD>(a, b);
                    } else {
                        len += 1;
                    }
                }
                let enc = len - 2;

                if op + 4 >= out_budget && op - usize::from(lit == 0) + 4 >= out_budget {
                    return 0;
                }

                if lit > 0 {
                    dst[op - lit - 1] = (lit - 1) as u8;
                } else {
                    op -= 1;
                }

                let off_hi = (off >> 8) as u8;
                if enc < 7 {
                    dst[op] = off_hi + ((enc as u8) << 5);
                    dst[op + 1] = (off & 0xFF) as u8;
                    op += 3; // 2 match bytes + 1 placeholder slot for next literal run
                } else {
                    dst[op] = off_hi + (7u8 << 5);
                    dst[op + 1] = (enc - 7) as u8;
                    dst[op + 2] = (off & 0xFF) as u8;
                    op += 4; // 3 match bytes + 1 placeholder slot for next literal run
                }
                lit = 0;

                ip += len;
                if ip >= in_end_m2 {
                    break;
                }
                // VERY_FAST post-match double rehash for positions `ip - 2` and `ip - 1`.
                let [rb0, rb1, rb2, rb3] = *<&[u8; 4]>::try_from(&input[ip - 2..ip + 2]).unwrap();
                let h1_prev = ((rb0 as u32) << 8) | (rb1 as u32);
                let h1 = (h1_prev << 8) | (rb2 as u32);
                table.set(
                    ((h1_prev.wrapping_sub(h1.wrapping_mul(5))) & (LZF_HSIZE as u32 - 1)) as usize,
                    generation,
                    (ip - 1) as u32,
                );
                hval = (h1 << 8) | (rb3 as u32);
                table.set(
                    ((h1.wrapping_sub(hval.wrapping_mul(5))) & (LZF_HSIZE as u32 - 1)) as usize,
                    generation,
                    ip as u32,
                );
                continue;
            }

            if op >= out_budget {
                return 0;
            }
            dst[op] = input[ip];
            op += 1;
            lit += 1;
            ip += 1;
            if lit == MAX_LIT {
                dst[op - MAX_LIT - 1] = (MAX_LIT - 1) as u8;
                lit = 0;
                op += 1;
            }
        }
    }

    if op + 3 > out_budget {
        return 0;
    }
    while ip < in_len {
        dst[op] = input[ip];
        op += 1;
        lit += 1;
        ip += 1;
        if lit == MAX_LIT {
            dst[op - MAX_LIT - 1] = (MAX_LIT - 1) as u8;
            lit = 0;
            op += 1;
        }
    }

    if lit > 0 {
        dst[op - lit - 1] = (lit - 1) as u8;
    } else {
        op -= 1;
    }

    if op == 0 || op > out_budget { 0 } else { op }
}

/// Same-binary A/B hook for the LZF match-tail SIMD routing (`lzf_match_tail_len`).
///
/// (frankenredis-qj6jn) THE ARM LABELS WERE BACKWARDS AND IT MATTERED. This said
/// "`SIMD == false` is byte-for-byte the production path". It is not: `lzf_compress`
/// above calls `lzf_compress_with_scratch::<true>`, and has since 4800f17e6
/// (2026-07-11). So `SIMD == true` IS production and `SIMD == false` is the
/// hypothetical scalar-only build. Anyone reading the old comment would take a
/// measured regression on the `true` arm as "a candidate we chose not to ship",
/// when it was in fact live in the shipped DUMP/RDB path — which is exactly the
/// mistake I made in the commit that fixed the guard.
///
/// `SIMD == true` (production) routes match tails through `fr_simd`'s AVX2 kernel
/// once a scalar 128-byte probe confirms the tail actually reaches that far;
/// `SIMD == false` always runs the local scalar word loop. Both produce identical
/// compressed bytes (the kernel is bit-identical to the scalar loop), so the A/B
/// measures time only.
#[doc(hidden)]
pub fn bench_lzf_compress<const SIMD: bool>(input: &[u8], out_budget: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_with_scratch::<SIMD>(input, out_budget, &mut scratch.borrow_mut(), &mut out)
    }) {
        Some(out)
    } else {
        None
    }
}

/// Same-binary A/B hook for the match-table dispatch.
///
/// `HOIST == true` is production (representation chosen once per call, probes go
/// to a fixed-size array); `HOIST == false` is the prior path (a `use_packed`
/// test and a slice bounds check on every probe). Both arms MUST return
/// byte-identical output — that equality is asserted by
/// `lzf_table_hoist_matches_dynamic_probe_arm` and by the bench itself.
#[doc(hidden)]
pub fn bench_lzf_compress_table<const HOIST: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, HOIST, true, true, false, false, false>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

/// Same-binary A/B hook for the literal-run emission.
///
/// `BATCH == false` is production (one `Vec::push` per literal byte); `BATCH == true`
/// copies a finished literal run out in one `extend_from_slice`. Batching was the
/// candidate and it LOST on the payload that matters -- see the ledger. The arm is
/// retained so the measurement can be re-run, not because it is on the live path. A literal run is always the contiguous window `input[ip - lit..ip]`,
/// so the two arms write the same bytes in the same order and MUST return
/// byte-identical output — asserted by
/// `lzf_literal_batching_matches_per_push_arm_byte_for_byte`.
#[doc(hidden)]
pub fn bench_lzf_compress_literals<const BATCH: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, true, BATCH, true, false, false, false>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

/// Same-binary A/B hook for the per-literal-byte budget guard (slice 3).
///
/// `GUARD == true` is today's production path: an explicit `out.len() >= out_budget`
/// test before every literal byte. `GUARD == false` deletes it and lets the terminal
/// `out.len() > out_budget` check do the work it was already doing.
///
/// The two arms MUST return byte-identical output for every `(input, out_budget)` pair
/// — the guard can only move a bail LATER, never remove one, because the length is
/// monotonic. That equality is asserted by
/// `lzf_budget_guard_removal_matches_guarded_arm_byte_for_byte` and re-asserted by the
/// bench driver before it reports a number.
/// Same-binary A/B hook for the packed table's epoch check (slice 5).
///
/// XORTAG == false is today's production probe: shift, compare, branch, mask.
/// XORTAG == true returns slot XOR tag and lets the caller's existing range guard reject
/// a stale slot. Both arms MUST return byte-identical output -- asserted by
/// lzf_xor_tag_probe_matches_compare_arm_byte_for_byte.
/// Same-binary A/B hook for the match-path budget test (slice 6).
///
/// TIER == false evaluates the exact test on every match; TIER == true filters with the
/// cheaper conservative test first, as vendored lzf_c.c does. The exact test still decides
/// whenever it is reached, so both arms MUST return byte-identical output -- asserted by
/// lzf_two_tier_match_budget_matches_exact_arm_byte_for_byte.
/// Same-binary A/B hook for the epoch tag width (slice 7).
///
/// WIDETAG == false keeps the 8-bit tag, which wraps every 255 calls and clears 256 KiB.
/// WIDETAG == true uses a 16-bit tag for inputs under 64 KiB, wrapping every 65,535.
/// Both arms MUST return byte-identical output -- asserted by
/// lzf_wide_epoch_tag_matches_narrow_arm_byte_for_byte, which also covers the
/// representation switch.
#[doc(hidden)]
pub fn bench_lzf_compress_widetag<const WIDETAG: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, true, false, false, true, true, WIDETAG>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

#[doc(hidden)]
pub fn bench_lzf_compress_tier<const TIER: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, true, false, false, true, TIER, false>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

#[doc(hidden)]
pub fn bench_lzf_compress_xortag<const XORTAG: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, true, false, false, XORTAG, false, false>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

#[doc(hidden)]
pub fn bench_lzf_compress_guard<const GUARD: bool>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<true, true, false, GUARD, false, false, false>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

/// Same-binary A/B hook exposing the WHOLE dispatch tuple.
///
/// Each of the six hooks above pins the other parameters to whatever the baseline
/// was on the day its slice landed, so none of them can answer the question that
/// actually matters now: is the SHIPPING tuple
/// `<true, true, false, false, true, true, true>` still the best point on the
/// payload shape that dominates today? `examples/lzf_sweep.rs` answers it by
/// walking the six one-flag neighbours of the shipping tuple, asserting each is
/// byte-identical to it before timing.
///
/// Every parameter here changes only HOW the match search runs, never what is
/// emitted -- so any combination is safe to measure, and a combination whose
/// output differs is a bug in that slice, not a legitimate trade.
#[doc(hidden)]
pub fn bench_lzf_compress_tuple<
    const SIMD: bool,
    const HOIST: bool,
    const BATCH: bool,
    const GUARD: bool,
    const XORTAG: bool,
    const TIER: bool,
    const WIDETAG: bool,
>(
    input: &[u8],
    out_budget: usize,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if LZF_SCRATCH.with(|scratch| {
        lzf_compress_dispatch::<SIMD, HOIST, BATCH, GUARD, XORTAG, TIER, WIDETAG>(
            input,
            out_budget,
            &mut scratch.borrow_mut(),
            &mut out,
        )
    }) {
        Some(out)
    } else {
        None
    }
}

#[derive(Clone, Copy, Default)]
struct LzfHashSlot {
    generation: u32,
    pos_plus_one: u32,
}

/// liblzf VERY_FAST hash geometry, shared by the compressor and its table views.
const LZF_HLOG: u32 = 16;
const LZF_HSIZE: usize = 1 << LZF_HLOG; // 65536

/// liblzf VERY_FAST: `IDX(h) = ((h >> (24 - HLOG)) - h*5) & (HSIZE-1)`.
///
/// The mask is what makes every table access provably in range of an
/// `[_; LZF_HSIZE]`, which is why the table views below index a fixed-size array
/// rather than a slice.
#[inline]
fn lzf_idx(h: u32) -> usize {
    (((h >> (24 - LZF_HLOG)).wrapping_sub(h.wrapping_mul(5))) & (LZF_HSIZE as u32 - 1)) as usize
}

/// The compressor's match-position table, abstracted so the hot loop is
/// monomorphised over ONE table representation instead of re-testing
/// `LzfScratch::use_packed` on every probe.
///
/// LZF probes the table twice per input position (one `get`, one `set`) plus
/// twice more per emitted match, so a representation test inside the accessors
/// is paid ~2n times per compressed value. The mode is decided once per call
/// (it depends only on `in_len`), which is exactly the shape a const-generic
/// dispatch collapses. Every implementor stores and returns the same values in
/// the same order, so the compressed bytes are identical whichever is chosen.
trait LzfHashTable {
    /// Returns the stored `pos + 1` if the slot belongs to THIS call, and otherwise any
    /// value the caller's `r >= 1 && r < ip` guard rejects -- either 0, or something
    /// larger than any valid position. Callers must not assume that a non-zero result is
    /// in range; that is what the guard is for.
    fn get(&self, index: usize, generation: u32) -> u32;
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32);
}

/// Packed table view (`in_len < 16 MiB`): `(gen8 << 24) | pos_plus_one`.
/// Indexing a `&mut [u32; LZF_HSIZE]` with a value the caller masked to
/// `LZF_HSIZE - 1` lets the bounds check fold away, unlike the `Vec` deref.
struct LzfPackedTable<'a, const XORTAG: bool>(&'a mut [u32; LZF_HSIZE]);

impl<const XORTAG: bool> LzfHashTable for LzfPackedTable<'_, XORTAG> {
    #[inline]
    fn get(&self, index: usize, generation: u32) -> u32 {
        let slot = self.0[index];
        if XORTAG {
            // (frankenredis-qj6jn slice 5) FOLD THE EPOCH CHECK INTO A RANGE CHECK THE
            // CALLER ALREADY PERFORMS. The tagged form costs a shift, a compare, a branch
            // and a mask on EVERY probe -- vendored lzf_c.c pays none of that, because
            // INIT_HTAB is 0 there and it lets its range and byte checks reject stale
            // slots. This arm gets the same effect without adopting C's dirty table.
            //
            // XOR the whole word with the epoch tag:
            //   * tag MATCHES -> the top byte cancels to zero and the result is exactly
            //     pos_plus_one, bit for bit what the tagged form returned;
            //   * tag DIFFERS -> the top byte is nonzero, so the result is at least
            //     1 << 24.
            //
            // The second case is rejected for free. This table is only selected when
            // in_len < 16 MiB (that is the packed representation's precondition), so
            // ip < in_len <= (1 << 24) - 1, while a stale slot yields r = cand - 1 >=
            // (1 << 24) - 1 > ip. The caller's existing `r < ip` test therefore discards
            // it at exactly the point the tagged form returned 0 -- no new branch, and
            // the subtraction that follows is never reached with a stale value.
            //
            // cand == 0 still means "empty", as before: it requires slot == gen_tag,
            // i.e. a stored pos_plus_one of 0, which never happens because the compressor
            // stores ip + 1 >= 1.
            slot ^ ((generation & 0xFF) << 24)
        } else if (slot >> 24) == (generation & 0xFF) {
            slot & 0x00FF_FFFF
        } else {
            0
        }
    }

    #[inline]
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32) {
        if XORTAG {
            // The mask on pos_plus_one is redundant under the same precondition: with
            // in_len < 16 MiB the stored ip + 1 cannot reach the tag byte.
            self.0[index] = ((generation & 0xFF) << 24) | pos_plus_one;
        } else {
            self.0[index] = ((generation & 0xFF) << 24) | (pos_plus_one & 0x00FF_FFFF);
        }
    }
}

/// (frankenredis-qj6jn slice 7) Packed table view for `in_len < 64 KiB`:
/// `(gen16 << 16) | pos_plus_one`. Identical in kind to `LzfPackedTable`, with eight more
/// bits given to the epoch tag and eight fewer to the position -- which is the whole point,
/// because the tag is what forces the 256 KiB clear when it wraps. A 16-bit tag wraps every
/// 65,535 calls rather than every 255.
///
/// A SEPARATE TYPE rather than a runtime shift on the existing one: a variable shift would
/// add an instruction to every probe and give back what slice 5 bought.
struct LzfPacked16Table<'a, const XORTAG: bool>(&'a mut [u32; LZF_HSIZE]);

impl<const XORTAG: bool> LzfHashTable for LzfPacked16Table<'_, XORTAG> {
    #[inline]
    fn get(&self, index: usize, generation: u32) -> u32 {
        let slot = self.0[index];
        if XORTAG {
            // Slice 5's argument, with the shift changed from 24 to 16 and its
            // precondition changed to match: a differing tag leaves the top 16 bits set,
            // so the result is at least 1 << 16, while this layout is only selected when
            // in_len < 1 << 16 and therefore ip <= (1 << 16) - 2. The caller's existing
            // `r < ip` guard rejects it for free, exactly as before.
            slot ^ (generation << 16)
        } else if (slot >> 16) == (generation & 0xFFFF) {
            slot & 0xFFFF
        } else {
            0
        }
    }

    #[inline]
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32) {
        if XORTAG {
            // pos_plus_one <= in_len < 1 << 16, so it cannot reach the tag bits.
            self.0[index] = (generation << 16) | pos_plus_one;
        } else {
            self.0[index] = ((generation & 0xFFFF) << 16) | (pos_plus_one & 0xFFFF);
        }
    }
}

/// Wide table view (`in_len >= 16 MiB`), where `pos_plus_one` no longer fits the
/// packed 24-bit field.
struct LzfWideTable<'a>(&'a mut [LzfHashSlot; LZF_HSIZE]);

impl LzfHashTable for LzfWideTable<'_> {
    #[inline]
    fn get(&self, index: usize, generation: u32) -> u32 {
        let slot = self.0[index];
        if slot.generation == generation {
            slot.pos_plus_one
        } else {
            0
        }
    }

    #[inline]
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32) {
        self.0[index] = LzfHashSlot {
            generation,
            pos_plus_one,
        };
    }
}

/// The pre-change accessor pair: one runtime `use_packed` test and one slice
/// bounds check per probe. Retained in-crate (like `entry_len_with_backlen_orig`)
/// so the same binary can measure both arms, and as the fallback if the scratch
/// vectors are ever not exactly `LZF_HSIZE` long.
struct LzfDynTable<'a>(&'a mut LzfScratch);

impl LzfHashTable for LzfDynTable<'_> {
    #[inline]
    fn get(&self, index: usize, generation: u32) -> u32 {
        self.0.get(index, generation)
    }

    #[inline]
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32) {
        self.0.set(index, generation, pos_plus_one);
    }
}

struct LzfScratch {
    generation: u32,
    htab: Vec<LzfHashSlot>,
    // (frankenredis-g9h0v) Packed half-size table for inputs < 16 MiB (the
    // overwhelming majority): one u32 per slot = `(gen8 << 24) | pos_plus_one`
    // instead of the 8-byte {generation, pos} pair. Halves the table footprint
    // (512 KiB -> 256 KiB), which fits a typical L2 — the lzf hash probes are
    // cache-cold for low-compressibility data (mostly-literal payloads), where
    // lzf is ~79% of DUMP CPU. Keeps the epoch trick (stale slots read as unset
    // via the generation tag) so there is no per-call memset; the 8-bit
    // generation simply wraps — and clears — every 256 calls instead of 2^32.
    // Inputs >= 16 MiB can't pack pos into 24 bits, so they keep `htab`.
    packed: Vec<u32>,
    packed_generation: u8,
    // (frankenredis-qj6jn slice 7) The 8-bit tag above wraps every 255 compressions and
    // pays a 256 KiB `fill(0)` when it does -- MEASURED at 6.32 pct of the whole
    // compressor, 1048 instructions per call amortised. The tag is only 8 bits because
    // the slot spends 24 on the position, and every payload this kernel actually sees is
    // far under 64 KiB, where 16 bits of position are enough. This counter drives the
    // 16-bit-tag layout, which wraps every 65,535 calls instead: the same clear, 256x
    // less often.
    packed_generation16: u16,
    // Which layout `packed` currently holds: 0 = indeterminate (freshly sized), 1 = the
    // 16-bit-tag layout, 2 = the 8-bit-tag layout. The two layouts read each other's
    // tags as live, so switching between them MUST clear.
    packed_mode: u8,
    use_packed: bool,
}

impl LzfScratch {
    const fn new() -> Self {
        Self {
            generation: 0,
            htab: Vec::new(),
            packed: Vec::new(),
            packed_generation: 0,
            packed_generation16: 0,
            packed_mode: 0,
            use_packed: false,
        }
    }

    /// Returns the active generation tag (u32 for the wide path; the packed path
    /// ignores the return and uses `packed_generation` internally).
    fn begin_call(&mut self, hsize: usize, in_len: usize, wide_tag: bool) -> u32 {
        // pos_plus_one is ip+1 <= in_len, so a 24-bit field holds it iff in_len
        // < 2^24. Above that, fall back to the 8-byte epoch table.
        self.use_packed = in_len < (1 << 24);
        if self.use_packed {
            if self.packed.len() != hsize {
                self.packed.resize(hsize, 0);
                // A freshly sized table is all zeros, so it is valid for EITHER layout
                // and needs no clear; adopt the requested one directly rather than
                // going through `packed_mode == 0` and paying a redundant 256 KiB fill
                // on the very first compression.
                self.packed_mode = if wide_tag { 1 } else { 2 };
                self.packed_generation = 0;
                self.packed_generation16 = 0;
            }
            let want: u8 = if wide_tag { 1 } else { 2 };
            if self.packed_mode != want {
                // Representation change. A slot written as (gen8 << 24) | pos is
                // indistinguishable from one written as (gen16 << 16) | pos, so the
                // stale entries would read as live under the new layout. This is the
                // one clear slice 7 adds, and it happens only when a caller crosses
                // 64 KiB -- not per call.
                self.packed.fill(0);
                self.packed_mode = want;
                self.packed_generation = 0;
                self.packed_generation16 = 0;
            }
            if wide_tag {
                self.packed_generation16 = self.packed_generation16.wrapping_add(1);
                if self.packed_generation16 == 0 {
                    self.packed.fill(0);
                    self.packed_generation16 = 1;
                }
                return u32::from(self.packed_generation16);
            }
            self.packed_generation = self.packed_generation.wrapping_add(1);
            if self.packed_generation == 0 {
                self.packed.fill(0);
                self.packed_generation = 1;
            }
            return u32::from(self.packed_generation);
        }
        if self.htab.len() != hsize {
            self.htab.resize(hsize, LzfHashSlot::default());
            self.generation = 0;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.htab.fill(LzfHashSlot::default());
            self.generation = 1;
        }
        self.generation
    }

    #[inline]
    fn get(&self, index: usize, generation: u32) -> u32 {
        if self.use_packed {
            let slot = self.packed[index];
            // High byte is the generation tag; low 24 bits are pos_plus_one.
            if (slot >> 24) == (generation & 0xFF) {
                slot & 0x00FF_FFFF
            } else {
                0
            }
        } else {
            let slot = self.htab[index];
            if slot.generation == generation {
                slot.pos_plus_one
            } else {
                0
            }
        }
    }

    #[inline]
    fn set(&mut self, index: usize, generation: u32, pos_plus_one: u32) {
        if self.use_packed {
            // pos_plus_one < 2^24 is guaranteed by the use_packed gate (in_len
            // < 2^24). Pack the 8-bit generation tag into the high byte.
            self.packed[index] = ((generation & 0xFF) << 24) | (pos_plus_one & 0x00FF_FFFF);
        } else {
            self.htab[index] = LzfHashSlot {
                generation,
                pos_plus_one,
            };
        }
    }
}

/// Length of the common byte prefix of two equal-or-unequal slices (capped at
/// the shorter). Safe SWAR: compare 8 bytes at a time as little-endian u64 and
/// locate the first differing byte via XOR + trailing_zeros, with a byte tail.
/// Byte-IDENTICAL to `a.iter().zip(b).take_while(|(x,y)| x==y).count()` but
/// vectorized (LLVM does not reliably vectorize the take_while early-exit).
/// Used for the lzf match-length tail scan. (frankenredis-g9h0v)
///
/// Length of the common prefix of `a` and `b` — LZF's match-extension inner loop.
///
/// Kept as an **inlined** word loop for SHORT match tails (`< 128 B`), where routing through the
/// cross-crate `fr_simd::common_prefix_len` dispatch would lose this inlining (a measured ~2x
/// per-call overhead on 16–64 B). LONG tails (`>= 128 B`) now route to `fr_simd`'s AVX2 kernel via
/// [`lzf_match_tail_len`], gated so short matches never pay the dispatch — Pareto-safe and
/// byte-identical. The end-to-end `lzf_compress` A/B (`benches/lzf_prefix_simd.rs`) settled the net:
/// gate-cleared 1.6x on run-heavy payloads, guard-neutral on short-match/text, no regression.
#[inline]
fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n {
        let x = u64::from_le_bytes(a[i..i + 8].try_into().unwrap());
        let y = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let d = x ^ y;
        if d != 0 {
            return i + (d.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < n {
        if a[i] != b[i] {
            return i;
        }
        i += 1;
    }
    n
}

/// Match-tail length dispatch for LZF. Short tails (`< 128 B`) keep the
/// zero-overhead INLINED local word loop; only long tails (`>= 128 B`, i.e. highly
/// repetitive runs) cross into `fr_simd::common_prefix_len`, whose AVX2 arm is
/// bit-identical to the word loop but 1.8–2.9x faster from 128 B up. Gating HERE
/// (not inside `fr_simd`) preserves the local inline for the common short match, so
/// the routing is Pareto-safe: byte-identical LZF output, never a regression on
/// short matches, a win only where AVX2 is decidably ahead. `SIMD == false` is
/// verbatim the original always-local behavior (the A/B control). (g9h0v follow-up)
#[inline]
/// Length of the common prefix of two match tails, optionally routing long tails
/// through AVX2.
///
/// (frankenredis-qj6jn) THE GUARD USED TO TEST THE WRONG QUANTITY. It was
/// `a.len().min(b.len()) >= 128`, which is the number of bytes AVAILABLE from the
/// match position — not the length of the match TAIL. On an 8 KB text-ish payload
/// there are almost always 128+ bytes available even when the shared prefix is ~14
/// bytes, so every short match entered AVX2 to compare a dozen bytes and paid the
/// setup for nothing. The intent recorded in the bench docstring is "long tails
/// (>= 128 B, i.e. highly repetitive runs)", and the old condition could not
/// express it, because a tail's length is not known until it has been compared.
///
/// So compare the first 128 bytes with the scalar word loop FIRST, and hand the
/// remainder to AVX2 only when that probe runs the full 128. A tail shorter than
/// the probe never reaches the wide path; a genuinely long one pays one extra
/// 128-byte scalar pass it would have paid anyway.
///
/// BYTE-IDENTICAL to a single `common_prefix_len(a, b)` by construction: if the
/// probe stops early at `head < 128` the whole prefix is `head`, and if it runs the
/// full 128 the prefix is `128 + prefix(rest)`. Asserted over a corpus in
/// `lzf_match_tail_len_simd_matches_scalar_on_every_tail_length`.
///
/// SIMD == true is the BENCH arm only; production calls this with SIMD == false.
fn lzf_match_tail_len<const SIMD: bool>(a: &[u8], b: &[u8]) -> usize {
    if SIMD && a.len().min(b.len()) >= 128 {
        let head = common_prefix_len(&a[..128], &b[..128]);
        if head < 128 {
            return head;
        }
        return 128 + fr_simd::common_prefix_len(&a[128..], &b[128..]);
    }
    common_prefix_len(a, b)
}

fn lzf_compress_with_scratch<const SIMD: bool>(
    input: &[u8],
    out_budget: usize,
    scratch: &mut LzfScratch,
    out: &mut Vec<u8>,
) -> bool {
    // BATCH == false: the per-push literal arm. Batching the literal run into one
    // `extend_from_slice` was MEASURED SLOWER on the listpack DUMP shape this kernel
    // actually runs on (+8.1%, 17,226.7 -> 18,614.7 instr/op under callgrind) and is
    // REJECTED as production; see the negative-evidence ledger. The batched arm is kept
    // reachable through `bench_lzf_compress_literals` so the rejection stays reproducible.
    //
    // GUARD == false: no `out.len() >= out_budget` test before each literal byte. MEASURED
    // -549 instr/op (-3.14 pct) on that same listpack shape, -5,098 (-4.13 pct) on
    // incompressible input and -290 (-2.50 pct) on run-heavy input -- a win on every payload
    // shape, and bit-identical across three draws. `out` is `Vec::with_capacity(out_budget)`,
    // so the deleted test merely duplicated the capacity check inside `Vec::push`.
    //
    // It cost nothing to give up because the ONE production call site passes upstream's
    // `budget = in_len - 4` (see `rdb_encode_string`), so the guard could only ever fire with
    // about four input bytes left -- it never bought an early exit. That is why the
    // incompressible payload, where a "bail later" arm should do strictly MORE work, got
    // FASTER instead. A caller passing a budget far below the input length would lose that
    // early exit; the loop is still bounded by the input length and still returns None.
    // XORTAG == true: the packed table's probe returns slot XOR tag and lets the caller's
    // existing `r < ip` guard reject a stale slot, instead of paying a shift, compare,
    // branch and mask on every probe. MEASURED -240 instr/op (-1.41 pct) on the listpack
    // shape, -258 on incompressible and -91 on run-heavy -- a win on every payload, and
    // bit-identical across three draws. Sound only while in_len < 16 MiB, which is exactly
    // when this table representation is chosen.
    lzf_compress_dispatch::<SIMD, true, false, false, true, true, true>(
        input, out_budget, scratch, out,
    )
}

/// Choose the match-table representation ONCE per call and hand the compressor a
/// monomorphised view of it.
///
/// `HOIST == true` (production) resolves `use_packed` here, so the inner loop's
/// probes carry neither the representation test nor a slice bounds check.
/// `HOIST == false` is verbatim the previous behaviour — every probe goes through
/// `LzfScratch::{get,set}` — and exists so one binary can measure both arms.
/// Both arms read and write the same slots in the same order and therefore emit
/// byte-identical compressed output.
fn lzf_compress_dispatch<
    const SIMD: bool,
    const HOIST: bool,
    const BATCH: bool,
    const GUARD: bool,
    const XORTAG: bool,
    const TIER: bool,
    const WIDETAG: bool,
>(
    input: &[u8],
    out_budget: usize,
    scratch: &mut LzfScratch,
    out: &mut Vec<u8>,
) -> bool {
    // Nothing to compress: bail before touching the table, so an empty input
    // still costs no allocation and burns no epoch (the core repeats this check,
    // which is what makes the two arms' bail behaviour identical).
    if input.is_empty() || out_budget == 0 {
        out.clear();
        return false;
    }
    out.clear();
    let reserve_cap = out_budget.min(
        input
            .len()
            .saturating_add(input.len() / 32)
            .saturating_add(8),
    );
    if out.capacity() < reserve_cap {
        out.reserve(reserve_cap - out.capacity());
    }
    // Sizes/resizes the active table and returns this call's epoch tag. Must run
    // before the fixed-size view is taken: it is what guarantees the length.
    // The 16-bit-tag layout is only reachable through the HOISTed path: the fallback
    // probes go through `LzfScratch::{get,set}`, which decode the 8-bit layout, so letting
    // begin_call adopt the wide tag without a matching table view would hand those probes
    // slots they would misread.
    let wide_tag = WIDETAG && HOIST && input.len() < (1 << 16);
    let generation = scratch.begin_call(LZF_HSIZE, input.len(), wide_tag);
    if HOIST {
        if scratch.use_packed {
            if wide_tag
                && let Ok(table) = <&mut [u32; LZF_HSIZE]>::try_from(scratch.packed.as_mut_slice())
            {
                return lzf_compress_core::<SIMD, BATCH, GUARD, TIER, _>(
                    input,
                    out_budget,
                    &mut LzfPacked16Table::<XORTAG>(table),
                    generation,
                    out,
                );
            }
            if let Ok(table) = <&mut [u32; LZF_HSIZE]>::try_from(scratch.packed.as_mut_slice()) {
                return lzf_compress_core::<SIMD, BATCH, GUARD, TIER, _>(
                    input,
                    out_budget,
                    &mut LzfPackedTable::<XORTAG>(table),
                    generation,
                    out,
                );
            }
        } else if let Ok(table) =
            <&mut [LzfHashSlot; LZF_HSIZE]>::try_from(scratch.htab.as_mut_slice())
        {
            return lzf_compress_core::<SIMD, BATCH, GUARD, TIER, _>(
                input,
                out_budget,
                &mut LzfWideTable(table),
                generation,
                out,
            );
        }
    }
    lzf_compress_core::<SIMD, BATCH, GUARD, TIER, _>(
        input,
        out_budget,
        &mut LzfDynTable(scratch),
        generation,
        out,
    )
}

fn lzf_compress_core<
    const SIMD: bool,
    const BATCH: bool,
    const GUARD: bool,
    const TIER: bool,
    T: LzfHashTable,
>(
    input: &[u8],
    out_budget: usize,
    table: &mut T,
    generation: u32,
    out: &mut Vec<u8>,
) -> bool {
    // Faithful port of vendored deps/lzf/lzf_c.c with HLOG=16 and the
    // VERY_FAST configuration redis builds (lzfP.h: VERY_FAST=1,
    // ULTRA_FAST=0). Reproducing the rolling `hval`, the liblzf IDX hash,
    // and the post-match double rehash is required for byte-exact DUMP /
    // RDB output — the earlier Knuth-hash/HLOG=14 version produced
    // valid-but-different compressed streams for mixed-byte inputs (the
    // all-'x' z4tsz test passed only because identical trigrams collide
    // regardless of hash). (frankenredis-wmh2p, supersedes z4tsz)
    const MAX_LIT: usize = 1 << 5; // 32
    const MAX_OFF: usize = 1 << 13; // 8192
    const MAX_REF: usize = (1 << 8) + (1 << 3); // 264

    let in_len = input.len();
    if in_len == 0 || out_budget == 0 {
        out.clear();
        return false;
    }

    // BATCH == true defers the literal bytes instead of pushing them one at a time.
    // A literal run is always a CONTIGUOUS window of the input: a run starts empty and
    // only ever grows by `ip += 1`, and every event that moves `ip` by more than one
    // (a match) resets `lit` to 0 first. So at any point the open run is exactly
    // `input[ip - lit..ip]`, and it can be copied in one `extend_from_slice` when the
    // run ends (a match, MAX_LIT, or the tail) instead of `lit` separate `Vec::push`
    // calls, each of which re-tests capacity and re-stores the length.
    //
    // `out.len()` no longer tracks the C `op` pointer while a run is open, because the
    // run's bytes have not been copied yet. Every place that compared `out.len()`
    // against `out_budget` therefore uses the VIRTUAL length `out.len() + lit`, which
    // is what `op` would be. That keeps the bail points -- and so the raw-vs-compressed
    // decision, which is observable in the DUMP payload -- byte-exact with the
    // per-push arm. (frankenredis-qj6jn slice 2)
    out.clear();
    // The table stores ip+1 (0 = unset). Epoch tags make stale slots read as
    // unset, preserving the zero-initialised C table semantics without clearing
    // 256 KiB on every compression attempt. (frankenredis-gu5nf.27) The epoch is
    // taken by the caller, which also picks the table representation.
    let mut ip: usize = 0;
    let mut lit: usize = 0;
    let mut lit_hdr_pos: usize = 0;
    out.push(0); // start run: placeholder literal-run header
    if out.len() > out_budget {
        out.clear();
        return false;
    }

    // `hval` is a rolling 32-bit value: FRST(ip) = (ip[0]<<8)|ip[1] seeds
    // it; each step NEXTs in ip[2]; it is reseeded with FRST after every
    // match. It is NOT a fresh per-position trigram.
    let mut hval: u32 = if in_len >= 2 {
        ((input[0] as u32) << 8) | (input[1] as u32)
    } else {
        0
    };

    while in_len >= 3 && ip < in_len - 2 {
        // hval = NEXT(hval, ip) = (hval << 8) | ip[2]
        hval = (hval << 8) | (input[ip + 2] as u32);
        let h = lzf_idx(hval);
        let stored = table.get(h, generation);
        table.set(h, generation, (ip as u32) + 1);

        let mut emitted_match = false;
        if stored != 0 {
            let r = (stored - 1) as usize;
            // ref > in_data (r >= 1); off = ip-ref-1 < MAX_OFF;
            // ref[0..2] == ip[0..2] (u16 + 3rd byte in C).
            //
            // The three-byte agreement is fetched as two SLICES rather than six
            // individually indexed bytes: this is the hottest test in the
            // compressor (every position with a table hit runs it), and the
            // indexed form pays a separate bounds check per byte where the slice
            // form pays one range check per side and lets the comparison happen a
            // word at a time — which is what vendored lzf_c.c does with its
            // `*(u16 *)ref == *(u16 *)ip && ref[2] == ip[2]`. Both slices are in
            // range whenever the preceding guards hold: the loop keeps
            // `ip < in_len - 2`, so `ip + 3 <= in_len`, and `r < ip` gives
            // `r + 3 <= in_len`. Equality of the same three bytes is the same
            // predicate — only the evaluation ORDER of the byte comparisons
            // changes, which no caller can observe. (frankenredis-qj6jn)
            if r >= 1 && r < ip && ip - r - 1 < MAX_OFF && input[r..r + 3] == input[ip..ip + 3] {
                let off = ip - r - 1;
                // len starts at 2; maxlen = in_end - ip - 2, capped MAX_REF.
                let maxlen = std::cmp::min(MAX_REF, in_len - ip - 2);
                let mut len = 2usize;
                // C match-length loop: an unrolled fast path (maxlen > 16)
                // does 16 UNCHECKED len++ before the bounded do-while, so a
                // run can overshoot maxlen by up to ~16 — this is why
                // e.g. "a"*21 matches 19 bytes, not 17. The unchecked reads
                // are in bounds because maxlen > 16 => ip[18] < in_end.
                'matchloop: {
                    if maxlen > 16 {
                        // SWAR the 16-byte unchecked fast path (compare offsets
                        // 3..=18) as 2x u64 and locate the first differing byte via
                        // XOR + trailing_zeros. Byte-IDENTICAL to the scalar
                        // `len += 1; if ref[len] != ip[len] break` loop — first
                        // mismatch at offset o gives len=o; all 16 equal gives
                        // len=18 (then the bounded tail scan below continues) — but
                        // with one bounds check per 8 bytes instead of two per byte.
                        // In bounds: maxlen>16 => in_len-ip-2>16 => ip+18<in_len, and
                        // r<ip => r+18<in_len, so both 16-byte windows are valid.
                        // (frankenredis-g9h0v: lzf is 79% of list/value DUMP CPU.)
                        let r0 = u64::from_le_bytes(input[r + 3..r + 11].try_into().unwrap());
                        let i0 = u64::from_le_bytes(input[ip + 3..ip + 11].try_into().unwrap());
                        let d0 = r0 ^ i0;
                        if d0 != 0 {
                            len = 3 + (d0.trailing_zeros() / 8) as usize;
                            break 'matchloop;
                        }
                        let r1 = u64::from_le_bytes(input[r + 11..r + 19].try_into().unwrap());
                        let i1 = u64::from_le_bytes(input[ip + 11..ip + 19].try_into().unwrap());
                        let d1 = r1 ^ i1;
                        if d1 != 0 {
                            len = 11 + (d1.trailing_zeros() / 8) as usize;
                            break 'matchloop;
                        }
                        len = 18;
                    }
                    // C: do len++ while (len < maxlen && ref[len] == ip[len]).
                    // Equivalent slice-based common-prefix scan over the aligned
                    // tails, so the per-element bounds checks are hoisted out of the
                    // variable-length match loop (the dominant lzf cost on
                    // compressible RDB/DUMP payloads). The original loop ends at the
                    // first position p in (len, maxlen] with p == maxlen or a
                    // mismatch, i.e. len += 1 + (#consecutive matches at len+1..).
                    // r+maxlen and ip+maxlen are <= in_len (maxlen <= in_len-ip-2,
                    // r < ip), so both subslices are in bounds.
                    if len + 1 < maxlen {
                        let a = &input[r + len + 1..r + maxlen];
                        let b = &input[ip + len + 1..ip + maxlen];
                        len += 1 + lzf_match_tail_len::<SIMD>(a, b);
                    } else {
                        len += 1;
                    }
                }
                let enc = len - 2; // len -= 2 (octets - 1)

                // Conservative budget guard, mirroring vendored lzf_c.c:
                //   if (op+3+1 >= out_end) if (op - !lit + 3 + 1 >= out_end) return 0;
                // redis bails to the raw encoding once the output comes within a
                // few bytes of out_end, even when the match would technically
                // still fit — this is what makes the compress-vs-raw DECISION
                // byte-exact (e.g. "hello world hello world" stays raw). The
                // inner test implies the outer, so collapse to the inner form.
                // (frankenredis-wmh2p)
                let vlen = if BATCH { out.len() + lit } else { out.len() };
                // (frankenredis-qj6jn slice 6) TIER == true is what vendored lzf_c.c does:
                //
                //     if (expect_false (op + 3 + 1 >= out_end))   /* faster conservative */
                //       if (op - !lit + 3 + 1 >= out_end)         /* exact but rare */
                //
                // fr computed the EXACT form on every match, and the exact form is the one
                // that costs: `usize::from(lit == 0)` is a compare and a materialise, plus
                // a subtraction, once per match.
                //
                // The conservative test is sound as a filter because it is WEAKER: it omits
                // the `- (lit == 0)` term, and subtracting 0 or 1 only makes the left side
                // SMALLER. So `exact => conservative`, hence `!conservative => !exact`, and
                // short-circuiting cannot skip a bail. When the cheap test does fire -- near
                // the budget, which is rare -- the exact test still runs and decides, so the
                // bail point is bit-identical. It also evaluates the subtraction strictly
                // LESS often than before, so it cannot underflow where the old form did not.
                if (!TIER || vlen + 4 >= out_budget)
                    && vlen - usize::from(lit == 0) + 4 >= out_budget
                {
                    out.clear();
                    return false;
                }

                // Stop the open literal run (op[-lit-1] = lit-1; op -= !lit).
                if lit > 0 {
                    if BATCH {
                        out.extend_from_slice(&input[ip - lit..ip]);
                    }
                    out[lit_hdr_pos] = (lit - 1) as u8;
                } else {
                    out.pop();
                }

                let off_hi = (off >> 8) as u8; // off < 8192 => off>>8 <= 31
                if enc < 7 {
                    out.push(off_hi + ((enc as u8) << 5));
                } else {
                    out.push(off_hi + (7u8 << 5));
                    out.push((enc - 7) as u8);
                }
                out.push((off & 0xFF) as u8);

                // Start a new literal run.
                lit = 0;
                lit_hdr_pos = out.len();
                out.push(0);

                // ip advances by the full match length (C: ip++; ip += enc+1).
                ip += len;
                emitted_match = true;

                if ip >= in_len - 2 {
                    // C: if (ip >= in_end - 2) break; (skip the rehash)
                    break;
                }
                // VERY_FAST post-match rehash: insert htab entries for the
                // last two bytes of the matched region. (--ip; --ip; then
                // two NEXT/store/ip++ steps return ip to ip_m + match.)
                ip -= 2;
                hval = ((input[ip] as u32) << 8) | (input[ip + 1] as u32); // FRST(ip)
                hval = (hval << 8) | (input[ip + 2] as u32); // NEXT
                table.set(lzf_idx(hval), generation, (ip as u32) + 1);
                ip += 1;
                hval = (hval << 8) | (input[ip + 2] as u32); // NEXT
                table.set(lzf_idx(hval), generation, (ip as u32) + 1);
                ip += 1;
            }
        }

        if !emitted_match {
            // C: if (op >= out_end) return 0;  (before each literal byte)
            //
            // (frankenredis-qj6jn slice 3) GUARD == false DELETES this test. It is not a
            // correctness guard and it is not the load-bearing one: `out` is
            // `Vec::with_capacity(out_budget)`, so this compare duplicates the capacity test
            // that `Vec::push` performs on the very next line -- two compares per literal byte
            // where one already suffices.
            //
            // Removing it cannot change what the function RETURNS. The virtual length is
            // monotonic, so any input that trips this test would also fail the terminal
            // `out.len() > out_budget` check; the bail moves later, never away. A peer's sweep
            // over ~1.6M (payload, budget) pairs found ZERO divergences for exactly this
            // mutation, and the arms are asserted byte-identical by the equivalence test.
            //
            // What it does cost: on a FAILING compression the loop now runs to the end and the
            // output may outgrow its capacity once. That path is bounded by the input length
            // (at most one byte per position plus one header per 32) and is the path that was
            // going to throw its work away regardless.
            if GUARD && (if BATCH { out.len() + lit } else { out.len() }) >= out_budget {
                out.clear();
                return false;
            }
            if !BATCH {
                out.push(input[ip]);
            }
            lit += 1;
            ip += 1;
            if lit == MAX_LIT {
                if BATCH {
                    out.extend_from_slice(&input[ip - lit..ip]);
                }
                out[lit_hdr_pos] = (lit - 1) as u8;
                lit = 0;
                lit_hdr_pos = out.len();
                out.push(0);
            }
        }
    }

    // Tail: drain remaining 0..2 bytes as literals.
    // C: if (op + 3 > out_end) return 0;  -- reserve room for the tail
    // literals and the closing run header before flushing. (frankenredis-wmh2p)
    if (if BATCH { out.len() + lit } else { out.len() }) + 3 > out_budget {
        out.clear();
        return false;
    }
    while ip < in_len {
        if !BATCH {
            out.push(input[ip]);
        }
        lit += 1;
        ip += 1;
        if lit == MAX_LIT {
            if BATCH {
                out.extend_from_slice(&input[ip - lit..ip]);
            }
            out[lit_hdr_pos] = (lit - 1) as u8;
            lit = 0;
            lit_hdr_pos = out.len();
            out.push(0);
        }
    }

    // Finalize the trailing literal run.
    if lit > 0 {
        if BATCH {
            out.extend_from_slice(&input[ip - lit..ip]);
        }
        out[lit_hdr_pos] = (lit - 1) as u8;
    } else {
        out.pop();
    }

    if out.is_empty() || out.len() > out_budget {
        out.clear();
        return false;
    }
    true
}

#[inline]
fn lzf_copy_within_inline(out: &mut [u8], src: usize, dst: usize, len: usize, backref: usize) {
    let out_len = out.len();
    if backref >= 8 && len <= 8 && dst + 8 <= out_len {
        let chunk: [u8; 8] = out[src..src + 8].try_into().unwrap();
        out[dst..dst + 8].copy_from_slice(&chunk);
        return;
    }
    if backref >= 16 && len <= 16 && dst + 16 <= out_len {
        let chunk: [u8; 16] = out[src..src + 16].try_into().unwrap();
        out[dst..dst + 16].copy_from_slice(&chunk);
        return;
    }
    if backref >= len {
        if len == 3 {
            let b0 = out[src];
            let b1 = out[src + 1];
            let b2 = out[src + 2];
            out[dst] = b0;
            out[dst + 1] = b1;
            out[dst + 2] = b2;
        } else if len <= 8 {
            let head: [u8; 4] = out[src..src + 4].try_into().unwrap();
            let tail: [u8; 4] = out[src + len - 4..src + len].try_into().unwrap();
            out[dst..dst + 4].copy_from_slice(&head);
            out[dst + len - 4..dst + len].copy_from_slice(&tail);
        } else {
            out.copy_within(src..src + len, dst);
        }
        return;
    }
    if backref == 1 {
        let byte = out[src];
        if len <= 8 && dst + 8 <= out_len {
            out[dst..dst + 8].copy_from_slice(&[byte; 8]);
        } else {
            out[dst..dst + len].fill(byte);
        }
        return;
    }
    let mut done = 0_usize;
    while done < len {
        let step = (backref + done).min(len - done);
        out.copy_within(src..src + step, dst + done);
        done += step;
    }
}

/// Decode an LZF-compressed payload into `expected_len` bytes, or return `None`
/// if malformed or exceeding Redis's 512 MiB string ceiling.
pub fn lzf_decompress(input: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    // Redis max string size is 512MB (536_870_912 bytes).
    // Reject anything larger to prevent OOM via malicious RDB headers.
    if expected_len > 536_870_912 {
        return None;
    }
    if expected_len == 0 {
        return input.is_empty().then(Vec::new);
    }
    // Every LZF backref consumes >= 3 bytes for at most 264 output bytes (<= 88x).
    if expected_len > input.len().saturating_mul(90) {
        return None;
    }

    if expected_len <= (1 << 20) {
        let mut output = vec![0u8; expected_len];
        let in_len = input.len();
        let mut cursor = 0_usize;
        let mut out_pos = 0_usize;

        while cursor < in_len && out_pos < expected_len {
            let ctrl = usize::from(input[cursor]);
            cursor += 1;

            if ctrl < 32 {
                let literal_len = ctrl + 1;
                let end_in = cursor + literal_len;
                let end_out = out_pos + literal_len;
                if end_in > in_len || end_out > expected_len {
                    return None;
                }
                if literal_len <= 8 && cursor + 8 <= in_len && out_pos + 8 <= expected_len {
                    let chunk: [u8; 8] = input[cursor..cursor + 8].try_into().unwrap();
                    output[out_pos..out_pos + 8].copy_from_slice(&chunk);
                } else if literal_len <= 16 && cursor + 16 <= in_len && out_pos + 16 <= expected_len
                {
                    let chunk: [u8; 16] = input[cursor..cursor + 16].try_into().unwrap();
                    output[out_pos..out_pos + 16].copy_from_slice(&chunk);
                } else if cursor + 32 <= in_len && out_pos + 32 <= expected_len {
                    let chunk: [u8; 32] = input[cursor..cursor + 32].try_into().unwrap();
                    output[out_pos..out_pos + 32].copy_from_slice(&chunk);
                } else if literal_len <= 3 {
                    output[out_pos] = input[cursor];
                    if literal_len >= 2 {
                        output[out_pos + 1] = input[cursor + 1];
                        if literal_len == 3 {
                            output[out_pos + 2] = input[cursor + 2];
                        }
                    }
                } else if literal_len <= 8 {
                    let head: [u8; 4] = input[cursor..cursor + 4].try_into().unwrap();
                    let tail: [u8; 4] = input[end_in - 4..end_in].try_into().unwrap();
                    output[out_pos..out_pos + 4].copy_from_slice(&head);
                    output[end_out - 4..end_out].copy_from_slice(&tail);
                } else {
                    output[out_pos..end_out].copy_from_slice(&input[cursor..end_in]);
                }
                cursor = end_in;
                out_pos = end_out;
                continue;
            }

            let mut copy_len = (ctrl >> 5) + 2;
            if copy_len == 9 {
                if cursor >= in_len {
                    return None;
                }
                copy_len += usize::from(input[cursor]);
                cursor += 1;
            }

            if cursor >= in_len {
                return None;
            }
            let backref = (((ctrl & 0x1F) << 8) | usize::from(input[cursor])) + 1;
            cursor += 1;
            let end_out = out_pos + copy_len;
            if backref > out_pos || end_out > expected_len {
                return None;
            }
            lzf_copy_within_inline(&mut output, out_pos - backref, out_pos, copy_len, backref);
            out_pos = end_out;
        }
        return (cursor == in_len && out_pos == expected_len).then_some(output);
    }

    let mut output = Vec::with_capacity(expected_len.min(1 << 20));
    let mut cursor = 0usize;

    while cursor < input.len() && output.len() < expected_len {
        let ctrl = usize::from(*input.get(cursor)?);
        cursor += 1;

        if ctrl < 32 {
            let literal_len = ctrl + 1;
            let end = cursor.checked_add(literal_len)?;
            let literal = input.get(cursor..end)?;
            output.extend_from_slice(literal);
            cursor = end;
            continue;
        }

        let mut copy_len = (ctrl >> 5) + 2;
        if copy_len == 9 {
            copy_len = copy_len.checked_add(usize::from(*input.get(cursor)?))?;
            cursor += 1;
        }

        let backref_low = usize::from(*input.get(cursor)?);
        cursor += 1;
        let backref = (((ctrl & 0x1F) << 8) | backref_low) + 1;
        if backref > output.len() {
            return None;
        }

        let copy_start = output.len() - backref;
        output.reserve(copy_len);
        let mut remaining = copy_len;
        while remaining > 0 {
            let avail = output.len() - copy_start;
            let chunk = remaining.min(avail);
            output.extend_from_within(copy_start..copy_start + chunk);
            remaining -= chunk;
        }
    }

    if cursor == input.len() && output.len() == expected_len {
        Some(output)
    } else {
        None
    }
}

/// Byte offsets of each node's RDB-encoded STRING within an all-PACKED
/// `RDB_TYPE_LIST_QUICKLIST_2` record body.
///
/// Walks node headers only and never touches a payload, so a caller can ask whether
/// any node is LZF-framed without decompressing anything. `None` for a body this
/// crate would not have produced.
#[must_use]
pub fn quicklist2_body_node_string_offsets(body: &[u8]) -> Option<Vec<usize>> {
    let (node_count, mut cursor) = rdb_decode_length(body)?;
    let mut offsets = Vec::with_capacity(node_count.min(RDB_COLLECTION_PRESIZE_CAP));
    for _ in 0..node_count {
        let (container, consumed) = rdb_decode_length(body.get(cursor..)?)?;
        cursor += consumed;
        if container != 2 {
            return None;
        }
        offsets.push(cursor);
        let (_, consumed) = rdb_decode_string(body.get(cursor..)?)?;
        cursor += consumed;
    }
    if cursor != body.len() {
        return None;
    }
    Some(offsets)
}

/// Decode an all-PACKED `RDB_TYPE_LIST_QUICKLIST_2` record BODY into its node
/// listpacks.
///
/// The body is `node_count`, then per node a container tag and an RDB-encoded string.
/// Public so a retained list (`RdbValue::ListQuicklist2Retained`) can be materialized
/// by the crate that holds it, at the point of first READ, rather than being kept
/// decompressed by a value that may never be looked at.
///
/// Returns `None` for a malformed body, a trailing byte, or ANY node whose container
/// is not PACKED -- retention is only ever built for an all-packed record, so a
/// caller reaching this with anything else has already broken its own contract.
#[must_use]
pub fn decode_quicklist2_packed_body(body: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (node_count, mut cursor) = rdb_decode_length(body)?;
    let mut nodes = Vec::with_capacity(node_count.min(RDB_COLLECTION_PRESIZE_CAP));
    for _ in 0..node_count {
        let (container, consumed) = rdb_decode_length(body.get(cursor..)?)?;
        cursor += consumed;
        let (blob, consumed) = rdb_decode_string(body.get(cursor..)?)?;
        cursor += consumed;
        if container != 2 {
            return None;
        }
        nodes.push(blob);
    }
    if cursor != body.len() {
        return None;
    }
    Some(nodes)
}

/// Decode an RDB-encoded string, undoing LZF framing if present.
///
/// Public so a retained value (`RdbValue::ZsetListpackRetained`) can be
/// materialized by the crate that holds it, at the point of first READ, rather
/// than being decompressed on load by a caller that may never look at it.
/// Returns the payload and the number of input bytes consumed.
#[must_use]
pub fn rdb_decode_string_payload(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    rdb_decode_string(data)
}

/// Read a private hash body, returning the number of bytes consumed so
/// RESTORE can require an exact fit while an RDB can have more entries.
pub fn decode_hash_with_ttls_body(data: &[u8]) -> Option<(Vec<RdbHashWithTtlField>, usize)> {
    let (count, mut cursor) = rdb_decode_length(data)?;
    // At least two string length bytes and an eight-byte deadline per field.
    if count > (data.len() - cursor) / 10 {
        return None;
    }
    let mut fields = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
    for _ in 0..count {
        let (field, fc) = rdb_decode_string(&data[cursor..])?;
        cursor += fc;
        let (value, vc) = rdb_decode_string(&data[cursor..])?;
        cursor += vc;
        let raw = u64::from_le_bytes(data.get(cursor..cursor + 8)?.try_into().ok()?);
        cursor += 8;
        fields.push((field, value, (raw != u64::MAX).then_some(raw)));
    }
    Some((fields, cursor))
}

fn rdb_decode_string(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    let first = *data.first()?;
    let encoding = (first & 0xC0) >> 6;

    if encoding == 3 {
        // Special encoding (integers or LZF)
        match first & 0x3F {
            0 => {
                // 8-bit integer
                let val = *data.get(1)? as i8;
                Some((decimal_i64_bytes(i64::from(val)), 2))
            }
            1 => {
                // 16-bit integer
                if data.len() < 3 {
                    return None;
                }
                let val = i16::from_le_bytes([data[1], data[2]]);
                Some((decimal_i64_bytes(i64::from(val)), 3))
            }
            2 => {
                // 32-bit integer
                if data.len() < 5 {
                    return None;
                }
                let val = i32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                Some((decimal_i64_bytes(i64::from(val)), 5))
            }
            3 => {
                let (compressed_len, compressed_hdr) = rdb_decode_length(&data[1..])?;
                let (uncompressed_len, uncompressed_hdr) =
                    rdb_decode_length(&data[1 + compressed_hdr..])?;
                let payload_start = 1 + compressed_hdr + uncompressed_hdr;
                let payload_end = payload_start.checked_add(compressed_len)?;
                let compressed = data.get(payload_start..payload_end)?;
                let decompressed = lzf_decompress(compressed, uncompressed_len)?;
                Some((decompressed, payload_end))
            }
            _ => None,
        }
    } else {
        let (len, hdr) = rdb_decode_length(data)?;
        let end = hdr.checked_add(len)?;
        if data.len() < end {
            return None;
        }
        Some((data[hdr..end].to_vec(), end))
    }
}

/// Decode redis's legacy ASCII double encoding (`rdbLoadDoubleValue`): a length
/// byte where 253/254/255 mean NaN/+Inf/-Inf, otherwise that many ASCII bytes
/// holding the textual score (e.g. "3.14"). Returns the value and bytes consumed.
fn rdb_load_legacy_double(data: &[u8]) -> Option<(f64, usize)> {
    let len = *data.first()?;
    match len {
        255 => Some((f64::NEG_INFINITY, 1)),
        254 => Some((f64::INFINITY, 1)),
        253 => Some((f64::NAN, 1)),
        n => {
            let end = 1usize.checked_add(n as usize)?;
            let s = std::str::from_utf8(data.get(1..end)?).ok()?;
            let v: f64 = s.trim().parse().ok()?;
            Some((v, end))
        }
    }
}

/// (frankenredis-aqkvk) Put an encoding-shaped decoded value back into its
/// canonical spelling, for callers that compare a decode against the value they
/// encoded.
///
/// `RdbValue` already carries variants that describe how a value was STORED
/// rather than what it holds — `IntSet` for an all-integer set, `SetHashtable`
/// for a sticky-hashtable one — because upstream saves by encoding rather than
/// by re-deriving from content. `HashListpack` joins them: a listpack-encoded
/// hash decodes as its blob so the load path can build from borrowed spans.
///
/// Round-trip tests want the content, not the spelling, so this maps the
/// encoding-shaped variants back. It DECODES the blob rather than discarding
/// it, so a value whose contents drifted still compares unequal.
#[must_use]
pub fn canonicalise_rdb_value(value: &RdbValue) -> RdbValue {
    match value {
        RdbValue::HashListpack(blob) => {
            let Ok(spans) = listpack::decode_value_spans(blob) else {
                return value.clone();
            };
            if !spans.len().is_multiple_of(2) {
                return value.clone();
            }
            let (pairs, _) = spans.as_chunks::<2>();
            RdbValue::Hash(
                pairs
                    .iter()
                    .map(|p| (p[0].as_bytes(blob).to_vec(), p[1].as_bytes(blob).to_vec()))
                    .collect(),
            )
        }
        // (BlackThrush 2026-08-27) A retained hash holds the ENCODED string;
        // decompress it first, then spell out the same pairs.
        RdbValue::HashListpackRetained { raw, .. } => {
            let Some((listpack, _)) = rdb_decode_string(raw) else {
                return value.clone();
            };
            let Ok(spans) = listpack::decode_value_spans(&listpack) else {
                return value.clone();
            };
            if !spans.len().is_multiple_of(2) {
                return value.clone();
            }
            let (pairs, _) = spans.as_chunks::<2>();
            RdbValue::Hash(
                pairs
                    .iter()
                    .map(|p| {
                        (
                            p[0].as_bytes(&listpack).to_vec(),
                            p[1].as_bytes(&listpack).to_vec(),
                        )
                    })
                    .collect(),
            )
        }
        // (frankenredis-qj6jn) Same job for the list's node blobs. QUICKLIST_2 decodes to
        // the verbatim listpack nodes so the store can install them the way upstream does;
        // a caller comparing CONTENT wants the elements those nodes spell, in order, which
        // is what the pre-qj6jn decoder returned. A node that does not parse is left alone
        // rather than silently dropped — canonicalisation must not hide a malformed blob.
        RdbValue::ListQuicklist2Packed(nodes) => {
            let mut items = Vec::new();
            for node in nodes {
                let Ok(spans) = listpack::decode_value_spans(node) else {
                    return value.clone();
                };
                for span in spans {
                    items.push(span.as_bytes(node).to_vec());
                }
            }
            RdbValue::List(items)
        }
        // (BlackThrush 2026-08-27) A retained list carries the decompressed nodes
        // alongside the record body; canonicalise through the same expansion.
        RdbValue::ListQuicklist2Retained { nodes, .. } => {
            canonicalise_rdb_value(&RdbValue::ListQuicklist2Packed(nodes.clone()))
        }
        // (BlackThrush) A set handed to the encoder as its listpack blob spells the
        // same members; decode it back so a caller comparing CONTENT still compares
        // every one, and a blob whose contents drifted still compares unequal.
        RdbValue::SetListpack(blob) => {
            let Ok(spans) = listpack::decode_value_spans(blob) else {
                return value.clone();
            };
            RdbValue::Set(spans.iter().map(|s| s.as_bytes(blob).to_vec()).collect())
        }
        // (BlackThrush 2026-08-27) A retained set holds the ENCODED string;
        // decompress it first, then spell out the same members, so content comparison
        // still sees every one.
        RdbValue::SetListpackRetained { raw, .. } => {
            let Some((listpack, _)) = rdb_decode_string(raw) else {
                return value.clone();
            };
            let Ok(spans) = listpack::decode_value_spans(&listpack) else {
                return value.clone();
            };
            RdbValue::Set(
                spans
                    .iter()
                    .map(|s| s.as_bytes(&listpack).to_vec())
                    .collect(),
            )
        }
        // (BlackThrush) A zset handed to the encoder as its listpack blob spells the
        // same pairs; decode it back so a caller comparing CONTENT still compares
        // every member and score, and a blob whose contents drifted still differs.
        RdbValue::ZsetListpack(blob) => {
            let Ok(pairs) = listpack::decode_zset_listpack_pairs(blob) else {
                return value.clone();
            };
            RdbValue::SortedSet(pairs)
        }
        // (BlackThrush) A retained zset holds the ENCODED string; decompress it
        // first, then spell out the same pairs, so content comparison still sees
        // every member and score.
        RdbValue::ZsetListpackRetained { raw, .. } => {
            let Some((listpack, _)) = rdb_decode_string(raw) else {
                return value.clone();
            };
            let Ok(pairs) = listpack::decode_zset_listpack_pairs(&listpack) else {
                return value.clone();
            };
            RdbValue::SortedSet(pairs)
        }
        // (BlackThrush) A stream handed to the encoder as its listpacks3 payload
        // spells the same entries, groups and counters; decode it back so a caller
        // comparing CONTENT still compares all of them, and a payload whose
        // contents drifted still compares unequal.
        RdbValue::StreamListpacks3(blob) => {
            match decode_upstream_stream_payload(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3, blob) {
                Some((decoded, _)) => decoded,
                None => value.clone(),
            }
        }
        // (BlackThrush) A loaded stream carries its skeleton; content comparison
        // wants the entries, so expand to the owned form here. This is the slow
        // path on purpose -- it exists for differential comparison, not for load.
        RdbValue::StreamSkeleton(skeleton) => match skeleton.owned_entries() {
            Ok(entries) => RdbValue::Stream(
                entries,
                skeleton.watermark(),
                skeleton.groups().to_vec(),
                // The raw upstream record is RETAINED, not dropped: callers rely on
                // it for byte-exact replay, and dropping it here would make this
                // "canonical" form lossy.
                Some(skeleton.metadata().clone()),
                Some(skeleton.entries_added()),
                skeleton.max_deleted(),
            ),
            Err(_) => value.clone(),
        },
        other => other.clone(),
    }
}

/// (frankenredis-aqkvk) [`canonicalise_rdb_value`] over a decoded entry list.
#[must_use]
pub fn canonicalise_rdb_entries(mut entries: Vec<RdbEntry>) -> Vec<RdbEntry> {
    for entry in &mut entries {
        entry.value = canonicalise_rdb_value(&entry.value);
    }
    entries
}

// Redis's ordinary set/zset encodings require unique members. Validate
// decoded bytes so integer and compressed spellings of the same member
// collide before expiry filtering or a caller can publish any state.
// Hash duplicate policy also depends on runtime encoding thresholds and
// sanitization, so this format-only reader leaves those fields intact.
fn rdb_validate_unique_members<'a>(
    members: impl ExactSizeIterator<Item = &'a [u8]>,
) -> Result<(), PersistError> {
    if members.len() < 2 {
        return Ok(());
    }
    let mut seen =
        std::collections::HashSet::with_capacity(members.len().min(RDB_COLLECTION_PRESIZE_CAP));
    for member in members {
        if !seen.insert(member) {
            return Err(PersistError::InvalidFrame);
        }
    }
    Ok(())
}

/// Decode an RDB preamble and report the first byte after its checksum.
///
/// Redis AOF replay can begin with an RDB preamble followed by RESP AOF records.
/// This API decodes only the RDB prefix and leaves any tail bytes to the caller.
#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn decode_rdb_prefix(data: &[u8]) -> Result<RdbDecodeResult, PersistError> {
    decode_rdb_prefix_impl::<true>(data)
}

/// Frozen pre-optimization decoder for same-binary performance proof.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_decode_rdb_prefix_reference(data: &[u8]) -> Result<RdbDecodeResult, PersistError> {
    decode_rdb_prefix_impl::<false>(data)
}

#[cfg_attr(feature = "bench-reference", inline(never))]
fn decode_rdb_prefix_impl<const MOVE_LEGACY_HASH_ZIPLIST_FIELDS: bool>(
    data: &[u8],
) -> Result<RdbDecodeResult, PersistError> {
    // Minimum valid RDB (v1..v4) is 9-byte header ("REDIS000X") + 1-byte 0xFF EOF
    // (no 8-byte checksum trailer before RDB v5; v5+ checks trailing 8 bytes below).
    if data.len() < 10 || &data[..5] != b"REDIS" {
        return Err(PersistError::InvalidFrame);
    }

    // Redis accepts any RDB whose version is in 1..=RDB_VERSION (rdb.c
    // rdbLoadRioWithLoadingCtx rejects only `rdbver < 1 || rdbver > RDB_VERSION`).
    // Match that range so dumps written by older redis releases (6.x = v9,
    // 7.0/7.1 = v10) still load — RDB type tags are version-stable, and any
    // encoding we don't recognise still fails closed at the per-type arm below.
    // A newer version (> RDB_VERSION) is rejected: its format is unknown to us.
    let version_str = std::str::from_utf8(&data[5..9]).map_err(|_| PersistError::InvalidFrame)?;
    let version: u32 = version_str
        .parse()
        .map_err(|_| PersistError::InvalidFrame)?;
    if !(1..=RDB_VERSION).contains(&version) {
        return Err(PersistError::InvalidFrame);
    }
    let mut cursor = 9; // Skip "REDIS" + 4-digit version
    let mut entries = Vec::new();
    let mut aux = BTreeMap::new();
    let mut functions: Vec<Vec<u8>> = Vec::new();
    let mut pending_expire_ms: Option<u64> = None;
    let mut current_db = 0usize;
    let mut saw_eof = false;

    while cursor < data.len() {
        let opcode = data[cursor];
        cursor += 1;

        // Reset expiry if this opcode is not a type byte and not a known expiry opcode.
        // This prevents 'leaking' an expiry to the next key if something unexpected happens.
        let is_type_byte = matches!(
            opcode,
            RDB_TYPE_STRING
                | RDB_TYPE_LIST
                | RDB_TYPE_SET
                | RDB_TYPE_HASH
                | RDB_TYPE_HASH_WITH_TTLS
                | RDB_TYPE_ZSET
                | RDB_TYPE_ZSET_2
                | RDB_TYPE_STREAM_LISTPACKS_V1_OR_LEGACY_PRIVATE
                | RDB_TYPE_STREAM_PRIVATE
                | UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_2
                | UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3
                | RDB_TYPE_SET_INTSET
                | RDB_TYPE_HASH_ZIPMAP
                | RDB_TYPE_LIST_ZIPLIST
                | RDB_TYPE_ZSET_ZIPLIST
                | RDB_TYPE_HASH_ZIPLIST
                | RDB_TYPE_LIST_QUICKLIST
                | RDB_TYPE_HASH_LISTPACK
                | RDB_TYPE_ZSET_LISTPACK
                | RDB_TYPE_LIST_QUICKLIST_2
                | RDB_TYPE_SET_LISTPACK
        );
        let is_expiry_opcode = matches!(opcode, RDB_OPCODE_EXPIRETIME_MS | 0xFD);
        let is_eviction_opcode = matches!(opcode, 0xF8 | 0xF9);

        if !is_type_byte && !is_expiry_opcode && !is_eviction_opcode && pending_expire_ms.is_some()
        {
            // In a well-formed RDB, expiry/eviction data must be followed by a type byte.
            // If we see SELECTDB or something else here, the file is malformed.
            return Err(PersistError::InvalidFrame);
        }

        match opcode {
            RDB_OPCODE_EOF => {
                if pending_expire_ms.is_some() {
                    return Err(PersistError::InvalidFrame);
                }
                // RDB versions < 5 predate the CRC64 trailer entirely — EOF is
                // the final byte. Versions >= 5 always append 8 bytes, but a
                // stored checksum of 0 means "checksum disabled" and redis skips
                // verification (rdb.c: `if (server.rdb_checksum && cksum) ...`).
                if version >= 5 {
                    if cursor + RDB_CHECKSUM_LEN > data.len() {
                        return Err(PersistError::InvalidFrame);
                    }
                    let expected_checksum = u64::from_le_bytes(
                        data[cursor..cursor + RDB_CHECKSUM_LEN]
                            .try_into()
                            .map_err(|_| PersistError::InvalidFrame)?,
                    );
                    if rdb_checksum_enabled() && expected_checksum != 0 {
                        let actual_checksum = crc64_redis(&data[..cursor]);
                        if expected_checksum != actual_checksum {
                            return Err(PersistError::InvalidFrame);
                        }
                    }
                    cursor += RDB_CHECKSUM_LEN;
                }
                saw_eof = true;
                break;
            }
            RDB_OPCODE_AUX => {
                let (key, consumed) =
                    rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
                let (value, consumed) =
                    rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
                // Use lossy conversion to preserve AUX metadata even with
                // non-UTF8 bytes rather than silently discarding fields.
                let k = String::from_utf8_lossy(&key).into_owned();
                let v = String::from_utf8_lossy(&value).into_owned();
                aux.insert(k, v);
            }
            RDB_OPCODE_SELECTDB => {
                let (db, consumed) =
                    rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
                current_db = db;
            }
            RDB_OPCODE_RESIZEDB => {
                let (_, consumed) =
                    rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
                let (_, consumed2) =
                    rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed2;
            }
            RDB_OPCODE_EXPIRETIME_MS => {
                if cursor + 8 > data.len() {
                    return Err(PersistError::InvalidFrame);
                }
                let ms = u64::from_le_bytes(
                    data[cursor..cursor + 8]
                        .try_into()
                        .map_err(|_| PersistError::InvalidFrame)?,
                );
                cursor += 8;
                pending_expire_ms = Some(ms);
            }
            0xFD => {
                // EXPIRETIME (seconds) — skip 4 bytes, convert to ms
                if cursor + 4 > data.len() {
                    return Err(PersistError::InvalidFrame);
                }
                let secs = u32::from_le_bytes(
                    data[cursor..cursor + 4]
                        .try_into()
                        .map_err(|_| PersistError::InvalidFrame)?,
                );
                cursor += 4;
                pending_expire_ms = Some(u64::from(secs) * 1000);
            }
            0xF8 => {
                // RDB_OPCODE_IDLE
                let (_, consumed) =
                    rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
            }
            0xF9 => {
                // RDB_OPCODE_FREQ
                if cursor >= data.len() {
                    return Err(PersistError::InvalidFrame);
                }
                cursor += 1;
            }
            RDB_OPCODE_FUNCTION2 => {
                // Function-library payload: a single raw string (the library
                // source). Capture it and continue so the keyspace that
                // follows still loads. Re-registering the library into the
                // function engine is the runtime's responsibility; dropping
                // the whole RDB here was a data-loss bug.
                let (code, consumed) =
                    rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;
                functions.push(code);
            }
            type_byte @ (RDB_TYPE_STRING
            | RDB_TYPE_LIST
            | RDB_TYPE_SET
            | RDB_TYPE_HASH
            | RDB_TYPE_HASH_WITH_TTLS
            | RDB_TYPE_ZSET
            | RDB_TYPE_ZSET_2
            | RDB_TYPE_STREAM_LISTPACKS_V1_OR_LEGACY_PRIVATE
            | RDB_TYPE_STREAM_PRIVATE
            | UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_2
            | UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3
            | RDB_TYPE_SET_INTSET
            | RDB_TYPE_HASH_ZIPMAP
            | RDB_TYPE_LIST_ZIPLIST
            | RDB_TYPE_ZSET_ZIPLIST
            | RDB_TYPE_HASH_ZIPLIST
            | RDB_TYPE_LIST_QUICKLIST
            | RDB_TYPE_HASH_LISTPACK
            | RDB_TYPE_ZSET_LISTPACK
            | RDB_TYPE_LIST_QUICKLIST_2
            | RDB_TYPE_SET_LISTPACK) => {
                let (key, consumed) =
                    rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                cursor += consumed;

                let value = match type_byte {
                    RDB_TYPE_STRING => {
                        let (v, c) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        RdbValue::String(v)
                    }
                    RDB_TYPE_LIST => {
                        let (count, c) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        let mut items = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            let (item, c) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c;
                            items.push(item);
                        }
                        RdbValue::List(items)
                    }
                    RDB_TYPE_SET => {
                        let (count, c) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        let mut members = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            let (m, c) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c;
                            members.push(m);
                        }
                        rdb_validate_unique_members(members.iter().map(Vec::as_slice))?;
                        // (frankenredis-39is8) Plain RDB_TYPE_SET is the hashtable
                        // encoding; preserve it so the load doesn't re-derive a
                        // smaller encoding from content. INTSET/LISTPACK arms keep
                        // the plain `Set` (re-derive intset/listpack).
                        RdbValue::SetHashtable(members)
                    }
                    RDB_TYPE_HASH => {
                        let (count, c) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        let mut fields = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            let (f, c1) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c1;
                            let (v, c2) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c2;
                            fields.push((f, v));
                        }
                        RdbValue::Hash(fields)
                    }
                    RDB_TYPE_HASH_WITH_TTLS => {
                        let (fields, consumed) = decode_hash_with_ttls_body(&data[cursor..])
                            .ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        RdbValue::HashWithTtls(fields)
                    }
                    RDB_TYPE_ZSET_2 => {
                        let (count, c) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        let mut members = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            let (m, c) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c;
                            if cursor + 8 > data.len() {
                                return Err(PersistError::InvalidFrame);
                            }
                            let score = f64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            if score.is_nan() {
                                return Err(PersistError::InvalidFrame);
                            }
                            cursor += 8;
                            members.push((m, score));
                        }
                        rdb_validate_unique_members(
                            members.iter().map(|(member, _)| member.as_slice()),
                        )?;
                        RdbValue::SortedSet(members)
                    }
                    RDB_TYPE_ZSET => {
                        // Legacy zset (redis ≤ 6.2): count, then (member:string,
                        // score:legacy-ASCII-double) pairs.
                        let (count, c) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += c;
                        let mut members = Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            let (m, c) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += c;
                            let (score, c) = rdb_load_legacy_double(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            if score.is_nan() {
                                return Err(PersistError::InvalidFrame);
                            }
                            cursor += c;
                            members.push((m, score));
                        }
                        rdb_validate_unique_members(
                            members.iter().map(|(member, _)| member.as_slice()),
                        )?;
                        RdbValue::SortedSet(members)
                    }
                    RDB_TYPE_STREAM_LISTPACKS_V1_OR_LEGACY_PRIVATE
                        if rdb_stream::UpstreamStreamSkeleton::decode(
                            UPSTREAM_RDB_TYPE_STREAM_LISTPACKS,
                            &data[cursor..],
                        )
                        .is_ok() =>
                    {
                        // Tag 15 is upstream's RDB_TYPE_STREAM_LISTPACKS, what Redis 5.0-6.2
                        // write for every stream; fr's old private stream encoding reused the
                        // same byte, so a Redis <= 6.2 dump.rdb with a stream failed to load.
                        // The upstream reading wins whenever it decodes; fr's private records
                        // (now written as RDB_TYPE_STREAM_PRIVATE) still load through the arm
                        // below.
                        let (skeleton, consumed) = rdb_stream::UpstreamStreamSkeleton::decode(
                            UPSTREAM_RDB_TYPE_STREAM_LISTPACKS,
                            &data[cursor..],
                        )
                        .map_err(|_| PersistError::InvalidFrame)?;
                        cursor += consumed;
                        RdbValue::StreamSkeleton(Box::new(skeleton))
                    }
                    RDB_TYPE_STREAM_LISTPACKS_V1_OR_LEGACY_PRIVATE | RDB_TYPE_STREAM_PRIVATE => {
                        // Decode watermark, private entries-added counter, and the
                        // max-deleted-entry-id watermark (frankenredis-fplrm).
                        if cursor + 40 > data.len() {
                            return Err(PersistError::InvalidFrame);
                        }
                        let wm_ms = u64::from_le_bytes(
                            data[cursor..cursor + 8]
                                .try_into()
                                .map_err(|_| PersistError::InvalidFrame)?,
                        );
                        cursor += 8;
                        let wm_seq = u64::from_le_bytes(
                            data[cursor..cursor + 8]
                                .try_into()
                                .map_err(|_| PersistError::InvalidFrame)?,
                        );
                        cursor += 8;
                        let watermark = if wm_ms == 0 && wm_seq == 0 {
                            None
                        } else {
                            Some((wm_ms, wm_seq))
                        };
                        let entries_added = u64::from_le_bytes(
                            data[cursor..cursor + 8]
                                .try_into()
                                .map_err(|_| PersistError::InvalidFrame)?,
                        );
                        cursor += 8;
                        let md_ms = u64::from_le_bytes(
                            data[cursor..cursor + 8]
                                .try_into()
                                .map_err(|_| PersistError::InvalidFrame)?,
                        );
                        cursor += 8;
                        let md_seq = u64::from_le_bytes(
                            data[cursor..cursor + 8]
                                .try_into()
                                .map_err(|_| PersistError::InvalidFrame)?,
                        );
                        cursor += 8;
                        let max_deleted = if md_ms == 0 && md_seq == 0 {
                            None
                        } else {
                            Some((md_ms, md_seq))
                        };
                        let (count, consumed) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let mut stream_entries =
                            Vec::with_capacity(count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..count {
                            if cursor + 16 > data.len() {
                                return Err(PersistError::InvalidFrame);
                            }
                            let ms = u64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            cursor += 8;
                            let seq = u64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            cursor += 8;
                            let (field_count, fc) = rdb_decode_length(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += fc;
                            let mut fields =
                                Vec::with_capacity(field_count.min(RDB_COLLECTION_PRESIZE_CAP));
                            for _ in 0..field_count {
                                let (fname, c1) = rdb_decode_string(&data[cursor..])
                                    .ok_or(PersistError::InvalidFrame)?;
                                cursor += c1;
                                let (fval, c2) = rdb_decode_string(&data[cursor..])
                                    .ok_or(PersistError::InvalidFrame)?;
                                cursor += c2;
                                fields.push((fname, fval));
                            }
                            stream_entries.push((ms, seq, fields));
                        }
                        // Decode consumer groups (always present in stream encoding).
                        let (group_count, gc) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += gc;
                        let mut groups = Vec::with_capacity(group_count.min(256));
                        for _ in 0..group_count {
                            let (name, nc) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += nc;
                            if cursor + 24 > data.len() {
                                return Err(PersistError::InvalidFrame);
                            }
                            let ld_ms = u64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            cursor += 8;
                            let ld_seq = u64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            cursor += 8;
                            let entries_read = u64::from_le_bytes(
                                data[cursor..cursor + 8]
                                    .try_into()
                                    .map_err(|_| PersistError::InvalidFrame)?,
                            );
                            cursor += 8;
                            // Consumers list
                            let (consumer_count, cc) = rdb_decode_length(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += cc;
                            let mut consumers = Vec::with_capacity(consumer_count.min(256));
                            for _ in 0..consumer_count {
                                let (cname, cnc) = rdb_decode_string(&data[cursor..])
                                    .ok_or(PersistError::InvalidFrame)?;
                                cursor += cnc;
                                if cursor + 16 > data.len() {
                                    return Err(PersistError::InvalidFrame);
                                }
                                let seen_time_ms = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                let active_raw = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                consumers.push(RdbStreamConsumer {
                                    name: cname,
                                    seen_time_ms,
                                    active_time_ms: if active_raw as i64 == -1 {
                                        None
                                    } else {
                                        Some(active_raw)
                                    },
                                });
                            }
                            // Pending entries
                            let (pel_count, pc) = rdb_decode_length(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += pc;
                            let mut pending = Vec::with_capacity(pel_count.min(4096));
                            for _ in 0..pel_count {
                                if cursor + 16 > data.len() {
                                    return Err(PersistError::InvalidFrame);
                                }
                                let eid_ms = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                let eid_seq = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                let (pe_consumer, pec) = rdb_decode_string(&data[cursor..])
                                    .ok_or(PersistError::InvalidFrame)?;
                                cursor += pec;
                                if cursor + 16 > data.len() {
                                    return Err(PersistError::InvalidFrame);
                                }
                                let deliveries = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                let last_del_ms = u64::from_le_bytes(
                                    data[cursor..cursor + 8]
                                        .try_into()
                                        .map_err(|_| PersistError::InvalidFrame)?,
                                );
                                cursor += 8;
                                pending.push(RdbStreamPendingEntry {
                                    entry_id_ms: eid_ms,
                                    entry_id_seq: eid_seq,
                                    consumer: pe_consumer,
                                    deliveries,
                                    last_delivered_ms: last_del_ms,
                                });
                            }
                            groups.push(RdbStreamConsumerGroup {
                                name,
                                last_delivered_id_ms: ld_ms,
                                last_delivered_id_seq: ld_seq,
                                entries_read: if entries_read == u64::MAX {
                                    None
                                } else {
                                    Some(entries_read)
                                },
                                consumers,
                                pending,
                            });
                        }
                        RdbValue::Stream(
                            stream_entries,
                            watermark,
                            groups,
                            None,
                            Some(entries_added),
                            max_deleted,
                        )
                    }
                    UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_2 | UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3 => {
                        // The SKELETON, not the entries. Decoding entries here
                        // materialises `Vec<(Vec<u8>, Vec<u8>)>` per entry -- 201
                        // allocations per key, 73 pct of every allocation a stream
                        // DEBUG RELOAD makes -- only so they can outlive the blob
                        // and cross `RdbValue`. The applier decodes them BORROWED
                        // out of the blobs this skeleton owns.
                        let (skeleton, consumed) =
                            rdb_stream::UpstreamStreamSkeleton::decode(type_byte, &data[cursor..])
                                .map_err(|_| PersistError::InvalidFrame)?;
                        cursor += consumed;
                        RdbValue::StreamSkeleton(Box::new(skeleton))
                    }
                    RDB_TYPE_SET_INTSET => {
                        // Payload is a string-wrapped binary intset blob.
                        let (intset, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let values =
                            decode_intset_values(&intset).ok_or(PersistError::InvalidFrame)?;
                        if values.windows(2).all(|pair| pair[0] < pair[1]) {
                            RdbValue::IntSet(values)
                        } else {
                            // Preserve the legacy recovery behavior for a
                            // malformed-but-decodable intset: its decimal
                            // members still flow through `SADD`, which sorts
                            // and deduplicates them.
                            RdbValue::Set(values.into_iter().map(decimal_i64_bytes).collect())
                        }
                    }
                    RDB_TYPE_SET_LISTPACK => {
                        let raw_start = cursor;
                        let (listpack, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        // (BlackThrush 2026-08-27) RETAIN THE ON-DISK STRING, the same
                        // lever `RDB_TYPE_ZSET_LISTPACK` takes above. Redis writes a set
                        // listpack back verbatim and never decodes it; fr decoded into
                        // owned members, rebuilt a PackedStrSet, re-encoded a listpack
                        // and re-COMPRESSED it -- and that compressor, 1,513,200 Ir/op,
                        // is the largest frame in the arm.
                        //
                        // VALIDATION STAYS HERE: `set_listpack_shape` IS
                        // `decode_value_spans`, the same validation `decode_listpack`
                        // performs, minus the per-member `Vec<u8>`.
                        //
                        // TWO shapes decline and take the original path unchanged:
                        // a REPEATED member (legal on the wire, but the store's bulk
                        // builder wants uniqueness), and any member that could be read
                        // as an INTEGER -- the store's builder bails on those and
                        // constructs the set differently, so retaining one could make
                        // the two routes disagree. See `SetListpackShape`.
                        let shape = listpack::set_listpack_shape(&listpack)
                            .map_err(|_| PersistError::InvalidFrame)?;
                        if !shape.has_duplicate_member
                            && !shape.has_possible_int_member
                            && shape.member_count > 0
                        {
                            RdbValue::SetListpackRetained {
                                raw: data[raw_start..cursor].to_vec(),
                                member_count: shape.member_count,
                                max_member_len: shape.max_member_len,
                            }
                        } else {
                            let members = listpack::decode_listpack(&listpack)
                                .map_err(|_| PersistError::InvalidFrame)?
                                .into_iter()
                                .map(listpack::ListpackEntry::into_bytes)
                                .collect();
                            RdbValue::Set(members)
                        }
                    }
                    RDB_TYPE_HASH_LISTPACK => {
                        // Listpack of f1, v1, f2, v2, ... pairs.
                        let raw_start = cursor;
                        let (listpack, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        // Pair owned decoded entries straight into `fields`.
                        // Moving string payloads avoids a clone+drop allocation;
                        // integer entries still render to canonical decimal bytes.
                        // (frankenredis-aqkvk) Carry the BLOB rather than decoding
                        // it here. `decode_listpack` allocated one owned Vec<u8>
                        // per entry (81 per 40-field key, measured) purely so the
                        // apply side could copy those bytes into PackedStrMap's
                        // flat arena and free them again. The apply arm now walks
                        // borrowed spans off this blob instead, which is what
                        // Store::restore_key already does for the RESTORE command.
                        //
                        // VALIDATION STAYS HERE. Carrying the blob must not make
                        // the decoder accept payloads it used to reject: a
                        // malformed or odd-length listpack has to fail at DECODE,
                        // not later at apply, or a corrupt RDB reads as decodable
                        // and every fuzz/corpus test asserting rejection silently
                        // stops testing anything. Moving it to apply was my first
                        // cut and `rdb_decodes_compact_hash_listpack_rejects_odd_
                        // entry_count` caught it.
                        //
                        // `decode_value_spans` is the cheap way to keep it: it
                        // validates the structure and yields borrowed ranges,
                        // allocating one spans Vec instead of the ~81 owned
                        // Vec<u8> per key `decode_listpack` allocated. The spans
                        // are dropped here and re-derived by the apply side, which
                        // is still far cheaper than materialising every entry.
                        if cfg!(feature = "perf-ab-rdb-hash-owned") {
                            // Pre-lever arm: explode the blob into owned entries.
                            let decoded = listpack::decode_listpack(&listpack)
                                .map_err(|_| PersistError::InvalidFrame)?;
                            if !decoded.len().is_multiple_of(2) {
                                return Err(PersistError::InvalidFrame);
                            }
                            let mut fields = Vec::with_capacity(decoded.len() / 2);
                            let mut it = decoded.into_iter();
                            while let Some(field) = it.next() {
                                let value = it.next().ok_or(PersistError::InvalidFrame)?;
                                fields.push((field.into_bytes(), value.into_bytes()));
                            }
                            RdbValue::Hash(fields)
                        } else {
                            // (BlackThrush 2026-08-27) RETAIN THE ON-DISK STRING,
                            // one level below the blob aqkvk started carrying. The
                            // decompressed blob spared the per-field decode but left
                            // the save calling `rdb_encode_string` over it, and that
                            // IS `lzf_compress` -- 4,225,400 Ir/op, the largest frame
                            // in this arm. `hash_listpack_shape` is the same
                            // `decode_value_spans` + even-count acceptance this arm
                            // has always applied, and it also reports the pair count
                            // and longest entry so the store decides without
                            // decompressing.
                            //
                            // A payload with a REPEATED FIELD declines: RDB load's
                            // duplicate rule is last-wins, which a retained span index
                            // cannot express, so it takes the original path unchanged.
                            let shape = listpack::hash_listpack_shape(&listpack)
                                .map_err(|_| PersistError::InvalidFrame)?;
                            if shape.has_duplicate_field || shape.pair_count == 0 {
                                RdbValue::HashListpack(listpack)
                            } else {
                                RdbValue::HashListpackRetained {
                                    raw: data[raw_start..cursor].to_vec(),
                                    pair_count: shape.pair_count,
                                    max_entry_len: shape.max_entry_len,
                                }
                            }
                        }
                    }
                    RDB_TYPE_ZSET_LISTPACK => {
                        // Listpack of m1, score1, m2, score2, ... where each
                        // score is encoded as a decimal string (upstream
                        // calls listpackAppend with the textual score).
                        let raw_start = cursor;
                        let (listpack, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        // (BlackThrush 2026-08-27) RETAIN THE ON-DISK STRING.
                        //
                        // Redis writes a zset listpack back verbatim and never
                        // decodes it; fr decoded into `PackedZSet` and re-encoded,
                        // which on the 200-key reload arm is ~3.4M Ir/op with no
                        // counterpart on the redis side PLUS a 2,118,400 Ir/op
                        // `lzf_compress` the save then paid to reproduce bytes it
                        // had just thrown away (7dc624cea). Keeping the RAW string
                        // -- not the decompressed listpack -- means a reload that
                        // does not read the value skips the decompress, the decode,
                        // the rebuild, the re-encode AND the compressor.
                        //
                        // VALIDATION STAYS HERE, the same rule the hash listpack
                        // arm above states: carrying a blob past the decoder must
                        // not make the decoder accept payloads it used to reject.
                        // `zset_listpack_shape` is `decode_zset_listpack_pairs`'s
                        // acceptance exactly -- shared raw-entry core, same
                        // terminator/element-count/odd guards, same score parse --
                        // minus the per-member `Vec<u8>`.
                        //
                        // A payload with a REPEATED member is legal on the wire but
                        // cannot go through the store's unique-input bulk builder,
                        // so it takes the original decode path unchanged and is
                        // de-duplicated exactly as it is today.
                        let shape = listpack::zset_listpack_shape(&listpack)
                            .map_err(|_| PersistError::InvalidFrame)?;
                        if !shape.has_duplicate_member && shape.pair_count > 0 {
                            RdbValue::ZsetListpackRetained {
                                raw: data[raw_start..cursor].to_vec(),
                                pair_count: shape.pair_count,
                                max_member_len: shape.max_member_len,
                            }
                        } else {
                            // Decode straight to (member, score) pairs. Members
                            // materialize owned bytes; each score's f64 is read
                            // allocation-free via the shared raw-entry core —
                            // integer scores as `n as f64` (CrimsonHawk 788bbfd00's
                            // -24.7% shortcut: `n as f64` == `parse(decimal(n))`),
                            // string scores (1.5, inf, ...) by parsing a BORROWED
                            // slice rather than a decode_listpack-allocated `Vec<u8>`
                            // that was parsed then dropped. Byte-/bit-identical
                            // members and scores; structural validation and the odd
                            // element-count rejection mirror the old path exactly.
                            let members = listpack::decode_zset_listpack_pairs(&listpack)
                                .map_err(|_| PersistError::InvalidFrame)?;
                            RdbValue::SortedSet(members)
                        }
                    }
                    RDB_TYPE_LIST_QUICKLIST_2 => {
                        let body_start = cursor;
                        // node_count nodes, each: (container:length,
                        // listpack:string). Upstream's container is 1 for
                        // PLAIN nodes (raw string elements) and 2 for
                        // PACKED nodes (listpack-of-elements). We accept
                        // both; a PLAIN node carries exactly one element.
                        let (node_count, consumed) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        // (frankenredis-qj6jn) Collect the nodes as the payload SPELLS them
                        // -- container tag plus verbatim blob -- and decide the shape once,
                        // after the whole value has been read.
                        //
                        // Upstream's `rdbLoadObject` never decodes a PACKED node here: it
                        // validates the listpack and calls `quicklistAppendListpack(o->ptr,
                        // lp)`, installing the SAVED BLOB as the quicklist node. fr used to
                        // decode every entry into an owned `Vec<u8>` -- one heap allocation
                        // per list element -- and then hand those to `rpush_owned`, which
                        // rebuilt a container the payload already described. On a
                        // 200-element list that is 200 allocations and a full re-encode to
                        // reproduce what was already on disk.
                        //
                        // An all-PACKED payload is therefore returned VERBATIM as
                        // `ListQuicklist2Packed`; the store installs it through the same
                        // retained-span constructor `RESTORE` already uses, which is the
                        // one function upstream uses for both routes. Validate every packed
                        // node here, before returning it: standalone readers and startup
                        // recovery rely on this decoder, and runtime expiry filtering can
                        // skip a value before its store constructor validates any spans.
                        //
                        // A PLAIN node (container 1, upstream's oversized-element node) has
                        // no listpack to retain, so ANY plain node sends the whole value
                        // down the original element path unchanged.
                        let mut nodes: Vec<(usize, Vec<u8>)> =
                            Vec::with_capacity(node_count.min(RDB_COLLECTION_PRESIZE_CAP));
                        let mut all_packed = true;
                        for _ in 0..node_count {
                            let (container, consumed) = rdb_decode_length(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += consumed;
                            let (node_blob, consumed) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += consumed;
                            match container {
                                1 if !node_blob.is_empty() => all_packed = false,
                                2 => {
                                    listpack::validate_listpack(&node_blob)
                                        .map_err(|_| PersistError::InvalidFrame)?;
                                }
                                _ => return Err(PersistError::InvalidFrame),
                            }
                            nodes.push((container, node_blob));
                        }
                        if all_packed && !nodes.is_empty() {
                            // (BlackThrush 2026-08-27) RETAIN THE RECORD BODY too, one
                            // level below the decompressed nodes qj6jn started
                            // carrying. Those spared the per-element decode but left
                            // the save re-encoding and re-COMPRESSING every node.
                            // The nodes still ride along: the apply side needs them to
                            // compute the list's derived totals through the one builder
                            // allowed to compute them, and drops them after.
                            RdbValue::ListQuicklist2Retained {
                                raw: data[body_start..cursor].to_vec(),
                                nodes: nodes.into_iter().map(|(_, blob)| blob).collect(),
                            }
                        } else {
                            let mut items = Vec::with_capacity(nodes.len());
                            for (container, node_blob) in nodes {
                                if container == 1 {
                                    // PLAIN: the blob is the element itself.
                                    items.push(node_blob);
                                } else {
                                    // PACKED: the blob is a listpack. Move each
                                    // decoded entry's payload out with `into_bytes`
                                    // (the iterator yields owned entries) rather than
                                    // `to_bytes`, which cloned the string payload and
                                    // dropped the original — one wasted alloc+copy+free
                                    // per packed list element on the quicklist2 decode
                                    // path. Byte-identical.
                                    for entry in listpack::decode_listpack(&node_blob)
                                        .map_err(|_| PersistError::InvalidFrame)?
                                    {
                                        items.push(entry.into_bytes());
                                    }
                                }
                            }
                            RdbValue::List(items)
                        }
                    }
                    RDB_TYPE_LIST_ZIPLIST => {
                        // Legacy single-ziplist list (redis ≤ 6.2).
                        let (zl, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let items =
                            ziplist::decode_ziplist(&zl).ok_or(PersistError::InvalidFrame)?;
                        RdbValue::List(items)
                    }
                    RDB_TYPE_LIST_QUICKLIST => {
                        // Legacy quicklist: node_count plain ziplist nodes (no
                        // per-node container byte, unlike QUICKLIST_2).
                        let (node_count, consumed) =
                            rdb_decode_length(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let mut items =
                            Vec::with_capacity(node_count.min(RDB_COLLECTION_PRESIZE_CAP));
                        for _ in 0..node_count {
                            let (node_blob, consumed) = rdb_decode_string(&data[cursor..])
                                .ok_or(PersistError::InvalidFrame)?;
                            cursor += consumed;
                            items.extend(
                                ziplist::decode_ziplist(&node_blob)
                                    .ok_or(PersistError::InvalidFrame)?,
                            );
                        }
                        RdbValue::List(items)
                    }
                    RDB_TYPE_HASH_ZIPLIST => {
                        // Ziplist of f1, v1, f2, v2, ... pairs.
                        let (zl, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let entries =
                            ziplist::decode_ziplist(&zl).ok_or(PersistError::InvalidFrame)?;
                        if !entries.len().is_multiple_of(2) {
                            return Err(PersistError::InvalidFrame);
                        }
                        let fields = if MOVE_LEGACY_HASH_ZIPLIST_FIELDS {
                            let mut fields = Vec::with_capacity(entries.len() / 2);
                            let mut entries = entries.into_iter();
                            loop {
                                match (entries.next(), entries.next()) {
                                    (Some(field), Some(value)) => fields.push((field, value)),
                                    (None, None) => break,
                                    _ => return Err(PersistError::InvalidFrame),
                                }
                            }
                            fields
                        } else {
                            entries
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|pair| (pair[0].clone(), pair[1].clone()))
                                .collect()
                        };
                        RdbValue::Hash(fields)
                    }
                    RDB_TYPE_HASH_ZIPMAP => {
                        // Even-older zipmap small-hash encoding (redis ≤ 2.4).
                        let (zm, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let entries =
                            ziplist::decode_zipmap(&zm).ok_or(PersistError::InvalidFrame)?;
                        if !entries.len().is_multiple_of(2) {
                            return Err(PersistError::InvalidFrame);
                        }
                        let fields = entries
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| (pair[0].clone(), pair[1].clone()))
                            .collect();
                        RdbValue::Hash(fields)
                    }
                    RDB_TYPE_ZSET_ZIPLIST => {
                        // Ziplist of m1, score1, m2, score2, ... with the score
                        // as its decimal-string form.
                        let (zl, consumed) =
                            rdb_decode_string(&data[cursor..]).ok_or(PersistError::InvalidFrame)?;
                        cursor += consumed;
                        let entries =
                            ziplist::decode_ziplist(&zl).ok_or(PersistError::InvalidFrame)?;
                        if !entries.len().is_multiple_of(2) {
                            return Err(PersistError::InvalidFrame);
                        }
                        let mut members = Vec::with_capacity(entries.len() / 2);
                        for pair in entries.as_chunks::<2>().0 {
                            let score = std::str::from_utf8(&pair[1])
                                .ok()
                                .and_then(|s| s.parse::<f64>().ok())
                                .filter(|score| !score.is_nan())
                                .ok_or(PersistError::InvalidFrame)?;
                            members.push((pair[0].clone(), score));
                        }
                        RdbValue::SortedSet(members)
                    }
                    _ => return Err(PersistError::InvalidFrame),
                };

                entries.push(RdbEntry {
                    db: current_db,
                    key,
                    value,
                    expire_ms: pending_expire_ms.take(),
                });
            }
            _ => {
                // Unknown type — skip this entry (fail-closed for safety)
                return Err(PersistError::InvalidFrame);
            }
        }
    }

    if !saw_eof {
        return Err(PersistError::InvalidFrame);
    }

    Ok(RdbDecodeResult {
        entries,
        aux,
        consumed: cursor,
        functions,
    })
}

/// Decode an RDB file into entries. Returns entries and auxiliary metadata.
pub fn decode_rdb(data: &[u8]) -> Result<(Vec<RdbEntry>, BTreeMap<String, String>), PersistError> {
    let decoded = decode_rdb_prefix(data)?;
    if decoded.consumed != data.len() {
        return Err(PersistError::InvalidFrame);
    }

    Ok((decoded.entries, decoded.aux))
}

/// Write an RDB snapshot to a file. Uses atomic rename for crash safety.
pub fn write_rdb_file(
    path: &Path,
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
) -> Result<(), PersistError> {
    let bytes = encode_rdb(entries, aux);
    write_rdb_bytes(path, &bytes)
}

/// Like [`write_rdb_file`] but also persists FUNCTION library payloads as
/// `RDB_OPCODE_FUNCTION2` records, so libraries survive a save/load cycle
/// (restart, DEBUG RELOAD, replication snapshot). (frankenredis-c0u9q)
pub fn write_rdb_file_with_functions(
    path: &Path,
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
) -> Result<(), PersistError> {
    let bytes = encode_rdb_with_functions(entries, aux, functions);
    write_rdb_bytes(path, &bytes)
}

/// Like [`write_rdb_file`] but generates RFC 6330 RaptorQ durability sidecars
/// (`.envelope.json` and `.symbols`) alongside the RDB file (spec §9/§19).
pub fn write_rdb_file_with_sidecar(
    path: &Path,
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    now_unix_ms: u64,
) -> Result<(), PersistError> {
    let bytes = encode_rdb(entries, aux);
    write_rdb_bytes_with_sidecar(path, &bytes, now_unix_ms)
}

/// Like [`write_rdb_file_with_functions`] but generates RFC 6330 RaptorQ durability sidecars
/// (`.envelope.json` and `.symbols`) alongside the RDB file (spec §9/§19).
pub fn write_rdb_file_with_functions_and_sidecar(
    path: &Path,
    entries: &[RdbEntry],
    aux: &[(&str, &str)],
    functions: &[&[u8]],
    now_unix_ms: u64,
) -> Result<(), PersistError> {
    let bytes = encode_rdb_with_functions(entries, aux, functions);
    write_rdb_bytes_with_sidecar(path, &bytes, now_unix_ms)
}

/// Durably write already-encoded RDB `bytes` to `path` (temp file + rename +
/// parent fsync). Lets callers that pre-encode the snapshot — e.g. via the
/// borrowed string-only fast path — reuse the atomic-write machinery without
/// going back through an owned `RdbEntry` list.
///
/// If generation metadata exists for `path`, durably revoke its recovery
/// authority before publishing the replacement. Failure to revoke it aborts
/// the save without replacing the primary. Prior forensic files are retained.
pub fn write_rdb_bytes(path: &Path, bytes: &[u8]) -> Result<(), PersistError> {
    write_rdb_bytes_atomically(path, bytes)
}

/// Durably write already-encoded RDB bytes to `path` and generate authenticated,
/// generation-bound RFC 6330 RaptorQ sidecars (`.generation.json`, `.envelope.json`,
/// and `.symbols`). Sidecar I/O is best-effort after the primary file is durably
/// committed; an auxiliary write failure must not turn a successful save into an error.
/// Existing recovery authority is revoked before the primary is replaced, so
/// an interrupted or failed auxiliary update cannot resurrect an older snapshot.
///
/// Default startup readers fail closed without replacing primary files. Explicit
/// [`startup_recovery`] preflights verify protected generations before loading;
/// [`recover_rdb_file_in_place_verified`] performs an operator-requested offline
/// repair. Both preserve the original primary and publish a durable receipt.
pub fn write_rdb_bytes_with_sidecar(
    path: &Path,
    bytes: &[u8],
    now_unix_ms: u64,
) -> Result<(), PersistError> {
    write_rdb_bytes_atomically(path, bytes)?;
    write_sidecar_best_effort(path, bytes, now_unix_ms);
    Ok(())
}

/// Explicitly repair a corrupted RDB file in place ONLY when its RaptorQ sidecar
/// authenticates against `<path>.generation.json` and the staged replacement
/// decodes as a complete RDB. A successful repair preserves the old primary
/// and writes an auditable proof.
pub fn recover_rdb_file_in_place_verified(
    path: &Path,
    now_unix_ms: u64,
) -> Result<fr_fec::InPlaceRecoveryProof, String> {
    fr_fec::recover_sidecar_in_place_with_validation(path, None, now_unix_ms, |candidate| {
        let data = Persistence
            .read(candidate)
            .map_err(|err| format!("read staged RDB {}: {err}", candidate.display()))?;
        decode_rdb(&data).map(|_| ()).map_err(|err| {
            format!(
                "staged RDB {} failed decode verification: {err:?}",
                candidate.display()
            )
        })
    })
}

/// Explicitly repair a corrupted AOF artifact in place ONLY when its RaptorQ
/// sidecar authenticates against `<path>.generation.json` and the staged bytes
/// pass the corresponding format and transaction-integrity checks. Supported
/// targets are `.manifest`, `.base.rdb`, and `.aof` files; incremental AOFs
/// cannot contain an RDB preamble. No truncated frames or unfinished MULTI
/// transactions are accepted, and validation precedes backup or replacement.
///
/// Manifest references are not loaded here, so a damaged manifest and base can
/// be repaired independently. Command execution semantics remain the runtime's
/// responsibility when the repaired generation is subsequently replayed.
pub fn recover_aof_artifact_in_place_verified(
    path: &Path,
    now_unix_ms: u64,
) -> Result<fr_fec::InPlaceRecoveryProof, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("unsupported AOF recovery target: {}", path.display()))?;
    let manifest = name.ends_with(".manifest");
    if !manifest && !name.ends_with(".base.rdb") && !name.ends_with(".aof") {
        return Err(format!(
            "unsupported AOF recovery target: {}",
            path.display()
        ));
    }
    let allow_rdb_preamble = !name.ends_with(".incr.aof");
    fr_fec::recover_sidecar_in_place_with_validation(path, None, now_unix_ms, |candidate| {
        let data = Persistence
            .read(candidate)
            .map_err(|err| format!("read staged AOF {}: {err}", candidate.display()))?;
        let validation = if manifest {
            std::str::from_utf8(&data)
                .map_err(|_| PersistError::InvalidFrame)
                .and_then(parse_aof_manifest)
                .map(|_| ())
        } else {
            // Base files, including migrated legacy AOFs, detect their format
            // by content just as read_aof_manifest_dir does. Never trim a
            // purportedly complete, authenticated replacement into validity.
            decode_aof_for_recovery(&data, false, allow_rdb_preamble).map(|_| ())
        };
        validation.map_err(|err| {
            format!(
                "staged AOF {} failed decode verification: {err:?}",
                candidate.display()
            )
        })
    })
}

fn write_sidecar_best_effort(path: &Path, bytes: &[u8], now_unix_ms: u64) {
    write_sidecar_with_overhead_best_effort(
        path,
        bytes,
        fr_fec::DEFAULT_REPAIR_OVERHEAD_RATIO,
        now_unix_ms,
    );
}

fn write_sidecar_with_overhead_best_effort(
    path: &Path,
    bytes: &[u8],
    overhead_ratio: f64,
    now_unix_ms: u64,
) {
    if !bytes.is_empty() {
        let symbol_size = 512_u16;
        let k = bytes.len().div_ceil(symbol_size as usize);
        let repair_symbols = fr_fec::repair_symbol_count_for_overhead(k, overhead_ratio, 8, 128);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(auth_key) = fr_fec::load_or_create_generation_auth_key(parent) {
            let _ = fr_fec::write_generation_bound_sidecar(
                path,
                "state",
                repair_symbols,
                symbol_size,
                None,
                &auth_key,
                now_unix_ms,
            );
        }
    }
}

fn invalidate_recovery_generation_before_publish(
    path: &Path,
    bytes: &[u8],
    generation_guard: &fr_fec::ArtifactGenerationGuard,
) -> Result<(), PersistError> {
    invalidate_recovery_generation_before_mutation(path, generation_guard, || {
        Ok((bytes.len() as u64, fr_fec::sha256_hex(bytes)))
    })
}

fn invalidate_recovery_generation_before_mutation(
    path: &Path,
    generation_guard: &fr_fec::ArtifactGenerationGuard,
    primary_identity: impl FnOnce() -> std::io::Result<(u64, String)>,
) -> Result<(), PersistError> {
    // Only an authenticated generation record can authorize in-place recovery.
    // Unversioned sidecars need no key provisioning and must not make an
    // otherwise valid first save fail. Do not hide metadata I/O errors behind
    // Path::exists(): failure to inspect existing authority is not its absence.
    match std::fs::symlink_metadata(fr_fec::generation_path(path)) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let (primary_len, primary_sha256) = primary_identity()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let invalidate = || {
        let auth_key = fr_fec::load_existing_generation_auth_key(parent)?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        generation_guard
            .commit_primary_generation(&primary_sha256, primary_len, false, &auth_key, now_ms)
            .map(|_| ())
    };
    invalidate().map_err(|error: String| {
        PersistError::Io(std::io::Error::other(format!(
            "invalidate recovery generation before replacing {}: {error}",
            path.display()
        )))
    })
}

/// Durably write bytes to `path` via a temp file + rename, WITHOUT syncing the parent directory.
fn write_file_atomically_without_dir_sync(path: &Path, encoded: &[u8]) -> Result<(), PersistError> {
    write_file_atomically_with(
        path,
        encoded,
        |file| {
            file.write_all(encoded)?;
            file.sync_all()
        },
        |staged, destination| std::fs::rename(staged, destination),
    )
}

/// Stage a complete, synced replacement before publishing it. Failed staging
/// files are retained; neither the committed file nor an existing sibling may
/// be truncated while preparing a replacement.
fn write_file_atomically_with(
    path: &Path,
    encoded: &[u8],
    write_and_sync: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), PersistError> {
    static NEXT_TEMP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let (tmp_path, mut file) = create_atomic_write_temp(path, &NEXT_TEMP_ID)?;
    write_and_sync(&mut file)?;
    Persistence.inspect(&file);
    drop(file);
    // The lock lives on a stable sibling, not the replaceable primary inode.
    // Recovery and sidecar writers take the same lock, so none can authenticate
    // the old generation and then overwrite this publication after its rename.
    // Acquire only after staging: expensive encoding/I/O does not hold the lock,
    // and failed staging leaves the previous recovery authority untouched.
    let generation_guard = fr_fec::ArtifactGenerationGuard::acquire(path)
        .map_err(|error| PersistError::Io(std::io::Error::other(error)))?;
    // Stage and sync first so a failed write keeps the old generation usable.
    // Revocation must itself be durable BEFORE the rename: doing it afterward,
    // even best-effort, leaves a crash window in which old sidecars can replace
    // a newer committed primary. Failure after this barrier conservatively
    // disables recovery rather than making stale data authoritative again.
    invalidate_recovery_generation_before_publish(path, encoded, &generation_guard)?;
    publish(&tmp_path, path)?;
    Ok(())
}

fn create_atomic_write_temp(
    path: &Path,
    next_id: &std::sync::atomic::AtomicU64,
) -> Result<(PathBuf, std::fs::File), PersistError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for _ in 0..128 {
        let id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // A short name independent of the destination also supports targets
        // whose basename already occupies the filesystem's name-length limit.
        let tmp_path = parent.join(format!(
            ".frankenredis-write-{}-{id}.tmp",
            std::process::id()
        ));
        if tmp_path.file_name() == path.file_name() {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(PersistError::Io(error)),
        }
    }
    Err(PersistError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create an unused persistence staging file",
    )))
}

/// Explicit memory and I/O budgets governing the fork-free bounded snapshot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotBudget {
    /// Maximum live temporary memory (immutable cut + streaming staging buffers) in bytes.
    pub memory_budget_bytes: usize,
    /// Maximum streaming staging-buffer size before flushing to the temp file.
    pub io_chunk_bytes: usize,
    /// Maximum encoded bytes emitted per cooperative event-loop step.
    pub io_budget_bytes_per_step: usize,
    /// Maximum keyspace entries processed per cooperative event-loop step.
    pub max_entries_per_step: usize,
}

impl Default for SnapshotBudget {
    fn default() -> Self {
        Self {
            memory_budget_bytes: 64 * 1024 * 1024,
            io_chunk_bytes: 64 * 1024,
            io_budget_bytes_per_step: 256 * 1024,
            max_entries_per_step: 256,
        }
    }
}

impl SnapshotBudget {
    #[must_use]
    pub fn normalized(self) -> Self {
        let memory_budget_bytes = self.memory_budget_bytes.max(1);
        let io_chunk_bytes = self.io_chunk_bytes.max(1).min(memory_budget_bytes);
        Self {
            memory_budget_bytes,
            io_chunk_bytes,
            io_budget_bytes_per_step: self.io_budget_bytes_per_step.max(1),
            max_entries_per_step: self.max_entries_per_step.max(1),
        }
    }
}

/// Deterministic fault-injection hooks for verifying bounded snapshot failure paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SnapshotFault {
    #[default]
    None,
    /// Fail with [`SnapshotError::MemoryBudgetExceeded`] once temporary usage reaches this threshold.
    FailMemoryBudgetAfterBytes(usize),
    /// Fail during temp-file chunk write once total bytes written would exceed this threshold.
    FailWriteAfterBytes(u64),
    /// Simulate an interrupted `sync_all()` on the staged snapshot before publication.
    FailSync,
    /// Simulate an atomic `rename`/parent-dir sync publication failure.
    FailPublish,
}

/// Explicit failure modes of the bounded fork-free snapshot path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    MemoryBudgetExceeded {
        requested_bytes: usize,
        live_bytes: usize,
        budget_bytes: usize,
    },
    Cancelled,
    DeadlineExceeded,
    SyncFailed(String),
    PublishFailed(String),
    Io(String),
    UnsupportedStrategy(String),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MemoryBudgetExceeded {
                requested_bytes,
                live_bytes,
                budget_bytes,
            } => write!(
                f,
                "snapshot memory budget exceeded (requested={requested_bytes}, live={live_bytes}, budget={budget_bytes})"
            ),
            Self::Cancelled => write!(f, "snapshot cancelled"),
            Self::DeadlineExceeded => write!(f, "snapshot deadline exceeded"),
            Self::SyncFailed(msg) => write!(f, "snapshot sync failed: {msg}"),
            Self::PublishFailed(msg) => write!(f, "snapshot publish failed: {msg}"),
            Self::Io(msg) => write!(f, "snapshot I/O error: {msg}"),
            Self::UnsupportedStrategy(msg) => write!(f, "unsupported snapshot strategy: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// Live and cumulative resource accounting for a bounded fork-free snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapshotResourceAccounting {
    pub cut_entries_total: usize,
    pub cut_entries_encoded: usize,
    pub cut_bytes_initial: usize,
    pub live_cut_bytes: usize,
    pub live_buffer_bytes: usize,
    pub peak_memory_bytes: usize,
    pub bytes_written: u64,
    pub io_flushes: u64,
    pub steps_executed: u64,
    pub temp_files_created: u64,
    pub temp_files_published: u64,
    pub temp_files_cleaned: u64,
    pub live_temp_files: u64,
    pub sync_completed: bool,
    pub published: bool,
}

impl SnapshotResourceAccounting {
    #[must_use]
    pub const fn total_live_bytes(&self) -> usize {
        self.live_cut_bytes.saturating_add(self.live_buffer_bytes)
    }

    pub fn update_peak(&mut self) {
        let live = self.total_live_bytes();
        if live > self.peak_memory_bytes {
            self.peak_memory_bytes = live;
        }
    }
}

/// Streaming atomic staging file for the bounded snapshot path.
///
/// Writes chunks incrementally with running CRC-64 and SHA-256 digests, never
/// truncating the live target file. On cancellation, I/O error, sync failure,
/// publish failure, or drop before publication, the staging file is unlinked
/// so zero temporary files leak and the last good snapshot remains untouched.
pub struct BoundedStagedFile {
    tmp_path: PathBuf,
    file: Option<std::fs::File>,
    crc: Crc64Hasher,
    sha256: fr_fec::StreamingSha256,
    bytes_written: u64,
    io_flushes: u64,
    fault: SnapshotFault,
    sync_completed: bool,
    published: bool,
    cleaned_up: bool,
}

impl std::fmt::Debug for BoundedStagedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedStagedFile")
            .field("tmp_path", &self.tmp_path)
            .field("bytes_written", &self.bytes_written)
            .field("io_flushes", &self.io_flushes)
            .field("sync_completed", &self.sync_completed)
            .field("published", &self.published)
            .field("cleaned_up", &self.cleaned_up)
            .finish()
    }
}

impl BoundedStagedFile {
    pub fn create(target_path: &Path, fault: SnapshotFault) -> Result<Self, SnapshotError> {
        static NEXT_SNAP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let parent = target_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|err| SnapshotError::Io(err.to_string()))?;

        for _ in 0..128 {
            let id = NEXT_SNAP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_path = parent.join(format!(
                ".frankenredis-snap-{}-{id}.tmp",
                std::process::id()
            ));
            if tmp_path.file_name() == target_path.file_name() {
                continue;
            }
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
            {
                Ok(file) => {
                    return Ok(Self {
                        tmp_path,
                        file: Some(file),
                        crc: Crc64Hasher::new(),
                        sha256: fr_fec::StreamingSha256::new(),
                        bytes_written: 0,
                        io_flushes: 0,
                        fault,
                        sync_completed: false,
                        published: false,
                        cleaned_up: false,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(SnapshotError::Io(err.to_string())),
            }
        }
        Err(SnapshotError::Io(
            "could not create an unused bounded snapshot staging file".to_string(),
        ))
    }

    #[must_use]
    pub fn tmp_path(&self) -> &Path {
        &self.tmp_path
    }

    #[must_use]
    pub const fn current_crc(&self) -> u64 {
        self.crc.finalize()
    }

    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    #[must_use]
    pub const fn io_flushes(&self) -> u64 {
        self.io_flushes
    }

    #[must_use]
    pub const fn sync_completed(&self) -> bool {
        self.sync_completed
    }

    #[must_use]
    pub const fn published(&self) -> bool {
        self.published
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), SnapshotError> {
        if data.is_empty() {
            return Ok(());
        }
        let next_total = self.bytes_written.saturating_add(data.len() as u64);
        if let SnapshotFault::FailWriteAfterBytes(limit) = self.fault
            && next_total > limit
        {
            self.abort_cleanup();
            return Err(SnapshotError::Io(format!(
                "injected write failure after {limit} bytes"
            )));
        }
        let Some(file) = self.file.as_mut() else {
            return Err(SnapshotError::Io(
                "bounded staging file is already closed".to_string(),
            ));
        };
        if let Err(err) = file.write_all(data) {
            self.abort_cleanup();
            return Err(SnapshotError::Io(err.to_string()));
        }
        self.crc.update(data);
        self.sha256.update(data);
        self.bytes_written = next_total;
        self.io_flushes = self.io_flushes.saturating_add(1);
        Ok(())
    }

    /// Sync the staged file, revoke any prior generation guard using the
    /// streaming SHA-256 digest, atomically rename into `target_path`, and
    /// fsync the parent directory. Any failure cleans up the staging file and
    /// preserves the previous `target_path` untouched.
    pub fn finalize_and_publish(
        &mut self,
        target_path: &Path,
        with_sidecar: bool,
        now_unix_ms: u64,
        mut before_publish_check: impl FnMut() -> Result<(), SnapshotError>,
    ) -> Result<(), SnapshotError> {
        if let Err(err) = before_publish_check() {
            self.abort_cleanup();
            return Err(err);
        }
        if matches!(self.fault, SnapshotFault::FailSync) {
            self.abort_cleanup();
            return Err(SnapshotError::SyncFailed(
                "injected interrupted sync".to_string(),
            ));
        }
        let Some(file) = self.file.take() else {
            self.abort_cleanup();
            return Err(SnapshotError::Io(
                "bounded staging file is already closed".to_string(),
            ));
        };
        if let Err(err) = file.sync_all() {
            drop(file);
            self.abort_cleanup();
            return Err(SnapshotError::SyncFailed(err.to_string()));
        }
        Persistence.inspect(&file);
        drop(file);
        self.sync_completed = true;

        if let Err(err) = before_publish_check() {
            self.abort_cleanup();
            return Err(err);
        }

        let sha256_hex = self.sha256.clone().finalize_hex();
        let bytes_written = self.bytes_written;
        let generation_guard = match fr_fec::ArtifactGenerationGuard::acquire(target_path) {
            Ok(guard) => guard,
            Err(err) => {
                self.abort_cleanup();
                return Err(SnapshotError::PublishFailed(err));
            }
        };
        if let Err(err) =
            invalidate_recovery_generation_before_mutation(target_path, &generation_guard, || {
                Ok((bytes_written, sha256_hex))
            })
        {
            self.abort_cleanup();
            return Err(SnapshotError::PublishFailed(format!("{err:?}")));
        }

        if matches!(self.fault, SnapshotFault::FailPublish) {
            self.abort_cleanup();
            return Err(SnapshotError::PublishFailed(
                "injected publication failure".to_string(),
            ));
        }
        if let Err(err) = std::fs::rename(&self.tmp_path, target_path) {
            self.abort_cleanup();
            return Err(SnapshotError::PublishFailed(err.to_string()));
        }
        if let Err(err) = sync_parent_dir(target_path) {
            // The rename already moved `tmp_path` to `target_path`, so do not
            // unlink `tmp_path`, but still report the durability failure.
            self.cleaned_up = true;
            return Err(SnapshotError::PublishFailed(err.to_string()));
        }
        self.published = true;
        drop(generation_guard);

        if with_sidecar && let Ok(len) = usize::try_from(bytes_written) {
            write_sidecar_for_len_best_effort(
                target_path,
                len,
                fr_fec::DEFAULT_REPAIR_OVERHEAD_RATIO,
                now_unix_ms,
            );
        }
        Ok(())
    }

    /// Close and unlink the unpublished staging file. Idempotent; returns
    /// `true` if this call performed cleanup of a live staging file.
    pub fn abort_cleanup(&mut self) -> bool {
        self.file = None;
        if self.published || self.cleaned_up {
            return false;
        }
        self.cleaned_up = true;
        let _ = std::fs::remove_file(&self.tmp_path);
        true
    }
}

impl Drop for BoundedStagedFile {
    fn drop(&mut self) {
        let _ = self.abort_cleanup();
    }
}

fn write_sidecar_for_len_best_effort(
    path: &Path,
    len: usize,
    overhead_ratio: f64,
    now_unix_ms: u64,
) {
    if len == 0 {
        return;
    }
    let symbol_size = 512_u16;
    let k = len.div_ceil(symbol_size as usize);
    let repair_symbols = fr_fec::repair_symbol_count_for_overhead(k, overhead_ratio, 8, 128);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(auth_key) = fr_fec::load_or_create_generation_auth_key(parent) {
        let _ = fr_fec::write_generation_bound_sidecar(
            path,
            "state",
            repair_symbols,
            symbol_size,
            None,
            &auth_key,
            now_unix_ms,
        );
    }
}

/// Durably write RDB bytes to `path` via a temp file + rename + parent fsync.
fn write_rdb_bytes_atomically(path: &Path, encoded: &[u8]) -> Result<(), PersistError> {
    write_file_atomically_with(
        path,
        encoded,
        |file| {
            file.write_all(encoded)?;
            file.sync_all()
        },
        |staged, destination| {
            std::fs::rename(staged, destination)?;
            // Keep generation serialization through the durability barrier.
            sync_parent_dir(destination)
        },
    )
}

/// Read and decode an RDB file. Returns entries and auxiliary metadata.
pub fn read_rdb_file(
    path: &Path,
) -> Result<(Vec<RdbEntry>, BTreeMap<String, String>), PersistError> {
    let (entries, aux, _) = read_rdb_file_with_functions(path)?;
    Ok((entries, aux))
}

/// Like [`read_rdb_file`] but also returns the `FUNCTION2` library payloads
/// captured from the dump, so the caller can re-register them into the function
/// engine. A missing file yields empty collections. (frankenredis-tm139)
///
/// Existing snapshots must pass their own format and checksum validation.
/// Unversioned FEC sidecars are never used to replace primary bytes: a stale
/// sidecar is indistinguishable from damage to a newer snapshot, so automatic
/// recovery could silently roll back committed data. Corrupt, truncated, or
/// unsupported snapshots fail without modifying the primary or its sidecars.
#[allow(clippy::type_complexity)]
pub fn read_rdb_file_with_functions(
    path: &Path,
) -> Result<(Vec<RdbEntry>, BTreeMap<String, String>, Vec<Vec<u8>>), PersistError> {
    match Persistence.read(path) {
        Ok(data) => {
            let decoded = decode_rdb_prefix(&data)?;
            if decoded.consumed != data.len() {
                return Err(PersistError::InvalidFrame);
            }
            Ok((decoded.entries, decoded.aux, decoded.functions))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok((Vec::new(), BTreeMap::new(), Vec::new()))
        }
        Err(e) => Err(PersistError::Io(e)),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn manifest_rejects_duplicate_active_replay_files_and_unsafe_basenames() {
        let duplicate_incrementals =
            "file appendonly.1.incr.aof seq 1 type i\nfile appendonly.1.incr.aof seq 2 type i\n";
        assert_eq!(
            parse_aof_manifest(duplicate_incrementals),
            Err(PersistError::ManifestParseViolation {
                line: 2,
                reason: "duplicate replay file",
            })
        );
        let duplicate_base = "file appendonly.aof seq 1 type b\nfile appendonly.aof seq 2 type i\n";
        assert_eq!(
            parse_aof_manifest(duplicate_base),
            Err(PersistError::ManifestParseViolation {
                line: 2,
                reason: "duplicate replay file",
            })
        );
        // Superseded history is never replayed, so reusing its filename
        // does not cause duplicate execution.
        assert!(
            parse_aof_manifest("file old.aof seq 1 type h\nfile old.aof seq 2 type i\n").is_ok()
        );
        for name in [
            ".",
            "..",
            "bad\0name",
            "bad\tname",
            "dir\\file",
            "../escape",
            "dir/file",
        ] {
            assert!(!crate::is_aof_manifest_basename(name), "{name:?}");
        }
    }

    fn bound_aof_truncation_fixture(name: &str) -> (std::path::PathBuf, Vec<u8>, usize) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fr-persist-truncation-{name}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("create recovery fixture directory");
        let path = dir.join("appendonly.aof");
        let mut bytes = crate::encode_aof_stream(&[crate::AofRecord {
            argv: vec![b"SET".to_vec(), b"key".to_vec(), b"one".to_vec()],
        }]);
        let valid_length = bytes.len();
        bytes.extend_from_slice(b"*3\r\n$3\r\nSET\r\n$4\r\nnext\r\n$3\r\nne");
        std::fs::write(&path, &bytes).expect("write incomplete AOF");
        (path, bytes, valid_length)
    }

    #[test]
    fn aof_truncation_accepts_the_exact_validated_source() {
        let (path, bytes, valid_length) = bound_aof_truncation_fixture("unchanged");
        let (replay, plan) = crate::read_aof_file_for_replay(&path, true).expect("stage recovery");
        assert_eq!(replay.records.len(), 1);
        let plan = plan.expect("incomplete tail requires truncation");
        assert_eq!(plan.valid_length, valid_length as u64);
        assert_eq!(std::fs::read(&path).expect("read staged source"), bytes);

        plan.apply_truncation().expect("truncate validated source");

        assert_eq!(
            std::fs::read(&path).expect("read recovered prefix"),
            bytes[..valid_length]
        );
        crate::read_aof_file_for_replay(&path, false).expect("recovered AOF is complete");
    }

    #[test]
    fn aof_tail_truncation_serializes_recovery_and_revokes_discarded_bytes() {
        let (path, bytes, valid_length) = bound_aof_truncation_fixture("generation-bound");
        let dir = path.parent().unwrap();
        let auth_key = fr_fec::load_or_create_generation_auth_key(dir).unwrap();
        fr_fec::write_generation_bound_sidecar(&path, "state", 8, 512, None, &auth_key, 1)
            .expect("authenticate the original torn AOF");
        let plan = crate::read_aof_file_for_replay(&path, true)
            .expect("stage tail repair")
            .1
            .expect("incomplete tail needs truncation");

        let recovery_guard = fr_fec::ArtifactGenerationGuard::acquire(&path).unwrap();
        let error = plan
            .apply_truncation()
            .expect_err("repair is already active");
        assert!(format!("{error:?}").contains("artifact generation is busy"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        drop(recovery_guard);

        plan.apply_truncation()
            .expect("truncate after the guard is released");
        assert_eq!(std::fs::read(&path).unwrap(), bytes[..valid_length]);
        let generation = fr_fec::read_generation_record(&path).unwrap();
        assert!(!generation.fec_enabled);
        assert_eq!(generation.primary_len, valid_length as u64);
        assert_eq!(
            generation.primary_sha256,
            fr_fec::sha256_hex(&bytes[..valid_length])
        );
        fr_fec::recover_sidecar_in_place(&path, Some(&auth_key), 2)
            .expect_err("FEC repair must not restore the discarded tail");
        assert_eq!(std::fs::read(&path).unwrap(), bytes[..valid_length]);
        crate::read_aof_file_for_replay(&path, false).expect("repaired stream loads cleanly");
    }

    #[test]
    fn aof_truncation_rejects_same_length_rewrites_of_prefix_or_tail() {
        for change_tail in [false, true] {
            let name = if change_tail {
                "changed-tail"
            } else {
                "changed-prefix"
            };
            let (path, bytes, valid_length) = bound_aof_truncation_fixture(name);
            let plan = crate::read_aof_file_for_replay(&path, true)
                .expect("stage recovery")
                .1
                .expect("incomplete tail requires truncation");
            let mut changed = bytes.clone();
            if change_tail {
                *changed.last_mut().expect("nonempty AOF") = b'w';
            } else {
                assert_eq!(&changed[valid_length - 5..valid_length - 2], b"one");
                changed[valid_length - 5..valid_length - 2].copy_from_slice(b"two");
            }
            assert_eq!(changed.len(), bytes.len());
            std::fs::write(&path, &changed).expect("rewrite same-length source");

            assert!(plan.apply_truncation().is_err());

            assert_eq!(std::fs::read(&path).expect("read rejected source"), changed);
        }
    }

    #[test]
    fn aof_truncation_rejects_same_length_path_replacement() {
        let (path, bytes, valid_length) = bound_aof_truncation_fixture("replaced");
        let plan = crate::read_aof_file_for_replay(&path, true)
            .expect("stage recovery")
            .1
            .expect("incomplete tail requires truncation");
        let saved = path.with_extension("validated");
        std::fs::rename(&path, &saved).expect("retain original generation");
        let mut replacement = bytes.clone();
        replacement[valid_length - 5..valid_length - 2].copy_from_slice(b"two");
        std::fs::write(&path, &replacement).expect("publish replacement generation");
        assert_eq!(replacement.len(), bytes.len());

        assert!(plan.apply_truncation().is_err());

        assert_eq!(std::fs::read(&path).expect("read replacement"), replacement);
        assert_eq!(
            std::fs::read(&saved).expect("read original generation"),
            bytes
        );
    }

    #[test]
    fn aof_truncation_rejects_length_changes_without_modifying_source() {
        for append in [false, true] {
            let name = if append { "appended" } else { "shortened" };
            let (path, bytes, _) = bound_aof_truncation_fixture(name);
            let plan = crate::read_aof_file_for_replay(&path, true)
                .expect("stage recovery")
                .1
                .expect("incomplete tail requires truncation");
            let mut changed = bytes;
            if append {
                changed.push(b'w');
            } else {
                changed.pop().expect("nonempty AOF");
            }
            std::fs::write(&path, &changed).expect("change source length");

            assert!(plan.apply_truncation().is_err());

            assert_eq!(std::fs::read(&path).expect("read rejected source"), changed);
        }
    }

    #[test]
    fn rdb_encode_presorted_and_unsorted_entries_produce_identical_bytes() {
        use crate::{RdbEntry, RdbValue, decode_rdb, encode_rdb};

        let sorted = vec![
            RdbEntry {
                db: 0,
                key: b"a".to_vec(),
                value: RdbValue::String(b"val_a".to_vec()),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"b".to_vec(),
                value: RdbValue::List(vec![b"i1".to_vec(), b"i2".to_vec()]),
                expire_ms: Some(12345),
            },
            RdbEntry {
                db: 0,
                key: b"c".to_vec(),
                value: RdbValue::Hash(vec![(b"f1".to_vec(), b"v1".to_vec())]),
                expire_ms: None,
            },
            RdbEntry {
                db: 1,
                key: b"d".to_vec(),
                value: RdbValue::Set(vec![b"m1".to_vec(), b"m2".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 1,
                key: b"e".to_vec(),
                value: RdbValue::SortedSet(vec![(b"z1".to_vec(), 1.5)]),
                expire_ms: None,
            },
        ];

        let unsorted = vec![
            sorted[4].clone(),
            sorted[1].clone(),
            sorted[0].clone(),
            sorted[3].clone(),
            sorted[2].clone(),
        ];

        let aux = [("redis-ver", "7.2.4"), ("frankenredis", "true")];
        let bytes_sorted = encode_rdb(&sorted, &aux);
        let bytes_unsorted = encode_rdb(&unsorted, &aux);

        assert_eq!(bytes_sorted, bytes_unsorted);

        let decoded = decode_rdb(&bytes_sorted).expect("decode should succeed");
        assert_eq!(decoded.0.len(), 5);
    }

    /// (frankenredis-qj6jn) `decimal_i64_into` writes where the caller wants the bytes; the
    /// tuple-returning `decimal_i64_scratch` is now a thin wrapper over it. Both must agree with
    /// each other AND with `to_string`, and the in-place form must leave the bytes BEFORE `start`
    /// untouched — a caller that keeps the buffer (as `ListpackIntegerBytes` does) would
    /// otherwise carry whatever was there into its derived `PartialEq`.
    #[test]
    fn decimal_i64_into_matches_the_tuple_form_and_leaves_the_prefix_alone_qj6jn() {
        let mut values: Vec<i64> = vec![0, 1, -1, i64::MIN, i64::MAX, i64::MIN + 1, i64::MAX - 1];
        for p in 0..19u32 {
            let base = 10i64.saturating_pow(p);
            values.extend([base - 1, base, base + 1, -base, -(base - 1)]);
        }
        values.extend(-3000i64..3000);
        for v in values {
            let (tuple_buf, tuple_start) = super::decimal_i64_scratch(v);
            let mut buf = [0u8; 20];
            let start = super::decimal_i64_into(&mut buf, v);
            assert_eq!(start, tuple_start, "start index diverged for {v}");
            assert_eq!(buf, tuple_buf, "buffer diverged for {v}");
            assert_eq!(
                &buf[start..],
                v.to_string().as_bytes(),
                "not canonical for {v}"
            );
            assert!(
                buf[..start].iter().all(|b| *b == 0),
                "prefix was disturbed for {v}"
            );
        }
    }

    /// (frankenredis-qj6jn) `lzf_match_tail_len::<true>` routes long tails through
    /// AVX2 behind a scalar 128-byte probe. It must return EXACTLY what the scalar
    /// path returns, at every tail length — a compressor whose match lengths differ
    /// by one byte emits different output, so this is a correctness invariant, not a
    /// tuning question.
    ///
    /// The lengths are chosen around the places the implementation can break:
    /// 0 (empty), 1, 127 (one short of the probe), 128 (exactly the probe — the
    /// boundary where the old and new code diverge in PATH but must agree in
    /// RESULT), 129 (one past), and lengths well beyond so the AVX2 remainder is
    /// non-trivial. Each is tested with the divergence at the very start, in the
    /// middle, and absent entirely (full match), because a probe that mishandles
    /// "no divergence at all" returns the wrong total.
    #[test]
    fn lzf_match_tail_len_simd_matches_scalar_on_every_tail_length() {
        let sizes = [
            0usize, 1, 2, 63, 64, 126, 127, 128, 129, 130, 191, 256, 257, 1024,
        ];
        let mut checked = 0usize;
        let mut simd_eligible = 0usize;
        for &n in &sizes {
            // Build two equal buffers, then diverge at a chosen offset (or not at all).
            let mut diverge_at: Vec<Option<usize>> = vec![None];
            for d in [0usize, 1, 63, 127, 128, 129, 200] {
                if d < n {
                    diverge_at.push(Some(d));
                }
            }
            for d in diverge_at {
                let a: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
                let mut b = a.clone();
                if let Some(d) = d {
                    b[d] = b[d].wrapping_add(1);
                }
                let scalar = super::lzf_match_tail_len::<false>(&a, &b);
                let simd = super::lzf_match_tail_len::<true>(&a, &b);
                assert_eq!(
                    simd, scalar,
                    "tail len {n}, divergence at {d:?}: SIMD routing returned {simd}, \
                     scalar returned {scalar} — a differing match length changes the \
                     compressed bytes"
                );
                // The expected prefix, computed independently of both.
                let expected = d.unwrap_or(n);
                assert_eq!(
                    scalar, expected,
                    "oracle disagrees at len {n}, diverge {d:?}"
                );
                if n >= 128 {
                    simd_eligible += 1;
                }
                checked += 1;
            }
        }
        // Guard against a corpus that never reaches the wide path: without a case at
        // 128+ the routing is never exercised and this test passes vacuously.
        assert!(
            simd_eligible >= 8,
            "corpus must exercise the >=128 routing; only {simd_eligible} of {checked} cases did"
        );
    }
    use fr_protocol::{RespFrame, RespParseError};

    /// Bytes captured by hexdumping the RDB that vendored redis 7.2.4 `SAVE`d for
    /// `ZADD <key> <score> m`, sliced to the two listpack entries (member then score).
    /// Before this was fixed, fr wrote an int64 entry for `5e+18`, a 301-digit
    /// LZF-compressed decimal for `1.5e+300`, and `"0.0000001"` for `1e-7`.
    #[test]
    fn zset_score_listpack_entry_matches_vendored_rdb_bytes() {
        const MEMBER: &[u8] = b"m";
        // 0x81 'm' 0x02  = member entry, then the score entry redis actually wrote.
        let cases: &[(f64, &[u8])] = &[
            (
                5e18,
                &[0x81, b'm', 0x02, 0x85, b'5', b'e', b'+', b'1', b'8', 0x06],
            ),
            (
                1.5e300,
                &[
                    0x81, b'm', 0x02, 0x88, b'1', b'.', b'5', b'e', b'+', b'3', b'0', b'0', 0x09,
                ],
            ),
            (
                1e-7,
                &[0x81, b'm', 0x02, 0x84, b'1', b'e', b'-', b'7', 0x05],
            ),
        ];
        for (score, want) in cases {
            let mut got = Vec::new();
            super::encode_zset_score_listpack_entry(&mut got, MEMBER, *score);
            assert_eq!(
                got,
                *want,
                "score {score} (d2string={:?}) did not match vendored RDB bytes",
                fr_protocol::format_redis_double(*score)
            );
        }
    }

    /// Upstream `t_zset.c::zzlStrtod` reads a listpack score entry into `char buf[128]` and
    /// SILENTLY TRUNCATES anything longer: `if (vlen > sizeof(buf)-1) vlen = sizeof(buf)-1;`.
    ///
    /// So an over-long score entry is not merely a byte-parity wart — it is cross-engine data
    /// CORRUPTION. Rendering with Rust's `{}` (which never goes scientific) emitted 301 bytes
    /// for `1.5e300` and 201 bytes for `1e-200`; a real redis loading that RDB read them back
    /// as `1.5e+126` and `0` respectively, while frankenredis itself still reported the right
    /// values. `d2string` never exceeds ~24 bytes, so staying on it is what keeps us safe.
    #[test]
    fn zset_score_render_never_overflows_zzlstrtod_buffer() {
        const ZZLSTRTOD_BUF: usize = 128;
        let mut scores: Vec<f64> = vec![
            1.5e300,
            -1.5e300,
            1e-200,
            -1e-200,
            1e-100,
            1e200,
            1e308,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::from_bits(1), // smallest subnormal
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            0.0,
            -0.0,
        ];
        for e in -320i32..=308 {
            scores.push(format!("1e{e}").parse().unwrap());
            scores.push(format!("-9.9e{e}").parse().unwrap());
        }
        for &score in &scores {
            let mut rendered = Vec::new();
            fr_protocol::push_redis_double_ascii(&mut rendered, score);
            assert!(
                rendered.len() < ZZLSTRTOD_BUF,
                "d2string({score}) rendered {} bytes: a real redis would truncate this to {} \
                 and silently corrupt the score",
                rendered.len(),
                ZZLSTRTOD_BUF - 1
            );

            // And the entry the RDB encoder actually writes must carry those same bytes.
            let mut entry = Vec::new();
            super::encode_zset_score_listpack_entry(&mut entry, b"m", score);
            assert!(
                entry.len() < ZZLSTRTOD_BUF,
                "listpack entry for score {score} is {} bytes",
                entry.len()
            );
        }
    }

    /// The encoder must equal the reference form for EVERY score: render with `d2string`,
    /// then let `encode_listpack_entry` re-decide int-vs-string (upstream's own round trip).
    #[test]
    fn zset_score_listpack_entry_equals_d2string_reference_form() {
        // These probes are exact IEEE-754 values: 2^62 is Redis's `double2ll`
        // boundary, 2^62 + 2^61 exercises the post-boundary plain-decimal
        // case, and 2^63 must remain outside the signed listpack range.
        let double2ll_limit = f64::from_bits(0x43d0_0000_0000_0000);
        let post_limit_plain_decimal = f64::from_bits(0x43d8_0000_0000_0000);
        let i64_overflow = f64::from_bits(0x43e0_0000_0000_0000);
        let fractional_score = f64::from_bits(0x419d_6f34_547e_6b75);
        let pi_like_score = f64::from_bits(0x4009_1eb8_51eb_851f);
        assert_eq!(double2ll_limit, 2f64.powi(62));
        assert_eq!(post_limit_plain_decimal, 2f64.powi(62) + 2f64.powi(61));
        assert_eq!(i64_overflow, 2f64.powi(63));
        let mut scores: Vec<f64> = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            127.0,
            128.0,
            -4097.0,
            32768.0,
            2_147_483_648.0,
            1e15,
            1e16,
            1e17,
            1e18,
            1e18 + 1.0,
            -1e18 - 1.0,
            2e18,
            4e18,
            // double2ll's real window is +-2^62, NOT +-1e18 and NOT +-2^52.
            double2ll_limit,
            -double2ll_limit,
            // Above the window, yet grisu2 still plain-renders these -> int entry upstream.
            post_limit_plain_decimal,
            7.2e18,
            // Above the window and the plain form overflows i64 -> string entry.
            i64_overflow,
            5e18,
            7e18,
            -5e18,
            1e20,
            1.5e300,
            -1.5e300,
            1e-7,
            1e-10,
            0.000001,
            pi_like_score,
            -2.5,
            0.1,
            fractional_score,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
        ];
        for i in -3000i64..=3000 {
            scores.push(i as f64);
            scores.push(i as f64 + 0.5);
        }
        for &score in &scores {
            let mut want = Vec::new();
            super::encode_listpack_entry(&mut want, b"m");
            let mut rendered = Vec::new();
            fr_protocol::push_redis_double_ascii(&mut rendered, score);
            super::encode_listpack_entry(&mut want, &rendered);

            let mut got = Vec::new();
            super::encode_zset_score_listpack_entry(&mut got, b"m", score);
            assert_eq!(
                want,
                got,
                "score {score} (d2string={:?}) diverged from the reference form",
                fr_protocol::format_redis_double(score)
            );
        }
    }

    #[test]
    fn parse_listpack_integer_matches_to_string_roundtrip() {
        // The allocation-free canonical check must accept/reject EXACTLY the set
        // the old `value.to_string() == entry` round-trip did.
        fn oracle(entry: &[u8]) -> Option<i64> {
            if entry.is_empty() || entry.len() >= 21 {
                return None;
            }
            let value = std::str::from_utf8(entry).ok()?.parse::<i64>().ok()?;
            if value.to_string().as_bytes() == entry {
                Some(value)
            } else {
                None
            }
        }
        let mut cases: Vec<Vec<u8>> = vec![
            b"0".to_vec(),
            b"-0".to_vec(),
            b"00".to_vec(),
            b"007".to_vec(),
            b"+7".to_vec(),
            b"7".to_vec(),
            b"-7".to_vec(),
            b"123456789".to_vec(),
            b"-123456789".to_vec(),
            b"9223372036854775807".to_vec(),  // i64::MAX
            b"-9223372036854775808".to_vec(), // i64::MIN
            b"9223372036854775808".to_vec(),  // MAX+1 -> overflow
            b"99999999999999999999".to_vec(), // 20 digits, overflow
            b" 7".to_vec(),
            b"7 ".to_vec(),
            b"-".to_vec(),
            b"".to_vec(),
            b"1.0".to_vec(),
            b"0x10".to_vec(),
            b"1e3".to_vec(),
            b"\xff\x01".to_vec(),
        ];
        for n in [0i64, 1, -1, 42, -42, i64::MAX, i64::MIN, 1000000007] {
            cases.push(n.to_string().into_bytes());
        }
        for entry in &cases {
            assert_eq!(
                super::parse_listpack_integer(entry),
                oracle(entry),
                "mismatch for {entry:?}"
            );
        }
    }

    #[test]
    fn parse_listpack_integer_fused_matches_two_pass_orig() {
        // (cc_fr) The single-pass fused parser MUST accept/reject and return EXACTLY what
        // the pre-fuse two-pass version did for every input — a divergence would change
        // which listpack entries are int-encoded on DUMP/RDB-save (a wire-format change).
        // Hand cases cover the canonical boundaries; the sweep fuzzes short byte strings
        // over the ASCII range that exercises digits, sign, and non-digit bytes.
        let hand: &[&[u8]] = &[
            b"",
            b"-",
            b"0",
            b"-0",
            b"00",
            b"007",
            b"-00",
            b"-07",
            b"+7",
            b"7",
            b"-7",
            b"10",
            b"-10",
            b"9223372036854775807",
            b"-9223372036854775808",
            b"9223372036854775808",
            b"99999999999999999999",
            b" 7",
            b"7 ",
            b"1.0",
            b"0x10",
            b"1e3",
            b"\xff",
            b"-x",
            b"x",
        ];
        for entry in hand {
            assert_eq!(
                super::parse_listpack_integer_new(entry),
                super::parse_listpack_integer_orig(entry),
                "hand case {entry:?}"
            );
        }
        // Exhaustive 1-3 byte sweep over a discriminating alphabet.
        let alpha: &[u8] = b"-+0129x ";
        let mut buf = Vec::new();
        for a in alpha {
            for b in alpha {
                for c in alpha {
                    for combo in [&[*a][..], &[*a, *b], &[*a, *b, *c]] {
                        buf.clear();
                        buf.extend_from_slice(combo);
                        assert_eq!(
                            super::parse_listpack_integer_new(&buf),
                            super::parse_listpack_integer_orig(&buf),
                            "sweep {buf:?}"
                        );
                    }
                }
            }
        }
    }

    use super::{
        AofManifest, AofManifestFileType, AofRecord, AofReplaySegmentPosition,
        AofReplayTailFailure, AofReplayTailRepairOutcome, AofReplayTailRepairPolicy, PersistError,
        classify_aof_replay_tail_repair, decode_aof_replay_stream,
        decode_aof_replay_stream_with_truncation, decode_aof_stream,
        decode_aof_stream_with_offsets, encode_aof_stream, encode_aof_stream_tail_bytes,
        format_aof_manifest, parse_aof_manifest, trim_incomplete_multi_replay,
    };

    #[test]
    fn round_trip_aof_record() {
        let record = AofRecord {
            argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
        };
        let frame = record.to_resp_frame();
        let decoded = AofRecord::from_resp_frame(&frame).expect("decode");
        assert_eq!(decoded, record);
    }

    #[test]
    fn invalid_frame_rejected() {
        let frame = RespFrame::BulkString(Some(b"x".to_vec()));
        assert!(AofRecord::from_resp_frame(&frame).is_err());
    }

    #[test]
    fn empty_array_record_rejected() {
        let frame = RespFrame::Array(Some(Vec::new()));
        let err = AofRecord::from_resp_frame(&frame).expect_err("must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn round_trip_multi_record_stream() {
        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
            },
        ];
        let encoded = encode_aof_stream(&records);
        let decoded = decode_aof_stream(&encoded).expect("decode stream");
        assert_eq!(decoded, records);
    }

    #[test]
    fn decode_aof_stream_with_offsets_preserves_record_boundaries() {
        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
            },
        ];
        let first_len = records[0].to_resp_frame().to_bytes().len();
        let encoded = encode_aof_stream(&records);

        let decoded = decode_aof_stream_with_offsets(&encoded).expect("decode stream");

        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].record, records[0]);
        assert_eq!(decoded[0].start_offset, 0);
        assert_eq!(decoded[0].end_offset, first_len);
        assert_eq!(decoded[1].record, records[1]);
        assert_eq!(decoded[1].start_offset, first_len);
        assert_eq!(decoded[1].end_offset, encoded.len());
    }

    #[test]
    fn decode_aof_stream_with_offsets_accepts_empty_stream() {
        let decoded = decode_aof_stream_with_offsets(b"").expect("empty stream");
        assert!(decoded.is_empty());
    }

    #[test]
    fn decode_aof_stream_with_offsets_rejects_invalid_and_incomplete_frames() {
        let err = decode_aof_stream_with_offsets(b"$3\r\nbad\r\n").expect_err("must fail");
        assert_eq!(err, PersistError::InvalidFrame);

        let err =
            decode_aof_stream_with_offsets(b"*2\r\n$3\r\nGET\r\n$1\r\nk").expect_err("must fail");
        assert_eq!(err, PersistError::Parse(RespParseError::Incomplete));
    }

    #[test]
    fn decode_aof_replay_stream_decodes_resp_only_input_with_offsets() {
        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"DEL".to_vec(), b"k".to_vec()],
            },
        ];
        let first_len = records[0].to_resp_frame().to_bytes().len();
        let encoded = encode_aof_stream(&records);

        let replay = decode_aof_replay_stream(&encoded).expect("decode replay stream");

        assert!(replay.rdb_preamble.is_none());
        assert_eq!(replay.records.len(), 2);
        assert_eq!(replay.records[0].record, records[0]);
        assert_eq!(replay.records[0].start_offset, 0);
        assert_eq!(replay.records[0].end_offset, first_len);
        assert_eq!(replay.records[1].record, records[1]);
        assert_eq!(replay.records[1].start_offset, first_len);
        assert_eq!(replay.records[1].end_offset, encoded.len());
    }

    #[test]
    fn aof_annotations_preserve_command_offsets_and_bulk_payloads() {
        let leading = b"#TS:1700000000\r\n";
        let first = b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$7\r\n#TS:\0\r\n\r\n";
        let between = b"# another annotation\n";
        let second = b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter\r\n";
        let trailing = b"#TS:1700000001";
        let mut bytes = leading.to_vec();
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(between);
        bytes.extend_from_slice(second);
        bytes.extend_from_slice(trailing);
        let expected = vec![
            super::AofReplayRecord {
                record: AofRecord {
                    argv: vec![b"SET".to_vec(), b"key".to_vec(), b"#TS:\0\r\n".to_vec()],
                },
                start_offset: leading.len(),
                end_offset: leading.len() + first.len(),
            },
            super::AofReplayRecord {
                record: AofRecord {
                    argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
                },
                start_offset: leading.len() + first.len() + between.len(),
                end_offset: leading.len() + first.len() + between.len() + second.len(),
            },
        ];
        assert_eq!(decode_aof_stream_with_offsets(&bytes).unwrap(), expected);
        assert_eq!(decode_aof_replay_stream(&bytes).unwrap().records, expected);
        for allow_truncated in [false, true] {
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&bytes, allow_truncated).unwrap();
            assert_eq!(replay.records, expected);
            assert!(truncate_at.is_none());
        }
        for position in [
            AofReplaySegmentPosition::Final,
            AofReplaySegmentPosition::NonFinal,
        ] {
            assert_eq!(
                classify_aof_replay_tail_repair(
                    &bytes,
                    position,
                    AofReplayTailRepairPolicy::Disabled,
                ),
                AofReplayTailRepairOutcome::Clean {
                    records: expected.clone(),
                }
            );
        }
    }

    #[test]
    fn aof_annotation_reads_keep_the_redis_line_bound() {
        let mut comment = vec![b'x'; 1023];
        comment[0] = b'#';
        let mut terminated = comment.clone();
        terminated[1022] = b'\n';
        for annotation in [&comment, &terminated] {
            assert!(decode_aof_stream(annotation).unwrap().is_empty());
            for allow_truncated in [false, true] {
                let (replay, truncate_at) =
                    super::decode_aof_replay_stream_with_truncation(annotation, allow_truncated)
                        .unwrap();
                assert!(replay.records.is_empty());
                assert!(truncate_at.is_none());
            }
        }

        // The next fgets chunk is parsed independently, even without a newline
        // at the end of the first 1023-byte chunk.
        let command = b"*1\r\n$4\r\nPING\r\n";
        let mut followed_by_command = comment.clone();
        followed_by_command.extend_from_slice(command);
        let decoded = decode_aof_stream_with_offsets(&followed_by_command).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].record.argv, vec![b"PING".to_vec()]);
        assert_eq!(decoded[0].start_offset, 1023);
        assert_eq!(decoded[0].end_offset, 1023 + command.len());

        // A continuation that no longer starts with '#' must not disappear
        // into an unbounded comment, including a newline just beyond the bound.
        for continuation in [b"\n".as_slice(), b"not-a-command\r\n".as_slice()] {
            let mut overlong = comment.clone();
            overlong.extend_from_slice(continuation);
            assert!(decode_aof_stream(&overlong).is_err());
            for allow_truncated in [false, true] {
                assert!(
                    super::decode_aof_replay_stream_with_truncation(&overlong, allow_truncated)
                        .is_err()
                );
            }
        }
    }

    #[test]
    fn persisted_aof_rejects_resp_reply_arguments_without_repair() {
        let dir = fec_mitigation_test_dir("aof-reply-arguments");
        let path = dir.join("appendonly.aof");
        let prefix = b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n";
        let invalid: &[&[u8]] = &[
            b"*1\r\n+FLUSHALL\r\n",
            b"*2\r\n$4\r\nINCR\r\n:42\r\n",
            b"*3\r\n$3\r\nSET\r\n+k\r\n$1\r\nv\r\n",
            b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n+v\r\n",
        ];
        for corrupt in invalid {
            for torn_tail in [false, true] {
                let mut bytes = prefix.to_vec();
                bytes.extend_from_slice(corrupt);
                if torn_tail {
                    // A later torn command must not turn malformed complete
                    // argv into a permissible EOF repair.
                    bytes.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$");
                }
                assert_eq!(decode_aof_stream(&bytes), Err(PersistError::InvalidFrame));
                assert_eq!(
                    decode_aof_replay_stream(&bytes),
                    Err(PersistError::InvalidFrame)
                );
                std::fs::write(&path, &bytes).unwrap();
                for allow_truncated in [false, true] {
                    assert!(
                        super::read_aof_file_for_replay(&path, allow_truncated).is_err(),
                        "must reject {corrupt:?}, recovery={allow_truncated}, torn={torn_tail}"
                    );
                    assert_eq!(std::fs::read(&path).unwrap(), bytes);
                }
                let outcome = classify_aof_replay_tail_repair(
                    &bytes,
                    AofReplaySegmentPosition::Final,
                    AofReplayTailRepairPolicy::Disabled,
                );
                let AofReplayTailRepairOutcome::Fatal(fatal) = outcome else {
                    panic!("reply arguments must be fatal under the strict policy");
                };
                assert_eq!(fatal.failure_offset, prefix.len());
                assert_eq!(fatal.failure, AofReplayTailFailure::InvalidFrame);
            }
        }
        // A comment marker is legal between records, never between arguments.
        for allow_truncated in [false, true] {
            assert!(
                super::decode_aof_replay_stream_with_truncation(
                    b"*2\r\n$4\r\nINCR\r\n#TS:1700000000\r\n$1\r\nk\r\n",
                    allow_truncated,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn annotated_aof_recovery_discards_the_whole_unfinished_transaction() {
        let committed = b"#TS:1700000000\r\n*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\n1\r\n";
        for with_prefix in [false, true] {
            let prefix: &[u8] = if with_prefix { committed } else { b"" };
            let mut bytes = prefix.to_vec();
            bytes.extend_from_slice(b"#TS:1700000001\r\n*1\r\n$5\r\nMULTI\r\n");
            bytes.extend_from_slice(b"# inside MULTI\r\n*2\r\n$4\r\nINCR\r\n$1\r\nk\r\n");
            bytes.extend_from_slice(b"# unfinished annotation");
            assert!(super::decode_aof_replay_stream_with_truncation(&bytes, false).is_err());
            let recovered = super::decode_aof_for_recovery(&bytes, true, true).unwrap();
            assert_eq!(recovered.truncate_at, Some(prefix.len()));
            assert_eq!(recovered.replay.records.len(), usize::from(with_prefix));
            assert_eq!(
                recovered.discarded_records,
                vec![
                    AofRecord {
                        argv: vec![b"MULTI".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"INCR".to_vec(), b"k".to_vec()],
                    },
                ]
            );
            bytes.extend_from_slice(b"\r\n*1\r\n$4\r\nEXEC\r\n");
            for allow_truncated in [false, true] {
                let (replay, truncate_at) =
                    super::decode_aof_replay_stream_with_truncation(&bytes, allow_truncated)
                        .unwrap();
                assert_eq!(replay.records.len(), 3 + usize::from(with_prefix));
                assert!(truncate_at.is_none());
            }
        }
    }

    #[test]
    fn annotated_aof_eof_recovery_preserves_the_rdb_preamble() {
        let entries = vec![super::RdbEntry {
            db: 0,
            key: b"snapshot".to_vec(),
            value: super::RdbValue::String(b"kept".to_vec()),
            expire_ms: None,
        }];
        let preamble = super::encode_rdb(&entries, &[]);
        let mut bytes = preamble.clone();
        bytes.extend_from_slice(b"#TS:1700000000\r\n*2\r\n$4\r\nINCR\r\n$7\r\ncounter");
        let (replay, truncate_at) =
            super::decode_aof_replay_stream_with_truncation(&bytes, true).unwrap();
        assert_eq!(truncate_at, Some(preamble.len()));
        assert_eq!(replay.rdb_preamble.unwrap().entries, entries);
        assert!(replay.records.is_empty());
        assert!(super::decode_aof_replay_stream_with_truncation(&bytes, false).is_err());
    }

    #[test]
    fn multipart_aof_loads_annotations_and_stages_only_the_torn_final_command() {
        let dir = fec_mitigation_test_dir("annotated-multipart-aof");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let base_path = dir.join("appendonly.aof.1.base.aof");
        let incr_path = dir.join("appendonly.aof.1.incr.aof");
        let base = b"#TS:1700000000\r\n*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\n1\r\n";
        let incr = b"#TS:1700000001\r\n*2\r\n$4\r\nINCR\r\n$1\r\nk\r\n";
        std::fs::write(&base_path, base).unwrap();
        std::fs::write(&incr_path, incr).unwrap();
        std::fs::write(
            &manifest_path,
            "file appendonly.aof.1.base.aof seq 1 type b\n\
             file appendonly.aof.1.incr.aof seq 1 type i\n",
        )
        .unwrap();
        let loaded = super::read_aof_manifest_dir(&manifest_path).unwrap();
        assert_eq!(
            loaded.records,
            vec![
                AofRecord {
                    argv: vec![b"SET".to_vec(), b"k".to_vec(), b"1".to_vec()],
                },
                AofRecord {
                    argv: vec![b"INCR".to_vec(), b"k".to_vec()],
                },
            ]
        );
        assert!(loaded.tail_truncation.is_none());
        let mut torn = incr.to_vec();
        torn.extend_from_slice(b"#TS:1700000002\r\n*2\r\n$4\r\nINCR\r\n$");
        std::fs::write(&incr_path, &torn).unwrap();
        assert!(super::read_aof_manifest_dir(&manifest_path).is_err());
        let recovered = super::read_aof_manifest_dir_with_truncation(&manifest_path, true).unwrap();
        assert_eq!(recovered.records, loaded.records);
        let plan = recovered.tail_truncation.unwrap();
        assert_eq!(plan.path, incr_path);
        assert_eq!(plan.valid_length, incr.len() as u64);
        assert_eq!(std::fs::read(&incr_path).unwrap(), torn);
        plan.apply_truncation().unwrap();
        assert_eq!(std::fs::read(&incr_path).unwrap(), incr);
        assert_eq!(std::fs::read(&base_path).unwrap(), base);
        assert_eq!(
            super::read_aof_manifest_dir(&manifest_path)
                .unwrap()
                .records,
            loaded.records
        );

        // A nonfinal file still cannot be repaired, even with annotations.
        let mut torn_base = base.to_vec();
        torn_base.extend_from_slice(b"#TS:1700000003\r\n*2\r\n$4\r\nINCR\r\n$");
        std::fs::write(&base_path, &torn_base).unwrap();
        assert!(super::read_aof_manifest_dir_with_truncation(&manifest_path, true).is_err());
        assert_eq!(std::fs::read(&base_path).unwrap(), torn_base);
        assert_eq!(std::fs::read(&incr_path).unwrap(), incr);
    }

    #[test]
    fn aof_eof_recovery_trims_every_torn_command_boundary() {
        let before = AofRecord {
            argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"10".to_vec()],
        };
        let next = AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        };
        let prefix = encode_aof_stream(std::slice::from_ref(&before));
        let tail = encode_aof_stream(std::slice::from_ref(&next));
        for cut in 1..tail.len() {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(&tail[..cut]);
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&bytes, true)
                    .expect("only the torn final command is discarded");
            assert_eq!(truncate_at, Some(prefix.len()), "tail cut at {cut}");
            assert_eq!(replay.records.len(), 1);
            assert_eq!(replay.records[0].record, before);
            assert_eq!(replay.records[0].end_offset, prefix.len());
            assert!(super::decode_aof_replay_stream_with_truncation(&bytes, false).is_err());
            assert!(decode_aof_replay_stream(&bytes).is_err());
        }
        let mut complete = prefix;
        complete.extend_from_slice(&tail);
        for allow_truncated in [false, true] {
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&complete, allow_truncated)
                    .expect("complete AOF remains unchanged");
            assert!(truncate_at.is_none());
            assert_eq!(replay.records.len(), 2);
            assert_eq!(replay.records[1].record, next);
        }
    }

    #[test]
    fn aof_eof_recovery_rejects_complete_corruption() {
        let prefix = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"value".to_vec()],
        }]);
        let corrupt: &[&[u8]] = &[
            b"*0\r\n",
            b"$3\r\nbad\r\n",
            b"*bogus\r\n",
            b"*1\r\n$-2\r\n",
            b"*1\r\n$3\r\nSETxx",
            b"*1\r\n$-1\r\n",
            b"*1\r\n*0\r\n",
            b"?bad\r\n",
        ];
        for tail in corrupt {
            for allow_truncated in [false, true] {
                let mut bytes = prefix.clone();
                bytes.extend_from_slice(tail);
                // A later torn frame must not turn earlier corruption into EOF recovery.
                bytes.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$");
                assert!(
                    super::decode_aof_replay_stream_with_truncation(&bytes, allow_truncated)
                        .is_err(),
                    "must reject {tail:?} with recovery={allow_truncated}"
                );
            }
        }
    }

    #[test]
    fn aof_eof_recovery_rejects_invalid_syntax_before_an_incomplete_frame() {
        let prefix = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"value".to_vec()],
        }]);
        let invalid: &[&[u8]] = &[
            b"+bad",
            b"$",
            b":1",
            b"*2\r\n+SET\r\n",
            b"*2\r\n$3\r\nSET\r\n+",
            b"*2\r\n$3\r\nSET\r\n+unfinished",
            b"*2\r\n*0\r\n",
            b"*2\r\n$-1\r\n",
            b"*bogus",
            b"*0",
            b"*01",
            b"*1x",
            b"*10485761",
            b"*1\rX",
            b"*1\r\n$-",
            b"*1\r\n$01",
            b"*1\r\n$12x",
            b"*1\r\n$1073741825",
            b"*1\r\n$\r",
            b"*1\r\n$3\n",
            b"*1\r\n$3\r\nSETx",
        ];
        for tail in invalid {
            for in_multi in [false, true] {
                let mut bytes = prefix.clone();
                if in_multi {
                    bytes.extend(encode_aof_stream(&[AofRecord {
                        argv: vec![b"MULTI".to_vec()],
                    }]));
                }
                bytes.extend_from_slice(tail);
                for allow_truncated in [false, true] {
                    assert!(
                        super::decode_aof_replay_stream_with_truncation(&bytes, allow_truncated)
                            .is_err(),
                        "invalid prefix {tail:?} with MULTI={in_multi}, recovery={allow_truncated}"
                    );
                }
            }
        }
    }

    #[test]
    fn aof_eof_recovery_accepts_genuine_partial_length_headers_and_bulk_endings() {
        let before = AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"value".to_vec()],
        };
        let prefix = encode_aof_stream(std::slice::from_ref(&before));
        let incomplete: &[&[u8]] = &[
            b"*",
            b"*1",
            b"*10",
            b"*10\r",
            b"*10\r\n",
            b"*10485760",
            b"*1\r\n$",
            b"*1\r\n$0",
            b"*1\r\n$0\r",
            b"*1\r\n$0\r\n",
            b"*1\r\n$0\r\n\r",
            b"*1\r\n$12",
            b"*1\r\n$12\r",
            b"*1\r\n$12\r\npartial",
            b"*1\r\n$1073741824",
            b"*1\r\n$3\r\nSET",
            b"*1\r\n$3\r\nSET\r",
        ];
        for tail in incomplete {
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(tail);
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&bytes, true)
                    .expect("a valid command prefix remains recoverable");
            assert_eq!(truncate_at, Some(prefix.len()), "tail {tail:?}");
            assert_eq!(replay.records.len(), 1);
            assert_eq!(replay.records[0].record, before);
            assert!(super::decode_aof_replay_stream_with_truncation(&bytes, false).is_err());
        }
    }

    #[test]
    fn aof_eof_recovery_rolls_back_the_entire_unfinished_transaction() {
        let committed = [
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
            },
            AofRecord {
                argv: vec![b"EXEC".to_vec()],
            },
        ];
        let unfinished = [
            AofRecord {
                argv: vec![b"multi".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
            },
        ];
        let prefix = encode_aof_stream(&committed);
        let mut bytes = prefix.clone();
        bytes.extend(encode_aof_stream(&unfinished));
        for partial_exec in [false, true] {
            let mut input = bytes.clone();
            if partial_exec {
                input.extend_from_slice(b"*1\r\n$4\r\nEX");
            }
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&input, true)
                    .expect("unfinished transaction may be discarded");
            assert_eq!(truncate_at, Some(prefix.len()));
            assert_eq!(
                replay
                    .records
                    .into_iter()
                    .map(|entry| entry.record)
                    .collect::<Vec<_>>(),
                committed
            );
            assert!(super::decode_aof_replay_stream_with_truncation(&input, false).is_err());
        }
    }

    #[test]
    fn aof_eof_recovery_rejects_malformed_transaction_boundaries() {
        let cases: &[&[&str]] = &[
            &["EXEC"],
            &["DISCARD"],
            &["MULTI", "MULTI"],
            &["MULTI extra"],
            &["MULTI", "EXEC extra"],
            &["MULTI", "DISCARD extra"],
        ];
        for commands in cases {
            let records: Vec<AofRecord> = commands
                .iter()
                .map(|command| AofRecord {
                    argv: command
                        .split_ascii_whitespace()
                        .map(|arg| arg.as_bytes().to_vec())
                        .collect(),
                })
                .collect();
            let bytes = encode_aof_stream(&records);
            assert_eq!(
                super::decode_aof_replay_stream_with_truncation(&bytes, true),
                Err(PersistError::InvalidFrame),
                "malformed transaction must not be repaired: {commands:?}"
            );
        }
    }

    #[test]
    fn aof_eof_recovery_preserves_rdb_preamble_and_absolute_offsets() {
        let entries = vec![super::RdbEntry {
            db: 0,
            key: b"snapshot".to_vec(),
            value: super::RdbValue::String(b"kept".to_vec()),
            expire_ms: None,
        }];
        let preamble = super::encode_rdb(&entries, &[]);
        let record = AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        };
        for committed_tail in [false, true] {
            let mut bytes = preamble.clone();
            if committed_tail {
                bytes.extend(encode_aof_stream(std::slice::from_ref(&record)));
            }
            let valid_length = bytes.len();
            bytes.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter");
            let (replay, truncate_at) =
                super::decode_aof_replay_stream_with_truncation(&bytes, true)
                    .expect("recover RESP tail after intact snapshot");
            assert_eq!(truncate_at, Some(valid_length));
            assert_eq!(
                replay.rdb_preamble.expect("retain snapshot").entries,
                entries
            );
            assert_eq!(replay.records.len(), usize::from(committed_tail));
            if committed_tail {
                assert_eq!(replay.records[0].record, record);
                assert_eq!(replay.records[0].start_offset, preamble.len());
                assert_eq!(replay.records[0].end_offset, valid_length);
            }
        }
        let mut corrupt = preamble.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(super::decode_aof_replay_stream_with_truncation(&corrupt, true).is_err());
        for cut in 5..preamble.len() {
            assert!(
                super::decode_aof_replay_stream_with_truncation(&preamble[..cut], true).is_err(),
                "a damaged RDB is not a repairable AOF tail at {cut}"
            );
        }
    }

    #[test]
    fn aof_recovery_stages_discarded_records_until_explicit_file_truncation() {
        let dir = fec_mitigation_test_dir("staged-aof-recovery");
        let path = dir.join("appendonly.aof");
        let prefix = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }]);
        // Command-name validation belongs to the runtime. The decoder must
        // retain these complete records rather than hide them with the tail.
        let discarded = vec![
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"UNKNOWN-COMMAND".to_vec()],
            },
        ];
        let mut bytes = prefix.clone();
        bytes.extend(encode_aof_stream(&discarded));
        bytes.extend_from_slice(b"*1\r\n$4\r\nEX");
        std::fs::write(&path, &bytes).expect("write interrupted transaction");
        let (replay, truncation) =
            super::read_aof_file_for_replay(&path, true).expect("stage recoverable EOF");
        assert_eq!(replay.records.len(), 1);
        let plan = truncation.expect("recovery plan");
        assert_eq!(plan.path, path);
        assert_eq!(plan.original_length, bytes.len() as u64);
        assert_eq!(plan.valid_length, prefix.len() as u64);
        assert_eq!(plan.discarded_records, discarded);
        assert_eq!(std::fs::read(&path).expect("unchanged source"), bytes);
        assert!(super::read_aof_file_for_replay(&path, false).is_err());

        // Use a separate, semantically valid torn command to exercise the disk
        // publication boundary; the plan above must be rejected by the runtime.
        let path = dir.join("valid.aof");
        let mut bytes = prefix.clone();
        bytes.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter");
        std::fs::write(&path, &bytes).expect("write torn final command");
        let (_, truncation) = super::read_aof_file_for_replay(&path, true).expect("stage repair");
        let plan = truncation.expect("repair is needed");
        assert!(plan.discarded_records.is_empty());
        plan.apply_truncation().expect("sync recovered prefix");
        assert_eq!(std::fs::read(&path).expect("read recovered prefix"), prefix);
        assert!(super::read_aof_file_for_replay(&path, false).is_ok());
    }

    #[test]
    fn aof_recovery_rejects_a_file_changed_after_validation() {
        let dir = fec_mitigation_test_dir("changed-aof-recovery");
        let path = dir.join("appendonly.aof");
        let bytes = b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter";
        std::fs::write(&path, bytes).expect("write torn tail");
        let (_, truncation) = super::read_aof_file_for_replay(&path, true).expect("stage repair");
        let mut changed = bytes.to_vec();
        changed.extend_from_slice(b"\r\n");
        std::fs::write(&path, &changed).expect("complete file after validation");
        assert!(
            truncation
                .expect("recovery plan")
                .apply_truncation()
                .is_err()
        );
        assert_eq!(std::fs::read(path).expect("retain newer file"), changed);
    }

    #[test]
    fn aof_recovery_missing_legacy_file_is_empty() {
        let dir = fec_mitigation_test_dir("missing-legacy-aof-recovery");
        let path = dir.join("absent.aof");
        for allow_truncated in [false, true] {
            let (replay, truncation) =
                super::read_aof_file_for_replay(&path, allow_truncated).expect("first start");
            assert!(replay.rdb_preamble.is_none());
            assert!(replay.records.is_empty());
            assert!(truncation.is_none());
            assert!(!path.exists());
        }
    }

    #[test]
    fn persisted_aof_transactions_require_complete_boundaries() {
        let cases: &[&[&str]] = &[
            &["MULTI"],
            &["EXEC"],
            &["DISCARD"],
            &["MULTI", "MULTI", "EXEC"],
            &["MULTI extra", "EXEC"],
            &["MULTI", "EXEC extra"],
            &["MULTI", "DISCARD extra"],
            &["MULTI", "EXEC", "MULTI", "INCR counter"],
        ];
        for commands in cases {
            let records: Vec<AofRecord> = commands
                .iter()
                .map(|command| AofRecord {
                    argv: command
                        .split_ascii_whitespace()
                        .map(|arg| arg.as_bytes().to_vec())
                        .collect(),
                })
                .collect();
            assert_eq!(
                super::validate_aof_replay_transactions(&records),
                Err(PersistError::InvalidFrame),
                "malformed transaction boundary must fail: {commands:?}"
            );
        }
        assert_eq!(
            super::validate_aof_replay_transactions(&[AofRecord { argv: Vec::new() }]),
            Err(PersistError::InvalidFrame)
        );
    }

    #[test]
    fn persisted_aof_transactions_accept_complete_and_discarded_batches() {
        let commands = [
            "SET counter 10",
            "multi",
            "INCR counter",
            "exec",
            "MULTI",
            "INCR counter",
            "DISCARD",
            "SET after 1",
        ];
        let records: Vec<AofRecord> = commands
            .iter()
            .map(|command| AofRecord {
                argv: command
                    .split_ascii_whitespace()
                    .map(|arg| arg.as_bytes().to_vec())
                    .collect(),
            })
            .collect();
        super::validate_aof_replay_transactions(&records).expect("complete transactions");
        super::validate_aof_replay_transactions(&[]).expect("empty segment");
        let dir = fec_mitigation_test_dir("complete-transactions");
        let path = dir.join("appendonly.aof");
        let bytes = encode_aof_stream(&records);
        std::fs::write(&path, &bytes).expect("write complete transactions");
        assert_eq!(
            super::read_aof_file(&path).expect("load complete transactions"),
            records
        );
        assert_eq!(std::fs::read(path).expect("read original AOF"), bytes);
    }

    #[test]
    fn persisted_aof_incomplete_transaction_fails_without_changing_source() {
        let dir = fec_mitigation_test_dir("incomplete-transaction");
        let path = dir.join("appendonly.aof");
        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"10".to_vec()],
            },
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
            },
        ];
        let bytes = encode_aof_stream(&records);
        std::fs::write(&path, &bytes).expect("write interrupted transaction");
        // Every RESP frame is complete: only transaction validation catches it.
        assert_eq!(
            decode_aof_stream(&bytes).expect("valid RESP frames"),
            records
        );
        assert_eq!(super::read_aof_file(&path), Err(PersistError::InvalidFrame));
        assert_eq!(std::fs::read(path).expect("read retained AOF"), bytes);
    }

    #[test]
    fn persisted_aof_transaction_cannot_span_manifest_segments() {
        for rdb_preamble in [false, true] {
            let dir = fec_mitigation_test_dir("cross-segment-transaction");
            let base_name = if rdb_preamble {
                "appendonly.aof.1.base.rdb"
            } else {
                "appendonly.aof.1.base.aof"
            };
            let base_records = vec![
                AofRecord {
                    argv: vec![b"MULTI".to_vec()],
                },
                AofRecord {
                    argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
                },
            ];
            let mut base = if rdb_preamble {
                encode_rdb(&[], &[])
            } else {
                Vec::new()
            };
            base.extend(encode_aof_stream(&base_records));
            let incremental = encode_aof_stream(&[AofRecord {
                argv: vec![b"EXEC".to_vec()],
            }]);
            let manifest = format!(
                "file {base_name} seq 1 type b\nfile appendonly.aof.1.incr.aof seq 1 type i\n"
            );
            let manifest_path = dir.join("appendonly.aof.manifest");
            std::fs::write(dir.join(base_name), &base).expect("write incomplete base");
            std::fs::write(dir.join("appendonly.aof.1.incr.aof"), &incremental)
                .expect("write transaction end in next segment");
            std::fs::write(&manifest_path, &manifest).expect("write manifest");
            assert!(matches!(
                super::read_aof_manifest_dir(&manifest_path),
                Err(PersistError::InvalidFrame)
            ));
            assert_eq!(
                std::fs::read(dir.join(base_name)).expect("retained base"),
                base
            );
            assert_eq!(
                std::fs::read(dir.join("appendonly.aof.1.incr.aof")).expect("retained incremental"),
                incremental
            );
            assert_eq!(
                std::fs::read_to_string(manifest_path).expect("retained manifest"),
                manifest
            );
        }
    }

    #[test]
    fn aof_manifest_base_format_is_detected_by_content() {
        for rdb_preamble in [false, true] {
            let dir = fec_mitigation_test_dir("base-content-detection");
            // Migrated Redis AOFs can retain the legacy .aof name, while a
            // RESP base must not be interpreted as RDB solely by its suffix.
            let base_name = if rdb_preamble {
                "appendonly.aof"
            } else {
                "appendonly.aof.1.base.rdb"
            };
            let entries = vec![RdbEntry {
                db: 0,
                key: b"base".to_vec(),
                value: RdbValue::String(b"value".to_vec()),
                expire_ms: None,
            }];
            let records = vec![AofRecord {
                argv: vec![b"SET".to_vec(), b"tail".to_vec(), b"value".to_vec()],
            }];
            let mut bytes = if rdb_preamble {
                encode_rdb(&entries, &[])
            } else {
                Vec::new()
            };
            bytes.extend(encode_aof_stream(&records));
            let manifest_path = dir.join("appendonly.aof.manifest");
            std::fs::write(dir.join(base_name), bytes).expect("write imported base");
            std::fs::write(&manifest_path, format!("file {base_name} seq 1 type b\n"))
                .expect("write imported manifest");
            let loaded = super::read_aof_manifest_dir(&manifest_path).expect("load by content");
            assert_eq!(loaded.records, records);
            assert_eq!(
                loaded.base_rdb_entries,
                if rdb_preamble { entries } else { Vec::new() }
            );
        }
    }

    #[test]
    fn multipart_aof_recovery_only_trims_the_final_replay_file() {
        let base_record = AofRecord {
            argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"10".to_vec()],
        };
        let increment = AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        };
        let clean = [
            encode_aof_stream(std::slice::from_ref(&base_record)),
            encode_aof_stream(std::slice::from_ref(&increment)),
            encode_aof_stream(std::slice::from_ref(&increment)),
        ];
        let names = [
            "appendonly.aof.1.base.aof",
            "appendonly.aof.1.incr.aof",
            "appendonly.aof.2.incr.aof",
        ];
        let manifest = format!(
            "file {} seq 1 type b\nfile {} seq 1 type i\nfile {} seq 2 type i\n",
            names[0], names[1], names[2]
        );
        for damaged_index in 0..names.len() {
            for incomplete_transaction in [false, true] {
                let dir = fec_mitigation_test_dir("multipart-eof-recovery");
                let manifest_path = dir.join("appendonly.aof.manifest");
                std::fs::write(&manifest_path, &manifest).expect("write manifest");
                let mut original = clean.clone();
                if incomplete_transaction {
                    original[damaged_index].extend(encode_aof_stream(&[
                        AofRecord {
                            argv: vec![b"MULTI".to_vec()],
                        },
                        increment.clone(),
                    ]));
                } else {
                    original[damaged_index].extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter");
                }
                for (name, bytes) in names.iter().zip(&original) {
                    std::fs::write(dir.join(name), bytes).expect("write replay segment");
                }
                assert!(super::read_aof_manifest_dir(&manifest_path).is_err());
                let result = super::read_aof_manifest_dir_with_truncation(&manifest_path, true);
                if damaged_index == names.len() - 1 {
                    let loaded = result.expect("final replay file may recover");
                    assert_eq!(
                        loaded.records,
                        [base_record.clone(), increment.clone(), increment.clone()]
                    );
                    let plan = loaded.tail_truncation.expect("final recovery plan");
                    assert_eq!(plan.path, dir.join(names[damaged_index]));
                    assert_eq!(plan.valid_length, clean[damaged_index].len() as u64);
                    assert_eq!(
                        plan.discarded_records.len(),
                        if incomplete_transaction { 2 } else { 0 }
                    );
                    // Inspect every file before publishing the explicit recovery.
                    for (name, bytes) in names.iter().zip(&original) {
                        assert_eq!(
                            std::fs::read(dir.join(name)).expect("source retained"),
                            *bytes
                        );
                    }
                    plan.apply_truncation().expect("sync final repaired file");
                    assert!(super::read_aof_manifest_dir(&manifest_path).is_ok());
                    for (name, bytes) in names.iter().zip(&clean) {
                        assert_eq!(
                            std::fs::read(dir.join(name)).expect("read recovered files"),
                            *bytes
                        );
                    }
                } else {
                    assert!(result.is_err(), "nonfinal segment must remain fatal");
                    for (name, bytes) in names.iter().zip(&original) {
                        assert_eq!(
                            std::fs::read(dir.join(name)).expect("source retained"),
                            *bytes
                        );
                    }
                }
                assert_eq!(
                    std::fs::read_to_string(&manifest_path).expect("manifest retained"),
                    manifest
                );
            }
        }
    }

    #[test]
    fn multipart_aof_recovery_accepts_a_sole_base_and_preserves_rdb_bytes() {
        for rdb_preamble in [false, true] {
            let dir = fec_mitigation_test_dir("base-only-eof-recovery");
            let base_path = dir.join("appendonly.aof");
            let manifest_path = dir.join("appendonly.aof.manifest");
            let entries = vec![super::RdbEntry {
                db: 0,
                key: b"base".to_vec(),
                value: super::RdbValue::String(b"value".to_vec()),
                expire_ms: None,
            }];
            let prefix = if rdb_preamble {
                super::encode_rdb(&entries, &[])
            } else {
                encode_aof_stream(&[AofRecord {
                    argv: vec![b"SET".to_vec(), b"base".to_vec(), b"value".to_vec()],
                }])
            };
            let mut bytes = prefix.clone();
            bytes.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter");
            std::fs::write(&base_path, &bytes).expect("write sole base with torn tail");
            std::fs::write(&manifest_path, "file appendonly.aof seq 1 type b\n")
                .expect("write base-only manifest");
            let loaded = super::read_aof_manifest_dir_with_truncation(&manifest_path, true)
                .expect("sole base is also final replay file");
            assert_eq!(
                loaded.base_rdb_entries,
                if rdb_preamble { entries } else { Vec::new() }
            );
            let plan = loaded.tail_truncation.expect("base recovery boundary");
            assert_eq!(plan.path, base_path);
            assert_eq!(plan.valid_length, prefix.len() as u64);
            assert_eq!(
                std::fs::read(&base_path).expect("read-only until published"),
                bytes
            );
            plan.apply_truncation().expect("publish recovered base");
            assert_eq!(
                std::fs::read(&base_path).expect("read repaired base"),
                prefix
            );
            assert!(super::read_aof_manifest_dir(&manifest_path).is_ok());
        }
    }

    #[test]
    fn multipart_aof_recovery_does_not_skip_an_empty_final_file_or_missing_file() {
        let dir = fec_mitigation_test_dir("required-final-aof-recovery");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let base_path = dir.join("appendonly.aof.1.base.aof");
        let final_path = dir.join("appendonly.aof.1.incr.aof");
        let bytes = b"*2\r\n$4\r\nINCR\r\n$7\r\ncounter";
        std::fs::write(
            &base_path,
            encode_aof_stream(&[AofRecord {
                argv: vec![b"SET".to_vec(), b"base".to_vec(), b"value".to_vec()],
            }]),
        )
        .expect("write complete base");
        std::fs::write(&manifest_path,
            "file appendonly.aof.1.base.aof seq 1 type b\nfile appendonly.aof.1.incr.aof seq 1 type i\n"
        ).expect("write manifest");
        assert!(super::read_aof_manifest_dir_with_truncation(&manifest_path, true).is_err());
        assert!(!final_path.exists());
        std::fs::write(&base_path, bytes).expect("write torn nonfinal base");
        std::fs::write(&final_path, b"").expect("write legitimate empty final incremental");
        assert!(super::read_aof_manifest_dir_with_truncation(&manifest_path, true).is_err());
        assert_eq!(
            std::fs::read(&base_path).expect("nonfinal damage preserved"),
            bytes
        );
        assert_eq!(
            std::fs::read(&final_path).expect("empty tail preserved"),
            b""
        );
    }

    #[test]
    fn trim_incomplete_multi_replay_returns_valid_prefix_and_truncation_offset() {
        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
            },
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"inside".to_vec(), b"2".to_vec()],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"inside-counter".to_vec()],
            },
        ];
        let replay_records =
            decode_aof_stream_with_offsets(&encode_aof_stream(&records)).expect("decode records");
        let multi_offset = replay_records[1].start_offset;

        let trimmed = trim_incomplete_multi_replay(&replay_records);

        assert_eq!(trimmed.records, replay_records[..1]);
        assert_eq!(trimmed.truncated_from_offset, Some(multi_offset));
    }

    #[test]
    fn trim_incomplete_multi_replay_preserves_complete_exec_transaction() {
        let records = vec![
            AofRecord {
                argv: vec![b"multi".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"exec".to_vec()],
            },
        ];
        let replay_records =
            decode_aof_stream_with_offsets(&encode_aof_stream(&records)).expect("decode records");

        let trimmed = trim_incomplete_multi_replay(&replay_records);

        assert_eq!(trimmed.records, replay_records);
        assert_eq!(trimmed.truncated_from_offset, None);
    }

    #[test]
    fn trim_incomplete_multi_replay_preserves_discarded_transaction_boundary() {
        let records = vec![
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"DISCARD".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"after".to_vec(), b"1".to_vec()],
            },
        ];
        let replay_records =
            decode_aof_stream_with_offsets(&encode_aof_stream(&records)).expect("decode records");

        let trimmed = trim_incomplete_multi_replay(&replay_records);

        assert_eq!(trimmed.records, replay_records);
        assert_eq!(trimmed.truncated_from_offset, None);
    }

    #[test]
    fn classify_aof_replay_tail_repair_preserves_clean_segment() -> Result<(), String> {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
        }];
        let encoded = encode_aof_stream(&records);

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::Final,
            AofReplayTailRepairPolicy::Disabled,
        );

        let AofReplayTailRepairOutcome::Clean {
            records: replay_records,
        } = outcome
        else {
            return Err(format!(
                "clean segment should not require repair: {outcome:?}"
            ));
        };
        assert_eq!(replay_records.len(), 1);
        assert_eq!(replay_records[0].record, records[0]);
        assert_eq!(replay_records[0].start_offset, 0);
        assert_eq!(replay_records[0].end_offset, encoded.len());
        Ok(())
    }

    #[test]
    fn classify_aof_replay_tail_repair_truncates_bounded_final_tail() -> Result<(), String> {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }];
        let valid_prefix = encode_aof_stream(&records);
        let mut encoded = valid_prefix.clone();
        encoded.extend_from_slice(b"*2\r\n$3\r\nSET\r\n$1\r\nx");
        let truncated_bytes = encoded.len() - valid_prefix.len();

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::Final,
            AofReplayTailRepairPolicy::BoundedFinalSegment {
                max_tail_bytes: truncated_bytes,
            },
        );

        let AofReplayTailRepairOutcome::Repaired(repair) = outcome else {
            return Err(format!("bounded final tail should repair: {outcome:?}"));
        };
        assert_eq!(repair.records.len(), 1);
        assert_eq!(repair.records[0].record, records[0]);
        assert_eq!(repair.truncated_from_offset, valid_prefix.len());
        assert_eq!(repair.truncated_bytes, truncated_bytes);
        assert_eq!(
            repair.failure,
            AofReplayTailFailure::Parse(RespParseError::Incomplete)
        );
        assert_eq!(repair.reason_code, "persist.replay.tail_truncate_recover");
        assert_eq!(
            repair.policy_reason_code,
            "persist.replay.repair_policy_applied"
        );
        Ok(())
    }

    #[test]
    fn classify_aof_replay_tail_repair_handles_corrupt_final_frame() -> Result<(), String> {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }];
        let valid_prefix = encode_aof_stream(&records);
        let mut encoded = valid_prefix.clone();
        encoded.extend_from_slice(b"$3\r\nbad\r\n");
        let corrupted_bytes = encoded.len() - valid_prefix.len();

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::Final,
            AofReplayTailRepairPolicy::BoundedFinalSegment {
                max_tail_bytes: corrupted_bytes,
            },
        );

        let AofReplayTailRepairOutcome::Repaired(repair) = outcome else {
            return Err(format!(
                "bounded final corruption should repair: {outcome:?}"
            ));
        };
        assert_eq!(repair.records.len(), 1);
        assert_eq!(repair.truncated_from_offset, valid_prefix.len());
        assert_eq!(repair.truncated_bytes, corrupted_bytes);
        assert_eq!(repair.failure, AofReplayTailFailure::InvalidFrame);
        Ok(())
    }

    #[test]
    fn classify_aof_replay_tail_repair_rejects_nonfinal_tail_corruption() -> Result<(), String> {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }];
        let valid_prefix = encode_aof_stream(&records);
        let mut encoded = valid_prefix.clone();
        encoded.extend_from_slice(b"*2\r\n$3\r\nSET\r\n$1\r\nx");

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::NonFinal,
            AofReplayTailRepairPolicy::BoundedFinalSegment {
                max_tail_bytes: encoded.len(),
            },
        );

        let AofReplayTailRepairOutcome::Fatal(fatal) = outcome else {
            return Err(format!("non-final segment must fail closed: {outcome:?}"));
        };
        assert_eq!(fatal.records.len(), 1);
        assert_eq!(fatal.failure_offset, valid_prefix.len());
        assert_eq!(fatal.trailing_bytes, encoded.len() - valid_prefix.len());
        assert_eq!(
            fatal.failure,
            AofReplayTailFailure::Parse(RespParseError::Incomplete)
        );
        assert_eq!(
            fatal.reason_code,
            "persist.replay.nonfinal_truncation_fatal"
        );
        Ok(())
    }

    #[test]
    fn classify_aof_replay_tail_repair_rejects_over_bound_final_tail() -> Result<(), String> {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }];
        let valid_prefix = encode_aof_stream(&records);
        let mut encoded = valid_prefix.clone();
        encoded.extend_from_slice(b"*2\r\n$3\r\nSET\r\n$1\r\nx");

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::Final,
            AofReplayTailRepairPolicy::BoundedFinalSegment { max_tail_bytes: 1 },
        );

        let AofReplayTailRepairOutcome::Fatal(fatal) = outcome else {
            return Err(format!(
                "over-bound final tail should stay fatal: {outcome:?}"
            ));
        };
        assert_eq!(fatal.records.len(), 1);
        assert_eq!(fatal.failure_offset, valid_prefix.len());
        assert_eq!(
            fatal.reason_code,
            "persist.replay.tail_repair_bound_exceeded"
        );
        Ok(())
    }

    #[test]
    fn classify_aof_replay_tail_repair_rejects_hardened_nonallowlisted_repair() -> Result<(), String>
    {
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"before".to_vec(), b"1".to_vec()],
        }];
        let valid_prefix = encode_aof_stream(&records);
        let mut encoded = valid_prefix.clone();
        encoded.extend_from_slice(b"*2\r\n$3\r\nSET\r\n$1\r\nx");

        let outcome = classify_aof_replay_tail_repair(
            &encoded,
            AofReplaySegmentPosition::Final,
            AofReplayTailRepairPolicy::HardenedNonAllowlisted,
        );

        let AofReplayTailRepairOutcome::Fatal(fatal) = outcome else {
            return Err(format!(
                "non-allowlisted hardened repair must reject: {outcome:?}"
            ));
        };
        assert_eq!(fatal.records.len(), 1);
        assert_eq!(fatal.failure_offset, valid_prefix.len());
        assert_eq!(
            fatal.reason_code,
            "persist.hardened_nonallowlisted_rejected"
        );
        Ok(())
    }

    #[test]
    fn decode_rejects_invalid_stream_frame() {
        let err = decode_aof_stream(b"$3\r\nbad\r\n").expect_err("must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn decode_rejects_empty_command_array_record() {
        let err = decode_aof_stream(b"*0\r\n").expect_err("must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn decode_rejects_incomplete_stream() {
        let err = decode_aof_stream(b"*2\r\n$3\r\nGET\r\n$1\r\nk").expect_err("must fail");
        assert_eq!(err, PersistError::Parse(RespParseError::Incomplete));
    }

    #[test]
    fn argv_to_aof_records_converts() {
        let commands = vec![
            vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
            vec![
                b"HSET".to_vec(),
                b"h".to_vec(),
                b"f".to_vec(),
                b"v".to_vec(),
            ],
        ];
        let records = super::argv_to_aof_records(commands);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].argv[0], b"SET");
        assert_eq!(records[1].argv[0], b"HSET");
    }

    #[test]
    fn write_and_read_aof_file_round_trip() {
        let dir = std::env::temp_dir().join("fr_persist_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.aof");

        let records = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"key1".to_vec(), b"val1".to_vec()],
            },
            AofRecord {
                argv: vec![
                    b"RPUSH".to_vec(),
                    b"list1".to_vec(),
                    b"a".to_vec(),
                    b"b".to_vec(),
                ],
            },
        ];

        super::write_aof_file(&path, &records).expect("write");
        let loaded = super::read_aof_file(&path).expect("read");
        assert_eq!(loaded, records);

        // Cleanup
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn atomic_aof_save_replaces_a_tmp_named_primary_without_truncating_it() {
        use std::io::Read;

        let dir = fec_mitigation_test_dir("atomic-aof-tmp-primary");
        let path = dir.join("appendonly.tmp");
        let original = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"41".to_vec()],
        }];
        let replacement = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"42".to_vec()],
        }];
        let original_bytes = encode_aof_stream(&original);
        std::fs::write(&path, &original_bytes).expect("write committed AOF");
        let mut previous_file = std::fs::File::open(&path).expect("hold committed file open");

        super::write_aof_file(&path, &replacement).expect("publish replacement AOF");

        let mut previous_bytes = Vec::new();
        previous_file
            .read_to_end(&mut previous_bytes)
            .expect("read the previously committed inode");
        assert_eq!(previous_bytes, original_bytes);
        assert_eq!(
            super::read_aof_file(&path).expect("reload AOF"),
            replacement
        );
    }

    #[test]
    fn atomic_persistence_writes_leave_existing_staging_files_untouched() {
        let dir = fec_mitigation_test_dir("atomic-staging-files");
        let old_staging_paths = [
            "dump.rdb.tmp",
            "appendonly.tmp",
            "appendonly.aof.1.base.rdb.tmp",
            "appendonly.aof.1.incr.rdb.tmp",
            "appendonly.aof.rdb.tmp",
        ];
        for name in old_staging_paths {
            std::fs::write(dir.join(name), b"unrelated existing file")
                .expect("prepare old staging-name collision");
        }
        let entries = vec![RdbEntry {
            db: 0,
            key: b"counter".to_vec(),
            value: RdbValue::String(b"41".to_vec()),
            expire_ms: None,
        }];
        let records = vec![AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        }];
        super::write_rdb_file(&dir.join("dump.rdb"), &entries, &[])
            .expect("write snapshot without reusing an existing sibling");
        super::write_aof_file(&dir.join("appendonly.aof"), &records)
            .expect("write standalone AOF without reusing an existing sibling");
        super::write_aof_manifest_dir(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&encode_rdb(&entries, &[])),
            &records,
        )
        .expect("publish multipart AOF without reusing existing siblings");

        for name in old_staging_paths {
            assert_eq!(
                std::fs::read(dir.join(name)).expect("read pre-existing staging-name file"),
                b"unrelated existing file",
                "the write must preserve {name}",
            );
        }
        assert_eq!(
            super::read_rdb_file(&dir.join("dump.rdb"))
                .expect("reload snapshot")
                .0,
            entries,
        );
        assert_eq!(
            super::read_aof_file(&dir.join("appendonly.aof")).expect("reload standalone AOF"),
            records,
        );
        let loaded = super::read_aof_manifest_dir(&dir.join("appendonly.aof.manifest"))
            .expect("reload multipart AOF");
        assert_eq!(loaded.base_rdb_entries, entries);
        assert_eq!(loaded.records, records);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_staging_retries_files_symlinks_and_directories_without_touching_them() {
        use std::io::Write;
        use std::os::unix::fs::symlink;

        let dir = fec_mitigation_test_dir("atomic-staging-collisions");
        let staging_path = |id| {
            dir.join(format!(
                ".frankenredis-write-{}-{id}.tmp",
                std::process::id()
            ))
        };
        let existing_file = staging_path(0);
        std::fs::write(&existing_file, b"existing staging bytes").expect("prepare file collision");
        let victim = dir.join("other-database.rdb");
        std::fs::write(&victim, b"other committed database").expect("prepare symlink target");
        symlink(&victim, staging_path(1)).expect("prepare symlink collision");
        std::fs::create_dir(staging_path(2)).expect("prepare directory collision");
        // Even when the destination does not exist yet, its own basename must
        // never be used for staging: readers must not observe partial contents.
        let destination = staging_path(3);
        let sequence = std::sync::atomic::AtomicU64::new(0);
        let (temporary, mut file) = super::create_atomic_write_temp(&destination, &sequence)
            .expect("skip occupied names and the destination itself");
        assert_eq!(temporary, staging_path(4));
        assert!(!destination.exists());
        file.write_all(b"new snapshot")
            .expect("write unique staging file");
        file.sync_all().expect("sync unique staging file");
        drop(file);
        std::fs::rename(&temporary, &destination).expect("publish staged snapshot");

        assert_eq!(
            std::fs::read(&existing_file).expect("read existing staging file"),
            b"existing staging bytes",
        );
        assert_eq!(
            std::fs::read(&victim).expect("read other committed database"),
            b"other committed database",
        );
        assert!(
            std::fs::symlink_metadata(staging_path(1))
                .expect("stat preserved symlink")
                .file_type()
                .is_symlink()
        );
        assert!(staging_path(2).is_dir());
        assert_eq!(
            std::fs::read(destination).expect("read replacement"),
            b"new snapshot",
        );
    }

    #[test]
    fn atomic_staging_write_and_sync_failures_preserve_committed_bytes() {
        use std::io::Write;

        let dir = fec_mitigation_test_dir("atomic-staging-failures");
        for name in ["appendonly.tmp", "dump.rdb", "appendonly.aof.manifest"] {
            let path = dir.join(name);
            std::fs::write(&path, b"committed bytes").expect("prepare committed primary");
            for fail_sync in [false, true] {
                let failure_kind = if fail_sync {
                    std::io::ErrorKind::Other
                } else {
                    std::io::ErrorKind::WriteZero
                };
                let error = super::write_file_atomically_with(
                    &path,
                    b"complete replacement before failed fsync",
                    |file| {
                        let staged: &[u8] = if fail_sync {
                            b"complete replacement before failed fsync"
                        } else {
                            b"partial replacement before failed write"
                        };
                        file.write_all(staged)?;
                        assert_eq!(
                            std::fs::read(&path).expect("read primary while replacement is staged"),
                            b"committed bytes",
                        );
                        Err(std::io::Error::new(
                            failure_kind,
                            "injected staging failure",
                        ))
                    },
                    |staged, destination| std::fs::rename(staged, destination),
                )
                .expect_err("uncommitted replacement must not be published");
                let PersistError::Io(error) = error else {
                    panic!("staging must preserve the original I/O error");
                };
                assert_eq!(error.kind(), failure_kind);
                assert_eq!(
                    std::fs::read(&path).expect("read committed primary after failure"),
                    b"committed bytes",
                );
            }
            super::write_rdb_bytes(&path, b"successful retry").expect("retry atomic write");
            assert_eq!(
                std::fs::read(path).expect("read retried write"),
                b"successful retry"
            );
        }
    }

    #[test]
    fn read_aof_file_missing_returns_empty() {
        let path = std::path::Path::new("/tmp/fr_persist_nonexistent_test_file.aof");
        let loaded = super::read_aof_file(path).expect("read missing");
        assert!(loaded.is_empty());
    }

    #[test]
    fn sync_parent_dir_accepts_relative_paths() {
        super::sync_parent_dir(std::path::Path::new("relative-test.aof"))
            .expect("sync relative parent");
    }

    #[test]
    fn aof_manifest_parses_base_history_and_incremental_rows() {
        let manifest = parse_aof_manifest(
            "# generated by Redis\n\
             file appendonly.aof.1.base.rdb seq 1 type b\n\
             file appendonly.aof.2.incr.aof seq 2 type h\n\
             file appendonly.aof.3.incr.aof seq 3 type i\n\
             file appendonly.aof.4.incr.aof seq 4 type i\n",
        )
        .expect("parse manifest");

        let base = manifest.base.as_ref().expect("base entry");
        assert_eq!(base.file_name, "appendonly.aof.1.base.rdb");
        assert_eq!(base.file_seq, 1);
        assert_eq!(base.file_type, AofManifestFileType::Base);
        assert_eq!(manifest.history.len(), 1);
        assert_eq!(manifest.incremental.len(), 2);
        assert_eq!(manifest.curr_base_file_seq, 1);
        assert_eq!(manifest.curr_incr_file_seq, 4);
    }

    #[test]
    fn aof_manifest_long_quoted_filename_decodes_sparse_escape() {
        let mut encoded_name = String::from("append only.");
        encoded_name.push_str(&"a".repeat(768));
        encoded_name.push_str("\\\"");
        encoded_name.push_str(&"b".repeat(128));
        encoded_name.push_str(".aof");
        let input = format!("file \"{encoded_name}\" seq 42 type i\n");

        let manifest = parse_aof_manifest(&input).expect("long quoted manifest entry should parse");
        let entry = manifest
            .incremental
            .first()
            .expect("incremental entry should be present");

        let expected_name = encoded_name.replacen("\\\"", "\"", 1);
        assert_eq!(entry.file_name, expected_name);
        assert_eq!(entry.file_seq, 42);
        assert_eq!(entry.file_type, AofManifestFileType::Incremental);

        // Control-character escapes (like \t) remain rejected by basename validation.
        let control_name = encoded_name.replacen("\\\"", "\\t", 1);
        let control_input = format!("file \"{control_name}\" seq 42 type i\n");
        assert!(matches!(
            parse_aof_manifest(&control_input),
            Err(PersistError::ManifestPathViolation { line: 1, .. })
        ));
    }

    #[test]
    fn aof_manifest_skips_blank_and_comment_lines() {
        let manifest = parse_aof_manifest(
            "# generated by Redis\n\
             \n\
             file appendonly.aof.1.base.rdb seq 1 type b\n\
             \n\
             # history comes before active incrementals\n\
             file appendonly.aof.2.incr.aof seq 2 type h\n\
             file appendonly.aof.3.incr.aof seq 3 type i\n",
        )
        .expect("parse manifest with comments and blanks");

        assert_eq!(
            manifest.base.as_ref().map(|entry| entry.file_name.as_str()),
            Some("appendonly.aof.1.base.rdb")
        );
        assert_eq!(manifest.history.len(), 1);
        assert_eq!(manifest.incremental.len(), 1);
        assert_eq!(manifest.curr_incr_file_seq, 3);
    }

    #[test]
    fn aof_manifest_format_preserves_redis_ordering() {
        let parsed = parse_aof_manifest(
            "file base.aof seq 1 type b\n\
             file old.aof seq 2 type h\n\
             file \"incr 3.aof\" seq 3 type i\n",
        )
        .expect("parse manifest");

        let formatted = format_aof_manifest(&parsed);
        assert_eq!(
            formatted,
            "file base.aof seq 1 type b\n\
             file old.aof seq 2 type h\n\
             file \"incr 3.aof\" seq 3 type i\n"
        );
        assert_eq!(parse_aof_manifest(&formatted).expect("reparse"), parsed);
    }

    #[test]
    fn aof_manifest_replay_entries_exclude_history_and_preserve_replay_order() {
        let manifest = parse_aof_manifest(
            "file base.aof seq 1 type b\n\
             file old-2.aof seq 2 type h\n\
             file incr-3.aof seq 3 type i\n\
             file old-4.aof seq 4 type h\n\
             file incr-5.aof seq 5 type i\n",
        )
        .expect("parse manifest");

        let replay = manifest
            .replay_entries()
            .map(|entry| (entry.file_name.as_str(), entry.file_type))
            .collect::<Vec<_>>();

        assert_eq!(
            replay,
            vec![
                ("base.aof", AofManifestFileType::Base),
                ("incr-3.aof", AofManifestFileType::Incremental),
                ("incr-5.aof", AofManifestFileType::Incremental),
            ],
        );
    }

    #[test]
    fn aof_manifest_replay_entries_allow_incremental_only_and_empty_manifests() {
        let manifest = parse_aof_manifest(
            "file incr-1.aof seq 1 type i\n\
             file incr-2.aof seq 2 type i\n",
        )
        .expect("parse manifest");

        let replay = manifest
            .replay_entries()
            .map(|entry| (entry.file_name.as_str(), entry.file_type))
            .collect::<Vec<_>>();

        assert_eq!(
            replay,
            vec![
                ("incr-1.aof", AofManifestFileType::Incremental),
                ("incr-2.aof", AofManifestFileType::Incremental),
            ],
        );
        assert!(AofManifest::default().replay_entries().next().is_none());
    }

    #[test]
    fn aof_manifest_empty_input_is_rejected_but_missing_file_is_empty() {
        let err = parse_aof_manifest("").expect_err("empty manifest must fail");
        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 0,
                reason: "empty manifest",
            }
        );

        let missing = super::read_aof_manifest_file(std::path::Path::new(
            "/tmp/fr_persist_missing_manifest_for_test.manifest",
        ))
        .expect("missing manifest");
        assert_eq!(missing, AofManifest::default());
        assert!(missing.is_empty());
    }

    #[test]
    fn aof_manifest_rejects_duplicate_base() {
        let err = parse_aof_manifest(
            "file base-1.aof seq 1 type b\n\
             file base-2.aof seq 2 type b\n",
        )
        .expect_err("duplicate base must fail");

        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 2,
                reason: "duplicate base file",
            }
        );
    }

    #[test]
    fn aof_manifest_rejects_path_style_filename() {
        let err = parse_aof_manifest("file ../appendonly.aof seq 1 type b\n")
            .expect_err("path filename must fail");

        assert_eq!(
            err,
            PersistError::ManifestPathViolation {
                line: 1,
                file_name: "../appendonly.aof".to_string(),
            }
        );
    }

    #[test]
    fn aof_manifest_rejects_non_monotonic_incremental_sequences() {
        let err = parse_aof_manifest(
            "file appendonly.aof.3.incr.aof seq 3 type i\n\
             file appendonly.aof.2.incr.aof seq 2 type i\n",
        )
        .expect_err("non-monotonic incr must fail");

        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 2,
                reason: "non-monotonic incremental sequence",
            }
        );
    }

    #[test]
    fn aof_manifest_rejects_malformed_rows() {
        let err =
            parse_aof_manifest("file appendonly.aof seq 1\n").expect_err("missing type must fail");
        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 1,
                reason: "invalid field count",
            }
        );

        let err = parse_aof_manifest("file appendonly.aof seq 01 type i\n")
            .expect_err("leading-zero seq must fail");
        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 1,
                reason: "invalid seq field",
            }
        );

        let err = parse_aof_manifest("file appendonly.aof seq x type i\n")
            .expect_err("nonnumeric seq must fail");
        assert_eq!(
            err,
            PersistError::ManifestParseViolation {
                line: 1,
                reason: "invalid seq field",
            }
        );
    }

    #[test]
    fn read_aof_manifest_dir_loads_base_rdb_and_incr_records() {
        // (frankenredis-nvcby) A redis 7 multi-part AOF (manifest + base.rdb +
        // incr.aof) must load the base RDB snapshot plus the ordered incr
        // command records.
        let dir = std::env::temp_dir().join("fr_persist_multipart_aof_test");
        let _ = std::fs::create_dir_all(&dir);

        // Base RDB carries one key + a FUNCTION library.
        let base_entries = vec![RdbEntry {
            db: 0,
            key: b"base_key".to_vec(),
            value: RdbValue::String(b"base_val".to_vec()),
            expire_ms: None,
        }];
        let lib = b"#!lua name=ml\nredis.register_function('f', function() return 1 end)";
        let base_rdb = encode_rdb_with_functions(&base_entries, &[], &[lib.as_slice()]);
        std::fs::write(dir.join("appendonly.aof.1.base.rdb"), &base_rdb).expect("write base");

        // Incremental AOF: a SET applied on top of the base.
        let incr = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"incr_key".to_vec(), b"incr_val".to_vec()],
        }]);
        std::fs::write(dir.join("appendonly.aof.1.incr.aof"), &incr).expect("write incr");

        let manifest_path = dir.join("appendonly.aof.manifest");
        std::fs::write(
            &manifest_path,
            "file appendonly.aof.1.base.rdb seq 1 type b\n\
             file appendonly.aof.1.incr.aof seq 1 type i\n",
        )
        .expect("write manifest");

        let loaded = super::read_aof_manifest_dir(&manifest_path).expect("load multipart aof");
        assert_eq!(loaded.base_rdb_entries, base_entries);
        assert_eq!(loaded.base_rdb_functions, vec![lib.to_vec()]);
        assert_eq!(
            loaded.records,
            vec![AofRecord {
                argv: vec![b"SET".to_vec(), b"incr_key".to_vec(), b"incr_val".to_vec()],
            }]
        );

        let _ = std::fs::remove_file(dir.join("appendonly.aof.1.base.rdb"));
        let _ = std::fs::remove_file(dir.join("appendonly.aof.1.incr.aof"));
        let _ = std::fs::remove_file(&manifest_path);
    }

    #[test]
    fn write_aof_manifest_dir_round_trips_through_read() {
        // (frankenredis-aofw1) The appendonlydir written by write_aof_manifest_dir
        // must load back through read_aof_manifest_dir: base RDB entries +
        // FUNCTION libs + incr records, intact and in order.
        let dir = std::env::temp_dir().join("fr_persist_aof_write_roundtrip_test");
        let _ = std::fs::remove_dir_all(&dir);

        let base_entries = vec![RdbEntry {
            db: 0,
            key: b"base_key".to_vec(),
            value: RdbValue::String(b"base_val".to_vec()),
            expire_ms: None,
        }];
        let lib = b"#!lua name=ml\nredis.register_function('f', function() return 1 end)";
        let base_rdb = encode_rdb_with_functions(&base_entries, &[], &[lib.as_slice()]);
        let incr = vec![
            AofRecord {
                argv: vec![b"SET".to_vec(), b"incr_key".to_vec(), b"v".to_vec()],
            },
            AofRecord {
                argv: vec![b"DEL".to_vec(), b"base_key".to_vec()],
            },
        ];

        super::write_aof_manifest_dir(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&base_rdb),
            &incr,
        )
        .expect("write appendonlydir");

        // Manifest references both data files, which exist on disk.
        let manifest_path = dir.join("appendonly.aof.manifest");
        assert!(manifest_path.exists());
        assert!(dir.join("appendonly.aof.1.base.rdb").exists());
        assert!(dir.join("appendonly.aof.1.incr.aof").exists());

        let loaded = super::read_aof_manifest_dir(&manifest_path).expect("read back");
        assert_eq!(loaded.base_rdb_entries, base_entries);
        assert_eq!(loaded.base_rdb_functions, vec![lib.to_vec()]);
        assert_eq!(loaded.records, incr);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_aof_rewrite_keeps_both_histories_recoverable() {
        use std::io::Write;

        for rdb_preamble in [false, true] {
            for with_sidecar in [false, true] {
                let dir = fec_mitigation_test_dir(&format!(
                    "background-rewrite-{rdb_preamble}-{with_sidecar}"
                ));
                let manifest_path = dir.join("appendonly.aof.manifest");
                let old_entries = vec![RdbEntry {
                    db: 2,
                    key: b"counter".to_vec(),
                    value: RdbValue::String(b"4".to_vec()),
                    expire_ms: None,
                }];
                let old_records = vec![
                    AofRecord {
                        argv: vec![b"SELECT".to_vec(), b"2".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
                    },
                ];
                if with_sidecar {
                    super::write_aof_manifest_dir_with_sidecar(
                        &dir,
                        "appendonly.aof",
                        1,
                        super::AofBase::Rdb(&encode_rdb(&old_entries, &[])),
                        &old_records,
                        0,
                    )
                    .expect("commit the old generation with sidecars");
                } else {
                    super::write_aof_manifest_dir(
                        &dir,
                        "appendonly.aof",
                        1,
                        super::AofBase::Rdb(&encode_rdb(&old_entries, &[])),
                        &old_records,
                    )
                    .expect("commit the old generation");
                }
                let generation = super::rotate_aof_incremental(&dir, "appendonly.aof", 2)
                    .expect("rotate the parent's append file");
                assert_eq!(generation.sequence, 2);
                let bridge_bytes = std::fs::read(&manifest_path).expect("read bridge manifest");
                let bridge = super::read_aof_manifest_file(&manifest_path).expect("parse bridge");
                assert_eq!(bridge.base.as_ref().expect("old base").file_seq, 1);
                assert_eq!(bridge.incremental.len(), 2);
                if with_sidecar {
                    let key = fr_fec::load_existing_generation_auth_key(&dir)
                        .expect("existing generation key");
                    fr_fec::verify_generation_binding(&manifest_path, &key).expect_err(
                        "old manifest sidecar must lose recovery authority at rotation",
                    );
                }

                let snapshot_entries = vec![RdbEntry {
                    db: 2,
                    key: b"counter".to_vec(),
                    value: RdbValue::String(b"5".to_vec()),
                    expire_ms: None,
                }];
                let snapshot_records = vec![
                    AofRecord {
                        argv: vec![b"SELECT".to_vec(), b"2".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"SET".to_vec(), b"counter".to_vec(), b"5".to_vec()],
                    },
                ];
                let snapshot_bytes = if rdb_preamble {
                    encode_rdb(&snapshot_entries, &[])
                } else {
                    encode_aof_stream(&snapshot_records)
                };
                let base = if rdb_preamble {
                    super::AofBase::Rdb(&snapshot_bytes)
                } else {
                    super::AofBase::Resp(&snapshot_bytes)
                };
                generation
                    .write_base(base, with_sidecar, 1_000)
                    .expect("child stages its snapshot");
                assert_eq!(
                    std::fs::read(&manifest_path).expect("manifest after child"),
                    bridge_bytes,
                    "the child must never publish its snapshot",
                );

                let new_records = vec![
                    AofRecord {
                        argv: vec![b"SELECT".to_vec(), b"2".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"MULTI".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"INCRBY".to_vec(), b"counter".to_vec(), b"6".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"SET".to_vec(), b"binary".to_vec(), b"\0\xff\r\n".to_vec()],
                    },
                    AofRecord {
                        argv: vec![b"EXEC".to_vec()],
                    },
                ];
                let new_bytes = encode_aof_stream(&new_records);
                let mut writer = std::fs::OpenOptions::new()
                    .append(true)
                    .open(generation.incremental_path())
                    .expect("parent's active writer");
                writer
                    .write_all(&new_bytes)
                    .expect("write after the snapshot");
                writer.sync_all().expect("durable pre-publication history");

                let before = super::read_aof_manifest_dir(&manifest_path)
                    .expect("restart while child is running");
                let mut all_records = old_records;
                all_records.extend(new_records.clone());
                assert_eq!(before.base_rdb_entries, old_entries);
                assert_eq!(before.records, all_records);

                let sizes = generation
                    .complete(rdb_preamble, with_sidecar, 2_000)
                    .expect("parent publishes the complete generation");
                assert_eq!(sizes.base_bytes, snapshot_bytes.len() as u64);
                assert_eq!(sizes.incremental_bytes, new_bytes.len() as u64);
                assert_eq!(
                    std::fs::read(generation.incremental_path()).expect("tail after publication"),
                    new_bytes,
                    "publication must not recreate or truncate the active incremental",
                );
                let after = super::read_aof_manifest_dir(&manifest_path)
                    .expect("restart after publication");
                if rdb_preamble {
                    assert_eq!(after.base_rdb_entries, snapshot_entries);
                    assert_eq!(after.records, new_records);
                } else {
                    assert!(after.base_rdb_entries.is_empty());
                    let mut expected = snapshot_records;
                    expected.extend(new_records);
                    assert_eq!(after.records, expected);
                }
                let committed =
                    super::read_aof_manifest_file(&manifest_path).expect("committed manifest");
                assert_eq!(committed.base.expect("new base").file_seq, 2);
                assert_eq!(committed.incremental.len(), 1);
                assert!(dir.join("appendonly.aof.1.base.rdb").is_file());
                assert!(dir.join("appendonly.aof.1.incr.aof").is_file());
                if with_sidecar {
                    let key = fr_fec::load_existing_generation_auth_key(&dir)
                        .expect("generation authentication key");
                    fr_fec::verify_generation_binding(generation.base_path(rdb_preamble), &key)
                        .expect("base sidecar is bound to the child snapshot");
                    fr_fec::verify_generation_binding(&manifest_path, &key)
                        .expect("manifest sidecar is bound to the published generation");
                }
                // An already-open parent writer remains valid after publication.
                let suffix = encode_aof_stream(&[AofRecord {
                    argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
                }]);
                writer.write_all(&suffix).expect("append after publication");
                assert_eq!(
                    std::fs::read(generation.incremental_path())
                        .expect("read continued history")
                        .len(),
                    new_bytes.len() + suffix.len(),
                );
            }
        }
    }

    #[test]
    fn background_aof_rewrite_rejects_missing_base_failed_sync_and_stale_lease() {
        let dir = fec_mitigation_test_dir("background-rewrite-failures");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let base = encode_rdb(&[], &[]);
        super::write_aof_manifest_dir(&dir, "appendonly.aof", 1, super::AofBase::Rdb(&base), &[])
            .expect("old generation");
        let first = super::rotate_aof_incremental(&dir, "appendonly.aof", 2)
            .expect("first rewrite generation");
        let bridge = std::fs::read(&manifest_path).expect("first bridge");
        assert!(matches!(
            first.complete(true, false, 1_000),
            Err(PersistError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert_eq!(
            std::fs::read(&manifest_path).expect("unchanged bridge"),
            bridge
        );
        first
            .write_base(super::AofBase::Rdb(&base), false, 1_000)
            .expect("staged child result");
        let mut sync_attempted = false;
        first
            .complete_with_sync(true, false, 2_000, |_| {
                sync_attempted = true;
                Err(std::io::Error::other("injected incremental fsync failure"))
            })
            .expect_err("unsynced writes cannot become a completed generation");
        assert!(sync_attempted);
        assert_eq!(
            std::fs::read(&manifest_path).expect("unchanged bridge"),
            bridge
        );
        super::read_aof_manifest_dir(&manifest_path).expect("old generation still loads");

        // A failed attempt must not discard earlier incrementals on retry.
        let mut second = None;
        first
            .complete_with_sync(true, false, 3_000, |file| {
                file.sync_all()?;
                second = Some(
                    super::rotate_aof_incremental(&dir, "appendonly.aof", 3)
                        .expect("second rewrite while the first waits for fsync"),
                );
                Ok(())
            })
            .expect_err("lease must be rechecked after blocking I/O");
        let second = second.expect("new rewrite generation");
        let second_bridge = std::fs::read(&manifest_path).expect("second bridge");
        let manifest = super::read_aof_manifest_file(&manifest_path).expect("second manifest");
        assert_eq!(manifest.incremental.len(), 3);
        assert_eq!(manifest.base.expect("old base").file_seq, 1);
        first
            .complete(true, false, 3_000)
            .expect_err("old child cannot publish over a newer rewrite");
        first
            .write_base(super::AofBase::Rdb(&base), false, 3_000)
            .expect_err("an obsolete child cannot replace a base either");
        assert_eq!(
            std::fs::read(&manifest_path).expect("new bridge remains"),
            second_bridge,
        );
        second
            .write_base(super::AofBase::Rdb(&base), false, 3_000)
            .expect("new child result");
        second
            .complete(true, false, 4_000)
            .expect("new generation publishes");
        assert_eq!(
            super::read_aof_manifest_file(&manifest_path)
                .expect("final manifest")
                .curr_base_file_seq,
            3,
        );
    }

    #[test]
    fn background_aof_rewrite_skips_orphans_and_checks_sequence_exhaustion() {
        let dir = fec_mitigation_test_dir("background-rewrite-orphans");
        let orphan_incr = dir.join("appendonly.aof.1.incr.aof");
        let orphan_base = dir.join("appendonly.aof.2.base.aof");
        std::fs::write(&orphan_incr, b"preserved incremental").expect("orphan incremental");
        std::fs::write(&orphan_base, b"preserved base").expect("orphan base");
        let generation = super::rotate_aof_incremental(&dir, "appendonly.aof", 0)
            .expect("reserve an unused generation without a prior manifest");
        assert_eq!(generation.sequence, 3);
        assert_eq!(
            std::fs::read(&orphan_incr).expect("orphan"),
            b"preserved incremental"
        );
        assert_eq!(
            std::fs::read(&orphan_base).expect("orphan"),
            b"preserved base"
        );
        generation
            .write_base(super::AofBase::Resp(&[]), false, 0)
            .expect("empty dataset without AOF enabled");
        assert_eq!(
            generation
                .complete(false, false, 0)
                .expect("empty generation"),
            super::AofRewriteSizes {
                base_bytes: 0,
                incremental_bytes: 0,
            },
        );
        for basename in ["", ".", "..", "../escape", "nested/name", "nested\\name"] {
            assert!(super::rotate_aof_incremental(&dir, basename, 4).is_err());
        }

        let exhausted = fec_mitigation_test_dir("background-rewrite-exhausted");
        let manifest_path = exhausted.join("appendonly.aof.manifest");
        let manifest = format!("file end.incr.aof seq {} type i\n", u64::MAX);
        std::fs::write(&manifest_path, &manifest).expect("exhausted sequence");
        assert!(super::rotate_aof_incremental(&exhausted, "appendonly.aof", 1).is_err());
        assert_eq!(
            std::fs::read_to_string(&manifest_path).expect("unchanged exhausted manifest"),
            manifest,
        );
    }

    #[test]
    fn background_aof_rewrite_preserves_orphaned_recovery_generations() {
        for suffix in ["base.rdb", "base.aof", "incr.aof"] {
            let dir = fec_mitigation_test_dir(&format!("rewrite-recovery-orphan-{suffix}"));
            let orphan = dir.join(format!("appendonly.aof.1.{suffix}"));
            let retained = dir.join("retained-primary");
            let old_bytes = if suffix == "base.rdb" {
                encode_rdb(
                    &[RdbEntry {
                        db: 0,
                        key: b"old".to_vec(),
                        value: RdbValue::String(b"generation".to_vec()),
                        expire_ms: None,
                    }],
                    &[],
                )
            } else {
                encode_aof_stream(&[AofRecord {
                    argv: vec![b"SET".to_vec(), b"old".to_vec(), b"generation".to_vec()],
                }])
            };
            std::fs::write(&orphan, &old_bytes).expect("old primary");
            let auth_key = fr_fec::load_or_create_generation_auth_key(&dir).expect("auth key");
            fr_fec::write_generation_bound_sidecar(&orphan, "state", 8, 512, None, &auth_key, 1)
                .expect("authenticate old generation");
            let (envelope_path, symbols_path) = fr_fec::sidecar_paths(&orphan);
            let evidence = [
                fr_fec::generation_path(&orphan),
                envelope_path,
                symbols_path,
            ]
            .map(|path| {
                let bytes = std::fs::read(&path).expect("recovery evidence");
                (path, bytes)
            });
            std::fs::rename(&orphan, &retained).expect("retain missing primary's bytes");

            let generation = super::rotate_aof_incremental(&dir, "appendonly.aof", 1)
                .expect("reserve a fresh sequence without reviving old authority");
            assert_eq!(generation.sequence, 2, "orphaned {suffix} authority");
            assert_eq!(
                std::fs::read(generation.incremental_path()).expect("new incremental"),
                Vec::<u8>::new(),
            );
            generation
                .write_base(super::AofBase::Resp(&[]), false, 2)
                .expect("write empty current dataset");
            generation
                .complete(false, false, 3)
                .expect("publish current generation");
            let loaded = super::read_aof_manifest_dir(&dir.join("appendonly.aof.manifest"))
                .expect("reload current generation");
            assert!(loaded.records.is_empty());
            assert!(loaded.base_rdb_entries.is_empty());
            let error = super::recover_aof_artifact_in_place_verified(&orphan, 4)
                .expect_err("missing historical primary stays missing");
            assert!(error.contains("missing primary artifact"), "{error}");
            assert!(!orphan.exists());
            assert_eq!(
                std::fs::read(&retained).expect("retained primary"),
                old_bytes
            );
            for (path, bytes) in evidence {
                assert_eq!(
                    std::fs::read(path).expect("retained recovery evidence"),
                    bytes
                );
            }
        }
    }

    #[test]
    fn background_aof_rewrite_does_not_reuse_exhausted_recovery_sequence() {
        let dir = fec_mitigation_test_dir("rewrite-recovery-exhausted");
        let orphan = dir.join(format!("appendonly.aof.{}.incr.aof", u64::MAX));
        let generation_path = fr_fec::generation_path(&orphan);
        // Unreadable or incomplete metadata still reserves the name. Parsing it
        // is unnecessary and must not turn corrupt evidence into a free slot.
        let evidence = b"incomplete generation record";
        std::fs::write(&generation_path, evidence).expect("retain generation metadata");
        let error = super::rotate_aof_incremental(&dir, "appendonly.aof", u64::MAX)
            .expect_err("occupied maximum sequence must not wrap or be reused");
        assert!(matches!(
            error,
            PersistError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        assert!(!orphan.exists());
        assert!(!dir.join("appendonly.aof.manifest").exists());
        assert_eq!(
            std::fs::read(generation_path).expect("unchanged generation evidence"),
            evidence,
        );
    }

    #[test]
    fn resp_aof_bases_keep_format_records_and_sidecars() {
        for with_sidecars in [false, true] {
            for empty in [false, true] {
                let dir = fec_mitigation_test_dir(&format!("resp-base-{with_sidecars}-{empty}"));
                let base_records = if empty {
                    Vec::new()
                } else {
                    vec![
                        AofRecord {
                            argv: vec![b"SELECT".to_vec(), b"3".to_vec()],
                        },
                        AofRecord {
                            argv: vec![
                                b"SET".to_vec(),
                                b"binary".to_vec(),
                                b"\x00\xff\r\n".to_vec(),
                            ],
                        },
                    ]
                };
                let base_bytes = encode_aof_stream(&base_records);
                let incremental = vec![AofRecord {
                    argv: vec![b"SELECT".to_vec(), b"0".to_vec()],
                }];
                let base = super::AofBase::Resp(&base_bytes);
                if with_sidecars {
                    super::write_aof_manifest_dir_with_sidecar(
                        &dir,
                        "appendonly.aof",
                        7,
                        base,
                        &incremental,
                        1_000,
                    )
                    .expect("publish RESP base with sidecars");
                } else {
                    super::write_aof_manifest_dir(&dir, "appendonly.aof", 7, base, &incremental)
                        .expect("publish RESP base");
                }
                let manifest_path = dir.join("appendonly.aof.manifest");
                let manifest = super::read_aof_manifest_file(&manifest_path)
                    .expect("read RESP generation manifest");
                assert_eq!(
                    manifest.base.as_ref().expect("base entry").file_name,
                    "appendonly.aof.7.base.aof"
                );
                let base_path = dir.join("appendonly.aof.7.base.aof");
                assert_eq!(
                    std::fs::read(&base_path).expect("read RESP base bytes"),
                    base_bytes
                );
                assert!(!dir.join("appendonly.aof.7.base.rdb").exists());
                let loaded = super::read_aof_manifest_dir(&manifest_path)
                    .expect("read RESP base and incremental");
                assert!(loaded.base_rdb_entries.is_empty());
                assert!(loaded.base_rdb_functions.is_empty());
                let mut expected = base_records;
                expected.extend(incremental);
                assert_eq!(loaded.records, expected);
                if with_sidecars {
                    let (manifest_envelope, manifest_symbols) =
                        fr_fec::sidecar_paths(&manifest_path);
                    assert!(manifest_envelope.is_file() && manifest_symbols.is_file());
                    if !empty {
                        let (base_envelope, base_symbols) = fr_fec::sidecar_paths(&base_path);
                        assert!(base_envelope.is_file() && base_symbols.is_file());
                    }
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn aof_manifest_directory_sync_failure_preserves_previous_generation() {
        use std::os::unix::fs::MetadataExt;

        let root = fec_mitigation_test_dir("manifest-directory-sync");
        let dir = root.join("appendonlydir");
        let previous_entries = vec![RdbEntry {
            db: 0,
            key: b"counter".to_vec(),
            value: RdbValue::String(b"10".to_vec()),
            expire_ms: None,
        }];
        let previous_incremental = vec![AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        }];
        super::write_aof_manifest_dir(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&encode_rdb(&previous_entries, &[])),
            &previous_incremental,
        )
        .expect("commit initial generation");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let previous_manifest = std::fs::read(&manifest_path).expect("read initial manifest");

        // Stage a replacement as the writer does: the files have been synced
        // and renamed, but their containing directory has not yet been synced.
        let next_entries = vec![RdbEntry {
            db: 0,
            key: b"counter".to_vec(),
            value: RdbValue::String(b"11".to_vec()),
            expire_ms: None,
        }];
        let next_incremental = vec![AofRecord {
            argv: vec![b"INCRBY".to_vec(), b"counter".to_vec(), b"5".to_vec()],
        }];
        super::write_file_atomically_without_dir_sync(
            &dir.join("appendonly.aof.2.base.rdb"),
            &encode_rdb(&next_entries, &[]),
        )
        .expect("stage replacement base");
        super::write_file_atomically_without_dir_sync(
            &dir.join("appendonly.aof.2.incr.aof"),
            &encode_aof_stream(&next_incremental),
        )
        .expect("stage replacement incremental file");
        let next_manifest = b"file appendonly.aof.2.base.rdb seq 2 type b\n\
                              file appendonly.aof.2.incr.aof seq 2 type i\n";
        let expected_directory = std::fs::metadata(&dir).expect("stat generation directory");
        let mut barrier_reached = false;
        let error =
            super::publish_aof_manifest(&dir, "appendonly.aof", next_manifest, |directory| {
                barrier_reached = true;
                let actual = directory.metadata().expect("stat sync target");
                assert!(actual.is_dir());
                assert_eq!(
                    (actual.dev(), actual.ino()),
                    (expected_directory.dev(), expected_directory.ino()),
                    "the barrier must sync appendonlydir, not its parent",
                );
                assert_eq!(
                    std::fs::read(&manifest_path).expect("read manifest before barrier"),
                    previous_manifest,
                    "manifest replacement must follow the data-directory barrier",
                );
                Err(std::io::Error::other("injected directory fsync failure"))
            })
            .expect_err("a failed data-directory barrier must abort publication");
        assert!(barrier_reached);
        assert!(matches!(error, PersistError::Io(_)));
        assert_eq!(
            std::fs::read(&manifest_path).expect("read manifest after failure"),
            previous_manifest,
        );
        let loaded = super::read_aof_manifest_dir(&manifest_path)
            .expect("the previously committed generation remains loadable");
        assert_eq!(loaded.base_rdb_entries, previous_entries);
        assert_eq!(loaded.records, previous_incremental);

        super::publish_aof_manifest(
            &dir,
            "appendonly.aof",
            next_manifest,
            std::fs::File::sync_all,
        )
        .expect("retry after restoring directory fsync");
        let loaded = super::read_aof_manifest_dir(&manifest_path)
            .expect("load the complete replacement generation");
        assert_eq!(loaded.base_rdb_entries, next_entries);
        assert_eq!(loaded.records, next_incremental);
    }

    #[test]
    fn aof_manifest_fuzz_corpus_seeds_parse_or_reject_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let corpus_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/corpus/fuzz_aof_manifest_parser");
        assert!(
            corpus_root.exists(),
            "fuzz corpus dir {} not present",
            corpus_root.display()
        );

        let mut seed_paths = std::fs::read_dir(&corpus_root)
            .map_err(|err| format!("read corpus dir {}: {err}", corpus_root.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        seed_paths.sort();
        seed_paths.retain(|path| path.is_file());
        assert!(
            seed_paths.len() >= 10,
            "expected at least 10 AOF manifest parser fuzz seeds, found {}",
            seed_paths.len()
        );

        for path in seed_paths {
            let bytes = std::fs::read(&path)
                .map_err(|err| format!("read seed {}: {err}", path.display()))?;
            if bytes.len() > 1_000_000 {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };

            if let Ok(manifest) = parse_aof_manifest(text) {
                let formatted = format_aof_manifest(&manifest);
                assert_eq!(
                    parse_aof_manifest(&formatted).map_err(|err| format!(
                        "reparse formatted seed {}: {err:?}",
                        path.display()
                    ))?,
                    manifest,
                    "formatted manifest did not round-trip for {}",
                    path.display()
                );
            }
        }
        Ok(())
    }

    // ── RDB tests ────────────────────────────────────────────────────

    use super::{
        CompactRdbThresholds, RDB_CHECKSUM_LEN, RDB_OPCODE_AUX, RDB_OPCODE_EOF,
        RDB_OPCODE_EXPIRETIME_MS, RDB_OPCODE_FUNCTION2, RDB_OPCODE_RESIZEDB, RDB_OPCODE_SELECTDB,
        RDB_TYPE_HASH, RDB_TYPE_HASH_LISTPACK, RDB_TYPE_HASH_WITH_TTLS, RDB_TYPE_LIST,
        RDB_TYPE_LIST_QUICKLIST_2, RDB_TYPE_SET, RDB_TYPE_SET_INTSET, RDB_TYPE_SET_LISTPACK,
        RDB_TYPE_STRING, RDB_TYPE_ZSET, RDB_TYPE_ZSET_2, RDB_TYPE_ZSET_LISTPACK, RdbEncodeOptions,
        RdbEntry, RdbStreamConsumer, RdbStreamConsumerGroup, RdbStreamMetadata,
        RdbStreamPendingEntry, RdbValue, UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3, crc64_redis,
        decimal_i64_bytes, decode_intset_values, decode_rdb, decode_rdb_prefix,
        encode_compact_set_intset, encode_hash_listpack_blob, encode_hash_listpack_blob_borrowed,
        encode_hash_listpack_blob_from_iter, encode_listpack_strings_blob, encode_rdb,
        encode_rdb_entry, encode_rdb_with_functions, encode_rdb_with_options,
        encode_set_listpack_blob, encode_set_listpack_blob_borrowed,
        encode_set_listpack_blob_from_iter, encode_zset_listpack_blob_borrowed,
        encode_zset_listpack_blob_from_sorted_iter, lzf_compress, lzf_decompress,
        rdb_decode_string, rdb_encode_length, rdb_encode_string,
    };

    fn append_rdb_checksum(encoded: &mut Vec<u8>) {
        let checksum = crc64_redis(encoded);
        encoded.extend_from_slice(&checksum.to_le_bytes());
    }

    fn rdb_encode_raw_stream_id(buf: &mut Vec<u8>, ms: u64, seq: u64) {
        buf.extend_from_slice(&ms.to_be_bytes());
        buf.extend_from_slice(&seq.to_be_bytes());
    }

    fn rdb_encode_millisecond_time(buf: &mut Vec<u8>, ms: u64) {
        buf.extend_from_slice(&ms.to_le_bytes());
    }

    fn encode_single_raw_rdb_entry(type_byte: u8, key: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut encoded = b"REDIS0011".to_vec();
        encoded.push(RDB_OPCODE_SELECTDB);
        rdb_encode_length(&mut encoded, 0);
        encoded.push(RDB_OPCODE_RESIZEDB);
        rdb_encode_length(&mut encoded, 1);
        rdb_encode_length(&mut encoded, 0);
        encoded.push(type_byte);
        rdb_encode_string(&mut encoded, key);
        encoded.extend_from_slice(payload);
        encoded.push(RDB_OPCODE_EOF);
        append_rdb_checksum(&mut encoded);
        encoded
    }

    #[test]
    fn borrowed_string_entries_encode_like_generic_rdb_entries() {
        let entries = vec![
            RdbEntry {
                db: 2,
                key: b"z".to_vec(),
                value: RdbValue::String(b"last".to_vec()),
                expire_ms: Some(55),
            },
            RdbEntry {
                db: 0,
                key: b"a".to_vec(),
                value: RdbValue::String(b"first".to_vec()),
                expire_ms: None,
            },
            RdbEntry {
                db: 2,
                key: b"m".to_vec(),
                value: RdbValue::String(b"middle".to_vec()),
                expire_ms: None,
            },
        ];
        let mut refs: Vec<crate::RdbStringEntryRef<'_>> = entries
            .iter()
            .map(|entry| {
                let RdbValue::String(value) = &entry.value else {
                    unreachable!("test entries are string-only");
                };
                crate::RdbStringEntryRef {
                    db: entry.db,
                    key: &entry.key,
                    value,
                    expire_ms: entry.expire_ms,
                }
            })
            .collect();
        refs.sort_unstable_by(|left, right| {
            left.db.cmp(&right.db).then_with(|| left.key.cmp(right.key))
        });

        let aux = [("redis-ver", "7.2.4"), ("frankenredis", "true")];
        let lib = b"#!lua name=borrowed\nredis.register_function('bf', function() return 1 end)";
        let functions = [lib.as_slice()];

        assert_eq!(
            crate::encode_rdb_string_entries_with_functions(&refs, &aux, &functions),
            encode_rdb_with_functions(&entries, &aux, &functions)
        );
    }

    #[cfg(feature = "upstream-stream-rdb")]
    struct ManagedRedis {
        child: std::process::Child,
    }

    #[cfg(feature = "upstream-stream-rdb")]
    impl Drop for ManagedRedis {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(feature = "upstream-stream-rdb")]
    fn project_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(std::path::Path::parent)
            .expect("manifest has workspace root")
            .to_path_buf()
    }

    #[cfg(feature = "upstream-stream-rdb")]
    fn pick_free_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        listener.local_addr().expect("local addr").port()
    }

    #[cfg(feature = "upstream-stream-rdb")]
    fn wait_for_redis_cli(redis_cli: &std::path::Path, port: u16) -> bool {
        let port = port.to_string();
        for _ in 0..100 {
            if let Ok(output) = std::process::Command::new(redis_cli)
                .args(["-h", "127.0.0.1", "-p", port.as_str(), "--raw", "PING"])
                .output()
                && output.status.success()
                && output.stdout.starts_with(b"PONG")
            {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[cfg(feature = "upstream-stream-rdb")]
    fn redis_cli_output(redis_cli: &std::path::Path, port: u16, argv: &[&str]) -> String {
        let port = port.to_string();
        let output = std::process::Command::new(redis_cli)
            .args(["-h", "127.0.0.1", "-p", port.as_str(), "--raw"])
            .args(argv)
            .output()
            .expect("run redis-cli");
        assert!(
            output.status.success(),
            "redis-cli {:?} failed: {}",
            argv,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("redis-cli stdout is utf8")
    }

    #[test]
    fn lzf_decompresses_literal_runs() {
        let compressed = [4, b'h', b'e', b'l', b'l', b'o'];
        let decompressed = lzf_decompress(&compressed, 5).expect("literal decode");
        assert_eq!(decompressed, b"hello");
    }

    #[test]
    fn lzf_decompress_never_panics_on_adversarial_input() {
        // lzf_decompress parses UNTRUSTED bytes (RESTORE payloads, RDB string
        // fields). A crafted corrupt stream — truncated control/backref bytes,
        // a back-reference pointing before the output start, an over-long copy,
        // or a literal run that overruns the input — must be REJECTED (None),
        // never panic (a panic here is a remote DoS). Regression guard for the
        // bounds discipline (all reads via get()?/checked_add + the
        // backref > output.len() check) and the 512MB OOM cap. (frankenredis-lzfadv)
        let cases: &[&[u8]] = &[
            &[],                                               // empty
            &[0x04, b'h', b'i'], // literal run wants 5 bytes, only 2 present
            &[0x1F],             // literal ctrl, no payload
            &[0x20, 0x00],       // backref=1 into empty output
            &[0xE0, 0x00],       // copy_len=9 marker, truncated backref
            &[0xE0, 0xFF],       // copy_len extended, no backref byte
            &[0xFF, 0xFF, 0xFF], // max ctrl, backref far past output start
            &[0x04, b'a', b'b', b'c', b'd', b'e', 0x20, 0x00], // literal then bad backref
        ];
        for c in cases {
            for &elen in &[0usize, 1, 5, 64, 1_000_000, 600_000_000, usize::MAX] {
                // Contract: returns Some/None, NEVER panics, NEVER over-allocates.
                let _ = lzf_decompress(c, elen);
            }
        }
        // Oversized expected_len is rejected outright (OOM guard).
        assert!(lzf_decompress(&[0x00, b'x'], 600_000_000).is_none());
        // Back-reference before output start → None, not an arithmetic underflow.
        assert!(lzf_decompress(&[0x20, 0x00], 4).is_none());
    }

    #[test]
    fn lzf_decompress_chunked_matches_bytewise_and_reports_ab_ratio() {
        // Byte-at-a-time reference (the pre-chunk back-reference path), used as
        // the equivalence oracle and A/B baseline. (frankenredis-5boi9)
        fn ref_decompress(input: &[u8], expected_len: usize) -> Option<Vec<u8>> {
            let mut output = Vec::with_capacity(expected_len.min(8192));
            let mut cursor = 0usize;
            while cursor < input.len() && output.len() < expected_len {
                let ctrl = usize::from(*input.get(cursor)?);
                cursor += 1;
                if ctrl < 32 {
                    let literal_len = ctrl + 1;
                    let end = cursor.checked_add(literal_len)?;
                    output.extend_from_slice(input.get(cursor..end)?);
                    cursor = end;
                    continue;
                }
                let mut copy_len = (ctrl >> 5) + 2;
                if copy_len == 9 {
                    copy_len = copy_len.checked_add(usize::from(*input.get(cursor)?))?;
                    cursor += 1;
                }
                let backref_low = usize::from(*input.get(cursor)?);
                cursor += 1;
                let backref = (((ctrl & 0x1F) << 8) | backref_low) + 1;
                if backref > output.len() {
                    return None;
                }
                let copy_start = output.len() - backref;
                for idx in 0..copy_len {
                    let byte = *output.get(copy_start + idx)?;
                    output.push(byte);
                }
            }
            if cursor == input.len() && output.len() == expected_len {
                Some(output)
            } else {
                None
            }
        }

        // Backref-heavy + overlapping-run payloads: long repeats (RLE-like) and
        // periodic patterns compress to many back-references.
        let payloads: Vec<Vec<u8>> = vec![
            vec![b'a'; 4096],
            b"abcabcabcabc".iter().copied().cycle().take(8192).collect(),
            b"the quick brown fox "
                .iter()
                .copied()
                .cycle()
                .take(16384)
                .collect(),
            {
                let mut v = Vec::new();
                for i in 0..4000u32 {
                    v.extend_from_slice(&(i % 7).to_le_bytes());
                }
                v
            },
        ];
        let mut compressed_set = Vec::new();
        for p in &payloads {
            let c = lzf_compress(p, p.len().saturating_sub(1)).expect("payload should compress");
            // equivalence: chunked == bytewise == original
            let chunked = lzf_decompress(&c, p.len()).expect("chunked decode");
            let bytewise = ref_decompress(&c, p.len()).expect("bytewise decode");
            assert_eq!(chunked, *p, "chunked round-trip");
            assert_eq!(chunked, bytewise, "chunked != bytewise");
            compressed_set.push((c, p.len()));
        }

        // A/B over the backref-heavy compressed set.
        let reps = 20000;
        let t0 = std::time::Instant::now();
        let mut acc = 0usize;
        for _ in 0..reps {
            for (c, len) in &compressed_set {
                acc =
                    acc.wrapping_add(ref_decompress(std::hint::black_box(c), *len).unwrap().len());
            }
        }
        let bytewise_ns = t0.elapsed().as_nanos().max(1);
        std::hint::black_box(acc);
        let t1 = std::time::Instant::now();
        let mut acc2 = 0usize;
        for _ in 0..reps {
            for (c, len) in &compressed_set {
                acc2 =
                    acc2.wrapping_add(lzf_decompress(std::hint::black_box(c), *len).unwrap().len());
            }
        }
        let chunked_ns = t1.elapsed().as_nanos().max(1);
        std::hint::black_box(acc2);
        let ratio = bytewise_ns as f64 / chunked_ns as f64;
        println!(
            "LZF decompress A/B (4 backref-heavy payloads x{reps}): bytewise={bytewise_ns}ns chunked={chunked_ns}ns ratio={ratio:.2}x"
        );
    }

    #[test]
    fn lzf_decompresses_back_references() {
        let compressed = [2, b'a', b'b', b'c', 0x20, 0x02];
        let decompressed = lzf_decompress(&compressed, 6).expect("backref decode");
        assert_eq!(decompressed, b"abcabc");
    }

    #[test]
    fn rdb_round_trip_string() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"hello".to_vec(),
            value: RdbValue::String(b"world".to_vec()),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _aux) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_with_expiry() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"temp".to_vec(),
            value: RdbValue::String(b"val".to_vec()),
            expire_ms: Some(1_700_000_000_000),
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_list() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"mylist".to_vec(),
            value: RdbValue::List(vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn quicklist2_memoized_matches_two_walk_orig_byte_for_byte() {
        // (cc_fr) The memoized `encode_compact_list_quicklist2` (one length pass) MUST emit
        // the EXACT bytes the two-walk original did — a divergence would corrupt DUMP/RDB
        // list payloads. Cover the shapes that drive the node-boundary + PLAIN/PACKED logic:
        // integer items (parse succeeds), short strings, long strings (parse rejects on
        // len>=21), an empty list (None), a single item, exactly-at-budget splits, and an
        // over-budget (>list_max_listpack_size, <1 GiB) item that must become its own node.
        use super::{
            CompactRdbThresholds, encode_compact_list_quicklist2_new,
            encode_compact_list_quicklist2_orig,
        };
        let th = CompactRdbThresholds::default();
        let ints: Vec<Vec<u8>> = (0..5000)
            .map(|i| (i * 37 - 9000).to_string().into_bytes())
            .collect();
        let shorts: Vec<Vec<u8>> = (0..5000).map(|i| format!("e{i}").into_bytes()).collect();
        let longs: Vec<Vec<u8>> = (0..400)
            .map(|i| vec![b'a' + (i % 26) as u8; 50 + (i % 40)])
            .collect();
        let mixed: Vec<Vec<u8>> = (0..3000)
            .map(|i| {
                if i % 2 == 0 {
                    i.to_string().into_bytes()
                } else {
                    format!("member:{i:04}").into_bytes()
                }
            })
            .collect();
        let over_budget = vec![
            b"small".to_vec(),
            vec![b'Z'; th.list_max_listpack_size + 500], // > budget, < 1 GiB
            b"tail".to_vec(),
        ];
        let cases: Vec<Vec<Vec<u8>>> = vec![
            Vec::new(),
            vec![b"solo".to_vec()],
            ints,
            shorts,
            longs,
            mixed,
            over_budget,
        ];
        for items in &cases {
            assert_eq!(
                encode_compact_list_quicklist2_new(items, &th),
                encode_compact_list_quicklist2_orig(items, &th),
                "quicklist2 memoized vs orig diverged for {}-item list",
                items.len()
            );
        }
    }

    #[test]
    fn large_list_rdb_uses_multinode_quicklist2_not_legacy() {
        use super::{
            CompactRdbThresholds, encode_compact_list_quicklist2, encode_listpack_strings_blob,
            rdb_decode_length, rdb_encode_length, rdb_encode_string,
        };
        let th = CompactRdbThresholds::default();
        // > one 8 KiB listpack node, no single oversized element.
        let items: Vec<Vec<u8>> = (0..10000).map(|i| format!("e{i}").into_bytes()).collect();
        let payload = encode_compact_list_quicklist2(&items, &th)
            .expect("large all-small-item list must encode as QUICKLIST_2 (not fall back to None)");
        let (node_count, _) = rdb_decode_length(&payload).expect("node count");
        assert!(
            node_count > 1,
            "expected multiple PACKED nodes, got {node_count}"
        );
        // Small list → exactly one node.
        let small =
            encode_compact_list_quicklist2(&[b"a".to_vec(), b"b".to_vec(), b"c".to_vec()], &th)
                .expect("small list encodes");
        assert_eq!(rdb_decode_length(&small).unwrap().0, 1);

        let mixed_thresholds = CompactRdbThresholds {
            list_max_listpack_size: 13,
            ..CompactRdbThresholds::default()
        };
        let plain = b"plain-payload!".to_vec();
        let mixed = encode_compact_list_quicklist2(
            &[b"a".to_vec(), b"b".to_vec(), plain.clone(), b"c".to_vec()],
            &mixed_thresholds,
        )
        .expect("mixed quicklist2 encodes");
        let first_reference =
            encode_listpack_strings_blob(&[b"a".as_slice(), b"b".as_slice()]).unwrap();
        let middle_reference = encode_listpack_strings_blob(&[plain.as_slice()]).unwrap();
        let last_reference = encode_listpack_strings_blob(&[b"c".as_slice()]).unwrap();
        let mut expected = Vec::new();
        rdb_encode_length(&mut expected, 3);
        rdb_encode_length(&mut expected, 2);
        rdb_encode_string(&mut expected, &first_reference);
        rdb_encode_length(&mut expected, 2);
        rdb_encode_string(&mut expected, &middle_reference);
        rdb_encode_length(&mut expected, 2);
        rdb_encode_string(&mut expected, &last_reference);
        assert_eq!(mixed, expected);

        let (node_count, mut cursor) = rdb_decode_length(&mixed).expect("mixed node count");
        assert_eq!(node_count, 3);
        let (first_container, consumed) =
            rdb_decode_length(&mixed[cursor..]).expect("first container");
        cursor += consumed;
        assert_eq!(first_container, 2);
        let (first_node, consumed) = rdb_decode_string(&mixed[cursor..]).expect("first node");
        cursor += consumed;
        assert_eq!(
            crate::listpack::decode_listpack(&first_node).expect("first packed node"),
            vec![
                crate::listpack::ListpackEntry::String(b"a".to_vec()),
                crate::listpack::ListpackEntry::String(b"b".to_vec()),
            ]
        );
        let (plain_container, consumed) =
            rdb_decode_length(&mixed[cursor..]).expect("middle container");
        cursor += consumed;
        assert_eq!(plain_container, 2);
        let (plain_node, consumed) = rdb_decode_string(&mixed[cursor..]).expect("middle node");
        cursor += consumed;
        assert_eq!(
            crate::listpack::decode_listpack(&plain_node).expect("middle packed node"),
            vec![crate::listpack::ListpackEntry::String(plain)]
        );
        let (last_container, consumed) =
            rdb_decode_length(&mixed[cursor..]).expect("last container");
        cursor += consumed;
        assert_eq!(last_container, 2);
        let (last_node, consumed) = rdb_decode_string(&mixed[cursor..]).expect("last node");
        cursor += consumed;
        assert_eq!(
            crate::listpack::decode_listpack(&last_node).expect("last packed node"),
            vec![crate::listpack::ListpackEntry::String(b"c".to_vec())]
        );
        assert_eq!(cursor, mixed.len());

        // Full RDB round-trip through the canonical QUICKLIST_2 path is byte-faithful.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"big".to_vec(),
            value: RdbValue::List(items),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_set() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"myset".to_vec(),
            value: RdbValue::Set(vec![b"x".to_vec(), b"y".to_vec()]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_hash() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"myhash".to_vec(),
            value: RdbValue::Hash(vec![
                (b"f1".to_vec(), b"v1".to_vec()),
                (b"f2".to_vec(), b"v2".to_vec()),
            ]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_sorted_set() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"myzset".to_vec(),
            value: RdbValue::SortedSet(vec![(b"alice".to_vec(), 1.5), (b"bob".to_vec(), 2.0)]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_aux_fields() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"k".to_vec(),
            value: RdbValue::String(b"v".to_vec()),
            expire_ms: None,
        }];
        let aux = [("redis-ver", "7.0.0"), ("ctime", "1700000000")];
        let encoded = encode_rdb(&entries, &aux);
        let (decoded, aux_map) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
        assert_eq!(aux_map.get("redis-ver").map(String::as_str), Some("7.0.0"));
        assert_eq!(aux_map.get("ctime").map(String::as_str), Some("1700000000"));
    }

    #[test]
    fn rdb_opcode_contract_decodes_selectdb_resizedb_expiry_and_aux() {
        let entries = vec![RdbEntry {
            db: 7,
            key: b"contract-key".to_vec(),
            value: RdbValue::String(b"contract-value".to_vec()),
            expire_ms: Some(1_700_000_001_234),
        }];
        let encoded = encode_rdb(&entries, &[("future-aux-field", "ignored-safely")]);

        assert!(encoded.contains(&RDB_OPCODE_AUX));
        assert!(encoded.contains(&RDB_OPCODE_SELECTDB));
        assert!(encoded.contains(&RDB_OPCODE_RESIZEDB));
        assert!(encoded.contains(&RDB_OPCODE_EXPIRETIME_MS));

        let decoded = decode_rdb_prefix(&encoded).expect("required RDB opcodes must decode");
        assert_eq!(decoded.consumed, encoded.len());
        assert_eq!(decoded.entries, entries);
        assert_eq!(
            decoded.aux.get("future-aux-field").map(String::as_str),
            Some("ignored-safely")
        );
    }

    #[test]
    fn rdb_function2_opcode_is_captured_and_keys_still_load() {
        // Regression: a dump containing a FUNCTION library (RDB_OPCODE_FUNCTION2,
        // emitted by redis 7.0+ at the head of the file) used to fall through to
        // the fail-closed arm and discard the ENTIRE keyspace. The library
        // payload must be captured and the keys that follow must still decode.
        let lib_a = b"#!lua name=liba\nredis.register_function('fa', function() return 1 end)";
        let lib_b = b"#!lua name=libb\nredis.register_function('fb', function() return 2 end)";

        let mut encoded = Vec::new();
        encoded.extend_from_slice(b"REDIS0011");
        // Functions are written before any SELECTDB / keys, one opcode each.
        encoded.push(RDB_OPCODE_FUNCTION2);
        rdb_encode_string(&mut encoded, lib_a);
        encoded.push(RDB_OPCODE_FUNCTION2);
        rdb_encode_string(&mut encoded, lib_b);
        // A normal key after the function payloads.
        encoded.push(RDB_OPCODE_SELECTDB);
        rdb_encode_length(&mut encoded, 0);
        encoded.push(RDB_TYPE_STRING);
        rdb_encode_string(&mut encoded, b"survivor");
        rdb_encode_string(&mut encoded, b"value");
        encoded.push(RDB_OPCODE_EOF);
        append_rdb_checksum(&mut encoded);

        let decoded = decode_rdb_prefix(&encoded).expect("FUNCTION2 dump must load, not abort");
        assert_eq!(decoded.consumed, encoded.len());
        assert_eq!(
            decoded.functions,
            vec![lib_a.to_vec(), lib_b.to_vec()],
            "both library payloads must be captured in file order"
        );
        assert_eq!(
            decoded.entries,
            vec![RdbEntry {
                db: 0,
                key: b"survivor".to_vec(),
                value: RdbValue::String(b"value".to_vec()),
                expire_ms: None,
            }],
            "keys following the function payloads must survive the load"
        );
    }

    #[test]
    fn encode_rdb_with_functions_round_trips_through_decode() {
        // The FUNCTION2 records the encoder emits must decode back to the same
        // library payloads (and the keyspace must be intact) — the basis for
        // persisting functions across a save/load cycle.
        let lib = b"#!lua name=rt\nredis.register_function('g', function() return 9 end)";
        let entries = vec![RdbEntry {
            db: 0,
            key: b"k".to_vec(),
            value: RdbValue::String(b"v".to_vec()),
            expire_ms: None,
        }];
        let encoded = encode_rdb_with_functions(&entries, &[], &[lib.as_slice()]);
        let decoded = decode_rdb_prefix(&encoded).expect("round-trip decode");
        assert_eq!(decoded.consumed, encoded.len());
        assert_eq!(decoded.functions, vec![lib.to_vec()]);
        assert_eq!(decoded.entries, entries);
    }

    #[test]
    fn rdb_aux_contract_preserves_unknown_and_non_utf8_fields() {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(b"REDIS0011");
        encoded.push(RDB_OPCODE_AUX);
        rdb_encode_string(&mut encoded, b"unknown-compatible-aux");
        rdb_encode_string(&mut encoded, b"preserved");
        encoded.push(RDB_OPCODE_AUX);
        rdb_encode_string(&mut encoded, b"\xFFbinary-key");
        rdb_encode_string(&mut encoded, b"\xFFbinary-value");
        encoded.push(RDB_OPCODE_EOF);
        append_rdb_checksum(&mut encoded);

        let decoded = decode_rdb_prefix(&encoded).expect("unknown AUX must be safe");
        let lossy_key = String::from_utf8_lossy(b"\xFFbinary-key").into_owned();
        let lossy_value = String::from_utf8_lossy(b"\xFFbinary-value").into_owned();

        assert_eq!(decoded.entries, Vec::new());
        assert_eq!(
            decoded
                .aux
                .get("unknown-compatible-aux")
                .map(String::as_str),
            Some("preserved")
        );
        assert_eq!(decoded.aux.get(&lossy_key), Some(&lossy_value));
    }

    #[test]
    fn rdb_rejects_unknown_mandatory_opcode_with_valid_checksum() {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(b"REDIS0011");
        encoded.push(0xF4);
        encoded.push(RDB_OPCODE_EOF);
        append_rdb_checksum(&mut encoded);

        let err = decode_rdb_prefix(&encoded).expect_err("unknown mandatory opcode must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn rdb_rejects_expiry_opcode_not_followed_by_value_type() {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(b"REDIS0011");
        encoded.push(RDB_OPCODE_EXPIRETIME_MS);
        encoded.extend_from_slice(&1_700_000_001_234_u64.to_le_bytes());
        encoded.push(RDB_OPCODE_SELECTDB);
        rdb_encode_length(&mut encoded, 1);
        encoded.push(RDB_OPCODE_EOF);
        append_rdb_checksum(&mut encoded);

        let err = decode_rdb_prefix(&encoded).expect_err("dangling expiry must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn rdb_prefix_decode_reports_consumed_length_before_aof_tail() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"preamble-key".to_vec(),
            value: RdbValue::String(b"preamble-value".to_vec()),
            expire_ms: None,
        }];
        let mut combined = encode_rdb(&entries, &[("redis-ver", "7.2.0")]);
        let rdb_len = combined.len();
        let tail_records = vec![AofRecord {
            argv: vec![
                b"SET".to_vec(),
                b"tail-key".to_vec(),
                b"tail-value".to_vec(),
            ],
        }];
        combined.extend_from_slice(&encode_aof_stream(&tail_records));

        let decoded = decode_rdb_prefix(&combined).expect("decode rdb preamble");

        assert_eq!(decoded.consumed, rdb_len);
        assert_eq!(decoded.entries, entries);
        assert_eq!(
            decoded.aux.get("redis-ver").map(String::as_str),
            Some("7.2.0")
        );
        let decoded_tail = decode_aof_stream(&combined[decoded.consumed..]).expect("decode tail");
        assert_eq!(decoded_tail, tail_records);
    }

    #[test]
    fn decode_aof_replay_stream_decodes_rdb_preamble_and_aof_tail() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"snapshot-key".to_vec(),
            value: RdbValue::String(b"snapshot-value".to_vec()),
            expire_ms: None,
        }];
        let mut combined = encode_rdb(&entries, &[("redis-ver", "7.2.4")]);
        let rdb_len = combined.len();
        let tail_records = vec![
            AofRecord {
                argv: vec![
                    b"SET".to_vec(),
                    b"tail-key".to_vec(),
                    b"tail-value".to_vec(),
                ],
            },
            AofRecord {
                argv: vec![b"INCR".to_vec(), b"tail-counter".to_vec()],
            },
        ];
        let first_tail_len = tail_records[0].to_resp_frame().to_bytes().len();
        combined.extend_from_slice(&encode_aof_stream(&tail_records));

        let replay = decode_aof_replay_stream(&combined).expect("decode mixed replay stream");
        let preamble = replay.rdb_preamble.expect("rdb preamble");

        assert_eq!(preamble.consumed, rdb_len);
        assert_eq!(preamble.entries, entries);
        assert_eq!(
            preamble.aux.get("redis-ver").map(String::as_str),
            Some("7.2.4")
        );
        assert_eq!(replay.records.len(), 2);
        assert_eq!(replay.records[0].record, tail_records[0]);
        assert_eq!(replay.records[0].start_offset, rdb_len);
        assert_eq!(replay.records[0].end_offset, rdb_len + first_tail_len);
        assert_eq!(replay.records[1].record, tail_records[1]);
        assert_eq!(replay.records[1].start_offset, rdb_len + first_tail_len);
        assert_eq!(replay.records[1].end_offset, combined.len());
    }

    #[test]
    fn decode_aof_replay_stream_rejects_corrupt_rdb_preamble_before_tail() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"snapshot-key".to_vec(),
            value: RdbValue::String(b"snapshot-value".to_vec()),
            expire_ms: None,
        }];
        let mut combined = encode_rdb(&entries, &[]);
        let checksum_byte = combined.len() - 1;
        combined[checksum_byte] ^= 0x7F;
        combined.extend_from_slice(&encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
        }]));

        let err = decode_aof_replay_stream(&combined).expect_err("corrupt preamble must fail");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn rdb_whole_file_decode_rejects_aof_tail_after_preamble() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"strict-key".to_vec(),
            value: RdbValue::String(b"strict-value".to_vec()),
            expire_ms: None,
        }];
        let mut combined = encode_rdb(&entries, &[]);
        combined.extend_from_slice(&encode_aof_stream(&[AofRecord {
            argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
        }]));

        let err = decode_rdb(&combined).expect_err("strict decode must reject trailing AOF");
        assert_eq!(err, PersistError::InvalidFrame);
    }

    #[test]
    fn rdb_round_trip_multiple_types() {
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"str".to_vec(),
                value: RdbValue::String(b"hello".to_vec()),
                expire_ms: Some(9_999_999),
            },
            RdbEntry {
                db: 2,
                key: b"hsh".to_vec(),
                value: RdbValue::Hash(vec![(b"a".to_vec(), b"b".to_vec())]),
                expire_ms: None,
            },
            RdbEntry {
                db: 2,
                key: b"lst".to_vec(),
                value: RdbValue::List(vec![b"1".to_vec(), b"2".to_vec()]),
                expire_ms: None,
            },
        ];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_decodes_lzf_encoded_string_values() {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(b"REDIS0011");
        encoded.push(RDB_TYPE_STRING);
        rdb_encode_string(&mut encoded, b"msg");
        encoded.push(0xC3);
        rdb_encode_length(&mut encoded, 6);
        rdb_encode_length(&mut encoded, 6);
        encoded.extend_from_slice(&[2, b'a', b'b', b'c', 0x20, 0x02]);
        encoded.push(RDB_OPCODE_EOF);
        let checksum = crc64_redis(&encoded);
        encoded.extend_from_slice(&checksum.to_le_bytes());

        let (decoded, aux) = decode_rdb(&encoded).expect("decode lzf rdb");
        assert!(aux.is_empty());
        assert_eq!(
            decoded,
            vec![RdbEntry {
                db: 0,
                key: b"msg".to_vec(),
                value: RdbValue::String(b"abcabc".to_vec()),
                expire_ms: None,
            }]
        );
    }

    #[test]
    fn crc64_matches_redis_reference_vector() {
        assert_eq!(crc64_redis(b"123456789"), 0xe9c6_d914_c4b8_d9ca);
    }

    /// The PCLMULQDQ kernel `fr_simd::crc64` MUST equal the slice-by-16 table CRC for every input,
    /// or DUMP/RESTORE/RDB checksums diverge and every persisted payload becomes unreadable by
    /// redis (and vice-versa). This is the gate for routing `crc64_redis` through it. Tests the
    /// table impl directly (bypassing the dispatch) against `fr_simd::crc64` across all lengths
    /// through the fold body and every tail remainder, plus unaligned starts.
    #[test]
    fn crc64_pclmul_matches_slice_table() {
        fn table(data: &[u8]) -> u64 {
            let mut crc = 0u64;
            let (chunks, remainder) = data.as_chunks::<16>();
            for chunk in chunks {
                let one = u64::from_le_bytes(chunk[0..8].try_into().unwrap()) ^ crc;
                let two = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
                crc = super::CRC64_REDIS_SLICE[15][(one & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[14][((one >> 8) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[13][((one >> 16) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[12][((one >> 24) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[11][((one >> 32) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[10][((one >> 40) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[9][((one >> 48) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[8][((one >> 56) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[7][(two & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[6][((two >> 8) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[5][((two >> 16) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[4][((two >> 24) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[3][((two >> 32) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[2][((two >> 40) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[1][((two >> 48) & 0xff) as usize]
                    ^ super::CRC64_REDIS_SLICE[0][((two >> 56) & 0xff) as usize];
            }
            for &byte in remainder {
                crc = (crc >> 8) ^ super::CRC64_REDIS_SLICE[0][((crc as u8) ^ byte) as usize];
            }
            crc
        }
        assert_eq!(fr_simd::crc64(b"123456789"), 0xe9c6_d914_c4b8_d9ca);
        let mut buf = vec![0u8; 1500];
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        for b in buf.iter_mut() {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (s >> 33) as u8;
        }
        for len in 0..=1500usize {
            assert_eq!(fr_simd::crc64(&buf[..len]), table(&buf[..len]), "len={len}");
        }
        for start in 0..16usize {
            for len in [0usize, 63, 64, 65, 127, 256, 700] {
                if start + len > buf.len() {
                    continue;
                }
                let s = &buf[start..start + len];
                assert_eq!(fr_simd::crc64(s), table(s), "start={start} len={len}");
            }
        }
    }

    #[test]
    fn crc64_slice_by_8_matches_bytewise_and_reports_ab_ratio() {
        // Reference byte-at-a-time CRC (the pre-slice-by-8 form; table[0] is the
        // same single byte table). Isomorphism guard: slice-by-8 must be
        // bit-identical for every length class, including all chunks_exact(8)
        // remainder sizes 0..8. (frankenredis-3qhkr)
        fn bytewise(data: &[u8]) -> u64 {
            let mut crc = 0u64;
            for &b in data {
                crc = (crc >> 8) ^ super::CRC64_REDIS_SLICE[0][((crc as u8) ^ b) as usize];
            }
            crc
        }
        let mut state: u64 = 0x0123_4567_89AB_CDEF;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut buf: Vec<u8> = Vec::new();
        for len in 0..600usize {
            buf.clear();
            while buf.len() < len {
                buf.extend_from_slice(&next().to_ne_bytes());
            }
            buf.truncate(len);
            assert_eq!(crc64_redis(&buf), bytewise(&buf), "len={len}");
        }

        // A/B over a large buffer (run with `--release -- --nocapture`).
        let n = 32 * 1024 * 1024;
        let mut big = vec![0u8; n];
        for (i, b) in big.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        let expected = bytewise(&big);
        let reps = 5;
        let t0 = std::time::Instant::now();
        let mut acc = 0u64;
        for _ in 0..reps {
            acc ^= bytewise(std::hint::black_box(&big));
        }
        let bytewise_ns = t0.elapsed().as_nanos().max(1);
        std::hint::black_box(acc);
        let t1 = std::time::Instant::now();
        let mut acc2 = 0u64;
        for _ in 0..reps {
            acc2 ^= crc64_redis(std::hint::black_box(&big));
        }
        let slice_ns = t1.elapsed().as_nanos().max(1);
        std::hint::black_box(acc2);
        assert_eq!(crc64_redis(&big), expected);
        let ratio = bytewise_ns as f64 / slice_ns as f64;
        println!(
            "CRC64 A/B over {n} bytes x{reps}: bytewise={bytewise_ns}ns slice8={slice_ns}ns ratio={ratio:.2}x"
        );
    }

    // ── LZF encoder tests (br-frankenredis-1uin) ───────────────────────

    #[test]
    fn lzf_compress_round_trips_repetitive_payload() {
        // 256 bytes of repeating pattern compresses well; the round-trip
        // must restore the original byte-for-byte.
        let payload: Vec<u8> = b"ababababcdcdcdcdef"
            .iter()
            .copied()
            .cycle()
            .take(256)
            .collect();
        let compressed =
            lzf_compress(&payload, payload.len() - 4).expect("repetitive payload should compress");
        assert!(
            compressed.len() < payload.len(),
            "compressed size {} should be smaller than raw {}",
            compressed.len(),
            payload.len()
        );
        let restored = lzf_decompress(&compressed, payload.len()).expect("decompress round-trip");
        assert_eq!(restored, payload);
    }

    #[test]
    fn lzf_compress_round_trips_short_input() {
        // 5..32 byte inputs — boundary cases for the literal-run header
        // (MAX_LIT == 32) and the minimum compressible length.
        for &input in &[
            &b"hello"[..],
            &b"aaaaaaaaaa"[..],
            &b"abcdefghijklmnopqrstuvwxyz0123456"[..], // 32 bytes
            &b"abcdefghijklmnopqrstuvwxyz01234567"[..], // 33 bytes
        ] {
            // Use a generous budget so we test compressibility regardless
            // of overhead; round-trip must always restore.
            let budget = input.len() * 2 + 64;
            if let Some(compressed) = lzf_compress(input, budget) {
                let restored = lzf_decompress(&compressed, input.len())
                    .unwrap_or_else(|| panic!("decompress {input:?}"));
                assert_eq!(restored, input, "round-trip mismatch on {input:?}");
            }
        }
    }

    #[test]
    fn lzf_compress_round_trips_long_repetitive_payload() {
        // 4096 bytes of mostly-repeating content — exercises the
        // MAX_REF=264 backref-extension path and the extra-byte encoding
        // (top3 == 7 + extra byte).
        let mut payload = Vec::with_capacity(4096);
        for _ in 0..512 {
            payload.extend_from_slice(b"frankenredis_lzf");
        }
        let compressed =
            lzf_compress(&payload, payload.len() - 4).expect("4096B repetitive should compress");
        assert!(compressed.len() < payload.len() / 4);
        let restored = lzf_decompress(&compressed, payload.len()).expect("decompress");
        assert_eq!(restored, payload);
    }

    #[test]
    fn lzf_match_tail_simd_routing_is_byte_identical() {
        // The production LZF path routes `>= 128 B` match tails through fr_simd's
        // AVX2 kernel (`lzf_match_tail_len::<true>`); it MUST produce byte-for-byte
        // the same compressed stream as the always-local word loop (`::<false>`),
        // because `fr_simd::common_prefix_len` is bit-identical to the scalar loop.
        // Cover the long-tail (AVX2) regime, short matches, structured data,
        // pseudo-random (incompressible), and MAX_REF/128 B boundary sizes.
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        payloads.push(vec![b'x'; 8192]); // pure run -> long AVX2 tails
        payloads.push(vec![0u8; 4096]); // zeroed bitmap
        {
            let mut p = Vec::new();
            for _ in 0..64 {
                p.extend_from_slice(&(0u8..=255).collect::<Vec<u8>>()); // repeated 256 B block
            }
            payloads.push(p);
        }
        {
            let mut p = Vec::new();
            for i in 0..512u32 {
                p.extend_from_slice(format!("member:{i:05}:tag\n").as_bytes());
            }
            payloads.push(p);
        }
        {
            let mut s: u32 = 0xC0FF_EE00; // pseudo-random / incompressible
            let mut p = Vec::with_capacity(3000);
            for _ in 0..3000 {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                p.push((s >> 24) as u8);
            }
            payloads.push(p);
        }
        for n in [120usize, 127, 128, 129, 145, 263, 264, 265, 512, 1000] {
            payloads.push(vec![b'q'; n]); // boundary run lengths around 128 & MAX_REF
        }

        for p in &payloads {
            for budget in [p.len(), p.len().saturating_sub(4), p.len() * 2 + 64] {
                let local = super::bench_lzf_compress::<false>(p, budget);
                let simd = super::bench_lzf_compress::<true>(p, budget);
                assert_eq!(
                    local,
                    simd,
                    "SIMD match-tail routing diverged (len={}, budget={budget})",
                    p.len()
                );
            }
        }
    }

    /// Build the shared LZF equivalence corpus: pure runs, listpack-shaped RDB
    /// payloads, an incompressible pseudo-random block (the literal path every
    /// position), and the MAX_LIT / MAX_REF length boundaries.
    fn lzf_equivalence_payloads() -> Vec<Vec<u8>> {
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        payloads.push(vec![b'x'; 8192]);
        payloads.push(vec![0u8; 4096]);
        {
            let mut p = Vec::new();
            for i in 0..40u32 {
                for element in [format!("f{i}"), format!("v{i}")] {
                    p.push(0x80 | u8::try_from(element.len()).expect("short element"));
                    p.extend_from_slice(element.as_bytes());
                    p.push(u8::try_from(element.len() + 1).expect("short element"));
                }
            }
            payloads.push(p);
        }
        {
            let mut s: u32 = 0xC0FF_EE00;
            let mut p = Vec::with_capacity(3000);
            for _ in 0..3000 {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                p.push((s >> 24) as u8);
            }
            payloads.push(p);
        }
        {
            // Alternating literal runs and long matches, so runs END on a match
            // rather than on MAX_LIT — the flush site the per-push arm never had.
            let mut p = Vec::new();
            for i in 0..64u32 {
                p.extend_from_slice(format!("{i:04}-unique-literal-prefix-").as_bytes());
                p.extend_from_slice(&[b'Z'; 300]);
            }
            payloads.push(p);
        }
        for n in [1usize, 2, 3, 4, 31, 32, 33, 63, 64, 65, 263, 264, 265] {
            payloads.push(vec![b'q'; n]);
        }
        // Exactly-MAX_LIT literal runs: a 32-byte incompressible block flushes on
        // the MAX_LIT boundary, which is the other flush site.
        for n in [32usize, 96, 128] {
            let mut p = Vec::with_capacity(n);
            for i in 0..n {
                p.push((i as u8).wrapping_mul(37).wrapping_add(11));
            }
            payloads.push(p);
        }
        payloads
    }

    #[test]
    fn lzf_literal_batching_matches_per_push_arm_byte_for_byte() {
        // Production copies a literal run out in ONE `extend_from_slice` when the
        // run ends (`bench_lzf_compress_literals::<true>`); the prior path pushed
        // one byte at a time (`::<false>`). The batched arm no longer keeps
        // `out.len()` equal to the C `op` pointer while a run is open, so every
        // budget comparison had to switch to the virtual length `out.len() + lit`.
        //
        // That makes the BAIL POINT the thing most likely to break, and a bail is
        // not a cosmetic difference: `None` is what makes DUMP fall back to the raw
        // encoding, so an off-by-one here changes the payload on the wire. A few
        // fixed budgets would miss it, so the budget is swept DENSELY across the
        // whole interesting interval for every payload -- an off-by-one in the
        // virtual length can then only survive if it is wrong at no budget at all.
        for p in lzf_equivalence_payloads() {
            let hi = p.len() + 8;
            for budget in 0..=hi {
                let per_push = super::bench_lzf_compress_literals::<false>(&p, budget);
                let batched = super::bench_lzf_compress_literals::<true>(&p, budget);
                assert_eq!(
                    per_push,
                    batched,
                    "literal-run batching diverged (len={}, budget={budget})",
                    p.len()
                );
                // Behavioural check, not just arm-vs-arm: whatever the batched arm
                // emits must still decode back to the input. Two arms that agree on
                // the same wrong bytes would satisfy the equality above alone.
                if let Some(encoded) = batched {
                    assert!(
                        encoded.len() <= budget,
                        "batched arm overran its budget (len={}, budget={budget})",
                        p.len()
                    );
                    assert_eq!(
                        super::lzf_decompress(&encoded, p.len()).as_deref(),
                        Some(p.as_slice()),
                        "batched output did not round-trip (len={}, budget={budget})",
                        p.len()
                    );
                }
            }
        }
    }

    #[test]
    fn lzf_budget_guard_removal_matches_guarded_arm_byte_for_byte() {
        // Slice 3 deletes the `out.len() >= out_budget` test that ran before EVERY
        // literal byte. The claim is that it can only move a bail later, never remove
        // one, because the length is monotonic and the terminal check still fires.
        //
        // That claim lives or dies at the BAIL POINT, exactly as slice 2's did, so it
        // gets the same instrument: every payload swept DENSELY across the whole
        // interesting budget interval. A guard that has genuinely become redundant is
        // wrong at NO budget; one that has not will disagree at the single budget where
        // the early bail and the terminal check part company.
        for p in lzf_equivalence_payloads() {
            let hi = p.len() + 8;
            for budget in 0..=hi {
                let guarded = super::bench_lzf_compress_guard::<true>(&p, budget);
                let unguarded = super::bench_lzf_compress_guard::<false>(&p, budget);
                assert_eq!(
                    guarded,
                    unguarded,
                    "budget-guard removal diverged (len={}, budget={budget})",
                    p.len()
                );
                // Arm-vs-arm equality alone would be satisfied by two arms agreeing on
                // the same wrong bytes, and it would NOT catch the failure this change
                // actually risks: an output that overruns the budget it was given.
                if let Some(encoded) = unguarded {
                    assert!(
                        encoded.len() <= budget,
                        "unguarded arm overran its budget (len={}, budget={budget})",
                        p.len()
                    );
                    assert_eq!(
                        super::lzf_decompress(&encoded, p.len()).as_deref(),
                        Some(p.as_slice()),
                        "unguarded output did not round-trip (len={}, budget={budget})",
                        p.len()
                    );
                }
            }
        }
    }

    #[test]
    fn lzf_xor_tag_probe_matches_compare_arm_byte_for_byte() {
        // Slice 5 removes the epoch COMPARE from the packed table's probe and relies on
        // the caller's `r < ip` guard to reject a stale slot, which it can only do while
        // in_len stays under the packed representation's 16 MiB precondition.
        //
        // The failure this must catch is a stale slot being ACCEPTED: that produces a
        // valid-but-different compressed stream, which is observable on the wire because
        // DUMP payloads are compared against redis byte for byte. A table that is still
        // warm from a previous call is what makes a stale slot reachable at all, so the
        // payloads are compressed REPEATEDLY here, in varying order, against the shared
        // thread-local scratch -- a single pass over fresh payloads would leave the epoch
        // logic barely exercised.
        let payloads = lzf_equivalence_payloads();
        for round in 0..3 {
            for p in &payloads {
                let hi = p.len() + 8;
                for budget in 0..=hi {
                    let compared = super::bench_lzf_compress_xortag::<false>(p, budget);
                    let xored = super::bench_lzf_compress_xortag::<true>(p, budget);
                    assert_eq!(
                        compared,
                        xored,
                        "xor-tag probe diverged (round={round}, len={}, budget={budget})",
                        p.len()
                    );
                    if let Some(encoded) = xored {
                        assert!(
                            encoded.len() <= budget,
                            "xor-tag arm overran its budget (len={}, budget={budget})",
                            p.len()
                        );
                        assert_eq!(
                            super::lzf_decompress(&encoded, p.len()).as_deref(),
                            Some(p.as_slice()),
                            "xor-tag output did not round-trip (len={}, budget={budget})",
                            p.len()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn lzf_two_tier_match_budget_matches_exact_arm_byte_for_byte() {
        // Slice 6 puts a cheaper, WEAKER test in front of the exact match-path budget
        // check. The argument is that `exact => conservative`, so short-circuiting can
        // never skip a bail -- and the whole argument lives at the budget where the two
        // tests disagree, which is a single value per payload.
        //
        // A sampled budget would step straight over it, so the budget is swept densely,
        // and the bail point is what is being pinned: `None` is what makes DUMP fall back
        // to the raw encoding, so moving it by one changes bytes on the wire.
        for p in lzf_equivalence_payloads() {
            let hi = p.len() + 8;
            for budget in 0..=hi {
                let exact = super::bench_lzf_compress_tier::<false>(&p, budget);
                let tiered = super::bench_lzf_compress_tier::<true>(&p, budget);
                assert_eq!(
                    exact,
                    tiered,
                    "two-tier budget test diverged (len={}, budget={budget})",
                    p.len()
                );
                if let Some(encoded) = tiered {
                    assert!(
                        encoded.len() <= budget,
                        "tiered arm overran its budget (len={}, budget={budget})",
                        p.len()
                    );
                    assert_eq!(
                        super::lzf_decompress(&encoded, p.len()).as_deref(),
                        Some(p.as_slice()),
                        "tiered output did not round-trip (len={}, budget={budget})",
                        p.len()
                    );
                }
            }
        }
    }

    #[test]
    fn lzf_wide_epoch_tag_matches_narrow_arm_byte_for_byte() {
        // Slice 7 gives the epoch tag 16 bits instead of 8 for inputs under 64 KiB, so the
        // 256 KiB wrap-clear happens 256x less often. The tag width is invisible to the
        // output BY CONSTRUCTION -- between wraps either width identifies the generation
        // uniquely -- so the interesting failures are the two places that reasoning stops
        // holding.
        //
        // FIRST: the wrap itself. Both counters must invalidate the table when they roll
        // over, and the 8-bit one rolls every 255 calls, so the loop below runs well past
        // 255 compressions to cross it repeatedly against a WARM table.
        let payloads = lzf_equivalence_payloads();
        for round in 0..3 {
            for p in &payloads {
                for budget in [0usize, 1, p.len() / 2, p.len(), p.len() + 8] {
                    let narrow = super::bench_lzf_compress_widetag::<false>(p, budget);
                    let wide = super::bench_lzf_compress_widetag::<true>(p, budget);
                    assert_eq!(
                        narrow,
                        wide,
                        "wide epoch tag diverged (round={round}, len={}, budget={budget})",
                        p.len()
                    );
                    if let Some(encoded) = wide {
                        assert_eq!(
                            super::lzf_decompress(&encoded, p.len()).as_deref(),
                            Some(p.as_slice()),
                            "wide-tag output did not round-trip (len={}, budget={budget})",
                            p.len()
                        );
                    }
                }
            }
        }

        // SECOND, and the one a same-size corpus cannot reach: the REPRESENTATION SWITCH.
        // A payload at or above 64 KiB uses the 8-bit layout, and a slot written as
        // (gen8 << 24) | pos is indistinguishable from (gen16 << 16) | pos -- so crossing
        // the boundary with a warm table must clear, or the stale entries read as live and
        // the output changes. Alternate across the boundary repeatedly.
        let small = lzf_equivalence_payloads()
            .into_iter()
            .next()
            .expect("payload");
        let mut big = Vec::with_capacity(70_000);
        let mut s: u32 = 0x1234_5678;
        for _ in 0..70_000 {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            big.push((s >> 24) as u8);
        }
        for _ in 0..4 {
            for (p, budget) in [(&small, small.len()), (&big, big.len())] {
                let narrow = super::bench_lzf_compress_widetag::<false>(p, budget);
                let wide = super::bench_lzf_compress_widetag::<true>(p, budget);
                assert_eq!(
                    narrow,
                    wide,
                    "wide epoch tag diverged across the 64 KiB representation switch (len={})",
                    p.len()
                );
                if let Some(encoded) = wide {
                    assert_eq!(
                        super::lzf_decompress(&encoded, p.len()).as_deref(),
                        Some(p.as_slice()),
                        "switch-crossing output did not round-trip (len={})",
                        p.len()
                    );
                }
            }
        }
    }

    #[test]
    fn lzf_table_hoist_matches_dynamic_probe_arm() {
        // Production resolves the match-table representation ONCE per call and
        // probes a fixed-size array (`bench_lzf_compress_table::<true>`); the
        // prior path re-tested `use_packed` and bounds-checked a slice on every
        // probe (`::<false>`). Both must emit the SAME compressed bytes AND make
        // the same bail-to-raw (`None`) decision for every input, because they
        // read and write identical slots in identical order.
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        payloads.push(vec![b'x'; 8192]); // pure run: match path every position
        payloads.push(vec![0u8; 4096]);
        {
            // Listpack-shaped: small string entries each followed by their
            // backlen byte — the RDB/DUMP payload this actually runs on.
            let mut p = Vec::new();
            for i in 0..40u32 {
                for element in [format!("f{i}"), format!("v{i}")] {
                    p.push(0x80 | u8::try_from(element.len()).expect("short element"));
                    p.extend_from_slice(element.as_bytes());
                    p.push(u8::try_from(element.len() + 1).expect("short element"));
                }
            }
            payloads.push(p);
        }
        {
            let mut s: u32 = 0xC0FF_EE00; // pseudo-random: literal path every position
            let mut p = Vec::with_capacity(3000);
            for _ in 0..3000 {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                p.push((s >> 24) as u8);
            }
            payloads.push(p);
        }
        for n in [1usize, 2, 3, 4, 33, 64, 263, 264, 265] {
            payloads.push(vec![b'q'; n]); // MAX_LIT / MAX_REF boundaries
        }

        for p in &payloads {
            for budget in [p.len(), p.len().saturating_sub(4), p.len() * 2 + 64] {
                assert_eq!(
                    super::bench_lzf_compress_table::<false>(p, budget),
                    super::bench_lzf_compress_table::<true>(p, budget),
                    "table dispatch diverged (len={}, budget={budget})",
                    p.len()
                );
            }
        }
    }

    #[test]
    fn lzf_table_hoist_matches_dynamic_probe_arm_on_the_wide_table() {
        // The ONLY cover for the wide (non-packed) arm: `use_packed` is false
        // exactly when `in_len >= 1 << 24`, because `pos_plus_one` no longer fits
        // the packed 24-bit field. A dispatch that sent this input to the packed
        // table would truncate every position past 16 MiB and silently emit a
        // DIFFERENT (still decompressible) stream, which is why this case is
        // compared rather than merely round-tripped. Long runs keep it quick: the
        // match path advances up to MAX_REF bytes per iteration.
        const WIDE: usize = (1 << 24) + 4096;
        let mut payload = vec![b'z'; WIDE];
        // Break the run periodically so the encoder emits literals and matches
        // both above and below the 16 MiB boundary.
        for (i, byte) in payload.iter_mut().enumerate() {
            if i % 1024 == 0 {
                *byte = (i / 1024) as u8;
            }
        }
        assert!(
            payload.len() >= 1 << 24,
            "input must exercise the wide table"
        );
        let budget = payload.len() - 4;
        let dynamic = super::bench_lzf_compress_table::<false>(&payload, budget);
        let hoisted = super::bench_lzf_compress_table::<true>(&payload, budget);
        assert!(dynamic.is_some(), "16 MiB run payload must compress");
        assert_eq!(dynamic, hoisted, "wide-table dispatch diverged");
        let compressed = hoisted.expect("compressed");
        assert_eq!(
            lzf_decompress(&compressed, payload.len()).as_deref(),
            Some(payload.as_slice()),
            "wide-table stream must round-trip"
        );
    }

    #[test]
    fn lzf_compress_returns_none_when_budget_exceeded() {
        // Random-looking bytes don't compress; with budget=in_len-4 we
        // expect None since LZF cannot save 5+ bytes.
        let payload: Vec<u8> = (0..20)
            .map(|i: u8| i.wrapping_mul(73).wrapping_add(31))
            .collect();
        let compressed = lzf_compress(&payload, payload.len() - 4);
        assert!(
            compressed.is_none(),
            "incompressible 20-byte payload should fail to fit in budget {}",
            payload.len() - 4
        );
    }

    #[test]
    fn lzf_compress_slice_matches_legacy_core_byte_for_byte() {
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        // Boundary lengths 0..=40 (all-same, alternating, and incompressible)
        for len in 0..=40 {
            payloads.push(vec![b'a'; len]);
            payloads.push((0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect());
        }
        // Stream-listpack-like 4 KiB payload
        let mut lp = Vec::with_capacity(4096);
        for i in 0..100u32 {
            lp.extend_from_slice(format!("f1:val{i}:f2:payload-{i:06}:").as_bytes());
        }
        payloads.push(lp);
        // > 64 KiB payload exercising LzfPackedTable (8-bit tag)
        let mut big = Vec::with_capacity(70_000);
        for i in 0..3500u32 {
            big.extend_from_slice(format!("entry-{i:05}-abcdefgh").as_bytes());
        }
        payloads.push(big);

        for payload in &payloads {
            let budgets = [
                0,
                1,
                2,
                3,
                4,
                payload.len().saturating_sub(4),
                payload.len(),
                payload.len().saturating_add(4),
                usize::MAX,
            ];
            for budget in budgets {
                let expected = super::bench_lzf_compress::<true>(payload, budget);
                // Pre-fill `out` with poison bytes to prove no stale byte leaks
                // and that `out` is cleared on failure.
                let mut out = vec![0xAAu8; 128];
                let ok = super::lzf_compress_into(payload, budget, &mut out);
                match expected {
                    Some(exp) => {
                        assert!(ok, "len={} budget={budget}", payload.len());
                        assert_eq!(out, exp, "len={} budget={budget}", payload.len());
                    }
                    None => {
                        assert!(!ok, "len={} budget={budget}", payload.len());
                        assert!(out.is_empty(), "len={} budget={budget}", payload.len());
                    }
                }
            }
        }
    }

    #[test]
    fn lzf_compress_matches_vendored_wire_format_for_all_xs_z4tsz() {
        // (frankenredis-z4tsz) Vendored lzf_c.c emits an LZF stream that
        // differs from a tighter encoder for all-repeating inputs because:
        //   (a) line 164 requires ref > in_data — no back-reference to the
        //       very first byte, so position 1 can't match position 0; and
        //   (b) line 175 caps maxlen at in_end - ip - len (i.e. - 2), so
        //       the trailing 2 bytes always land in a literal run.
        // For input "x" * 30, vendored emits exactly:
        //   01 78 78 e0 11 00 01 78 78  (9 bytes)
        // i.e. [literal-2, 'x', 'x', long-match-26, literal-2, 'x', 'x'].
        let input: Vec<u8> = vec![b'x'; 30];
        let out =
            lzf_compress(&input, input.len() - 4).expect("compression of 30 x's must succeed");
        assert_eq!(
            out,
            vec![0x01, b'x', b'x', 0xe0, 0x11, 0x00, 0x01, b'x', b'x'],
            "fr LZF wire form must match vendored byte-for-byte for 'x' * 30",
        );
    }

    /// (frankenredis-qj6jn) `rdbcompression no` must actually suppress LZF.
    ///
    /// Found differentially against vendored redis 7.2.4: the config was ACCEPTED and IGNORED
    /// on BOTH the CONFIG SET and the startup path, so `DUMP` stayed compressed. A 4,000-byte
    /// run of 'a' came back as 69 bytes from fr and 4,013 from redis with the switch off.
    ///
    /// Exercises the seam rather than the process global on purpose: flipping a shared setting
    /// inside a parallel test binary races every other test that encodes.
    #[test]
    fn rdb_compression_switch_suppresses_lzf_qj6jn() {
        let compressible = vec![b'a'; 4000];

        let mut on = Vec::new();
        super::rdb_encode_string_with(&mut on, &compressible, true);
        assert_eq!(
            on[0], 0xC3,
            "compression ON must emit the LZF special encoding"
        );
        assert!(
            on.len() < 200,
            "LZF of 4000 identical bytes should be tiny, got {}",
            on.len()
        );

        let mut off = Vec::new();
        super::rdb_encode_string_with(&mut off, &compressible, false);
        assert_ne!(
            off[0], 0xC3,
            "compression OFF must NOT emit the LZF special encoding"
        );
        assert!(
            off.len() >= compressible.len(),
            "compression OFF must carry the raw bytes, got {} for {}",
            off.len(),
            compressible.len()
        );
        assert!(
            off.ends_with(&compressible),
            "raw form must contain the payload verbatim"
        );

        // Short strings take the <=20 byte path and are unaffected by the switch either way.
        let short = b"short".to_vec();
        let mut a = Vec::new();
        let mut b = Vec::new();
        super::rdb_encode_string_with(&mut a, &short, true);
        super::rdb_encode_string_with(&mut b, &short, false);
        assert_eq!(
            a, b,
            "the <=20-byte path must not depend on the compression switch"
        );
    }

    /// The process global backing the switch: default ON, matching upstream's `rdbcompression yes`.
    #[test]
    fn rdb_compression_defaults_on_qj6jn() {
        assert!(
            super::rdb_compression_enabled(),
            "default must be ON; a false default would silently change every DUMP payload"
        );
    }

    #[test]
    fn rdb_encode_string_emits_lzf_for_long_compressible_string() {
        // Build an RDB containing a 256-byte highly compressible string.
        // The encode/decode path must round-trip and the wire form must
        // start with the 0xC3 special-encoding byte after the type tag
        // and key prefix.
        let payload: Vec<u8> = b"abc"[..].iter().copied().cycle().take(256).collect();
        let entries = vec![RdbEntry {
            db: 0,
            key: b"big".to_vec(),
            value: RdbValue::String(payload.clone()),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode lzf-encoded string");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );

        // After REDIS0011 + RESIZEDB headers + RDB_TYPE_STRING + key,
        // we expect the value to start with 0xC3 (LZF special encoding).
        // Search for the 0xC3 byte; it must be present somewhere.
        assert!(
            encoded.contains(&0xC3),
            "expected LZF marker (0xC3) in encoded RDB; raw byte search across {} bytes",
            encoded.len()
        );
    }

    #[test]
    fn rdb_encode_string_emits_raw_for_short_string() {
        // Strings at or below upstream's 20-byte gate must skip the LZF
        // path entirely, avoiding compression overhead for short keys
        // and AUX values.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"k".to_vec(),
            value: RdbValue::String(b"short value".to_vec()),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        // LZF marker 0xC3 must NOT appear. (0xC3 is also a possible
        // CRC byte at the end so we restrict the search to the body.)
        let body_end = encoded.len().saturating_sub(8);
        assert!(
            !encoded[..body_end].contains(&0xC3),
            "did not expect LZF marker for short payload; encoded body: {:?}",
            &encoded[..body_end.min(48)]
        );
        let (decoded, _) = decode_rdb(&encoded).expect("decode short string");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_encode_string_emits_raw_when_compression_grows_payload() {
        // 22..30 byte random-looking strings. Many of these will fail
        // the budget check and fall back to raw; the round-trip must
        // still work either way.
        for seed in 0..16u8 {
            let payload: Vec<u8> = (0..28u8)
                .map(|i| seed.wrapping_mul(73).wrapping_add(i.wrapping_mul(101)))
                .collect();
            let entries = vec![RdbEntry {
                db: 0,
                key: format!("k{seed}").into_bytes(),
                value: RdbValue::String(payload.clone()),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);
            let (decoded, _) = decode_rdb(&encoded).expect("decode incompressible-ish");
            assert_eq!(decoded, entries, "round-trip drift for seed {seed}");
        }
    }

    #[test]
    fn rdb_encode_aux_fields_integer_encoding_parity() {
        // (frankenredis-rc-info-persistence-aof-fields-2qwr3) Upstream Redis 7.2.4
        // rdbSaveInfoAuxFields writes:
        // - redis-ver: raw string (1 opcode + 10 key + 6 val = 17 bytes)
        // - redis-bits: 0xC0 u8 (1 opcode + 11 key + 2 val = 14 bytes)
        // - ctime: 0xC2 u32 LE (1 opcode + 6 key + 5 val = 12 bytes)
        // - used-mem: 0xC2 u32 LE (1 opcode + 9 key + 5 val = 15 bytes)
        // - aof-base: 0xC0 u8 (1 opcode + 9 key + 2 val = 12 bytes)
        // Together with REDIS0011 (9 bytes), EOF (1 byte), and CRC64 (8 bytes),
        // an empty dataset base RDB is exactly 9 + 17 + 14 + 12 + 15 + 12 + 1 + 8 = 88 bytes.
        let aux = [
            ("redis-ver", "7.2.4"),
            ("redis-bits", "64"),
            ("ctime", "1725732123"),
            ("used-mem", "1048576"),
            ("aof-base", "1"),
        ];
        let encoded = encode_rdb(&[], &aux);
        assert_eq!(
            encoded.len(),
            88,
            "empty RDB with standard aux should be 88 bytes"
        );

        // Small ctime and used-mem (e.g. simulated clock or zero store memory) must also
        // produce 88 bytes due to fixed-width integer encoding parity.
        let aux_small = [
            ("redis-ver", "7.2.4"),
            ("redis-bits", "64"),
            ("ctime", "10"),
            ("used-mem", "0"),
            ("aof-base", "1"),
        ];
        let encoded_small = encode_rdb(&[], &aux_small);
        assert_eq!(
            encoded_small.len(),
            88,
            "small ctime/used-mem must maintain 88-byte parity"
        );

        // String-only fast path encoder must match identically
        let encoded_string_fast =
            crate::encode_rdb_string_entries_with_functions(&[], &aux_small, &[]);
        assert_eq!(encoded_string_fast.len(), 88);
        assert_eq!(encoded_string_fast, encoded_small);

        // Roundtrip decoding must reproduce the original string values
        let (decoded_entries, decoded_aux) =
            decode_rdb(&encoded_small).expect("decode_rdb should succeed");
        assert!(decoded_entries.is_empty());
        assert_eq!(
            decoded_aux.get("redis-ver").map(String::as_str),
            Some("7.2.4")
        );
        assert_eq!(
            decoded_aux.get("redis-bits").map(String::as_str),
            Some("64")
        );
        assert_eq!(decoded_aux.get("ctime").map(String::as_str), Some("10"));
        assert_eq!(decoded_aux.get("used-mem").map(String::as_str), Some("0"));
        assert_eq!(decoded_aux.get("aof-base").map(String::as_str), Some("1"));
    }

    // ── Compact-encoding RDB decoder tests (br-frankenredis-aqgx) ──────

    /// Encode a small listpack of byte-string entries, mirroring
    /// upstream `listpack.c::lpAppend`. Test-only — production callers
    /// live in `fr-store::dump_key`.
    /// Does a retained QUICKLIST_2 body decode back to exactly this one node?
    fn fr_persist_self_check_body_holds_node(raw: &[u8], node: &[u8]) -> bool {
        super::decode_quicklist2_packed_body(raw).is_some_and(|nodes| nodes == vec![node.to_vec()])
    }

    fn build_listpack_for_test(entries: &[&[u8]]) -> Vec<u8> {
        fn push_backlen(buf: &mut Vec<u8>, len: usize) {
            if len <= 127 {
                buf.push(len as u8);
            } else if len < 16_383 {
                buf.push((len >> 7) as u8);
                buf.push(((len & 0x7F) as u8) | 0x80);
            } else {
                // Tests stay small enough that we never need >2-byte backlen.
                unreachable!("test listpack entries should not exceed 2-byte backlen");
            }
        }
        let mut entry_bytes = Vec::new();
        for entry in entries {
            let start = entry_bytes.len();
            // 6-bit literal string: tag 0x80 | len for len < 64.
            assert!(
                entry.len() < 64,
                "test helper only supports literal-string entries < 64 bytes"
            );
            entry_bytes.push(0x80 | entry.len() as u8);
            entry_bytes.extend_from_slice(entry);
            let data_len = entry_bytes.len() - start;
            push_backlen(&mut entry_bytes, data_len);
        }
        let total_bytes = (6 + entry_bytes.len() + 1) as u32;
        let entry_count = u16::try_from(entries.len()).unwrap_or(u16::MAX);
        let mut out = Vec::with_capacity(total_bytes as usize);
        out.extend_from_slice(&total_bytes.to_le_bytes());
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&entry_bytes);
        out.push(0xFF);
        out
    }

    fn build_intset_for_test(values: &[i64]) -> Vec<u8> {
        // Pick the narrowest encoding that fits everything.
        let needs_64 = values
            .iter()
            .any(|v| !(i32::MIN as i64..=i32::MAX as i64).contains(v));
        let needs_32 = !needs_64
            && values
                .iter()
                .any(|v| !(i16::MIN as i64..=i16::MAX as i64).contains(v));
        let (encoding, width) = if needs_64 {
            (8u32, 8usize)
        } else if needs_32 {
            (4u32, 4usize)
        } else {
            (2u32, 2usize)
        };
        let mut out = Vec::with_capacity(8 + values.len() * width);
        out.extend_from_slice(&encoding.to_le_bytes());
        out.extend_from_slice(&(values.len() as u32).to_le_bytes());
        // Upstream sorts intset members; the decoder doesn't require it,
        // but real upstream-produced blobs always come sorted.
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        for v in sorted {
            match width {
                2 => out.extend_from_slice(&(v as i16).to_le_bytes()),
                4 => out.extend_from_slice(&(v as i32).to_le_bytes()),
                8 => out.extend_from_slice(&v.to_le_bytes()),
                _ => unreachable!(),
            }
        }
        out
    }

    /// Wrap a raw payload as a length-prefixed RDB string and append it
    /// to `buf` (the form used by RDB compact-encoding type tags).
    fn append_rdb_wrapped_string(buf: &mut Vec<u8>, data: &[u8]) {
        rdb_encode_length(buf, data.len());
        buf.extend_from_slice(data);
    }

    fn finalize_rdb_blob(payload: &mut Vec<u8>) -> Vec<u8> {
        payload.push(RDB_OPCODE_EOF);
        let checksum = crc64_redis(payload);
        payload.extend_from_slice(&checksum.to_le_bytes());
        std::mem::take(payload)
    }

    // ── Compact-type encoder selection (br-frankenredis-91kt) ─────

    /// Helper: put a decoded value back into the spelling its ENCODED input
    /// used, so a round-trip assertion compares content rather than variant.
    ///
    /// (frankenredis-wuxai) An all-integer set is encoded as
    /// `RDB_TYPE_SET_INTSET` and, since f4781193c, decodes back as the typed
    /// [`RdbValue::IntSet`] rather than [`RdbValue::Set`] — deliberately, so the
    /// store can adopt the packed integers without a decimal round-trip. The
    /// four round-trip tests that compare `(input, decoded)` pairs predate that
    /// change and had no arm for the new variant, so they fell through to their
    /// catch-all and panicked with "kind mismatch".
    ///
    /// This renders `IntSet` back to its canonical decimal members and leaves
    /// every other value untouched, which keeps each caller's existing arms — and
    /// therefore every genuine kind mismatch — exactly as strict as before.
    fn canonicalise_decoded_set(value: &RdbValue) -> RdbValue {
        match value {
            RdbValue::IntSet(values) => {
                RdbValue::Set(values.iter().copied().map(decimal_i64_bytes).collect())
            }
            // (frankenredis-aqkvk) Same job for the hash blob: this helper exists
            // to undo encoding-shaped decode variants before a content
            // comparison, and `HashListpack` is one, exactly as `IntSet` is.
            other => super::canonicalise_rdb_value(other),
        }
    }

    /// Helper: scan `encoded` for the leading type byte of the entry
    /// for `key`. Skips REDIS magic, AUX records, SELECTDB / RESIZEDB,
    /// and any expiry opcodes. Used by the compact-encoder tests to
    /// confirm the chosen RDB type tag without decoding the full file.
    fn type_byte_for_key(encoded: &[u8], key: &[u8]) -> Option<u8> {
        let (_, aux) = decode_rdb(encoded).ok()?;
        // Sanity: header should have at least one aux field for
        // upstream-shaped output (we don't pin a specific one here).
        let _ = aux;
        // Re-walk the bytes manually to find the type byte preceding
        // the key marker. The key wire form is rdb_encode_length(len)
        // + key_bytes; we look for that exact 2..N-byte sequence.
        let mut wire_key = Vec::new();
        rdb_encode_length(&mut wire_key, key.len());
        wire_key.extend_from_slice(key);
        let mut idx = 0;
        while idx + wire_key.len() <= encoded.len() {
            if encoded[idx..idx + wire_key.len()] == wire_key[..] {
                if idx > 0 {
                    return Some(encoded[idx - 1]);
                }
                return None;
            }
            idx += 1;
        }
        None
    }

    fn compact_listpack_payload_for_key(encoded: &[u8], key: &[u8]) -> Option<Vec<u8>> {
        let mut wire_key = Vec::new();
        rdb_encode_length(&mut wire_key, key.len());
        wire_key.extend_from_slice(key);
        let mut idx = 0;
        while idx + wire_key.len() <= encoded.len() {
            if encoded[idx..idx + wire_key.len()] == wire_key[..] {
                let cursor = idx + wire_key.len();
                let (payload, _) = rdb_decode_string(&encoded[cursor..])?;
                return Some(payload);
            }
            idx += 1;
        }
        None
    }

    #[test]
    fn encode_rdb_default_options_emit_canonical_type_tags() {
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"s_canon".to_vec(),
                value: RdbValue::Set(vec![b"alpha".to_vec(), b"beta".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"h_canon".to_vec(),
                value: RdbValue::Hash(vec![(b"f".to_vec(), b"v".to_vec())]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_canon".to_vec(),
                value: RdbValue::SortedSet(vec![(b"a".to_vec(), 1.0)]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"l_canon".to_vec(),
                value: RdbValue::List(vec![b"x".to_vec(), b"y".to_vec()]),
                expire_ms: None,
            },
        ];
        let encoded = encode_rdb_with_options(&entries, &[], RdbEncodeOptions::default());
        // Default `RdbEncodeOptions` remains the explicit canonical-only
        // opt-out for tests or call sites that need the historical tags.
        assert_eq!(type_byte_for_key(&encoded, b"s_canon"), Some(RDB_TYPE_SET));
        assert_eq!(type_byte_for_key(&encoded, b"h_canon"), Some(RDB_TYPE_HASH));
        assert_eq!(
            type_byte_for_key(&encoded, b"z_canon"),
            Some(RDB_TYPE_ZSET_2)
        );
        assert_eq!(type_byte_for_key(&encoded, b"l_canon"), Some(RDB_TYPE_LIST));
    }

    #[test]
    fn encode_rdb_default_wrapper_emits_compact_type_tags() {
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"s_intset".to_vec(),
                value: RdbValue::Set(vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"s_listpack".to_vec(),
                value: RdbValue::Set(vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"h_listpack".to_vec(),
                value: RdbValue::Hash(vec![(b"f".to_vec(), b"v".to_vec())]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_listpack".to_vec(),
                value: RdbValue::SortedSet(vec![(b"a".to_vec(), 1.0)]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"l_quicklist".to_vec(),
                value: RdbValue::List(vec![b"x".to_vec(), b"y".to_vec()]),
                expire_ms: None,
            },
        ];
        let encoded = encode_rdb(&entries, &[]);
        assert_eq!(
            type_byte_for_key(&encoded, b"s_intset"),
            Some(RDB_TYPE_SET_INTSET)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"s_listpack"),
            Some(RDB_TYPE_SET_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"h_listpack"),
            Some(RDB_TYPE_HASH_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_listpack"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"l_quicklist"),
            Some(RDB_TYPE_LIST_QUICKLIST_2)
        );
    }

    #[test]
    fn encode_rdb_compact_zset_listpack_orders_scores_like_redis() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"z".to_vec(),
            value: RdbValue::SortedSet(vec![
                (b"c".to_vec(), 7.25),
                (b"b".to_vec(), 2.5),
                (b"aa".to_vec(), 1.0),
                (b"a".to_vec(), 1.0),
            ]),
            expire_ms: None,
        }];

        let encoded = encode_rdb(&entries, &[]);
        assert_eq!(
            type_byte_for_key(&encoded, b"z"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );

        let (decoded, _) = decode_rdb(&encoded).expect("decode compact zset listpack");
        match &canonicalise_rdb_value(&decoded[0].value) {
            RdbValue::SortedSet(members) => {
                let actual: Vec<(&[u8], f64)> = members
                    .iter()
                    .map(|(member, score)| (member.as_slice(), *score))
                    .collect();
                let expected: Vec<(&[u8], f64)> = vec![
                    (&b"a"[..], 1.0),
                    (&b"aa"[..], 1.0),
                    (&b"b"[..], 2.5),
                    (&b"c"[..], 7.25),
                ];
                assert_eq!(actual, expected);
            }
            other => assert!(
                matches!(other, RdbValue::SortedSet(_)),
                "expected sorted set after compact zset decode"
            ),
        }
    }

    #[test]
    fn encode_rdb_compact_zset_presorted_input_is_byte_identical() {
        let presorted = vec![RdbEntry {
            db: 0,
            key: b"z".to_vec(),
            value: RdbValue::SortedSet(vec![
                (b"neg".to_vec(), -7.0),
                (b"same-a".to_vec(), 2.0),
                (b"same-b".to_vec(), 2.0),
                (b"frac".to_vec(), 3.5),
                (b"large".to_vec(), 4095.0),
            ]),
            expire_ms: None,
        }];
        let unsorted = vec![RdbEntry {
            db: 0,
            key: b"z".to_vec(),
            value: RdbValue::SortedSet(vec![
                (b"large".to_vec(), 4095.0),
                (b"same-b".to_vec(), 2.0),
                (b"neg".to_vec(), -7.0),
                (b"frac".to_vec(), 3.5),
                (b"same-a".to_vec(), 2.0),
            ]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&presorted, &[]);

        assert_eq!(encoded, encode_rdb(&unsorted, &[]));
        assert_eq!(
            type_byte_for_key(&encoded, b"z"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );
    }

    #[test]
    fn encode_rdb_compact_listpacks_integer_encode_numeric_strings_like_redis() {
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"s_listpack".to_vec(),
                value: RdbValue::Set(vec![b"alpha".to_vec(), b"127".to_vec(), b"4095".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"h_listpack".to_vec(),
                value: RdbValue::Hash(vec![
                    (b"field".to_vec(), b"127".to_vec()),
                    (b"4095".to_vec(), b"value".to_vec()),
                ]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_listpack".to_vec(),
                value: RdbValue::SortedSet(vec![
                    (b"127".to_vec(), 1.0),
                    (b"member".to_vec(), 4095.0),
                    (b"other".to_vec(), 2.5),
                ]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_int_listpack".to_vec(),
                value: RdbValue::SortedSet(vec![
                    (b"same-b".to_vec(), 2.0),
                    (b"large".to_vec(), 4095.0),
                    (b"zero".to_vec(), 0.0),
                    (b"same-a".to_vec(), 2.0),
                    (b"neg".to_vec(), -7.0),
                ]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_mixed_listpack".to_vec(),
                value: RdbValue::SortedSet(vec![
                    (b"frac-b".to_vec(), 3.5),
                    (b"int-high".to_vec(), 4.0),
                    (b"frac-a".to_vec(), 3.5),
                    (b"neg".to_vec(), -2.0),
                ]),
                expire_ms: None,
            },
        ];

        let encoded = encode_rdb(&entries, &[]);
        assert_eq!(
            type_byte_for_key(&encoded, b"s_listpack"),
            Some(RDB_TYPE_SET_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"h_listpack"),
            Some(RDB_TYPE_HASH_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_listpack"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_int_listpack"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_mixed_listpack"),
            Some(RDB_TYPE_ZSET_LISTPACK)
        );

        let set_payload = compact_listpack_payload_for_key(&encoded, b"s_listpack")
            .expect("set listpack payload");
        let set_entries = crate::listpack::decode_listpack(&set_payload).expect("decode set lp");
        assert_eq!(
            set_entries,
            vec![
                crate::listpack::ListpackEntry::String(b"alpha".to_vec()),
                crate::listpack::ListpackEntry::Integer(127),
                crate::listpack::ListpackEntry::Integer(4095),
            ]
        );

        let hash_payload = compact_listpack_payload_for_key(&encoded, b"h_listpack")
            .expect("hash listpack payload");
        let hash_entries = crate::listpack::decode_listpack(&hash_payload).expect("decode hash lp");
        assert_eq!(
            hash_entries,
            vec![
                crate::listpack::ListpackEntry::String(b"field".to_vec()),
                crate::listpack::ListpackEntry::Integer(127),
                crate::listpack::ListpackEntry::Integer(4095),
                crate::listpack::ListpackEntry::String(b"value".to_vec()),
            ]
        );

        let zset_payload = compact_listpack_payload_for_key(&encoded, b"z_listpack")
            .expect("zset listpack payload");
        let zset_entries = crate::listpack::decode_listpack(&zset_payload).expect("decode zset lp");
        assert_eq!(
            zset_entries,
            vec![
                crate::listpack::ListpackEntry::Integer(127),
                crate::listpack::ListpackEntry::Integer(1),
                crate::listpack::ListpackEntry::String(b"other".to_vec()),
                crate::listpack::ListpackEntry::String(b"2.5".to_vec()),
                crate::listpack::ListpackEntry::String(b"member".to_vec()),
                crate::listpack::ListpackEntry::Integer(4095),
            ]
        );

        let zset_int_payload = compact_listpack_payload_for_key(&encoded, b"z_int_listpack")
            .expect("integer zset listpack payload");
        let zset_int_entries =
            crate::listpack::decode_listpack(&zset_int_payload).expect("decode integer zset lp");
        assert_eq!(
            zset_int_entries,
            vec![
                crate::listpack::ListpackEntry::String(b"neg".to_vec()),
                crate::listpack::ListpackEntry::Integer(-7),
                crate::listpack::ListpackEntry::String(b"zero".to_vec()),
                crate::listpack::ListpackEntry::Integer(0),
                crate::listpack::ListpackEntry::String(b"same-a".to_vec()),
                crate::listpack::ListpackEntry::Integer(2),
                crate::listpack::ListpackEntry::String(b"same-b".to_vec()),
                crate::listpack::ListpackEntry::Integer(2),
                crate::listpack::ListpackEntry::String(b"large".to_vec()),
                crate::listpack::ListpackEntry::Integer(4095),
            ]
        );

        let zset_mixed_payload = compact_listpack_payload_for_key(&encoded, b"z_mixed_listpack")
            .expect("mixed-score zset listpack payload");
        let zset_mixed_entries =
            crate::listpack::decode_listpack(&zset_mixed_payload).expect("decode mixed zset lp");
        assert_eq!(
            zset_mixed_entries,
            vec![
                crate::listpack::ListpackEntry::String(b"neg".to_vec()),
                crate::listpack::ListpackEntry::Integer(-2),
                crate::listpack::ListpackEntry::String(b"frac-a".to_vec()),
                crate::listpack::ListpackEntry::String(b"3.5".to_vec()),
                crate::listpack::ListpackEntry::String(b"frac-b".to_vec()),
                crate::listpack::ListpackEntry::String(b"3.5".to_vec()),
                crate::listpack::ListpackEntry::String(b"int-high".to_vec()),
                crate::listpack::ListpackEntry::Integer(4),
            ]
        );
    }

    #[test]
    fn compact_hash_listpack_direct_emit_matches_flat_reference() {
        let fields = vec![
            (b"field".to_vec(), b"127".to_vec()),
            (b"4095".to_vec(), b"value".to_vec()),
            (b"neg".to_vec(), b"-2".to_vec()),
            (b"bytes".to_vec(), b"hello\0world".to_vec()),
        ];
        let direct = encode_hash_listpack_blob(&fields).expect("direct hash listpack");
        let flat: Vec<&[u8]> = fields
            .iter()
            .flat_map(|(field, value)| [field.as_slice(), value.as_slice()])
            .collect();
        let reference = encode_listpack_strings_blob(&flat).expect("flat hash listpack reference");

        assert_eq!(direct, reference);
        assert_eq!(
            u16::from_le_bytes(direct[4..6].try_into().expect("listpack count")),
            flat.len() as u16
        );

        let decoded = crate::listpack::decode_listpack(&direct).expect("decode direct hash lp");
        assert_eq!(
            decoded,
            vec![
                crate::listpack::ListpackEntry::String(b"field".to_vec()),
                crate::listpack::ListpackEntry::Integer(127),
                crate::listpack::ListpackEntry::Integer(4095),
                crate::listpack::ListpackEntry::String(b"value".to_vec()),
                crate::listpack::ListpackEntry::String(b"neg".to_vec()),
                crate::listpack::ListpackEntry::Integer(-2),
                crate::listpack::ListpackEntry::String(b"bytes".to_vec()),
                crate::listpack::ListpackEntry::String(b"hello\0world".to_vec()),
            ]
        );
    }

    #[test]
    fn compact_set_listpack_direct_emit_matches_flat_reference() {
        let members = vec![
            b"alpha".to_vec(),
            b"127".to_vec(),
            b"4095".to_vec(),
            b"-2".to_vec(),
            b"hello\0world".to_vec(),
        ];
        let direct = encode_set_listpack_blob(&members).expect("direct set listpack");
        let flat: Vec<&[u8]> = members.iter().map(Vec::as_slice).collect();
        let reference = encode_listpack_strings_blob(&flat).expect("flat set listpack reference");

        assert_eq!(direct, reference);
        assert_eq!(
            u16::from_le_bytes(direct[4..6].try_into().expect("listpack count")),
            flat.len() as u16
        );

        let decoded = crate::listpack::decode_listpack(&direct).expect("decode direct set lp");
        assert_eq!(
            decoded,
            vec![
                crate::listpack::ListpackEntry::String(b"alpha".to_vec()),
                crate::listpack::ListpackEntry::Integer(127),
                crate::listpack::ListpackEntry::Integer(4095),
                crate::listpack::ListpackEntry::Integer(-2),
                crate::listpack::ListpackEntry::String(b"hello\0world".to_vec()),
            ]
        );
    }

    #[test]
    fn streaming_listpack_blob_encoders_match_borrowed() {
        let thresholds = CompactRdbThresholds::default();

        // 1. Set: valid mixed members (not all ints)
        let set_members: Vec<&[u8]> = vec![b"alpha", b"127", b"4095", b"-2", b"hello\0world"];
        let total_set_bytes: usize = set_members.iter().map(|m| m.len()).sum();
        let set_borrowed = encode_set_listpack_blob_borrowed(&set_members, &thresholds);
        let set_streamed_none = encode_set_listpack_blob_from_iter(
            set_members.iter().copied(),
            set_members.len(),
            None,
            &thresholds,
        );
        let set_streamed_some = encode_set_listpack_blob_from_iter(
            set_members.iter().copied(),
            set_members.len(),
            Some(total_set_bytes),
            &thresholds,
        );
        assert!(set_borrowed.is_some());
        assert_eq!(set_borrowed, set_streamed_none);
        assert_eq!(set_borrowed, set_streamed_some);

        // Set: all ints should return None (intset preferred)
        let set_ints: Vec<&[u8]> = vec![b"1", b"2", b"3"];
        assert_eq!(
            encode_set_listpack_blob_borrowed(&set_ints, &thresholds),
            None
        );
        assert_eq!(
            encode_set_listpack_blob_from_iter(
                set_ints.iter().copied(),
                set_ints.len(),
                None,
                &thresholds,
            ),
            None
        );

        // 2. Hash: field-value pairs
        let hash_pairs: Vec<(&[u8], &[u8])> = vec![
            (b"f1", b"v1"),
            (b"f2", b"val2"),
            (b"field_three", b"value_three"),
        ];
        let total_hash_bytes: usize = hash_pairs.iter().map(|(f, v)| f.len() + v.len()).sum();
        let hash_borrowed = encode_hash_listpack_blob_borrowed(&hash_pairs, &thresholds);
        let hash_streamed_none = encode_hash_listpack_blob_from_iter(
            hash_pairs.iter().copied(),
            hash_pairs.len(),
            None,
            &thresholds,
        );
        let hash_streamed_some = encode_hash_listpack_blob_from_iter(
            hash_pairs.iter().copied(),
            hash_pairs.len(),
            Some(total_hash_bytes),
            &thresholds,
        );
        assert!(hash_borrowed.is_some());
        assert_eq!(hash_borrowed, hash_streamed_none);
        assert_eq!(hash_borrowed, hash_streamed_some);

        // 3. Sorted Set: member-score pairs (in ascending score/lex order)
        let zset_pairs: Vec<(&[u8], f64)> =
            vec![(b"a", 1.0), (b"b", 2.5), (b"c", 10.0), (b"d", 10.0)];
        let total_zset_bytes: usize = zset_pairs.iter().map(|(m, _)| m.len()).sum();
        let zset_borrowed = encode_zset_listpack_blob_borrowed(&zset_pairs, &thresholds);
        let zset_streamed_none = encode_zset_listpack_blob_from_sorted_iter(
            zset_pairs.iter().copied(),
            zset_pairs.len(),
            None,
            &thresholds,
        );
        let zset_streamed_some = encode_zset_listpack_blob_from_sorted_iter(
            zset_pairs.iter().copied(),
            zset_pairs.len(),
            Some(total_zset_bytes),
            &thresholds,
        );
        assert!(zset_borrowed.is_some());
        assert_eq!(zset_borrowed, zset_streamed_none);
        assert_eq!(zset_borrowed, zset_streamed_some);

        // Zset with NaN score should return None
        let zset_nan: Vec<(&[u8], f64)> = vec![(b"a", f64::NAN)];
        assert_eq!(
            encode_zset_listpack_blob_borrowed(&zset_nan, &thresholds),
            None
        );
        assert_eq!(
            encode_zset_listpack_blob_from_sorted_iter(
                zset_nan.iter().copied(),
                zset_nan.len(),
                None,
                &thresholds,
            ),
            None
        );
    }

    #[test]
    fn encode_rdb_with_compact_options_emits_compact_type_tags() {
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"s_intset".to_vec(),
                value: RdbValue::Set(vec![b"1".to_vec(), b"2".to_vec(), b"3".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"s_listpack".to_vec(),
                value: RdbValue::Set(vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"h_listpack".to_vec(),
                value: RdbValue::Hash(vec![
                    (b"f1".to_vec(), b"v1".to_vec()),
                    (b"f2".to_vec(), b"v2".to_vec()),
                ]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_listpack".to_vec(),
                value: RdbValue::SortedSet(vec![
                    (b"a".to_vec(), 1.0),
                    (b"b".to_vec(), 2.5),
                    (b"c".to_vec(), 7.25),
                ]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"l_quicklist".to_vec(),
                value: RdbValue::List(vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]),
                expire_ms: None,
            },
        ];
        let opts = RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        };
        let encoded = encode_rdb_with_options(&entries, &[], opts);

        assert_eq!(
            type_byte_for_key(&encoded, b"s_intset"),
            Some(RDB_TYPE_SET_INTSET),
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"s_listpack"),
            Some(RDB_TYPE_SET_LISTPACK),
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"h_listpack"),
            Some(RDB_TYPE_HASH_LISTPACK),
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_listpack"),
            Some(RDB_TYPE_ZSET_LISTPACK),
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"l_quicklist"),
            Some(RDB_TYPE_LIST_QUICKLIST_2),
        );

        // Round-trip back through decode_rdb — every emitted shape
        // must restore byte-identical content.
        let (decoded, _) = decode_rdb(&encoded).expect("compact-encoded RDB should decode");
        assert_eq!(decoded.len(), entries.len());
        for original in &entries {
            let restored = decoded
                .iter()
                .find(|d| d.key == original.key)
                .unwrap_or_else(|| panic!("missing key {:?} in decoded", original.key));
            let restored_value = canonicalise_decoded_set(&restored.value);
            match (&original.value, &restored_value) {
                (RdbValue::Set(a), RdbValue::Set(b)) => {
                    let mut a = a.clone();
                    let mut b = b.clone();
                    a.sort();
                    b.sort();
                    assert_eq!(a, b, "set round-trip drift on key {:?}", original.key);
                }
                (RdbValue::Hash(a), RdbValue::Hash(b)) => {
                    let mut a = a.clone();
                    let mut b = b.clone();
                    a.sort();
                    b.sort();
                    assert_eq!(a, b, "hash round-trip drift on key {:?}", original.key);
                }
                (RdbValue::SortedSet(a), RdbValue::SortedSet(b)) => {
                    assert_eq!(a.len(), b.len());
                    for ((am, asc), (bm, bsc)) in a.iter().zip(b.iter()) {
                        assert_eq!(am, bm, "zset member drift");
                        assert!((asc - bsc).abs() < 1e-9, "zset score drift");
                    }
                }
                (RdbValue::List(a), RdbValue::List(b)) => {
                    assert_eq!(a, b, "list round-trip drift on key {:?}", original.key);
                }
                _ => panic!("kind mismatch on key {:?}", original.key),
            }
        }
    }

    #[test]
    fn encode_rdb_compact_falls_back_to_canonical_above_thresholds() {
        // Set with all-integer members BUT >set_max_intset_entries:
        // upstream falls through intset → listpack → hashtable. With
        // 600 entries (over both intset=512 and listpack=128), the
        // canonical RDB_TYPE_SET should win.
        let big_int_members: Vec<Vec<u8>> =
            (0..600).map(|i: i64| i.to_string().into_bytes()).collect();
        // Hash with one value > hash_max_listpack_value (64 bytes).
        let big_hash = vec![(b"f".to_vec(), vec![b'x'; 100])];
        // Set with one member > set_max_listpack_value.
        let big_set = vec![b"a".to_vec(), vec![b'b'; 100]];
        // Zset with one member > zset_max_listpack_value.
        let big_zset = vec![(b"a".to_vec(), 1.0), (vec![b'm'; 100], 2.0)];

        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"s_big_int".to_vec(),
                value: RdbValue::Set(big_int_members),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"h_big_value".to_vec(),
                value: RdbValue::Hash(big_hash),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"s_big_value".to_vec(),
                value: RdbValue::Set(big_set),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"z_big_value".to_vec(),
                value: RdbValue::SortedSet(big_zset),
                expire_ms: None,
            },
        ];
        let opts = RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        };
        let encoded = encode_rdb_with_options(&entries, &[], opts);

        // All four must fall back to canonical (non-compact) tags.
        assert_eq!(
            type_byte_for_key(&encoded, b"s_big_int"),
            Some(RDB_TYPE_SET),
            "600-entry integer set must overshoot intset threshold (512) into RDB_TYPE_SET",
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"h_big_value"),
            Some(RDB_TYPE_HASH),
            "100-byte value must overshoot hash listpack value threshold (64) into RDB_TYPE_HASH",
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"s_big_value"),
            Some(RDB_TYPE_SET),
            "100-byte member must overshoot set listpack value threshold (64) into RDB_TYPE_SET",
        );
        assert_eq!(
            type_byte_for_key(&encoded, b"z_big_value"),
            Some(RDB_TYPE_ZSET_2),
            "100-byte member must overshoot zset listpack value threshold (64) into RDB_TYPE_ZSET_2",
        );

        // Decode round-trip must still succeed (the canonical-shape
        // emitter has been on this path the whole time).
        let (decoded, _) = decode_rdb(&encoded).expect("compact fallback RDB should decode");
        assert_eq!(decoded.len(), entries.len());
    }

    #[test]
    fn encode_rdb_compact_set_intset_rejects_non_canonical_integers() {
        // Members "+1" and "01" parse as integers but DON'T round-trip
        // to the same byte string — upstream's intset encoder rejects
        // these. The encoder must fall back to the listpack form (or
        // canonical hashtable if listpack is over threshold).
        let opts = RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        };
        for non_canonical in [b"+1".to_vec(), b"01".to_vec(), b" 1".to_vec()] {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"s".to_vec(),
                value: RdbValue::Set(vec![non_canonical.clone(), b"2".to_vec()]),
                expire_ms: None,
            }];
            let encoded = encode_rdb_with_options(&entries, &[], opts);
            // Must not be intset — intset would round-trip "+1" to "1"
            // and lose the original byte form.
            assert_ne!(
                type_byte_for_key(&encoded, b"s"),
                Some(RDB_TYPE_SET_INTSET),
                "non-canonical integer member {:?} must NOT trigger intset encoding",
                non_canonical,
            );
        }
    }

    #[test]
    fn compact_set_intset_noalloc_canonical_check_matches_roundtrip_oracle() {
        fn old_roundtrip_accepts(raw: &[u8]) -> bool {
            let Ok(s) = std::str::from_utf8(raw) else {
                return false;
            };
            let Ok(value) = s.parse::<i64>() else {
                return false;
            };
            value.to_string().as_bytes() == raw
        }

        let thresholds = CompactRdbThresholds::default();
        let cases: Vec<Vec<Vec<u8>>> = vec![
            vec![
                b"0".to_vec(),
                b"1".to_vec(),
                b"-2".to_vec(),
                b"9223372036854775807".to_vec(),
            ],
            vec![
                b"-9223372036854775808".to_vec(),
                b"42".to_vec(),
                b"-4096".to_vec(),
            ],
            vec![b"+1".to_vec(), b"2".to_vec()],
            vec![b"01".to_vec(), b"2".to_vec()],
            vec![b"-0".to_vec(), b"2".to_vec()],
            vec![b" 1".to_vec(), b"2".to_vec()],
            vec![b"1 ".to_vec(), b"2".to_vec()],
            vec![b"9223372036854775808".to_vec(), b"2".to_vec()],
            vec![b"-9223372036854775809".to_vec(), b"2".to_vec()],
            vec![b"\xff".to_vec(), b"2".to_vec()],
        ];

        for members in cases {
            let expected = members.iter().all(|raw| old_roundtrip_accepts(raw));
            assert_eq!(
                encode_compact_set_intset(&members, &thresholds).is_some(),
                expected,
                "compact intset selection drift for {members:?}"
            );
        }
    }

    /// br-frankenredis-91kt acceptance: for compact-encoded
    /// upstream-shaped RDB blobs (the seeds emitted by
    /// `fuzz/scripts/gen_compact_rdb_seeds.py`), `decode_rdb` followed
    /// by the default `encode_rdb` wrapper must re-emit the same compact
    /// payload byte-for-byte. This covers the compact type families whose
    /// encoder selection used to drift to canonical tags.
    #[test]
    fn compact_encoder_reemits_upstream_shaped_seeds_byte_identically() {
        let corpus_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/corpus/fuzz_rdb_decoder");
        if !corpus_root.exists() {
            eprintln!(
                "[SKIP] fuzz corpus dir {} not present",
                corpus_root.display()
            );
            return;
        }

        let zset_listpack = encode_listpack_strings_blob(&[
            b"d".as_slice(),
            b"-3.14159".as_slice(),
            b"a".as_slice(),
            b"1".as_slice(),
            b"b".as_slice(),
            b"2.5".as_slice(),
            b"c".as_slice(),
            b"7.25".as_slice(),
        ])
        .expect("encode sorted compact zset listpack");
        let mut zset_payload = Vec::new();
        rdb_encode_length(&mut zset_payload, zset_listpack.len());
        zset_payload.extend_from_slice(&zset_listpack);

        let mut well_formed: Vec<(&str, u8, Vec<u8>, Vec<u8>)> = Vec::new();
        for (seed_name, expected_tag, key) in [
            (
                "compact_intset_small_16bit",
                RDB_TYPE_SET_INTSET,
                b"si".as_slice(),
            ),
            (
                "compact_set_listpack",
                RDB_TYPE_SET_LISTPACK,
                b"slp".as_slice(),
            ),
            (
                "compact_hash_listpack",
                RDB_TYPE_HASH_LISTPACK,
                b"hlp".as_slice(),
            ),
            (
                "compact_quicklist2_packed",
                RDB_TYPE_LIST_QUICKLIST_2,
                b"lq".as_slice(),
            ),
        ] {
            let path = corpus_root.join(seed_name);
            let bytes = std::fs::read(&path).expect("read compact corpus seed");
            well_formed.push((seed_name, expected_tag, key.to_vec(), bytes));
        }
        well_formed.push((
            "compact_zset_listpack_sorted_by_score",
            RDB_TYPE_ZSET_LISTPACK,
            b"zlp".to_vec(),
            encode_single_raw_rdb_entry(RDB_TYPE_ZSET_LISTPACK, b"zlp", &zset_payload),
        ));

        for (seed_name, expected_tag, key, seed_bytes) in well_formed {
            let (entries, _) =
                decode_rdb(&seed_bytes).expect("decode upstream-shaped compact seed");

            let re_emitted = encode_rdb(&entries, &[]);

            let re_emitted_tag =
                type_byte_for_key(&re_emitted, &key).expect("re-emitted compact RDB missing key");
            assert_eq!(
                re_emitted_tag,
                expected_tag,
                "compact re-emit drifted: seed {seed_name} (key {:?}) decoded → \
                 re-encoded with type byte 0x{:02X}, expected 0x{:02X}",
                std::str::from_utf8(&key).unwrap_or("?"),
                re_emitted_tag,
                expected_tag,
            );

            assert_eq!(
                re_emitted, seed_bytes,
                "compact re-emit must be byte-identical for seed {seed_name}"
            );
        }
    }

    /// Mirrors the invariants enforced by the libfuzzer harness in
    /// `fuzz/fuzz_targets/fuzz_rdb_encode_round_trip.rs`. Runs in
    /// regular `cargo test` (no nightly / libfuzzer infra needed) so a
    /// future regression in `encode_rdb_with_options` would be caught
    /// before it reaches the fuzz pipeline. Each fixture is a shape
    /// libfuzzer is known to mutate into via the seed corpus committed
    /// alongside the harness. (br-frankenredis-91kt fuzz follow-up)
    #[test]
    fn encode_rdb_round_trip_invariants_for_fuzz_seeds() {
        // Fixtures: (name, RdbValue, opts.compact)
        // Each invariant runs both sides (compact / canonical-only) so
        // a divergence in either path is caught.
        let fixtures: &[(&str, RdbValue)] = &[
            ("string_short", RdbValue::String(b"hello world".to_vec())),
            (
                "string_long",
                RdbValue::String(b"abc".repeat(50)), // 150 bytes — triggers LZF
            ),
            (
                "list_small",
                RdbValue::List(vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]),
            ),
            (
                "list_long_element",
                RdbValue::List(vec![b"x".repeat(8500)]), // overflows quicklist size
            ),
            (
                "set_intset",
                RdbValue::Set(vec![
                    b"1".to_vec(),
                    b"2".to_vec(),
                    b"3".to_vec(),
                    b"100".to_vec(),
                    b"-5".to_vec(),
                ]),
            ),
            (
                "set_listpack",
                RdbValue::Set(vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]),
            ),
            (
                "set_canonical",
                RdbValue::Set(
                    (0..200)
                        .map(|i: i32| format!("m{i}").into_bytes())
                        .collect(),
                ),
            ),
            (
                "hash_listpack",
                RdbValue::Hash(vec![
                    (b"f1".to_vec(), b"v1".to_vec()),
                    (b"f2".to_vec(), b"v2".to_vec()),
                    (b"f3".to_vec(), b"v3".to_vec()),
                ]),
            ),
            (
                "hash_canonical",
                RdbValue::Hash(
                    (0..600)
                        .map(|i: i32| (format!("f{i}").into_bytes(), format!("v{i}").into_bytes()))
                        .collect(),
                ),
            ),
            (
                "zset_listpack",
                RdbValue::SortedSet(vec![
                    (b"a".to_vec(), 1.0),
                    (b"b".to_vec(), 2.5),
                    (b"c".to_vec(), -3.5),
                ]),
            ),
        ];

        for (name, value) in fixtures {
            for compact in [None, Some(CompactRdbThresholds::default())] {
                let label = if compact.is_some() {
                    "compact"
                } else {
                    "canonical"
                };
                let entries = vec![RdbEntry {
                    db: 0,
                    key: name.as_bytes().to_vec(),
                    value: value.clone(),
                    expire_ms: None,
                }];
                let opts = RdbEncodeOptions { compact };
                let encoded = encode_rdb_with_options(&entries, &[], opts);

                // Invariant: REDIS magic + 8-byte CRC trailer.
                assert!(
                    encoded.starts_with(b"REDIS"),
                    "[{label}] {name}: missing REDIS magic"
                );
                assert!(encoded.len() > 18, "[{label}] {name}: encoded too short");

                // Invariant: decode_rdb must accept what
                // encode_rdb_with_options produced.
                let (decoded, _aux) = decode_rdb(&encoded).unwrap_or_else(|e| {
                    panic!(
                        "[{label}] {name}: decode_rdb rejected encoder output: {e:?}\n\
                         encoded.len()={}\nfirst 64: {:02x?}",
                        encoded.len(),
                        &encoded[..encoded.len().min(64)],
                    )
                });
                assert_eq!(
                    decoded.len(),
                    1,
                    "[{label}] {name}: round-trip dropped entry"
                );
                assert_eq!(
                    decoded[0].key,
                    name.as_bytes(),
                    "[{label}] {name}: round-trip key drift",
                );

                // Invariant: shape-equivalent round-trip (under
                // canonicalisation for unordered shapes, and for the typed
                // intset spelling the decoder now returns).
                let decoded_value = canonicalise_decoded_set(&decoded[0].value);
                match (value, &decoded_value) {
                    (RdbValue::String(a), RdbValue::String(b)) => {
                        assert_eq!(a, b, "[{label}] {name}: string drift")
                    }
                    (RdbValue::List(a), RdbValue::List(b)) => {
                        assert_eq!(a, b, "[{label}] {name}: list drift")
                    }
                    // A plain-RDB_TYPE_SET set decodes to SetHashtable, so a `Set`
                    // input that didn't fit listpack/intset round-trips to
                    // SetHashtable; compare members regardless of which set
                    // variant each side is. (frankenredis-39is8)
                    (
                        RdbValue::Set(a) | RdbValue::SetHashtable(a),
                        RdbValue::Set(b) | RdbValue::SetHashtable(b),
                    ) => {
                        let mut x = a.clone();
                        let mut y = b.clone();
                        x.sort();
                        y.sort();
                        assert_eq!(x, y, "[{label}] {name}: set drift");
                    }
                    (RdbValue::Hash(a), RdbValue::Hash(b)) => {
                        let mut x = a.clone();
                        let mut y = b.clone();
                        x.sort();
                        y.sort();
                        assert_eq!(x, y, "[{label}] {name}: hash drift");
                    }
                    (RdbValue::SortedSet(a), RdbValue::SortedSet(b)) => {
                        assert_eq!(a.len(), b.len(), "[{label}] {name}: zset card drift");
                        let mut x = a.clone();
                        let mut y = b.clone();
                        x.sort_by(|p, q| {
                            p.0.cmp(&q.0)
                                .then(p.1.partial_cmp(&q.1).unwrap_or(std::cmp::Ordering::Equal))
                        });
                        y.sort_by(|p, q| {
                            p.0.cmp(&q.0)
                                .then(p.1.partial_cmp(&q.1).unwrap_or(std::cmp::Ordering::Equal))
                        });
                        for (xi, yi) in x.iter().zip(y.iter()) {
                            assert_eq!(xi.0, yi.0, "[{label}] {name}: zset member drift");
                            assert!(
                                (xi.1 - yi.1).abs() < 1e-9,
                                "[{label}] {name}: zset score drift {} vs {}",
                                xi.1,
                                yi.1
                            );
                        }
                    }
                    _ => panic!("[{label}] {name}: kind mismatch"),
                }
            }
        }
    }

    #[test]
    fn encode_rdb_compact_zset_listpack_rejects_nan() {
        // The compact encoder must decline NaN. The ordinary encoding can
        // represent its bits, but the loader must reject the invalid score.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"z_nan".to_vec(),
            value: RdbValue::SortedSet(vec![(b"a".to_vec(), f64::NAN)]),
            expire_ms: None,
        }];
        let opts = RdbEncodeOptions {
            compact: Some(CompactRdbThresholds::default()),
        };
        let mut encoded_entry = Vec::new();
        encode_rdb_entry(&mut encoded_entry, &entries[0], &opts, false);
        assert_eq!(
            encoded_entry.first(),
            Some(&RDB_TYPE_ZSET_2),
            "NaN score must force fallback to RDB_TYPE_ZSET_2",
        );
        let encoded = encode_rdb_with_options(&entries, &[], opts);
        assert!(matches!(
            decode_rdb(&encoded),
            Err(PersistError::InvalidFrame)
        ));
    }

    fn plain_collection_rdb_with_members(
        type_byte: u8,
        members: &[&[u8]],
        expire_ms: Option<u64>,
    ) -> Vec<u8> {
        let mut blob = b"REDIS0011".to_vec();
        if let Some(deadline) = expire_ms {
            blob.push(RDB_OPCODE_EXPIRETIME_MS);
            blob.extend_from_slice(&deadline.to_le_bytes());
        }
        blob.push(type_byte);
        rdb_encode_string(&mut blob, b"collection");
        rdb_encode_length(&mut blob, members.len());
        for member in members {
            rdb_encode_string(&mut blob, member);
            match type_byte {
                RDB_TYPE_SET => {}
                RDB_TYPE_HASH => rdb_encode_string(&mut blob, b"same-value"),
                RDB_TYPE_ZSET => blob.extend_from_slice(b"\x011"),
                RDB_TYPE_ZSET_2 => blob.extend_from_slice(&1.0_f64.to_le_bytes()),
                _ => panic!("expected a plain collection type"),
            }
        }
        finalize_rdb_blob(&mut blob)
    }

    #[test]
    fn rdb_plain_collections_reject_duplicate_members_before_expiry_filtering() {
        let long_member = vec![b'x'; 65];
        let repeated_members: &[&[u8]] = &[b"", b"\0\xff", &long_member];
        for type_byte in [RDB_TYPE_SET, RDB_TYPE_ZSET, RDB_TYPE_ZSET_2] {
            for &member in repeated_members {
                for expire_ms in [None, Some(1)] {
                    let members = [member, b"other", member];
                    let bytes = plain_collection_rdb_with_members(type_byte, &members, expire_ms);
                    assert!(
                        matches!(decode_rdb_prefix(&bytes), Err(PersistError::InvalidFrame)),
                        "accepted duplicate member in type {type_byte}, expiry {expire_ms:?}"
                    );
                    assert!(
                        matches!(decode_rdb(&bytes), Err(PersistError::InvalidFrame)),
                        "standalone RDB reader accepted duplicate member"
                    );

                    let mut aof = bytes;
                    aof.extend_from_slice(b"*2\r\n$4\r\nINCR\r\n$");
                    for allow_truncated in [false, true] {
                        assert!(
                            decode_aof_replay_stream_with_truncation(&aof, allow_truncated)
                                .is_err(),
                            "torn AOF tail masked corrupt type {type_byte} preamble"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rdb_plain_collections_reject_integer_and_string_alias_duplicates() {
        for type_byte in [RDB_TYPE_SET, RDB_TYPE_ZSET, RDB_TYPE_ZSET_2] {
            let mut blob = b"REDIS0011".to_vec();
            blob.push(type_byte);
            rdb_encode_string(&mut blob, b"collection");
            rdb_encode_length(&mut blob, 2);
            // One integer-encoded member and one raw string both decode to "42".
            for (index, encoded) in [b"\xc0\x2a".as_slice(), b"\x0242"].iter().enumerate() {
                blob.extend_from_slice(encoded);
                match type_byte {
                    RDB_TYPE_SET => {}
                    RDB_TYPE_HASH => {
                        rdb_encode_string(&mut blob, if index == 0 { b"first" } else { b"second" })
                    }
                    RDB_TYPE_ZSET => {
                        blob.extend_from_slice(if index == 0 { b"\x011" } else { b"\x012" });
                    }
                    RDB_TYPE_ZSET_2 => {
                        let score = if index == 0 { 1.0_f64 } else { 2.0_f64 };
                        blob.extend_from_slice(&score.to_le_bytes());
                    }
                    _ => unreachable!(),
                }
            }
            let bytes = finalize_rdb_blob(&mut blob);
            assert!(
                matches!(decode_rdb(&bytes), Err(PersistError::InvalidFrame)),
                "encoded aliases must not create duplicate type {type_byte} members"
            );
        }
    }

    #[test]
    fn rdb_plain_collection_uniqueness_is_binary_and_ignores_values_and_scores() {
        let members: &[&[u8]] = &[b"", b"0", b"00", b"A", b"a", b"\0", b"\xff"];
        for type_byte in [RDB_TYPE_SET, RDB_TYPE_ZSET, RDB_TYPE_ZSET_2] {
            for members in [&members[..1], members] {
                let bytes = plain_collection_rdb_with_members(type_byte, members, None);
                let (entries, _) = decode_rdb(&bytes).expect("distinct binary members");
                assert_eq!(entries.len(), 1);
                let actual: Vec<&[u8]> = match &entries[0].value {
                    RdbValue::SetHashtable(values) => values.iter().map(Vec::as_slice).collect(),
                    RdbValue::Hash(fields) => {
                        assert!(fields.iter().all(|(_, value)| value == b"same-value"));
                        fields.iter().map(|(field, _)| field.as_slice()).collect()
                    }
                    RdbValue::SortedSet(values) => {
                        assert!(values.iter().all(|(_, score)| *score == 1.0));
                        values.iter().map(|(member, _)| member.as_slice()).collect()
                    }
                    other => panic!("unexpected plain collection {other:?}"),
                };
                assert_eq!(
                    actual, members,
                    "type {type_byte} lost or reordered members"
                );
            }
        }
    }

    #[test]
    fn rdb_plain_hash_reader_leaves_duplicate_policy_to_runtime() {
        let bytes = plain_collection_rdb_with_members(RDB_TYPE_HASH, &[b"field", b"field"], None);
        let (entries, _) = decode_rdb(&bytes).expect("plain hash is structurally valid");
        assert_eq!(
            entries[0].value,
            RdbValue::Hash(vec![
                (b"field".to_vec(), b"same-value".to_vec()),
                (b"field".to_vec(), b"same-value".to_vec()),
            ])
        );
    }

    fn plain_zset_rdb_with_score(type_byte: u8, score: &[u8]) -> Vec<u8> {
        let mut blob = b"REDIS0011".to_vec();
        blob.push(type_byte);
        rdb_encode_string(&mut blob, b"z");
        rdb_encode_length(&mut blob, 1);
        rdb_encode_string(&mut blob, b"member");
        blob.extend_from_slice(score);
        finalize_rdb_blob(&mut blob)
    }

    #[test]
    fn rdb_rejects_binary_nan_sorted_set_scores() {
        // Checksum-valid quiet and signaling NaNs, both signs, and payloads.
        for bits in [
            0x7ff8_0000_0000_0000_u64,
            0x7ff0_0000_0000_0001,
            0x7fff_ffff_ffff_ffff,
            0xfff8_0000_0000_0000,
            0xfff0_0000_0000_0001,
        ] {
            let bytes = plain_zset_rdb_with_score(RDB_TYPE_ZSET_2, &bits.to_le_bytes());
            assert!(
                matches!(decode_rdb(&bytes), Err(PersistError::InvalidFrame)),
                "accepted binary NaN score {bits:#018x}"
            );
            assert!(
                decode_aof_replay_stream_with_truncation(&bytes, true).is_err(),
                "AOF tail repair must not accept a corrupt RDB preamble"
            );
        }
    }

    #[test]
    fn rdb_rejects_legacy_nan_sorted_set_scores() {
        let scores: &[&[u8]] = &[b"\xfd", b"\x03NaN", b"\x03nan", b"\x04-nan"];
        for score in scores {
            let bytes = plain_zset_rdb_with_score(RDB_TYPE_ZSET, score);
            assert!(
                matches!(decode_rdb(&bytes), Err(PersistError::InvalidFrame)),
                "accepted legacy NaN score {score:?}"
            );
            assert!(
                decode_aof_replay_stream_with_truncation(&bytes, true).is_err(),
                "AOF tail repair must not accept a corrupt RDB preamble"
            );
        }
    }

    #[test]
    fn rdb_plain_sorted_sets_preserve_finite_and_infinite_scores() {
        for score in [
            0.0_f64,
            -0.0,
            f64::MIN,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let bytes = plain_zset_rdb_with_score(RDB_TYPE_ZSET_2, &score.to_le_bytes());
            let (entries, _) = decode_rdb(&bytes).expect("valid binary score");
            let RdbValue::SortedSet(members) = &entries[0].value else {
                panic!("expected a sorted set");
            };
            assert_eq!(members.len(), 1);
            assert_eq!(members[0].0, b"member");
            assert_eq!(members[0].1.to_bits(), score.to_bits());
        }

        let scores: &[(&[u8], f64)] = &[
            (b"\xfe", f64::INFINITY),
            (b"\xff", f64::NEG_INFINITY),
            (b"\x010", 0.0),
            (b"\x04-0.0", -0.0),
            (b"\x043.25", 3.25),
            (b"\x05-3.25", -3.25),
        ];
        for &(encoded, expected) in scores {
            let bytes = plain_zset_rdb_with_score(RDB_TYPE_ZSET, encoded);
            let (entries, _) = decode_rdb(&bytes).expect("valid legacy score");
            let RdbValue::SortedSet(members) = &entries[0].value else {
                panic!("expected a sorted set");
            };
            assert_eq!(members.len(), 1);
            assert_eq!(members[0].0, b"member");
            assert_eq!(members[0].1.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn rdb_decodes_compact_set_intset() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_SET_INTSET);
        rdb_encode_string(&mut blob, b"si");
        let intset = build_intset_for_test(&[1, 2, 3, 5]);
        append_rdb_wrapped_string(&mut blob, &intset);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode set_intset");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, b"si");
        assert_eq!(entries[0].value, RdbValue::IntSet(vec![1, 2, 3, 5]));

        let encoded = encode_rdb(&entries, &[]);
        assert_eq!(
            type_byte_for_key(&encoded, b"si"),
            Some(RDB_TYPE_SET_INTSET),
            "typed intset re-emits as RDB_TYPE_SET_INTSET"
        );
    }

    #[test]
    fn rdb_decodes_compact_set_listpack() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_SET_LISTPACK);
        rdb_encode_string(&mut blob, b"slp");
        let lp = build_listpack_for_test(&[b"alpha", b"beta", b"gamma"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode set_listpack");
        // The loader RETAINS the on-disk string (BlackThrush 2026-08-27); this test is
        // about the MEMBERS it spells, so canonicalise the spelling away.
        assert!(
            matches!(&entries[0].value, RdbValue::SetListpackRetained { .. }),
            "a valid duplicate-free non-integer set listpack must be retained undecoded, got {:?}",
            entries[0].value
        );
        match &canonicalise_rdb_value(&entries[0].value) {
            RdbValue::Set(members) => {
                let mut got: Vec<&[u8]> = members.iter().map(Vec::as_slice).collect();
                got.sort();
                assert_eq!(got, vec![b"alpha" as &[u8], b"beta", b"gamma"]);
            }
            other => panic!("expected RdbValue::Set, got {other:?}"),
        }
    }

    // (BlackThrush 2026-08-27) The set retention fallbacks. A retained set reports a
    // member count and a PACKED tier without looking inside; if either of these shapes
    // silently started being retained, that report could contradict the members.
    #[test]
    fn rdb_set_listpack_with_a_repeated_member_is_not_retained() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_SET_LISTPACK);
        rdb_encode_string(&mut blob, b"dup");
        let lp = build_listpack_for_test(&[b"alpha", b"beta", b"alpha"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode duplicate-member set");
        match &entries[0].value {
            RdbValue::Set(members) => {
                assert_eq!(members.len(), 3, "the decode path spells every entry")
            }
            other => panic!("a repeated member must NOT be retained, got {other:?}"),
        }
    }

    #[test]
    fn rdb_set_listpack_with_an_integer_member_is_not_retained() {
        // The store's bulk builder bails the moment one member parses as an i64 and
        // constructs the set differently, so retention must decline first.
        for member in [&b"42"[..], b"-7", b"0"] {
            let mut blob = Vec::new();
            blob.extend_from_slice(b"REDIS0011");
            blob.push(RDB_TYPE_SET_LISTPACK);
            rdb_encode_string(&mut blob, b"ints");
            let lp = build_listpack_for_test(&[b"alpha", b"beta", member]);
            append_rdb_wrapped_string(&mut blob, &lp);
            let bytes = finalize_rdb_blob(&mut blob);

            let (entries, _) = decode_rdb(&bytes).expect("decode int-member set");
            assert!(
                matches!(&entries[0].value, RdbValue::Set(_)),
                "member {member:?} could be read as an integer and must NOT be retained, got {:?}",
                entries[0].value
            );
        }
    }

    #[test]
    fn set_listpack_shape_reports_count_longest_member_duplicates_and_ints() {
        let clean = build_listpack_for_test(&[b"a", b"bbbb", b"cc"]);
        let shape = crate::listpack::set_listpack_shape(&clean).expect("valid payload");
        assert_eq!(shape.member_count, 3);
        assert_eq!(shape.max_member_len, 4);
        assert!(!shape.has_duplicate_member);
        assert!(!shape.has_possible_int_member);

        let dup = build_listpack_for_test(&[b"a", b"a"]);
        assert!(
            crate::listpack::set_listpack_shape(&dup)
                .expect("valid payload")
                .has_duplicate_member
        );

        // Integer-ENCODED and numeric-STRING members both report, and the report is
        // deliberately a superset: "007" is not a canonical i64 but still declines.
        for numeric in [&b"42"[..], b"-7", b"007", b"0"] {
            let lp = build_listpack_for_test(&[b"a", numeric]);
            assert!(
                crate::listpack::set_listpack_shape(&lp)
                    .expect("valid payload")
                    .has_possible_int_member,
                "{numeric:?} must report as possibly-integer"
            );
        }
        // ...and things that merely start numeric do not.
        let lp = build_listpack_for_test(&[b"1a", b"-", b"1.5", b""]);
        assert!(
            !crate::listpack::set_listpack_shape(&lp)
                .expect("valid payload")
                .has_possible_int_member
        );
    }

    #[test]
    fn rdb_set_listpack_retained_string_re_encodes_byte_identically() {
        let members: Vec<Vec<u8>> = (0..60)
            .map(|i| format!("member-{i:03}").into_bytes())
            .collect();
        let entries = vec![RdbEntry {
            db: 0,
            key: b"s".to_vec(),
            value: RdbValue::Set(members),
            expire_ms: None,
        }];
        let first = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&first).expect("decode");
        assert!(
            matches!(decoded[0].value, RdbValue::SetListpackRetained { .. }),
            "expected the loader to retain, got {:?}",
            decoded[0].value
        );
        let second = encode_rdb(&decoded, &[]);
        assert_eq!(
            first, second,
            "re-saving a retained set must be byte-identical"
        );
    }

    #[test]
    fn rdb_decodes_compact_hash_listpack() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_HASH_LISTPACK);
        rdb_encode_string(&mut blob, b"hlp");
        let lp = build_listpack_for_test(&[b"f1", b"v1", b"f2", b"v2"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode hash_listpack");
        // (frankenredis-aqkvk) A listpack-encoded hash now decodes as the BLOB so
        // the load path can build from borrowed spans. Assert the blob shape
        // first — that is the decode contract this test names — then canonicalise
        // to check the contents it actually holds.
        // (BlackThrush 2026-08-27) ...and now as the RETAINED on-disk string, one
        // level below the blob, so the save can splice it. Same contract, deeper.
        assert!(
            matches!(&entries[0].value, RdbValue::HashListpackRetained { .. }),
            "HASH_LISTPACK must decode as the retained rdb string, got {:?}",
            entries[0].value
        );
        match &canonicalise_rdb_value(&entries[0].value) {
            RdbValue::Hash(fields) => {
                assert_eq!(
                    fields,
                    &vec![
                        (b"f1".to_vec(), b"v1".to_vec()),
                        (b"f2".to_vec(), b"v2".to_vec()),
                    ]
                );
            }
            other => panic!("expected RdbValue::Hash, got {other:?}"),
        }
    }

    // (BlackThrush 2026-08-27) The hash retention fallback. A retained hash reports a
    // pair count and a listpack tier without looking inside; RDB load's duplicate rule
    // is last-wins, which a retained span index cannot express.
    #[test]
    fn rdb_hash_listpack_with_a_repeated_field_is_not_retained() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_HASH_LISTPACK);
        rdb_encode_string(&mut blob, b"dup");
        let lp = build_listpack_for_test(&[b"f", b"v1", b"g", b"v2", b"f", b"v3"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode duplicate-field hash");
        assert!(
            matches!(&entries[0].value, RdbValue::HashListpack(_)),
            "a repeated field must NOT be retained, got {:?}",
            entries[0].value
        );
    }

    #[test]
    fn hash_listpack_shape_reports_count_longest_entry_and_duplicates() {
        // The longest ENTRY, fields and values alike -- that is the predicate
        // `VerbatimListpackHash::try_from_rdb` applies.
        let clean = build_listpack_for_test(&[b"f", b"vvvvvv", b"gg", b"w"]);
        let shape = crate::listpack::hash_listpack_shape(&clean).expect("valid payload");
        assert_eq!(shape.pair_count, 2);
        assert_eq!(shape.max_entry_len, 6, "a VALUE is the longest entry here");
        assert!(!shape.has_duplicate_field);

        let dup = build_listpack_for_test(&[b"f", b"v1", b"f", b"v2"]);
        assert!(
            crate::listpack::hash_listpack_shape(&dup)
                .expect("valid payload")
                .has_duplicate_field
        );

        // A repeated VALUE is not a duplicate; only fields are keys.
        let same_values = build_listpack_for_test(&[b"f", b"v", b"g", b"v"]);
        assert!(
            !crate::listpack::hash_listpack_shape(&same_values)
                .expect("valid payload")
                .has_duplicate_field
        );

        // Acceptance is unchanged: an odd element count is an ERROR, not a decline.
        let odd = build_listpack_for_test(&[b"f", b"v", b"g"]);
        assert!(crate::listpack::hash_listpack_shape(&odd).is_err());
    }

    #[test]
    fn rdb_hash_listpack_retained_string_re_encodes_byte_identically() {
        let fields: Vec<(Vec<u8>, Vec<u8>)> = (0..40)
            .map(|i| {
                (
                    format!("field-{i:03}").into_bytes(),
                    format!("value-{i:03}").into_bytes(),
                )
            })
            .collect();
        let entries = vec![RdbEntry {
            db: 0,
            key: b"h".to_vec(),
            value: RdbValue::Hash(fields),
            expire_ms: None,
        }];
        let first = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&first).expect("decode");
        assert!(
            matches!(decoded[0].value, RdbValue::HashListpackRetained { .. }),
            "expected the loader to retain, got {:?}",
            decoded[0].value
        );
        let second = encode_rdb(&decoded, &[]);
        assert_eq!(
            first, second,
            "re-saving a retained hash must be byte-identical"
        );
    }

    #[test]
    fn rdb_decodes_compact_hash_listpack_rejects_odd_entry_count() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_HASH_LISTPACK);
        rdb_encode_string(&mut blob, b"bad");
        let lp = build_listpack_for_test(&[b"f1", b"v1", b"orphan"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        assert!(matches!(
            decode_rdb(&bytes),
            Err(PersistError::InvalidFrame)
        ));
    }

    #[test]
    fn rdb_decodes_compact_zset_listpack() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_ZSET_LISTPACK);
        rdb_encode_string(&mut blob, b"zlp");
        // Listpack is (member, score-as-string) pairs. Upstream stores
        // scores via lpAppend with the textual representation, e.g.
        // "1", "2.5", or "7.25".
        let lp = build_listpack_for_test(&[b"a", b"1", b"b", b"2.5", b"c", b"7.25"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode zset_listpack");
        // The loader RETAINS the on-disk string (BlackThrush 2026-08-27); this
        // test is about the MEMBERS it spells, so canonicalise the spelling away.
        assert!(
            matches!(&entries[0].value, RdbValue::ZsetListpackRetained { .. }),
            "a valid duplicate-free zset listpack must be retained undecoded, got {:?}",
            entries[0].value
        );
        match &canonicalise_rdb_value(&entries[0].value) {
            RdbValue::SortedSet(members) => {
                assert_eq!(members.len(), 3);
                assert_eq!(members[0].0, b"a");
                assert!((members[0].1 - 1.0).abs() < f64::EPSILON);
                assert_eq!(members[1].0, b"b");
                assert!((members[1].1 - 2.5).abs() < f64::EPSILON);
                assert_eq!(members[2].0, b"c");
                assert!((members[2].1 - 7.25).abs() < f64::EPSILON);
            }
            other => panic!("expected RdbValue::SortedSet, got {other:?}"),
        }
    }

    // (BlackThrush 2026-08-27) The retention fallbacks, both of them, because a
    // retained value's whole safety argument is that the decoder rejected the
    // shapes retention cannot serve. If either of these silently starts being
    // retained, a zset would report a member count that its members contradict.
    #[test]
    fn rdb_zset_listpack_with_a_repeated_member_is_not_retained() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_ZSET_LISTPACK);
        rdb_encode_string(&mut blob, b"dup");
        // "a" twice: legal on the wire, but the store's bulk builder wants unique
        // members, so this must take the decode path and de-duplicate as before.
        let lp = build_listpack_for_test(&[b"a", b"1", b"b", b"2", b"a", b"3"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode duplicate-member zset");
        match &entries[0].value {
            RdbValue::SortedSet(members) => {
                assert_eq!(members.len(), 3, "the decode path spells every pair");
                assert_eq!(members[0].0, b"a");
                assert_eq!(members[2].0, b"a");
            }
            other => panic!("a repeated member must NOT be retained, got {other:?}"),
        }
    }

    #[test]
    fn zset_listpack_shape_reports_count_longest_member_and_duplicates() {
        // Integer-encoded members count their DECIMAL rendering, which is what a
        // reader sees and what the encoding-flag predicate measures.
        let clean = build_listpack_for_test(&[b"a", b"1", b"bbbb", b"2", b"123456", b"3"]);
        let shape = crate::listpack::zset_listpack_shape(&clean).expect("valid payload");
        assert_eq!(shape.pair_count, 3);
        assert_eq!(shape.max_member_len, 6, "\"123456\" is the longest member");
        assert!(!shape.has_duplicate_member);

        let dup = build_listpack_for_test(&[b"a", b"1", b"a", b"2"]);
        assert!(
            crate::listpack::zset_listpack_shape(&dup)
                .expect("valid payload")
                .has_duplicate_member
        );

        // Acceptance is decode_zset_listpack_pairs's, exactly: same rejections.
        let odd = build_listpack_for_test(&[b"a", b"1", b"b"]);
        assert!(crate::listpack::zset_listpack_shape(&odd).is_err());
        let bad_score = build_listpack_for_test(&[b"a", b"not_a_number"]);
        assert!(crate::listpack::zset_listpack_shape(&bad_score).is_err());
    }

    #[test]
    fn rdb_zset_listpack_retained_string_re_encodes_byte_identically() {
        // The whole point of holding the ON-DISK string: a save that follows a
        // load must reproduce the record byte-for-byte, compressor included.
        let members: Vec<(Vec<u8>, f64)> = (0..60)
            .map(|i| (format!("member-{i:03}").into_bytes(), f64::from(i) * 1.5))
            .collect();
        let entries = vec![RdbEntry {
            db: 0,
            key: b"z".to_vec(),
            value: RdbValue::SortedSet(members),
            expire_ms: None,
        }];
        let first = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&first).expect("decode");
        assert!(
            matches!(decoded[0].value, RdbValue::ZsetListpackRetained { .. }),
            "expected the loader to retain, got {:?}",
            decoded[0].value
        );
        let second = encode_rdb(&decoded, &[]);
        assert_eq!(
            first, second,
            "re-saving a retained zset must be byte-identical"
        );
    }

    #[test]
    fn rdb_decodes_compact_zset_listpack_rejects_non_numeric_score() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_ZSET_LISTPACK);
        rdb_encode_string(&mut blob, b"bad");
        let lp = build_listpack_for_test(&[b"a", b"not_a_number"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        assert!(matches!(
            decode_rdb(&bytes),
            Err(PersistError::InvalidFrame)
        ));
    }

    #[test]
    fn rdb_decodes_compact_list_quicklist_2_packed_node() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string(&mut blob, b"lq");
        // 1 node, container=2 (PACKED listpack), payload = listpack of "a","b","c".
        rdb_encode_length(&mut blob, 1);
        rdb_encode_length(&mut blob, 2);
        let lp = build_listpack_for_test(&[b"a", b"b", b"c"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode list_quicklist_2 packed");
        // (frankenredis-qj6jn) An all-PACKED payload decodes to the VERBATIM node blobs,
        // the way upstream's `quicklistAppendListpack` keeps them, rather than to one owned
        // `Vec<u8>` per element. The assertion is byte-level on purpose: "the decoder
        // returned the same bytes the payload carried" is the whole property, and an
        // element-list assertion would pass just as well for a decode-and-re-encode.
        // (BlackThrush 2026-08-27) ...and now the RECORD BODY is retained alongside
        // them, one level lower, so the save can splice it. The byte-level property is
        // unchanged and is still what is asserted -- on the nodes the variant carries.
        match &entries[0].value {
            RdbValue::ListQuicklist2Retained { nodes, raw } => {
                assert_eq!(nodes, &vec![lp.clone()], "node blob must be verbatim");
                assert!(
                    fr_persist_self_check_body_holds_node(raw, &lp),
                    "the retained body must spell the same node listpack"
                );
            }
            other => panic!("expected RdbValue::ListQuicklist2Retained, got {other:?}"),
        }
    }

    #[test]
    fn rdb_quicklist_2_with_any_plain_node_keeps_the_element_shape_qj6jn() {
        // (frankenredis-qj6jn) A PLAIN node carries a bare element, not a listpack, so it
        // has nothing to retain. One plain node anywhere in the payload must send the WHOLE
        // value down the original element path — including the packed nodes beside it,
        // whose entries then have to be decoded to keep the list's order intact.
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string(&mut blob, b"lq_mixed");
        rdb_encode_length(&mut blob, 3);
        // node 1: PACKED listpack of "a","b"
        rdb_encode_length(&mut blob, 2);
        append_rdb_wrapped_string(&mut blob, &build_listpack_for_test(&[b"a", b"b"]));
        // node 2: PLAIN element
        rdb_encode_length(&mut blob, 1);
        rdb_encode_string(&mut blob, b"BIG");
        // node 3: PACKED listpack of "c"
        rdb_encode_length(&mut blob, 2);
        append_rdb_wrapped_string(&mut blob, &build_listpack_for_test(&[b"c"]));
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode mixed quicklist_2");
        match &entries[0].value {
            RdbValue::List(items) => {
                assert_eq!(
                    items,
                    &vec![b"a".to_vec(), b"b".to_vec(), b"BIG".to_vec(), b"c".to_vec()],
                    "a mixed payload must keep every element in payload order"
                );
            }
            other => panic!("expected RdbValue::List for a mixed payload, got {other:?}"),
        }
    }

    #[test]
    fn rdb_decodes_compact_list_quicklist_2_plain_node() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string(&mut blob, b"lq_plain");
        // 1 node, container=1 (PLAIN), payload = the element bytes themselves.
        rdb_encode_length(&mut blob, 1);
        rdb_encode_length(&mut blob, 1);
        rdb_encode_string(&mut blob, b"single_plain_element");
        let bytes = finalize_rdb_blob(&mut blob);

        let (entries, _) = decode_rdb(&bytes).expect("decode list_quicklist_2 plain");
        match &entries[0].value {
            RdbValue::List(items) => {
                assert_eq!(items, &vec![b"single_plain_element".to_vec()]);
            }
            other => panic!("expected RdbValue::List, got {other:?}"),
        }
    }

    #[test]
    fn rdb_decodes_compact_list_quicklist_2_rejects_unknown_container() {
        let mut blob = Vec::new();
        blob.extend_from_slice(b"REDIS0011");
        blob.push(RDB_TYPE_LIST_QUICKLIST_2);
        rdb_encode_string(&mut blob, b"bad");
        rdb_encode_length(&mut blob, 1);
        rdb_encode_length(&mut blob, 99); // not 1 or 2
        let lp = build_listpack_for_test(&[b"x"]);
        append_rdb_wrapped_string(&mut blob, &lp);
        let bytes = finalize_rdb_blob(&mut blob);

        assert!(matches!(
            decode_rdb(&bytes),
            Err(PersistError::InvalidFrame)
        ));
    }

    #[test]
    fn rdb_quicklist_2_rejects_corrupt_packed_nodes_before_retention() {
        let good = build_listpack_for_test(&[b"a", b"b"]);
        let mut malformed = vec![
            ("empty node", Vec::new()),
            ("short header", good[..3].to_vec()),
            ("truncated body", good[..good.len() - 2].to_vec()),
        ];
        let mut bad = good.clone();
        bad[0] += 1;
        malformed.push(("byte count mismatch", bad));
        let mut bad = good.clone();
        bad[4] = 3;
        malformed.push(("element count mismatch", bad));
        let mut bad = good.clone();
        bad[6] = 0xFE;
        malformed.push(("invalid entry encoding", bad));
        let mut bad = good.clone();
        bad[8] = 1;
        malformed.push(("invalid back-length", bad));
        let mut bad = good.clone();
        *bad.last_mut().expect("listpack terminator") = 0;
        malformed.push(("missing terminator", bad));

        for (label, node) in malformed {
            for prefix in [None, Some(1), Some(2)] {
                let mut body = Vec::new();
                rdb_encode_length(&mut body, 1 + usize::from(prefix.is_some()));
                if let Some(container) = prefix {
                    rdb_encode_length(&mut body, container);
                    append_rdb_wrapped_string(
                        &mut body,
                        if container == 1 { b"plain" } else { &good },
                    );
                }
                rdb_encode_length(&mut body, 2);
                append_rdb_wrapped_string(&mut body, &node);
                // Recompute the outer CRC so rejection must come from the
                // embedded listpack, including after an otherwise valid node.
                let bytes = encode_single_raw_rdb_entry(RDB_TYPE_LIST_QUICKLIST_2, b"lq", &body);
                assert!(
                    matches!(decode_rdb(&bytes), Err(PersistError::InvalidFrame)),
                    "{label}, prefix {prefix:?}: corrupt node reached the retained value"
                );
                assert!(
                    matches!(decode_rdb_prefix(&bytes), Err(PersistError::InvalidFrame)),
                    "{label}, prefix {prefix:?}: prefix decoder accepted the corrupt node"
                );
                let mut aof = bytes;
                aof.extend_from_slice(b"*1\r\n$4\r\nPING\r\n");
                assert!(
                    matches!(
                        super::decode_aof_replay_stream(&aof),
                        Err(PersistError::InvalidFrame)
                    ),
                    "{label}, prefix {prefix:?}: AOF preamble accepted the corrupt node"
                );
            }
        }
    }

    #[test]
    fn rdb_quicklist_2_rejects_empty_plain_node() {
        let body = [1, 1, 0]; // one PLAIN node containing an empty RDB string
        let bytes = encode_single_raw_rdb_entry(RDB_TYPE_LIST_QUICKLIST_2, b"lq", &body);
        assert!(matches!(
            decode_rdb(&bytes),
            Err(PersistError::InvalidFrame)
        ));
    }

    #[test]
    fn rdb_quicklist_2_validated_retained_nodes_reencode_byte_identically() {
        let values = [b"".as_slice(), b"-17", b"\x00\xff", b"repeated-value"];
        let mixed = super::encode_listpack_strings_blob(&values).expect("mixed node");
        let mut repeated = super::encode_listpack_strings_blob(&[b"repeated-value".as_slice(); 50])
            .expect("compressible node");
        repeated[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
        let empty = build_listpack_for_test(&[]);
        for compress in [false, true] {
            let mut body = Vec::new();
            rdb_encode_length(&mut body, 3);
            for node in [&empty, &mixed, &repeated] {
                rdb_encode_length(&mut body, 2);
                super::rdb_encode_string_with(&mut body, node, compress);
            }
            let bytes = encode_single_raw_rdb_entry(RDB_TYPE_LIST_QUICKLIST_2, b"lq", &body);
            let (entries, _) = decode_rdb(&bytes).expect("valid retained quicklist");
            match &entries[0].value {
                RdbValue::ListQuicklist2Retained { nodes, raw } => {
                    assert_eq!(nodes, &vec![empty.clone(), mixed.clone(), repeated.clone()]);
                    assert_eq!(raw, &body);
                }
                other => panic!("expected retained quicklist, got {other:?}"),
            }
            assert_eq!(encode_rdb(&entries, &[]), bytes);
            let mut expected: Vec<Vec<u8>> = values.iter().map(|value| value.to_vec()).collect();
            expected.extend((0..50).map(|_| b"repeated-value".to_vec()));
            assert_eq!(
                super::canonicalise_rdb_value(&entries[0].value),
                RdbValue::List(expected),
                "empty nodes are skipped but empty string elements are preserved"
            );
        }
    }

    #[test]
    fn intset_helper_decoder_handles_each_width() {
        // 16-bit
        let blob_16 = build_intset_for_test(&[-1, 0, 1, 32_000]);
        let got = decode_intset_values(&blob_16).expect("16-bit intset");
        assert_eq!(
            got.capacity(),
            4,
            "typed decoder preallocates the RDB member count"
        );
        assert_eq!(got, vec![-1, 0, 1, 32_000]);

        // 32-bit (force >= 16-bit range)
        let blob_32 = build_intset_for_test(&[-100_000, 0, 100_000]);
        let got = decode_intset_values(&blob_32).expect("32-bit intset");
        assert_eq!(
            got.capacity(),
            3,
            "typed decoder preallocates the RDB member count"
        );
        assert_eq!(got, vec![-100_000, 0, 100_000]);

        // 64-bit (force >= 32-bit range)
        let blob_64 = build_intset_for_test(&[i64::MIN, 0, i64::MAX]);
        let got = decode_intset_values(&blob_64).expect("64-bit intset");
        assert_eq!(
            got.capacity(),
            3,
            "typed decoder preallocates the RDB member count"
        );
        assert_eq!(got, vec![i64::MIN, 0, i64::MAX]);

        // Truncated buffer must reject.
        assert!(decode_intset_values(&[0; 4]).is_none());
    }

    /// Acceptance gate for the fuzz_rdb_decoder corpus seeds added in
    /// `fuzz/scripts/gen_compact_rdb_seeds.py`. Each well-formed seed
    /// must decode cleanly into the expected `RdbValue` shape; each
    /// adversarial seed must be rejected with `PersistError::InvalidFrame`
    /// without panicking.
    ///
    /// The corpus lives under `fuzz/corpus/fuzz_rdb_decoder/compact_*`
    /// — that's the directory libfuzzer reads when running
    /// `cargo fuzz run fuzz_rdb_decoder`. The script that emits these
    /// is idempotent and re-runnable; this test is the safety net so a
    /// future decoder change can't silently make a previously-handled
    /// seed regress.
    /// (br-frankenredis-aqgx fuzz follow-up)
    #[test]
    fn compact_corpus_seeds_decode_or_reject_cleanly() {
        let corpus_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/corpus/fuzz_rdb_decoder");
        if !corpus_root.exists() {
            // Fuzz corpus not present in this checkout — skip rather
            // than fail. (Some clean-room build environments strip the
            // fuzz/ tree.)
            eprintln!(
                "[SKIP] fuzz corpus dir {} not present",
                corpus_root.display()
            );
            return;
        }

        // Well-formed compact seeds: must decode cleanly to the matching
        // RdbValue shape.
        let well_formed = [
            ("compact_intset_small_16bit", "Set", 5usize),
            ("compact_intset_32bit", "Set", 3),
            ("compact_intset_64bit", "Set", 3),
            ("compact_set_listpack", "Set", 3),
            ("compact_set_listpack_single", "Set", 1),
            ("compact_hash_listpack", "Hash", 3),
            ("compact_zset_listpack", "SortedSet", 4),
            ("compact_quicklist2_packed", "List", 5),
            ("compact_quicklist2_plain", "List", 1),
            ("compact_quicklist2_mixed", "List", 3),
        ];

        for (name, expected_kind, expected_len) in well_formed {
            let path = corpus_root.join(name);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|e| panic!("read corpus seed {}: {e}", path.display()));
            let (entries, _aux) =
                decode_rdb(&bytes).unwrap_or_else(|e| panic!("seed {name} should decode: {e:?}"));
            assert_eq!(entries.len(), 1, "seed {name} should produce 1 entry");
            let (kind, len) = match &entries[0].value {
                RdbValue::String(_) => ("String", 1),
                RdbValue::List(items) => ("List", items.len()),
                // A plain RDB_TYPE_SET now decodes to SetHashtable; both are
                // "Set" for this round-trip kind check. (frankenredis-39is8)
                RdbValue::Set(members) | RdbValue::SetHashtable(members) => ("Set", members.len()),
                // ...and RDB_TYPE_SET_INTSET decodes to the typed IntSet, which
                // is still a set for this check — the compact_intset_* seeds are
                // declared "Set" above. (frankenredis-wuxai)
                RdbValue::IntSet(values) => ("Set", values.len()),
                RdbValue::Hash(fields) => ("Hash", fields.len()),
                // ...and RDB_TYPE_HASH_LISTPACK decodes to the blob, which is
                // still a hash for this check — the compact_hash_* seeds are
                // declared "Hash" above. Cardinality comes from decoding the
                // blob, so a seed whose field count drifted still fails.
                // (frankenredis-aqkvk)
                RdbValue::HashListpack(blob) => (
                    "Hash",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::Hash(fields) => fields.len(),
                        _ => panic!("seed {name}: hash listpack blob did not decode: {blob:?}"),
                    },
                ),
                // ...and an all-PACKED RDB_TYPE_LIST_QUICKLIST_2 decodes to the verbatim
                // node blobs, which is still a list for this check. Cardinality comes from
                // decoding those blobs, so a seed whose element count drifted still fails.
                // The `compact_quicklist2_mixed` seed keeps taking the `List` arm above —
                // its PLAIN node sends the whole value down the element path.
                // (frankenredis-qj6jn)
                RdbValue::ListQuicklist2Packed(nodes) => (
                    "List",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::List(items) => items.len(),
                        _ => panic!("seed {name}: quicklist2 node blobs did not decode: {nodes:?}"),
                    },
                ),
                RdbValue::SortedSet(members) => ("SortedSet", members.len()),
                // ...and RDB_TYPE_ZSET_LISTPACK decodes to the retained on-disk
                // string, which is still a sorted set for this check. Cardinality
                // comes from decoding it, so a seed whose member count drifted
                // still fails. (BlackThrush 2026-08-27)
                RdbValue::ZsetListpackRetained { raw, .. } => (
                    "SortedSet",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::SortedSet(members) => members.len(),
                        _ => panic!("seed {name}: retained zset string did not decode: {raw:?}"),
                    },
                ),
                // ...and RDB_TYPE_SET_LISTPACK likewise. (BlackThrush 2026-08-27)
                RdbValue::SetListpackRetained { raw, .. } => (
                    "Set",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::Set(members) => members.len(),
                        _ => panic!("seed {name}: retained set string did not decode: {raw:?}"),
                    },
                ),
                // ...and RDB_TYPE_HASH_LISTPACK likewise. (BlackThrush 2026-08-27)
                RdbValue::HashListpackRetained { raw, .. } => (
                    "Hash",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::Hash(fields) => fields.len(),
                        _ => panic!("seed {name}: retained hash string did not decode: {raw:?}"),
                    },
                ),
                // ...and RDB_TYPE_LIST_QUICKLIST_2 likewise. (BlackThrush 2026-08-27)
                RdbValue::ListQuicklist2Retained { raw, .. } => (
                    "List",
                    match super::canonicalise_rdb_value(&entries[0].value) {
                        RdbValue::List(items) => items.len(),
                        _ => panic!("seed {name}: retained list body did not decode: {raw:?}"),
                    },
                ),
                _ => ("Other", 0),
            };
            assert_eq!(
                kind, expected_kind,
                "seed {name} decoded to wrong RdbValue kind: got {kind}, expected {expected_kind}"
            );
            assert_eq!(
                len, expected_len,
                "seed {name} decoded to wrong cardinality: got {len}, expected {expected_len}"
            );
        }

        // Adversarial seeds: must be rejected (Err) without panic.
        let adversarial = [
            "compact_intset_truncated",
            "compact_intset_invalid_encoding",
            "compact_hash_listpack_odd",
            "compact_zset_listpack_non_numeric",
            "compact_quicklist2_unknown_container",
            "compact_listpack_truncated",
        ];

        for name in adversarial {
            let path = corpus_root.join(name);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|e| panic!("read corpus seed {}: {e}", path.display()));
            assert!(
                decode_rdb(&bytes).is_err(),
                "adversarial seed {name} should be rejected by decode_rdb",
            );
        }
    }

    #[test]
    fn rdb_rejects_invalid_magic() {
        assert!(decode_rdb(b"NOTREDIS").is_err());
    }

    #[test]
    fn rdb_rejects_checksum_mismatch() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"tamper".to_vec(),
            value: RdbValue::String(b"proof".to_vec()),
            expire_ms: None,
        }];
        let mut encoded = encode_rdb(&entries, &[]);
        let len = encoded.len();
        encoded[len - 1] ^= 0xFF;

        assert!(decode_rdb(&encoded).is_err());
    }

    #[test]
    fn rdb_rejects_missing_eof_trailer() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"missing".to_vec(),
            value: RdbValue::String(b"eof".to_vec()),
            expire_ms: None,
        }];
        let mut encoded = encode_rdb(&entries, &[]);
        encoded.truncate(encoded.len() - (1 + RDB_CHECKSUM_LEN));

        assert!(decode_rdb(&encoded).is_err());
    }

    /// Rewrite the 4-digit version header in-place and repair the trailing
    /// CRC64 so the only thing under test is the version-range check (not an
    /// incidental checksum mismatch).
    fn reversion_rdb(encoded: &mut [u8], version: &[u8; 4]) {
        encoded[5..9].copy_from_slice(version);
        let crc_at = encoded.len() - RDB_CHECKSUM_LEN;
        let crc = crc64_redis(&encoded[..crc_at]);
        encoded[crc_at..].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn rdb_rejects_too_new_version() {
        // A version greater than RDB_VERSION is a format we cannot know how to
        // read — redis rejects `rdbver > RDB_VERSION` and so must we, even with
        // a valid checksum.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"version".to_vec(),
            value: RdbValue::String(b"too-new".to_vec()),
            expire_ms: None,
        }];
        let mut encoded = encode_rdb(&entries, &[]);
        reversion_rdb(&mut encoded, b"0099");
        assert_eq!(
            decode_rdb(&encoded).unwrap_err(),
            PersistError::InvalidFrame
        );

        // Version 0 is also out of range (redis rejects `rdbver < 1`).
        let mut zero = encode_rdb(&entries, &[]);
        reversion_rdb(&mut zero, b"0000");
        assert_eq!(decode_rdb(&zero).unwrap_err(), PersistError::InvalidFrame);
    }

    #[test]
    fn rdb_accepts_older_supported_versions() {
        // Dumps from older redis releases (6.x = v9, 7.0/7.1 = v10) carry the
        // same version-stable type tags; with a valid checksum they must load,
        // matching redis which accepts any `1..=RDB_VERSION`.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"legacy-key".to_vec(),
            value: RdbValue::String(b"legacy-value".to_vec()),
            expire_ms: None,
        }];
        // encode_rdb always appends the v5+ CRC64 trailer, so this synthetic
        // round-trip covers the checksummed versions. The pre-v5 (no-trailer)
        // path is covered by the real v3/v4 redis fixtures below.
        for ver in [b"0005", b"0009", b"0010", b"0011"] {
            let mut encoded = encode_rdb(&entries, &[]);
            reversion_rdb(&mut encoded, ver);
            let (decoded, _aux) = decode_rdb(&encoded)
                .unwrap_or_else(|e| panic!("RDB version {ver:?} must load: {e:?}"));
            assert_eq!(decoded, entries, "version {ver:?} round-trip");
        }
    }

    /// Decode an ASCII-hex string into bytes (test helper).
    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex"))
            .collect()
    }

    #[test]
    fn rdb_decodes_legacy_ziplist_zipmap_quicklist_fixtures() {
        // Byte-for-byte RDB fixtures shipped in the redis test suite
        // (tests/assets/*.rdb), exercising the pre-listpack encodings. Expected
        // values are what a live redis 7.2.4 reports after loading each dump.

        // hash-ziplist.rdb (v9, RDB_TYPE_HASH_ZIPLIST=13) -> {f1:v1, f2:v2}
        let hash_zl = "524544495330303039fa0972656469732d7665720b3235352e3235352e323535fa0a72656469732d62697473c040fa056374696d65c2c85c9660fa08757365642d6d656dc290ad0c00fa0c616f662d707265616d626c65c000fe00fb01000d04686173681b1b00000016000000040000026631040276310402663204027632ffff4f9cd1fd16699883";
        let (e, _) = decode_rdb(&unhex(hash_zl)).expect("hash-ziplist must load");
        assert_eq!(
            e,
            vec![RdbEntry {
                db: 0,
                key: b"hash".to_vec(),
                value: RdbValue::Hash(vec![
                    (b"f1".to_vec(), b"v1".to_vec()),
                    (b"f2".to_vec(), b"v2".to_vec()),
                ]),
                expire_ms: None,
            }]
        );

        // zset-ziplist.rdb (v10, RDB_TYPE_ZSET_ZIPLIST=12) -> {one:1, two:2}
        let zset_zl = "524544495330303130fa0972656469732d7665720b3235352e3235352e323535fa0a72656469732d62697473c040fa056374696d65c262b71361fa08757365642d6d656dc250f40c00fa0c616f662d707265616d626c65c000fe00fb01000c047a736574191900000016000000040000036f6e6505f2020374776f05f3ffff1fb2fdf0997f9e19";
        let (e, _) = decode_rdb(&unhex(zset_zl)).expect("zset-ziplist must load");
        assert_eq!(
            e,
            vec![RdbEntry {
                db: 0,
                key: b"zset".to_vec(),
                value: RdbValue::SortedSet(vec![(b"one".to_vec(), 1.0), (b"two".to_vec(), 2.0),]),
                expire_ms: None,
            }]
        );

        // hash-zipmap.rdb (v3, RDB_TYPE_HASH_ZIPMAP=9) -> {f1:v1, f2:v2}
        let hash_zm = "524544495330303033fe0009046861736810020266310200763102663202007632ffff";
        let (e, _) = decode_rdb(&unhex(hash_zm)).expect("hash-zipmap must load");
        assert_eq!(
            e,
            vec![RdbEntry {
                db: 0,
                key: b"hash".to_vec(),
                value: RdbValue::Hash(vec![
                    (b"f1".to_vec(), b"v1".to_vec()),
                    (b"f2".to_vec(), b"v2".to_vec()),
                ]),
                expire_ms: None,
            }]
        );

        // list-quicklist.rdb (v8, RDB_TYPE_LIST_QUICKLIST=14 + int string) -> [7], x=7
        let list_ql = "524544495330303038fa0972656469732d76657205342e302e39fa0a72656469732d62697473c040fa056374696d65c29f062661fa08757365642d6d656dc280920700fa0c616f662d707265616d626c65c000fe00fb02000e046c697374010d0d0000000a000000010000f8ff000178c007ff3572f8541ac4d740";
        let (e, _) = decode_rdb(&unhex(list_ql)).expect("list-quicklist must load");
        assert_eq!(
            e,
            vec![
                RdbEntry {
                    db: 0,
                    key: b"list".to_vec(),
                    value: RdbValue::List(vec![b"7".to_vec()]),
                    expire_ms: None,
                },
                RdbEntry {
                    db: 0,
                    key: b"x".to_vec(),
                    value: RdbValue::String(b"7".to_vec()),
                    expire_ms: None,
                },
            ]
        );
    }

    #[test]
    fn rdb_missing_file_returns_empty() {
        let path = std::path::Path::new("/tmp/fr_persist_nonexistent_test_file.rdb");
        let (entries, _) = super::read_rdb_file(path).expect("read missing");
        assert!(entries.is_empty());
    }

    #[test]
    fn missing_rdb_is_not_resurrected_from_sidecars() {
        let dir = fec_mitigation_test_dir("missing-rdb");
        let path = dir.join("dump.rdb");
        let entries = vec![RdbEntry {
            db: 0,
            key: b"old-key".to_vec(),
            value: RdbValue::String(b"old-value".to_vec()),
            expire_ms: None,
        }];
        super::write_rdb_file_with_sidecar(&path, &entries, &[], 0).expect("write snapshot");
        let (envelope, symbols) = fr_fec::sidecar_paths(&path);
        assert!(
            envelope.is_file() && symbols.is_file(),
            "require actual sidecars"
        );
        std::fs::rename(&path, dir.join("preserved.rdb")).expect("move snapshot aside");

        let (loaded, aux, functions) =
            super::read_rdb_file_with_functions(&path).expect("missing snapshot starts empty");
        assert!(loaded.is_empty());
        assert!(aux.is_empty());
        assert!(functions.is_empty());
        assert!(
            !path.exists(),
            "loading must not recreate a missing snapshot"
        );
    }

    #[test]
    fn missing_aof_files_are_not_resurrected_from_sidecars() {
        let dir = fec_mitigation_test_dir("missing-aof");
        let manifest = dir.join("appendonly.aof.manifest");
        let base = dir.join("appendonly.aof.1.base.rdb");
        let base_rdb = encode_rdb(&[], &[]);
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&base_rdb),
            &[],
            0,
        )
        .expect("write AOF generation");
        for primary in [&base, &manifest] {
            let (envelope, symbols) = fr_fec::sidecar_paths(primary);
            assert!(
                envelope.is_file() && symbols.is_file(),
                "require actual sidecars"
            );
        }
        std::fs::rename(&base, dir.join("preserved-base.rdb")).expect("move base aside");
        assert!(matches!(
            super::read_aof_manifest_dir(&manifest),
            Err(PersistError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!base.exists());

        std::fs::rename(&manifest, dir.join("preserved.manifest")).expect("move manifest aside");
        let loaded =
            super::read_aof_manifest_file(&manifest).expect("missing manifest starts empty");
        assert!(loaded.base.is_none());
        assert!(loaded.incremental.is_empty());
        assert!(!manifest.exists());
    }

    #[test]
    fn sidecar_io_failure_does_not_fail_committed_rdb_or_aof() {
        let dir = fec_mitigation_test_dir("sidecar-io");
        let path = dir.join("dump.rdb");
        let (envelope, _) = fr_fec::sidecar_paths(&path);
        std::fs::create_dir(&envelope).expect("block envelope file writes");
        let bytes = encode_rdb(&[], &[]);
        super::write_rdb_bytes_with_sidecar(&path, &bytes, 0)
            .expect("primary RDB commit must succeed despite sidecar failure");
        assert_eq!(std::fs::read(&path).expect("read committed RDB"), bytes);

        let base = dir.join("appendonly.aof.1.base.rdb");
        let manifest = dir.join("appendonly.aof.manifest");
        for primary in [&base, &manifest] {
            let (envelope, _) = fr_fec::sidecar_paths(primary);
            std::fs::create_dir(&envelope).expect("block AOF sidecar file writes");
        }
        let incremental = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"new-key".to_vec(), b"new-value".to_vec()],
        }];
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&bytes),
            &incremental,
            0,
        )
        .expect("complete AOF generation must commit despite sidecar failure");
        let loaded =
            super::read_aof_manifest_dir(&manifest).expect("load committed AOF generation");
        assert_eq!(loaded.records, incremental);
        assert_eq!(std::fs::read(&base).expect("read committed base"), bytes);
    }

    #[test]
    fn snapshot_publication_cannot_overtake_authenticated_recovery() {
        for with_sidecar in [false, true] {
            let dir = fec_mitigation_test_dir("recovery-publication-overlap");
            let path = dir.join("dump.rdb");
            let previous = encode_rdb(&[], &[("generation", "previous")]);
            let replacement = encode_rdb(&[], &[("generation", "replacement")]);
            super::write_rdb_bytes_with_sidecar(&path, &previous, 1)
                .expect("commit recoverable snapshot");
            let damaged = b"damaged committed snapshot";
            std::fs::write(&path, damaged).expect("damage primary");

            let proof =
                fr_fec::recover_sidecar_in_place_with_validation(&path, None, 2, |candidate| {
                    assert_eq!(std::fs::read(candidate).unwrap(), previous);
                    let publish = if with_sidecar {
                        super::write_rdb_bytes_with_sidecar(&path, &replacement, 3)
                    } else {
                        super::write_rdb_bytes(&path, &replacement)
                    };
                    let error = publish.expect_err("recovery owns the publication boundary");
                    assert!(format!("{error:?}").contains("artifact generation is busy"));
                    assert_eq!(std::fs::read(&path).unwrap(), damaged);
                    Ok(())
                })
                .expect("repair the unchanged committed generation");
            assert_eq!(
                std::fs::read(&proof.preserved_corrupt_primary_path).unwrap(),
                damaged
            );
            assert_eq!(std::fs::read(&path).unwrap(), previous);

            // Retrying after the repair releases its lock must publish normally,
            // revoke the old sidecar, and remain immune to a later stale repair.
            super::write_rdb_bytes(&path, &replacement).expect("publish after recovery");
            super::recover_rdb_file_in_place_verified(&path, 4)
                .expect_err("old recovery authority was revoked");
            assert_eq!(std::fs::read(&path).unwrap(), replacement);
        }
    }

    #[test]
    fn primary_rename_cannot_reauthorize_or_recover_the_old_generation() {
        use std::io::Write;

        let dir = fec_mitigation_test_dir("publication-recovery-overlap");
        let path = dir.join("dump.rdb");
        let previous = encode_rdb(&[], &[("generation", "previous")]);
        let replacement = encode_rdb(&[], &[("generation", "replacement")]);
        super::write_rdb_bytes_with_sidecar(&path, &previous, 1)
            .expect("commit recoverable snapshot");
        let auth_key = fr_fec::load_existing_generation_auth_key(&dir).unwrap();

        super::write_file_atomically_with(
            &path,
            &replacement,
            |file| {
                file.write_all(&replacement)?;
                file.sync_all()
            },
            |staged, destination| {
                let error = fr_fec::write_generation_bound_sidecar(
                    destination,
                    "state",
                    8,
                    512,
                    None,
                    &auth_key,
                    2,
                )
                .expect_err("old primary must not regain recovery authority before rename");
                assert!(error.contains("artifact generation is busy"));
                std::fs::rename(staged, destination)?;
                let error = super::recover_rdb_file_in_place_verified(destination, 3)
                    .expect_err("repair cannot interleave with publication");
                assert!(error.contains("artifact generation is busy"));
                super::sync_parent_dir(destination)
            },
        )
        .expect("publish replacement under the generation lock");
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
        super::recover_rdb_file_in_place_verified(&path, 4)
            .expect_err("completed publication keeps old sidecars revoked");
    }

    #[test]
    fn failed_primary_staging_preserves_authenticated_recovery() {
        use std::io::Write;

        let dir = fec_mitigation_test_dir("generation-staging-failure");
        let path = dir.join("dump.rdb");
        let previous = encode_rdb(&[], &[("generation", "previous")]);
        let replacement = encode_rdb(&[], &[("generation", "replacement")]);
        super::write_rdb_bytes_with_sidecar(&path, &previous, 1)
            .expect("commit recoverable snapshot");
        let generation_path = fr_fec::generation_path(&path);
        let generation = std::fs::read(&generation_path).expect("read committed authority");
        let auth_key = fr_fec::load_existing_generation_auth_key(&dir).expect("load key");

        for fail_sync in [false, true] {
            let error = super::write_file_atomically_with(
                &path,
                &replacement,
                |file| {
                    if fail_sync {
                        file.write_all(&replacement)?;
                    } else {
                        file.write_all(&replacement[..replacement.len() / 2])?;
                    }
                    Err(std::io::Error::other("injected staging failure"))
                },
                |_, _| panic!("failed staging must not reach publication"),
            )
            .expect_err("staging failure must abort save");
            assert!(matches!(error, PersistError::Io(_)));
            assert_eq!(std::fs::read(&path).expect("read primary"), previous);
            assert_eq!(
                std::fs::read(&generation_path).expect("read retained authority"),
                generation,
            );
            fr_fec::verify_generation_binding(&path, &auth_key)
                .expect("failed staging must retain legitimate recovery");
        }

        std::fs::write(&path, b"damaged previous snapshot").expect("damage primary");
        super::recover_rdb_file_in_place_verified(&path, 2)
            .expect("recover the still-committed generation after staging failure");
        assert_eq!(
            std::fs::read(path).expect("read repaired snapshot"),
            previous
        );
    }

    #[test]
    fn primary_publication_revokes_old_recovery_before_rename() {
        use std::io::Write;

        for fail_after_rename in [false, true] {
            let dir = fec_mitigation_test_dir("generation-publication-barrier");
            let path = dir.join("dump.rdb");
            let previous = encode_rdb(&[], &[("generation", "previous")]);
            let replacement = encode_rdb(&[], &[("generation", "replacement")]);
            super::write_rdb_bytes_with_sidecar(&path, &previous, 1)
                .expect("commit recoverable snapshot");
            let auth_key = fr_fec::load_existing_generation_auth_key(&dir).expect("load key");
            let mut reached_publication = false;

            super::write_file_atomically_with(
                &path,
                &replacement,
                |file| {
                    file.write_all(&replacement)?;
                    file.sync_all()
                },
                |staged, destination| {
                    reached_publication = true;
                    assert_eq!(std::fs::read(destination)?, previous);
                    assert_eq!(std::fs::read(staged)?, replacement);
                    let record = fr_fec::read_generation_record(destination)
                        .expect("read authority at publication boundary");
                    assert!(!record.fec_enabled);
                    assert!(record.sidecar_generation_id.is_none());
                    assert_eq!(record.primary_sha256, fr_fec::sha256_hex(&replacement));
                    assert_eq!(record.primary_len, replacement.len() as u64);
                    fr_fec::verify_generation_binding(destination, &auth_key)
                        .expect_err("old sidecars must be revoked before primary rename");
                    if fail_after_rename {
                        std::fs::rename(staged, destination)?;
                    }
                    Err(std::io::Error::other("injected publication interruption"))
                },
            )
            .expect_err("exercise interruption on either side of primary rename");
            assert!(reached_publication);
            let expected = if fail_after_rename {
                &replacement
            } else {
                &previous
            };
            assert_eq!(
                std::fs::read(&path).expect("read interrupted primary"),
                *expected,
            );
            super::recover_rdb_file_in_place_verified(&path, 3)
                .expect_err("interrupted save must not authorize an old-generation repair");
            assert_eq!(
                std::fs::read(&path).expect("read unchanged primary"),
                *expected
            );

            // A subsequent complete FEC save must establish usable recovery
            // authority again, rather than leave this path permanently disabled.
            super::write_rdb_bytes_with_sidecar(&path, &replacement, 4)
                .expect("retry complete save");
            std::fs::write(&path, b"damaged current snapshot").expect("damage replacement");
            super::recover_rdb_file_in_place_verified(&path, 5)
                .expect("recover only the replacement generation");
            assert_eq!(
                std::fs::read(path).expect("read repaired snapshot"),
                replacement,
            );
        }
    }

    #[test]
    fn rdb_save_requires_existing_recovery_authority_to_be_revoked() {
        for with_sidecar in [false, true] {
            let dir = fec_mitigation_test_dir("generation-rdb-key-failure");
            let path = dir.join("dump.rdb");
            let previous = encode_rdb(&[], &[("generation", "previous")]);
            let replacement = encode_rdb(&[], &[("generation", "replacement")]);
            super::write_rdb_bytes_with_sidecar(&path, &previous, 1)
                .expect("commit recoverable snapshot");
            let generation_path = fr_fec::generation_path(&path);
            let generation = std::fs::read(&generation_path).expect("read generation");
            let auth_key = fr_fec::load_existing_generation_auth_key(&dir).expect("load key");
            let key_path = fr_fec::generation_auth_key_path(&dir);
            std::fs::rename(&key_path, dir.join("preserved-auth-key")).expect("preserve key");
            std::fs::create_dir(&key_path).expect("make generation key unreadable as a file");

            let result = if with_sidecar {
                super::write_rdb_bytes_with_sidecar(&path, &replacement, 2)
            } else {
                super::write_rdb_bytes(&path, &replacement)
            };
            let error = result.expect_err("must not publish while old recovery remains authorized");
            assert!(matches!(error, PersistError::Io(_)));
            assert_eq!(
                std::fs::read(&path).expect("read retained primary"),
                previous
            );
            assert_eq!(
                std::fs::read(&generation_path).expect("read retained generation"),
                generation,
            );
            fr_fec::verify_generation_binding(&path, &auth_key)
                .expect("the unchanged primary still has its legitimate recovery authority");
        }
    }

    #[test]
    fn aof_rewrite_requires_manifest_recovery_authority_to_be_revoked() {
        for with_sidecar in [false, true] {
            let dir = fec_mitigation_test_dir("generation-aof-key-failure");
            let manifest_path = dir.join("appendonly.aof.manifest");
            let previous_base = encode_rdb(&[], &[]);
            let previous_records = vec![AofRecord {
                argv: vec![b"SET".to_vec(), b"committed".to_vec(), b"value".to_vec()],
            }];
            super::write_aof_manifest_dir_with_sidecar(
                &dir,
                "appendonly.aof",
                1,
                super::AofBase::Rdb(&previous_base),
                &previous_records,
                1,
            )
            .expect("commit recoverable AOF generation");
            let manifest = std::fs::read(&manifest_path).expect("read manifest");
            let generation_path = fr_fec::generation_path(&manifest_path);
            let generation = std::fs::read(&generation_path).expect("read generation");
            let auth_key = fr_fec::load_existing_generation_auth_key(&dir).expect("load key");
            let key_path = fr_fec::generation_auth_key_path(&dir);
            std::fs::rename(&key_path, dir.join("preserved-auth-key")).expect("preserve key");
            std::fs::create_dir(&key_path).expect("make generation key unreadable as a file");
            let replacement = super::AofBase::Resp(b"");
            let result = if with_sidecar {
                super::write_aof_manifest_dir_with_sidecar(
                    &dir,
                    "appendonly.aof",
                    2,
                    replacement,
                    &[],
                    2,
                )
            } else {
                super::write_aof_manifest_dir(&dir, "appendonly.aof", 2, replacement, &[])
            };
            result.expect_err("must retain manifest until its recovery authority is revoked");
            assert_eq!(
                std::fs::read(&manifest_path).expect("read retained manifest"),
                manifest,
            );
            assert_eq!(
                std::fs::read(&generation_path).expect("read retained generation"),
                generation,
            );
            let loaded = super::read_aof_manifest_dir(&manifest_path)
                .expect("previous AOF generation remains loadable");
            assert_eq!(loaded.records, previous_records);
            fr_fec::verify_generation_binding(&manifest_path, &auth_key)
                .expect("the retained manifest still has its legitimate recovery authority");
        }
    }

    #[test]
    fn empty_resp_base_replacement_cannot_recover_previous_contents() {
        let dir = fec_mitigation_test_dir("generation-empty-resp-base");
        let base_path = dir.join("appendonly.aof.1.base.aof");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let previous = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"removed".to_vec(), b"value".to_vec()],
        }]);
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Resp(&previous),
            &[],
            1,
        )
        .expect("commit recoverable nonempty base");
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Resp(b""),
            &[],
            2,
        )
        .expect("replace with an empty base");
        assert!(
            std::fs::read(&base_path)
                .expect("read empty base")
                .is_empty()
        );
        super::recover_aof_artifact_in_place_verified(&base_path, 3)
            .expect_err("skipping empty sidecar encoding must not retain old authority");
        assert!(
            std::fs::read(&base_path)
                .expect("read retained empty base")
                .is_empty()
        );
        assert!(
            super::read_aof_manifest_dir(&manifest_path)
                .expect("load current empty generation")
                .records
                .is_empty()
        );
    }

    #[test]
    fn newer_rdb_and_functions_are_not_rolled_back_by_stale_sidecars() {
        let dir = fec_mitigation_test_dir("newer-rdb");
        let path = dir.join("dump.rdb");
        let old_entries = vec![RdbEntry {
            db: 0,
            key: b"old-key".to_vec(),
            value: RdbValue::String(b"old-value".to_vec()),
            expire_ms: None,
        }];
        super::write_rdb_file_with_sidecar(&path, &old_entries, &[], 0)
            .expect("write old generation and sidecars");
        let (envelope, symbols) = fr_fec::sidecar_paths(&path);
        let old_envelope = std::fs::read(&envelope).expect("read old envelope");
        let old_symbols = std::fs::read(&symbols).expect("read old symbols");

        let current_entries = vec![RdbEntry {
            db: 3,
            key: b"current-key".to_vec(),
            value: RdbValue::String(b"current-value".to_vec()),
            expire_ms: Some(1_900_000_000_000),
        }];
        let library =
            b"#!lua name=current\nredis.register_function('current', function() return 2 end)";
        let current = super::encode_rdb_with_functions(
            &current_entries,
            &[("redis-ver", "current-generation")],
            &[library.as_slice()],
        );
        // A successful SAVE with FEC disabled leaves the old sidecars behind.
        super::write_rdb_bytes(&path, &current).expect("commit newer primary");

        let (loaded, aux, functions) =
            super::read_rdb_file_with_functions(&path).expect("load committed generation");
        assert_eq!(loaded, current_entries);
        assert_eq!(
            aux.get("redis-ver").map(String::as_str),
            Some("current-generation")
        );
        assert_eq!(functions, vec![library.to_vec()]);
        assert_eq!(std::fs::read(&path).expect("read primary"), current);
        assert_eq!(
            std::fs::read(&envelope).expect("read envelope"),
            old_envelope
        );
        assert_eq!(std::fs::read(&symbols).expect("read symbols"), old_symbols);
        assert!(!fr_fec::corrupt_backup_path(&path).exists());

        // A partial auxiliary update must not make the valid primary unloadable.
        std::fs::write(&envelope, b"{truncated").expect("damage envelope");
        std::fs::write(&symbols, [0xff]).expect("damage symbols");
        let (loaded, _, functions) =
            super::read_rdb_file_with_functions(&path).expect("ignore invalid sidecars");
        assert_eq!(loaded, current_entries);
        assert_eq!(functions, vec![library.to_vec()]);
        assert_eq!(std::fs::read(&path).expect("read primary"), current);
    }

    #[test]
    fn newer_aof_manifest_is_not_rolled_back_by_stale_sidecars() {
        let dir = fec_mitigation_test_dir("newer-aof-manifest");
        let manifest = dir.join("appendonly.aof.manifest");
        let old_base = encode_rdb(&[], &[]);
        let old_records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"old-key".to_vec(), b"old-value".to_vec()],
        }];
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&old_base),
            &old_records,
            0,
        )
        .expect("write old AOF generation with sidecars");
        let (envelope, symbols) = fr_fec::sidecar_paths(&manifest);
        let old_envelope = std::fs::read(&envelope).expect("read old envelope");
        let old_symbols = std::fs::read(&symbols).expect("read old symbols");

        let current_entries = vec![RdbEntry {
            db: 0,
            key: b"current-base".to_vec(),
            value: RdbValue::String(b"current-value".to_vec()),
            expire_ms: None,
        }];
        let current_records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"current-incr".to_vec(), b"v".to_vec()],
        }];
        super::write_aof_manifest_dir(
            &dir,
            "appendonly.aof",
            2,
            super::AofBase::Rdb(&encode_rdb(&current_entries, &[])),
            &current_records,
        )
        .expect("commit new AOF generation without refreshing sidecars");
        let committed_manifest = std::fs::read(&manifest).expect("read current manifest");

        let loaded = super::read_aof_manifest_dir(&manifest).expect("load current AOF generation");
        assert_eq!(loaded.base_rdb_entries, current_entries);
        assert_eq!(loaded.records, current_records);
        assert_eq!(
            super::read_aof_manifest_file(&manifest)
                .expect("read current manifest")
                .curr_base_file_seq,
            2
        );
        assert_eq!(
            std::fs::read(&manifest).expect("read manifest"),
            committed_manifest
        );
        assert_eq!(
            std::fs::read(&envelope).expect("read envelope"),
            old_envelope
        );
        assert_eq!(std::fs::read(&symbols).expect("read symbols"), old_symbols);
        assert!(!fr_fec::corrupt_backup_path(&manifest).exists());
    }

    #[test]
    fn authenticated_but_invalid_rdb_candidate_cannot_replace_primary() {
        let dir = fec_mitigation_test_dir("invalid-rdb-candidate");
        let valid = encode_rdb(&[], &[]);
        let mut trailing = valid.clone();
        trailing.push(0);
        for (index, invalid) in [b"REDIS0099".as_slice(), &trailing].into_iter().enumerate() {
            let path = dir.join(format!("snapshot-{index}.rdb"));
            super::write_rdb_bytes_with_sidecar(&path, invalid, 1).expect("bind candidate");
            std::fs::write(&path, &valid).expect("install readable primary");
            let err = super::recover_rdb_file_in_place_verified(&path, 2)
                .expect_err("reject invalid RDB before replacement");
            assert!(err.contains("failed decode verification"), "{err}");
            assert_eq!(std::fs::read(&path).expect("read primary"), valid);
            assert!(
                !dir.join(format!("snapshot-{index}.rdb.corrupt.2.0"))
                    .exists()
            );
            assert!(
                !dir.join(format!("snapshot-{index}.rdb.recovery-proof.2.0.json"))
                    .exists()
            );
        }
    }

    #[test]
    fn authenticated_aof_recovery_rejects_invalid_candidates_before_replacement() {
        let dir = fec_mitigation_test_dir("invalid-aof-candidate");
        let auth_key = fr_fec::load_or_create_generation_auth_key(&dir).expect("create key");
        let rdb = encode_rdb(&[], &[]);
        let mut trailing_rdb = rdb.clone();
        trailing_rdb.extend_from_slice(b"invalid RESP tail");
        let mut unfinished_hybrid = rdb.clone();
        unfinished_hybrid.extend_from_slice(b"*1\r\n$5\r\nMULTI\r\n");
        let cases = [
            ("utf8.aof.manifest", vec![0xff]),
            (
                "traversal.aof.manifest",
                b"file ../outside.rdb seq 1 type b\n".to_vec(),
            ),
            (
                "duplicate.aof.manifest",
                b"file first.rdb seq 1 type b\nfile second.rdb seq 2 type b\n".to_vec(),
            ),
            ("version.1.base.rdb", b"REDIS0099".to_vec()),
            ("trailing.1.base.rdb", trailing_rdb),
            ("partial.1.base.aof", b"*1\r\n$3\r\nSE".to_vec()),
            ("reply.1.base.aof", b"*1\r\n+MULTI\r\n".to_vec()),
            ("unfinished.1.base.aof", b"*1\r\n$5\r\nMULTI\r\n".to_vec()),
            (
                "nested.1.base.aof",
                b"*1\r\n$5\r\nMULTI\r\n*1\r\n$5\r\nMULTI\r\n*1\r\n$4\r\nEXEC\r\n".to_vec(),
            ),
            ("exec.1.base.aof", b"*1\r\n$4\r\nEXEC\r\n".to_vec()),
            ("discard.1.base.aof", b"*1\r\n$7\r\nDISCARD\r\n".to_vec()),
            ("preamble.1.incr.aof", rdb),
            ("unfinished-hybrid.aof", unfinished_hybrid),
        ];
        let original = b"damaged primary retained for investigation";
        for (name, invalid) in cases {
            let path = dir.join(name);
            std::fs::write(&path, &invalid).expect("write malformed source");
            fr_fec::write_generation_bound_sidecar(&path, "state", 8, 512, None, &auth_key, 1)
                .expect("authenticate malformed source for the regression");
            std::fs::write(&path, original).expect("damage primary");
            let err = super::recover_aof_artifact_in_place_verified(&path, 2)
                .expect_err("authenticated bytes must also pass format verification");
            assert!(err.contains("failed decode verification"), "{name}: {err}");
            assert_eq!(
                std::fs::read(&path).expect("read retained primary"),
                original
            );
            for entry in std::fs::read_dir(&dir).expect("list repair artifacts") {
                let filename = entry.expect("read directory entry").file_name();
                let filename = filename.to_string_lossy();
                assert!(
                    !filename.starts_with(&format!("{name}.corrupt."))
                        && !filename.starts_with(&format!("{name}.recovery-proof.")),
                    "format rejection must precede backup and proof: {filename}"
                );
            }
        }
    }

    #[test]
    fn authenticated_aof_recovery_accepts_complete_formats_and_preserves_primary() {
        let dir = fec_mitigation_test_dir("valid-aof-candidate");
        let auth_key = fr_fec::load_or_create_generation_auth_key(&dir).expect("create key");
        let transaction = encode_aof_stream(&[
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
            },
            AofRecord {
                argv: vec![b"EXEC".to_vec()],
            },
        ]);
        let rdb = encode_rdb(&[], &[]);
        let mut hybrid = rdb.clone();
        hybrid.extend_from_slice(&transaction);
        let mut annotated = b"#TS:1700000001\r\n".to_vec();
        annotated.extend_from_slice(&transaction);
        let cases = [
            (
                "appendonly.aof.manifest",
                // A separately damaged/missing base must not prevent manifest
                // repair; the generation is checked as a whole during replay.
                b"file appendonly.aof.1.base.rdb seq 1 type b\n".to_vec(),
            ),
            ("rdb.1.base.rdb", rdb),
            ("resp.1.base.aof", transaction.clone()),
            ("resp.1.incr.aof", transaction.clone()),
            ("legacy.aof", transaction),
            ("hybrid.aof", hybrid.clone()),
            ("hybrid.1.base.rdb", hybrid),
            ("annotated.1.base.aof", annotated),
            ("annotation-only.1.incr.aof", b"#TS:1700000001\r\n".to_vec()),
        ];
        let original = b"corrupt primary preserved by the successful repair";
        for (name, candidate) in cases {
            let path = dir.join(name);
            std::fs::write(&path, &candidate).expect("write complete source");
            fr_fec::write_generation_bound_sidecar(&path, "state", 8, 512, None, &auth_key, 1)
                .expect("authenticate complete source");
            std::fs::write(&path, original).expect("damage primary");
            let proof = super::recover_aof_artifact_in_place_verified(&path, 2)
                .unwrap_or_else(|err| panic!("repair complete {name}: {err}"));
            assert_eq!(
                std::fs::read(&path).expect("read repaired artifact"),
                candidate
            );
            assert!(proof.primary_generation_verified);
            assert_eq!(
                std::fs::read(&proof.preserved_corrupt_primary_path).expect("read forensic backup"),
                original
            );
            assert!(std::path::Path::new(&proof.proof_path).is_file());
        }
    }

    #[test]
    fn authenticated_aof_recovery_rejects_unknown_target_types() {
        let dir = fec_mitigation_test_dir("unknown-aof-candidate");
        let path = dir.join("snapshot.bin");
        let candidate = encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
        }]);
        let auth_key = fr_fec::load_or_create_generation_auth_key(&dir).expect("create key");
        std::fs::write(&path, candidate).expect("write valid stream with unknown type");
        fr_fec::write_generation_bound_sidecar(&path, "state", 8, 512, None, &auth_key, 1)
            .expect("authenticate source");
        let original = b"retain this artifact";
        std::fs::write(&path, original).expect("damage primary");
        let err = super::recover_aof_artifact_in_place_verified(&path, 2)
            .expect_err("unknown artifact type must fail closed");
        assert!(err.contains("unsupported AOF recovery target"), "{err}");
        assert_eq!(
            std::fs::read(path).expect("read retained primary"),
            original
        );
    }

    #[test]
    fn generation_bound_rdb_and_aof_recover_corrupt_primary_and_reject_stale_after_fec_disable() {
        let dir = fec_mitigation_test_dir("gen-bound-recover");
        let rdb_path = dir.join("dump.rdb");
        let gen1_entries = vec![RdbEntry {
            db: 0,
            key: b"k1".to_vec(),
            value: RdbValue::String(b"v1-authentic".to_vec()),
            expire_ms: None,
        }];
        super::write_rdb_file_with_sidecar(&rdb_path, &gen1_entries, &[("redis-ver", "7.2.4")], 10)
            .expect("write generation-bound RDB");
        assert!(fr_fec::generation_path(&rdb_path).is_file());

        // Corrupt RDB with an unsupported RDB version header.
        let unsupported = b"REDIS0099\xffunsupported-future-version";
        std::fs::write(&rdb_path, unsupported).expect("write unsupported RDB");
        // Startup reader must fail closed without touching the primary file.
        assert!(super::read_rdb_file_with_functions(&rdb_path).is_err());
        assert_eq!(
            std::fs::read(&rdb_path).expect("still untouched"),
            unsupported
        );

        // Authenticated in-place repair recovers gen1, preserves unsupported bytes, and emits proof.
        let proof = super::recover_rdb_file_in_place_verified(&rdb_path, 20)
            .expect("authenticated in-place RDB recovery");
        assert!(proof.primary_generation_verified);
        assert_eq!(
            std::fs::read(&proof.preserved_corrupt_primary_path).expect("preserved unsupported"),
            unsupported
        );
        let (reloaded, _, _) =
            super::read_rdb_file_with_functions(&rdb_path).expect("reload repaired RDB");
        assert_eq!(reloaded, gen1_entries);

        // Commit gen2 with FEC disabled: older gen1 sidecar is superseded and refused!
        let gen2_entries = vec![RdbEntry {
            db: 0,
            key: b"k2".to_vec(),
            value: RdbValue::String(b"v2-no-fec".to_vec()),
            expire_ms: None,
        }];
        super::write_rdb_file(&rdb_path, &gen2_entries, &[]).expect("commit gen2 without FEC");
        std::fs::write(&rdb_path, b"corrupted-gen2").expect("corrupt gen2");
        let err = super::recover_rdb_file_in_place_verified(&rdb_path, 30)
            .expect_err("stale gen1 sidecar must be refused after FEC-disabled gen2");
        assert!(err.contains("FEC disabled"), "{err}");

        // AOF manifest + base generation-bound recovery & post-rewrite incremental writes.
        let aof_dir = dir.join("appendonlydir");
        let base_rdb = encode_rdb(&gen1_entries, &[]);
        let post_rewrite = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"after".to_vec(), b"rewrite".to_vec()],
        }];
        super::write_aof_manifest_dir_with_sidecar(
            &aof_dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&base_rdb),
            &post_rewrite,
            40,
        )
        .expect("write generation-bound AOF");
        let manifest_path = aof_dir.join("appendonly.aof.manifest");
        let base_path = aof_dir.join("appendonly.aof.1.base.rdb");
        std::fs::write(&manifest_path, b"corrupted manifest").expect("corrupt manifest");
        std::fs::write(&base_path, b"corrupted base").expect("corrupt base");
        assert!(super::read_aof_manifest_dir(&manifest_path).is_err());

        super::recover_aof_artifact_in_place_verified(&manifest_path, 50)
            .expect("recover manifest");
        super::recover_aof_artifact_in_place_verified(&base_path, 51).expect("recover base");
        let recovered_aof =
            super::read_aof_manifest_dir(&manifest_path).expect("reload recovered AOF");
        assert_eq!(recovered_aof.base_rdb_entries, gen1_entries);
        assert_eq!(recovered_aof.records, post_rewrite);

        // Commit seq 2 with FEC disabled: seq 1 manifest sidecar must be refused!
        super::write_aof_manifest_dir(
            &aof_dir,
            "appendonly.aof",
            2,
            super::AofBase::Rdb(&encode_rdb(&gen2_entries, &[])),
            &[],
        )
        .expect("commit seq 2 without FEC");
        let err = super::recover_aof_artifact_in_place_verified(&manifest_path, 60)
            .expect_err("stale seq-1 manifest sidecar must be refused");
        assert!(err.contains("FEC disabled"), "{err}");
    }

    #[test]
    fn aof_base_and_incremental_writes_are_not_rolled_back_by_stale_sidecars() {
        use std::io::Write;

        let dir = fec_mitigation_test_dir("newer-aof-data");
        let manifest = dir.join("appendonly.aof.manifest");
        let base = dir.join("appendonly.aof.1.base.rdb");
        let incremental = dir.join("appendonly.aof.1.incr.aof");
        let old_records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"a".to_vec(), b"before".to_vec()],
        }];
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&encode_rdb(&[], &[])),
            &old_records,
            0,
        )
        .expect("write old base and incremental");
        fr_fec::write_sidecar(&incremental, "state", 8, 512, 0)
            .expect("retain sidecar for old incremental contents");
        let current_entries = vec![RdbEntry {
            db: 0,
            key: b"new-base-key".to_vec(),
            value: RdbValue::String(b"new-base-value".to_vec()),
            expire_ms: None,
        }];
        let tail = AofRecord {
            argv: vec![b"SET".to_vec(), b"base-tail".to_vec(), b"retained".to_vec()],
        };
        let mut current_base = encode_rdb(&current_entries, &[]);
        current_base.extend_from_slice(&encode_aof_stream(std::slice::from_ref(&tail)));
        super::write_rdb_bytes(&base, &current_base)
            .expect("commit updated base with command tail");
        let appended = AofRecord {
            argv: vec![b"SET".to_vec(), b"a".to_vec(), b"after".to_vec()],
        };
        std::fs::OpenOptions::new()
            .append(true)
            .open(&incremental)
            .expect("open incremental")
            .write_all(&encode_aof_stream(std::slice::from_ref(&appended)))
            .expect("append newer write");
        let committed_incremental = std::fs::read(&incremental).expect("read current incremental");

        let loaded = super::read_aof_manifest_dir(&manifest).expect("load current AOF data");
        assert_eq!(loaded.base_rdb_entries, current_entries);
        assert_eq!(loaded.records, vec![tail, old_records[0].clone(), appended]);
        assert_eq!(std::fs::read(&base).expect("read base"), current_base);
        assert_eq!(
            std::fs::read(&incremental).expect("read incremental"),
            committed_incremental
        );
        assert!(!fr_fec::corrupt_backup_path(&base).exists());
        assert!(!fr_fec::corrupt_backup_path(&incremental).exists());
    }

    #[test]
    fn invalid_rdb_with_old_sidecars_fails_without_changing_any_files() {
        let dir = fec_mitigation_test_dir("invalid-newer-rdb");
        let path = dir.join("dump.rdb");
        super::write_rdb_file_with_sidecar(&path, &[], &[], 0).expect("write old generation");
        let (envelope, symbols) = fr_fec::sidecar_paths(&path);
        let old_envelope = std::fs::read(&envelope).expect("read envelope");
        let old_symbols = std::fs::read(&symbols).expect("read symbols");
        let current = encode_rdb(
            &[RdbEntry {
                db: 0,
                key: b"newer".to_vec(),
                value: RdbValue::String(b"committed".to_vec()),
                expire_ms: None,
            }],
            &[],
        );
        let mut bad_checksum = current.clone();
        *bad_checksum.last_mut().expect("checksum byte") ^= 0xff;
        let mut unsupported = current.clone();
        reversion_rdb(&mut unsupported, b"0099");
        let mut trailing = current.clone();
        trailing.extend_from_slice(b"unexpected-tail");
        let truncated = current[..current.len() - 5].to_vec();

        for invalid in [Vec::new(), bad_checksum, unsupported, trailing, truncated] {
            std::fs::write(&path, &invalid).expect("write invalid current generation");
            assert_eq!(
                super::read_rdb_file_with_functions(&path).expect_err("reject invalid primary"),
                PersistError::InvalidFrame
            );
            assert_eq!(std::fs::read(&path).expect("read primary"), invalid);
            assert_eq!(
                std::fs::read(&envelope).expect("read envelope"),
                old_envelope
            );
            assert_eq!(std::fs::read(&symbols).expect("read symbols"), old_symbols);
            assert!(!fr_fec::corrupt_backup_path(&path).exists());
        }
    }

    #[test]
    fn invalid_aof_files_with_sidecars_fail_without_replacement() {
        let dir = fec_mitigation_test_dir("invalid-aof-data");
        let manifest = dir.join("appendonly.aof.manifest");
        let base = dir.join("appendonly.aof.1.base.rdb");
        let incremental = dir.join("appendonly.aof.1.incr.aof");
        let base_bytes = encode_rdb(&[], &[]);
        let records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"old".to_vec(), b"value".to_vec()],
        }];
        super::write_aof_manifest_dir_with_sidecar(
            &dir,
            "appendonly.aof",
            1,
            super::AofBase::Rdb(&base_bytes),
            &records,
            0,
        )
        .expect("write old AOF generation");
        fr_fec::write_sidecar(&incremental, "state", 8, 512, 0).expect("write incremental sidecar");
        let manifest_bytes = std::fs::read(&manifest).expect("read manifest");
        let mut unsupported_base = base_bytes.clone();
        reversion_rdb(&mut unsupported_base, b"0099");
        let mut trailing_base = base_bytes.clone();
        trailing_base.extend_from_slice(b"unexpected-tail");
        let mut bad_checksum = base_bytes.clone();
        *bad_checksum.last_mut().expect("checksum byte") ^= 0xff;
        let invalid_files = [
            (&manifest, b"invalid manifest\n".to_vec()),
            (&base, unsupported_base),
            (&base, trailing_base),
            (&base, bad_checksum),
            (
                &incremental,
                b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$5\r\n".to_vec(),
            ),
        ];
        for (path, invalid) in invalid_files {
            let (envelope, symbols) = fr_fec::sidecar_paths(path);
            let old_envelope = std::fs::read(&envelope).expect("read envelope");
            let old_symbols = std::fs::read(&symbols).expect("read symbols");
            std::fs::write(path, &invalid).expect("write invalid primary");
            assert!(
                super::read_aof_manifest_dir(&manifest).is_err(),
                "{} must fail closed",
                path.display()
            );
            assert_eq!(std::fs::read(path).expect("read primary"), invalid);
            assert_eq!(
                std::fs::read(&envelope).expect("read envelope"),
                old_envelope
            );
            assert_eq!(std::fs::read(&symbols).expect("read symbols"), old_symbols);
            assert!(!fr_fec::corrupt_backup_path(path).exists());
            // Restore fixture inputs explicitly so every following case reaches
            // its own invalid file, rather than failing on an earlier one.
            std::fs::write(&manifest, &manifest_bytes).expect("restore fixture manifest");
            std::fs::write(&base, &base_bytes).expect("restore fixture base");
            std::fs::write(&incremental, encode_aof_stream(&records))
                .expect("restore fixture incremental");
        }

        // Redis accepts empty AOF components, including an empty base file.
        // That does not authorize resurrection of the old sidecar's contents.
        std::fs::write(&base, []).expect("empty base fixture");
        let loaded =
            super::read_aof_manifest_dir(&manifest).expect("load empty base and incrementals");
        assert!(loaded.base_rdb_entries.is_empty());
        assert_eq!(loaded.records, records);
        assert!(std::fs::read(&base).expect("read empty base").is_empty());
    }

    fn fec_mitigation_test_dir(label: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fr-fec-mitigation-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create retained test scratch");
        dir
    }

    #[test]
    fn write_rdb_file_with_functions_persists_libraries_to_disk() {
        let dir = std::env::temp_dir().join("fr_persist_rdb_functions_disk_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("functions.rdb");
        let lib = b"#!lua name=disklib\nredis.register_function('d', function() return 1 end)";
        let entries = vec![RdbEntry {
            db: 0,
            key: b"k".to_vec(),
            value: RdbValue::String(b"v".to_vec()),
            expire_ms: None,
        }];
        super::write_rdb_file_with_functions(&path, &entries, &[], &[lib.as_slice()])
            .expect("write rdb with functions");

        let (read_entries, _aux, functions) =
            super::read_rdb_file_with_functions(&path).expect("read back");
        assert_eq!(read_entries, entries);
        assert_eq!(functions, vec![lib.to_vec()]);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rdb_existing_empty_file_is_rejected() {
        let dir = std::env::temp_dir().join("fr_persist_rdb_empty_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("empty.rdb");
        std::fs::write(&path, []).expect("create empty rdb");

        let err = super::read_rdb_file(&path).expect_err("empty rdb must fail");
        assert_eq!(err, PersistError::InvalidFrame);

        let _ = std::fs::remove_file(&path);
    }

    /// (frankenredis-wt4eo) A decoded type-21 (Redis-compatible) stream
    /// carries the original STREAM_LISTPACKS_3 payload as transient
    /// `RdbStreamMetadata` for byte-identical re-encode; the live store never
    /// reads it (it rebuilds from the stream DATA). Round-trip tests assert on
    /// the data, so normalize that transient metadata away.
    /// (frankenredis-aqkvk) Local alias for the library canonicaliser, so the
    /// round-trip assertions below read as one normalisation step.
    fn canonicalise_rdb_entries(entries: Vec<RdbEntry>) -> Vec<RdbEntry> {
        super::canonicalise_rdb_entries(entries)
    }

    fn canonicalise_rdb_value(value: &RdbValue) -> RdbValue {
        super::canonicalise_rdb_value(value)
    }

    fn strip_stream_metadata(mut entries: Vec<RdbEntry>) -> Vec<RdbEntry> {
        for entry in &mut entries {
            if let RdbValue::Stream(_, _, _, metadata, _, _) = &mut entry.value {
                *metadata = None;
            }
        }
        entries
    }

    #[test]
    fn stream_rdb_save_uses_upstream_compatible_type21() {
        // (frankenredis-wt4eo) A normal stream must SAVE as the Redis-compatible
        // STREAM_LISTPACKS_3 (type 21), NOT fr's legacy private type 15, so upstream
        // Redis can load fr's RDB files. The decoder only stashes
        // RdbStreamMetadata{upstream_type_byte:21} for an actual type-21 payload, so
        // its presence proves the upstream-compatible encoding was used.
        let entries = vec![RdbEntry {
            db: 0,
            key: b"s".to_vec(),
            value: RdbValue::Stream(
                vec![(1, 0, vec![(b"f".to_vec(), b"v".to_vec())])],
                Some((1, 0)),
                Vec::new(),
                None,
                Some(1),
                None,
            ),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        // The RDB file loader decodes a stream to its SKELETON; the type byte it
        // was saved as is the same fact, read off the skeleton instead of the
        // metadata tuple field. The assertion is unchanged.
        match &decoded[0].value {
            RdbValue::StreamSkeleton(skeleton) => {
                assert_eq!(
                    skeleton.upstream_type_byte(),
                    UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3,
                    "stream must SAVE as type 21 (STREAM_LISTPACKS_3)"
                );
            }
            RdbValue::Stream(_, _, _, Some(md), _, _) => {
                assert_eq!(
                    md.upstream_type_byte, UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3,
                    "stream must SAVE as type 21 (STREAM_LISTPACKS_3)"
                );
            }
            other => panic!("expected type-21 stream metadata on decode, got {other:?}"),
        }
    }

    #[test]
    fn rdb_round_trip_stream() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"mystream".to_vec(),
            value: RdbValue::Stream(
                vec![
                    (
                        1000,
                        0,
                        vec![
                            (b"name".to_vec(), b"Alice".to_vec()),
                            (b"age".to_vec(), b"30".to_vec()),
                        ],
                    ),
                    (1001, 0, vec![(b"name".to_vec(), b"Bob".to_vec())]),
                ],
                Some((1001, 0)),
                Vec::new(),
                None,
                Some(2),
                None,
            ),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_stream_preserves_max_deleted_entry_id() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"mystream".to_vec(),
            value: RdbValue::Stream(
                vec![(1001, 0, vec![(b"name".to_vec(), b"Bob".to_vec())])],
                Some((1001, 0)),
                Vec::new(),
                None,
                Some(2),
                Some((1000, 0)),
            ),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_stream_no_watermark() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"emptystream".to_vec(),
            value: RdbValue::Stream(vec![], None, Vec::new(), None, Some(0), None),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_stream_with_expiry() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"tempstream".to_vec(),
            value: RdbValue::Stream(
                vec![(5000, 1, vec![(b"field".to_vec(), b"value".to_vec())])],
                Some((5000, 1)),
                Vec::new(),
                None,
                Some(1),
                None,
            ),
            expire_ms: Some(9_999_999),
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_round_trip_stream_with_consumer_groups() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"cg_stream".to_vec(),
            value: RdbValue::Stream(
                vec![
                    (1000, 0, vec![(b"msg".to_vec(), b"hello".to_vec())]),
                    (1001, 0, vec![(b"msg".to_vec(), b"world".to_vec())]),
                ],
                Some((1001, 0)),
                vec![RdbStreamConsumerGroup {
                    name: b"mygroup".to_vec(),
                    last_delivered_id_ms: 1001,
                    last_delivered_id_seq: 0,
                    entries_read: None,
                    consumers: vec![
                        RdbStreamConsumer::named(b"alice".to_vec()),
                        RdbStreamConsumer::named(b"bob".to_vec()),
                    ],
                    pending: vec![
                        RdbStreamPendingEntry {
                            entry_id_ms: 1000,
                            entry_id_seq: 0,
                            consumer: b"alice".to_vec(),
                            deliveries: 2,
                            last_delivered_ms: 5000,
                        },
                        RdbStreamPendingEntry {
                            entry_id_ms: 1001,
                            entry_id_seq: 0,
                            consumer: b"bob".to_vec(),
                            deliveries: 1,
                            last_delivered_ms: 6000,
                        },
                    ],
                }],
                None,
                Some(2),
                None,
            ),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);
        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[cfg(feature = "upstream-stream-rdb")]
    #[test]
    fn rdb_feature_encodes_streams_as_upstream_type21() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"cg_stream".to_vec(),
            value: RdbValue::Stream(
                vec![(1000, 0, vec![(b"msg".to_vec(), b"hello".to_vec())])],
                Some((1000, 0)),
                vec![RdbStreamConsumerGroup {
                    name: b"mygroup".to_vec(),
                    last_delivered_id_ms: 1000,
                    last_delivered_id_seq: 0,
                    entries_read: None,
                    consumers: vec![RdbStreamConsumer::named(b"alice".to_vec())],
                    pending: vec![RdbStreamPendingEntry {
                        entry_id_ms: 1000,
                        entry_id_seq: 0,
                        consumer: b"alice".to_vec(),
                        deliveries: 2,
                        last_delivered_ms: 5000,
                    }],
                }],
                None,
                Some(1),
                None,
            ),
            expire_ms: None,
        }];

        let encoded = encode_rdb(&entries, &[]);

        // Header + SELECTDB(2) + RESIZEDB(3) puts the first value type byte at 14.
        assert_eq!(encoded[14], UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);

        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(decoded.len(), 1);
        // The loader yields a SKELETON; canonicalise expands it to the owned form
        // so every assertion below still compares entries, groups, PEL and
        // counters -- only the variant stops being load-bearing.
        let decoded_value = canonicalise_rdb_value(&decoded[0].value);
        let RdbValue::Stream(
            decoded_entries,
            decoded_watermark,
            decoded_groups,
            metadata,
            decoded_entries_added,
            _,
        ) = &decoded_value
        else {
            panic!("expected decoded stream");
        };
        let RdbValue::Stream(
            expected_entries,
            expected_watermark,
            expected_groups,
            _,
            expected_entries_added,
            _,
        ) = &entries[0].value
        else {
            panic!("expected source stream");
        };
        assert_eq!(decoded_entries, expected_entries);
        assert_eq!(decoded_watermark, expected_watermark);
        assert_eq!(decoded_groups, expected_groups);
        assert_eq!(decoded_entries_added, expected_entries_added);
        assert!(
            metadata.is_some(),
            "upstream stream decode should retain raw payload metadata"
        );
    }

    #[cfg(feature = "upstream-stream-rdb")]
    #[test]
    fn rdb_feature_type21_streams_load_in_vendored_redis() {
        let root = project_root();
        let redis_server = root.join("legacy_redis_code/redis/src/redis-server");
        let redis_cli = root.join("legacy_redis_code/redis/src/redis-cli");
        if !redis_server.is_file() || !redis_cli.is_file() {
            eprintln!(
                "[SKIP] vendored redis-server/redis-cli unavailable under {}",
                root.display()
            );
            return;
        }

        let fixture_count = 20_u64;
        let entries: Vec<RdbEntry> = (0..fixture_count)
            .map(|fixture| {
                let key = format!("stream:{fixture}").into_bytes();
                let first_value = format!("fixture-{fixture}-first").into_bytes();
                let second_value = format!("fixture-{fixture}-second").into_bytes();
                let ms = 1000 + fixture;
                let groups = if fixture % 5 == 0 {
                    vec![RdbStreamConsumerGroup {
                        name: format!("group-{fixture}").into_bytes(),
                        last_delivered_id_ms: ms,
                        last_delivered_id_seq: 1,
                        entries_read: Some(1),
                        consumers: vec![RdbStreamConsumer::named(b"alice".to_vec())],
                        pending: vec![RdbStreamPendingEntry {
                            entry_id_ms: ms,
                            entry_id_seq: 0,
                            consumer: b"alice".to_vec(),
                            deliveries: fixture + 1,
                            last_delivered_ms: 50_000 + fixture,
                        }],
                    }]
                } else {
                    Vec::new()
                };

                RdbEntry {
                    db: 0,
                    key,
                    value: RdbValue::Stream(
                        vec![
                            (ms, 0, vec![(b"field".to_vec(), first_value)]),
                            (
                                ms,
                                1,
                                vec![
                                    (b"field".to_vec(), second_value),
                                    (b"extra".to_vec(), format!("extra-{fixture}").into_bytes()),
                                ],
                            ),
                        ],
                        Some((ms, 1)),
                        groups,
                        None,
                        Some(2),
                        None,
                    ),
                    expire_ms: None,
                }
            })
            .collect();

        let port = pick_free_port();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fr_persist_upstream_stream_rdb_{}_{}",
            std::process::id(),
            unique
        ));
        std::fs::create_dir_all(&dir).expect("create temp redis dir");
        let dump_path = dir.join("dump.rdb");
        std::fs::write(&dump_path, encode_rdb(&entries, &[])).expect("write upstream rdb");

        let child = std::process::Command::new(&redis_server)
            .arg("--dir")
            .arg(&dir)
            .arg("--dbfilename")
            .arg("dump.rdb")
            .arg("--port")
            .arg(port.to_string())
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--protected-mode")
            .arg("no")
            .arg("--save")
            .arg("")
            .arg("--appendonly")
            .arg("no")
            .arg("--daemonize")
            .arg("no")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn vendored redis-server");
        let _redis = ManagedRedis { child };
        assert!(
            wait_for_redis_cli(&redis_cli, port),
            "vendored redis-server did not become ready"
        );

        for fixture in 0..fixture_count {
            let key = format!("stream:{fixture}");
            let output = redis_cli_output(&redis_cli, port, &["XINFO", "STREAM", &key, "FULL"]);
            assert!(
                output.contains(&format!("fixture-{fixture}-first")),
                "missing first entry in XINFO STREAM FULL for {key}: {output}"
            );
            assert!(
                output.contains(&format!("fixture-{fixture}-second")),
                "missing second entry in XINFO STREAM FULL for {key}: {output}"
            );
            assert!(
                output.contains(&format!("extra-{fixture}")),
                "missing multi-field entry in XINFO STREAM FULL for {key}: {output}"
            );
            if fixture % 5 == 0 {
                assert!(
                    output.contains(&format!("group-{fixture}")) && output.contains("alice"),
                    "missing consumer-group metadata in XINFO STREAM FULL for {key}: {output}"
                );
            }
        }

        let _ = std::fs::remove_file(dump_path);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn rdb_hash_with_ttls_uses_private_non_upstream_stream_type_tag() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"httl".to_vec(),
            value: RdbValue::HashWithTtls(vec![
                (b"persist".to_vec(), b"v0".to_vec(), None),
                (b"expiring".to_vec(), b"v1".to_vec(), Some(123_456)),
            ]),
            expire_ms: None,
        }];
        let encoded = encode_rdb(&entries, &[]);

        // Header + SELECTDB(2) + RESIZEDB(3) puts the first value type byte at 14.
        assert_eq!(encoded[14], RDB_TYPE_HASH_WITH_TTLS);
        assert_ne!(encoded[14], UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3);

        let (decoded, _) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
    }

    #[test]
    fn rdb_decodes_upstream_type21_stream_consumer_groups() {
        let mut payload = Vec::new();
        rdb_encode_length(&mut payload, 0); // listpacks_count
        rdb_encode_length(&mut payload, 0); // stream length
        rdb_encode_length(&mut payload, 42); // last_id.ms
        rdb_encode_length(&mut payload, 7); // last_id.seq
        rdb_encode_length(&mut payload, 42); // first_id.ms
        rdb_encode_length(&mut payload, 7); // first_id.seq
        rdb_encode_length(&mut payload, 0); // max_deleted_id.ms
        rdb_encode_length(&mut payload, 0); // max_deleted_id.seq
        rdb_encode_length(&mut payload, 1); // entries_added
        rdb_encode_length(&mut payload, 1); // groups_count

        rdb_encode_string(&mut payload, b"g");
        rdb_encode_length(&mut payload, 42); // group last_id.ms
        rdb_encode_length(&mut payload, 7); // group last_id.seq
        rdb_encode_length(&mut payload, 1); // entries_read
        rdb_encode_length(&mut payload, 1); // global PEL count
        rdb_encode_raw_stream_id(&mut payload, 42, 7);
        rdb_encode_millisecond_time(&mut payload, 1000);
        rdb_encode_length(&mut payload, 3); // delivery_count
        rdb_encode_length(&mut payload, 1); // consumers_count
        rdb_encode_string(&mut payload, b"alice");
        rdb_encode_millisecond_time(&mut payload, 1100); // seen_time
        rdb_encode_millisecond_time(&mut payload, 1200); // active_time
        rdb_encode_length(&mut payload, 1); // consumer PEL count
        rdb_encode_raw_stream_id(&mut payload, 42, 7);

        let encoded =
            encode_single_raw_rdb_entry(UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3, b"stream", &payload);
        let (decoded, _) = decode_rdb(&encoded).expect("decode type21 stream");
        // The loader yields a SKELETON; canonicalise expands it so this still
        // asserts the full decoded content -- entries, groups, consumers, PEL and
        // counters -- and only the variant stops being load-bearing.
        let decoded = canonicalise_rdb_entries(decoded);
        assert_eq!(
            decoded,
            vec![RdbEntry {
                db: 0,
                key: b"stream".to_vec(),
                value: RdbValue::Stream(
                    Vec::new(),
                    Some((42, 7)),
                    vec![RdbStreamConsumerGroup {
                        name: b"g".to_vec(),
                        last_delivered_id_ms: 42,
                        last_delivered_id_seq: 7,
                        entries_read: Some(1),
                        consumers: vec![RdbStreamConsumer {
                            name: b"alice".to_vec(),
                            seen_time_ms: 1100,
                            active_time_ms: Some(1200),
                        }],
                        pending: vec![RdbStreamPendingEntry {
                            entry_id_ms: 42,
                            entry_id_seq: 7,
                            consumer: b"alice".to_vec(),
                            deliveries: 3,
                            last_delivered_ms: 1000,
                        }],
                    }],
                    Some(RdbStreamMetadata {
                        upstream_type_byte: UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3,
                        upstream_payload: payload.clone(),
                    }),
                    Some(1),
                    None,
                ),
                expire_ms: None,
            }]
        );
    }

    #[test]
    fn rdb_stream_decode_rejects_missing_group_count() {
        let entries = vec![RdbEntry {
            db: 0,
            key: b"cg_stream".to_vec(),
            value: RdbValue::Stream(
                vec![(1000, 0, vec![(b"msg".to_vec(), b"hello".to_vec())])],
                Some((1000, 0)),
                Vec::new(),
                None,
                Some(1),
                None,
            ),
            expire_ms: None,
        }];
        let mut encoded = encode_rdb(&entries, &[]);
        // Remove the final consumer group length byte (single 0x00 for empty groups)
        // to simulate a truncated stream payload.
        encoded.pop();
        assert!(decode_rdb(&encoded).is_err());
    }

    #[test]
    fn rdb_round_trip_all_types_together() {
        // Entries sorted by key alphabetically (encode_rdb sorts within each db).
        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"hsh".to_vec(),
                value: RdbValue::Hash(vec![(b"f".to_vec(), b"v".to_vec())]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"lst".to_vec(),
                value: RdbValue::List(vec![b"a".to_vec(), b"b".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"st".to_vec(),
                value: RdbValue::Set(vec![b"x".to_vec(), b"y".to_vec()]),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"str".to_vec(),
                value: RdbValue::String(b"hello".to_vec()),
                expire_ms: None,
            },
            RdbEntry {
                db: 0,
                key: b"strm".to_vec(),
                value: RdbValue::Stream(
                    vec![(100, 0, vec![(b"k".to_vec(), b"v".to_vec())])],
                    Some((100, 0)),
                    Vec::new(),
                    None,
                    Some(1),
                    None,
                ),
                expire_ms: Some(1_000_000),
            },
            RdbEntry {
                db: 0,
                key: b"zst".to_vec(),
                value: RdbValue::SortedSet(vec![(b"m".to_vec(), 2.5)]),
                expire_ms: None,
            },
        ];
        let encoded = encode_rdb(&entries, &[("redis-ver", "7.2.0")]);
        let (decoded, aux) = decode_rdb(&encoded).expect("decode");
        assert_eq!(
            strip_stream_metadata(canonicalise_rdb_entries(decoded)),
            entries
        );
        assert_eq!(aux.get("redis-ver").map(String::as_str), Some("7.2.0"));
    }

    #[test]
    fn rdb_write_and_read_round_trip() {
        let dir = std::env::temp_dir().join("fr_persist_rdb_test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test.rdb");

        let entries = vec![
            RdbEntry {
                db: 0,
                key: b"key1".to_vec(),
                value: RdbValue::String(b"val1".to_vec()),
                expire_ms: None,
            },
            RdbEntry {
                db: 3,
                key: b"key2".to_vec(),
                value: RdbValue::List(vec![b"a".to_vec(), b"b".to_vec()]),
                expire_ms: Some(5_000_000),
            },
        ];

        super::write_rdb_file(&path, &entries, &[("redis-ver", "7.0.0")]).expect("write");
        let (loaded, aux) = super::read_rdb_file(&path).expect("read");
        // (frankenredis-qj6jn) The list comes back as its verbatim QUICKLIST_2 node blobs;
        // canonicalise to the element spelling, the same way the other round-trip tests in
        // this module already do for the encoding-shaped decode variants.
        assert_eq!(canonicalise_rdb_entries(loaded), entries);
        assert_eq!(aux.get("redis-ver").map(String::as_str), Some("7.0.0"));

        let _ = std::fs::remove_file(&path);
    }

    // ── Golden artifact tests ──────────────────────────────────────────
    // These freeze exact byte sequences to catch accidental format changes.

    mod golden {
        use super::*;

        /// Golden test: AOF SET command encoding must produce exact RESP bytes.
        #[test]
        fn golden_aof_set_command() {
            let record = AofRecord {
                argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
            };
            let encoded = encode_aof_stream(&[record]);
            let golden = b"*3\r\n$3\r\nSET\r\n$3\r\nkey\r\n$5\r\nvalue\r\n";
            assert_eq!(
                encoded,
                golden.as_slice(),
                "AOF SET command encoding changed"
            );
        }

        /// Golden test: AOF multi-command stream encoding.
        #[test]
        fn golden_aof_multi_command() {
            let records = vec![
                AofRecord {
                    argv: vec![b"SET".to_vec(), b"k".to_vec(), b"v".to_vec()],
                },
                AofRecord {
                    argv: vec![b"INCR".to_vec(), b"counter".to_vec()],
                },
            ];
            let encoded = encode_aof_stream(&records);
            let golden =
                b"*3\r\n$3\r\nSET\r\n$1\r\nk\r\n$1\r\nv\r\n*2\r\n$4\r\nINCR\r\n$7\r\ncounter\r\n";
            assert_eq!(
                encoded,
                golden.as_slice(),
                "AOF multi-command encoding changed"
            );
        }

        /// Golden test: RDB magic header must be exactly "REDIS" + version.
        #[test]
        fn golden_rdb_magic_header() {
            let encoded = encode_rdb(&[], &[]);
            assert!(
                encoded.starts_with(b"REDIS0011"),
                "RDB magic header must start with REDIS0011"
            );
        }

        /// Golden test: empty RDB must have magic + EOF + checksum.
        #[test]
        fn golden_rdb_empty() {
            let encoded = encode_rdb(&[], &[]);
            // REDIS0011 (9 bytes) + EOF opcode (1 byte) + CRC64 checksum (8 bytes)
            assert_eq!(encoded.len(), 18, "Empty RDB should be 18 bytes");
            assert_eq!(&encoded[..9], b"REDIS0011", "RDB header must be REDIS0011");
            assert_eq!(encoded[9], 0xFF, "RDB EOF opcode must be 0xFF");
        }

        /// Golden test: RDB with aux field must encode aux opcode correctly.
        #[test]
        fn golden_rdb_aux_field() {
            let encoded = encode_rdb(&[], &[("redis-ver", "7.0.0")]);
            // Header + AUX opcode (0xFA) + length-prefixed key + length-prefixed value
            assert!(
                encoded.starts_with(b"REDIS0011"),
                "RDB header must be REDIS0011"
            );
            // Aux opcode is 0xFA
            assert_eq!(encoded[9], 0xFA, "AUX opcode must be 0xFA");
        }

        /// Golden test: RDB string type encoding.
        #[test]
        fn golden_rdb_string_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"k".to_vec(),
                value: RdbValue::String(b"v".to_vec()),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            // After header, expect:
            // - SELECTDB opcode (0xFE)
            // - db number (0x00)
            // - RESIZEDB opcode (0xFB)
            // - entries count, expires count
            // - TYPE_STRING (0x00)
            // - key length + key
            // - value length + value
            // - EOF + checksum

            // Type 0 = string
            let pos = encoded.iter().position(|&b| b == 0x00).unwrap();
            assert!(
                pos < encoded.len() - 8,
                "String type opcode should appear before EOF"
            );
        }

        /// Golden test: RDB with expiry must include EXPIRETIME_MS opcode.
        #[test]
        fn golden_rdb_expiry_opcode() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"k".to_vec(),
                value: RdbValue::String(b"v".to_vec()),
                expire_ms: Some(1_000_000),
            }];
            let encoded = encode_rdb(&entries, &[]);

            // EXPIRETIME_MS opcode is 0xFC
            assert!(
                encoded.contains(&0xFC),
                "RDB with expiry must contain EXPIRETIME_MS opcode (0xFC)"
            );
        }

        /// Golden test: RDB SELECTDB opcode appears for non-zero db.
        #[test]
        fn golden_rdb_selectdb_opcode() {
            let entries = vec![RdbEntry {
                db: 3,
                key: b"k".to_vec(),
                value: RdbValue::String(b"v".to_vec()),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            // SELECTDB opcode is 0xFE
            assert!(
                encoded.contains(&0xFE),
                "RDB must contain SELECTDB opcode (0xFE)"
            );
        }

        #[test]
        fn golden_rdb_resizedb_counts_multiple_databases() {
            let entries = vec![
                RdbEntry {
                    db: 7,
                    key: b"c".to_vec(),
                    value: RdbValue::String(b"vc".to_vec()),
                    expire_ms: Some(7000),
                },
                RdbEntry {
                    db: 2,
                    key: b"a".to_vec(),
                    value: RdbValue::String(b"va".to_vec()),
                    expire_ms: None,
                },
                RdbEntry {
                    db: 9,
                    key: b"d".to_vec(),
                    value: RdbValue::String(b"vd".to_vec()),
                    expire_ms: None,
                },
                RdbEntry {
                    db: 2,
                    key: b"b".to_vec(),
                    value: RdbValue::String(b"vb".to_vec()),
                    expire_ms: Some(2000),
                },
            ];
            let encoded = encode_rdb(&entries, &[]);
            let headers: Vec<[u8; 5]> = encoded
                .windows(5)
                .filter(|window| {
                    window[0] == RDB_OPCODE_SELECTDB && window[2] == RDB_OPCODE_RESIZEDB
                })
                .map(|window| [window[0], window[1], window[2], window[3], window[4]])
                .collect();

            assert_eq!(
                headers,
                vec![
                    [RDB_OPCODE_SELECTDB, 2, RDB_OPCODE_RESIZEDB, 2, 1],
                    [RDB_OPCODE_SELECTDB, 7, RDB_OPCODE_RESIZEDB, 1, 1],
                    [RDB_OPCODE_SELECTDB, 9, RDB_OPCODE_RESIZEDB, 1, 0],
                ],
            );
        }

        /// Golden test: RDB list type encoding uses the upstream compact type byte.
        #[test]
        fn golden_rdb_list_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"mylist".to_vec(),
                value: RdbValue::List(vec![b"a".to_vec(), b"b".to_vec()]),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            assert_eq!(
                type_byte_for_key(&encoded, b"mylist"),
                Some(RDB_TYPE_LIST_QUICKLIST_2),
                "RDB list must use LIST_QUICKLIST_2 (0x12)"
            );
        }

        /// Golden test: RDB set type encoding uses the upstream compact type byte.
        #[test]
        fn golden_rdb_set_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"myset".to_vec(),
                value: RdbValue::Set(vec![b"x".to_vec()]),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            assert_eq!(
                type_byte_for_key(&encoded, b"myset"),
                Some(RDB_TYPE_SET_LISTPACK),
                "RDB non-integer set must use SET_LISTPACK (0x14)"
            );
        }

        /// Golden test: RDB hash type encoding uses the upstream compact type byte.
        #[test]
        fn golden_rdb_hash_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"myhash".to_vec(),
                value: RdbValue::Hash(vec![(b"f".to_vec(), b"v".to_vec())]),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            assert_eq!(
                type_byte_for_key(&encoded, b"myhash"),
                Some(RDB_TYPE_HASH_LISTPACK),
                "RDB hash must use HASH_LISTPACK (0x10)"
            );
        }

        /// Golden test: RDB sorted set type encoding uses the upstream compact type byte.
        #[test]
        fn golden_rdb_zset_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"myzset".to_vec(),
                value: RdbValue::SortedSet(vec![(b"member".to_vec(), 1.5)]),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            assert_eq!(
                type_byte_for_key(&encoded, b"myzset"),
                Some(RDB_TYPE_ZSET_LISTPACK),
                "RDB sorted set must use ZSET_LISTPACK (0x11)"
            );
        }

        /// Golden test: RDB stream type encoding uses correct type byte.
        #[test]
        fn golden_rdb_stream_type() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"mystream".to_vec(),
                value: RdbValue::Stream(vec![], None, Vec::new(), None, Some(0), None),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            // An empty stream without a watermark has no lossless type-21 form
            // (type 21 always carries a concrete last-id), so it takes fr's private
            // encoding -- under its own private tag, NOT 15, which is upstream's
            // RDB_TYPE_STREAM_LISTPACKS and must stay readable as such.
            assert_eq!(
                type_byte_for_key(&encoded, b"mystream"),
                Some(crate::RDB_TYPE_STREAM_PRIVATE),
                "fr's private stream encoding must not reuse upstream's tag 15"
            );
            let decoded = decode_rdb(&encoded).expect("private stream round-trips");
            assert_eq!(decoded.0.len(), 1);
        }

        /// Golden test: RDB EOF marker is always 0xFF.
        #[test]
        fn golden_rdb_eof_marker() {
            let entries = vec![RdbEntry {
                db: 0,
                key: b"k".to_vec(),
                value: RdbValue::String(b"v".to_vec()),
                expire_ms: None,
            }];
            let encoded = encode_rdb(&entries, &[]);

            // EOF is 9 bytes from end (1 EOF + 8 checksum)
            let eof_pos = encoded.len() - 9;
            assert_eq!(
                encoded[eof_pos], 0xFF,
                "RDB EOF marker must be 0xFF at position {}",
                eof_pos
            );
        }

        /// Golden test: RDB checksum is 8 bytes at the end.
        #[test]
        fn golden_rdb_checksum_length() {
            let encoded = encode_rdb(&[], &[]);

            // Last 8 bytes are the CRC64 checksum
            let checksum_bytes = &encoded[encoded.len() - 8..];
            assert_eq!(checksum_bytes.len(), 8, "RDB checksum must be 8 bytes");
        }
    }

    // ── Proptest fuzz tests ──────────────────────────────────────────

    mod fuzz {
        use super::*;
        use proptest::prelude::*;
        use proptest::string::string_regex;
        use std::collections::BTreeMap;

        fn byte_vec_strategy(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
            prop::collection::vec(any::<u8>(), 0..=max_len)
        }

        fn non_empty_byte_vec_strategy(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
            prop::collection::vec(any::<u8>(), 1..=max_len)
        }

        fn finite_score_strategy() -> impl Strategy<Value = f64> {
            prop_oneof![
                (-1_000_000_i32..=1_000_000_i32).prop_map(|value| f64::from(value) / 1000.0),
                Just(0.0),
                Just(-0.0),
            ]
        }

        fn aof_record_strategy() -> impl Strategy<Value = AofRecord> {
            prop::collection::vec(byte_vec_strategy(16), 1..=6).prop_map(|argv| AofRecord { argv })
        }

        fn stream_entry_strategy() -> impl Strategy<Value = crate::StreamEntry> {
            (
                0_u64..=10_000,
                0_u64..=64,
                prop::collection::vec(
                    (non_empty_byte_vec_strategy(8), byte_vec_strategy(16)),
                    0..=4,
                ),
            )
        }

        fn stream_pending_entry_strategy() -> impl Strategy<Value = RdbStreamPendingEntry> {
            (
                0_u64..=10_000,
                0_u64..=64,
                non_empty_byte_vec_strategy(8),
                0_u64..=32,
                0_u64..=10_000,
            )
                .prop_map(
                    |(entry_id_ms, entry_id_seq, consumer, deliveries, last_delivered_ms)| {
                        RdbStreamPendingEntry {
                            entry_id_ms,
                            entry_id_seq,
                            consumer,
                            deliveries,
                            last_delivered_ms,
                        }
                    },
                )
        }

        fn stream_consumer_group_strategy() -> impl Strategy<Value = RdbStreamConsumerGroup> {
            (
                non_empty_byte_vec_strategy(8),
                0_u64..=10_000,
                0_u64..=64,
                prop::collection::vec(stream_consumer_strategy(), 0..=3),
                prop::collection::vec(stream_pending_entry_strategy(), 0..=3),
            )
                .prop_map(
                    |(name, last_delivered_id_ms, last_delivered_id_seq, consumers, pending)| {
                        RdbStreamConsumerGroup {
                            name,
                            last_delivered_id_ms,
                            last_delivered_id_seq,
                            entries_read: None,
                            consumers,
                            pending,
                        }
                    },
                )
        }

        fn stream_consumer_strategy() -> impl Strategy<Value = RdbStreamConsumer> {
            (
                non_empty_byte_vec_strategy(8),
                0_u64..=10_000,
                prop::option::of(0_u64..=10_000),
            )
                .prop_map(|(name, seen_time_ms, active_time_ms)| RdbStreamConsumer {
                    name,
                    seen_time_ms,
                    active_time_ms,
                })
        }

        fn rdb_value_strategy() -> impl Strategy<Value = RdbValue> {
            prop_oneof![
                byte_vec_strategy(24).prop_map(RdbValue::String),
                prop::collection::vec(byte_vec_strategy(12), 0..=4).prop_map(RdbValue::List),
                prop::collection::vec(byte_vec_strategy(12), 0..=4).prop_map(RdbValue::Set),
                prop::collection::vec((byte_vec_strategy(8), byte_vec_strategy(12)), 0..=4,)
                    .prop_map(RdbValue::Hash),
                prop::collection::vec((byte_vec_strategy(8), finite_score_strategy()), 0..=4,)
                    .prop_map(RdbValue::SortedSet),
                (
                    prop::collection::vec(stream_entry_strategy(), 0..=3),
                    prop::option::of((0_u64..=10_000, 0_u64..=64)),
                    prop::collection::vec(stream_consumer_group_strategy(), 0..=2),
                )
                    .prop_map(|(entries, watermark, groups)| {
                        let entries_added = u64::try_from(entries.len()).unwrap_or(u64::MAX);
                        RdbValue::Stream(
                            entries,
                            watermark,
                            groups,
                            None,
                            Some(entries_added),
                            None,
                        )
                    }),
            ]
        }

        fn rdb_entry_strategy() -> impl Strategy<Value = Vec<RdbEntry>> {
            prop::collection::btree_map(
                (0_usize..=3, non_empty_byte_vec_strategy(8)),
                (rdb_value_strategy(), prop::option::of(0_u64..=1_000_000)),
                0..=8,
            )
            .prop_map(|entries| {
                entries
                    .into_iter()
                    .map(|((db, key), (value, expire_ms))| RdbEntry {
                        db,
                        key,
                        value,
                        expire_ms,
                    })
                    .collect()
            })
        }

        fn aux_fields_strategy() -> impl Strategy<Value = Vec<(String, String)>> {
            prop::collection::btree_map(
                string_regex("[a-z][a-z0-9_-]{0,7}").expect("valid aux key regex"),
                string_regex("[A-Za-z0-9._:-]{0,12}").expect("valid aux value regex"),
                0..=4,
            )
            .prop_map(|fields| fields.into_iter().collect())
        }

        fn normalize_entries_for_semantic_compare(mut entries: Vec<RdbEntry>) -> Vec<RdbEntry> {
            for entry in &mut entries {
                // (frankenredis-wuxai) An all-integer set is written as
                // RDB_TYPE_SET_INTSET and decodes back as the typed IntSet, so
                // the two sides of this comparison legitimately differ in
                // spelling. Canonicalise to sorted decimal members — the
                // comparison still tests every member, only the variant stops
                // being load-bearing.
                if let RdbValue::IntSet(values) = &entry.value {
                    entry.value =
                        RdbValue::Set(values.iter().copied().map(decimal_i64_bytes).collect());
                }
                // (frankenredis-aqkvk) Same reasoning for a listpack-encoded
                // hash, which now decodes as its blob: canonicalise back to
                // pairs so the comparison still tests every field and value and
                // only the variant stops being load-bearing.
                if matches!(&entry.value, RdbValue::HashListpack(_)) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (BlackThrush 2026-08-26) And for a stream, which the RDB FILE
                // loader now decodes to its SKELETON so the entries can be decoded
                // borrowed at the point of use. `canonicalise_rdb_value` expands it
                // to the owned `Stream` form, so this comparison still tests every
                // entry, group, PEL row and counter -- only the variant stops being
                // load-bearing, exactly as for the three above.
                if matches!(&entry.value, RdbValue::StreamSkeleton(_)) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (BlackThrush 2026-08-27) And for a zset written as
                // RDB_TYPE_ZSET_LISTPACK, which the loader now RETAINS as the
                // on-disk string so a save that follows can write those exact
                // bytes back. Canonicalising undoes the RDB string framing and
                // decodes the listpack, so every member and score is still
                // compared and only the variant stops being load-bearing.
                if matches!(&entry.value, RdbValue::ZsetListpackRetained { .. }) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (BlackThrush 2026-08-27) And for a set written as
                // RDB_TYPE_SET_LISTPACK, retained by the loader for the same reason.
                if matches!(&entry.value, RdbValue::SetListpackRetained { .. }) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (BlackThrush 2026-08-27) And for a hash written as
                // RDB_TYPE_HASH_LISTPACK, retained for the same reason.
                if matches!(&entry.value, RdbValue::HashListpackRetained { .. }) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (BlackThrush 2026-08-27) And for a list written as QUICKLIST_2,
                // retained for the same reason.
                if matches!(&entry.value, RdbValue::ListQuicklist2Retained { .. }) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                // (frankenredis-qj6jn) And for a list written as QUICKLIST_2, which now
                // decodes as its verbatim node blobs for the same reason: the store installs
                // them the way upstream does instead of rebuilding from elements.
                if matches!(&entry.value, RdbValue::ListQuicklist2Packed(_)) {
                    entry.value = super::canonicalise_rdb_value(&entry.value);
                }
                match &mut entry.value {
                    RdbValue::Set(members) => members.sort_unstable(),
                    RdbValue::Hash(fields) => fields.sort_unstable(),
                    RdbValue::SortedSet(members) => {
                        members.sort_unstable_by(|left, right| {
                            left.1
                                .partial_cmp(&right.1)
                                .unwrap_or(std::cmp::Ordering::Equal)
                                .then_with(|| left.0.cmp(&right.0))
                        });
                    }
                    // (frankenredis-wt4eo) Drop the transient lossless
                    // re-encode payload a decoded type-21 stream carries.
                    RdbValue::Stream(_, _, _, metadata, _, _) => *metadata = None,
                    _ => {}
                }
            }
            entries.sort_unstable_by(|left, right| {
                left.db
                    .cmp(&right.db)
                    .then_with(|| left.key.cmp(&right.key))
                    .then_with(|| left.expire_ms.cmp(&right.expire_ms))
            });
            entries
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(10_000))]

            #[test]
            fn decode_rdb_never_panics(data: Vec<u8>) {
                let _ = decode_rdb(&data);
            }

            #[test]
            fn decode_aof_stream_never_panics(data: Vec<u8>) {
                let _ = decode_aof_stream(&data);
            }

            #[test]
            fn decode_rdb_with_valid_header_never_panics(payload: Vec<u8>) {
                // Start with valid RDB magic + version, then random payload.
                let mut data = b"REDIS0011".to_vec();
                data.extend_from_slice(&payload);
                let _ = decode_rdb(&data);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn encode_decode_aof_stream_round_trips(records in prop::collection::vec(aof_record_strategy(), 0..=8)) {
                let encoded = encode_aof_stream(&records);
                let decoded = decode_aof_stream(&encoded).expect("generated AOF stream should decode");
                prop_assert_eq!(decoded, records);
            }

            // (frankenredis-cc aofreclen) The alloc-free length MUST exactly equal
            // the materialized-and-encoded length it replaces on the propagation path.
            #[test]
            fn aof_record_encoded_resp_len_matches_to_bytes(record in aof_record_strategy()) {
                prop_assert_eq!(record.encoded_resp_len(), record.to_resp_frame().to_bytes().len());
            }

            // (frankenredis-cc aoftail) The back-walking tail encoder MUST be
            // byte-for-byte identical to encoding the whole stream and taking the
            // last `tail_bytes`.
            #[test]
            fn encode_aof_stream_tail_matches_full_slice(
                records in prop::collection::vec(aof_record_strategy(), 0..=8),
                tail_frac in 0_usize..=130,
            ) {
                let full = encode_aof_stream(&records);
                // Probe boundary AND mid-record tail lengths, plus past-the-start.
                let tail_bytes = (full.len().saturating_add(2)).saturating_mul(tail_frac) / 128;
                let start = full.len().saturating_sub(tail_bytes);
                let expected = &full[start..];
                let tail = encode_aof_stream_tail_bytes(&records, tail_bytes);
                prop_assert_eq!(tail.as_slice(), expected);
            }

            // (frankenredis-cc aofdec) The move-not-clone owned constructor MUST
            // produce the identical record to the borrow-and-clone one.
            #[test]
            fn aof_record_from_resp_frame_owned_matches_borrowed(record in aof_record_strategy()) {
                let frame = record.to_resp_frame();
                let borrowed = AofRecord::from_resp_frame(&frame).unwrap();
                let owned = AofRecord::from_resp_frame_owned(frame).unwrap();
                prop_assert_eq!(owned, borrowed);
            }

            #[test]
            fn encode_decode_rdb_round_trips(
                entries in rdb_entry_strategy(),
                aux_fields in aux_fields_strategy(),
            ) {
                let aux_refs: Vec<(&str, &str)> = aux_fields
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str()))
                    .collect();
                let encoded = encode_rdb(&entries, &aux_refs);
                let (decoded_entries, decoded_aux) =
                    decode_rdb(&encoded).expect("generated RDB payload should decode");
                let expected_aux: BTreeMap<String, String> = aux_fields.into_iter().collect();
                prop_assert_eq!(
                    normalize_entries_for_semantic_compare(decoded_entries),
                    normalize_entries_for_semantic_compare(entries),
                );
                prop_assert_eq!(decoded_aux, expected_aux);
            }
        }

        // ── LZF encoder fuzz (br-frankenredis-xmr8 follow-up) ──────────
        //
        // Property-based coverage of the LZF compressor — the round-trip
        // identity, never-panic on arbitrary input, and budget-rejection
        // contract. Compression itself is generative (subject to the
        // input's compressibility and the budget), so the strategy
        // mixes pure-random byte vectors (low compressibility) with
        // repetition-heavy mosaics (high compressibility) so both code
        // paths in the encoder (literal-only and backref) are exercised.

        fn lzf_input_strategy(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
            // Three flavors:
            //   1. Random bytes
            //   2. Repeated byte (always compresses well)
            //   3. Tile of small random pattern (also compresses well)
            prop_oneof![
                prop::collection::vec(any::<u8>(), 0..=max_len),
                (any::<u8>(), 0..=max_len).prop_map(|(b, len)| vec![b; len]),
                (
                    prop::collection::vec(any::<u8>(), 1..=8),
                    1..=(max_len.max(1) / 4 + 1),
                )
                    .prop_map(|(pattern, reps)| {
                        let mut out = Vec::with_capacity(pattern.len() * reps);
                        for _ in 0..reps {
                            out.extend_from_slice(&pattern);
                        }
                        out
                    }),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(1024))]

            /// LZF compress never panics on arbitrary input + budget combinations.
            #[test]
            fn lzf_compress_never_panics(
                input in lzf_input_strategy(2048),
                budget in 0usize..=8192,
            ) {
                let _ = lzf_compress(&input, budget);
            }

            /// Round-trip identity: when lzf_compress succeeds, lzf_decompress
            /// must reconstruct the original input byte-for-byte.
            #[test]
            fn lzf_compress_decompress_round_trips(
                input in lzf_input_strategy(4096),
            ) {
                // Use a generous budget so the encoder doesn't spuriously
                // reject; we're stressing the round-trip, not the budget.
                let budget = input.len() * 2 + 64;
                if let Some(compressed) = lzf_compress(&input, budget) {
                    let restored = lzf_decompress(&compressed, input.len());
                    prop_assert!(
                        restored.is_some(),
                        "round-trip decode failed for input.len()={}, compressed.len()={}",
                        input.len(),
                        compressed.len(),
                    );
                    prop_assert_eq!(restored.unwrap(), input.clone());
                }
            }

            /// Budget contract: when lzf_compress returns Some, the output
            /// length is strictly within the caller's budget.
            #[test]
            fn lzf_compress_respects_budget(
                input in lzf_input_strategy(2048),
                budget in 1usize..=4096,
            ) {
                if let Some(compressed) = lzf_compress(&input, budget) {
                    prop_assert!(
                        compressed.len() <= budget,
                        "encoder returned Some({}) but exceeded budget {}",
                        compressed.len(),
                        budget,
                    );
                }
            }

            /// rdb_encode_string + rdb_decode_string round-trips for any
            /// byte vector, regardless of whether the LZF heuristic chose
            /// the compressed or raw form. This is the production
            /// invariant that matters: encoders and decoders agree.
            #[test]
            fn rdb_encode_decode_string_round_trips(
                input in lzf_input_strategy(8192),
            ) {
                let mut buf = Vec::new();
                rdb_encode_string(&mut buf, &input);
                let (decoded, consumed) = rdb_decode_string(&buf)
                    .expect("rdb_decode_string must succeed on rdb_encode_string output");
                prop_assert_eq!(decoded, input.clone(), "round-trip drift");
                prop_assert_eq!(consumed, buf.len(), "decoder must consume exactly the encoded bytes");
            }
        }
    }

    mod metamorphic {
        use super::*;
        use proptest::prelude::*;
        use proptest::string::string_regex;

        fn byte_vec_strategy(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
            prop::collection::vec(any::<u8>(), 0..=max_len)
        }

        fn non_empty_byte_vec_strategy(max_len: usize) -> impl Strategy<Value = Vec<u8>> {
            prop::collection::vec(any::<u8>(), 1..=max_len)
        }

        fn finite_score_strategy() -> impl Strategy<Value = f64> {
            prop_oneof![
                (-1_000_000_i32..=1_000_000_i32).prop_map(|value| f64::from(value) / 1000.0),
                Just(0.0),
            ]
        }

        fn aof_record_strategy() -> impl Strategy<Value = AofRecord> {
            prop::collection::vec(byte_vec_strategy(16), 1..=6).prop_map(|argv| AofRecord { argv })
        }

        fn stream_entry_strategy() -> impl Strategy<Value = crate::StreamEntry> {
            (
                0_u64..=10_000,
                0_u64..=64,
                prop::collection::vec(
                    (non_empty_byte_vec_strategy(8), byte_vec_strategy(16)),
                    0..=4,
                ),
            )
        }

        fn stream_pending_entry_strategy() -> impl Strategy<Value = RdbStreamPendingEntry> {
            (
                0_u64..=10_000,
                0_u64..=64,
                non_empty_byte_vec_strategy(8),
                0_u64..=32,
                0_u64..=10_000,
            )
                .prop_map(
                    |(entry_id_ms, entry_id_seq, consumer, deliveries, last_delivered_ms)| {
                        RdbStreamPendingEntry {
                            entry_id_ms,
                            entry_id_seq,
                            consumer,
                            deliveries,
                            last_delivered_ms,
                        }
                    },
                )
        }

        fn stream_consumer_group_strategy() -> impl Strategy<Value = RdbStreamConsumerGroup> {
            (
                non_empty_byte_vec_strategy(8),
                0_u64..=10_000,
                0_u64..=64,
                prop::collection::vec(stream_consumer_strategy(), 0..=3),
                prop::collection::vec(stream_pending_entry_strategy(), 0..=3),
            )
                .prop_map(
                    |(name, last_delivered_id_ms, last_delivered_id_seq, consumers, pending)| {
                        RdbStreamConsumerGroup {
                            name,
                            last_delivered_id_ms,
                            last_delivered_id_seq,
                            entries_read: None,
                            consumers,
                            pending,
                        }
                    },
                )
        }

        fn stream_consumer_strategy() -> impl Strategy<Value = RdbStreamConsumer> {
            (
                non_empty_byte_vec_strategy(8),
                0_u64..=10_000,
                prop::option::of(0_u64..=10_000),
            )
                .prop_map(|(name, seen_time_ms, active_time_ms)| RdbStreamConsumer {
                    name,
                    seen_time_ms,
                    active_time_ms,
                })
        }

        fn rdb_value_strategy() -> impl Strategy<Value = RdbValue> {
            prop_oneof![
                byte_vec_strategy(24).prop_map(RdbValue::String),
                prop::collection::vec(byte_vec_strategy(12), 0..=4).prop_map(RdbValue::List),
                prop::collection::vec(byte_vec_strategy(12), 0..=4).prop_map(RdbValue::Set),
                prop::collection::vec((byte_vec_strategy(8), byte_vec_strategy(12)), 0..=4,)
                    .prop_map(RdbValue::Hash),
                prop::collection::vec((byte_vec_strategy(8), finite_score_strategy()), 0..=4,)
                    .prop_map(RdbValue::SortedSet),
                (
                    prop::collection::vec(stream_entry_strategy(), 0..=3),
                    prop::option::of((0_u64..=10_000, 0_u64..=64)),
                    prop::collection::vec(stream_consumer_group_strategy(), 0..=2),
                )
                    .prop_map(|(entries, watermark, groups)| {
                        let entries_added = u64::try_from(entries.len()).unwrap_or(u64::MAX);
                        RdbValue::Stream(
                            entries,
                            watermark,
                            groups,
                            None,
                            Some(entries_added),
                            None,
                        )
                    }),
            ]
        }

        fn rdb_entry_strategy() -> impl Strategy<Value = Vec<RdbEntry>> {
            prop::collection::btree_map(
                (0_usize..=3, non_empty_byte_vec_strategy(8)),
                (rdb_value_strategy(), prop::option::of(0_u64..=1_000_000)),
                0..=8,
            )
            .prop_map(|entries| {
                entries
                    .into_iter()
                    .map(|((db, key), (value, expire_ms))| RdbEntry {
                        db,
                        key,
                        value,
                        expire_ms,
                    })
                    .collect()
            })
        }

        fn aux_fields_strategy() -> impl Strategy<Value = Vec<(String, String)>> {
            prop::collection::btree_map(
                string_regex("[a-z][a-z0-9_-]{0,7}").expect("valid aux key regex"),
                string_regex("[A-Za-z0-9._:-]{0,12}").expect("valid aux value regex"),
                0..=4,
            )
            .prop_map(|fields| fields.into_iter().collect())
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            /// MR: Encoding determinism - encoding the same data twice produces identical bytes.
            #[test]
            fn mr_aof_encoding_determinism(records in prop::collection::vec(aof_record_strategy(), 0..=8)) {
                let encoded1 = encode_aof_stream(&records);
                let encoded2 = encode_aof_stream(&records);
                prop_assert_eq!(encoded1, encoded2, "AOF encoding must be deterministic");
            }

            /// MR: Encoding determinism - encoding the same RDB twice produces identical bytes.
            #[test]
            fn mr_rdb_encoding_determinism(
                entries in rdb_entry_strategy(),
                aux_fields in aux_fields_strategy(),
            ) {
                let aux_refs: Vec<(&str, &str)> = aux_fields
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let encoded1 = encode_rdb(&entries, &aux_refs);
                let encoded2 = encode_rdb(&entries, &aux_refs);
                prop_assert_eq!(encoded1, encoded2, "RDB encoding must be deterministic");
            }

            /// MR: AOF concatenation equivalence - encode(a ++ b) == encode(a) ++ encode(b).
            #[test]
            fn mr_aof_concatenation_equivalence(
                records_a in prop::collection::vec(aof_record_strategy(), 0..=4),
                records_b in prop::collection::vec(aof_record_strategy(), 0..=4),
            ) {
                let mut combined = records_a.clone();
                combined.extend(records_b.clone());

                let encoded_combined = encode_aof_stream(&combined);
                let mut encoded_separate = encode_aof_stream(&records_a);
                encoded_separate.extend(encode_aof_stream(&records_b));

                prop_assert_eq!(
                    encoded_combined, encoded_separate,
                    "AOF: encode(a ++ b) must equal encode(a) ++ encode(b)"
                );
            }

            /// MR: RDB entry order invariance - shuffling entries produces same encoded output.
            /// encode_rdb internally sorts by (db, key), so input order shouldn't matter.
            #[test]
            fn mr_rdb_entry_order_invariance(
                entries in rdb_entry_strategy(),
                seed in any::<u64>(),
            ) {
                use std::collections::hash_map::DefaultHasher;
                use std::hash::{Hash, Hasher};

                if entries.len() < 2 {
                    return Ok(());
                }

                let encoded_original = encode_rdb(&entries, &[]);

                // Shuffle entries using deterministic permutation based on seed
                let mut shuffled = entries.clone();
                shuffled.sort_by(|a, b| {
                    let mut ha = DefaultHasher::new();
                    let mut hb = DefaultHasher::new();
                    seed.hash(&mut ha);
                    a.key.hash(&mut ha);
                    seed.hash(&mut hb);
                    b.key.hash(&mut hb);
                    ha.finish().cmp(&hb.finish())
                });

                let encoded_shuffled = encode_rdb(&shuffled, &[]);
                prop_assert_eq!(
                    encoded_original, encoded_shuffled,
                    "RDB encoding must be independent of input entry order"
                );
            }

            /// MR: RDB checksum consistency - checksum stored in encoded data matches computed.
            #[test]
            fn mr_rdb_checksum_consistency(
                entries in rdb_entry_strategy(),
                aux_fields in aux_fields_strategy(),
            ) {
                let aux_refs: Vec<(&str, &str)> = aux_fields
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let encoded = encode_rdb(&entries, &aux_refs);

                // Checksum is last 8 bytes
                let stored_checksum = u64::from_le_bytes(
                    encoded[encoded.len() - 8..].try_into().unwrap()
                );
                // Compute checksum over everything except the checksum itself
                let computed_checksum = crc64_redis(&encoded[..encoded.len() - 8]);

                prop_assert_eq!(
                    stored_checksum, computed_checksum,
                    "RDB stored checksum must match computed checksum"
                );
            }

            /// MR: AOF subset preservation - decoding a prefix of encoded records yields that prefix.
            #[test]
            fn mr_aof_subset_preservation(
                records in prop::collection::vec(aof_record_strategy(), 1..=8),
                prefix_len in 1_usize..=8,
            ) {
                let actual_prefix_len = prefix_len.min(records.len());
                let prefix_records: Vec<AofRecord> = records[..actual_prefix_len].to_vec();

                let encoded_prefix = encode_aof_stream(&prefix_records);
                let decoded = decode_aof_stream(&encoded_prefix).expect("prefix should decode");

                prop_assert_eq!(decoded, prefix_records, "AOF prefix decode must match prefix");
            }

            /// MR: RDB aux field independence - aux fields don't affect entry encoding.
            #[test]
            fn mr_rdb_aux_independence(
                entries in rdb_entry_strategy(),
                aux1 in aux_fields_strategy(),
                aux2 in aux_fields_strategy(),
            ) {
                let aux1_refs: Vec<(&str, &str)> = aux1
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let aux2_refs: Vec<(&str, &str)> = aux2
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();

                let (decoded1, _) = decode_rdb(&encode_rdb(&entries, &aux1_refs))
                    .expect("should decode");
                let (decoded2, _) = decode_rdb(&encode_rdb(&entries, &aux2_refs))
                    .expect("should decode");

                prop_assert_eq!(
                    decoded1, decoded2,
                    "RDB entries must be independent of aux fields"
                );
            }

            /// MR: Empty input identity - encoding empty produces minimal valid output.
            #[test]
            fn mr_empty_aof_identity(_dummy in Just(())) {
                let encoded = encode_aof_stream(&[]);
                prop_assert!(encoded.is_empty(), "Empty AOF should encode to empty bytes");
                let decoded = decode_aof_stream(&encoded).expect("empty should decode");
                prop_assert!(decoded.is_empty(), "Empty AOF should decode to empty");
            }

            /// MR: Single record isolation - single record encodes/decodes independently.
            #[test]
            fn mr_aof_single_record_isolation(record in aof_record_strategy()) {
                let encoded = encode_aof_stream(std::slice::from_ref(&record));
                let decoded = decode_aof_stream(&encoded).expect("single record should decode");
                prop_assert_eq!(decoded.len(), 1);
                prop_assert_eq!(&decoded[0], &record);
            }
        }

        #[test]
        fn rdb_sidecar_roundtrip_does_not_authorize_primary_replacement() {
            let dir = super::fec_mitigation_test_dir("rdb-sidecar-roundtrip");
            let rdb_path = dir.join("test_snapshot.rdb");

            let entries = vec![
                crate::RdbEntry {
                    db: 0,
                    key: b"hello".to_vec(),
                    value: crate::RdbValue::String(b"world".to_vec()),
                    expire_ms: None,
                },
                crate::RdbEntry {
                    db: 0,
                    key: b"counter".to_vec(),
                    value: crate::RdbValue::String(b"100".to_vec()),
                    expire_ms: Some(1_700_000_000_000),
                },
            ];
            let aux = [("redis-ver", "7.2.4")];
            let encoded = crate::encode_rdb(&entries, &aux);

            // 1. Write RDB with sidecar.
            let now_ms = 1_700_000_000_000_u64;
            crate::write_rdb_bytes_with_sidecar(&rdb_path, &encoded, now_ms)
                .expect("write with sidecar");

            let (env_path, sym_path) = fr_fec::sidecar_paths(&rdb_path);
            assert!(env_path.exists(), "envelope must exist");
            assert!(sym_path.exists(), "symbols must exist");

            // 2. Read back clean snapshot.
            let (read_entries, read_aux) = crate::read_rdb_file(&rdb_path).expect("read clean RDB");
            assert_eq!(read_entries.len(), 2);
            assert_eq!(read_aux.get("redis-ver"), Some(&"7.2.4".to_string()));

            // 3. Corrupt bytes in the RDB file (simulating disk bit-rot / torn write).
            let mut corrupted = std::fs::read(&rdb_path).expect("read before corrupt");
            assert!(corrupted.len() > 20);
            corrupted[15] ^= 0xff;
            corrupted[16] ^= 0xaa;
            std::fs::write(&rdb_path, &corrupted).expect("write corrupted");

            // Without sidecar, decode_rdb(&corrupted) would fail checksum or opcode:
            assert!(
                crate::decode_rdb(&corrupted).is_err(),
                "corrupted data must fail bare decode"
            );

            // 4. A valid sidecar cannot establish which primary generation was
            // damaged. Startup must fail without replacing or relabeling it.
            assert_eq!(
                crate::read_rdb_file(&rdb_path).expect_err("reject corrupted RDB"),
                PersistError::InvalidFrame
            );
            assert_eq!(std::fs::read(&rdb_path).expect("read primary"), corrupted);
            assert!(!fr_fec::corrupt_backup_path(&rdb_path).exists());

            // Explicit decoding still provides the sidecar's own payload and
            // proof for operator inspection, without modifying the primary.
            let (env, symbols) = fr_fec::read_sidecar(&rdb_path).expect("read sidecar");
            let (source, proof) =
                fr_fec::decode_artifact(&env, &symbols, "explicit recovery drill", now_ms)
                    .expect("decode retained sidecar");
            assert_eq!(source, encoded);
            assert_eq!(proof.proof_hash, env.source_hash);
            let (recovered_entries, recovered_aux) =
                crate::decode_rdb(&source).expect("decode recovered payload");
            assert_eq!(recovered_entries.len(), 2);
            let keys: std::collections::HashSet<Vec<u8>> =
                recovered_entries.iter().map(|e| e.key.clone()).collect();
            assert!(keys.contains(b"hello".as_slice()));
            assert!(keys.contains(b"counter".as_slice()));
            assert_eq!(recovered_aux.get("redis-ver"), Some(&"7.2.4".to_string()));

            assert_eq!(env.scrub.status, "ok");
            assert!(env.decode_proofs.is_empty());
            assert_eq!(std::fs::read(&rdb_path).expect("read primary"), corrupted);
        }

        #[test]
        fn aof_sidecars_do_not_authorize_manifest_or_base_replacement() {
            let dir = super::fec_mitigation_test_dir("aof-sidecar-roundtrip");
            let manifest_path = dir.join("appendonly.aof.manifest");

            let base_entries = vec![crate::RdbEntry {
                db: 0,
                key: b"aof_base_key".to_vec(),
                value: crate::RdbValue::String(b"aof_base_val".to_vec()),
                expire_ms: None,
            }];
            let aux = [("redis-ver", "7.2.4")];
            let base_rdb = crate::encode_rdb(&base_entries, &aux);
            let incr = vec![crate::AofRecord {
                argv: vec![b"SET".to_vec(), b"aof_incr_key".to_vec(), b"v".to_vec()],
            }];

            let now_ms = 1_700_000_000_000_u64;
            crate::write_aof_manifest_dir_with_sidecar(
                &dir,
                "appendonly.aof",
                1,
                crate::AofBase::Rdb(&base_rdb),
                &incr,
                now_ms,
            )
            .expect("write aof manifest dir with sidecars");

            let (manifest_env, manifest_sym) = fr_fec::sidecar_paths(&manifest_path);
            let (base_env, base_sym) = fr_fec::sidecar_paths(dir.join("appendonly.aof.1.base.rdb"));
            assert!(manifest_env.exists(), "manifest envelope must exist");
            assert!(manifest_sym.exists(), "manifest symbols must exist");
            assert!(base_env.exists(), "base rdb envelope must exist");
            assert!(base_sym.exists(), "base rdb symbols must exist");

            // 1. Read clean AOF directory.
            let loaded = crate::read_aof_manifest_dir(&manifest_path).expect("read clean AOF");
            assert_eq!(loaded.base_rdb_entries.len(), 1);
            assert_eq!(loaded.base_rdb_entries[0].key, b"aof_base_key");
            assert_eq!(loaded.records.len(), 1);

            // 2. Corrupt manifest on disk.
            let orig_manifest_bytes = std::fs::read(&manifest_path).expect("read manifest");
            let mut manifest_bytes = orig_manifest_bytes.clone();
            assert!(manifest_bytes.len() > 5);
            manifest_bytes[0] ^= 0xff;
            manifest_bytes[1] ^= 0xee;
            std::fs::write(&manifest_path, &manifest_bytes).expect("write corrupted manifest");

            // A damaged manifest must not be replaced by a sidecar that may
            // still point at the preceding generation's base and incremental.
            assert!(crate::read_aof_manifest_dir(&manifest_path).is_err());
            assert_eq!(
                std::fs::read(&manifest_path).expect("read manifest"),
                manifest_bytes
            );
            assert!(!fr_fec::corrupt_backup_path(&manifest_path).exists());
            let m_env = fr_fec::envelope_from_json(
                &std::fs::read_to_string(&manifest_env).expect("read manifest env"),
            )
            .expect("parse manifest env");
            assert_eq!(m_env.scrub.status, "ok");
            assert!(m_env.decode_proofs.is_empty());

            // 2b. An independently committed, valid manifest is authoritative
            // even when its older sidecar describes a different replay set.
            let current_manifest = b"file appendonly.aof.1.incr.aof seq 1 type i\n".to_vec();
            std::fs::write(&manifest_path, &current_manifest).expect("write current manifest");
            let loaded_current =
                crate::read_aof_manifest_dir(&manifest_path).expect("load current manifest");
            assert!(loaded_current.base_rdb_entries.is_empty());
            assert_eq!(loaded_current.records, incr);
            assert_eq!(
                std::fs::read(&manifest_path).expect("read current manifest"),
                current_manifest
            );

            // 3. Corrupt base RDB on disk.
            std::fs::write(&manifest_path, &orig_manifest_bytes).expect("restore fixture manifest");
            let base_path = dir.join("appendonly.aof.1.base.rdb");
            let mut base_bytes = std::fs::read(&base_path).expect("read base rdb");
            assert!(base_bytes.len() > 10);
            base_bytes[5] ^= 0xff;
            base_bytes[6] ^= 0xdd;
            std::fs::write(&base_path, &base_bytes).expect("write corrupted base rdb");

            assert!(crate::read_aof_manifest_dir(&manifest_path).is_err());
            assert_eq!(
                std::fs::read(&base_path).expect("read base RDB"),
                base_bytes
            );
            assert!(!fr_fec::corrupt_backup_path(&base_path).exists());
            let b_env = fr_fec::envelope_from_json(
                &std::fs::read_to_string(&base_env).expect("read base env"),
            )
            .expect("parse base env");
            assert_eq!(b_env.scrub.status, "ok");
            assert!(b_env.decode_proofs.is_empty());
        }

        #[test]
        fn crc64_hasher_matches_one_shot_across_arbitrary_chunks() {
            let payload: Vec<u8> = (0..8192_u32)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xff) as u8)
                .collect();
            let expected = crate::crc64_redis(&payload);
            for chunk_size in [1usize, 3, 7, 15, 16, 17, 63, 257, 1024] {
                let mut hasher = crate::Crc64Hasher::new();
                for chunk in payload.chunks(chunk_size) {
                    hasher.update(chunk);
                }
                assert_eq!(hasher.finalize(), expected, "chunk_size={chunk_size}");
            }
        }

        #[test]
        fn bounded_staged_file_faults_preserve_last_good_and_clean_temp_files() {
            let dir = std::env::temp_dir().join(format!(
                "fr_persist_bounded_staged_faults_{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let target = dir.join("dump.rdb");
            let baseline = b"REDIS0011baseline-good-snapshot".to_vec();
            std::fs::write(&target, &baseline).expect("write baseline");

            let count_snap_temps = || -> usize {
                std::fs::read_dir(&dir)
                    .expect("read dir")
                    .filter_map(|e| e.ok())
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with(".frankenredis-snap-"))
                    })
                    .count()
            };

            // 1. Write fault mid-stream
            {
                let mut staged = crate::BoundedStagedFile::create(
                    &target,
                    crate::SnapshotFault::FailWriteAfterBytes(8),
                )
                .expect("create staged");
                assert!(staged.write_chunk(b"12345678").is_ok());
                assert!(matches!(
                    staged.write_chunk(b"9"),
                    Err(crate::SnapshotError::Io(_))
                ));
            }
            assert_eq!(std::fs::read(&target).expect("read target"), baseline);
            assert_eq!(count_snap_temps(), 0);

            // 2. Sync fault
            {
                let mut staged =
                    crate::BoundedStagedFile::create(&target, crate::SnapshotFault::FailSync)
                        .expect("create staged");
                staged.write_chunk(b"new-unsynced").expect("write chunk");
                let err = staged
                    .finalize_and_publish(&target, false, 100, || Ok(()))
                    .expect_err("sync fault must fail");
                assert!(matches!(err, crate::SnapshotError::SyncFailed(_)));
                assert!(!staged.sync_completed());
                assert!(!staged.published());
            }
            assert_eq!(std::fs::read(&target).expect("read target"), baseline);
            assert_eq!(count_snap_temps(), 0);

            // 3. Publish fault
            {
                let mut staged =
                    crate::BoundedStagedFile::create(&target, crate::SnapshotFault::FailPublish)
                        .expect("create staged");
                staged.write_chunk(b"new-unpublished").expect("write chunk");
                let err = staged
                    .finalize_and_publish(&target, false, 100, || Ok(()))
                    .expect_err("publish fault must fail");
                assert!(matches!(err, crate::SnapshotError::PublishFailed(_)));
                assert!(staged.sync_completed());
                assert!(!staged.published());
            }
            assert_eq!(std::fs::read(&target).expect("read target"), baseline);
            assert_eq!(count_snap_temps(), 0);

            // 4. Cancellation right before publish
            {
                let mut staged =
                    crate::BoundedStagedFile::create(&target, crate::SnapshotFault::None)
                        .expect("create staged");
                staged
                    .write_chunk(b"cancelled-payload")
                    .expect("write chunk");
                let err = staged
                    .finalize_and_publish(&target, false, 100, || {
                        Err(crate::SnapshotError::Cancelled)
                    })
                    .expect_err("cancel must abort publish");
                assert_eq!(err, crate::SnapshotError::Cancelled);
            }
            assert_eq!(std::fs::read(&target).expect("read target"), baseline);
            assert_eq!(count_snap_temps(), 0);

            // 5. Healthy publication succeeds cleanly and replaces target
            {
                let mut staged =
                    crate::BoundedStagedFile::create(&target, crate::SnapshotFault::None)
                        .expect("create staged");
                staged.write_chunk(b"healthy-v2").expect("write chunk");
                staged
                    .finalize_and_publish(&target, false, 200, || Ok(()))
                    .expect("healthy publish");
                assert!(staged.sync_completed());
                assert!(staged.published());
            }
            assert_eq!(std::fs::read(&target).expect("read target"), b"healthy-v2");
            assert_eq!(count_snap_temps(), 0);
        }
    }
}
