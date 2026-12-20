#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickBudget {
    pub max_accepts: usize,
    pub max_commands: usize,
}

impl Default for TickBudget {
    fn default() -> Self {
        Self {
            max_accepts: 64,
            max_commands: 4096,
        }
    }
}

impl TickBudget {
    pub const BLOCKED_MODE_MAX_ACCEPTS: usize = 1;
    pub const BLOCKED_MODE_MAX_COMMANDS: usize = 128;

    #[must_use]
    pub fn bounded_for_blocked_mode(self) -> Self {
        Self {
            max_accepts: self.max_accepts.min(Self::BLOCKED_MODE_MAX_ACCEPTS),
            max_commands: self.max_commands.min(Self::BLOCKED_MODE_MAX_COMMANDS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoopMode {
    Normal,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoopPhase {
    BeforeSleep,
    Poll,
    FileDispatch,
    TimeDispatch,
    AfterSleep,
}

pub const EVENT_LOOP_PHASE_ORDER: [EventLoopPhase; 5] = [
    EventLoopPhase::BeforeSleep,
    EventLoopPhase::Poll,
    EventLoopPhase::FileDispatch,
    EventLoopPhase::TimeDispatch,
    EventLoopPhase::AfterSleep,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseReplayError {
    EmptyTrace,
    MissingMainLoopEntry {
        first: EventLoopPhase,
    },
    StageTransitionInvalid {
        from: EventLoopPhase,
        to: EventLoopPhase,
    },
    PartialTick {
        observed: usize,
    },
}

impl PhaseReplayError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::EmptyTrace | Self::MissingMainLoopEntry { .. } => {
                "eventloop.main_loop_entry_missing"
            }
            Self::StageTransitionInvalid { .. } => "eventloop.dispatch.stage_transition_invalid",
            Self::PartialTick { .. } => "eventloop.dispatch.order_mismatch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopBootstrap {
    pub before_sleep_hook_installed: bool,
    pub after_sleep_hook_installed: bool,
    pub server_cron_timer_installed: bool,
}

impl LoopBootstrap {
    #[must_use]
    pub const fn fully_wired() -> Self {
        Self {
            before_sleep_hook_installed: true,
            after_sleep_hook_installed: true,
            server_cron_timer_installed: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapError {
    BeforeSleepHookMissing,
    AfterSleepHookMissing,
    ServerCronTimerMissing,
}

impl BootstrapError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::BeforeSleepHookMissing | Self::AfterSleepHookMissing => {
                "eventloop.hook_install_missing"
            }
            Self::ServerCronTimerMissing => "eventloop.server_cron_timer_missing",
        }
    }
}

pub fn validate_bootstrap(bootstrap: LoopBootstrap) -> Result<(), BootstrapError> {
    if !bootstrap.before_sleep_hook_installed {
        return Err(BootstrapError::BeforeSleepHookMissing);
    }
    if !bootstrap.after_sleep_hook_installed {
        return Err(BootstrapError::AfterSleepHookMissing);
    }
    if !bootstrap.server_cron_timer_installed {
        return Err(BootstrapError::ServerCronTimerMissing);
    }
    Ok(())
}

#[must_use]
pub const fn next_phase(phase: EventLoopPhase) -> EventLoopPhase {
    match phase {
        EventLoopPhase::BeforeSleep => EventLoopPhase::Poll,
        EventLoopPhase::Poll => EventLoopPhase::FileDispatch,
        EventLoopPhase::FileDispatch => EventLoopPhase::TimeDispatch,
        EventLoopPhase::TimeDispatch => EventLoopPhase::AfterSleep,
        EventLoopPhase::AfterSleep => EventLoopPhase::BeforeSleep,
    }
}

pub fn replay_phase_trace(trace: &[EventLoopPhase]) -> Result<usize, PhaseReplayError> {
    let Some((&first, rest)) = trace.split_first() else {
        return Err(PhaseReplayError::EmptyTrace);
    };
    if first != EventLoopPhase::BeforeSleep {
        return Err(PhaseReplayError::MissingMainLoopEntry { first });
    }

    let mut completed_ticks = 0usize;
    let mut current = first;
    for &next in rest {
        let expected = next_phase(current);
        if next != expected {
            return Err(PhaseReplayError::StageTransitionInvalid {
                from: current,
                to: next,
            });
        }
        if current == EventLoopPhase::AfterSleep {
            completed_ticks = completed_ticks.saturating_add(1);
        }
        current = next;
    }
    if current != EventLoopPhase::AfterSleep {
        return Err(PhaseReplayError::PartialTick {
            observed: trace.len(),
        });
    }
    Ok(completed_ticks.saturating_add(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickStats {
    pub accepted: usize,
    pub processed_commands: usize,
    pub accept_backlog_remaining: usize,
    pub command_backlog_remaining: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickPlan {
    pub mode: EventLoopMode,
    pub poll_timeout_ms: u64,
    pub phase_order: [EventLoopPhase; 5],
    pub stats: TickStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessCallback {
    Readable,
    Writable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackDispatchOrder {
    pub first: Option<ReadinessCallback>,
    pub second: Option<ReadinessCallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarrierOrderError {
    AeBarrierViolation,
}

impl BarrierOrderError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::AeBarrierViolation => "eventloop.ae_barrier_violation",
        }
    }
}

#[must_use]
pub const fn plan_readiness_callback_order(
    readable_ready: bool,
    writable_ready: bool,
    ae_barrier: bool,
) -> CallbackDispatchOrder {
    match (readable_ready, writable_ready, ae_barrier) {
        (false, false, _) => CallbackDispatchOrder {
            first: None,
            second: None,
        },
        (true, false, _) => CallbackDispatchOrder {
            first: Some(ReadinessCallback::Readable),
            second: None,
        },
        (false, true, _) => CallbackDispatchOrder {
            first: Some(ReadinessCallback::Writable),
            second: None,
        },
        (true, true, true) => CallbackDispatchOrder {
            first: Some(ReadinessCallback::Writable),
            second: Some(ReadinessCallback::Readable),
        },
        (true, true, false) => CallbackDispatchOrder {
            first: Some(ReadinessCallback::Readable),
            second: Some(ReadinessCallback::Writable),
        },
    }
}

pub fn validate_ae_barrier_order(
    readable_ready: bool,
    writable_ready: bool,
    ae_barrier: bool,
    observed: CallbackDispatchOrder,
) -> Result<(), BarrierOrderError> {
    if readable_ready && writable_ready && ae_barrier {
        let expected = CallbackDispatchOrder {
            first: Some(ReadinessCallback::Writable),
            second: Some(ReadinessCallback::Readable),
        };
        if observed != expected {
            return Err(BarrierOrderError::AeBarrierViolation);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdRegistrationError {
    FdOutOfRange {
        fd: usize,
        setsize: usize,
    },
    FdResizeFailure {
        requested_fd: usize,
        max_setsize: usize,
    },
}

impl FdRegistrationError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::FdOutOfRange { .. } => "eventloop.fd_out_of_range",
            Self::FdResizeFailure { .. } => "eventloop.fd_resize_failure",
        }
    }
}

pub fn validate_fd_registration_bounds(
    fd: usize,
    setsize: usize,
) -> Result<(), FdRegistrationError> {
    if fd >= setsize {
        return Err(FdRegistrationError::FdOutOfRange { fd, setsize });
    }
    Ok(())
}

pub fn plan_fd_setsize_growth(
    current_setsize: usize,
    requested_fd: usize,
    max_setsize: usize,
) -> Result<usize, FdRegistrationError> {
    let Some(required_setsize) = requested_fd.checked_add(1) else {
        return Err(FdRegistrationError::FdResizeFailure {
            requested_fd,
            max_setsize,
        });
    };
    if required_setsize > max_setsize {
        return Err(FdRegistrationError::FdResizeFailure {
            requested_fd,
            max_setsize,
        });
    }
    if requested_fd < current_setsize {
        return Ok(current_setsize);
    }

    let mut next_setsize = current_setsize.max(1);
    while next_setsize < required_setsize {
        if next_setsize >= max_setsize {
            break;
        }
        next_setsize = next_setsize.saturating_mul(2).min(max_setsize);
    }
    if next_setsize < required_setsize {
        return Err(FdRegistrationError::FdResizeFailure {
            requested_fd,
            max_setsize,
        });
    }
    Ok(next_setsize)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptPathError {
    MaxClientsReached {
        current_clients: usize,
        max_clients: usize,
    },
    HandlerBindFailure,
}

impl AcceptPathError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::MaxClientsReached { .. } => "eventloop.accept.maxclients_reached",
            Self::HandlerBindFailure => "eventloop.accept.handler_bind_failure",
        }
    }
}

pub fn validate_accept_path(
    current_clients: usize,
    max_clients: usize,
    read_handler_bound: bool,
) -> Result<(), AcceptPathError> {
    if current_clients >= max_clients {
        return Err(AcceptPathError::MaxClientsReached {
            current_clients,
            max_clients,
        });
    }
    if !read_handler_bound {
        return Err(AcceptPathError::HandlerBindFailure);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPathError {
    QueryBufferLimitExceeded { observed: usize, limit: usize },
    FatalErrorDisconnect,
}

impl ReadPathError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::QueryBufferLimitExceeded { .. } => "eventloop.read.querybuf_limit_exceeded",
            Self::FatalErrorDisconnect => "eventloop.read.fatal_error_disconnect",
        }
    }
}

#[inline]
pub fn validate_read_path(
    current_query_buffer_len: usize,
    newly_read_bytes: usize,
    query_buffer_limit: usize,
    fatal_read_error: bool,
) -> Result<usize, ReadPathError> {
    if fatal_read_error {
        return Err(ReadPathError::FatalErrorDisconnect);
    }
    let Some(next_query_buffer_len) = current_query_buffer_len.checked_add(newly_read_bytes) else {
        return Err(ReadPathError::QueryBufferLimitExceeded {
            observed: usize::MAX,
            limit: query_buffer_limit,
        });
    };
    if next_query_buffer_len > query_buffer_limit {
        return Err(ReadPathError::QueryBufferLimitExceeded {
            observed: next_query_buffer_len,
            limit: query_buffer_limit,
        });
    }
    Ok(next_query_buffer_len)
}

/// Frozen pre-inline read-path validator for same-binary performance proof.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_validate_read_path_reference(
    current_query_buffer_len: usize,
    newly_read_bytes: usize,
    query_buffer_limit: usize,
    fatal_read_error: bool,
) -> Result<usize, ReadPathError> {
    if fatal_read_error {
        return Err(ReadPathError::FatalErrorDisconnect);
    }
    let Some(next_query_buffer_len) = current_query_buffer_len.checked_add(newly_read_bytes) else {
        return Err(ReadPathError::QueryBufferLimitExceeded {
            observed: usize::MAX,
            limit: query_buffer_limit,
        });
    };
    if next_query_buffer_len > query_buffer_limit {
        return Err(ReadPathError::QueryBufferLimitExceeded {
            observed: next_query_buffer_len,
            limit: query_buffer_limit,
        });
    }
    Ok(next_query_buffer_len)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingWriteError {
    FlushOrderViolation { client_id: u64 },
    PendingReplyLost { client_id: u64 },
}

impl PendingWriteError {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::FlushOrderViolation { .. } => "eventloop.write.flush_order_violation",
            Self::PendingReplyLost { .. } => "eventloop.write.pending_reply_lost",
        }
    }
}

pub fn validate_pending_write_delivery(
    queued_before_flush: &[u64],
    flushed_now: &[u64],
    pending_after_flush: &[u64],
) -> Result<(), PendingWriteError> {
    let mut queue_positions = BTreeMap::new();
    for (idx, client_id) in queued_before_flush.iter().copied().enumerate() {
        if queue_positions.insert(client_id, idx).is_some() {
            return Err(PendingWriteError::FlushOrderViolation { client_id });
        }
    }

    let mut seen = BTreeSet::new();
    let mut prev_index = None;
    validate_delivery_slice(flushed_now, &queue_positions, &mut seen, &mut prev_index)?;
    validate_delivery_slice(
        pending_after_flush,
        &queue_positions,
        &mut seen,
        &mut prev_index,
    )?;

    for client_id in queued_before_flush {
        if !seen.contains(client_id) {
            return Err(PendingWriteError::PendingReplyLost {
                client_id: *client_id,
            });
        }
    }

    Ok(())
}

fn validate_delivery_slice(
    sequence: &[u64],
    queue_positions: &BTreeMap<u64, usize>,
    seen: &mut BTreeSet<u64>,
    prev_index: &mut Option<usize>,
) -> Result<(), PendingWriteError> {
    for client_id in sequence {
        let Some(&index) = queue_positions.get(client_id) else {
            return Err(PendingWriteError::PendingReplyLost {
                client_id: *client_id,
            });
        };
        if !seen.insert(*client_id) {
            return Err(PendingWriteError::FlushOrderViolation {
                client_id: *client_id,
            });
        }
        if let Some(previous) = *prev_index
            && index < previous
        {
            return Err(PendingWriteError::FlushOrderViolation {
                client_id: *client_id,
            });
        }
        *prev_index = Some(index);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsAcceptPlan {
    pub accepted_tls: usize,
    pub deferred_tls: usize,
    pub accepted_non_tls: usize,
    pub total_accepted: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveExpireCycleKind {
    Slow,
    Fast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveExpireCycleBudget {
    pub slow_cycle_sample_limit: usize,
    pub fast_cycle_sample_limit: usize,
}

impl Default for ActiveExpireCycleBudget {
    fn default() -> Self {
        Self {
            slow_cycle_sample_limit: 64,
            fast_cycle_sample_limit: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveExpireCyclePlan {
    pub kind: ActiveExpireCycleKind,
    pub sample_limit: usize,
    pub start_db_index: usize,
    pub next_db_index: usize,
}

#[must_use]
#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn plan_active_expire_cycle(
    kind: ActiveExpireCycleKind,
    pending_expirable_keys: usize,
    current_db_index: usize,
    db_count: usize,
    budget: ActiveExpireCycleBudget,
) -> ActiveExpireCyclePlan {
    #[cfg(feature = "bench-reference")]
    std::hint::black_box(1_u8);
    let normalized_db_count = db_count.max(1);
    let (start_db_index, next_db_index) = if normalized_db_count == 1 {
        (0, 0)
    } else {
        let start_db_index = current_db_index % normalized_db_count;
        let next_db_index = (start_db_index + 1) % normalized_db_count;
        (start_db_index, next_db_index)
    };
    let configured_limit = match kind {
        ActiveExpireCycleKind::Slow => budget.slow_cycle_sample_limit,
        ActiveExpireCycleKind::Fast => budget.fast_cycle_sample_limit,
    };
    let sample_limit = pending_expirable_keys.min(configured_limit);

    ActiveExpireCyclePlan {
        kind,
        sample_limit,
        start_db_index,
        next_db_index,
    }
}

/// Frozen comparator for the singleton-database active-expire planner benchmark.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
#[must_use]
pub fn plan_active_expire_cycle_reference(
    kind: ActiveExpireCycleKind,
    pending_expirable_keys: usize,
    current_db_index: usize,
    db_count: usize,
    budget: ActiveExpireCycleBudget,
) -> ActiveExpireCyclePlan {
    std::hint::black_box(0_u8);
    let normalized_db_count = db_count.max(1);
    let start_db_index = current_db_index % normalized_db_count;
    let next_db_index = (start_db_index + 1) % normalized_db_count;
    let configured_limit = match kind {
        ActiveExpireCycleKind::Slow => budget.slow_cycle_sample_limit,
        ActiveExpireCycleKind::Fast => budget.fast_cycle_sample_limit,
    };
    let sample_limit = pending_expirable_keys.min(configured_limit);

    ActiveExpireCyclePlan {
        kind,
        sample_limit,
        start_db_index,
        next_db_index,
    }
}

#[must_use]
pub fn run_tick(pending_accepts: usize, pending_commands: usize, budget: TickBudget) -> TickStats {
    let accepted = pending_accepts.min(budget.max_accepts);
    let processed_commands = pending_commands.min(budget.max_commands);
    TickStats {
        accepted,
        processed_commands,
        accept_backlog_remaining: pending_accepts.saturating_sub(accepted),
        command_backlog_remaining: pending_commands.saturating_sub(processed_commands),
    }
}

#[must_use]
pub fn plan_tick(
    pending_accepts: usize,
    pending_commands: usize,
    budget: TickBudget,
    mode: EventLoopMode,
) -> TickPlan {
    let effective_budget = match mode {
        EventLoopMode::Normal => budget,
        EventLoopMode::Blocked => budget.bounded_for_blocked_mode(),
    };
    let stats = run_tick(pending_accepts, pending_commands, effective_budget);
    let poll_timeout_ms = match mode {
        EventLoopMode::Blocked => 0,
        EventLoopMode::Normal if pending_accepts > 0 || pending_commands > 0 => 0,
        EventLoopMode::Normal => 10,
    };

    TickPlan {
        mode,
        poll_timeout_ms,
        phase_order: EVENT_LOOP_PHASE_ORDER,
        stats,
    }
}

#[must_use]
pub fn apply_tls_accept_rate_limit(
    total_accept_budget: usize,
    pending_tls_accepts: usize,
    pending_non_tls_accepts: usize,
    max_new_tls_connections_per_cycle: usize,
) -> TlsAcceptPlan {
    let tls_budget = total_accept_budget.min(max_new_tls_connections_per_cycle);
    let accepted_tls = pending_tls_accepts.min(tls_budget);
    let remaining_accept_budget = total_accept_budget.saturating_sub(accepted_tls);
    let accepted_non_tls = pending_non_tls_accepts.min(remaining_accept_budget);
    let total_accepted = accepted_tls.saturating_add(accepted_non_tls);
    let deferred_tls = pending_tls_accepts.saturating_sub(accepted_tls);

    TlsAcceptPlan {
        accepted_tls,
        deferred_tls,
        accepted_non_tls,
        total_accepted,
    }
}

/// Lightweight, cloneable cooperative cancellation signal shared between a
/// hosted caller/driver and an in-flight connection or operation.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Reason a hosted operation or connection turn stopped before running further work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationStopReason {
    Cancelled,
    DeadlineExceeded,
}

impl OperationStopReason {
    #[must_use]
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::Cancelled => "eventloop.operation.cancelled",
            Self::DeadlineExceeded => "eventloop.operation.deadline_exceeded",
        }
    }
}

/// Explicit caller context for hosted single-threaded server operations:
/// identifies the owning host entity, human-readable label, optional absolute
/// deadline (in driver-supplied milliseconds), and cooperative cancellation handle.
#[derive(Debug, Clone)]
pub struct OperationContext {
    pub owner_id: u64,
    pub label: String,
    pub deadline_ms: Option<u64>,
    pub cancel: CancellationToken,
}

impl OperationContext {
    #[must_use]
    pub fn new(owner_id: u64, label: impl Into<String>) -> Self {
        Self {
            owner_id,
            label: label.into(),
            deadline_ms: None,
            cancel: CancellationToken::new(),
        }
    }

    #[must_use]
    pub fn with_deadline(mut self, deadline_ms: u64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    #[must_use]
    pub fn with_cancel_token(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    #[must_use]
    pub fn cancel_handle(&self) -> CancellationToken {
        self.cancel.clone()
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    #[must_use]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        self.deadline_ms.is_some_and(|deadline| now_ms >= deadline)
    }

    #[must_use]
    pub fn stop_reason(&self, now_ms: u64) -> Option<OperationStopReason> {
        if self.is_cancelled() {
            Some(OperationStopReason::Cancelled)
        } else if self.is_expired(now_ms) {
            Some(OperationStopReason::DeadlineExceeded)
        } else {
            None
        }
    }

    /// Combine a command-level blocking deadline (`u64::MAX` for unbounded) with
    /// this operation's own deadline so the tighter bound always wins.
    #[must_use]
    pub fn effective_deadline_ms(&self, command_deadline_ms: u64) -> u64 {
        match self.deadline_ms {
            Some(op_deadline) => command_deadline_ms.min(op_deadline),
            None => command_deadline_ms,
        }
    }
}

/// Explicit per-connection and per-tick fairness/resource bounds enforced by
/// the single-threaded server and hosted driver so large pipelines, streaming
/// reads, or slow consumers cannot starve peer connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionWorkBudget {
    /// Maximum socket bytes read for one connection in a single turn.
    pub max_read_bytes_per_turn: usize,
    /// Maximum commands executed for one connection in a single turn under contention.
    pub max_commands_per_turn: usize,
    /// Maximum commands executed for one connection when uncontended (1 active client).
    pub max_uncontended_commands_per_turn: usize,
    /// Maximum buffered reply bytes generated by one connection before yielding.
    pub max_reply_bytes_per_turn: usize,
    /// Maximum output bytes synchronously flushed for one connection in a single turn.
    pub max_write_bytes_per_turn: usize,
    /// Global cap on deferred commands executed across all connections in a single tick.
    pub max_commands_per_tick: usize,
    /// Hard ceiling on per-connection unread query buffer bytes (`0` = use runtime default).
    pub max_query_buffer_bytes: usize,
    /// Hard ceiling on per-connection queued output buffer bytes (`0` = use runtime config).
    pub max_output_buffer_bytes: usize,
}

impl Default for ConnectionWorkBudget {
    fn default() -> Self {
        Self {
            max_read_bytes_per_turn: 256 * 1024,
            max_commands_per_turn: TickBudget::BLOCKED_MODE_MAX_COMMANDS,
            max_uncontended_commands_per_turn: 4096,
            max_reply_bytes_per_turn: 16 * 1024 * 1024,
            max_write_bytes_per_turn: 256 * 1024,
            max_commands_per_tick: 4096,
            max_query_buffer_bytes: 0,
            max_output_buffer_bytes: 0,
        }
    }
}

impl ConnectionWorkBudget {
    /// Effective per-turn command limit for the observed active client count.
    #[must_use]
    pub const fn command_limit_for_clients(self, active_clients: usize) -> usize {
        if active_clients > 1 {
            self.max_commands_per_turn
        } else {
            self.max_uncontended_commands_per_turn
        }
    }

    /// Effective per-turn read byte ceiling for the observed active client count.
    #[must_use]
    pub const fn read_limit_for_clients(self, active_clients: usize) -> usize {
        if active_clients > 1 {
            self.max_read_bytes_per_turn
        } else {
            usize::MAX
        }
    }

    /// Effective per-turn synchronous write byte ceiling for the observed active client count.
    #[must_use]
    pub const fn write_limit_for_clients(self, active_clients: usize) -> usize {
        if active_clients > 1 {
            self.max_write_bytes_per_turn
        } else {
            usize::MAX
        }
    }
}

/// Resource accounting recorded per connection/owner and aggregated across the driver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceAccounting {
    pub read_bytes: u64,
    pub written_bytes: u64,
    pub commands_executed: u64,
    pub yields_read_budget: u64,
    pub yields_command_budget: u64,
    pub yields_reply_budget: u64,
    pub yields_write_budget: u64,
    pub cancellations: u64,
    pub deadline_expirations: u64,
    pub output_limit_aborts: u64,
    pub query_limit_aborts: u64,
    pub peak_read_buf_bytes: usize,
    pub peak_write_buf_bytes: usize,
    pub total_wakes: u64,
    pub duplicate_wakes_prevented: u64,
}

impl ResourceAccounting {
    pub fn observe_buffers(&mut self, read_buf_bytes: usize, write_buf_bytes: usize) {
        self.peak_read_buf_bytes = self.peak_read_buf_bytes.max(read_buf_bytes);
        self.peak_write_buf_bytes = self.peak_write_buf_bytes.max(write_buf_bytes);
    }

    pub fn merge_from(&mut self, other: Self) {
        self.read_bytes = self.read_bytes.saturating_add(other.read_bytes);
        self.written_bytes = self.written_bytes.saturating_add(other.written_bytes);
        self.commands_executed = self
            .commands_executed
            .saturating_add(other.commands_executed);
        self.yields_read_budget = self
            .yields_read_budget
            .saturating_add(other.yields_read_budget);
        self.yields_command_budget = self
            .yields_command_budget
            .saturating_add(other.yields_command_budget);
        self.yields_reply_budget = self
            .yields_reply_budget
            .saturating_add(other.yields_reply_budget);
        self.yields_write_budget = self
            .yields_write_budget
            .saturating_add(other.yields_write_budget);
        self.cancellations = self.cancellations.saturating_add(other.cancellations);
        self.deadline_expirations = self
            .deadline_expirations
            .saturating_add(other.deadline_expirations);
        self.output_limit_aborts = self
            .output_limit_aborts
            .saturating_add(other.output_limit_aborts);
        self.query_limit_aborts = self
            .query_limit_aborts
            .saturating_add(other.query_limit_aborts);
        self.peak_read_buf_bytes = self.peak_read_buf_bytes.max(other.peak_read_buf_bytes);
        self.peak_write_buf_bytes = self.peak_write_buf_bytes.max(other.peak_write_buf_bytes);
        self.total_wakes = self.total_wakes.saturating_add(other.total_wakes);
        self.duplicate_wakes_prevented = self
            .duplicate_wakes_prevented
            .saturating_add(other.duplicate_wakes_prevented);
    }
}

/// Deduplicated FIFO fair rotation queue for deferred connections.
///
/// Guarantees that a connection yielding its read, command, or write budget is
/// moved to the back so waiting peers receive turns in strict round-robin order.
#[derive(Debug, Clone)]
pub struct FairQueue<T: Copy + Ord> {
    order: VecDeque<T>,
    members: BTreeSet<T>,
}

impl<T: Copy + Ord> Default for FairQueue<T> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            members: BTreeSet::new(),
        }
    }
}

impl<T: Copy + Ord> FairQueue<T> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_back(&mut self, item: T) -> bool {
        if self.members.insert(item) {
            self.order.push_back(item);
            true
        } else {
            false
        }
    }

    pub fn pop_front(&mut self) -> Option<T> {
        while let Some(item) = self.order.pop_front() {
            if self.members.remove(&item) {
                return Some(item);
            }
        }
        None
    }

    pub fn remove(&mut self, item: &T) -> bool {
        if self.members.remove(item) {
            self.order.retain(|queued| queued != item);
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn contains(&self, item: &T) -> bool {
        self.members.contains(item)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.members.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.members.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.order.iter()
    }
}

/// Offline trace-replay and model-checking validators kept explicitly distinct
/// from the live `fr-server` amortized `TickBudget` / accept-path runtime hooks.
pub mod offline_validators {
    pub use super::{
        EVENT_LOOP_PHASE_ORDER, EventLoopPhase, PhaseReplayError, apply_tls_accept_rate_limit,
        replay_phase_trace, validate_ae_barrier_order, validate_pending_write_delivery,
    };
}

#[cfg(test)]
mod tests {
    use super::{
        AcceptPathError, ActiveExpireCycleBudget, ActiveExpireCycleKind, BarrierOrderError,
        BootstrapError, EVENT_LOOP_PHASE_ORDER, EventLoopMode, EventLoopPhase, FdRegistrationError,
        LoopBootstrap, PendingWriteError, PhaseReplayError, ReadPathError, ReadinessCallback,
        TickBudget, apply_tls_accept_rate_limit, plan_active_expire_cycle, plan_fd_setsize_growth,
        plan_readiness_callback_order, plan_tick, replay_phase_trace, run_tick,
        validate_accept_path, validate_ae_barrier_order, validate_bootstrap,
        validate_fd_registration_bounds, validate_pending_write_delivery, validate_read_path,
    };

    #[test]
    fn tick_respects_budget() {
        let stats = run_tick(
            100,
            10_000,
            TickBudget {
                max_accepts: 10,
                max_commands: 500,
            },
        );
        assert_eq!(stats.accepted, 10);
        assert_eq!(stats.processed_commands, 500);
        assert_eq!(stats.accept_backlog_remaining, 90);
        assert_eq!(stats.command_backlog_remaining, 9_500);
    }

    #[test]
    fn fr_p2c_001_u001_phase_order_is_deterministic() {
        let plan = plan_tick(0, 0, TickBudget::default(), EventLoopMode::Normal);
        assert_eq!(plan.phase_order, EVENT_LOOP_PHASE_ORDER);
    }

    #[test]
    fn fr_p2c_001_u003_no_sleep_path_sets_zero_poll_timeout() {
        let plan = plan_tick(0, 7, TickBudget::default(), EventLoopMode::Normal);
        assert_eq!(plan.poll_timeout_ms, 0);
    }

    #[test]
    fn fr_p2c_001_u003_idle_path_uses_blocking_timeout() {
        let plan = plan_tick(0, 0, TickBudget::default(), EventLoopMode::Normal);
        assert_eq!(plan.poll_timeout_ms, 10);
    }

    #[test]
    fn fr_p2c_001_u002_barrier_order_preserves_writable_before_readable() {
        let observed = plan_readiness_callback_order(true, true, true);
        assert_eq!(observed.first, Some(ReadinessCallback::Writable));
        assert_eq!(observed.second, Some(ReadinessCallback::Readable));
        validate_ae_barrier_order(true, true, true, observed).expect("barrier order valid");
    }

    #[test]
    fn fr_p2c_001_u002_barrier_order_violation_is_rejected() {
        let err = validate_ae_barrier_order(
            true,
            true,
            true,
            super::CallbackDispatchOrder {
                first: Some(ReadinessCallback::Readable),
                second: Some(ReadinessCallback::Writable),
            },
        )
        .expect_err("must reject readable-before-writable order under barrier");
        assert_eq!(err, BarrierOrderError::AeBarrierViolation);
        assert_eq!(err.reason_code(), "eventloop.ae_barrier_violation");
    }

    #[test]
    fn fr_p2c_001_u002_barrier_order_property_covers_readiness_combinations() {
        for readable_ready in [false, true] {
            for writable_ready in [false, true] {
                let observed = plan_readiness_callback_order(readable_ready, writable_ready, true);
                if readable_ready && writable_ready {
                    validate_ae_barrier_order(true, true, true, observed)
                        .expect("barrier validation succeeds for planned order");
                } else {
                    validate_ae_barrier_order(readable_ready, writable_ready, true, observed)
                        .expect("barrier validation is vacuously true without dual readiness");
                }
            }
        }
    }

    #[test]
    fn fr_p2c_001_u004_fd_registration_rejects_out_of_range_descriptor() {
        let err = validate_fd_registration_bounds(64, 64).expect_err("fd must be in range");
        assert_eq!(
            err,
            FdRegistrationError::FdOutOfRange {
                fd: 64,
                setsize: 64
            }
        );
        assert_eq!(err.reason_code(), "eventloop.fd_out_of_range");
    }

    #[test]
    fn fr_p2c_001_u004_fd_resize_growth_is_deterministic() {
        let grown = plan_fd_setsize_growth(64, 120, 1_024).expect("must grow");
        assert_eq!(grown, 128);
    }

    #[test]
    fn fr_p2c_001_u004_fd_resize_failure_reports_reason_code() {
        let err = plan_fd_setsize_growth(64, 2_048, 1_024).expect_err("must fail");
        assert_eq!(
            err,
            FdRegistrationError::FdResizeFailure {
                requested_fd: 2_048,
                max_setsize: 1_024
            }
        );
        assert_eq!(err.reason_code(), "eventloop.fd_resize_failure");
    }

    #[test]
    fn fr_p2c_001_u004_fd_resize_rejects_impossible_max_descriptor() {
        let err = plan_fd_setsize_growth(64, usize::MAX, usize::MAX)
            .expect_err("usize::MAX fd cannot fit in any setsize");
        assert_eq!(
            err,
            FdRegistrationError::FdResizeFailure {
                requested_fd: usize::MAX,
                max_setsize: usize::MAX
            }
        );
        assert_eq!(err.reason_code(), "eventloop.fd_resize_failure");
    }

    #[test]
    fn fr_p2c_001_u005_blocked_mode_bounded_scope() {
        let plan = plan_tick(
            100,
            10_000,
            TickBudget {
                max_accepts: 64,
                max_commands: 4_096,
            },
            EventLoopMode::Blocked,
        );
        assert_eq!(plan.poll_timeout_ms, 0);
        assert_eq!(plan.stats.accepted, TickBudget::BLOCKED_MODE_MAX_ACCEPTS);
        assert_eq!(
            plan.stats.processed_commands,
            TickBudget::BLOCKED_MODE_MAX_COMMANDS
        );
    }

    #[test]
    fn fr_p2c_001_u005_blocked_mode_does_not_expand_budget() {
        let plan = plan_tick(
            100,
            100,
            TickBudget {
                max_accepts: 0,
                max_commands: 7,
            },
            EventLoopMode::Blocked,
        );
        assert_eq!(plan.stats.accepted, 0);
        assert_eq!(plan.stats.processed_commands, 7);
    }

    #[test]
    fn fr_p2c_001_u006_accept_path_rejects_over_maxclients() {
        let err = validate_accept_path(10_000, 10_000, true).expect_err("must reject");
        assert_eq!(
            err,
            AcceptPathError::MaxClientsReached {
                current_clients: 10_000,
                max_clients: 10_000
            }
        );
        assert_eq!(err.reason_code(), "eventloop.accept.maxclients_reached");
    }

    #[test]
    fn fr_p2c_001_u006_accept_path_detects_handler_bind_failure() {
        let err = validate_accept_path(9_999, 10_000, false).expect_err("bind must fail");
        assert_eq!(err, AcceptPathError::HandlerBindFailure);
        assert_eq!(err.reason_code(), "eventloop.accept.handler_bind_failure");
    }

    #[test]
    fn fr_p2c_001_u007_read_path_enforces_query_buffer_limit() {
        let err = validate_read_path(6, 5, 10, false).expect_err("must exceed limit");
        assert_eq!(
            err,
            ReadPathError::QueryBufferLimitExceeded {
                observed: 11,
                limit: 10
            }
        );
        assert_eq!(err.reason_code(), "eventloop.read.querybuf_limit_exceeded");
    }

    #[test]
    fn read_path_rejects_query_buffer_length_overflow() {
        let err = validate_read_path(usize::MAX - 1, 2, usize::MAX, false)
            .expect_err("overflow must fail closed");
        assert_eq!(
            err,
            ReadPathError::QueryBufferLimitExceeded {
                observed: usize::MAX,
                limit: usize::MAX
            }
        );
        assert_eq!(err.reason_code(), "eventloop.read.querybuf_limit_exceeded");
    }

    #[test]
    fn fr_p2c_001_u008_read_path_terminates_on_fatal_error() {
        let err = validate_read_path(0, 0, 32, true).expect_err("fatal read must disconnect");
        assert_eq!(err, ReadPathError::FatalErrorDisconnect);
        assert_eq!(err.reason_code(), "eventloop.read.fatal_error_disconnect");
    }

    #[test]
    fn fr_p2c_001_u009_pending_write_delivery_accepts_prefix_flushes() {
        let queued = [11_u64, 13, 17, 19];
        for split in 0..=queued.len() {
            let flushed = &queued[..split];
            let pending = &queued[split..];
            validate_pending_write_delivery(&queued, flushed, pending)
                .expect("prefix flush must preserve delivery integrity");
        }
    }

    #[test]
    fn fr_p2c_001_u009_pending_write_delivery_rejects_reordered_flushes() {
        let queued = [11_u64, 13, 17];
        let err = validate_pending_write_delivery(&queued, &[13, 11], &[17])
            .expect_err("reordered flush must fail");
        assert_eq!(
            err,
            PendingWriteError::FlushOrderViolation { client_id: 11 }
        );
        assert_eq!(err.reason_code(), "eventloop.write.flush_order_violation");
    }

    #[test]
    fn fr_p2c_001_u009_pending_write_delivery_rejects_missing_replies() {
        let queued = [11_u64, 13, 17];
        let err = validate_pending_write_delivery(&queued, &[11], &[17])
            .expect_err("missing client reply must fail");
        assert_eq!(err, PendingWriteError::PendingReplyLost { client_id: 13 });
        assert_eq!(err.reason_code(), "eventloop.write.pending_reply_lost");
    }

    #[test]
    fn fr_p2c_001_u011_replay_trace_accepts_single_tick() {
        let ticks = replay_phase_trace(&EVENT_LOOP_PHASE_ORDER).expect("single tick");
        assert_eq!(ticks, 1);
    }

    #[test]
    fn fr_p2c_001_u011_replay_trace_accepts_multiple_ticks() {
        let mut trace = Vec::new();
        trace.extend_from_slice(&EVENT_LOOP_PHASE_ORDER);
        trace.extend_from_slice(&EVENT_LOOP_PHASE_ORDER);
        let ticks = replay_phase_trace(&trace).expect("two ticks");
        assert_eq!(ticks, 2);
    }

    #[test]
    fn fr_p2c_001_u011_replay_trace_rejects_invalid_transition() {
        let err = replay_phase_trace(&[
            EventLoopPhase::BeforeSleep,
            EventLoopPhase::FileDispatch,
            EventLoopPhase::AfterSleep,
        ])
        .expect_err("invalid transition");
        assert_eq!(
            err,
            PhaseReplayError::StageTransitionInvalid {
                from: EventLoopPhase::BeforeSleep,
                to: EventLoopPhase::FileDispatch
            }
        );
        assert_eq!(
            err.reason_code(),
            "eventloop.dispatch.stage_transition_invalid"
        );
    }

    #[test]
    fn fr_p2c_001_u011_replay_trace_rejects_missing_main_loop_entry() {
        let err = replay_phase_trace(&[EventLoopPhase::Poll]).expect_err("missing entry");
        assert_eq!(
            err,
            PhaseReplayError::MissingMainLoopEntry {
                first: EventLoopPhase::Poll
            }
        );
        assert_eq!(err.reason_code(), "eventloop.main_loop_entry_missing");
    }

    #[test]
    fn fr_p2c_001_u011_replay_trace_rejects_partial_tick() {
        let err = replay_phase_trace(&[
            EventLoopPhase::BeforeSleep,
            EventLoopPhase::Poll,
            EventLoopPhase::FileDispatch,
        ])
        .expect_err("partial tick");
        assert_eq!(err, PhaseReplayError::PartialTick { observed: 3 });
        assert_eq!(err.reason_code(), "eventloop.dispatch.order_mismatch");
    }

    #[test]
    fn fr_p2c_001_u010_bootstrap_accepts_required_hooks_and_timer() {
        validate_bootstrap(LoopBootstrap::fully_wired()).expect("fully wired");
    }

    #[test]
    fn fr_p2c_001_u010_bootstrap_rejects_missing_hooks() {
        let err = validate_bootstrap(LoopBootstrap {
            before_sleep_hook_installed: false,
            after_sleep_hook_installed: true,
            server_cron_timer_installed: true,
        })
        .expect_err("missing hook");
        assert_eq!(err, BootstrapError::BeforeSleepHookMissing);
        assert_eq!(err.reason_code(), "eventloop.hook_install_missing");
    }

    #[test]
    fn fr_p2c_001_u010_bootstrap_rejects_missing_server_cron_timer() {
        let err = validate_bootstrap(LoopBootstrap {
            before_sleep_hook_installed: true,
            after_sleep_hook_installed: true,
            server_cron_timer_installed: false,
        })
        .expect_err("missing timer");
        assert_eq!(err, BootstrapError::ServerCronTimerMissing);
        assert_eq!(err.reason_code(), "eventloop.server_cron_timer_missing");
    }

    #[test]
    fn fr_p2c_009_u011_tls_accept_limit_clamps_tls_accepts() {
        let plan = apply_tls_accept_rate_limit(10, 15, 5, 4);
        assert_eq!(plan.accepted_tls, 4);
        assert_eq!(plan.deferred_tls, 11);
        assert_eq!(plan.accepted_non_tls, 5);
        assert_eq!(plan.total_accepted, 9);
    }

    #[test]
    fn fr_p2c_009_u011_tls_accept_limit_preserves_non_tls_when_tls_is_zero() {
        let plan = apply_tls_accept_rate_limit(8, 6, 10, 0);
        assert_eq!(plan.accepted_tls, 0);
        assert_eq!(plan.deferred_tls, 6);
        assert_eq!(plan.accepted_non_tls, 8);
        assert_eq!(plan.total_accepted, 8);
    }

    #[test]
    fn fr_p2c_009_u011_tls_accept_limit_respects_global_accept_budget() {
        let plan = apply_tls_accept_rate_limit(3, 2, 8, 5);
        assert_eq!(plan.accepted_tls, 2);
        assert_eq!(plan.deferred_tls, 0);
        assert_eq!(plan.accepted_non_tls, 1);
        assert_eq!(plan.total_accepted, 3);
    }

    #[test]
    fn fr_p2c_008_u002_active_expire_cycle_budget_is_deterministic() {
        let budget = ActiveExpireCycleBudget::default();
        let fast_plan = plan_active_expire_cycle(ActiveExpireCycleKind::Fast, 99, 0, 1, budget);
        assert_eq!(fast_plan.sample_limit, budget.fast_cycle_sample_limit);
        assert_eq!(fast_plan.start_db_index, 0);
        assert_eq!(fast_plan.next_db_index, 0);

        let slow_plan = plan_active_expire_cycle(ActiveExpireCycleKind::Slow, 99, 0, 1, budget);
        assert_eq!(slow_plan.sample_limit, budget.slow_cycle_sample_limit);
        assert_eq!(slow_plan.start_db_index, 0);
        assert_eq!(slow_plan.next_db_index, 0);
    }

    #[test]
    fn fr_p2c_008_u002_active_expire_cycle_rotates_db_index_fairly() {
        let budget = ActiveExpireCycleBudget::default();
        let plan = plan_active_expire_cycle(ActiveExpireCycleKind::Slow, 2, 1, 4, budget);
        assert_eq!(plan.start_db_index, 1);
        assert_eq!(plan.next_db_index, 2);
        assert_eq!(plan.sample_limit, 2);

        let wrapped = plan_active_expire_cycle(ActiveExpireCycleKind::Slow, 2, 3, 4, budget);
        assert_eq!(wrapped.start_db_index, 3);
        assert_eq!(wrapped.next_db_index, 0);
    }

    #[test]
    fn fr_p2c_008_u002_active_expire_cycle_handles_zero_db_count() {
        let budget = ActiveExpireCycleBudget::default();
        let plan = plan_active_expire_cycle(ActiveExpireCycleKind::Fast, 3, 77, 0, budget);
        assert_eq!(plan.start_db_index, 0);
        assert_eq!(plan.next_db_index, 0);
    }

    /// Lock the contract for the structured corpus seeds in
    /// `fuzz/corpus/fuzz_eventloop_validators/`. The fuzz target's
    /// `fuzz_raw_phase_trace` converts each input byte to an
    /// `EventLoopPhase` via `byte % 5` and asserts
    /// `replay_phase_trace == model_replay_phase_trace`.
    ///
    /// The seed generator
    /// (`fuzz/scripts/gen_eventloop_validators_seeds.py`) crafts
    /// byte streams hitting every meaningful phase ordering:
    /// canonical / truncated / out-of-order / repetitions /
    /// alternations / boundary lengths / ASCII-mapped sequences.
    ///
    /// Verifies every seed's `replay_phase_trace(trace)` matches an
    /// independent replay model — same invariant the fuzz target
    /// ultimately depends on. Pinned outcomes for the canonical
    /// 1-iteration / 2-iteration / empty traces. Asserts the full
    /// seed-file set against silent regression.
    #[test]
    fn fuzz_eventloop_validators_corpus_matches_documented_contract() -> Result<(), String> {
        use std::path::Path;

        let corpus_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/corpus/fuzz_eventloop_validators");
        if !corpus_root.exists() {
            return Ok(());
        }

        // Mirror the harness's phase_from_byte: byte % 5 → phase.
        fn phase_from_byte(byte: u8) -> EventLoopPhase {
            match byte % 5 {
                0 => EventLoopPhase::BeforeSleep,
                1 => EventLoopPhase::Poll,
                2 => EventLoopPhase::FileDispatch,
                3 => EventLoopPhase::TimeDispatch,
                _ => EventLoopPhase::AfterSleep,
            }
        }

        fn expected_next_phase(phase: EventLoopPhase) -> EventLoopPhase {
            match phase {
                EventLoopPhase::BeforeSleep => EventLoopPhase::Poll,
                EventLoopPhase::Poll => EventLoopPhase::FileDispatch,
                EventLoopPhase::FileDispatch => EventLoopPhase::TimeDispatch,
                EventLoopPhase::TimeDispatch => EventLoopPhase::AfterSleep,
                EventLoopPhase::AfterSleep => EventLoopPhase::BeforeSleep,
            }
        }

        fn model_replay_phase_trace(trace: &[EventLoopPhase]) -> Result<usize, PhaseReplayError> {
            let Some((&first, rest)) = trace.split_first() else {
                return Err(PhaseReplayError::EmptyTrace);
            };
            if first != EventLoopPhase::BeforeSleep {
                return Err(PhaseReplayError::MissingMainLoopEntry { first });
            }

            let mut completed_ticks = 0usize;
            let mut current = first;
            for &next in rest {
                let expected = expected_next_phase(current);
                if next != expected {
                    return Err(PhaseReplayError::StageTransitionInvalid {
                        from: current,
                        to: next,
                    });
                }
                current = next;
                if current == EventLoopPhase::AfterSleep {
                    completed_ticks = completed_ticks.saturating_add(1);
                }
            }

            if current != EventLoopPhase::AfterSleep {
                return Err(PhaseReplayError::PartialTick {
                    observed: trace.len(),
                });
            }
            Ok(completed_ticks)
        }

        const MAX_TRACE_LEN: usize = 64;

        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&corpus_root)
            .map_err(|err| format!("read fuzz_eventloop_validators corpus: {err}"))?
        {
            let entry =
                entry.map_err(|err| format!("read fuzz_eventloop_validators entry: {err}"))?;
            let is_file = entry
                .file_type()
                .map_err(|err| format!("read fuzz_eventloop_validators file type: {err}"))?
                .is_file();
            let name = entry.file_name().into_string().map_err(|name| {
                format!("fuzz_eventloop_validators seed filename is not UTF-8: {name:?}")
            })?;
            if is_file {
                entries.push(name);
            }
        }
        entries.sort_unstable();
        assert!(
            entries.len() >= 17,
            "fuzz_eventloop_validators corpus must have >= 17 seed files; got {}",
            entries.len()
        );

        for name in &entries {
            let bytes = std::fs::read(corpus_root.join(name))
                .map_err(|err| format!("read seed {name}: {err}"))?;
            let trace: Vec<EventLoopPhase> = bytes
                .iter()
                .take(MAX_TRACE_LEN)
                .map(|byte| phase_from_byte(*byte))
                .collect();
            assert_eq!(
                replay_phase_trace(&trace),
                model_replay_phase_trace(&trace),
                "seed {name}: replay_phase_trace drifted from the corpus shadow model"
            );
        }

        // Pinned outcome: canonical loop iteration replays cleanly.
        let canonical_trace = vec![
            EventLoopPhase::BeforeSleep,
            EventLoopPhase::Poll,
            EventLoopPhase::FileDispatch,
            EventLoopPhase::TimeDispatch,
            EventLoopPhase::AfterSleep,
        ];
        assert!(
            replay_phase_trace(&canonical_trace).is_ok(),
            "canonical loop iteration must replay without error"
        );

        // Two full iterations also clean.
        let two_iterations: Vec<EventLoopPhase> = canonical_trace
            .iter()
            .chain(canonical_trace.iter())
            .copied()
            .collect();
        assert!(
            replay_phase_trace(&two_iterations).is_ok(),
            "two canonical iterations must replay without error"
        );

        // Empty trace: replay rejects with EmptyTrace per the
        // documented contract — the loop must enter BeforeSleep
        // at least once.
        assert!(
            matches!(replay_phase_trace(&[]), Err(PhaseReplayError::EmptyTrace)),
            "empty trace must surface EmptyTrace error"
        );

        // Single BeforeSleep without follow-up: PartialTick.
        assert!(
            matches!(
                replay_phase_trace(&[EventLoopPhase::BeforeSleep]),
                Err(PhaseReplayError::PartialTick { .. })
            ),
            "BeforeSleep alone must surface PartialTick"
        );

        // First phase != BeforeSleep: MissingMainLoopEntry.
        assert!(
            matches!(
                replay_phase_trace(&[EventLoopPhase::Poll]),
                Err(PhaseReplayError::MissingMainLoopEntry { .. })
            ),
            "non-BeforeSleep first phase must surface MissingMainLoopEntry"
        );
        Ok(())
    }

    #[test]
    fn operation_context_cancellation_deadline_and_accounting_behave_deterministically() {
        use super::{
            CancellationToken, ConnectionWorkBudget, FairQueue, OperationContext,
            OperationStopReason, ResourceAccounting,
        };

        let token = CancellationToken::new();
        let ctx = OperationContext::new(42, "zone:orders/conn:7")
            .with_deadline(1_500)
            .with_cancel_token(token.clone());
        assert_eq!(ctx.owner_id, 42);
        assert_eq!(ctx.label, "zone:orders/conn:7");
        assert_eq!(ctx.stop_reason(1_499), None);
        assert_eq!(ctx.effective_deadline_ms(5_000), 1_500);
        assert_eq!(ctx.effective_deadline_ms(1_200), 1_200);
        assert_eq!(
            ctx.stop_reason(1_500),
            Some(OperationStopReason::DeadlineExceeded)
        );
        assert_eq!(
            OperationStopReason::DeadlineExceeded.reason_code(),
            "eventloop.operation.deadline_exceeded"
        );

        token.cancel();
        assert_eq!(ctx.stop_reason(1_000), Some(OperationStopReason::Cancelled));
        assert_eq!(
            OperationStopReason::Cancelled.reason_code(),
            "eventloop.operation.cancelled"
        );

        let budget = ConnectionWorkBudget::default();
        assert_eq!(budget.command_limit_for_clients(1), 4096);
        assert_eq!(budget.command_limit_for_clients(2), 128);
        assert_eq!(budget.read_limit_for_clients(1), usize::MAX);
        assert_eq!(budget.read_limit_for_clients(2), 256 * 1024);
        assert_eq!(budget.write_limit_for_clients(2), 256 * 1024);

        let mut q = FairQueue::new();
        assert!(q.push_back(10u64));
        assert!(q.push_back(20u64));
        assert!(!q.push_back(10u64));
        assert!(q.push_back(30u64));
        assert_eq!(q.pop_front(), Some(10));
        assert!(q.push_back(10));
        assert_eq!(q.pop_front(), Some(20));
        assert!(q.remove(&30));
        assert_eq!(q.pop_front(), Some(10));
        assert_eq!(q.pop_front(), None);

        let mut a = ResourceAccounting {
            read_bytes: 100,
            commands_executed: 5,
            cancellations: 1,
            peak_read_buf_bytes: 512,
            ..ResourceAccounting::default()
        };
        let b = ResourceAccounting {
            read_bytes: 250,
            commands_executed: 7,
            deadline_expirations: 2,
            peak_read_buf_bytes: 256,
            peak_write_buf_bytes: 1024,
            ..ResourceAccounting::default()
        };
        a.merge_from(b);
        assert_eq!(a.read_bytes, 350);
        assert_eq!(a.commands_executed, 12);
        assert_eq!(a.cancellations, 1);
        assert_eq!(a.deadline_expirations, 2);
        assert_eq!(a.peak_read_buf_bytes, 512);
        assert_eq!(a.peak_write_buf_bytes, 1024);
    }
}
