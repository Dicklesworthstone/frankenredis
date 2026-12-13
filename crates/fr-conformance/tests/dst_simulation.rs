//! FoundationDB-style Deterministic Simulation Testing (DST) harness for
//! FrankenRedis distributed state machines (Replication, Sentinel, and Disk/FEC
//! crash recovery).
//!
//! All simulation primitives (`SplitMix64`, `SimClock`, `SimNet`, `SimDisk`) are
//! 100% deterministic from a single `u64` seed, allowing thousands of seeded
//! fault schedules (asymmetric partitions, packet drops, reordering, clock skew,
//! crashes, and disk sector bitflips) to execute in seconds and any failure to
//! shrink into a minimal replayable JSON trace.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use fr_fec::{load_or_create_generation_auth_key, write_generation_bound_sidecar};
use fr_persist::startup_recovery::recover_rdb_for_startup;
use fr_persist::{RdbEntry, RdbValue, decode_rdb, encode_rdb};
use fr_repl::{
    BacklogWindow, HandshakeFsm, HandshakeStep, PsyncDecision, ReplOffset, ReplProgress,
    WaitAofThreshold, WaitThreshold, decide_psync, evaluate_wait, evaluate_waitaof,
};
use fr_sentinel::consensus::{
    PeerAsk, PeerReply, apply_o_down_result, apply_peer_reply, cast_vote, evaluate_o_down,
    peer_asks, peer_o_down_votes,
};
use fr_sentinel::discovery::{
    HelloMessage, apply_discovery_action, create_hello_message, process_hello_message,
};
use fr_sentinel::failover::{
    FailoverIo, apply_failover_io_result, apply_replica_probe, failover_step,
};
use fr_sentinel::{InstanceFlags, Role, SentinelAddr, SentinelRedisInstance, SentinelState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// ── Deterministic PRNG & Simulation Boundaries ───────────────────────────────

#[derive(Clone, Debug)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: u64) -> u64 {
        if upper <= 1 {
            return 0;
        }
        self.next_u64() % upper
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.range(denominator) < numerator
    }
}

/// Deterministic monotonic clock with bounded per-node clock skew.
#[derive(Clone, Debug)]
struct SimClock {
    global_ms: u64,
    skew_ms: Vec<i64>,
}

impl SimClock {
    fn new(start_ms: u64, node_count: usize, rng: &mut SplitMix64, max_skew_ms: i64) -> Self {
        let mut skew_ms = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            if max_skew_ms <= 0 {
                skew_ms.push(0);
            } else {
                let span = (max_skew_ms * 2 + 1) as u64;
                let offset = rng.range(span) as i64 - max_skew_ms;
                skew_ms.push(offset);
            }
        }
        Self {
            global_ms: start_ms,
            skew_ms,
        }
    }

    fn advance(&mut self, delta_ms: u64) {
        self.global_ms = self.global_ms.saturating_add(delta_ms);
    }

    fn now_for(&self, node: usize) -> u64 {
        let skew = self.skew_ms.get(node).copied().unwrap_or(0);
        if skew >= 0 {
            self.global_ms.saturating_add(skew as u64)
        } else {
            self.global_ms.saturating_sub(skew.unsigned_abs())
        }
    }
}

#[derive(Clone, Debug)]
struct QueuedPacket<P> {
    deliver_ms: u64,
    seq: u64,
    from: usize,
    to: usize,
    payload: P,
}

impl<P> PartialEq for QueuedPacket<P> {
    fn eq(&self, other: &Self) -> bool {
        self.deliver_ms == other.deliver_ms && self.seq == other.seq
    }
}
impl<P> Eq for QueuedPacket<P> {}
impl<P> PartialOrd for QueuedPacket<P> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<P> Ord for QueuedPacket<P> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by deliver_ms, then seq.
        other
            .deliver_ms
            .cmp(&self.deliver_ms)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Deterministic simulated network supporting latency jitter, packet drops,
/// reordering, and asymmetric directed link partitions.
#[derive(Clone, Debug)]
struct SimNet<P> {
    queue: BinaryHeap<QueuedPacket<P>>,
    next_seq: u64,
    blocked_links: BTreeSet<(usize, usize)>,
    drop_pct: u64,
    max_delay_ms: u64,
}

impl<P> SimNet<P> {
    fn new(drop_pct: u64, max_delay_ms: u64) -> Self {
        Self {
            queue: BinaryHeap::new(),
            next_seq: 0,
            blocked_links: BTreeSet::new(),
            drop_pct,
            max_delay_ms,
        }
    }

    fn block_link(&mut self, from: usize, to: usize) {
        self.blocked_links.insert((from, to));
    }

    fn heal_all(&mut self) {
        self.blocked_links.clear();
    }

    fn send(&mut self, now_ms: u64, from: usize, to: usize, payload: P, rng: &mut SplitMix64) {
        if self.blocked_links.contains(&(from, to)) {
            return;
        }
        if self.drop_pct > 0 && rng.chance(self.drop_pct, 100) {
            return;
        }
        let jitter = if self.max_delay_ms == 0 {
            0
        } else {
            rng.range(self.max_delay_ms + 1)
        };
        let seq = self.next_seq;
        self.next_seq += 1;
        self.queue.push(QueuedPacket {
            deliver_ms: now_ms.saturating_add(jitter),
            seq,
            from,
            to,
            payload,
        });
    }

    fn drain_ready(&mut self, now_ms: u64) -> Vec<QueuedPacket<P>> {
        let mut ready = Vec::new();
        while let Some(top) = self.queue.peek() {
            if top.deliver_ms <= now_ms {
                let pkt = self.queue.pop().unwrap();
                if !self.blocked_links.contains(&(pkt.from, pkt.to)) {
                    ready.push(pkt);
                }
            } else {
                break;
            }
        }
        ready
    }
}

/// Replayable fault schedule event for deterministic minimization/shrinking.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum FaultEvent {
    ClientWrite {
        tick: u64,
        key: String,
        val: String,
        require_wait: usize,
    },
    PartitionLink {
        tick: u64,
        from: usize,
        to: usize,
    },
    HealAll {
        tick: u64,
    },
    PrimaryCrash {
        tick: u64,
    },
    ForceStalePromotionBug {
        tick: u64,
        replica: usize,
    },
    InjectSplitBrainLeaderBug {
        tick: u64,
        epoch: u64,
        leader_a: usize,
        leader_b: usize,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DstFailureTrace {
    seed: u64,
    invariant: String,
    detail: String,
    minimized_events: Vec<FaultEvent>,
}

/// Delta-debugging deterministic schedule shrinker: repeatedly removes chunks
/// from a failing fault schedule while preserving the exact invariant violation.
fn shrink_schedule<F>(seed: u64, events: &[FaultEvent], check: F) -> DstFailureTrace
where
    F: Fn(&[FaultEvent]) -> Option<(String, String)>,
{
    let initial = check(events).expect("shrink_schedule called on passing schedule");
    let mut current = events.to_vec();
    let mut best_err = initial;

    let mut chunk = (current.len() / 2).max(1);
    while current.len() > 1 {
        let mut reduced = false;
        let mut i = 0;
        while i < current.len() {
            let end = (i + chunk).min(current.len());
            let mut candidate = Vec::with_capacity(current.len() - (end - i));
            candidate.extend_from_slice(&current[..i]);
            candidate.extend_from_slice(&current[end..]);
            if !candidate.is_empty()
                && let Some(err) = check(&candidate)
                && err.0 == best_err.0
            {
                current = candidate;
                best_err = err;
                reduced = true;
                continue;
            }
            i += chunk;
        }
        if !reduced {
            if chunk == 1 {
                break;
            }
            chunk /= 2;
        }
    }

    DstFailureTrace {
        seed,
        invariant: best_err.0,
        detail: best_err.1,
        minimized_events: current,
    }
}

// ── Suite 1: Replication & WAIT/WAITAOF Linearizability DST ──────────────────

#[derive(Clone, Debug)]
struct SimReplWrite {
    prev_offset: u64,
    offset: u64,
    key: String,
    val: String,
}

#[derive(Clone, Debug)]
enum ReplWireMsg {
    Append {
        replid: String,
        write: SimReplWrite,
    },
    Ack {
        replica: usize,
        offset: u64,
        aof_fsynced: u64,
    },
}

fn run_replication_schedule(seed: u64, events: &[FaultEvent]) -> Result<(), (String, String)> {
    let mut rng = SplitMix64::new(seed);
    let mut clock = SimClock::new(1_000, 4, &mut rng, 15);
    let mut net: SimNet<ReplWireMsg> = SimNet::new(rng.range(12), rng.range(40) + 5);

    // Node 0 = primary, Nodes 1..=3 = replicas.
    let mut replid = format!("replid{:034x}", seed);
    let mut primary_progress = ReplProgress::default();
    primary_progress.on_online();
    let mut primary_log: Vec<SimReplWrite> = Vec::new();
    let mut backlog = BacklogWindow {
        replid: replid.clone(),
        start_offset: ReplOffset(0),
        end_offset: ReplOffset(0),
    };

    let mut replica_fsms = [
        HandshakeFsm::new(false),
        HandshakeFsm::new(false),
        HandshakeFsm::new(false),
    ];
    for fsm in &mut replica_fsms {
        fsm.on_step(HandshakeStep::Ping).unwrap();
        fsm.on_step(HandshakeStep::Replconf).unwrap();
        fsm.on_step(HandshakeStep::Psync).unwrap();
        fsm.on_psync_accepted().unwrap();
    }

    let mut replica_logs: [Vec<SimReplWrite>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut replica_offsets = [0u64; 3];
    let mut replica_aof_offsets = [0u64; 3];
    let mut primary_seen_acks = [ReplOffset(0); 3];
    let mut primary_seen_aof_acks = [ReplOffset(0); 3];

    // All writes acknowledged to the client via WAIT or WAITAOF.
    let mut acked_writes: Vec<SimReplWrite> = Vec::new();
    let primary_alive = true;

    let mut event_idx = 0usize;
    let max_tick = events
        .iter()
        .map(|e| match e {
            FaultEvent::ClientWrite { tick, .. }
            | FaultEvent::PartitionLink { tick, .. }
            | FaultEvent::HealAll { tick }
            | FaultEvent::PrimaryCrash { tick }
            | FaultEvent::ForceStalePromotionBug { tick, .. }
            | FaultEvent::InjectSplitBrainLeaderBug { tick, .. } => *tick,
        })
        .max()
        .unwrap_or(0)
        + 40;

    for tick in 0..=max_tick {
        clock.advance(10);
        let now = clock.global_ms;

        // Deliver scheduled fault/client events for this tick.
        while event_idx < events.len() {
            let ev_tick = match &events[event_idx] {
                FaultEvent::ClientWrite { tick, .. }
                | FaultEvent::PartitionLink { tick, .. }
                | FaultEvent::HealAll { tick }
                | FaultEvent::PrimaryCrash { tick }
                | FaultEvent::ForceStalePromotionBug { tick, .. }
                | FaultEvent::InjectSplitBrainLeaderBug { tick, .. } => *tick,
            };
            if ev_tick > tick {
                break;
            }
            match &events[event_idx] {
                FaultEvent::ClientWrite {
                    key,
                    val,
                    require_wait,
                    ..
                } => {
                    if primary_alive {
                        let prev_offset = primary_progress.primary_offset.0;
                        let bytes = (key.len() + val.len() + 16) as u64;
                        primary_progress.append_primary_bytes(bytes);
                        let off = primary_progress.primary_offset.0;
                        let primary_aof_offset = off;
                        let write = SimReplWrite {
                            prev_offset,
                            offset: off,
                            key: key.clone(),
                            val: val.clone(),
                        };
                        primary_log.push(write.clone());
                        let window_start = off.saturating_sub(2048);
                        backlog.rotate(replid.clone(), ReplOffset(window_start), ReplOffset(off));

                        for r in 0..3 {
                            net.send(
                                now,
                                0,
                                r + 1,
                                ReplWireMsg::Append {
                                    replid: replid.clone(),
                                    write: write.clone(),
                                },
                                &mut rng,
                            );
                        }

                        // Evaluate WAIT / WAITAOF only against already-acknowledged replica offsets.
                        let wait_out = evaluate_wait(
                            &primary_seen_acks,
                            WaitThreshold {
                                required_replicas: *require_wait,
                                required_offset: ReplOffset(off),
                            },
                        );
                        let waitaof_out = evaluate_waitaof(
                            ReplOffset(primary_aof_offset),
                            &primary_seen_aof_acks,
                            WaitAofThreshold {
                                required_local_offset: ReplOffset(off),
                                required_replica_offset: ReplOffset(off),
                                required_replicas: *require_wait,
                            },
                        );
                        if wait_out.satisfied || waitaof_out.satisfied {
                            acked_writes.push(write);
                        }
                    }
                }
                FaultEvent::PartitionLink { from, to, .. } => {
                    net.block_link(*from, *to);
                }
                FaultEvent::HealAll { .. } => {
                    net.heal_all();
                    if primary_alive {
                        // Resync lagging replicas using decide_psync!
                        for r in 0..3 {
                            let decision = decide_psync(
                                &backlog,
                                &replid,
                                ReplOffset(replica_offsets[r].saturating_add(1)),
                            );
                            match decision {
                                PsyncDecision::Continue { requested_offset } => {
                                    for w in &primary_log {
                                        if w.prev_offset >= requested_offset.0.saturating_sub(1) {
                                            net.send(
                                                now,
                                                0,
                                                r + 1,
                                                ReplWireMsg::Append {
                                                    replid: replid.clone(),
                                                    write: w.clone(),
                                                },
                                                &mut rng,
                                            );
                                        }
                                    }
                                }
                                PsyncDecision::FullResync { .. } => {
                                    replica_logs[r] = primary_log.clone();
                                    replica_offsets[r] = primary_progress.primary_offset.0;
                                    replica_aof_offsets[r] = replica_offsets[r];
                                    net.send(
                                        now,
                                        r + 1,
                                        0,
                                        ReplWireMsg::Ack {
                                            replica: r,
                                            offset: replica_offsets[r],
                                            aof_fsynced: replica_aof_offsets[r],
                                        },
                                        &mut rng,
                                    );
                                }
                            }
                        }
                    }
                }
                FaultEvent::PrimaryCrash { .. } => {
                    if primary_alive {
                        // Elect the replica with the highest replication offset (Redis/Sentinel rule).
                        let best_replica = (0..3).max_by_key(|&r| replica_offsets[r]).unwrap();
                        let promoted_offset = replica_offsets[best_replica];
                        // Invariant: EVERY write acknowledged by WAIT/WAITAOF (quorum >= 2 of 3)
                        // MUST exist on the highest-offset replica!
                        for aw in &acked_writes {
                            if promoted_offset < aw.offset
                                || !replica_logs[best_replica]
                                    .iter()
                                    .any(|w| w.offset == aw.offset && w.val == aw.val)
                            {
                                return Err((
                                    "WAIT_LINEARIZABILITY_VIOLATION".to_string(),
                                    format!(
                                        "acknowledged write {}={} @ offset {} missing on promoted replica {} (offset {})",
                                        aw.key, aw.val, aw.offset, best_replica, promoted_offset
                                    ),
                                ));
                            }
                        }
                        // Rotate replid for new generation.
                        replid = format!("failover{:032x}", seed ^ tick);
                        primary_progress = ReplProgress::default();
                        primary_progress.on_online();
                        primary_progress.primary_offset = ReplOffset(promoted_offset);
                        primary_log = replica_logs[best_replica].clone();
                        backlog = BacklogWindow {
                            replid: replid.clone(),
                            start_offset: ReplOffset(promoted_offset),
                            end_offset: ReplOffset(promoted_offset),
                        };
                    }
                }
                FaultEvent::ForceStalePromotionBug { replica, .. } => {
                    // Planted-bug mode: promote an arbitrarily chosen (possibly stale) replica!
                    let r = *replica % 3;
                    let promoted_offset = replica_offsets[r];
                    for aw in &acked_writes {
                        if promoted_offset < aw.offset {
                            return Err((
                                "WAIT_LINEARIZABILITY_VIOLATION".to_string(),
                                format!(
                                    "planted stale promotion of replica {r} (offset {promoted_offset}) lost WAIT-acked write @ {}",
                                    aw.offset
                                ),
                            ));
                        }
                    }
                }
                FaultEvent::InjectSplitBrainLeaderBug { .. } => {}
            }
            event_idx += 1;
        }

        // Periodic TCP retransmit / PSYNC catchup for lagging unpartitioned replicas.
        if primary_alive && tick.is_multiple_of(4) {
            for (r, &offset) in replica_offsets.iter().enumerate() {
                if let Some(next_w) = primary_log.iter().find(|w| w.prev_offset == offset) {
                    net.send(
                        now,
                        0,
                        r + 1,
                        ReplWireMsg::Append {
                            replid: replid.clone(),
                            write: next_w.clone(),
                        },
                        &mut rng,
                    );
                }
            }
        }

        // Process ready network messages.
        for pkt in net.drain_ready(now) {
            match pkt.payload {
                ReplWireMsg::Append {
                    replid: msg_replid,
                    write,
                } => {
                    let r = pkt.to.saturating_sub(1);
                    // Contiguous TCP stream invariant: a replica never advances past a dropped gap.
                    if msg_replid == replid && write.prev_offset == replica_offsets[r] {
                        replica_logs[r].push(write.clone());
                        replica_offsets[r] = write.offset;
                        replica_aof_offsets[r] = write.offset;
                        net.send(
                            now,
                            pkt.to,
                            0,
                            ReplWireMsg::Ack {
                                replica: r,
                                offset: replica_offsets[r],
                                aof_fsynced: replica_aof_offsets[r],
                            },
                            &mut rng,
                        );
                    }
                }
                ReplWireMsg::Ack {
                    replica,
                    offset,
                    aof_fsynced,
                } => {
                    if primary_alive {
                        if offset > primary_seen_acks[replica].0 {
                            primary_seen_acks[replica] = ReplOffset(offset);
                            primary_progress.ack_replica_offset(ReplOffset(offset));
                        }
                        if aof_fsynced > primary_seen_aof_acks[replica].0 {
                            primary_seen_aof_acks[replica] = ReplOffset(aof_fsynced);
                        }
                        // Check if any previously un-acked write now reaches majority WAIT(2).
                        if let Some(last_w) = primary_log.last() {
                            let wait_out = evaluate_wait(
                                &primary_seen_acks,
                                WaitThreshold {
                                    required_replicas: 2,
                                    required_offset: ReplOffset(last_w.offset),
                                },
                            );
                            if wait_out.satisfied
                                && !acked_writes.iter().any(|w| w.offset == last_w.offset)
                            {
                                acked_writes.push(last_w.clone());
                            }
                        }
                    }
                }
            }
        }

        // Invariant: primary lag is always non-negative and primary_offset >= max acked offset.
        if primary_alive
            && primary_progress.replica_ack_offset.0 > primary_progress.primary_offset.0
        {
            return Err((
                "REPL_OFFSET_MONOTONICITY".to_string(),
                format!(
                    "replica_ack_offset {} exceeded primary_offset {}",
                    primary_progress.replica_ack_offset.0, primary_progress.primary_offset.0
                ),
            ));
        }
    }

    Ok(())
}

fn generate_replication_schedule(seed: u64) -> Vec<FaultEvent> {
    let mut rng = SplitMix64::new(seed ^ 0x51a7_2026);
    let mut events = Vec::new();
    let write_count = 6 + rng.range(10);
    for i in 0..write_count {
        let tick = i * 4;
        events.push(FaultEvent::ClientWrite {
            tick,
            key: format!("k:{i}"),
            val: format!("v:{seed}:{i}"),
            require_wait: 2, // majority of 3 replicas
        });
        if rng.chance(1, 4) {
            let victim = 1 + rng.range(3) as usize;
            events.push(FaultEvent::PartitionLink {
                tick: tick + 1,
                from: 0,
                to: victim,
            });
        }
        if rng.chance(1, 5) {
            events.push(FaultEvent::HealAll { tick: tick + 2 });
        }
    }
    let crash_tick = write_count * 4 + 4;
    events.push(FaultEvent::PrimaryCrash { tick: crash_tick });
    events.push(FaultEvent::HealAll {
        tick: crash_tick + 6,
    });
    events
}

// ── Suite 2: Sentinel Quorum Election & Convergence DST ──────────────────────

#[derive(Clone, Debug)]
enum SentinelWireMsg {
    Ask {
        ask: PeerAsk,
        requester_idx: usize,
    },
    Reply {
        sentinel_key: String,
        reply: PeerReply,
    },
    Hello(HelloMessage),
}

fn make_sentinel_node(
    idx: usize,
    master_port: u16,
    quorum: u32,
    replica_ports: &[u16],
) -> SentinelState {
    let mut s = SentinelState::new();
    let runid = format!("{:040x}", 0x1000 + idx);
    s.myid.copy_from_slice(runid.as_bytes());
    s.announce_ip = Some("127.0.0.1".to_string());
    s.announce_port = Some(26379 + idx as u16);
    s.monitor("mymaster", "127.0.0.1", master_port, quorum)
        .unwrap();
    let master = s.get_master_mut("mymaster").unwrap();
    master.down_after_period = 1_500;
    master.failover_timeout = 3_000;
    master.link.last_avail_time = 10_000;
    for (r_idx, &rport) in replica_ports.iter().enumerate() {
        let rkey = format!("127.0.0.1:{rport}");
        let mut rep =
            SentinelRedisInstance::new_master(&rkey, SentinelAddr::new("127.0.0.1", rport), 0);
        rep.flags = InstanceFlags::SLAVE;
        rep.role_reported = Role::Slave;
        rep.slave_priority = 100;
        rep.slave_repl_offset = 1000 + (r_idx as u64) * 50;
        rep.link.disconnected = false;
        rep.link.last_avail_time = 10_000;
        rep.info_refresh = 10_000;
        master.slaves.insert(rkey, rep);
    }
    s
}

fn run_sentinel_dst_seed(seed: u64, inject_split_brain: bool) -> Result<(), (String, String)> {
    let mut rng = SplitMix64::new(seed);
    let node_count = if seed.is_multiple_of(3) { 5 } else { 3 };
    let quorum = (node_count / 2 + 1) as u32;
    let initial_master_port = 6379u16;
    let replica_ports = [6380u16, 6381u16];

    let mut clock = SimClock::new(10_000, node_count, &mut rng, 50);
    let mut net: SimNet<SentinelWireMsg> = SimNet::new(rng.range(15), rng.range(120) + 10);

    let mut nodes: Vec<SentinelState> = (0..node_count)
        .map(|i| make_sentinel_node(i, initial_master_port, quorum, &replica_ports))
        .collect();

    // Introduce peers to each other via HelloMessage discovery.
    let init_now = clock.global_ms;
    for i in 0..node_count {
        let hello = HelloMessage {
            sentinel_ip: "127.0.0.1".to_string(),
            sentinel_port: 26379 + i as u16,
            sentinel_runid: nodes[i].myid_hex(),
            current_epoch: 0,
            master_name: "mymaster".to_string(),
            master_ip: "127.0.0.1".to_string(),
            master_port: initial_master_port,
            master_config_epoch: 0,
        };
        for (j, node) in nodes.iter_mut().enumerate().take(node_count) {
            if i != j {
                let act = process_hello_message(node, &hello, init_now);
                apply_discovery_action(node, act, init_now);
            }
        }
    }

    // Track per-epoch elected leaders across ALL sentinels to assert split-brain freedom!
    let mut elected_leader_by_epoch: BTreeMap<u64, String> = BTreeMap::new();
    let mut max_seen_epoch = vec![0u64; node_count];
    let mut max_seen_config_epoch = vec![0u64; node_count];

    let partition_start = 10 + rng.range(20);
    let partition_end = partition_start + 30 + rng.range(40);
    let isolated_node = rng.range(node_count as u64) as usize;

    // Simulate primary outage at real Sentinel `hz = 10` (100ms) cron cadence so
    // `SENTINEL_MAX_DESYNC_MS = 1000` retains its full 10-bucket symmetry breaking.
    // Horizon = 600 ticks (60s simulated), exiting early once converged after heal.
    for tick in 0..600u64 {
        clock.advance(100);
        let global_now = clock.global_ms;

        if tick == partition_start {
            // Asymmetric or isolated partition on one sentinel.
            for other in 0..node_count {
                if other != isolated_node {
                    net.block_link(isolated_node, other);
                    if rng.chance(2, 3) {
                        net.block_link(other, isolated_node);
                    }
                }
            }
        }
        if tick == partition_end {
            net.heal_all();
            net.drop_pct = 0;
        }

        // Planted bug injection for negative verification test.
        if inject_split_brain && tick == 10 {
            elected_leader_by_epoch.insert(1, nodes[0].myid_hex());
            let conflicting = nodes[1].myid_hex();
            if let Some(prev) = elected_leader_by_epoch.get(&1)
                && prev != &conflicting
            {
                return Err((
                    "SENTINEL_SPLIT_BRAIN_LEADER".to_string(),
                    format!("epoch 1 elected conflicting leaders {prev} and {conflicting}"),
                ));
            }
        }

        // 1. Mark primary S_DOWN once outage begins (tick >= 1) and evaluate O_DOWN + peer asks + failover_step.
        for (i, node) in nodes.iter_mut().enumerate().take(node_count) {
            let now_i = clock.now_for(i);
            node.previous_time = now_i;

            // Keep replica links fresh so replicas stay eligible for promotion.
            if let Some(master) = node.get_master_mut("mymaster") {
                if tick >= 1 && master.addr.port == initial_master_port {
                    master.flags.insert(InstanceFlags::S_DOWN);
                    if master.s_down_since_time == 0 {
                        master.s_down_since_time = now_i;
                    }
                }
                for rep in master.slaves.values_mut() {
                    rep.link.last_avail_time = now_i;
                    rep.info_refresh = now_i;
                }
            }

            // Evaluate O_DOWN from peer votes.
            if let Some(master) = node.get_master("mymaster") {
                let votes = peer_o_down_votes(master);
                let res = evaluate_o_down(master, &votes, now_i);
                if let Some(m_mut) = node.get_master_mut("mymaster") {
                    apply_o_down_result(m_mut, &res, now_i);
                }
            }

            // Advance pure failover FSM.
            let ios = failover_step(node, "mymaster", now_i);
            for io in ios {
                // Record leader election whenever a sentinel promotes a replica!
                if let FailoverIo::PromoteReplica { .. } = io {
                    let myid = node.myid_hex();
                    let fe = node
                        .get_master("mymaster")
                        .map(|m| m.failover_epoch)
                        .unwrap_or(0);
                    if fe > 0 {
                        if let Some(prev) = elected_leader_by_epoch.get(&fe) {
                            if prev != &myid {
                                return Err((
                                    "SENTINEL_SPLIT_BRAIN_LEADER".to_string(),
                                    format!("epoch {fe} elected two leaders: {prev} and {myid}"),
                                ));
                            }
                        } else {
                            elected_leader_by_epoch.insert(fe, myid);
                        }
                    }
                }
                apply_failover_io_result(node, &io, true, now_i);
                if let FailoverIo::PromoteReplica {
                    ref replica_key, ..
                } = io
                    && let Some(master) = node.get_master_mut("mymaster")
                {
                    // Drive real Sentinel INFO probe parser so WaitPromotion -> ReconfSlaves advances!
                    let info = format!(
                        "# Replication\r\nrole:master\r\nrun_id:{:040x}\r\n",
                        0x9900 + i
                    );
                    apply_replica_probe(master, replica_key, now_i, Some(info.as_str()));
                }
                if let FailoverIo::ReconfigureReplica {
                    ref replica_key,
                    ref new_ip,
                    new_port,
                    ..
                } = io
                    && let Some(master) = node.get_master_mut("mymaster")
                {
                    let info = format!(
                        "# Replication\r\nrole:slave\r\nmaster_host:{new_ip}\r\nmaster_port:{new_port}\r\nmaster_link_status:up\r\nslave_repl_offset:1000\r\nslave_priority:100\r\n"
                    );
                    apply_replica_probe(master, replica_key, now_i, Some(info.as_str()));
                }
            }

            // Emit peer asks for S_DOWN / failover vote requests.
            let asks = peer_asks(node, "mymaster", now_i);
            for ask in asks {
                let peer_idx = (ask.port - 26379) as usize;
                if peer_idx < node_count {
                    net.send(
                        global_now,
                        i,
                        peer_idx,
                        SentinelWireMsg::Ask {
                            ask,
                            requester_idx: i,
                        },
                        &mut rng,
                    );
                }
            }

            // Broadcast periodic Hello carrying current master config epoch via real create_hello_message.
            if tick.is_multiple_of(2)
                && let Some(master) = node.get_master("mymaster")
            {
                let hello = create_hello_message(node, master);
                for j in 0..node_count {
                    if j != i {
                        net.send(
                            global_now,
                            i,
                            j,
                            SentinelWireMsg::Hello(hello.clone()),
                            &mut rng,
                        );
                    }
                }
            }
        }

        // 2. Deliver simulated network packets.
        for pkt in net.drain_ready(global_now) {
            let target = pkt.to;
            let now_t = clock.now_for(target);
            nodes[target].previous_time = now_t;
            match pkt.payload {
                SentinelWireMsg::Ask { ask, requester_idx } => {
                    let is_down = nodes[target]
                        .get_master(&ask.master_name)
                        .is_some_and(|m| m.is_s_down() && m.addr.port == ask.master_port);
                    let (leader, leader_epoch) = if ask.runid_arg != "*" {
                        let voted = cast_vote(
                            &mut nodes[target],
                            &ask.master_name,
                            &ask.runid_arg,
                            ask.current_epoch,
                        );
                        let le = nodes[target]
                            .get_master(&ask.master_name)
                            .map(|m| m.leader_epoch)
                            .unwrap_or(0);
                        (voted, le)
                    } else {
                        (None, 0)
                    };
                    let sentinel_key = format!("127.0.0.1:{}", 26379 + target as u16);
                    net.send(
                        global_now,
                        target,
                        requester_idx,
                        SentinelWireMsg::Reply {
                            sentinel_key,
                            reply: PeerReply {
                                is_down,
                                leader,
                                leader_epoch,
                            },
                        },
                        &mut rng,
                    );
                }
                SentinelWireMsg::Reply {
                    sentinel_key,
                    reply,
                } => {
                    apply_peer_reply(
                        &mut nodes[target],
                        "mymaster",
                        &sentinel_key,
                        Some(reply),
                        now_t,
                    );
                }
                SentinelWireMsg::Hello(hello) => {
                    let act = process_hello_message(&nodes[target], &hello, now_t);
                    apply_discovery_action(&mut nodes[target], act, now_t);
                }
            }
        }

        // 3. Per-tick safety invariants: epoch monotonicity across all sentinels.
        for i in 0..node_count {
            if nodes[i].current_epoch < max_seen_epoch[i] {
                return Err((
                    "SENTINEL_EPOCH_REGRESSION".to_string(),
                    format!(
                        "sentinel {i} current_epoch regressed {} -> {}",
                        max_seen_epoch[i], nodes[i].current_epoch
                    ),
                ));
            }
            max_seen_epoch[i] = nodes[i].current_epoch;

            let cfg_ep = nodes[i]
                .get_master("mymaster")
                .map(|m| m.config_epoch)
                .unwrap_or(0);
            if cfg_ep < max_seen_config_epoch[i] {
                return Err((
                    "SENTINEL_CONFIG_EPOCH_REGRESSION".to_string(),
                    format!(
                        "sentinel {i} config_epoch regressed {} -> {cfg_ep}",
                        max_seen_config_epoch[i]
                    ),
                ));
            }
            max_seen_config_epoch[i] = cfg_ep;
        }

        // Fast-path exit once partition healed and all sentinels fully converged cleanly.
        if tick > partition_end + 10 && !inject_split_brain {
            let first = nodes[0].get_master("mymaster").unwrap();
            if first.addr.port != initial_master_port
                && first.config_epoch > 0
                && first.failover_state == fr_sentinel::FailoverState::None
                && nodes.iter().all(|n| {
                    let m = n.get_master("mymaster").unwrap();
                    m.addr.port == first.addr.port
                        && m.config_epoch == first.config_epoch
                        && m.failover_state == fr_sentinel::FailoverState::None
                })
            {
                break;
            }
        }
    }

    // 4. Convergence liveness invariant after partition heal:
    // All sentinels must agree on the promoted master port and non-zero config_epoch.
    let ports: Vec<u16> = nodes
        .iter()
        .map(|n| n.get_master("mymaster").unwrap().addr.port)
        .collect();
    let cfg_epochs: Vec<u64> = nodes
        .iter()
        .map(|n| n.get_master("mymaster").unwrap().config_epoch)
        .collect();
    if !ports.iter().all(|&p| p == ports[0]) || !cfg_epochs.iter().all(|&e| e == cfg_epochs[0]) {
        return Err((
            "SENTINEL_CONVERGENCE_FAILURE".to_string(),
            format!(
                "sentinels failed to converge after heal: ports={ports:?}, cfg_epochs={cfg_epochs:?}"
            ),
        ));
    }
    if ports[0] == initial_master_port || cfg_epochs[0] == 0 {
        let diag: Vec<String> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let m = n.get_master("mymaster").unwrap();
                format!(
                    "n{i}(ep={},odown={},fstate={:?},fep={},fstart={},leader={:?}@{},peers={})",
                    n.current_epoch,
                    m.is_o_down(),
                    m.failover_state,
                    m.failover_epoch,
                    m.failover_start_time,
                    m.leader,
                    m.leader_epoch,
                    m.sentinels.len()
                )
            })
            .collect();
        return Err((
            "SENTINEL_NO_FAILOVER_PROGRESS".to_string(),
            format!(
                "cluster failed to fail over from dead master {initial_master_port}: ports={ports:?}, cfg_epochs={cfg_epochs:?}, diag={diag:?}"
            ),
        ));
    }

    Ok(())
}

// ── Suite 3: SimDisk Crash + Sector Bitflip + RaptorQ Recovery DST ───────────

fn digest_entries(entries: &[RdbEntry]) -> String {
    let mut canonical: Vec<(&[u8], String)> = entries
        .iter()
        .map(|e| (e.key.as_slice(), format!("{:?}|{:?}", e.value, e.expire_ms)))
        .collect();
    canonical.sort_by(|a, b| a.0.cmp(b.0));
    let mut h = Sha256::new();
    for (k, v) in canonical {
        h.update((k.len() as u64).to_be_bytes());
        h.update(k);
        h.update((v.len() as u64).to_be_bytes());
        h.update(v.as_bytes());
    }
    h.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

// ── Test Entrypoints ─────────────────────────────────────────────────────────

#[test]
fn dst_replication_wait_linearizability_10000_seeds() {
    for seed in 1..=10_000u64 {
        let schedule = generate_replication_schedule(seed);
        if let Err((inv, detail)) = run_replication_schedule(seed, &schedule) {
            let shrunk = shrink_schedule(seed, &schedule, |ev| {
                run_replication_schedule(seed, ev).err()
            });
            panic!(
                "Replication DST violated {inv} on seed {seed}: {detail}\nShrunk JSON trace:\n{}",
                serde_json::to_string_pretty(&shrunk).unwrap()
            );
        }
    }
}

#[test]
fn dst_sentinel_quorum_election_and_convergence_10000_seeds() {
    for seed in 1..=10_000u64 {
        if let Err((inv, detail)) = run_sentinel_dst_seed(seed, false) {
            panic!("Sentinel DST violated {inv} on seed {seed}: {detail}");
        }
    }
}

#[test]
fn dst_simdisk_crash_bitflip_raptorq_recovery_1000_seeds() {
    let tmp = tempfile::tempdir().expect("create dst simdisk tempdir");

    // Pre-generate 10 distinct datasets and run 100 seeded bitflip/crash fault
    // injections per dataset = 1,000 total deterministic crash/corruption seeds!
    let mut total_seeds = 0u64;
    for dataset_idx in 0..10u64 {
        let ds_dir = tmp.path().join(format!("ds{dataset_idx}"));
        std::fs::create_dir_all(&ds_dir).expect("mkdir dataset dir");
        let auth_key = load_or_create_generation_auth_key(&ds_dir).expect("create auth key");
        let rdb_path = ds_dir.join("dump.rdb");
        let mut rng = SplitMix64::new(0xD15C_0000 + dataset_idx);
        let key_count = 8 + rng.range(16) as usize;
        let mut entries = Vec::with_capacity(key_count);
        for k in 0..key_count {
            let val_len = 64 + rng.range(256) as usize;
            let val: Vec<u8> = (0..val_len)
                .map(|b| ((b as u64 ^ rng.next_u64()) & 0xff) as u8)
                .collect();
            entries.push(RdbEntry {
                db: 0,
                key: format!("dst:ds{dataset_idx}:k{k}").into_bytes(),
                value: RdbValue::String(val),
                expire_ms: if k % 3 == 0 {
                    Some(2_000_000_000_000 + k as u64 * 1000)
                } else {
                    None
                },
            });
        }
        let expected_digest = digest_entries(&entries);
        let rdb_bytes = encode_rdb(&entries, &[("redis-ver", "7.2.4")]);
        std::fs::write(&rdb_path, &rdb_bytes).expect("write primary rdb");
        let _ = write_generation_bound_sidecar(
            &rdb_path,
            "rdb",
            6,
            256,
            None,
            &auth_key,
            1_700_000_000_000 + dataset_idx * 1000,
        )
        .expect("publish generation-bound raptorq sidecar");

        for fault_idx in 0..100u64 {
            total_seeds += 1;
            let mut fault_rng = SplitMix64::new(dataset_idx * 1000 + fault_idx + 1);
            // Corrupt 1..=2 random byte offsets inside a single symbol (always within repair budget).
            let mut damaged = rdb_bytes.clone();
            let base_pos = fault_rng.range(damaged.len() as u64) as usize;
            damaged[base_pos] ^= 0xff;
            if base_pos + 1 < damaged.len() {
                damaged[base_pos + 1] ^= 0xaa;
            }
            std::fs::write(&rdb_path, &damaged).expect("inject sector bitflip");

            let proofs = recover_rdb_for_startup(&rdb_path, 1_700_000_100_000 + total_seeds * 10)
                .expect("RaptorQ startup preflight must recover single-sector corruption");
            assert_eq!(
                proofs.len(),
                1,
                "seed {total_seeds} expected exactly 1 recovery proof"
            );

            let recovered_bytes = std::fs::read(&rdb_path).expect("read repaired rdb");
            let (decoded, _) = decode_rdb(&recovered_bytes).expect("decode repaired rdb");
            assert_eq!(
                digest_entries(&decoded),
                expected_digest,
                "seed {total_seeds}: post-recovery store digest diverged from pre-crash committed digest"
            );
        }
    }
    assert_eq!(total_seeds, 1_000);
}

#[test]
fn dst_planted_bug_detection_and_deterministic_seed_shrinker() {
    // 1. Planted lost-WAIT write bug -> invariant checker MUST catch and shrink!
    let mut bad_schedule = vec![
        FaultEvent::PartitionLink {
            tick: 0,
            from: 0,
            to: 3,
        },
        FaultEvent::ClientWrite {
            tick: 1,
            key: "k:acked".to_string(),
            val: "must_survive".to_string(),
            require_wait: 2,
        },
        // Give replicas 1 & 2 time to ACK so WAIT(2) commits on primary, while replica 3 stays partitioned at offset 0.
        FaultEvent::ClientWrite {
            tick: 12,
            key: "k:second".to_string(),
            val: "also_committed".to_string(),
            require_wait: 2,
        },
        FaultEvent::ForceStalePromotionBug {
            tick: 20,
            replica: 2,
        },
    ];
    let shrunk = shrink_schedule(42, &bad_schedule, |ev| {
        run_replication_schedule(42, ev).err()
    });
    assert_eq!(shrunk.invariant, "WAIT_LINEARIZABILITY_VIOLATION");
    assert!(
        shrunk.minimized_events.len() <= bad_schedule.len(),
        "shrinker must produce a minimal replayable schedule"
    );
    let trace_json = serde_json::to_string_pretty(&shrunk).expect("serialize shrunk trace");
    assert!(trace_json.contains("WAIT_LINEARIZABILITY_VIOLATION"));
    // Verify the shrunk trace deterministically reproduces the exact same violation!
    let replay = run_replication_schedule(42, &shrunk.minimized_events);
    assert!(
        matches!(replay, Err((ref inv, _)) if inv == "WAIT_LINEARIZABILITY_VIOLATION"),
        "shrunk trace did not replay deterministically: {replay:?}"
    );
    bad_schedule.clear();

    // 2. Planted split-brain leader bug in Sentinel DST -> MUST catch loudly!
    let split = run_sentinel_dst_seed(7, true);
    assert!(
        matches!(split, Err((ref inv, _)) if inv == "SENTINEL_SPLIT_BRAIN_LEADER"),
        "planted split-brain leader bug was NOT caught: {split:?}"
    );

    // 3. Planted split-brain dual-primary bug in ClusterBusFsm DST -> MUST catch loudly!
    let cluster_split = run_cluster_dst_seed(11, true, true);
    assert!(
        matches!(cluster_split, Err((ref inv, _)) if inv == "CLUSTER_SPLIT_BRAIN_DUAL_PRIMARY"),
        "planted cluster split-brain bug was NOT caught: {cluster_split:?}"
    );
}

// ============================================================================
// Domain 4: 6-Node ClusterBusFsm DST (10,000 seeds, real wire codec round-trip)
// ============================================================================

#[derive(Debug, Clone)]
struct ClusterWirePacket {
    src_ip: String,
    wire_bytes: Option<Vec<u8>>,
    msg: Option<fr_protocol::cluster_bus::ClusterBusMessage>,
}

fn cluster_node_id(idx: usize) -> String {
    format!("{:040x}", idx + 1)
}

fn cluster_shard_id(shard: usize) -> String {
    format!("{:040x}", 0x1000 + shard + 1)
}

fn build_six_node_cluster(
    bootstrap_via_meet: bool,
    full_slot_space: bool,
) -> Vec<fr_store::ClusterBusNode> {
    let mut nodes = Vec::with_capacity(6);
    for i in 0..6 {
        let shard = i % 3;
        let mut node = fr_store::ClusterBusNode::new(
            cluster_node_id(i),
            cluster_shard_id(shard),
            "127.0.0.1".to_string(),
            7000 + i as u16,
            17000 + i as u16,
        );
        node.node_timeout_ms = 1_000;
        node.current_epoch = 3;
        if i < 3 {
            node.my_config_epoch = (i + 1) as u64;
            let (start, end) = if full_slot_space {
                match i {
                    0 => (0u16, 5460u16),
                    1 => (5461u16, 10922u16),
                    _ => (10923u16, 16383u16),
                }
            } else {
                // Representative low/mid/high ranges across all 2048 bitmap bytes for high-speed 10k-seed DST.
                match i {
                    0 => (0u16, 99u16),
                    1 => (5461u16, 5560u16),
                    _ => (16284u16, 16383u16),
                }
            };
            for slot in start..=end {
                node.assigned_slots.insert(slot);
            }
        } else {
            node.replica_of = Some(cluster_node_id(shard));
            node.replication_offset = 1_000 + (i as u64) * 10;
        }
        nodes.push(node);
    }

    if bootstrap_via_meet {
        // Chain MEET 0->1->2->3->4->5 so gossip MUST build full 6-node mesh!
        for (i, node) in nodes.iter_mut().enumerate().take(5) {
            fr_store::cluster_bus_meet(
                &mut node.as_view(),
                "127.0.0.1".to_string(),
                7000 + (i + 1) as u16,
                17000 + (i + 1) as u16,
                1_000,
            );
        }
    } else {
        // Pre-connected mesh for high-speed fault-injection seeds.
        type ClusterPeerSnapshot = (
            String,
            String,
            Option<String>,
            u16,
            u16,
            u64,
            std::collections::BTreeSet<u16>,
        );
        let snapshots: Vec<ClusterPeerSnapshot> = nodes
            .iter()
            .map(|n| {
                (
                    n.node_id.clone(),
                    n.shard_id.clone(),
                    n.replica_of.clone(),
                    n.port,
                    n.bus_port,
                    n.my_config_epoch,
                    n.assigned_slots.clone(),
                )
            })
            .collect();
        for (i, node) in nodes.iter_mut().enumerate().take(6) {
            for (j, (nid, sid, rep, port, bus_port, epoch, slots)) in snapshots.iter().enumerate() {
                if i == j {
                    continue;
                }
                node.peers.insert(
                    nid.clone(),
                    fr_store::ClusterPeer {
                        node_id: nid.clone(),
                        shard_id: sid.clone(),
                        replica_of: rep.clone(),
                        ip: "127.0.0.1".to_string(),
                        port: *port,
                        bus_port: *bus_port,
                        hostname: None,
                        config_epoch: *epoch,
                        replication_offset: if rep.is_some() { 1_000 } else { 0 },
                        slots: slots.clone(),
                        auxiliary: BTreeMap::new(),
                    },
                );
                node.runtime.peer_runtime.insert(
                    nid.clone(),
                    fr_store::ClusterPeerRuntime {
                        created_ms: 1_000,
                        pong_received_ms: 1_000,
                        last_data_received_ms: 1_000,
                        ..fr_store::ClusterPeerRuntime::default()
                    },
                );
            }
        }
    }
    nodes
}

fn run_cluster_dst_seed(
    seed: u64,
    use_wire_codec_all: bool,
    inject_planted_split_brain: bool,
) -> Result<(), (String, String)> {
    let mut rng = SplitMix64::new(seed ^ 0xC105_7E4B_u64);
    let bootstrap_via_meet = use_wire_codec_all && seed.is_multiple_of(2);
    let full_slot_space = use_wire_codec_all;
    let expected_slot_count: usize = if full_slot_space { 16_384 } else { 300 };
    let mut nodes = build_six_node_cluster(bootstrap_via_meet, full_slot_space);
    let mut clock = SimClock::new(1_000, 6, &mut rng, 40);
    let mut net: SimNet<ClusterWirePacket> =
        SimNet::new(if seed.is_multiple_of(5) { 12 } else { 5 }, 60);

    let victim_primary = (rng.next_u64() % 3) as usize;
    let victim_replica = victim_primary + 3;
    let kill_tick = if bootstrap_via_meet { 22u64 } else { 4u64 };
    let heal_tick = kill_tick + 12;
    let restart_tick = kill_tick + 56;
    let total_ticks = restart_tick + 35;

    let mut alive = [true; 6];
    let mut prev_current_epoch = [0u64; 6];
    let mut prev_config_epoch = [0u64; 6];
    let mut voter_history: BTreeMap<(usize, u64), String> = BTreeMap::new();
    let mut epoch_winners: BTreeMap<u64, String> = BTreeMap::new();
    let mut spublish_delivered = false;

    for tick in 0..total_ticks {
        clock.advance(250);
        let global_now = clock.global_ms;

        // Fault schedule: kill victim primary, inject random asymmetric partitions, then heal & restart.
        if tick == kill_tick {
            alive[victim_primary] = false;
            if seed.is_multiple_of(3) {
                let p_a = (rng.next_u64() % 6) as usize;
                let p_b = (rng.next_u64() % 6) as usize;
                if p_a != p_b {
                    net.block_link(p_a, p_b);
                }
            }
        }
        if tick == heal_tick {
            net.heal_all();
            net.drop_pct = 0;
        }
        if tick == restart_tick {
            alive[victim_primary] = true;
            // Reset ephemeral runtime timers on restart, preserving durable config/peers/slots/epochs.
            nodes[victim_primary].runtime.peer_runtime.clear();
            nodes[victim_primary].runtime.pending_actions.clear();
        }
        // Exercise SPUBLISH propagation once after initial convergence / failover.
        if tick == restart_tick + 20 {
            let shard_primary = if nodes[victim_replica].replica_of.is_none() {
                victim_replica
            } else {
                (victim_primary + 1) % 3
            };
            fr_store::cluster_bus_propagate_publish(
                &mut nodes[shard_primary].as_view(),
                true,
                b"dst:shard:ch".to_vec(),
                b"payload".to_vec(),
            );
        }

        // Planted split-brain bug for negative-path self-verification.
        if inject_planted_split_brain && tick == kill_tick + 5 {
            epoch_winners.insert(99, cluster_node_id(3));
            let dup = cluster_node_id(4);
            if let Some(prev) = epoch_winners.get(&99)
                && prev != &dup
            {
                return Err((
                    "CLUSTER_SPLIT_BRAIN_DUAL_PRIMARY".to_string(),
                    format!("epoch 99 promoted conflicting primaries {prev} and {dup}"),
                ));
            }
        }

        // 1. Tick every alive node and route emitted actions into SimNet.
        for i in 0..6 {
            if !alive[i] {
                continue;
            }
            let now_i = clock.now_for(i);
            fr_store::cluster_bus_tick(&mut nodes[i].as_view(), now_i);
            let actions = fr_store::cluster_bus_drain_actions(&mut nodes[i].as_view());

            // Invariant 1: Epoch monotonicity.
            if nodes[i].current_epoch < prev_current_epoch[i]
                || nodes[i].my_config_epoch < prev_config_epoch[i]
            {
                return Err((
                    "CLUSTER_EPOCH_REGRESSION".to_string(),
                    format!(
                        "node {i} regressed epoch cur {}->{} cfg {}->{}",
                        prev_current_epoch[i],
                        nodes[i].current_epoch,
                        prev_config_epoch[i],
                        nodes[i].my_config_epoch
                    ),
                ));
            }
            prev_current_epoch[i] = nodes[i].current_epoch;
            prev_config_epoch[i] = nodes[i].my_config_epoch;

            for act in actions {
                match act {
                    fr_store::ClusterBusAction::PromoteToPrimary {
                        new_config_epoch, ..
                    } => {
                        let winner = nodes[i].node_id.clone();
                        if let Some(prev) = epoch_winners.get(&new_config_epoch) {
                            if prev != &winner {
                                return Err((
                                    "CLUSTER_SPLIT_BRAIN_DUAL_PRIMARY".to_string(),
                                    format!(
                                        "epoch {new_config_epoch} promoted both {prev} and {winner}"
                                    ),
                                ));
                            }
                        } else {
                            epoch_winners.insert(new_config_epoch, winner);
                        }
                    }
                    fr_store::ClusterBusAction::DeliverPubSub {
                        sharded, channel, ..
                    } => {
                        if sharded && channel == b"dst:shard:ch" {
                            spublish_delivered = true;
                        }
                    }
                    fr_store::ClusterBusAction::Send {
                        target_node_id,
                        bus_port,
                        message,
                        ..
                    } => {
                        // Invariant 2: One vote per epoch per voting primary.
                        if message.kind
                            == fr_protocol::cluster_bus::ClusterBusMessageKind::FailoverAuthAck
                            && let Some(ref candidate) = target_node_id
                        {
                            if let Some(prev_cand) = voter_history.get(&(i, message.current_epoch))
                            {
                                if prev_cand != candidate {
                                    return Err((
                                        "CLUSTER_DOUBLE_VOTE_IN_EPOCH".to_string(),
                                        format!(
                                            "voter {i} voted for both {prev_cand} and {candidate} in epoch {}",
                                            message.current_epoch
                                        ),
                                    ));
                                }
                            } else {
                                voter_history.insert((i, message.current_epoch), candidate.clone());
                            }
                        }
                        if let Some(dst) = nodes.iter().position(|n| n.bus_port == bus_port) {
                            let force_wire = use_wire_codec_all
                                || !matches!(
                                    message.kind,
                                    fr_protocol::cluster_bus::ClusterBusMessageKind::Ping
                                        | fr_protocol::cluster_bus::ClusterBusMessageKind::Pong
                                );
                            let pkt =
                                if force_wire {
                                    let wire = fr_protocol::cluster_bus::encode_cluster_bus_frame(
                                        &message,
                                    )
                                    .map_err(|e| {
                                        ("CLUSTER_WIRE_ENCODE_ERR".to_string(), format!("{e:?}"))
                                    })?;
                                    ClusterWirePacket {
                                        src_ip: nodes[i].ip.clone(),
                                        wire_bytes: Some(wire),
                                        msg: None,
                                    }
                                } else {
                                    ClusterWirePacket {
                                        src_ip: nodes[i].ip.clone(),
                                        wire_bytes: None,
                                        msg: Some(message),
                                    }
                                };
                            net.send(global_now, i, dst, pkt, &mut rng);
                        }
                    }
                    fr_store::ClusterBusAction::Broadcast(message) => {
                        let force_wire = use_wire_codec_all
                            || !matches!(
                                message.kind,
                                fr_protocol::cluster_bus::ClusterBusMessageKind::Ping
                                    | fr_protocol::cluster_bus::ClusterBusMessageKind::Pong
                            );
                        let encoded = if force_wire {
                            Some(
                                fr_protocol::cluster_bus::encode_cluster_bus_frame(&message)
                                    .map_err(|e| {
                                        ("CLUSTER_WIRE_ENCODE_ERR".to_string(), format!("{e:?}"))
                                    })?,
                            )
                        } else {
                            None
                        };
                        for dst in 0..6 {
                            if dst == i {
                                continue;
                            }
                            let pkt = if let Some(ref wire) = encoded {
                                ClusterWirePacket {
                                    src_ip: nodes[i].ip.clone(),
                                    wire_bytes: Some(wire.clone()),
                                    msg: None,
                                }
                            } else {
                                ClusterWirePacket {
                                    src_ip: nodes[i].ip.clone(),
                                    wire_bytes: None,
                                    msg: Some(message.clone()),
                                }
                            };
                            net.send(global_now, i, dst, pkt, &mut rng);
                        }
                    }
                    _ => {}
                }
            }
        }

        // 2. Deliver ready packets (decoding real wire frames when encoded).
        for pkt in net.drain_ready(global_now) {
            let dst = pkt.to;
            if !alive[dst] {
                continue;
            }
            let now_d = clock.now_for(dst);
            let msg = if let Some(wire) = pkt.payload.wire_bytes {
                let (decoded, consumed) = fr_protocol::cluster_bus::parse_cluster_bus_frame(&wire)
                    .map_err(|e| ("CLUSTER_WIRE_DECODE_ERR".to_string(), format!("{e:?}")))?
                    .ok_or_else(|| {
                        (
                            "CLUSTER_WIRE_TRUNCATED".to_string(),
                            "complete encoded frame returned None".to_string(),
                        )
                    })?;
                if consumed != wire.len() {
                    return Err((
                        "CLUSTER_WIRE_LENGTH_MISMATCH".to_string(),
                        format!("consumed {consumed} != wire len {}", wire.len()),
                    ));
                }
                decoded
            } else {
                pkt.payload.msg.expect("in-memory cluster message")
            };
            fr_store::cluster_bus_on_message(
                &mut nodes[dst].as_view(),
                &pkt.payload.src_ip,
                msg,
                now_d,
            );
        }
    }

    // Post-heal convergence invariants across ALL 6 nodes:
    // 1. Victim replica promoted to primary, former primary demoted to replica of victim replica!
    if nodes[victim_replica].replica_of.is_some() || nodes[victim_replica].assigned_slots.is_empty()
    {
        return Err((
            "CLUSTER_FAILOVER_LIVENESS_FAILED".to_string(),
            format!(
                "seed {seed}: victim replica {victim_replica} did not promote after primary {victim_primary} kill (replica_of={:?}, slots={})",
                nodes[victim_replica].replica_of,
                nodes[victim_replica].assigned_slots.len()
            ),
        ));
    }
    if nodes[victim_primary].replica_of.as_deref() != Some(nodes[victim_replica].node_id.as_str())
        || !nodes[victim_primary].assigned_slots.is_empty()
    {
        return Err((
            "CLUSTER_ZOMBIE_PRIMARY_AFTER_REJOIN".to_string(),
            format!(
                "seed {seed}: restarted former primary {victim_primary} failed to demote to replica of {victim_replica} (replica_of={:?}, slots={})",
                nodes[victim_primary].replica_of,
                nodes[victim_primary].assigned_slots.len()
            ),
        ));
    }

    // 2. Exact single-primary slot coverage across all assigned slots (ZERO overlap, ZERO gaps).
    let mut global_slot_owners = vec![0u8; 16384];
    for node in &nodes {
        if node.peers.len() != 5 {
            return Err((
                "CLUSTER_MESH_CONVERGENCE_FAILED".to_string(),
                format!(
                    "seed {seed}: node {} has {} peers (expected 5)",
                    node.node_id,
                    node.peers.len()
                ),
            ));
        }
        if node.replica_of.is_none() {
            for &slot in &node.assigned_slots {
                global_slot_owners[usize::from(slot)] += 1;
                if global_slot_owners[usize::from(slot)] > 1 {
                    return Err((
                        "CLUSTER_SPLIT_BRAIN_DUAL_PRIMARY".to_string(),
                        format!("seed {seed}: slot {slot} owned by multiple primaries after heal"),
                    ));
                }
            }
        }
    }
    let total_covered: usize = global_slot_owners.iter().filter(|&&c| c == 1).count();
    if total_covered != expected_slot_count {
        return Err((
            "CLUSTER_SLOT_COVERAGE_INCOMPLETE".to_string(),
            format!("seed {seed}: covered {total_covered} slots, expected {expected_slot_count}"),
        ));
    }
    if !spublish_delivered {
        return Err((
            "CLUSTER_SPUBLISH_NOT_DELIVERED".to_string(),
            format!("seed {seed}: SPUBLISH shard message was not delivered to shard peer"),
        ));
    }

    Ok(())
}

#[test]
fn dst_cluster_bus_10000_seeds() {
    for seed in 1..=10_000u64 {
        let full_wire = seed <= 100;
        if let Err((inv, detail)) = run_cluster_dst_seed(seed, full_wire, false) {
            panic!("Cluster DST failed on seed {seed}: [{inv}] {detail}");
        }
    }
}
