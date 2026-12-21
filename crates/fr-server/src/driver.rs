//! Separated, runtime-owned transport and command execution driver.
//!
//! Splits socket/buffer progression (`step_transport`) from Redis command
//! execution and timer resolution (`step_commands_and_timers`) so an external
//! runtime or test harness can supply readiness notifications, deterministic
//! timestamps, explicit caller [`OperationContext`] (owner, label, deadline,
//! cancellation), and per-connection [`ConnectionWorkBudget`] bounds without
//! altering Redis command ordering or `MULTI`/`EXEC` transaction semantics.
//!
//! Note on service qualification: this driver eliminates hidden wall-clock
//! reads and unbounded per-connection loops inside the single-threaded core,
//! while keeping native FrankenOS service claims explicitly gated on host
//! process/network isolation and external dependency qualification.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fr_command::{frame_to_argv, stream_read_argument_positions};
use fr_eventloop::{
    AcceptPathError, ActiveExpireCycleKind, CancellationToken, ConnectionWorkBudget, FairQueue,
    OperationContext, OperationStopReason, ResourceAccounting, validate_accept_path,
    validate_read_path,
};
use fr_protocol::{RespFrame, RespParseError, parse_frame_with_config};
use fr_repl::ReplOffset;
use fr_runtime::{ClientSession, ClientUnblockMode, Runtime};
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token};

use crate::{InlineParseResult, should_try_inline_parsing, try_parse_inline};

/// Stable driver-scoped connection identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConnId(pub u64);

/// External readiness notification supplied by a runtime-owned reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessEvent {
    pub conn_id: ConnId,
    pub readable: bool,
    pub writable: bool,
    pub read_closed: bool,
    pub error: bool,
}

impl ReadinessEvent {
    #[must_use]
    pub const fn readable(conn_id: ConnId) -> Self {
        Self {
            conn_id,
            readable: true,
            writable: false,
            read_closed: false,
            error: false,
        }
    }

    #[must_use]
    pub const fn writable(conn_id: ConnId) -> Self {
        Self {
            conn_id,
            readable: false,
            writable: true,
            read_closed: false,
            error: false,
        }
    }

    #[must_use]
    pub const fn closed(conn_id: ConnId) -> Self {
        Self {
            conn_id,
            readable: true,
            writable: false,
            read_closed: true,
            error: false,
        }
    }
}

/// Abstract non-blocking byte stream owned by the transport layer.
pub trait TransportEndpoint {
    fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize>;
    fn shutdown(&mut self);
}

/// Real non-blocking TCP transport backed by `mio::net::TcpStream`.
pub struct TcpTransportEndpoint {
    stream: TcpStream,
}

impl TcpTransportEndpoint {
    #[must_use]
    pub fn new(stream: TcpStream) -> Self {
        Self { stream }
    }

    pub fn stream_mut(&mut self) -> &mut TcpStream {
        &mut self.stream
    }
}

impl TransportEndpoint for TcpTransportEndpoint {
    fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn shutdown(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Debug, Default)]
struct MemoryPipeState {
    client_to_server: VecDeque<u8>,
    server_to_client: VecDeque<u8>,
    client_closed: bool,
    server_closed: bool,
    /// When `Some(n)`, the client-receive buffer caps queued bytes at `n` and
    /// returns `WouldBlock` once full (deterministically modeling a slow consumer).
    server_write_window: Option<usize>,
    /// Optional per-call read cap for testing partial reads.
    max_read_chunk: Option<usize>,
    /// Optional per-call write cap for testing partial writes.
    max_write_chunk: Option<usize>,
    /// Inject a fatal socket error on the next read or write.
    inject_error: bool,
}

/// Deterministic in-memory non-blocking transport endpoint for unit/simulation drivers.
#[derive(Debug, Clone)]
pub struct MemoryTransportEndpoint {
    state: Arc<Mutex<MemoryPipeState>>,
}

/// Client-side handle paired with [`MemoryTransportEndpoint`].
#[derive(Debug, Clone)]
pub struct MemoryClientPeer {
    state: Arc<Mutex<MemoryPipeState>>,
}

impl MemoryTransportEndpoint {
    /// Create a connected `(server_endpoint, client_peer)` pair.
    #[must_use]
    pub fn pair() -> (Self, MemoryClientPeer) {
        let state = Arc::new(Mutex::new(MemoryPipeState::default()));
        (
            Self {
                state: Arc::clone(&state),
            },
            MemoryClientPeer { state },
        )
    }
}

impl MemoryClientPeer {
    pub fn push_input(&self, bytes: &[u8]) {
        if let Ok(mut guard) = self.state.lock() {
            guard.client_to_server.extend(bytes);
        }
    }

    pub fn push_command(&self, parts: &[&[u8]]) {
        let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
        for part in parts {
            wire.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
            wire.extend_from_slice(part);
            wire.extend_from_slice(b"\r\n");
        }
        self.push_input(&wire);
    }

    #[must_use]
    pub fn take_output(&self) -> Vec<u8> {
        self.state
            .lock()
            .map(|mut guard| guard.server_to_client.drain(..).collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn output_len(&self) -> usize {
        self.state
            .lock()
            .map(|guard| guard.server_to_client.len())
            .unwrap_or(0)
    }

    /// Cap how many unread bytes the server may write into `server_to_client`
    /// before receiving `WouldBlock` (simulating a full kernel TCP send buffer).
    pub fn set_write_window(&self, window: Option<usize>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.server_write_window = window;
        }
    }

    pub fn set_chunk_limits(&self, max_read: Option<usize>, max_write: Option<usize>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.max_read_chunk = max_read;
            guard.max_write_chunk = max_write;
        }
    }

    pub fn close_client(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.client_closed = true;
        }
    }

    pub fn inject_transport_error(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.inject_error = true;
        }
    }

    #[must_use]
    pub fn is_server_closed(&self) -> bool {
        self.state
            .lock()
            .map(|guard| guard.server_closed)
            .unwrap_or(true)
    }
}

impl TransportEndpoint for MemoryTransportEndpoint {
    fn read_bytes(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("memory transport poisoned"))?;
        if guard.inject_error {
            return Err(io::Error::new(
                ErrorKind::ConnectionReset,
                "injected transport error",
            ));
        }
        if guard.client_to_server.is_empty() {
            if guard.client_closed {
                return Ok(0);
            }
            return Err(io::Error::new(ErrorKind::WouldBlock, "no input ready"));
        }
        let limit = guard
            .max_read_chunk
            .map_or(buf.len(), |cap| buf.len().min(cap));
        let take = limit.min(guard.client_to_server.len());
        for slot in &mut buf[..take] {
            *slot = guard.client_to_server.pop_front().unwrap_or(0);
        }
        Ok(take)
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("memory transport poisoned"))?;
        if guard.inject_error {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "injected write error",
            ));
        }
        if guard.server_closed {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "server closed"));
        }
        let mut allow = buf.len();
        if let Some(cap) = guard.max_write_chunk {
            allow = allow.min(cap);
        }
        if let Some(window) = guard.server_write_window {
            let free = window.saturating_sub(guard.server_to_client.len());
            if free == 0 {
                return Err(io::Error::new(
                    ErrorKind::WouldBlock,
                    "slow consumer window full",
                ));
            }
            allow = allow.min(free);
        }
        if allow == 0 {
            return Err(io::Error::new(ErrorKind::WouldBlock, "zero write window"));
        }
        guard.server_to_client.extend(&buf[..allow]);
        Ok(allow)
    }

    fn shutdown(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.server_closed = true;
        }
    }
}

/// Summary of transport work performed in one `step_transport` call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransportStepReport {
    pub bytes_read: usize,
    pub bytes_written: usize,
    pub connections_closed: usize,
    pub read_budget_yields: usize,
    pub write_budget_yields: usize,
}

/// Summary of command execution and timer resolution in one `step_commands_and_timers` call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionStepReport {
    pub commands_executed: usize,
    pub command_budget_yields: usize,
    pub reply_budget_yields: usize,
    pub blocked_wakes: usize,
    pub blocked_timeouts: usize,
    pub cancellations: usize,
    pub connections_reaped: usize,
}

/// Combined step report when running transport + execution in sequence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriverStepReport {
    pub transport: TransportStepReport,
    pub execution: ExecutionStepReport,
}

/// Auditable point-in-time snapshot of live queues, waiters, reservations, and accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedDriverSnapshot {
    pub live_connections: usize,
    pub live_blocked_waiters: usize,
    pub live_blocking_keys: usize,
    pub live_timeout_entries: usize,
    pub runtime_blocked_client_ids: usize,
    pub deferred_reads: usize,
    pub deferred_commands: usize,
    pub paused_connections: usize,
    pub active_watch_reservations: usize,
    pub active_multi_queued_commands: usize,
    pub aggregate_accounting: ResourceAccounting,
}

#[derive(Debug, Clone)]
enum DriverBlockingOp {
    BLpop {
        keys: Vec<Vec<u8>>,
    },
    BRpop {
        keys: Vec<Vec<u8>>,
    },
    BLmove {
        source: Vec<u8>,
    },
    BZpopMax {
        keys: Vec<Vec<u8>>,
    },
    BZpopMin {
        keys: Vec<Vec<u8>>,
    },
    BLmpop {
        argv: Vec<Vec<u8>>,
    },
    BZmpop {
        argv: Vec<Vec<u8>>,
    },
    BXread {
        argv: Vec<Vec<u8>>,
    },
    BXreadgroup {
        argv: Vec<Vec<u8>>,
    },
    Wait {
        argv: Vec<Vec<u8>>,
        required_offset: ReplOffset,
    },
    Waitaof {
        argv: Vec<Vec<u8>>,
        required_offset: ReplOffset,
    },
}

impl DriverBlockingOp {
    fn keys(&self) -> Vec<Vec<u8>> {
        match self {
            Self::BLpop { keys }
            | Self::BRpop { keys }
            | Self::BZpopMax { keys }
            | Self::BZpopMin { keys } => keys.clone(),
            Self::BLmove { source } => vec![source.clone()],
            Self::BLmpop { argv } | Self::BZmpop { argv } => {
                if argv.len() < 3 {
                    return Vec::new();
                }
                let num_keys: usize = std::str::from_utf8(&argv[2])
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                argv.iter().skip(3).take(num_keys).cloned().collect()
            }
            Self::BXread { argv } | Self::BXreadgroup { argv } => {
                if let Some(positions) = stream_read_argument_positions(argv) {
                    let rem = &argv[positions.streams_index + 1..];
                    rem.iter().take(rem.len() / 2).cloned().collect()
                } else {
                    Vec::new()
                }
            }
            Self::Wait { .. } | Self::Waitaof { .. } => Vec::new(),
        }
    }

    fn is_wait(&self) -> bool {
        matches!(self, Self::Wait { .. } | Self::Waitaof { .. })
    }

    fn unblock_on_nokey(&self) -> bool {
        matches!(self, Self::BXreadgroup { .. })
    }
}

#[derive(Debug, Clone)]
struct DriverBlockedState {
    seq: u64,
    op: DriverBlockingOp,
    original_argv: Vec<Vec<u8>>,
    cmd_deadline_ms: u64,
    effective_deadline_ms: u64,
    blocked_since_ms: u64,
}

#[derive(Debug, Clone)]
struct LiveWaiterEntry {
    seq: u64,
    deadline_ms: u64,
    is_wait: bool,
    unblock_on_nokey: bool,
    keys: Vec<Vec<u8>>,
}

#[derive(Debug, Default)]
struct BlockedWaiterRegistry {
    next_seq: u64,
    by_key: HashMap<Vec<u8>, VecDeque<(u64, ConnId)>>,
    key_counts: HashMap<Vec<u8>, (usize, usize)>,
    timeouts: BinaryHeap<Reverse<(u64, u64, ConnId)>>,
    waiters: VecDeque<(u64, ConnId)>,
    live: HashMap<ConnId, LiveWaiterEntry>,
}

impl BlockedWaiterRegistry {
    fn register(
        &mut self,
        conn_id: ConnId,
        op: &DriverBlockingOp,
        effective_deadline_ms: u64,
    ) -> u64 {
        self.remove(conn_id);
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let seq = self.next_seq;
        let mut keys = op.keys();
        keys.sort_unstable();
        keys.dedup();
        let is_wait = op.is_wait();
        let unblock_on_nokey = op.unblock_on_nokey();
        for key in &keys {
            self.by_key
                .entry(key.clone())
                .or_default()
                .push_back((seq, conn_id));
            let counts = self.key_counts.entry(key.clone()).or_default();
            counts.0 += 1;
            if unblock_on_nokey {
                counts.1 += 1;
            }
        }
        if effective_deadline_ms < u64::MAX {
            self.timeouts
                .push(Reverse((effective_deadline_ms, seq, conn_id)));
        }
        if is_wait {
            self.waiters.push_back((seq, conn_id));
        }
        self.live.insert(
            conn_id,
            LiveWaiterEntry {
                seq,
                deadline_ms: effective_deadline_ms,
                is_wait,
                unblock_on_nokey,
                keys,
            },
        );
        seq
    }

    fn remove(&mut self, conn_id: ConnId) -> bool {
        let Some(entry) = self.live.remove(&conn_id) else {
            return false;
        };
        for key in entry.keys {
            if let Some(counts) = self.key_counts.get_mut(&key) {
                counts.0 = counts.0.saturating_sub(1);
                if entry.unblock_on_nokey {
                    counts.1 = counts.1.saturating_sub(1);
                }
                if counts.0 == 0 {
                    self.key_counts.remove(&key);
                    self.by_key.remove(&key);
                } else if let Some(q) = self.by_key.get_mut(&key) {
                    let live = &self.live;
                    q.retain(|(seq, id)| live.get(id).is_some_and(|e| e.seq == *seq));
                }
            }
        }
        let live = &self.live;
        self.timeouts.retain(|Reverse((dl, seq, id))| {
            live.get(id)
                .is_some_and(|e| e.seq == *seq && e.deadline_ms == *dl)
        });
        self.waiters
            .retain(|(seq, id)| live.get(id).is_some_and(|e| e.seq == *seq && e.is_wait));
        true
    }

    fn is_live(&self, conn_id: ConnId, seq: u64) -> bool {
        self.live.get(&conn_id).is_some_and(|e| e.seq == seq)
    }

    fn next_deadline_ms(&self) -> Option<u64> {
        self.timeouts
            .peek()
            .map(|Reverse((deadline, _, _))| *deadline)
    }

    fn blocking_key_totals(&self) -> (usize, usize) {
        let on_nokey = self.key_counts.values().filter(|(_, nk)| *nk > 0).count();
        (self.key_counts.len(), on_nokey)
    }

    fn live_len(&self) -> usize {
        self.live.len()
    }

    fn live_timeout_len(&self) -> usize {
        self.timeouts.len()
    }

    fn key_waiters_fifo(&mut self, ready_keys: &HashSet<Vec<u8>>) -> Vec<(u64, ConnId)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut sorted_keys: Vec<&Vec<u8>> = ready_keys.iter().collect();
        sorted_keys.sort_unstable();
        let live = &self.live;
        for key in sorted_keys {
            if let Some(q) = self.by_key.get_mut(key) {
                q.retain(|(seq, id)| live.get(id).is_some_and(|e| e.seq == *seq));
                for &(seq, id) in q.iter() {
                    if seen.insert(id) {
                        out.push((seq, id));
                    }
                }
            }
        }
        out
    }

    fn pop_expired(&mut self, now_ms: u64) -> (Vec<(u64, ConnId)>, u64) {
        let mut expired = Vec::new();
        let mut stale_skipped = 0u64;
        while let Some(&Reverse((deadline, seq, id))) = self.timeouts.peek() {
            if deadline > now_ms {
                break;
            }
            let _ = self.timeouts.pop();
            if self.is_live(id, seq) {
                expired.push((seq, id));
            } else {
                stale_skipped = stale_skipped.saturating_add(1);
            }
        }
        (expired, stale_skipped)
    }

    fn live_wait_ops(&self) -> Vec<(u64, ConnId)> {
        self.waiters
            .iter()
            .copied()
            .filter(|&(seq, id)| self.is_live(id, seq))
            .collect()
    }
}

struct DriverConnection<T: TransportEndpoint> {
    transport: T,
    session: ClientSession,
    context: OperationContext,
    accounting: ResourceAccounting,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    write_pos: usize,
    blocked: Option<DriverBlockedState>,
    closing: bool,
    write_failed: bool,
    write_budget_yielded: bool,
    deferred_socket_read: bool,
    output_soft_limit_reached_ms: Option<u64>,
}

impl<T: TransportEndpoint> DriverConnection<T> {
    fn pending_output_bytes(&self) -> usize {
        self.write_buf.len().saturating_sub(self.write_pos)
    }

    fn output_drained_or_failed(&self) -> bool {
        self.write_failed || self.pending_output_bytes() == 0
    }

    fn abort_output(&mut self) {
        self.closing = true;
        self.write_failed = true;
        self.write_budget_yielded = false;
        self.write_buf.clear();
        self.write_pos = 0;
        self.transport.shutdown();
    }

    fn consume_read_prefix(&mut self, consumed: usize) {
        if consumed == 0 {
            return;
        }
        if consumed >= self.read_buf.len() {
            self.read_buf.clear();
            if self.read_buf.capacity() > 256 * 1024 {
                self.read_buf.shrink_to(4096);
            }
        } else {
            self.read_buf.drain(..consumed);
        }
    }
}

/// Runtime-owned, single-threaded Redis server driver with strict per-connection
/// work bounds, explicit [`OperationContext`] ownership/deadlines/cancellation,
/// fair round-robin scheduling, and zero internal wall-clock reads.
pub struct HostedServerDriver<T: TransportEndpoint> {
    runtime: Runtime,
    budget: ConnectionWorkBudget,
    next_conn_id: u64,
    connections: BTreeMap<ConnId, DriverConnection<T>>,
    client_id_to_conn: HashMap<u64, ConnId>,
    deferred_reads: FairQueue<ConnId>,
    deferred_commands: FairQueue<ConnId>,
    paused_conns: FairQueue<ConnId>,
    blocked_registry: BlockedWaiterRegistry,
    closed_owner_accounting: BTreeMap<u64, ResourceAccounting>,
    aggregate_accounting: ResourceAccounting,
    read_scratch: Vec<u8>,
    last_expire_ms: u64,
}

impl<T: TransportEndpoint> HostedServerDriver<T> {
    #[must_use]
    pub fn new(runtime: Runtime, budget: ConnectionWorkBudget) -> Self {
        Self {
            runtime,
            budget,
            next_conn_id: 1,
            connections: BTreeMap::new(),
            client_id_to_conn: HashMap::new(),
            deferred_reads: FairQueue::new(),
            deferred_commands: FairQueue::new(),
            paused_conns: FairQueue::new(),
            blocked_registry: BlockedWaiterRegistry::default(),
            closed_owner_accounting: BTreeMap::new(),
            aggregate_accounting: ResourceAccounting::default(),
            read_scratch: vec![0u8; 8192],
            last_expire_ms: 0,
        }
    }

    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut Runtime {
        &mut self.runtime
    }

    #[must_use]
    pub fn budget(&self) -> ConnectionWorkBudget {
        self.budget
    }

    pub fn set_budget(&mut self, budget: ConnectionWorkBudget) {
        self.budget = budget;
    }

    /// Admit a new client connection under an explicit [`OperationContext`].
    pub fn accept_connection(
        &mut self,
        transport: T,
        ctx: OperationContext,
        now_ms: u64,
    ) -> Result<ConnId, AcceptPathError> {
        validate_accept_path(
            self.connections.len(),
            self.runtime.server.max_clients,
            true,
        )?;
        let conn_id = ConnId(self.next_conn_id);
        self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);

        let mut session = ClientSession::new_for_server(&self.runtime.server);
        session.connected_at_ms = now_ms;
        session.last_interaction_ms = now_ms;
        session.set_operation_context(&ctx);
        let client_id = session.client_id;
        self.runtime.track_connection_opened();
        self.runtime.record_client_session(&session);
        self.client_id_to_conn.insert(client_id, conn_id);

        let conn = DriverConnection {
            transport,
            session,
            context: ctx,
            accounting: ResourceAccounting::default(),
            read_buf: Vec::with_capacity(4096),
            write_buf: Vec::new(),
            write_pos: 0,
            blocked: None,
            closing: false,
            write_failed: false,
            write_budget_yielded: false,
            deferred_socket_read: false,
            output_soft_limit_reached_ms: None,
        };
        self.connections.insert(conn_id, conn);
        Ok(conn_id)
    }

    /// Signal cooperative cancellation on a live connection.
    pub fn cancel_connection(&self, conn_id: ConnId) -> bool {
        if let Some(conn) = self.connections.get(&conn_id) {
            conn.context.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Update the [`OperationContext`] bound to a live connection.
    pub fn set_connection_context(&mut self, conn_id: ConnId, ctx: OperationContext) -> bool {
        let Some(conn) = self.connections.get_mut(&conn_id) else {
            return false;
        };
        conn.session.set_operation_context(&ctx);
        conn.context = ctx;
        true
    }

    #[must_use]
    pub fn cancel_handle(&self, conn_id: ConnId) -> Option<CancellationToken> {
        self.connections
            .get(&conn_id)
            .map(|c| c.context.cancel_handle())
    }

    #[must_use]
    pub fn is_connected(&self, conn_id: ConnId) -> bool {
        self.connections.contains_key(&conn_id)
    }

    #[must_use]
    pub fn needs_writable(&self, conn_id: ConnId) -> bool {
        self.connections
            .get(&conn_id)
            .is_some_and(|c| !c.write_failed && c.pending_output_bytes() > 0)
    }

    #[must_use]
    pub fn has_immediate_work(&self) -> bool {
        !self.deferred_reads.is_empty()
            || !self.deferred_commands.is_empty()
            || !self.runtime.server.ready_keys.is_empty()
            || self.runtime.pending_client_unblocks_len() > 0
            || !self.runtime.server.pending_client_kills.is_empty()
            || self.runtime.has_active_bounded_snapshot()
            || self.connections.values().any(|c| {
                c.context.is_cancelled()
                    || (c.closing && c.output_drained_or_failed())
                    || (c.write_budget_yielded && !c.write_failed && c.pending_output_bytes() > 0)
            })
    }

    /// Exact next timer deadline needed by the external driver, in milliseconds.
    #[must_use]
    pub fn next_deadline_ms(&self, now_ms: u64) -> Option<u64> {
        if self.has_immediate_work() {
            return Some(now_ms);
        }
        let mut nearest: Option<u64> = self.blocked_registry.next_deadline_ms();
        let mut consider = |dl: u64| {
            nearest = Some(match nearest {
                Some(cur) => cur.min(dl),
                None => dl,
            });
        };
        if !self.paused_conns.is_empty() && self.runtime.server.client_pause_deadline_ms > 0 {
            consider(self.runtime.server.client_pause_deadline_ms);
        }
        for conn in self.connections.values() {
            if let Some(op_dl) = conn.context.deadline_ms {
                consider(op_dl);
            }
            if let Some(first_ms) = conn.output_soft_limit_reached_ms {
                let (_, soft_secs) = self
                    .runtime
                    .effective_output_soft_limit(conn.session.client_id);
                consider(first_ms.saturating_add(soft_secs.saturating_mul(1_000)));
            }
        }
        nearest
    }

    #[must_use]
    pub fn connection_accounting(&self, conn_id: ConnId) -> Option<ResourceAccounting> {
        self.connections.get(&conn_id).map(|c| c.accounting)
    }

    #[must_use]
    pub fn owner_accounting(&self, owner_id: u64) -> ResourceAccounting {
        let mut total = self
            .closed_owner_accounting
            .get(&owner_id)
            .copied()
            .unwrap_or_default();
        for conn in self.connections.values() {
            if conn.context.owner_id == owner_id {
                total.merge_from(conn.accounting);
            }
        }
        total
    }

    #[must_use]
    pub fn snapshot(&self) -> HostedDriverSnapshot {
        let mut active_watch_reservations = 0usize;
        let mut active_multi_queued_commands = 0usize;
        for conn in self.connections.values() {
            let (watches, queued) = conn.session.active_transaction_reservations();
            active_watch_reservations = active_watch_reservations.saturating_add(watches);
            active_multi_queued_commands = active_multi_queued_commands.saturating_add(queued);
        }
        let (live_blocking_keys, _) = self.blocked_registry.blocking_key_totals();
        HostedDriverSnapshot {
            live_connections: self.connections.len(),
            live_blocked_waiters: self.blocked_registry.live_len(),
            live_blocking_keys,
            live_timeout_entries: self.blocked_registry.live_timeout_len(),
            runtime_blocked_client_ids: self.runtime.blocked_client_ids_count(),
            deferred_reads: self.deferred_reads.len(),
            deferred_commands: self.deferred_commands.len(),
            paused_connections: self.paused_conns.len(),
            active_watch_reservations,
            active_multi_queued_commands,
            aggregate_accounting: self.aggregate_accounting,
        }
    }

    /// Phase 1: Transport progression ONLY (bounded reads, bounded writes, output-limit
    /// enforcement, and disconnect teardown). Never executes Redis commands.
    pub fn step_transport(
        &mut self,
        events: &[ReadinessEvent],
        now_ms: u64,
    ) -> TransportStepReport {
        let mut report = TransportStepReport::default();
        let active_clients = self.connections.len();
        let read_cap = self.budget.read_limit_for_clients(active_clients);
        let write_cap = self.budget.write_limit_for_clients(active_clients);
        let query_limit = if self.budget.max_query_buffer_bytes > 0 {
            self.budget
                .max_query_buffer_bytes
                .min(self.runtime.server.query_buffer_limit)
        } else {
            self.runtime.server.query_buffer_limit
        };

        // Track which connections received an explicit readable or writable
        // notification this turn so we don't double-drive them during deferred rotation.
        let mut read_this_step: HashSet<ConnId> = HashSet::new();
        let mut written_this_step: HashSet<ConnId> = HashSet::new();

        for &ev in events {
            if ev.error {
                if self.mark_connection_aborted(ev.conn_id) {
                    report.connections_closed += 1;
                }
                continue;
            }
            if ev.readable || ev.read_closed {
                read_this_step.insert(ev.conn_id);
                self.read_one_connection(
                    ev.conn_id,
                    read_cap,
                    query_limit,
                    ev.read_closed,
                    &mut report,
                );
            }
            if ev.writable {
                written_this_step.insert(ev.conn_id);
                self.flush_one_connection(ev.conn_id, write_cap, now_ms, &mut report);
            }
        }

        // Continue any connection whose previous flush stopped at `write_cap`
        // while the transport remained writable (never observing WouldBlock).
        let yielded_write_ids: Vec<ConnId> = self
            .connections
            .iter()
            .filter(|(id, c)| {
                !written_this_step.contains(id)
                    && c.write_budget_yielded
                    && !c.write_failed
                    && c.pending_output_bytes() > 0
            })
            .map(|(&id, _)| id)
            .collect();
        for conn_id in yielded_write_ids {
            self.flush_one_connection(conn_id, write_cap, now_ms, &mut report);
        }

        // Fairly rotate previously yielded readable connections (one bounded slice each).
        let deferred_count = self.deferred_reads.len();
        for _ in 0..deferred_count {
            let Some(conn_id) = self.deferred_reads.pop_front() else {
                break;
            };
            if read_this_step.contains(&conn_id) {
                if self
                    .connections
                    .get(&conn_id)
                    .is_some_and(|c| c.deferred_socket_read && !c.closing && c.blocked.is_none())
                {
                    self.deferred_reads.push_back(conn_id);
                }
                continue;
            }
            self.read_one_connection(conn_id, read_cap, query_limit, false, &mut report);
        }

        // Enforce soft & hard output limits across all live connections at `now_ms`.
        self.enforce_output_limits(now_ms, &mut report);

        report
    }

    /// Phase 2: Command execution, cancellation, blocking waiter resolution, and
    /// connection reaping strictly under caller-supplied `now_ms`.
    pub fn step_commands_and_timers(&mut self, now_ms: u64) -> ExecutionStepReport {
        let mut report = ExecutionStepReport::default();

        // 1. Apply any explicit cancellation / deadline stop on blocked waiters FIRST
        //    so cancelled waiters never steal live keys pushed in the same tick.
        self.resolve_cancelled_and_expired_waiters(now_ms, &mut report);

        // 2. Apply pending CLIENT UNBLOCK and CLIENT KILL requests.
        self.apply_pending_unblocks(now_ms, &mut report);
        self.apply_pending_kills();

        // 3. Release paused clients if CLIENT PAUSE deadline has passed.
        if !self.paused_conns.is_empty() && !self.runtime.is_client_paused(now_ms) {
            while let Some(conn_id) = self.paused_conns.pop_front() {
                if let Some(conn) = self.connections.get(&conn_id)
                    && !conn.closing
                    && !conn.read_buf.is_empty()
                {
                    self.deferred_commands.push_back(conn_id);
                }
            }
        }

        // 4. Execute buffered commands fairly across ready connections, bounded
        //    per-connection AND per-tick.
        let active_clients = self.connections.len();
        let per_conn_cmd_limit = self.budget.command_limit_for_clients(active_clients);
        let reply_limit = self.budget.max_reply_bytes_per_turn;
        let global_cmd_limit = self.budget.max_commands_per_tick;
        let mut tick_commands = 0usize;

        let queued_now = self.deferred_commands.len();
        for _ in 0..queued_now {
            if tick_commands >= global_cmd_limit {
                break;
            }
            let Some(conn_id) = self.deferred_commands.pop_front() else {
                break;
            };
            let remaining_global = global_cmd_limit.saturating_sub(tick_commands);
            let conn_budget = per_conn_cmd_limit.min(remaining_global);
            let ran = self.execute_connection_batch(
                conn_id,
                conn_budget,
                reply_limit,
                now_ms,
                &mut report,
            );
            tick_commands = tick_commands.saturating_add(ran);
        }

        // 5. Re-check cancellations/expirations & wake ready blocked clients in FIFO order.
        self.resolve_cancelled_and_expired_waiters(now_ms, &mut report);
        self.wake_ready_blocked_waiters(now_ms, &mut report);
        self.apply_pending_unblocks(now_ms, &mut report);
        self.apply_pending_kills();

        // 6. Active key expiration and bounded persistence progress on deterministic clock cadence.
        let cron_interval_ms = (1000u64 / self.runtime.server_hz().max(1)).max(1);
        if now_ms.saturating_sub(self.last_expire_ms) >= cron_interval_ms {
            let _ = self
                .runtime
                .run_active_expire_cycle(now_ms, ActiveExpireCycleKind::Slow);
            self.last_expire_ms = now_ms;
        }
        self.runtime.check_child_processes(now_ms);
        self.runtime.flush_aof_to_disk(now_ms);

        // 7. Reap fully drained or aborted connections and sync INFO counters.
        self.reap_closed_connections(&mut report);
        self.sync_blocking_info_counters();

        report
    }

    /// Run Phase 1 (`step_transport`) followed by Phase 2 (`step_commands_and_timers`)
    /// and one bounded output flush for replies generated in Phase 2.
    pub fn step(&mut self, events: &[ReadinessEvent], now_ms: u64) -> DriverStepReport {
        let mut transport = self.step_transport(events, now_ms);
        let execution = self.step_commands_and_timers(now_ms);

        // Flush newly produced replies with the same per-turn write ceiling.
        let write_cap = self.budget.write_limit_for_clients(self.connections.len());
        let pending_write_ids: Vec<ConnId> = self
            .connections
            .iter()
            .filter(|(_, c)| !c.write_failed && c.pending_output_bytes() > 0)
            .map(|(&id, _)| id)
            .collect();
        for conn_id in pending_write_ids {
            self.flush_one_connection(conn_id, write_cap, now_ms, &mut transport);
        }
        self.enforce_output_limits(now_ms, &mut transport);

        // Reap any connection whose reply just finished draining (e.g. QUIT / cancelled).
        let mut extra_reap = ExecutionStepReport::default();
        self.reap_closed_connections(&mut extra_reap);
        self.sync_blocking_info_counters();

        DriverStepReport {
            transport,
            execution: ExecutionStepReport {
                connections_reaped: execution
                    .connections_reaped
                    .saturating_add(extra_reap.connections_reaped),
                ..execution
            },
        }
    }

    fn read_one_connection(
        &mut self,
        conn_id: ConnId,
        max_read_bytes: usize,
        query_limit: usize,
        read_closed: bool,
        report: &mut TransportStepReport,
    ) {
        let mut total_read = 0usize;
        let mut saw_eof = false;
        let mut hit_read_cap = false;
        let mut limit_exceeded = false;
        let mut fatal_err = false;
        let has_buffered_input;
        let can_schedule_commands;

        if let Some(conn) = self.connections.get_mut(&conn_id) {
            if conn.closing {
                return;
            }
            conn.deferred_socket_read = false;
            loop {
                let remaining = max_read_bytes.saturating_sub(total_read);
                if remaining == 0 {
                    hit_read_cap = true;
                    break;
                }
                let slice_len = self.read_scratch.len().min(remaining);
                match conn
                    .transport
                    .read_bytes(&mut self.read_scratch[..slice_len])
                {
                    Ok(0) => {
                        saw_eof = true;
                        break;
                    }
                    Ok(n) => {
                        if validate_read_path(conn.read_buf.len(), n, query_limit, false).is_err() {
                            limit_exceeded = true;
                            break;
                        }
                        conn.read_buf.extend_from_slice(&self.read_scratch[..n]);
                        total_read = total_read.saturating_add(n);
                        conn.accounting.read_bytes =
                            conn.accounting.read_bytes.saturating_add(n as u64);
                        conn.accounting
                            .observe_buffers(conn.read_buf.len(), conn.pending_output_bytes());
                        self.aggregate_accounting.read_bytes = self
                            .aggregate_accounting
                            .read_bytes
                            .saturating_add(n as u64);
                        self.aggregate_accounting
                            .observe_buffers(conn.read_buf.len(), conn.pending_output_bytes());
                        self.runtime.track_net_input_bytes(n as u64);
                        if n < slice_len && !read_closed {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        fatal_err = true;
                        break;
                    }
                }
            }
            report.bytes_read = report.bytes_read.saturating_add(total_read);
            if hit_read_cap {
                conn.deferred_socket_read = true;
                conn.accounting.yields_read_budget =
                    conn.accounting.yields_read_budget.saturating_add(1);
                self.aggregate_accounting.yields_read_budget = self
                    .aggregate_accounting
                    .yields_read_budget
                    .saturating_add(1);
                report.read_budget_yields = report.read_budget_yields.saturating_add(1);
            }
            if limit_exceeded {
                conn.accounting.query_limit_aborts =
                    conn.accounting.query_limit_aborts.saturating_add(1);
                self.aggregate_accounting.query_limit_aborts = self
                    .aggregate_accounting
                    .query_limit_aborts
                    .saturating_add(1);
            }
            has_buffered_input = !conn.read_buf.is_empty();
            can_schedule_commands = conn.blocked.is_none() && !conn.closing;
        } else {
            return;
        }

        if limit_exceeded || fatal_err {
            if self.mark_connection_aborted(conn_id) {
                report.connections_closed += 1;
            }
            return;
        }

        if saw_eof || read_closed {
            // Peer closed write half: cancel any blocked wait immediately so no dead
            // peer can steal an element, and close once any already-buffered commands drain.
            self.clear_blocked_waiter(conn_id);
            if let Some(conn) = self.connections.get_mut(&conn_id) {
                if conn.read_buf.is_empty() {
                    conn.closing = true;
                    report.connections_closed += 1;
                } else {
                    conn.closing = true;
                }
            }
        }

        if hit_read_cap && can_schedule_commands {
            self.deferred_reads.push_back(conn_id);
        }
        if has_buffered_input && can_schedule_commands {
            self.deferred_commands.push_back(conn_id);
        }
    }

    fn flush_one_connection(
        &mut self,
        conn_id: ConnId,
        max_write_bytes: usize,
        now_ms: u64,
        report: &mut TransportStepReport,
    ) {
        let mut failed = false;
        let mut wrote_total = 0usize;
        let mut yielded = false;

        if let Some(conn) = self.connections.get_mut(&conn_id) {
            conn.write_budget_yielded = false;
            if conn.write_failed || conn.pending_output_bytes() == 0 {
                return;
            }
            while conn.write_pos < conn.write_buf.len() {
                let remaining = max_write_bytes.saturating_sub(wrote_total);
                if remaining == 0 {
                    yielded = true;
                    break;
                }
                let end = conn
                    .write_buf
                    .len()
                    .min(conn.write_pos.saturating_add(remaining));
                match conn
                    .transport
                    .write_bytes(&conn.write_buf[conn.write_pos..end])
                {
                    Ok(0) => {
                        failed = true;
                        break;
                    }
                    Ok(n) => {
                        conn.write_pos = conn.write_pos.saturating_add(n);
                        wrote_total = wrote_total.saturating_add(n);
                        conn.accounting.written_bytes =
                            conn.accounting.written_bytes.saturating_add(n as u64);
                        self.aggregate_accounting.written_bytes = self
                            .aggregate_accounting
                            .written_bytes
                            .saturating_add(n as u64);
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if conn.write_pos >= conn.write_buf.len() {
                conn.write_buf.clear();
                conn.write_pos = 0;
                if conn.write_buf.capacity() > 256 * 1024 {
                    conn.write_buf.shrink_to(16_384);
                }
                conn.output_soft_limit_reached_ms = None;
            } else if conn.write_pos >= 64 * 1024 && conn.write_pos * 2 >= conn.write_buf.len() {
                conn.write_buf.drain(..conn.write_pos);
                conn.write_pos = 0;
            }
            if yielded && conn.pending_output_bytes() > 0 && !failed {
                conn.write_budget_yielded = true;
                conn.accounting.yields_write_budget =
                    conn.accounting.yields_write_budget.saturating_add(1);
                self.aggregate_accounting.yields_write_budget = self
                    .aggregate_accounting
                    .yields_write_budget
                    .saturating_add(1);
                report.write_budget_yields = report.write_budget_yields.saturating_add(1);
            }
            conn.session.output_buffer_bytes = conn.pending_output_bytes();
            let _ = now_ms;
        } else {
            return;
        }

        report.bytes_written = report.bytes_written.saturating_add(wrote_total);
        if failed && self.mark_connection_aborted(conn_id) {
            report.connections_closed += 1;
        }
    }

    fn effective_hard_output_limit(&self, client_id: u64) -> usize {
        let runtime_limit = self.runtime.effective_output_hard_limit(client_id);
        if self.budget.max_output_buffer_bytes > 0 {
            runtime_limit.min(self.budget.max_output_buffer_bytes)
        } else {
            runtime_limit
        }
    }

    fn enforce_output_limits(&mut self, now_ms: u64, report: &mut TransportStepReport) {
        let mut to_abort = Vec::new();
        let max_output_cap = self.budget.max_output_buffer_bytes;
        let runtime = &self.runtime;
        for (&conn_id, conn) in &mut self.connections {
            if conn.closing || conn.write_failed {
                continue;
            }
            let pending = conn.pending_output_bytes();
            if pending == 0 {
                conn.output_soft_limit_reached_ms = None;
                continue;
            }
            let runtime_hard = runtime.effective_output_hard_limit(conn.session.client_id);
            let hard_limit = if max_output_cap > 0 {
                runtime_hard.min(max_output_cap)
            } else {
                runtime_hard
            };
            if pending > hard_limit {
                to_abort.push(conn_id);
                continue;
            }
            let (soft_bytes, soft_seconds) =
                runtime.effective_output_soft_limit(conn.session.client_id);
            if soft_bytes == 0 || pending <= soft_bytes {
                conn.output_soft_limit_reached_ms = None;
            } else {
                let first_ms = *conn.output_soft_limit_reached_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(first_ms) >= soft_seconds.saturating_mul(1_000) {
                    to_abort.push(conn_id);
                }
            }
        }
        for conn_id in to_abort {
            if let Some(conn) = self.connections.get_mut(&conn_id) {
                conn.accounting.output_limit_aborts =
                    conn.accounting.output_limit_aborts.saturating_add(1);
                self.aggregate_accounting.output_limit_aborts = self
                    .aggregate_accounting
                    .output_limit_aborts
                    .saturating_add(1);
            }
            if self.mark_connection_aborted(conn_id) {
                report.connections_closed += 1;
            }
        }
    }

    fn execute_connection_batch(
        &mut self,
        conn_id: ConnId,
        max_commands: usize,
        max_reply_bytes: usize,
        now_ms: u64,
        report: &mut ExecutionStepReport,
    ) -> usize {
        let Some(mut conn) = self.connections.remove(&conn_id) else {
            return 0;
        };

        let mut executed = 0usize;
        let mut budget_yielded = false;
        let mut paused = false;
        let mut newly_blocked: Option<DriverBlockedState> = None;
        let mut swap_back_needed = false;
        let mut prev_session: Option<ClientSession> = None;

        if !conn.closing && conn.blocked.is_none() && !conn.read_buf.is_empty() {
            let session = std::mem::take(&mut conn.session);
            prev_session = Some(self.runtime.swap_session(session));
            swap_back_needed = true;
            let write_before = conn.write_buf.len();
            let parser_config = self.runtime.parser_config();
            let mut consumed_total = 0usize;

            loop {
                if conn.closing {
                    break;
                }
                if let Some(stop_reason) = conn.context.stop_reason(now_ms) {
                    let msg = match stop_reason {
                        OperationStopReason::Cancelled => {
                            conn.accounting.cancellations =
                                conn.accounting.cancellations.saturating_add(1);
                            self.aggregate_accounting.cancellations =
                                self.aggregate_accounting.cancellations.saturating_add(1);
                            report.cancellations = report.cancellations.saturating_add(1);
                            "ERR operation cancelled"
                        }
                        OperationStopReason::DeadlineExceeded => {
                            conn.accounting.deadline_expirations =
                                conn.accounting.deadline_expirations.saturating_add(1);
                            self.aggregate_accounting.deadline_expirations = self
                                .aggregate_accounting
                                .deadline_expirations
                                .saturating_add(1);
                            report.cancellations = report.cancellations.saturating_add(1);
                            "ERR operation deadline exceeded"
                        }
                    };
                    let resp3 = self.runtime.client_session().resp_protocol_version() == 3;
                    encode_frame(
                        &RespFrame::Error(msg.to_string()),
                        resp3,
                        &mut conn.write_buf,
                    );
                    conn.closing = true;
                    break;
                }
                if executed >= max_commands {
                    budget_yielded = true;
                    conn.accounting.yields_command_budget =
                        conn.accounting.yields_command_budget.saturating_add(1);
                    self.aggregate_accounting.yields_command_budget = self
                        .aggregate_accounting
                        .yields_command_budget
                        .saturating_add(1);
                    report.command_budget_yields = report.command_budget_yields.saturating_add(1);
                    break;
                }
                if executed > 0 && conn.pending_output_bytes() >= max_reply_bytes {
                    budget_yielded = true;
                    conn.accounting.yields_reply_budget =
                        conn.accounting.yields_reply_budget.saturating_add(1);
                    self.aggregate_accounting.yields_reply_budget = self
                        .aggregate_accounting
                        .yields_reply_budget
                        .saturating_add(1);
                    report.reply_budget_yields = report.reply_budget_yields.saturating_add(1);
                    break;
                }
                if conn.pending_output_bytes()
                    > self.effective_hard_output_limit(self.runtime.client_id())
                {
                    conn.accounting.output_limit_aborts =
                        conn.accounting.output_limit_aborts.saturating_add(1);
                    self.aggregate_accounting.output_limit_aborts = self
                        .aggregate_accounting
                        .output_limit_aborts
                        .saturating_add(1);
                    conn.abort_output();
                    break;
                }
                let remaining = &conn.read_buf[consumed_total..];
                if remaining.is_empty() {
                    break;
                }

                let (frame, frame_consumed) = if should_try_inline_parsing(remaining[0]) {
                    match try_parse_inline(remaining) {
                        Ok(InlineParseResult::Command(frame, n)) => (frame, n),
                        Ok(InlineParseResult::EmptyLine(n)) => {
                            consumed_total += n;
                            continue;
                        }
                        Err(RespParseError::Incomplete) => break,
                        Err(err) => {
                            let reply = RespFrame::Error(format!("ERR Protocol error: {err}"));
                            reply.encode_into(&mut conn.write_buf);
                            conn.closing = true;
                            break;
                        }
                    }
                } else {
                    match parse_frame_with_config(remaining, &parser_config) {
                        Ok(parsed) => (parsed.frame, parsed.consumed),
                        Err(RespParseError::Incomplete) => break,
                        Err(err) => {
                            let reply = RespFrame::Error(format!("ERR Protocol error: {err}"));
                            reply.encode_into(&mut conn.write_buf);
                            conn.closing = true;
                            break;
                        }
                    }
                };

                let argv = match frame_to_argv(&frame) {
                    Ok(argv) => argv,
                    Err(err) => {
                        let resp3 = self.runtime.client_session().resp_protocol_version() == 3;
                        encode_frame(&err.to_resp(), resp3, &mut conn.write_buf);
                        consumed_total += frame_consumed;
                        executed += 1;
                        continue;
                    }
                };

                // CLIENT PAUSE gate (preserves Redis admission semantics).
                if self.runtime.is_client_paused(now_ms)
                    && self.runtime.can_postpone_client_command(&argv)
                    && self.runtime.is_command_paused(&argv, now_ms)
                {
                    paused = true;
                    break;
                }

                consumed_total += frame_consumed;
                executed += 1;
                conn.accounting.commands_executed =
                    conn.accounting.commands_executed.saturating_add(1);
                self.aggregate_accounting.commands_executed = self
                    .aggregate_accounting
                    .commands_executed
                    .saturating_add(1);
                report.commands_executed = report.commands_executed.saturating_add(1);

                let in_transaction = self.runtime.client_session().in_transaction();
                let response = self.runtime.execute_argv_with_unix_time_us(
                    &argv,
                    now_ms,
                    now_ms.saturating_mul(1_000),
                );
                let resp3 = self.runtime.client_session().resp_protocol_version() == 3;

                if argv
                    .first()
                    .is_some_and(|c| c.eq_ignore_ascii_case(b"QUIT"))
                {
                    encode_frame(&response, resp3, &mut conn.write_buf);
                    conn.closing = true;
                    break;
                }

                // Blocking commands NEVER block inside MULTI/EXEC (Redis parity:
                // MULTI queues them; EXEC runs non-blocking pop/wait immediately).
                let should_block = !in_transaction
                    && (matches!(
                        response,
                        RespFrame::Array(None) | RespFrame::BulkString(None)
                    ) || wait_should_block(&argv, &response)
                        || waitaof_should_block(&argv, &response));

                if should_block
                    && let Some((mut op, cmd_deadline_ms)) =
                        try_build_driver_blocking_op(&argv, now_ms)
                {
                    if let DriverBlockingOp::Wait {
                        required_offset, ..
                    }
                    | DriverBlockingOp::Waitaof {
                        required_offset, ..
                    } = &mut op
                    {
                        *required_offset = self.runtime.client_session().last_write_offset();
                    }
                    let effective_deadline_ms = conn.context.effective_deadline_ms(cmd_deadline_ms);
                    let seq = self
                        .blocked_registry
                        .register(conn_id, &op, effective_deadline_ms);
                    self.runtime.mark_client_blocked(self.runtime.client_id());
                    newly_blocked = Some(DriverBlockedState {
                        seq,
                        op,
                        original_argv: argv,
                        cmd_deadline_ms,
                        effective_deadline_ms,
                        blocked_since_ms: now_ms,
                    });
                    break;
                }

                encode_frame(&response, resp3, &mut conn.write_buf);
                conn.accounting
                    .observe_buffers(conn.read_buf.len(), conn.pending_output_bytes());
                self.aggregate_accounting
                    .observe_buffers(conn.read_buf.len(), conn.pending_output_bytes());
            }

            conn.consume_read_prefix(consumed_total);
            let output_delta = conn.write_buf.len().saturating_sub(write_before);
            self.runtime.track_net_output_bytes(output_delta as u64);
        }

        if swap_back_needed && let Some(prev) = prev_session {
            let updated = self.runtime.swap_session(prev);
            conn.session = updated;
            conn.session.qbuf_bytes = conn.read_buf.len();
            conn.session.output_buffer_bytes = conn.pending_output_bytes();
            self.runtime.record_client_session(&conn.session);
        }

        if let Some(blocked_state) = newly_blocked {
            conn.blocked = Some(blocked_state);
        }

        let requeue_commands = !conn.closing
            && conn.blocked.is_none()
            && !paused
            && (!conn.read_buf.is_empty() && budget_yielded);
        let requeue_read =
            !conn.closing && conn.blocked.is_none() && !paused && conn.deferred_socket_read;
        self.connections.insert(conn_id, conn);

        if paused {
            self.paused_conns.push_back(conn_id);
        } else {
            if requeue_commands {
                self.deferred_commands.push_back(conn_id);
            }
            if requeue_read {
                self.deferred_reads.push_back(conn_id);
            }
        }
        executed
    }

    fn resolve_cancelled_and_expired_waiters(
        &mut self,
        now_ms: u64,
        report: &mut ExecutionStepReport,
    ) {
        // 1. Cooperative cancellations across live connections (blocked OR unblocked).
        let cancelled_ids: Vec<ConnId> = self
            .connections
            .iter()
            .filter(|(_, conn)| !conn.closing && conn.context.is_cancelled())
            .map(|(&id, _)| id)
            .collect();
        for conn_id in cancelled_ids {
            let was_blocked = self.clear_blocked_waiter(conn_id);
            if let Some(conn) = self.connections.get_mut(&conn_id) {
                let resp3 = conn.session.resp_protocol_version() == 3;
                encode_frame(
                    &RespFrame::Error("ERR operation cancelled".to_string()),
                    resp3,
                    &mut conn.write_buf,
                );
                conn.closing = true;
                conn.accounting.cancellations = conn.accounting.cancellations.saturating_add(1);
                self.aggregate_accounting.cancellations =
                    self.aggregate_accounting.cancellations.saturating_add(1);
                report.cancellations = report.cancellations.saturating_add(1);
                if was_blocked {
                    conn.accounting.total_wakes = conn.accounting.total_wakes.saturating_add(1);
                    self.aggregate_accounting.total_wakes =
                        self.aggregate_accounting.total_wakes.saturating_add(1);
                }
            }
        }

        // 2. Expired blocked waiters strictly from deterministic `now_ms`.
        let (expired, stale_skipped) = self.blocked_registry.pop_expired(now_ms);
        if stale_skipped > 0 {
            self.aggregate_accounting.duplicate_wakes_prevented = self
                .aggregate_accounting
                .duplicate_wakes_prevented
                .saturating_add(stale_skipped);
        }
        for (seq, conn_id) in expired {
            if !self.blocked_registry.is_live(conn_id, seq) {
                self.aggregate_accounting.duplicate_wakes_prevented = self
                    .aggregate_accounting
                    .duplicate_wakes_prevented
                    .saturating_add(1);
                continue;
            }
            let Some(mut conn) = self.connections.remove(&conn_id) else {
                self.blocked_registry.remove(conn_id);
                continue;
            };
            let Some(blocked) = conn.blocked.take() else {
                self.blocked_registry.remove(conn_id);
                self.connections.insert(conn_id, conn);
                continue;
            };
            if blocked.seq != seq {
                conn.blocked = Some(blocked);
                self.connections.insert(conn_id, conn);
                self.aggregate_accounting.duplicate_wakes_prevented = self
                    .aggregate_accounting
                    .duplicate_wakes_prevented
                    .saturating_add(1);
                continue;
            }
            self.blocked_registry.remove(conn_id);
            self.runtime.mark_client_unblocked(conn.session.client_id);

            let op_deadline_expired = conn.context.is_expired(now_ms)
                && blocked.effective_deadline_ms < blocked.cmd_deadline_ms;
            let resp3 = conn.session.resp_protocol_version() == 3;
            let reply = if op_deadline_expired {
                conn.accounting.deadline_expirations =
                    conn.accounting.deadline_expirations.saturating_add(1);
                self.aggregate_accounting.deadline_expirations = self
                    .aggregate_accounting
                    .deadline_expirations
                    .saturating_add(1);
                conn.closing = true;
                RespFrame::Error("ERR operation deadline exceeded".to_string())
            } else {
                driver_timeout_response(&blocked.op, &mut self.runtime)
            };
            encode_frame(&reply, resp3, &mut conn.write_buf);
            conn.accounting.total_wakes = conn.accounting.total_wakes.saturating_add(1);
            self.aggregate_accounting.total_wakes =
                self.aggregate_accounting.total_wakes.saturating_add(1);
            report.blocked_timeouts = report.blocked_timeouts.saturating_add(1);

            let has_more_buf = !conn.closing && !conn.read_buf.is_empty();
            let has_more_sock = !conn.closing && conn.deferred_socket_read;
            self.connections.insert(conn_id, conn);
            if has_more_buf {
                self.deferred_commands.push_back(conn_id);
            }
            if has_more_sock {
                self.deferred_reads.push_back(conn_id);
            }
        }
    }

    fn wake_ready_blocked_waiters(&mut self, now_ms: u64, report: &mut ExecutionStepReport) {
        if self.blocked_registry.live_len() == 0 {
            self.runtime.clear_ready_keys();
            return;
        }
        for _ in 0..16 {
            let ready_keys = self.runtime.drain_ready_keys();
            let mut candidates = self.blocked_registry.key_waiters_fifo(&ready_keys);
            for wait_candidate in self.blocked_registry.live_wait_ops() {
                if !candidates.iter().any(|&(_, id)| id == wait_candidate.1) {
                    candidates.push(wait_candidate);
                }
            }
            if candidates.is_empty() {
                break;
            }
            let mut woke_any = false;
            for (seq, conn_id) in candidates {
                if !self.blocked_registry.is_live(conn_id, seq) {
                    self.aggregate_accounting.duplicate_wakes_prevented = self
                        .aggregate_accounting
                        .duplicate_wakes_prevented
                        .saturating_add(1);
                    continue;
                }
                let Some(mut conn) = self.connections.remove(&conn_id) else {
                    self.blocked_registry.remove(conn_id);
                    continue;
                };
                if conn.closing || conn.context.stop_reason(now_ms).is_some() {
                    self.connections.insert(conn_id, conn);
                    continue;
                }
                let Some(blocked) = conn.blocked.as_ref() else {
                    self.blocked_registry.remove(conn_id);
                    self.connections.insert(conn_id, conn);
                    continue;
                };
                if blocked.seq != seq {
                    self.connections.insert(conn_id, conn);
                    self.aggregate_accounting.duplicate_wakes_prevented = self
                        .aggregate_accounting
                        .duplicate_wakes_prevented
                        .saturating_add(1);
                    continue;
                }

                let session = std::mem::take(&mut conn.session);
                let prev = self.runtime.swap_session(session);
                let fulfilled = try_fulfill_driver_blocked(
                    &blocked.op,
                    &blocked.original_argv,
                    &mut self.runtime,
                    now_ms,
                );
                let resp3 = self.runtime.client_session().resp_protocol_version() == 3;
                let updated = self.runtime.swap_session(prev);
                conn.session = updated;

                if let Some(reply) = fulfilled {
                    let _ = conn.blocked.take();
                    self.blocked_registry.remove(conn_id);
                    self.runtime.mark_client_unblocked(conn.session.client_id);
                    encode_frame(&reply, resp3, &mut conn.write_buf);
                    conn.accounting.total_wakes = conn.accounting.total_wakes.saturating_add(1);
                    self.aggregate_accounting.total_wakes =
                        self.aggregate_accounting.total_wakes.saturating_add(1);
                    report.blocked_wakes = report.blocked_wakes.saturating_add(1);
                    woke_any = true;
                    let has_more_buf = !conn.read_buf.is_empty();
                    let has_more_sock = conn.deferred_socket_read;
                    self.connections.insert(conn_id, conn);
                    if has_more_buf {
                        self.deferred_commands.push_back(conn_id);
                    }
                    if has_more_sock {
                        self.deferred_reads.push_back(conn_id);
                    }
                } else {
                    self.connections.insert(conn_id, conn);
                }
            }
            if !woke_any || self.runtime.server.ready_keys.is_empty() {
                break;
            }
        }
    }

    fn apply_pending_unblocks(&mut self, now_ms: u64, report: &mut ExecutionStepReport) {
        let requests = self.runtime.drain_pending_client_unblocks();
        for (client_id, mode) in requests {
            let Some(&conn_id) = self.client_id_to_conn.get(&client_id) else {
                self.runtime.mark_client_unblocked(client_id);
                continue;
            };
            let Some(mut conn) = self.connections.remove(&conn_id) else {
                self.runtime.mark_client_unblocked(client_id);
                self.blocked_registry.remove(conn_id);
                continue;
            };
            let Some(blocked) = conn.blocked.take() else {
                self.runtime.mark_client_unblocked(client_id);
                self.blocked_registry.remove(conn_id);
                self.connections.insert(conn_id, conn);
                continue;
            };
            self.blocked_registry.remove(conn_id);
            self.runtime.mark_client_unblocked(client_id);

            let reply = match mode {
                ClientUnblockMode::Timeout => {
                    driver_timeout_response(&blocked.op, &mut self.runtime)
                }
                ClientUnblockMode::Error => {
                    RespFrame::Error("UNBLOCKED client unblocked via CLIENT UNBLOCK".to_string())
                }
                ClientUnblockMode::StateChange => RespFrame::Error(
                    "UNBLOCKED force unblock from blocking operation, instance state changed (master -> replica?)"
                        .to_string(),
                ),
            };
            let resp3 = conn.session.resp_protocol_version() == 3;
            encode_frame(&reply, resp3, &mut conn.write_buf);
            conn.accounting.total_wakes = conn.accounting.total_wakes.saturating_add(1);
            self.aggregate_accounting.total_wakes =
                self.aggregate_accounting.total_wakes.saturating_add(1);
            report.blocked_wakes = report.blocked_wakes.saturating_add(1);
            let _ = (blocked.blocked_since_ms, now_ms);
            if mode == ClientUnblockMode::StateChange {
                conn.closing = true;
            }
            let has_more_buf = !conn.closing && !conn.read_buf.is_empty();
            let has_more_sock = !conn.closing && conn.deferred_socket_read;
            self.connections.insert(conn_id, conn);
            if has_more_buf {
                self.deferred_commands.push_back(conn_id);
            }
            if has_more_sock {
                self.deferred_reads.push_back(conn_id);
            }
        }
    }

    fn apply_pending_kills(&mut self) {
        let kills = std::mem::take(&mut self.runtime.server.pending_client_kills);
        for client_id in kills {
            if let Some(&conn_id) = self.client_id_to_conn.get(&client_id) {
                self.clear_blocked_waiter(conn_id);
                if let Some(conn) = self.connections.get_mut(&conn_id) {
                    conn.closing = true;
                }
            }
        }
    }

    fn clear_blocked_waiter(&mut self, conn_id: ConnId) -> bool {
        let removed_reg = self.blocked_registry.remove(conn_id);
        let mut had_blocked = removed_reg;
        if let Some(conn) = self.connections.get_mut(&conn_id) {
            if conn.blocked.take().is_some() {
                had_blocked = true;
            }
            self.runtime.mark_client_unblocked(conn.session.client_id);
        }
        had_blocked
    }

    fn mark_connection_aborted(&mut self, conn_id: ConnId) -> bool {
        self.clear_blocked_waiter(conn_id);
        self.deferred_reads.remove(&conn_id);
        self.deferred_commands.remove(&conn_id);
        self.paused_conns.remove(&conn_id);
        if let Some(conn) = self.connections.get_mut(&conn_id) {
            let was_open = !conn.closing;
            conn.abort_output();
            was_open
        } else {
            false
        }
    }

    fn reap_closed_connections(&mut self, report: &mut ExecutionStepReport) {
        let to_remove: Vec<ConnId> = self
            .connections
            .iter()
            .filter(|(_, conn)| conn.closing && conn.output_drained_or_failed())
            .map(|(&id, _)| id)
            .collect();
        for conn_id in to_remove {
            if let Some(mut conn) = self.connections.remove(&conn_id) {
                self.blocked_registry.remove(conn_id);
                self.deferred_reads.remove(&conn_id);
                self.deferred_commands.remove(&conn_id);
                self.paused_conns.remove(&conn_id);
                let client_id = conn.session.client_id;
                let owner_id = conn.context.owner_id;
                self.closed_owner_accounting
                    .entry(owner_id)
                    .or_default()
                    .merge_from(conn.accounting);
                self.client_id_to_conn.remove(&client_id);
                self.runtime.mark_client_unblocked(client_id);
                self.runtime.pubsub_cleanup_client(client_id);
                self.runtime.remove_client_session(client_id);
                self.runtime.cleanup_disconnected_client(client_id);
                self.runtime.track_connection_closed();
                conn.transport.shutdown();
                report.connections_reaped = report.connections_reaped.saturating_add(1);
            }
        }
    }

    fn sync_blocking_info_counters(&mut self) {
        self.runtime.set_blocked_clients_count_for_info(
            self.blocked_registry.live_len() + self.paused_conns.len(),
        );
        let (keys, on_nokey) = self.blocked_registry.blocking_key_totals();
        self.runtime.set_blocking_keys_for_info(keys, on_nokey);
    }
}

fn encode_frame(frame: &RespFrame, resp3: bool, out: &mut Vec<u8>) {
    if resp3 {
        frame.encode_into_resp3(out);
    } else {
        frame.encode_into(out);
    }
}

fn parse_blocking_deadline(timeout_bytes: &[u8], now_ms: u64) -> Option<u64> {
    let timeout_secs: f64 = std::str::from_utf8(timeout_bytes).ok()?.parse().ok()?;
    if !timeout_secs.is_finite() || timeout_secs < 0.0 {
        return None;
    }
    if timeout_secs == 0.0 {
        return Some(u64::MAX);
    }
    let timeout_ms = timeout_secs * 1000.0;
    if !timeout_ms.is_finite() {
        return None;
    }
    let delta_ms = timeout_ms.ceil();
    if delta_ms > u64::MAX as f64 {
        return None;
    }
    now_ms.checked_add(delta_ms as u64)
}

fn parse_wait_deadline_ms(timeout_bytes: &[u8], now_ms: u64) -> Option<u64> {
    let ms: i64 = std::str::from_utf8(timeout_bytes).ok()?.parse().ok()?;
    if ms < 0 {
        return None;
    }
    if ms == 0 {
        return Some(u64::MAX);
    }
    now_ms.checked_add(ms as u64)
}

fn wait_should_block(argv: &[Vec<u8>], response: &RespFrame) -> bool {
    if argv.len() != 3 || !argv[0].eq_ignore_ascii_case(b"WAIT") {
        return false;
    }
    let Ok(req) = std::str::from_utf8(&argv[1])
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(())
    else {
        return false;
    };
    matches!(response, RespFrame::Integer(acked) if *acked < req)
}

fn waitaof_should_block(argv: &[Vec<u8>], response: &RespFrame) -> bool {
    if argv.len() != 4 || !argv[0].eq_ignore_ascii_case(b"WAITAOF") {
        return false;
    }
    let Some(req_local) = std::str::from_utf8(&argv[1])
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return false;
    };
    let Some(req_repl) = std::str::from_utf8(&argv[2])
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return false;
    };
    matches!(
        response,
        RespFrame::Array(Some(items))
            if items.len() == 2
                && matches!(
                    (&items[0], &items[1]),
                    (RespFrame::Integer(l), RespFrame::Integer(r))
                        if *l < req_local || *r < req_repl
                )
    )
}

fn try_build_driver_blocking_op(argv: &[Vec<u8>], now_ms: u64) -> Option<(DriverBlockingOp, u64)> {
    let cmd = argv.first()?;
    if cmd.eq_ignore_ascii_case(b"BLPOP")
        || cmd.eq_ignore_ascii_case(b"BRPOP")
        || cmd.eq_ignore_ascii_case(b"BZPOPMAX")
        || cmd.eq_ignore_ascii_case(b"BZPOPMIN")
    {
        if argv.len() < 3 {
            return None;
        }
        let dl = parse_blocking_deadline(argv.last()?, now_ms)?;
        let keys = argv[1..argv.len() - 1].to_vec();
        if keys.is_empty() {
            return None;
        }
        let op = if cmd.eq_ignore_ascii_case(b"BLPOP") {
            DriverBlockingOp::BLpop { keys }
        } else if cmd.eq_ignore_ascii_case(b"BRPOP") {
            DriverBlockingOp::BRpop { keys }
        } else if cmd.eq_ignore_ascii_case(b"BZPOPMAX") {
            DriverBlockingOp::BZpopMax { keys }
        } else {
            DriverBlockingOp::BZpopMin { keys }
        };
        Some((op, dl))
    } else if cmd.eq_ignore_ascii_case(b"BLMOVE") && argv.len() == 6 {
        let dl = parse_blocking_deadline(&argv[5], now_ms)?;
        Some((
            DriverBlockingOp::BLmove {
                source: argv[1].clone(),
            },
            dl,
        ))
    } else if cmd.eq_ignore_ascii_case(b"BRPOPLPUSH") && argv.len() == 4 {
        let dl = parse_blocking_deadline(&argv[3], now_ms)?;
        Some((
            DriverBlockingOp::BLmove {
                source: argv[1].clone(),
            },
            dl,
        ))
    } else if (cmd.eq_ignore_ascii_case(b"BLMPOP") || cmd.eq_ignore_ascii_case(b"BZMPOP"))
        && argv.len() >= 5
    {
        let dl = parse_blocking_deadline(&argv[1], now_ms)?;
        let op = if cmd.eq_ignore_ascii_case(b"BLMPOP") {
            DriverBlockingOp::BLmpop {
                argv: argv.to_vec(),
            }
        } else {
            DriverBlockingOp::BZmpop {
                argv: argv.to_vec(),
            }
        };
        Some((op, dl))
    } else if cmd.eq_ignore_ascii_case(b"XREAD") || cmd.eq_ignore_ascii_case(b"XREADGROUP") {
        let positions = stream_read_argument_positions(argv)?;
        let dl = parse_wait_deadline_ms(argv.get(positions.block_timeout_index?)?, now_ms)?;
        let op = if cmd.eq_ignore_ascii_case(b"XREAD") {
            DriverBlockingOp::BXread {
                argv: argv.to_vec(),
            }
        } else {
            DriverBlockingOp::BXreadgroup {
                argv: argv.to_vec(),
            }
        };
        Some((op, dl))
    } else if cmd.eq_ignore_ascii_case(b"WAIT") && argv.len() == 3 {
        let dl = parse_wait_deadline_ms(&argv[2], now_ms)?;
        Some((
            DriverBlockingOp::Wait {
                argv: argv.to_vec(),
                required_offset: ReplOffset(0),
            },
            dl,
        ))
    } else if cmd.eq_ignore_ascii_case(b"WAITAOF") && argv.len() == 4 {
        let dl = parse_wait_deadline_ms(&argv[3], now_ms)?;
        Some((
            DriverBlockingOp::Waitaof {
                argv: argv.to_vec(),
                required_offset: ReplOffset(0),
            },
            dl,
        ))
    } else {
        None
    }
}

fn driver_timeout_response(op: &DriverBlockingOp, runtime: &mut Runtime) -> RespFrame {
    match op {
        DriverBlockingOp::Wait {
            argv,
            required_offset,
        } => runtime.execute_wait_at_offset(argv, *required_offset),
        DriverBlockingOp::Waitaof {
            argv,
            required_offset,
        } => runtime.execute_waitaof_at_offset(argv, *required_offset),
        _ => RespFrame::Array(None),
    }
}

fn try_fulfill_driver_blocked(
    op: &DriverBlockingOp,
    original_argv: &[Vec<u8>],
    runtime: &mut Runtime,
    now_ms: u64,
) -> Option<RespFrame> {
    match op {
        DriverBlockingOp::BLpop { keys } | DriverBlockingOp::BRpop { keys } => {
            if !keys.iter().any(|k| runtime.peek_is_list(k, now_ms)) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                original_argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BLmove { source } => {
            if !runtime.peek_is_list(source, now_ms) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                original_argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BZpopMax { keys } | DriverBlockingOp::BZpopMin { keys } => {
            if !keys.iter().any(|k| runtime.peek_is_zset(k, now_ms)) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                original_argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BLmpop { argv } => {
            if !op.keys().iter().any(|k| runtime.peek_is_list(k, now_ms)) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BZmpop { argv } => {
            if !op.keys().iter().any(|k| runtime.peek_is_zset(k, now_ms)) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BXread { argv } => {
            if !op.keys().iter().any(|k| runtime.peek_is_stream(k, now_ms)) {
                return None;
            }
            runtime.execute_blocked_argv_with_unix_time_us(
                argv,
                now_ms,
                now_ms.saturating_mul(1_000),
            )
        }
        DriverBlockingOp::BXreadgroup { argv } => runtime.execute_blocked_argv_with_unix_time_us(
            argv,
            now_ms,
            now_ms.saturating_mul(1_000),
        ),
        DriverBlockingOp::Wait {
            argv,
            required_offset,
        } => {
            let reply = runtime.execute_wait_at_offset(argv, *required_offset);
            if matches!(reply, RespFrame::Error(_)) || !wait_should_block(argv, &reply) {
                Some(reply)
            } else {
                None
            }
        }
        DriverBlockingOp::Waitaof {
            argv,
            required_offset,
        } => {
            let reply = runtime.execute_waitaof_at_offset(argv, *required_offset);
            if matches!(reply, RespFrame::Error(_)) || !waitaof_should_block(argv, &reply) {
                Some(reply)
            } else {
                None
            }
        }
    }
}

const MIO_LISTENER_TOKEN: Token = Token(0);

/// Real-socket `mio::Poll` adapter over [`HostedServerDriver<TcpTransportEndpoint>`].
///
/// Proves that the separated driver operates identically over real kernel TCP
/// sockets (with real `EPOLLET`/`kqueue` readiness and kernel send/recv buffers)
/// and over deterministic in-memory transports.
pub struct MioTcpDriver {
    poll: Poll,
    events: Events,
    listener: TcpListener,
    local_addr: SocketAddr,
    driver: HostedServerDriver<TcpTransportEndpoint>,
    writable_armed: HashSet<ConnId>,
    next_owner_id: u64,
}

impl MioTcpDriver {
    pub fn bind(
        addr: SocketAddr,
        mut runtime: Runtime,
        budget: ConnectionWorkBudget,
    ) -> io::Result<Self> {
        let mut listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        runtime.set_server_port(local_addr.port());
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, MIO_LISTENER_TOKEN, Interest::READABLE)?;
        Ok(Self {
            poll,
            events: Events::with_capacity(256),
            listener,
            local_addr,
            driver: HostedServerDriver::new(runtime, budget),
            writable_armed: HashSet::new(),
            next_owner_id: 1,
        })
    }

    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[must_use]
    pub fn driver(&self) -> &HostedServerDriver<TcpTransportEndpoint> {
        &self.driver
    }

    pub fn driver_mut(&mut self) -> &mut HostedServerDriver<TcpTransportEndpoint> {
        &mut self.driver
    }

    #[must_use]
    pub fn live_connection_ids(&self) -> Vec<ConnId> {
        self.driver.connections.keys().copied().collect()
    }

    /// Perform one bounded poll + accept + transport + command/timer tick using
    /// caller-supplied `now_ms`.
    pub fn poll_once(&mut self, max_wait: Duration, now_ms: u64) -> io::Result<DriverStepReport> {
        let timeout = match self.driver.next_deadline_ms(now_ms) {
            Some(dl) => {
                let rem = Duration::from_millis(dl.saturating_sub(now_ms));
                rem.min(max_wait)
            }
            None => max_wait,
        };
        match self.poll.poll(&mut self.events, Some(timeout)) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }

        let mut accept_ready = false;
        let mut readiness = Vec::new();
        for ev in self.events.iter() {
            if ev.token() == MIO_LISTENER_TOKEN {
                accept_ready = true;
            } else {
                readiness.push(ReadinessEvent {
                    conn_id: ConnId(ev.token().0 as u64),
                    readable: ev.is_readable(),
                    writable: ev.is_writable(),
                    read_closed: ev.is_read_closed(),
                    error: ev.is_error() || ev.is_write_closed(),
                });
            }
        }

        if accept_ready {
            for _ in 0..64 {
                match self.listener.accept() {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        let owner_id = self.next_owner_id;
                        self.next_owner_id = self.next_owner_id.wrapping_add(1).max(1);
                        let ctx = OperationContext::new(owner_id, format!("tcp-client:{owner_id}"));
                        match self.driver.accept_connection(
                            TcpTransportEndpoint::new(stream),
                            ctx,
                            now_ms,
                        ) {
                            Ok(conn_id) => {
                                if let Some(conn) = self.driver.connections.get_mut(&conn_id) {
                                    let token = Token(conn_id.0 as usize);
                                    let _ = self.poll.registry().register(
                                        conn.transport.stream_mut(),
                                        token,
                                        Interest::READABLE,
                                    );
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Err(ref err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(ref err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }

        let report = self.driver.step(&readiness, now_ms);

        // Keep mio WRITABLE interest synchronized with pending output buffers.
        self.writable_armed
            .retain(|id| self.driver.connections.contains_key(id));
        let conn_ids: Vec<ConnId> = self.driver.connections.keys().copied().collect();
        for conn_id in conn_ids {
            let want_write = self.driver.needs_writable(conn_id);
            let is_armed = self.writable_armed.contains(&conn_id);
            if want_write != is_armed
                && let Some(conn) = self.driver.connections.get_mut(&conn_id)
            {
                let token = Token(conn_id.0 as usize);
                let interest = if want_write {
                    Interest::READABLE | Interest::WRITABLE
                } else {
                    Interest::READABLE
                };
                if self
                    .poll
                    .registry()
                    .reregister(conn.transport.stream_mut(), token, interest)
                    .is_ok()
                {
                    if want_write {
                        self.writable_armed.insert(conn_id);
                    } else {
                        self.writable_armed.remove(&conn_id);
                    }
                }
            }
        }

        Ok(report)
    }
}
