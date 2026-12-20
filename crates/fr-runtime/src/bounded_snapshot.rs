//! Portable fork-free bounded snapshot engine (`#![forbid(unsafe_code)]`).
//!
//! Captures an exact immutable logical cut of `Store` under an explicit memory
//! budget, then streams the cut to a staged temporary file in bounded I/O and
//! entry slices across event-loop turns with incremental CRC-64 and SHA-256
//! hashing, cooperative cancellation, fault injection, and atomic publication.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use fr_eventloop::CancellationToken;
use fr_persist::{
    BoundedStagedFile, CompactRdbThresholds, RdbEntryRef, RdbHashPairRef, RdbHashWithTtlFieldRef,
    RdbStreamConsumerGroup, RdbStreamEncoder, RdbStreamValue, RdbValueRef, SnapshotBudget,
    SnapshotError, SnapshotFault, SnapshotResourceAccounting, StreamEntry,
    UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3, encode_aof_argv_into,
    encode_stream_listpacks3_blob_from_iter, rdb_string_is_lzf_framed,
};
use fr_store::{IntSetSlice, Store, Value};

use crate::{BackgroundAofRewrite, live_compact_thresholds, quicklist2_body_is_lzf_framed};

/// Compile-time flag indicating whether the Unix `libc::fork()` persistence route
/// was compiled into this binary.
pub const HOST_FORK_COMPILED: bool = cfg!(all(unix, feature = "host-fork"));

const AOF_REWRITE_ITEMS_PER_CMD: usize = 64;

/// Selectable persistence snapshot execution strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotStrategy {
    /// Traditional Unix copy-on-write child process (`libc::fork()`).
    /// Isolated behind the `host-fork` Cargo feature on Unix hosts.
    HostFork,
    /// Portable fork-free bounded immutable cut with explicit memory/I/O
    /// budgets, incremental streaming encoding, cooperative cancellation, and
    /// deterministic temporary resource accounting.
    BoundedView,
}

impl SnapshotStrategy {
    /// Default strategy for the active compile-time feature set and platform.
    #[must_use]
    pub const fn platform_default() -> Self {
        if HOST_FORK_COMPILED {
            Self::HostFork
        } else {
            Self::BoundedView
        }
    }

    #[must_use]
    pub const fn is_supported(self) -> bool {
        match self {
            Self::HostFork => HOST_FORK_COMPILED,
            Self::BoundedView => true,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HostFork => "host-fork",
            Self::BoundedView => "bounded-view",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "host-fork" | "fork" => Some(Self::HostFork),
            "bounded-view" | "bounded" | "portable" => Some(Self::BoundedView),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundedSnapshotKind {
    Rdb,
    Aof,
}

#[derive(Debug, Clone)]
struct CutStreamMeta {
    watermark: Option<(u64, u64)>,
    entries_added: u64,
    max_deleted: Option<(u64, u64)>,
    groups: Vec<RdbStreamConsumerGroup>,
    groups_match_skeleton: bool,
}

#[derive(Debug, Clone)]
struct SnapshotCutEntry {
    db: usize,
    logical_key: Vec<u8>,
    value: Value,
    expire_ms: Option<u64>,
    hash_is_hashtable: bool,
    set_is_hashtable: bool,
    hash_field_ttls: Vec<(Vec<u8>, u64)>,
    stream_meta: Option<CutStreamMeta>,
    estimated_bytes: usize,
}

struct CapturedCut {
    entries: VecDeque<SnapshotCutEntry>,
    functions: Vec<Vec<u8>>,
    db_headers: BTreeMap<usize, (usize, usize)>,
    thresholds: CompactRdbThresholds,
    list_max_listpack_size: i64,
    rdb_compression: bool,
    rdb_checksum: bool,
    accounting: SnapshotResourceAccounting,
}

pub(crate) enum BoundedSnapshotTarget {
    Rdb {
        path: PathBuf,
        with_sidecar: bool,
        snapshot_dirty: u64,
    },
    Aof {
        rewrite: BackgroundAofRewrite,
        was_initial_rewrite: bool,
    },
}

enum BoundedEncoder {
    Rdb {
        encoder: RdbStreamEncoder,
        db_headers: BTreeMap<usize, (usize, usize)>,
        current_db: Option<usize>,
        thresholds: CompactRdbThresholds,
        list_max_listpack_size: i64,
        rdb_compression: bool,
        rdb_checksum: bool,
        eof_written: bool,
    },
    RespAof {
        buf: Vec<u8>,
        pending_functions: VecDeque<Vec<u8>>,
        current_db: Option<usize>,
        timestamp_header_sec: Option<u64>,
        header_emitted: bool,
    },
}

impl BoundedEncoder {
    fn live_buffer_bytes(&self) -> usize {
        match self {
            Self::Rdb { encoder, .. } => encoder.buffer_memory_bytes(),
            Self::RespAof {
                buf,
                pending_functions,
                ..
            } => {
                let fn_bytes: usize = pending_functions.iter().map(Vec::len).sum();
                buf.capacity().saturating_add(fn_bytes)
            }
        }
    }

    fn release_buffers(&mut self) {
        match self {
            Self::Rdb { encoder, .. } => encoder.release_buffers(),
            Self::RespAof {
                buf,
                pending_functions,
                ..
            } => {
                *buf = Vec::new();
                pending_functions.clear();
                pending_functions.shrink_to_fit();
            }
        }
    }
}

pub(crate) struct BoundedSnapshotJob {
    pub(crate) kind: BoundedSnapshotKind,
    pub(crate) target: BoundedSnapshotTarget,
    pub(crate) started_sec: u64,
    cut_ms: u64,
    budget: SnapshotBudget,
    effective_memory_budget: usize,
    cancel: CancellationToken,
    deadline_ms: Option<u64>,
    entries: VecDeque<SnapshotCutEntry>,
    encoder: BoundedEncoder,
    staged: BoundedStagedFile,
    accounting: SnapshotResourceAccounting,
}

impl std::fmt::Debug for BoundedSnapshotJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundedSnapshotJob")
            .field("kind", &self.kind)
            .field("started_sec", &self.started_sec)
            .field("cut_ms", &self.cut_ms)
            .field("remaining_entries", &self.entries.len())
            .field("accounting", &self.accounting)
            .finish()
    }
}

pub(crate) type BoundedStartError = Box<(SnapshotError, SnapshotResourceAccounting)>;

pub(crate) enum BoundedStepOutcome {
    Completed {
        kind: BoundedSnapshotKind,
        target: BoundedSnapshotTarget,
        started_sec: u64,
        accounting: SnapshotResourceAccounting,
    },
    Failed {
        kind: BoundedSnapshotKind,
        target: BoundedSnapshotTarget,
        started_sec: u64,
        error: SnapshotError,
        accounting: SnapshotResourceAccounting,
    },
}

fn estimate_cut_entry_bytes(
    logical_key: &[u8],
    value: &Value,
    hash_field_ttls: &[(Vec<u8>, u64)],
    stream_meta: Option<&CutStreamMeta>,
) -> usize {
    let base = std::mem::size_of::<SnapshotCutEntry>()
        .saturating_add(logical_key.len())
        .saturating_add(value.actual_heap_bytes());
    let ttl_bytes: usize = hash_field_ttls
        .iter()
        .map(|(f, _)| {
            f.len()
                .saturating_add(std::mem::size_of::<(Vec<u8>, u64)>())
        })
        .sum();
    let stream_bytes = stream_meta.map_or(0, |meta| {
        let mut total = std::mem::size_of::<CutStreamMeta>();
        for group in &meta.groups {
            total = total
                .saturating_add(std::mem::size_of::<RdbStreamConsumerGroup>())
                .saturating_add(group.name.len());
            for c in &group.consumers {
                total = total
                    .saturating_add(std::mem::size_of::<fr_persist::RdbStreamConsumer>())
                    .saturating_add(c.name.len());
            }
            for p in &group.pending {
                total = total
                    .saturating_add(std::mem::size_of::<fr_persist::RdbStreamPendingEntry>())
                    .saturating_add(p.consumer.len());
            }
        }
        total
    });
    base.saturating_add(ttl_bytes).saturating_add(stream_bytes)
}

fn check_cancel_or_deadline(
    cancel: &CancellationToken,
    deadline_ms: Option<u64>,
    now_ms: u64,
) -> Result<(), SnapshotError> {
    if cancel.is_cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    if deadline_ms.is_some_and(|deadline| now_ms >= deadline) {
        return Err(SnapshotError::DeadlineExceeded);
    }
    Ok(())
}

fn capture_store_cut(
    store: &Store,
    cut_ms: u64,
    budget: SnapshotBudget,
    fault: SnapshotFault,
    cancel: &CancellationToken,
    deadline_ms: Option<u64>,
    reject_hash_field_ttls: bool,
) -> Result<CapturedCut, BoundedStartError> {
    let budget = budget.normalized();
    let effective_budget = match fault {
        SnapshotFault::FailMemoryBudgetAfterBytes(limit) => budget.memory_budget_bytes.min(limit),
        _ => budget.memory_budget_bytes,
    };

    let mut accounting = SnapshotResourceAccounting::default();
    if let Err(err) = check_cancel_or_deadline(cancel, deadline_ms, cut_ms) {
        return Err(Box::new((err, accounting)));
    }

    let mut functions = Vec::new();
    if store.has_function_libraries() {
        for lib in store.function_list(None) {
            let fn_bytes = lib
                .code
                .len()
                .saturating_add(std::mem::size_of::<Vec<u8>>());
            if accounting.live_cut_bytes.saturating_add(fn_bytes) > effective_budget {
                let err = SnapshotError::MemoryBudgetExceeded {
                    requested_bytes: fn_bytes,
                    live_bytes: accounting.live_cut_bytes,
                    budget_bytes: effective_budget,
                };
                accounting.live_cut_bytes = 0;
                return Err(Box::new((err, accounting)));
            }
            functions.push(lib.code.clone());
            accounting.live_cut_bytes = accounting.live_cut_bytes.saturating_add(fn_bytes);
            accounting.update_peak();
        }
    }

    let total_len = store.len();
    let is_all_db0 = store.physical_db(0) == 0 && store.dbsize_in_db(0) == total_len;
    let mut presort: Vec<(usize, &[u8], fr_store::SnapshotRawEntryRef<'_>)> =
        Vec::with_capacity(total_len);
    store.for_each_raw_snapshot_entry(|raw| {
        let (db, logical_key) = if is_all_db0 {
            (0, raw.key)
        } else {
            store.decode_logical_db_key(raw.key)
        };
        presort.push((db, logical_key, raw));
    });
    presort.sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));

    let mut db_headers: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut entries: VecDeque<SnapshotCutEntry> = VecDeque::new();
    accounting.cut_entries_total = presort.len();

    for (idx, (db, logical_key, raw)) in presort.into_iter().enumerate() {
        if (idx & 63) == 0
            && let Err(err) = check_cancel_or_deadline(cancel, deadline_ms, cut_ms)
        {
            drop(entries);
            drop(functions);
            accounting.live_cut_bytes = 0;
            return Err(Box::new((err, accounting)));
        }

        let resolved = store.resolve_snapshot_entry_ref(raw);
        let hash_field_ttls: Vec<(Vec<u8>, u64)> = if matches!(resolved.value, Value::Hash(_)) {
            let ttls = store.hash_field_ttls(resolved.key);
            if reject_hash_field_ttls && !ttls.is_empty() {
                drop(entries);
                drop(functions);
                accounting.live_cut_bytes = 0;
                return Err(Box::new((
                    SnapshotError::Io(
                        "RESP AOF rewrite cannot preserve hash-field expirations; set aof-use-rdb-preamble yes"
                            .to_string(),
                    ),
                    accounting,
                )));
            }
            ttls.into_iter().map(|(f, ts)| (f.to_vec(), ts)).collect()
        } else {
            Vec::new()
        };

        let stream_meta = if let Value::Stream(entries_map) = resolved.value {
            let watermark = store.stream_watermark_for_entries(resolved.key, entries_map);
            let entries_added = store.stream_entries_added(resolved.key, entries_map.len());
            let max_deleted = store.stream_max_deleted_id(resolved.key);
            let groups = store.dump_stream_consumer_groups(resolved.key);
            let groups_match_skeleton = entries_map
                .pending_skeleton()
                .is_some_and(|s| store.stream_groups_match_skeleton(resolved.key, s.groups()));
            Some(CutStreamMeta {
                watermark,
                entries_added,
                max_deleted,
                groups,
                groups_match_skeleton,
            })
        } else {
            None
        };

        let estimated_bytes = estimate_cut_entry_bytes(
            logical_key,
            resolved.value,
            &hash_field_ttls,
            stream_meta.as_ref(),
        );
        if accounting.live_cut_bytes.saturating_add(estimated_bytes) > effective_budget {
            let err = SnapshotError::MemoryBudgetExceeded {
                requested_bytes: estimated_bytes,
                live_bytes: accounting.live_cut_bytes,
                budget_bytes: effective_budget,
            };
            drop(entries);
            drop(functions);
            accounting.live_cut_bytes = 0;
            return Err(Box::new((err, accounting)));
        }

        let header = db_headers.entry(db).or_insert((0, 0));
        header.0 = header.0.saturating_add(1);
        if resolved.expire_ms.is_some() {
            header.1 = header.1.saturating_add(1);
        }

        entries.push_back(SnapshotCutEntry {
            db,
            logical_key: logical_key.to_vec(),
            value: resolved.value.clone(),
            expire_ms: resolved.expire_ms,
            hash_is_hashtable: resolved.hash_is_hashtable,
            set_is_hashtable: resolved.set_is_hashtable,
            hash_field_ttls,
            stream_meta,
            estimated_bytes,
        });
        accounting.live_cut_bytes = accounting.live_cut_bytes.saturating_add(estimated_bytes);
        accounting.update_peak();
    }

    accounting.cut_bytes_initial = accounting.live_cut_bytes;
    Ok(CapturedCut {
        entries,
        functions,
        db_headers,
        thresholds: live_compact_thresholds(store),
        list_max_listpack_size: store.list_max_listpack_size,
        rdb_compression: fr_persist::rdb_compression_enabled(),
        rdb_checksum: fr_persist::rdb_checksum_enabled(),
        accounting,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_bounded_rdb_job(
    store: &Store,
    target_path: PathBuf,
    with_sidecar: bool,
    snapshot_dirty: u64,
    aux: &[(&str, &str)],
    cut_ms: u64,
    budget: SnapshotBudget,
    fault: SnapshotFault,
    cancel: CancellationToken,
    deadline_ms: Option<u64>,
) -> Result<BoundedSnapshotJob, BoundedStartError> {
    start_bounded_rdb_stream_job(
        BoundedSnapshotKind::Rdb,
        BoundedSnapshotTarget::Rdb {
            path: target_path.clone(),
            with_sidecar,
            snapshot_dirty,
        },
        &target_path,
        store,
        aux,
        cut_ms,
        budget,
        fault,
        cancel,
        deadline_ms,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_bounded_aof_job(
    store: &Store,
    rewrite: BackgroundAofRewrite,
    was_initial_rewrite: bool,
    aux: &[(&str, &str)],
    aof_timestamp_enabled: bool,
    cut_ms: u64,
    budget: SnapshotBudget,
    fault: SnapshotFault,
    cancel: CancellationToken,
    deadline_ms: Option<u64>,
) -> Result<BoundedSnapshotJob, BoundedStartError> {
    let base_path = rewrite.generation.target_base_path(rewrite.rdb_preamble);
    if rewrite.rdb_preamble {
        start_bounded_rdb_stream_job(
            BoundedSnapshotKind::Aof,
            BoundedSnapshotTarget::Aof {
                rewrite,
                was_initial_rewrite,
            },
            &base_path,
            store,
            aux,
            cut_ms,
            budget,
            fault,
            cancel,
            deadline_ms,
        )
    } else {
        let budget = budget.normalized();
        let effective_memory_budget = match fault {
            SnapshotFault::FailMemoryBudgetAfterBytes(limit) => {
                budget.memory_budget_bytes.min(limit)
            }
            _ => budget.memory_budget_bytes,
        };
        let mut cut = capture_store_cut(store, cut_ms, budget, fault, &cancel, deadline_ms, true)?;

        let mut staged = match BoundedStagedFile::create(&base_path, fault) {
            Ok(staged) => staged,
            Err(err) => {
                cut.accounting.live_cut_bytes = 0;
                cut.accounting.live_buffer_bytes = 0;
                return Err(Box::new((err, cut.accounting)));
            }
        };
        cut.accounting.temp_files_created = 1;
        cut.accounting.live_temp_files = 1;

        let initial_cap = budget.io_chunk_bytes.clamp(128, 1024 * 1024);
        let encoder = BoundedEncoder::RespAof {
            buf: Vec::with_capacity(initial_cap),
            pending_functions: cut.functions.into(),
            current_db: None,
            timestamp_header_sec: aof_timestamp_enabled.then_some(cut_ms / 1_000),
            header_emitted: false,
        };
        cut.accounting.live_buffer_bytes = encoder.live_buffer_bytes();
        cut.accounting.update_peak();

        if cut.accounting.total_live_bytes() > effective_memory_budget {
            let err = SnapshotError::MemoryBudgetExceeded {
                requested_bytes: cut.accounting.live_buffer_bytes,
                live_bytes: cut.accounting.live_cut_bytes,
                budget_bytes: effective_memory_budget,
            };
            if staged.abort_cleanup() {
                cut.accounting.temp_files_cleaned =
                    cut.accounting.temp_files_cleaned.saturating_add(1);
                cut.accounting.live_temp_files = 0;
            }
            cut.accounting.live_cut_bytes = 0;
            cut.accounting.live_buffer_bytes = 0;
            return Err(Box::new((err, cut.accounting)));
        }

        Ok(BoundedSnapshotJob {
            kind: BoundedSnapshotKind::Aof,
            target: BoundedSnapshotTarget::Aof {
                rewrite,
                was_initial_rewrite,
            },
            started_sec: cut_ms / 1000,
            cut_ms,
            budget,
            effective_memory_budget,
            cancel,
            deadline_ms,
            entries: cut.entries,
            encoder,
            staged,
            accounting: cut.accounting,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn start_bounded_rdb_stream_job(
    kind: BoundedSnapshotKind,
    target: BoundedSnapshotTarget,
    staging_target_path: &Path,
    store: &Store,
    aux: &[(&str, &str)],
    cut_ms: u64,
    budget: SnapshotBudget,
    fault: SnapshotFault,
    cancel: CancellationToken,
    deadline_ms: Option<u64>,
) -> Result<BoundedSnapshotJob, BoundedStartError> {
    let budget = budget.normalized();
    let effective_memory_budget = match fault {
        SnapshotFault::FailMemoryBudgetAfterBytes(limit) => budget.memory_budget_bytes.min(limit),
        _ => budget.memory_budget_bytes,
    };
    let mut cut = capture_store_cut(store, cut_ms, budget, fault, &cancel, deadline_ms, false)?;

    let mut staged = match BoundedStagedFile::create(staging_target_path, fault) {
        Ok(staged) => staged,
        Err(err) => {
            cut.accounting.live_cut_bytes = 0;
            cut.accounting.live_buffer_bytes = 0;
            return Err(Box::new((err, cut.accounting)));
        }
    };
    cut.accounting.temp_files_created = 1;
    cut.accounting.live_temp_files = 1;

    let fn_refs: Vec<&[u8]> = cut.functions.iter().map(Vec::as_slice).collect();
    let mut stream_enc = RdbStreamEncoder::new_streaming(
        budget.io_chunk_bytes,
        aux,
        &fn_refs,
        cut.thresholds,
        cut.rdb_compression,
    );
    // Function library copies are now encoded into the RDB header buffer; drop
    // their cut storage immediately and credit the memory back.
    let fn_cut_bytes: usize = cut
        .functions
        .iter()
        .map(|f| f.len().saturating_add(std::mem::size_of::<Vec<u8>>()))
        .sum();
    drop(cut.functions);
    cut.accounting.live_cut_bytes = cut.accounting.live_cut_bytes.saturating_sub(fn_cut_bytes);
    cut.accounting.live_buffer_bytes = stream_enc.buffer_memory_bytes();
    cut.accounting.update_peak();

    if cut.accounting.total_live_bytes() > effective_memory_budget {
        let err = SnapshotError::MemoryBudgetExceeded {
            requested_bytes: cut.accounting.live_buffer_bytes,
            live_bytes: cut.accounting.live_cut_bytes,
            budget_bytes: effective_memory_budget,
        };
        stream_enc.release_buffers();
        if staged.abort_cleanup() {
            cut.accounting.temp_files_cleaned = cut.accounting.temp_files_cleaned.saturating_add(1);
            cut.accounting.live_temp_files = 0;
        }
        cut.accounting.live_cut_bytes = 0;
        cut.accounting.live_buffer_bytes = 0;
        return Err(Box::new((err, cut.accounting)));
    }

    if stream_enc.buffered_len() >= budget.io_chunk_bytes
        && let Err(err) =
            stream_enc.flush_buffer_into(budget.io_chunk_bytes, |chunk| staged.write_chunk(chunk))
    {
        stream_enc.release_buffers();
        if staged.abort_cleanup() {
            cut.accounting.temp_files_cleaned = cut.accounting.temp_files_cleaned.saturating_add(1);
            cut.accounting.live_temp_files = 0;
        }
        cut.accounting.live_cut_bytes = 0;
        cut.accounting.live_buffer_bytes = 0;
        cut.accounting.bytes_written = staged.bytes_written();
        cut.accounting.io_flushes = staged.io_flushes();
        return Err(Box::new((err, cut.accounting)));
    }
    cut.accounting.live_buffer_bytes = stream_enc.buffer_memory_bytes();
    cut.accounting.bytes_written = staged.bytes_written();
    cut.accounting.io_flushes = staged.io_flushes();

    Ok(BoundedSnapshotJob {
        kind,
        target,
        started_sec: cut_ms / 1000,
        cut_ms,
        budget,
        effective_memory_budget,
        cancel,
        deadline_ms,
        entries: cut.entries,
        encoder: BoundedEncoder::Rdb {
            encoder: stream_enc,
            db_headers: cut.db_headers,
            current_db: None,
            thresholds: cut.thresholds,
            list_max_listpack_size: cut.list_max_listpack_size,
            rdb_compression: cut.rdb_compression,
            rdb_checksum: cut.rdb_checksum,
            eof_written: false,
        },
        staged,
        accounting: cut.accounting,
    })
}

impl BoundedSnapshotJob {
    #[must_use]
    pub(crate) fn accounting(&self) -> SnapshotResourceAccounting {
        self.accounting
    }

    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }

    pub(crate) fn abort(mut self, error: SnapshotError) -> BoundedStepOutcome {
        self.release_all_resources();
        BoundedStepOutcome::Failed {
            kind: self.kind,
            target: self.target,
            started_sec: self.started_sec,
            error,
            accounting: self.accounting,
        }
    }

    fn release_all_resources(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.accounting.live_cut_bytes = 0;
        self.encoder.release_buffers();
        self.accounting.live_buffer_bytes = 0;
        if self.staged.abort_cleanup() {
            self.accounting.temp_files_cleaned =
                self.accounting.temp_files_cleaned.saturating_add(1);
        }
        if self.staged.published() {
            self.accounting.temp_files_published = 1;
        }
        self.accounting.live_temp_files = 0;
        self.accounting.bytes_written = self.staged.bytes_written();
        self.accounting.io_flushes = self.staged.io_flushes();
        self.accounting.sync_completed = self.staged.sync_completed();
        self.accounting.published = self.staged.published();
    }

    /// Execute one bounded encoding + I/O slice. Returns `Ok(true)` if the job
    /// has finished writing AND publishing, `Ok(false)` if more steps remain,
    /// or `Err(err)` if the job failed/cancelled/exceeded budget (with all
    /// temporary buffers and staging files already released).
    pub(crate) fn step_once(&mut self, now_ms: u64) -> Result<bool, SnapshotError> {
        let check_now = now_ms.max(self.cut_ms);
        if let Err(err) = check_cancel_or_deadline(&self.cancel, self.deadline_ms, check_now) {
            self.release_all_resources();
            return Err(err);
        }

        self.accounting.steps_executed = self.accounting.steps_executed.saturating_add(1);
        let mut entries_in_step = 0usize;
        let mut bytes_in_step = 0usize;

        while entries_in_step < self.budget.max_entries_per_step
            && bytes_in_step < self.budget.io_budget_bytes_per_step
        {
            if let Err(err) = check_cancel_or_deadline(&self.cancel, self.deadline_ms, check_now) {
                self.release_all_resources();
                return Err(err);
            }

            let step_result = match &mut self.encoder {
                BoundedEncoder::Rdb {
                    encoder,
                    db_headers,
                    current_db,
                    thresholds,
                    list_max_listpack_size,
                    rdb_compression,
                    ..
                } => {
                    let Some(entry) = self.entries.pop_front() else {
                        break;
                    };
                    if *current_db != Some(entry.db) {
                        let &(key_count, expires_count) =
                            db_headers.get(&entry.db).unwrap_or(&(0, 0));
                        encoder.begin_db(entry.db, key_count, expires_count);
                        *current_db = Some(entry.db);
                    }
                    let before_buf = encoder.buffered_len();
                    encode_cut_entry_rdb(
                        encoder,
                        &entry,
                        *thresholds,
                        *list_max_listpack_size,
                        *rdb_compression,
                    );
                    let delta = encoder.buffered_len().saturating_sub(before_buf);
                    self.accounting.live_cut_bytes = self
                        .accounting
                        .live_cut_bytes
                        .saturating_sub(entry.estimated_bytes);
                    self.accounting.cut_entries_encoded =
                        self.accounting.cut_entries_encoded.saturating_add(1);
                    drop(entry);

                    self.accounting.live_buffer_bytes = encoder.buffer_memory_bytes();
                    self.accounting.update_peak();
                    if self.accounting.total_live_bytes() > self.effective_memory_budget {
                        Err(SnapshotError::MemoryBudgetExceeded {
                            requested_bytes: self.accounting.live_buffer_bytes,
                            live_bytes: self.accounting.live_cut_bytes,
                            budget_bytes: self.effective_memory_budget,
                        })
                    } else {
                        if encoder.buffered_len() >= self.budget.io_chunk_bytes {
                            encoder.flush_buffer_into(self.budget.io_chunk_bytes, |chunk| {
                                self.staged.write_chunk(chunk)
                            })?;
                            self.accounting.live_buffer_bytes = encoder.buffer_memory_bytes();
                        }
                        Ok(delta)
                    }
                }
                BoundedEncoder::RespAof {
                    buf,
                    pending_functions,
                    current_db,
                    timestamp_header_sec,
                    header_emitted,
                } => {
                    let before_buf = buf.len();
                    if !*header_emitted {
                        if let Some(sec) = *timestamp_header_sec {
                            buf.extend_from_slice(format!("#TS:{sec}\r\n").as_bytes());
                        }
                        *header_emitted = true;
                    }
                    if let Some(code) = pending_functions.pop_front() {
                        let fn_bytes = code.len().saturating_add(std::mem::size_of::<Vec<u8>>());
                        let argv = vec![b"FUNCTION".to_vec(), b"LOAD".to_vec(), code];
                        encode_aof_argv_into(buf, &argv);
                        self.accounting.live_cut_bytes =
                            self.accounting.live_cut_bytes.saturating_sub(fn_bytes);
                    } else if let Some(entry) = self.entries.pop_front() {
                        if *current_db != Some(entry.db) {
                            let select_argv =
                                vec![b"SELECT".to_vec(), entry.db.to_string().into_bytes()];
                            encode_aof_argv_into(buf, &select_argv);
                            *current_db = Some(entry.db);
                        }
                        encode_cut_entry_resp_aof(buf, &entry);
                        self.accounting.live_cut_bytes = self
                            .accounting
                            .live_cut_bytes
                            .saturating_sub(entry.estimated_bytes);
                        self.accounting.cut_entries_encoded =
                            self.accounting.cut_entries_encoded.saturating_add(1);
                        drop(entry);
                    } else {
                        break;
                    }
                    let delta = buf.len().saturating_sub(before_buf);
                    let fn_bytes: usize = pending_functions.iter().map(Vec::len).sum();
                    self.accounting.live_buffer_bytes = buf.capacity().saturating_add(fn_bytes);
                    self.accounting.update_peak();
                    if self.accounting.total_live_bytes() > self.effective_memory_budget {
                        Err(SnapshotError::MemoryBudgetExceeded {
                            requested_bytes: self.accounting.live_buffer_bytes,
                            live_bytes: self.accounting.live_cut_bytes,
                            budget_bytes: self.effective_memory_budget,
                        })
                    } else {
                        if buf.len() >= self.budget.io_chunk_bytes {
                            self.staged.write_chunk(buf)?;
                            buf.clear();
                            let retain = self.budget.io_chunk_bytes.max(4096);
                            if buf.capacity() > retain {
                                buf.shrink_to(retain);
                            }
                            self.accounting.live_buffer_bytes =
                                buf.capacity().saturating_add(fn_bytes);
                        }
                        Ok(delta)
                    }
                }
            };

            match step_result {
                Ok(delta) => {
                    entries_in_step = entries_in_step.saturating_add(1);
                    bytes_in_step = bytes_in_step.saturating_add(delta.max(1));
                }
                Err(err) => {
                    self.release_all_resources();
                    return Err(err);
                }
            }
        }

        // Flush any pending chunk bytes accumulated in this step.
        let flush_res = match &mut self.encoder {
            BoundedEncoder::Rdb { encoder, .. } => {
                if encoder.buffered_len() >= self.budget.io_chunk_bytes || self.entries.is_empty() {
                    encoder
                        .flush_buffer_into(self.budget.io_chunk_bytes, |chunk| {
                            self.staged.write_chunk(chunk)
                        })
                        .map(|_| ())
                } else {
                    Ok(())
                }
            }
            BoundedEncoder::RespAof {
                buf,
                pending_functions,
                ..
            } => {
                if !buf.is_empty()
                    && (buf.len() >= self.budget.io_chunk_bytes
                        || (self.entries.is_empty() && pending_functions.is_empty()))
                {
                    let res = self.staged.write_chunk(buf);
                    buf.clear();
                    res
                } else {
                    Ok(())
                }
            }
        };
        if let Err(err) = flush_res {
            self.release_all_resources();
            return Err(err);
        }

        self.accounting.live_buffer_bytes = self.encoder.live_buffer_bytes();
        self.accounting.bytes_written = self.staged.bytes_written();
        self.accounting.io_flushes = self.staged.io_flushes();

        let all_entries_done = match &self.encoder {
            BoundedEncoder::Rdb { .. } => self.entries.is_empty(),
            BoundedEncoder::RespAof {
                pending_functions, ..
            } => self.entries.is_empty() && pending_functions.is_empty(),
        };
        if !all_entries_done {
            return Ok(false);
        }

        // If the step already did substantial encoding work and hasn't written
        // EOF/finalized yet, finish on the next step unless there were 0 entries
        // (empty DB completes cleanly in one step!).
        if let BoundedEncoder::Rdb {
            rdb_checksum,
            eof_written,
            ..
        } = &mut self.encoder
            && !*eof_written
        {
            let trailer =
                RdbStreamEncoder::rdb_eof_trailer(*rdb_checksum, self.staged.current_crc());
            if let Err(err) = self.staged.write_chunk(&trailer) {
                self.release_all_resources();
                return Err(err);
            }
            *eof_written = true;
            self.accounting.bytes_written = self.staged.bytes_written();
            self.accounting.io_flushes = self.staged.io_flushes();
        }

        // Release encoder buffers before sync/publish so peak stays tight.
        self.encoder.release_buffers();
        self.accounting.live_buffer_bytes = 0;

        let (publish_path, with_sidecar) = match &self.target {
            BoundedSnapshotTarget::Rdb {
                path, with_sidecar, ..
            } => (path.clone(), *with_sidecar),
            BoundedSnapshotTarget::Aof { rewrite, .. } => (
                rewrite.generation.target_base_path(rewrite.rdb_preamble),
                rewrite.with_sidecar,
            ),
        };

        let cancel = &self.cancel;
        let deadline_ms = self.deadline_ms;
        let aof_generation = match &self.target {
            BoundedSnapshotTarget::Aof { rewrite, .. } => Some(&rewrite.generation),
            BoundedSnapshotTarget::Rdb { .. } => None,
        };
        let publish_res =
            self.staged
                .finalize_and_publish(&publish_path, with_sidecar, check_now, || {
                    check_cancel_or_deadline(cancel, deadline_ms, check_now)?;
                    if let Some(generation) = aof_generation {
                        generation
                            .check_manifest_lease()
                            .map_err(|err| SnapshotError::PublishFailed(format!("{err:?}")))?;
                    }
                    Ok(())
                });
        if let Err(err) = publish_res {
            self.release_all_resources();
            return Err(err);
        }

        self.release_all_resources();
        Ok(true)
    }

    pub(crate) fn into_completed(mut self) -> BoundedStepOutcome {
        self.release_all_resources();
        BoundedStepOutcome::Completed {
            kind: self.kind,
            target: self.target,
            started_sec: self.started_sec,
            accounting: self.accounting,
        }
    }
}

fn encode_cut_entry_rdb(
    enc: &mut RdbStreamEncoder,
    entry: &SnapshotCutEntry,
    thresholds: CompactRdbThresholds,
    list_max_listpack_size: i64,
    rdb_compression: bool,
) {
    let db = entry.db;
    let logical_key = entry.logical_key.as_slice();
    let expires_at_ms = entry.expire_ms;
    match &entry.value {
        Value::String(v) => {
            enc.write_string(logical_key, v.as_slice(), expires_at_ms);
        }
        Value::Integer(v) => {
            enc.write_integer(logical_key, *v, expires_at_ms);
        }
        Value::List(l) => {
            if l.has_compressed_quicklist_nodes()
                && let Some(raw_body) =
                    fr_store::encode_quicklist2_rdb_body(l, list_max_listpack_size)
            {
                enc.write_list_quicklist2_retained(logical_key, &raw_body, expires_at_ms);
            } else if let Some(raw_body) = l.retained_rdb_body()
                && (rdb_compression || !quicklist2_body_is_lzf_framed(raw_body))
            {
                enc.write_list_quicklist2_retained(logical_key, raw_body, expires_at_ms);
            } else if let Some(nodes) = l.quicklist_packed_node_cows(list_max_listpack_size) {
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::ListQuicklist2Packed(nodes),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            } else if !enc.try_write_list_single_packed_node(
                logical_key,
                l.iter(),
                l.len(),
                expires_at_ms,
            ) {
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::List(l.iter().map(std::borrow::Cow::Borrowed).collect()),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            }
        }
        Value::Set(s) => {
            let set_is_hashtable = entry.set_is_hashtable;
            if !set_is_hashtable
                && let Some((raw_bytes, member_count, max_member_len)) = s.retained_rdb_string()
                && member_count <= thresholds.set_max_listpack_entries
                && max_member_len <= thresholds.set_max_listpack_value
                && (rdb_compression || !rdb_string_is_lzf_framed(raw_bytes))
            {
                enc.write_set_listpack_retained(logical_key, raw_bytes, expires_at_ms);
            } else if let Some(int_view) = s.as_int_view() {
                if int_view.len() <= thresholds.set_max_intset_entries {
                    match int_view {
                        IntSetSlice::I16(ints) => {
                            enc.write_intset_i16(logical_key, ints, expires_at_ms);
                        }
                        IntSetSlice::I32(ints) => {
                            enc.write_intset_i32(logical_key, ints, expires_at_ms);
                        }
                        IntSetSlice::I64(ints) => {
                            enc.write_intset(logical_key, ints, expires_at_ms);
                        }
                    }
                } else {
                    let mut members: Vec<std::borrow::Cow<'_, [u8]>> = s.iter().collect();
                    let rdb_value = if set_is_hashtable {
                        members.sort_unstable();
                        RdbValueRef::SetHashtable(members)
                    } else {
                        RdbValueRef::Set(members)
                    };
                    let rdb_entry = RdbEntryRef {
                        db,
                        key: logical_key,
                        value: rdb_value,
                        expire_ms: expires_at_ms,
                    };
                    enc.write_entry_ref(&rdb_entry);
                }
            } else if set_is_hashtable {
                let mut members: Vec<std::borrow::Cow<'_, [u8]>> = s.iter().collect();
                members.sort_unstable();
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::SetHashtable(members),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            } else if s.len() <= thresholds.set_max_listpack_entries
                && let Some(git) = s.generic_iter()
                && enc.try_write_set_listpack(logical_key, git, s.len(), expires_at_ms)
            {
            } else {
                let members: Vec<std::borrow::Cow<'_, [u8]>> = s.iter().collect();
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::Set(members),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            }
        }
        Value::Hash(h) => {
            let hash_is_hashtable = entry.hash_is_hashtable;
            if !entry.hash_field_ttls.is_empty() {
                let mut fields: Vec<RdbHashWithTtlFieldRef<'_>> = h
                    .iter()
                    .map(|(k_, v_)| {
                        (
                            std::borrow::Cow::Borrowed(k_),
                            std::borrow::Cow::Borrowed(v_),
                            None,
                        )
                    })
                    .collect();
                fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut ttl_idx = 0;
                for (f, _, ttl) in &mut fields {
                    while ttl_idx < entry.hash_field_ttls.len()
                        && entry.hash_field_ttls[ttl_idx].0.as_slice() < f.as_ref()
                    {
                        ttl_idx += 1;
                    }
                    if ttl_idx < entry.hash_field_ttls.len()
                        && entry.hash_field_ttls[ttl_idx].0.as_slice() == f.as_ref()
                    {
                        *ttl = Some(entry.hash_field_ttls[ttl_idx].1);
                        ttl_idx += 1;
                    }
                }
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::HashWithTtls(fields),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            } else if !cfg!(feature = "perf-ab-rdb-hash-owned")
                && let Some((raw_bytes, pair_count, max_entry_len)) = h.retained_rdb_string()
                && pair_count <= thresholds.hash_max_listpack_entries
                && max_entry_len <= thresholds.hash_max_listpack_value
                && (rdb_compression || !rdb_string_is_lzf_framed(raw_bytes))
            {
                enc.write_hash_listpack_retained(logical_key, raw_bytes, expires_at_ms);
            } else if !cfg!(feature = "perf-ab-rdb-hash-owned")
                && !hash_is_hashtable
                && enc.try_write_hash_listpack(logical_key, h.iter(), h.len(), expires_at_ms)
            {
            } else if !cfg!(feature = "perf-ab-rdb-hash-owned")
                && hash_is_hashtable
                && h.len() <= thresholds.hash_max_listpack_entries
            {
                let mut borrowed: Vec<(&[u8], &[u8])> = h.iter().collect();
                borrowed.sort_unstable_by(|a, b| a.0.cmp(b.0));
                if !enc.try_write_hash_listpack(
                    logical_key,
                    borrowed.iter().copied(),
                    borrowed.len(),
                    expires_at_ms,
                ) {
                    let fields: Vec<RdbHashPairRef<'_>> = borrowed
                        .into_iter()
                        .map(|(f, v)| {
                            (std::borrow::Cow::Borrowed(f), std::borrow::Cow::Borrowed(v))
                        })
                        .collect();
                    let rdb_entry = RdbEntryRef {
                        db,
                        key: logical_key,
                        value: RdbValueRef::Hash(fields),
                        expire_ms: expires_at_ms,
                    };
                    enc.write_entry_ref(&rdb_entry);
                }
            } else {
                let mut fields: Vec<RdbHashPairRef<'_>> = h
                    .iter()
                    .map(|(k_, v_)| {
                        (
                            std::borrow::Cow::Borrowed(k_),
                            std::borrow::Cow::Borrowed(v_),
                        )
                    })
                    .collect();
                if hash_is_hashtable {
                    fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                }
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::Hash(fields),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            }
        }
        Value::SortedSet(zs) => {
            if let Some((raw_bytes, len, max_member_len)) = zs.retained_rdb_string()
                && len <= thresholds.zset_max_listpack_entries
                && max_member_len <= thresholds.zset_max_listpack_value
                && (rdb_compression || !rdb_string_is_lzf_framed(raw_bytes))
            {
                enc.write_zset_listpack_retained(logical_key, raw_bytes, expires_at_ms);
            } else if enc.try_write_zset_listpack(
                logical_key,
                zs.iter_asc(),
                zs.len(),
                expires_at_ms,
            ) {
            } else {
                let members: Vec<(std::borrow::Cow<'_, [u8]>, f64)> = zs
                    .iter_asc()
                    .map(|(m, s)| (std::borrow::Cow::Borrowed(m), s))
                    .collect();
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: RdbValueRef::SortedSet(members),
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            }
        }
        Value::Stream(entries_map) => {
            let meta = entry.stream_meta.as_ref();
            let watermark = meta.and_then(|m| m.watermark);
            let entries_added = meta.map(|m| m.entries_added);
            let max_deleted = meta.and_then(|m| m.max_deleted);
            let groups_match_skeleton = meta.is_some_and(|m| m.groups_match_skeleton);
            if let Some(skeleton) = entries_map.pending_skeleton()
                && skeleton.upstream_type_byte() == UPSTREAM_RDB_TYPE_STREAM_LISTPACKS_3
                && skeleton.watermark() == watermark
                && Some(skeleton.entries_added()) == entries_added
                && skeleton.max_deleted() == max_deleted
                && groups_match_skeleton
            {
                enc.write_stream_listpacks3(
                    logical_key,
                    skeleton.upstream_payload(),
                    expires_at_ms,
                );
            } else {
                let empty_groups: &[RdbStreamConsumerGroup] = &[];
                let groups = meta.map_or(empty_groups, |m| m.groups.as_slice());
                let rdb_value = if let Some(blob) = encode_stream_listpacks3_blob_from_iter(
                    entries_map.iter().map(|(&id, fields)| (id, fields.iter())),
                    watermark,
                    groups,
                    entries_added,
                    max_deleted,
                ) {
                    RdbValueRef::StreamListpacks3(std::borrow::Cow::Owned(blob))
                } else {
                    let stream_entries: Vec<StreamEntry> = entries_map
                        .iter()
                        .map(|((ms, seq), fields)| {
                            (
                                *ms,
                                *seq,
                                fields
                                    .iter()
                                    .map(|(f, v)| (f.to_vec(), v.to_vec()))
                                    .collect(),
                            )
                        })
                        .collect();
                    RdbValueRef::Stream(Box::new(RdbStreamValue {
                        entries: stream_entries,
                        watermark,
                        groups: groups.to_vec(),
                        metadata: None,
                        entries_added,
                        max_deleted,
                    }))
                };
                let rdb_entry = RdbEntryRef {
                    db,
                    key: logical_key,
                    value: rdb_value,
                    expire_ms: expires_at_ms,
                };
                enc.write_entry_ref(&rdb_entry);
            }
        }
    }
}

fn encode_cut_entry_resp_aof(out: &mut Vec<u8>, entry: &SnapshotCutEntry) {
    let logical_key = entry.logical_key.as_slice();
    match &entry.value {
        Value::String(v) => {
            encode_aof_argv_into(out, &[b"SET".to_vec(), logical_key.to_vec(), v.to_vec()]);
        }
        Value::Integer(v) => {
            encode_aof_argv_into(
                out,
                &[
                    b"SET".to_vec(),
                    logical_key.to_vec(),
                    v.to_string().into_bytes(),
                ],
            );
        }
        Value::Hash(h) => {
            if !h.is_empty() {
                let mut fields: Vec<(&[u8], &[u8])> = h.iter().collect();
                fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
                for chunk in fields.chunks(AOF_REWRITE_ITEMS_PER_CMD) {
                    let mut argv = Vec::with_capacity(2 + chunk.len() * 2);
                    argv.push(b"HMSET".to_vec());
                    argv.push(logical_key.to_vec());
                    for (field, val) in chunk {
                        argv.push((*field).to_vec());
                        argv.push((*val).to_vec());
                    }
                    encode_aof_argv_into(out, &argv);
                }
            }
        }
        Value::List(l) => {
            if !l.is_empty() {
                let items: Vec<&[u8]> = l.iter().collect();
                for chunk in items.chunks(AOF_REWRITE_ITEMS_PER_CMD) {
                    let mut argv = Vec::with_capacity(2 + chunk.len());
                    argv.push(b"RPUSH".to_vec());
                    argv.push(logical_key.to_vec());
                    for item in chunk {
                        argv.push((*item).to_vec());
                    }
                    encode_aof_argv_into(out, &argv);
                }
            }
        }
        Value::Set(s) => {
            if !s.is_empty() {
                let mut members: Vec<std::borrow::Cow<'_, [u8]>> = s.iter().collect();
                members.sort_unstable();
                for chunk in members.chunks(AOF_REWRITE_ITEMS_PER_CMD) {
                    let mut argv = Vec::with_capacity(2 + chunk.len());
                    argv.push(b"SADD".to_vec());
                    argv.push(logical_key.to_vec());
                    for member in chunk {
                        argv.push(member.as_ref().to_vec());
                    }
                    encode_aof_argv_into(out, &argv);
                }
            }
        }
        Value::SortedSet(zs) => {
            if !zs.is_empty() {
                let pairs: Vec<(&[u8], f64)> = zs.iter_asc().collect();
                for chunk in pairs.chunks(AOF_REWRITE_ITEMS_PER_CMD) {
                    let mut argv = Vec::with_capacity(2 + chunk.len() * 2);
                    argv.push(b"ZADD".to_vec());
                    argv.push(logical_key.to_vec());
                    for (member, score) in chunk {
                        argv.push(format_resp_double(*score));
                        argv.push((*member).to_vec());
                    }
                    encode_aof_argv_into(out, &argv);
                }
            }
        }
        Value::Stream(entries) => {
            if entries.is_empty() {
                encode_aof_argv_into(
                    out,
                    &[
                        b"XADD".to_vec(),
                        logical_key.to_vec(),
                        b"MAXLEN".to_vec(),
                        b"0".to_vec(),
                        b"0-1".to_vec(),
                        b"x".to_vec(),
                        b"y".to_vec(),
                    ],
                );
            } else {
                for ((ms, seq), fields) in entries.iter() {
                    let mut argv = Vec::with_capacity(3 + fields.len() * 2);
                    argv.push(b"XADD".to_vec());
                    argv.push(logical_key.to_vec());
                    argv.push(format!("{ms}-{seq}").into_bytes());
                    for (fname, fval) in fields.iter() {
                        argv.push(fname.to_vec());
                        argv.push(fval.to_vec());
                    }
                    encode_aof_argv_into(out, &argv);
                }
            }
            if let Some(meta) = entry.stream_meta.as_ref() {
                let (wms, wseq) = meta.watermark.unwrap_or((0, 0));
                let (dms, dseq) = meta.max_deleted.unwrap_or((0, 0));
                encode_aof_argv_into(
                    out,
                    &[
                        b"XSETID".to_vec(),
                        logical_key.to_vec(),
                        format!("{wms}-{wseq}").into_bytes(),
                        b"ENTRIESADDED".to_vec(),
                        meta.entries_added.to_string().into_bytes(),
                        b"MAXDELETEDID".to_vec(),
                        format!("{dms}-{dseq}").into_bytes(),
                    ],
                );
                let mut groups: Vec<&RdbStreamConsumerGroup> = meta.groups.iter().collect();
                groups.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                for group in groups {
                    let entries_read_arg = group
                        .entries_read
                        .map_or_else(|| b"-1".to_vec(), |n| n.to_string().into_bytes());
                    encode_aof_argv_into(
                        out,
                        &[
                            b"XGROUP".to_vec(),
                            b"CREATE".to_vec(),
                            logical_key.to_vec(),
                            group.name.clone(),
                            format!(
                                "{}-{}",
                                group.last_delivered_id_ms, group.last_delivered_id_seq
                            )
                            .into_bytes(),
                            b"ENTRIESREAD".to_vec(),
                            entries_read_arg,
                        ],
                    );
                    struct PendingAofEntry {
                        ms: u64,
                        seq: u64,
                        last_delivered_ms: u64,
                        deliveries: u64,
                    }
                    let mut pending_by_consumer: BTreeMap<&[u8], Vec<PendingAofEntry>> =
                        BTreeMap::new();
                    for p in &group.pending {
                        pending_by_consumer
                            .entry(p.consumer.as_slice())
                            .or_default()
                            .push(PendingAofEntry {
                                ms: p.entry_id_ms,
                                seq: p.entry_id_seq,
                                last_delivered_ms: p.last_delivered_ms,
                                deliveries: p.deliveries,
                            });
                    }
                    let mut consumers: Vec<&[u8]> =
                        group.consumers.iter().map(|c| c.name.as_slice()).collect();
                    consumers.sort_unstable();
                    for consumer in consumers {
                        if let Some(items) = pending_by_consumer.get(consumer)
                            && !items.is_empty()
                        {
                            for item in items {
                                encode_aof_argv_into(
                                    out,
                                    &[
                                        b"XCLAIM".to_vec(),
                                        logical_key.to_vec(),
                                        group.name.clone(),
                                        consumer.to_vec(),
                                        b"0".to_vec(),
                                        format!("{}-{}", item.ms, item.seq).into_bytes(),
                                        b"TIME".to_vec(),
                                        item.last_delivered_ms.to_string().into_bytes(),
                                        b"RETRYCOUNT".to_vec(),
                                        item.deliveries.to_string().into_bytes(),
                                        b"JUSTID".to_vec(),
                                        b"FORCE".to_vec(),
                                    ],
                                );
                            }
                        } else {
                            encode_aof_argv_into(
                                out,
                                &[
                                    b"XGROUP".to_vec(),
                                    b"CREATECONSUMER".to_vec(),
                                    logical_key.to_vec(),
                                    group.name.clone(),
                                    consumer.to_vec(),
                                ],
                            );
                        }
                    }
                }
            }
        }
    }

    if let Some(exp_ms) = entry.expire_ms {
        encode_aof_argv_into(
            out,
            &[
                b"PEXPIREAT".to_vec(),
                logical_key.to_vec(),
                exp_ms.to_string().into_bytes(),
            ],
        );
    }
}

fn format_resp_double(score: f64) -> Vec<u8> {
    if score.is_infinite() {
        if score.is_sign_positive() {
            return b"+inf".to_vec();
        }
        return b"-inf".to_vec();
    }
    if score == 0.0 {
        return b"0".to_vec();
    }
    score.to_string().into_bytes()
}
