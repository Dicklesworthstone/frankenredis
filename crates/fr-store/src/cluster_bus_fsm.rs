//! Pure, deterministic Redis 7.2.4 Cluster Bus state machine (`#![forbid(unsafe_code)]`).
//!
//! Zero sockets, zero threads, zero wall-clock calls: driven strictly by explicit
//! `now_ms: u64` ticks and decoded `fr_protocol::cluster_bus::ClusterBusMessage`
//! frames, returning explicit `ClusterBusAction` outputs for either the live
//! single-threaded `mio` loop in `fr-server` or the FoundationDB-style
//! Deterministic Simulation Testing (DST) harness in `fr-conformance`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use fr_protocol::cluster_bus::{
    CLUSTER_SLOT_BITMAP_LEN, CLUSTER_SLOT_COUNT, ClusterBusExtensions, ClusterBusForgottenNode,
    ClusterBusGossip, ClusterBusMessage, ClusterBusMessageKind, ClusterBusPublish,
    ClusterBusUpdate, MESSAGE_FORCEACK, MESSAGE_PAUSED, NODE_FAIL, NODE_MYSELF, NODE_NOFAILOVER,
    NODE_PFAIL, NODE_PRIMARY, NODE_REPLICA,
};

use crate::ClusterPeer;

/// Default blacklist lifetime for `CLUSTER FORGET <node-id>` (60 seconds, upstream Redis).
pub const CLUSTER_FORGET_BAN_MS: u64 = 60_000;
/// Maximum number of gossip entries attached to a single PING/PONG/MEET packet.
const MAX_GOSSIP_PER_PACKET: usize = 3;
/// Manual failover client-pause window on the primary (matches upstream 5s default).
const MANUAL_FAILOVER_PAUSE_MS: u64 = 5_000;
const REPLICA_MIGRATION_DELAY_MS: u64 = 5_000;

/// Mode requested by `CLUSTER FAILOVER [FORCE|TAKEOVER]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterFailoverMode {
    Normal,
    Force,
    Takeover,
}

/// Snapshot of an active cluster-bus TCP link for `CLUSTER LINKS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterLinkSnapshot {
    pub direction: &'static str,
    pub node_id: String,
    pub create_time_ms: u64,
    pub events: String,
    pub send_buffer_allocated: usize,
    pub send_buffer_used: usize,
}

/// Per-peer runtime health, gossip timestamps, and failure reports (non-durable).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterPeerRuntime {
    pub ping_sent_ms: u64,
    pub pong_received_ms: u64,
    pub last_data_received_ms: u64,
    pub created_ms: u64,
    pub pfail: bool,
    pub fail: bool,
    /// Redis MIGRATE_TO for a newly slotted primary in a replicated cluster.
    pub migration_target: bool,
    /// Local observation only. A restart must observe the full delay again.
    pub orphaned_since_ms: Option<u64>,
    /// Last granted failover vote about this primary, across election epochs.
    pub last_failover_vote_ms: Option<u64>,
    /// `reporter_node_id -> reported_at_ms`
    pub fail_reports: BTreeMap<String, u64>,
}

/// Pending outbound handshake initiated by `CLUSTER MEET` or gossip discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingClusterMeet {
    pub ip: String,
    pub port: u16,
    pub bus_port: u16,
    pub last_sent_ms: u64,
    pub created_ms: u64,
}

/// Live message counters surfaced in `CLUSTER INFO`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterBusStats {
    pub sent_ping: u64,
    pub sent_pong: u64,
    pub sent_meet: u64,
    pub sent_fail: u64,
    pub sent_publish: u64,
    pub sent_failover_auth_req: u64,
    pub sent_failover_auth_ack: u64,
    pub sent_update: u64,
    pub sent_mfstart: u64,
    pub sent_publishshard: u64,
    pub recv_ping: u64,
    pub recv_pong: u64,
    pub recv_meet: u64,
    pub recv_fail: u64,
    pub recv_publish: u64,
    pub recv_failover_auth_req: u64,
    pub recv_failover_auth_ack: u64,
    pub recv_update: u64,
    pub recv_mfstart: u64,
    pub recv_publishshard: u64,
}

impl ClusterBusStats {
    #[must_use]
    pub const fn total_sent(&self) -> u64 {
        self.sent_ping
            + self.sent_pong
            + self.sent_meet
            + self.sent_fail
            + self.sent_publish
            + self.sent_failover_auth_req
            + self.sent_failover_auth_ack
            + self.sent_update
            + self.sent_mfstart
            + self.sent_publishshard
    }

    #[must_use]
    pub const fn total_received(&self) -> u64 {
        self.recv_ping
            + self.recv_pong
            + self.recv_meet
            + self.recv_fail
            + self.recv_publish
            + self.recv_failover_auth_req
            + self.recv_failover_auth_ack
            + self.recv_update
            + self.recv_mfstart
            + self.recv_publishshard
    }

    pub fn record_sent(&mut self, kind: ClusterBusMessageKind) {
        match kind {
            ClusterBusMessageKind::Ping => self.sent_ping += 1,
            ClusterBusMessageKind::Pong => self.sent_pong += 1,
            ClusterBusMessageKind::Meet => self.sent_meet += 1,
            ClusterBusMessageKind::Fail => self.sent_fail += 1,
            ClusterBusMessageKind::Publish => self.sent_publish += 1,
            ClusterBusMessageKind::FailoverAuthRequest => self.sent_failover_auth_req += 1,
            ClusterBusMessageKind::FailoverAuthAck => self.sent_failover_auth_ack += 1,
            ClusterBusMessageKind::Update => self.sent_update += 1,
            ClusterBusMessageKind::MfStart => self.sent_mfstart += 1,
            ClusterBusMessageKind::PublishShard => self.sent_publishshard += 1,
        }
    }

    pub fn record_received(&mut self, kind: ClusterBusMessageKind) {
        match kind {
            ClusterBusMessageKind::Ping => self.recv_ping += 1,
            ClusterBusMessageKind::Pong => self.recv_pong += 1,
            ClusterBusMessageKind::Meet => self.recv_meet += 1,
            ClusterBusMessageKind::Fail => self.recv_fail += 1,
            ClusterBusMessageKind::Publish => self.recv_publish += 1,
            ClusterBusMessageKind::FailoverAuthRequest => self.recv_failover_auth_req += 1,
            ClusterBusMessageKind::FailoverAuthAck => self.recv_failover_auth_ack += 1,
            ClusterBusMessageKind::Update => self.recv_update += 1,
            ClusterBusMessageKind::MfStart => self.recv_mfstart += 1,
            ClusterBusMessageKind::PublishShard => self.recv_publishshard += 1,
        }
    }
}

/// Active failover election state on a replica.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailoverElectionState {
    pub active: bool,
    pub epoch: u64,
    pub started_ms: u64,
    pub next_retry_ms: u64,
    pub force_ack: bool,
    pub votes: BTreeSet<String>,
    pub manual_waiting_pause: bool,
    pub manual_target_offset: Option<u64>,
    pub manual_deadline_ms: u64,
}

/// Side-effect actions emitted by `ClusterBusFsm` for the host transport/runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterBusAction {
    /// Send a wire message to a specific peer endpoint `(ip, bus_port)`.
    Send {
        target_node_id: Option<String>,
        ip: String,
        bus_port: u16,
        message: ClusterBusMessage,
    },
    /// Broadcast a wire message to every known peer with a valid bus endpoint.
    Broadcast(ClusterBusMessage),
    /// Deliver a cluster-bus PUBLISH or SPUBLISH locally.
    DeliverPubSub {
        sharded: bool,
        channel: Vec<u8>,
        message: Vec<u8>,
    },
    /// Local replica won failover and promoted to primary.
    PromoteToPrimary {
        old_primary_id: String,
        new_config_epoch: u64,
    },
    /// Follow a different primary after a slot takeover or replica migration.
    ReplicatePrimary {
        primary_id: String,
        ip: String,
        port: u16,
    },
    /// Master received `MFSTART` and paused client writes until `until_ms`.
    PauseWritesForManualFailover { replica_id: String, until_ms: u64 },
    /// Persist updated `nodes.conf`.
    SaveConfig,
}

/// Ephemeral cluster-bus runtime state embedded directly inside `Store` (and
/// standalone `ClusterBusNode` for DST).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterBusRuntimeState {
    pub peer_runtime: BTreeMap<String, ClusterPeerRuntime>,
    /// Fast-path cache of `(last_reconciled_bitmap, config_epoch)` per primary peer
    /// so steady-state PING/PONG heartbeats skip O(slots) BTreeSet reconstruction.
    pub peer_slot_bitmaps: BTreeMap<String, ([u8; CLUSTER_SLOT_BITMAP_LEN], u64)>,
    /// `node_id -> ban_expires_at_ms` (`CLUSTER FORGET` 60s blacklist).
    pub forgotten_nodes: BTreeMap<String, u64>,
    pub pending_meets: Vec<PendingClusterMeet>,
    pub last_vote_epoch: u64,
    pub last_vote_time_ms: u64,
    /// Per-primary vote cooldown when our own replica requests manual failover.
    pub local_primary_vote_time_ms: Option<u64>,
    /// Last observation of a minority among configured voting primaries.
    /// Kept for replicas too, since a subsequent promotion inherits this risk.
    pub last_minority_time_ms: Option<u64>,
    /// Primary admission remains closed briefly after quorum is restored.
    pub rejoin_fenced: bool,
    pub election: FailoverElectionState,
    pub paused_for_mf_until_ms: u64,
    pub gossip_cursor: usize,
    pub stats: ClusterBusStats,
    pub links: Vec<ClusterLinkSnapshot>,
    pub pending_actions: Vec<ClusterBusAction>,
}

impl ClusterBusRuntimeState {
    pub fn reset(&mut self) {
        // Redis's clusterUpdateState clocks survive CLUSTER RESET. Clearing
        // topology must not erase a recent partition's admission fence.
        *self = Self {
            // RESET forgets remote nodes, but Redis retains myself->voted_time.
            local_primary_vote_time_ms: self.local_primary_vote_time_ms,
            last_minority_time_ms: self.last_minority_time_ms,
            rejoin_fenced: self.rejoin_fenced,
            ..Self::default()
        };
    }

    #[must_use]
    pub fn is_forgotten(&self, node_id: &str, now_ms: u64) -> bool {
        self.forgotten_nodes
            .get(node_id)
            .is_some_and(|&exp| exp > now_ms)
    }

    pub fn forget_node(&mut self, node_id: &str, now_ms: u64) {
        self.forgotten_nodes.insert(
            node_id.to_string(),
            now_ms.saturating_add(CLUSTER_FORGET_BAN_MS),
        );
        self.peer_runtime.remove(node_id);
        self.peer_slot_bitmaps.remove(node_id);
        self.election.votes.remove(node_id);
    }

    #[must_use]
    pub fn count_failure_reports(&self, node_id: &str, now_ms: u64, node_timeout_ms: u64) -> usize {
        let ttl = node_timeout_ms.saturating_mul(2).max(1);
        self.peer_runtime.get(node_id).map_or(0, |rt| {
            rt.fail_reports
                .values()
                .filter(|&&ts| now_ms.saturating_sub(ts) <= ttl)
                .count()
        })
    }

    #[must_use]
    pub fn peer_is_pfail(&self, node_id: &str) -> bool {
        self.peer_runtime
            .get(node_id)
            .is_some_and(|rt| rt.pfail && !rt.fail)
    }

    #[must_use]
    pub fn peer_is_fail(&self, node_id: &str) -> bool {
        self.peer_runtime.get(node_id).is_some_and(|rt| rt.fail)
    }

    #[must_use]
    pub fn peer_ping_pong(&self, node_id: &str) -> (u64, u64) {
        self.peer_runtime
            .get(node_id)
            .map_or((0, 0), |rt| (rt.ping_sent_ms, rt.pong_received_ms))
    }

    #[must_use]
    pub fn is_peer_connected(&self, node_id: &str) -> bool {
        self.links.iter().any(|l| l.node_id == node_id)
    }

    #[must_use]
    pub fn has_peer_runtime(&self, node_id: &str) -> bool {
        self.peer_runtime.contains_key(node_id)
    }

    #[must_use]
    pub fn slots_pfail_and_fail(&self, peers: &BTreeMap<String, ClusterPeer>) -> (usize, usize) {
        let mut pfail = 0usize;
        let mut fail = 0usize;
        for (id, peer) in peers {
            if peer.replica_of.is_some() || peer.slots.is_empty() {
                continue;
            }
            if let Some(rt) = self.peer_runtime.get(id) {
                if rt.fail {
                    fail += peer.slots.len();
                } else if rt.pfail {
                    pfail += peer.slots.len();
                }
            }
        }
        (pfail, fail)
    }
}

/// Mutable view borrowing the exact cluster topology fields of `Store` (or a
/// standalone DST `ClusterBusNode`) so one single FSM implementation drives both.
pub struct ClusterBusView<'a> {
    pub node_id: &'a str,
    pub shard_id: &'a mut String,
    pub ip: &'a str,
    pub port: u16,
    pub bus_port: u16,
    pub hostname: Option<&'a str>,
    pub replica_of: &'a mut Option<String>,
    pub replication_offset: u64,
    pub current_epoch: &'a mut u64,
    pub my_config_epoch: &'a mut u64,
    pub assigned_slots: &'a mut BTreeSet<u16>,
    pub peers: &'a mut BTreeMap<String, ClusterPeer>,
    pub migrating_slots_to: &'a mut BTreeMap<u16, String>,
    pub importing_slots_from: &'a mut BTreeMap<u16, String>,
    pub node_timeout_ms: u64,
    pub replica_no_failover: bool,
    pub allow_replica_migration: bool,
    pub migration_barrier: u64,
    pub cluster_down: bool,
    pub runtime: &'a mut ClusterBusRuntimeState,
}

/// Standalone self-contained Cluster Bus node for unit tests & 10k-seed DST.
#[derive(Debug, Clone)]
pub struct ClusterBusNode {
    pub node_id: String,
    pub shard_id: String,
    pub ip: String,
    pub port: u16,
    pub bus_port: u16,
    pub replica_of: Option<String>,
    pub replication_offset: u64,
    pub current_epoch: u64,
    pub my_config_epoch: u64,
    pub assigned_slots: BTreeSet<u16>,
    pub peers: BTreeMap<String, ClusterPeer>,
    pub migrating_slots_to: BTreeMap<u16, String>,
    pub importing_slots_from: BTreeMap<u16, String>,
    pub node_timeout_ms: u64,
    pub replica_no_failover: bool,
    pub runtime: ClusterBusRuntimeState,
}

impl ClusterBusNode {
    #[must_use]
    pub fn new(node_id: String, shard_id: String, ip: String, port: u16, bus_port: u16) -> Self {
        Self {
            node_id,
            shard_id,
            ip,
            port,
            bus_port,
            replica_of: None,
            replication_offset: 0,
            current_epoch: 0,
            my_config_epoch: 0,
            assigned_slots: BTreeSet::new(),
            peers: BTreeMap::new(),
            migrating_slots_to: BTreeMap::new(),
            importing_slots_from: BTreeMap::new(),
            node_timeout_ms: 2_000,
            replica_no_failover: false,
            runtime: ClusterBusRuntimeState::default(),
        }
    }

    pub fn as_view(&mut self) -> ClusterBusView<'_> {
        ClusterBusView {
            node_id: &self.node_id,
            shard_id: &mut self.shard_id,
            ip: &self.ip,
            port: self.port,
            bus_port: self.bus_port,
            hostname: None,
            replica_of: &mut self.replica_of,
            replication_offset: self.replication_offset,
            current_epoch: &mut self.current_epoch,
            my_config_epoch: &mut self.my_config_epoch,
            assigned_slots: &mut self.assigned_slots,
            peers: &mut self.peers,
            migrating_slots_to: &mut self.migrating_slots_to,
            importing_slots_from: &mut self.importing_slots_from,
            node_timeout_ms: self.node_timeout_ms,
            replica_no_failover: self.replica_no_failover,
            allow_replica_migration: true,
            migration_barrier: 1,
            cluster_down: false,
            runtime: &mut self.runtime,
        }
    }
}

// ── Bitmap Helpers ───────────────────────────────────────────────────────────

#[must_use]
pub fn slots_to_bitmap(slots: &BTreeSet<u16>) -> [u8; CLUSTER_SLOT_BITMAP_LEN] {
    let mut bitmap = [0u8; CLUSTER_SLOT_BITMAP_LEN];
    for &slot in slots {
        let idx = usize::from(slot);
        if idx < CLUSTER_SLOT_COUNT {
            bitmap[idx / 8] |= 1 << (idx % 8);
        }
    }
    bitmap
}

#[must_use]
pub fn bitmap_to_slots(bitmap: &[u8; CLUSTER_SLOT_BITMAP_LEN]) -> BTreeSet<u16> {
    let mut out = BTreeSet::new();
    for (byte_idx, &byte) in bitmap.iter().enumerate() {
        if byte == 0 {
            continue;
        }
        for bit in 0..8 {
            if byte & (1 << bit) != 0 {
                let slot = (byte_idx * 8 + bit) as u16;
                out.insert(slot);
            }
        }
    }
    out
}

fn parse_ip_opt(ip: &str) -> Option<IpAddr> {
    if ip.is_empty() { None } else { ip.parse().ok() }
}

fn self_flags(view: &ClusterBusView<'_>) -> u16 {
    let mut flags = NODE_MYSELF
        | if view.replica_of.is_some() {
            NODE_REPLICA
        } else {
            NODE_PRIMARY
        };
    if view.replica_no_failover {
        flags |= NODE_NOFAILOVER;
    }
    flags
}

fn advertised_slots_bitmap(view: &ClusterBusView<'_>) -> [u8; CLUSTER_SLOT_BITMAP_LEN] {
    if let Some(primary_id) = view.replica_of.as_deref() {
        view.peers
            .get(primary_id)
            .map_or([0; CLUSTER_SLOT_BITMAP_LEN], |p| slots_to_bitmap(&p.slots))
    } else {
        slots_to_bitmap(view.assigned_slots)
    }
}

fn peer_wire_flags(peer: &ClusterPeer, rt: Option<&ClusterPeerRuntime>) -> u16 {
    let mut flags = if peer.replica_of.is_some() {
        NODE_REPLICA
    } else {
        NODE_PRIMARY
    };
    if let Some(rt) = rt {
        if rt.fail {
            flags |= NODE_FAIL;
        } else if rt.pfail {
            flags |= NODE_PFAIL;
        }
    }
    flags
}

fn build_base_message(view: &ClusterBusView<'_>, kind: ClusterBusMessageKind) -> ClusterBusMessage {
    // Upstream cluster.c::clusterBuildMessageHdr: a replica advertises its
    // master's configEpoch (not its own 0) so FAILOVER_AUTH_REQUEST passes
    // voting primaries' epoch freshness check (`msg.config_epoch >= master.config_epoch`).
    let advertised_config_epoch = if let Some(primary_id) = view.replica_of.as_deref() {
        view.peers
            .get(primary_id)
            .map_or(*view.my_config_epoch, |p| p.config_epoch)
    } else {
        *view.my_config_epoch
    };
    ClusterBusMessage {
        kind,
        sender: view.node_id.to_string(),
        replica_of: view.replica_of.clone(),
        ip: parse_ip_opt(view.ip),
        port: view.port,
        bus_port: view.bus_port,
        secondary_port: 0,
        current_epoch: *view.current_epoch,
        config_epoch: advertised_config_epoch,
        replication_offset: view.replication_offset,
        slots: advertised_slots_bitmap(view),
        flags: self_flags(view),
        cluster_down: view.cluster_down,
        message_flags: [0; 3],
        gossip: Vec::new(),
        extensions: ClusterBusExtensions::default(),
        update: None,
        fail_node_id: None,
        publish: None,
    }
}

fn build_gossip_message(
    view: &mut ClusterBusView<'_>,
    kind: ClusterBusMessageKind,
    exclude_peer_id: Option<&str>,
    now_ms: u64,
    extra_mflag0: u8,
) -> ClusterBusMessage {
    let mut msg = build_base_message(view, kind);
    msg.message_flags[0] |= extra_mflag0;

    // Attach up to MAX_GOSSIP_PER_PACKET peers, rotating deterministically and
    // prioritizing any peer currently in PFAIL or FAIL so failure reports propagate rapidly.
    let mut candidates: Vec<&ClusterPeer> = view
        .peers
        .values()
        .filter(|p| exclude_peer_id != Some(p.node_id.as_str()))
        .collect();
    let total = candidates.len();
    if total > 0 {
        let mut selected: Vec<&ClusterPeer> = Vec::with_capacity(MAX_GOSSIP_PER_PACKET);
        // First pick any PFAIL/FAIL peers.
        for peer in &candidates {
            if selected.len() >= MAX_GOSSIP_PER_PACKET {
                break;
            }
            if view
                .runtime
                .peer_runtime
                .get(&peer.node_id)
                .is_some_and(|rt| rt.pfail || rt.fail)
            {
                selected.push(*peer);
            }
        }
        // Fill remaining slots round-robin.
        let start = view.runtime.gossip_cursor % total;
        for offset in 0..total {
            if selected.len() >= MAX_GOSSIP_PER_PACKET {
                break;
            }
            let peer = candidates[(start + offset) % total];
            if !selected.iter().any(|s| s.node_id == peer.node_id) {
                selected.push(peer);
            }
        }
        view.runtime.gossip_cursor = (start + 1) % total;
        candidates = selected;
    }

    for peer in candidates {
        let rt = view.runtime.peer_runtime.get(&peer.node_id);
        msg.gossip.push(ClusterBusGossip {
            node_id: peer.node_id.clone(),
            ip: parse_ip_opt(&peer.ip),
            port: peer.port,
            bus_port: peer.bus_port,
            secondary_port: 0,
            flags: peer_wire_flags(peer, rt),
            ping_sent: (rt.map_or(0, |r| r.ping_sent_ms) / 1000) as u32,
            pong_received: (rt.map_or(0, |r| r.pong_received_ms) / 1000) as u32,
        });
    }

    // Attach Redis 7.2 extensions: shard_id, optional hostname, and active forgotten_nodes.
    if view.shard_id.len() == 40 {
        msg.extensions.shard_id = Some(view.shard_id.clone());
    }
    if let Some(host) = view.hostname
        && !host.is_empty()
    {
        msg.extensions.hostname = Some(host.to_string());
    }
    for (fid, &expires_at) in &view.runtime.forgotten_nodes {
        if expires_at > now_ms && fid.len() == 40 {
            let rem_secs = (expires_at - now_ms).div_ceil(1000);
            msg.extensions
                .forgotten_nodes
                .push(ClusterBusForgottenNode {
                    node_id: fid.clone(),
                    ttl: rem_secs,
                });
        }
    }
    msg
}

fn build_update_message(
    view: &ClusterBusView<'_>,
    owner_id: &str,
    owner_epoch: u64,
    owner_slots: &BTreeSet<u16>,
) -> ClusterBusMessage {
    let mut msg = build_base_message(view, ClusterBusMessageKind::Update);
    msg.update = Some(ClusterBusUpdate {
        config_epoch: owner_epoch,
        node_id: owner_id.to_string(),
        slots: slots_to_bitmap(owner_slots),
    });
    msg
}

fn voting_primary_count(view: &ClusterBusView<'_>) -> usize {
    let self_primary = usize::from(view.replica_of.is_none() && !view.assigned_slots.is_empty());
    let peer_primaries = view
        .peers
        .values()
        .filter(|p| p.replica_of.is_none() && !p.slots.is_empty())
        .count();
    self_primary + peer_primaries
}

fn emit_send(
    view: &mut ClusterBusView<'_>,
    target_node_id: Option<String>,
    ip: String,
    bus_port: u16,
    message: ClusterBusMessage,
) {
    view.runtime.stats.record_sent(message.kind);
    view.runtime.pending_actions.push(ClusterBusAction::Send {
        target_node_id,
        ip,
        bus_port,
        message,
    });
}

fn emit_broadcast(view: &mut ClusterBusView<'_>, message: ClusterBusMessage) {
    let peer_count = view.peers.len() as u64;
    for _ in 0..peer_count {
        view.runtime.stats.record_sent(message.kind);
    }
    view.runtime
        .pending_actions
        .push(ClusterBusAction::Broadcast(message));
}

impl ClusterBusView<'_> {
    /// The caller checks that the target is a known primary and that the
    /// local node owns no slots. Do not persist a replica-of-replica chain
    /// while the old downstreams are still learning the new topology.
    pub fn follow_primary(&mut self, primary_id: &str) {
        debug_assert!(self.assigned_slots.is_empty());
        let primary = &self.peers[primary_id];
        debug_assert!(primary.replica_of.is_none());
        self.shard_id.clone_from(&primary.shard_id);
        *self.replica_of = Some(primary_id.to_owned());
        self.migrating_slots_to.clear();
        self.importing_slots_from.clear();
        self.runtime.election = FailoverElectionState::default();
        self.runtime.paused_for_mf_until_ms = 0;
        self.replication_offset = 0;
        for peer in self.peers.values_mut() {
            if peer.replica_of.as_deref() == Some(self.node_id) {
                peer.replica_of = Some(primary_id.to_owned());
                peer.shard_id.clone_from(self.shard_id);
                peer.replication_offset = 0;
            }
        }
    }

    fn switch_upstream(&mut self, primary_id: &str) {
        self.follow_primary(primary_id);
        let primary = &self.peers[primary_id];
        self.runtime
            .pending_actions
            .push(ClusterBusAction::ReplicatePrimary {
                primary_id: primary_id.to_owned(),
                ip: primary.ip.clone(),
                port: primary.port,
            });
    }

    /// A demotion heartbeat can arrive before the new owner's bitmap.
    /// Collapse that hop before saving nodes.conf, including on observers.
    /// An unknown endpoint or a cycle is never a valid upstream.
    fn reconcile_replica_parents(&mut self) {
        if let Some(next) = self
            .replica_of
            .as_ref()
            .and_then(|id| self.peers.get(id))
            .and_then(|parent| parent.replica_of.clone())
            && next != self.node_id
            && self
                .peers
                .get(&next)
                .is_some_and(|p| p.replica_of.is_none())
        {
            self.switch_upstream(&next);
        }
        let mut updates = Vec::new();
        for peer in self.peers.values() {
            let Some(parent) = peer.replica_of.as_deref() else {
                continue;
            };
            let resolved = if parent == self.node_id {
                self.replica_of.as_deref().unwrap_or(parent)
            } else {
                self.peers
                    .get(parent)
                    .and_then(|p| p.replica_of.as_deref())
                    .unwrap_or(parent)
            };
            let shard = if resolved == self.node_id && self.replica_of.is_none() {
                self.shard_id.as_str()
            } else if let Some(primary) = self.peers.get(resolved)
                && primary.replica_of.is_none()
            {
                primary.shard_id.as_str()
            } else {
                continue;
            };
            if resolved != peer.node_id && (resolved != parent || peer.shard_id != shard) {
                updates.push((peer.node_id.clone(), resolved.to_owned(), shard.to_owned()));
            }
        }
        for (id, parent, shard) in updates {
            if let Some(peer) = self.peers.get_mut(&id) {
                if peer.replica_of.as_deref() != Some(parent.as_str()) {
                    peer.replication_offset = 0;
                }
                peer.replica_of = Some(parent);
                peer.shard_id = shard;
            }
        }
    }
}

/// Apply slot ownership claimed by `claimant_id` at `claimant_epoch`.
/// Returns `true` if local topology changed (requiring `SaveConfig`).
fn reconcile_slots_for_primary(
    view: &mut ClusterBusView<'_>,
    claimant_id: &str,
    claimant_epoch: u64,
    claimed_slots: &BTreeSet<u16>,
    sender_endpoint: Option<(&str, u16)>,
) -> bool {
    let Some(claimant) = view.peers.get(claimant_id) else {
        return false;
    };
    if claimed_slots.is_empty() || claimant_epoch < claimant.config_epoch {
        return false;
    }
    let first_slots = claimant.slots.is_empty();
    let was_replica = claimant.replica_of.is_some();
    let mut changed = false;
    let mut stale_self_slots = false;
    let mut stale_peer_owners: BTreeSet<String> = BTreeSet::new();
    let mut transferred = 0;

    let mut accepted_slots = BTreeSet::new();
    for &slot in claimed_slots {
        // Only SETSLOT NODE can commit an in-progress import.
        if view.importing_slots_from.contains_key(&slot) {
            continue;
        }
        if view.assigned_slots.contains(&slot) {
            if claimant_epoch > *view.my_config_epoch {
                view.assigned_slots.remove(&slot);
                view.migrating_slots_to.remove(&slot);
                transferred += 1;
                accepted_slots.insert(slot);
                changed = true;
            } else {
                stale_self_slots = true;
            }
            continue;
        }
        // Check if another peer currently owns this slot.
        let existing_owner = view
            .peers
            .values()
            .find(|p| p.node_id != claimant_id && p.replica_of.is_none() && p.slots.contains(&slot))
            .map(|p| (p.node_id.clone(), p.config_epoch));
        match existing_owner {
            Some((owner_id, owner_epoch)) => {
                if claimant_epoch > owner_epoch {
                    if view.replica_of.as_deref() == Some(owner_id.as_str()) {
                        transferred += 1;
                    }
                    if let Some(old_owner) = view.peers.get_mut(&owner_id) {
                        old_owner.slots.remove(&slot);
                    }
                    view.runtime.peer_slot_bitmaps.remove(&owner_id);
                    accepted_slots.insert(slot);
                    changed = true;
                } else {
                    stale_peer_owners.insert(owner_id);
                }
            }
            None => {
                accepted_slots.insert(slot);
            }
        }
    }

    if let Some(claimant) = view.peers.get_mut(claimant_id) {
        if claimant_epoch > claimant.config_epoch {
            claimant.config_epoch = claimant_epoch;
            changed = true;
        }
        if claimant.replica_of.is_some() && !accepted_slots.is_empty() {
            claimant.replica_of = None;
            changed = true;
        }
        // Only remove slots claimant no longer advertises when claimant's epoch is authoritative.
        if claimant_epoch >= claimant.config_epoch {
            let before_len = claimant.slots.len();
            claimant
                .slots
                .retain(|s| claimed_slots.contains(s) || view.importing_slots_from.contains_key(s));
            if claimant.slots.len() != before_len {
                changed = true;
            }
        }
        for slot in accepted_slots {
            if claimant.slots.insert(slot) {
                changed = true;
            }
        }
    }

    if first_slots
        && !view.peers[claimant_id].slots.is_empty()
        && (was_replica
            || view.replica_of.is_some()
            || view.peers.values().any(|p| p.replica_of.is_some()))
    {
        view.runtime
            .peer_runtime
            .entry(claimant_id.to_owned())
            .or_default()
            .migration_target = true;
    }

    // Redis allows a complete failover even with migration disabled. A
    // reshard into a primary that also owns other slots respects the opt-out.
    let shard_empty = match view.replica_of.as_deref() {
        Some(parent) => view.peers.get(parent).is_some_and(|p| p.slots.is_empty()),
        None => view.assigned_slots.is_empty(),
    };
    if transferred > 0
        && shard_empty
        && (view.allow_replica_migration || transferred == claimed_slots.len())
    {
        view.switch_upstream(claimant_id);
        changed = true;
    }

    // Push authoritative UPDATE back to sender if it advertised stale ownership.
    if let Some((sip, sbus)) = sender_endpoint {
        if stale_self_slots && !view.assigned_slots.is_empty() {
            let upd = build_update_message(
                view,
                view.node_id,
                *view.my_config_epoch,
                view.assigned_slots,
            );
            emit_send(
                view,
                Some(claimant_id.to_string()),
                sip.to_string(),
                sbus,
                upd,
            );
        }
        for owner_id in stale_peer_owners {
            if let Some(owner) = view.peers.get(&owner_id).cloned()
                && !owner.slots.is_empty()
            {
                let upd =
                    build_update_message(view, &owner.node_id, owner.config_epoch, &owner.slots);
                emit_send(
                    view,
                    Some(claimant_id.to_string()),
                    sip.to_string(),
                    sbus,
                    upd,
                );
            }
        }
    }

    changed
}

fn check_promote_peer_to_fail(view: &mut ClusterBusView<'_>, target_id: &str, now_ms: u64) {
    let Some(rt) = view.runtime.peer_runtime.get(target_id) else {
        return;
    };
    if !rt.pfail || rt.fail {
        return;
    }
    let ttl = view.node_timeout_ms.saturating_mul(2).max(1);
    let primary_reporters = rt
        .fail_reports
        .iter()
        .filter(|(rep_id, ts)| {
            now_ms.saturating_sub(**ts) <= ttl
                && view
                    .peers
                    .get(*rep_id)
                    .is_some_and(|p| p.replica_of.is_none() && !p.slots.is_empty())
        })
        .count();
    let self_primary = usize::from(view.replica_of.is_none() && !view.assigned_slots.is_empty());
    let total_votes = primary_reporters + self_primary;
    let total_primaries = voting_primary_count(view);
    if total_primaries > 0 && total_votes > total_primaries / 2 {
        if let Some(rt_mut) = view.runtime.peer_runtime.get_mut(target_id) {
            rt_mut.fail = true;
            rt_mut.pfail = false;
        }
        let mut fail_msg = build_base_message(view, ClusterBusMessageKind::Fail);
        fail_msg.fail_node_id = Some(target_id.to_string());
        emit_broadcast(view, fail_msg);
        view.runtime
            .pending_actions
            .push(ClusterBusAction::SaveConfig);
    }
}

fn promote_self_to_primary(view: &mut ClusterBusView<'_>, new_epoch: u64, now_ms: u64) {
    let Some(old_primary_id) = view.replica_of.take() else {
        return;
    };
    *view.current_epoch = (*view.current_epoch).max(new_epoch);
    *view.my_config_epoch = new_epoch;

    // Claim all slots owned by the old primary and point old primary (plus sibling replicas) to us.
    let old_slots = view
        .peers
        .get_mut(&old_primary_id)
        .map(|old| {
            let taken = std::mem::take(&mut old.slots);
            old.replica_of = Some(view.node_id.to_string());
            taken
        })
        .unwrap_or_default();
    for slot in old_slots {
        view.assigned_slots.insert(slot);
    }
    for peer in view.peers.values_mut() {
        if peer.replica_of.as_deref() == Some(old_primary_id.as_str()) {
            peer.replica_of = Some(view.node_id.to_string());
        }
    }

    view.runtime.peer_slot_bitmaps.clear();
    view.runtime.election = FailoverElectionState::default();

    // Broadcast PONG + UPDATE announcing our new epoch and slot ownership.
    let pong = build_gossip_message(view, ClusterBusMessageKind::Pong, None, now_ms, 0);
    emit_broadcast(view, pong);
    if !view.assigned_slots.is_empty() {
        let upd = build_update_message(
            view,
            view.node_id,
            *view.my_config_epoch,
            view.assigned_slots,
        );
        emit_broadcast(view, upd);
    }
    view.runtime
        .pending_actions
        .push(ClusterBusAction::PromoteToPrimary {
            old_primary_id,
            new_config_epoch: new_epoch,
        });
    view.runtime
        .pending_actions
        .push(ClusterBusAction::SaveConfig);
}

fn begin_failover_election(view: &mut ClusterBusView<'_>, now_ms: u64, force_ack: bool) {
    *view.current_epoch = view.current_epoch.saturating_add(1);
    let epoch = *view.current_epoch;
    view.runtime.election.active = true;
    view.runtime.election.epoch = epoch;
    view.runtime.election.started_ms = now_ms;
    view.runtime.election.next_retry_ms =
        now_ms.saturating_add(view.node_timeout_ms.saturating_mul(2).max(1_000));
    view.runtime.election.force_ack = force_ack;
    view.runtime.election.votes.clear();
    view.runtime.election.manual_waiting_pause = false;
    view.runtime
        .pending_actions
        .push(ClusterBusAction::SaveConfig);

    let mut req = build_base_message(view, ClusterBusMessageKind::FailoverAuthRequest);
    if force_ack {
        req.message_flags[0] |= MESSAGE_FORCEACK;
    }
    emit_broadcast(view, req);
}

// ── Public FSM Entrypoints ───────────────────────────────────────────────────

/// Initiate `CLUSTER MEET <ip> <port> <bus_port>`.
pub fn cluster_bus_meet(
    view: &mut ClusterBusView<'_>,
    ip: String,
    port: u16,
    bus_port: u16,
    now_ms: u64,
) {
    // Ignore self-meet (same ip+port).
    if ip == view.ip && port == view.port {
        return;
    }
    let already_known = view
        .peers
        .values()
        .find(|p| p.ip == ip && p.port == port)
        .map(|p| p.node_id.clone());
    if let Some(peer_id) = already_known {
        let msg =
            build_gossip_message(view, ClusterBusMessageKind::Meet, Some(&peer_id), now_ms, 0);
        emit_send(view, Some(peer_id), ip, bus_port, msg);
        return;
    }
    if !view
        .runtime
        .pending_meets
        .iter()
        .any(|m| m.ip == ip && m.port == port && m.bus_port == bus_port)
    {
        view.runtime.pending_meets.push(PendingClusterMeet {
            ip: ip.clone(),
            port,
            bus_port,
            last_sent_ms: now_ms,
            created_ms: now_ms,
        });
    }
    let msg = build_gossip_message(view, ClusterBusMessageKind::Meet, None, now_ms, 0);
    emit_send(view, None, ip, bus_port, msg);
}

/// Start manual `CLUSTER FAILOVER [FORCE|TAKEOVER]` on a replica.
pub fn cluster_bus_start_manual_failover(
    view: &mut ClusterBusView<'_>,
    mode: ClusterFailoverMode,
    now_ms: u64,
) -> Result<(), &'static str> {
    let Some(master_id) = view.replica_of.clone() else {
        return Err("ERR You should send CLUSTER FAILOVER to a replica");
    };
    match mode {
        ClusterFailoverMode::Takeover => {
            let next_epoch = view.current_epoch.saturating_add(1);
            promote_self_to_primary(view, next_epoch, now_ms);
            Ok(())
        }
        ClusterFailoverMode::Force => {
            begin_failover_election(view, now_ms, true);
            Ok(())
        }
        ClusterFailoverMode::Normal => {
            let Some(master) = view.peers.get(&master_id).cloned() else {
                return Err("ERR Master is down or failed, please use CLUSTER FAILOVER FORCE");
            };
            if view.runtime.peer_is_fail(&master_id) || view.runtime.peer_is_pfail(&master_id) {
                return Err("ERR Master is down or failed, please use CLUSTER FAILOVER FORCE");
            }
            view.runtime.election.manual_waiting_pause = true;
            view.runtime.election.manual_target_offset = None;
            view.runtime.election.manual_deadline_ms =
                now_ms.saturating_add(MANUAL_FAILOVER_PAUSE_MS);
            let mf = build_base_message(view, ClusterBusMessageKind::MfStart);
            emit_send(view, Some(master_id), master.ip, master.bus_port, mf);
            Ok(())
        }
    }
}

/// Queue a cross-node `SPUBLISH` (`PublishShard`) or `PUBLISH` (`Publish`) onto the cluster bus.
pub fn cluster_bus_propagate_publish(
    view: &mut ClusterBusView<'_>,
    sharded: bool,
    channel: Vec<u8>,
    message: Vec<u8>,
) {
    let kind = if sharded {
        ClusterBusMessageKind::PublishShard
    } else {
        ClusterBusMessageKind::Publish
    };
    let mut msg = build_base_message(view, kind);
    msg.publish = Some(ClusterBusPublish { channel, message });
    if sharded {
        // Send to all live peers in our shard (primary <-> replicas).
        let targets: Vec<(String, String, u16)> = view
            .peers
            .values()
            .filter(|p| {
                !view.runtime.peer_is_fail(&p.node_id)
                    && (p.shard_id == *view.shard_id
                        || p.replica_of.as_deref() == Some(view.node_id)
                        || view.replica_of.as_deref() == Some(p.node_id.as_str()))
            })
            .map(|p| (p.node_id.clone(), p.ip.clone(), p.bus_port))
            .collect();
        for (id, ip, bus_port) in targets {
            emit_send(view, Some(id), ip, bus_port, msg.clone());
        }
    } else {
        emit_broadcast(view, msg);
    }
}

/// Process one decoded inbound `ClusterBusMessage` from `transport_peer_ip`.
pub fn cluster_bus_on_message(
    view: &mut ClusterBusView<'_>,
    transport_peer_ip: &str,
    msg: ClusterBusMessage,
    now_ms: u64,
) {
    if msg.sender == view.node_id {
        return;
    }
    view.runtime.stats.record_received(msg.kind);

    let sender_ip = msg
        .ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| transport_peer_ip.to_string());
    let sender_bus_port = if msg.bus_port != 0 {
        msg.bus_port
    } else {
        msg.port.saturating_add(10_000)
    };

    // Enforce CLUSTER FORGET 60-second blacklist (except explicit inbound MEET if unbanned).
    if view.runtime.is_forgotten(&msg.sender, now_ms) {
        return;
    }

    let should_learn = matches!(
        msg.kind,
        ClusterBusMessageKind::Meet | ClusterBusMessageKind::Ping | ClusterBusMessageKind::Pong
    );
    // Persist a newer currentEpoch even when the packet is later
    // rejected. Otherwise a restart can accept requests from an older term.
    if msg.current_epoch > *view.current_epoch
        && (should_learn || view.peers.contains_key(&msg.sender))
    {
        *view.current_epoch = msg.current_epoch;
        view.runtime
            .pending_actions
            .push(ClusterBusAction::SaveConfig);
    }

    if msg.kind == ClusterBusMessageKind::FailoverAuthRequest {
        // An election request cannot introduce a candidate or change its
        // replication parent. Learn those relationships through heartbeats
        // first, as Redis's known-node vote path requires.
        let known_replica = view.peers.get(&msg.sender).is_some_and(|candidate| {
            candidate.replica_of.is_some()
                && candidate.replica_of.as_deref() == msg.replica_of.as_deref()
        });
        let known_primary = msg.replica_of.as_deref().is_some_and(|primary| {
            (primary == view.node_id && view.replica_of.is_none())
                || view
                    .peers
                    .get(primary)
                    .is_some_and(|peer| peer.replica_of.is_none())
        });
        if !known_replica
            || !known_primary
            || msg.flags & (NODE_PRIMARY | NODE_REPLICA) != NODE_REPLICA
        {
            return;
        }
    }

    // Clear any matching pending MEET once we hear from that endpoint.
    view.runtime
        .pending_meets
        .retain(|m| !(m.ip == sender_ip && (m.port == msg.port || m.bus_port == sender_bus_port)));

    // Upsert known peer on MEET, PING, PONG (or update existing peer on any message).
    let mut topology_changed = false;
    if should_learn && !view.peers.contains_key(&msg.sender) {
        let shard_id = msg
            .extensions
            .shard_id
            .clone()
            .unwrap_or_else(|| msg.sender.clone());
        view.peers.insert(
            msg.sender.clone(),
            ClusterPeer {
                node_id: msg.sender.clone(),
                shard_id,
                replica_of: msg.replica_of.clone(),
                ip: sender_ip.clone(),
                port: msg.port,
                bus_port: sender_bus_port,
                hostname: msg.extensions.hostname.clone(),
                config_epoch: msg.config_epoch,
                replication_offset: msg.replication_offset,
                slots: BTreeSet::new(),
                auxiliary: BTreeMap::new(),
            },
        );
        view.runtime.peer_runtime.insert(
            msg.sender.clone(),
            ClusterPeerRuntime {
                created_ms: now_ms,
                pong_received_ms: now_ms,
                last_data_received_ms: now_ms,
                ..ClusterPeerRuntime::default()
            },
        );
        topology_changed = true;
    }

    // Update live peer metadata & liveness.
    if let Some(peer) = view.peers.get_mut(&msg.sender) {
        if !sender_ip.is_empty() && peer.ip != sender_ip {
            peer.ip = sender_ip.clone();
            topology_changed = true;
        }
        if msg.port != 0 && peer.port != msg.port {
            peer.port = msg.port;
            topology_changed = true;
        }
        if sender_bus_port != 0 && peer.bus_port != sender_bus_port {
            peer.bus_port = sender_bus_port;
            topology_changed = true;
        }
        if let Some(ref sid) = msg.extensions.shard_id
            && &peer.shard_id != sid
        {
            peer.shard_id = sid.clone();
            topology_changed = true;
        }
        if let Some(ref host) = msg.extensions.hostname {
            peer.hostname = Some(host.clone());
        }
        peer.replication_offset = msg.replication_offset;
        if msg.replica_of.is_none() && msg.config_epoch > peer.config_epoch {
            peer.config_epoch = msg.config_epoch;
            topology_changed = true;
        }
        // Only adopt replica_of changes from the sender itself when sender isn't claiming stale primaryship.
        if msg.replica_of != peer.replica_of && msg.replica_of.is_some() {
            peer.replica_of = msg.replica_of.clone();
            peer.slots.clear();
            view.runtime.peer_slot_bitmaps.remove(&msg.sender);
            topology_changed = true;
        }
    }

    if let Some(rt) = view.runtime.peer_runtime.get_mut(&msg.sender) {
        rt.last_data_received_ms = now_ms;
        if msg.kind == ClusterBusMessageKind::Pong
            || msg.kind == ClusterBusMessageKind::Ping
            || msg.kind == ClusterBusMessageKind::Meet
        {
            rt.pong_received_ms = now_ms;
            if rt.pfail || rt.fail {
                rt.pfail = false;
                rt.fail = false;
                rt.fail_reports.clear();
                topology_changed = true;
            }
        }
    }

    match msg.kind {
        ClusterBusMessageKind::Ping | ClusterBusMessageKind::Pong | ClusterBusMessageKind::Meet => {
            // Reconcile primary slot bitmap (skip O(slots) work when cached bitmap + epoch match).
            if msg.replica_of.is_none() {
                let cache_hit = view
                    .runtime
                    .peer_slot_bitmaps
                    .get(&msg.sender)
                    .is_some_and(|(bm, ep)| *ep == msg.config_epoch && *bm == msg.slots)
                    && view
                        .peers
                        .get(&msg.sender)
                        .is_some_and(|p| p.replica_of.is_none() && !p.slots.is_empty());
                if !cache_hit {
                    let claimed_slots = bitmap_to_slots(&msg.slots);
                    if reconcile_slots_for_primary(
                        view,
                        &msg.sender,
                        msg.config_epoch,
                        &claimed_slots,
                        Some((&sender_ip, sender_bus_port)),
                    ) {
                        topology_changed = true;
                    }
                    if view
                        .peers
                        .get(&msg.sender)
                        .is_some_and(|p| p.replica_of.is_none() && p.slots == claimed_slots)
                    {
                        view.runtime
                            .peer_slot_bitmaps
                            .insert(msg.sender.clone(), (msg.slots, msg.config_epoch));
                    } else {
                        view.runtime.peer_slot_bitmaps.remove(&msg.sender);
                    }
                }
            }

            // If we are waiting for master MFSTART pause ACK, inspect MESSAGE_PAUSED on PONG.
            if msg.kind == ClusterBusMessageKind::Pong
                && view.runtime.election.manual_waiting_pause
                && view.replica_of.as_deref() == Some(msg.sender.as_str())
                && (msg.message_flags[0] & MESSAGE_PAUSED) != 0
            {
                view.runtime.election.manual_target_offset = Some(msg.replication_offset);
                if view.replication_offset >= msg.replication_offset {
                    begin_failover_election(view, now_ms, true);
                }
            }

            // Merge forgotten_nodes extension.
            for forgotten in &msg.extensions.forgotten_nodes {
                if forgotten.node_id == view.node_id || forgotten.ttl == 0 {
                    continue;
                }
                let exp = now_ms.saturating_add(forgotten.ttl.saturating_mul(1000));
                view.runtime
                    .forgotten_nodes
                    .entry(forgotten.node_id.clone())
                    .and_modify(|cur| *cur = (*cur).max(exp))
                    .or_insert(exp);
                if view.peers.remove(&forgotten.node_id).is_some() {
                    view.runtime.peer_runtime.remove(&forgotten.node_id);
                    topology_changed = true;
                }
            }

            // Process gossip entries: record PFAIL/FAIL failure reports & MEET unknown peers.
            let sender_is_primary = view
                .peers
                .get(&msg.sender)
                .is_some_and(|p| p.replica_of.is_none() && !p.slots.is_empty());
            for g in &msg.gossip {
                if g.node_id == view.node_id || view.runtime.is_forgotten(&g.node_id, now_ms) {
                    continue;
                }
                if view.peers.contains_key(&g.node_id) {
                    if (g.flags & (NODE_PFAIL | NODE_FAIL)) != 0 && sender_is_primary {
                        let rt = view
                            .runtime
                            .peer_runtime
                            .entry(g.node_id.clone())
                            .or_default();
                        rt.fail_reports.insert(msg.sender.clone(), now_ms);
                        // Objective NODE_FAIL gossip from a live voting primary promotes
                        // our local PFAIL even if the earlier FAIL broadcast was dropped.
                        if (g.flags & NODE_FAIL) != 0 && rt.pfail && !rt.fail {
                            rt.fail = true;
                            rt.pfail = false;
                            topology_changed = true;
                        } else {
                            check_promote_peer_to_fail(view, &g.node_id, now_ms);
                        }
                    }
                } else if let Some(gip) = g.ip
                    && g.port != 0
                {
                    let gbus = if g.bus_port != 0 {
                        g.bus_port
                    } else {
                        g.port.saturating_add(10_000)
                    };
                    cluster_bus_meet(view, gip.to_string(), g.port, gbus, now_ms);
                }
            }

            // Reply with PONG on PING or MEET.
            if matches!(
                msg.kind,
                ClusterBusMessageKind::Ping | ClusterBusMessageKind::Meet
            ) {
                let extra = if view.runtime.paused_for_mf_until_ms > now_ms {
                    MESSAGE_PAUSED
                } else {
                    0
                };
                let pong = build_gossip_message(
                    view,
                    ClusterBusMessageKind::Pong,
                    Some(&msg.sender),
                    now_ms,
                    extra,
                );
                emit_send(
                    view,
                    Some(msg.sender.clone()),
                    sender_ip,
                    sender_bus_port,
                    pong,
                );
            }
        }
        ClusterBusMessageKind::Update => {
            if let Some(upd) = msg.update
                && upd.node_id != view.node_id
                && !view.runtime.is_forgotten(&upd.node_id, now_ms)
            {
                if upd.config_epoch > *view.current_epoch {
                    *view.current_epoch = upd.config_epoch;
                }
                let slots = bitmap_to_slots(&upd.slots);
                if reconcile_slots_for_primary(view, &upd.node_id, upd.config_epoch, &slots, None) {
                    topology_changed = true;
                }
            }
        }
        ClusterBusMessageKind::Fail => {
            if let Some(target_id) = msg.fail_node_id
                && target_id != view.node_id
                && view.peers.contains_key(&target_id)
            {
                let rt = view.runtime.peer_runtime.entry(target_id).or_default();
                if !rt.fail {
                    rt.fail = true;
                    rt.pfail = false;
                    rt.fail_reports.insert(msg.sender, now_ms);
                    topology_changed = true;
                }
            }
        }
        ClusterBusMessageKind::FailoverAuthRequest => {
            // Only primaries owning >= 1 slot may vote.
            if view.replica_of.is_some() || view.assigned_slots.is_empty() {
                return;
            }
            // Candidate must be a replica of a known primary.
            let Some(ref cand_master_id) = msg.replica_of else {
                return;
            };
            let force_ack = (msg.message_flags[0] & MESSAGE_FORCEACK) != 0;
            // Safety check 1: never vote twice in the same epoch!
            if view.runtime.last_vote_epoch >= msg.current_epoch {
                return;
            }
            // Safety check 2: request epoch must be >= our current_epoch.
            if msg.current_epoch < *view.current_epoch {
                return;
            }
            // Safety check 3: candidate's primary must be marked FAIL (unless FORCEACK).
            if !force_ack {
                if cand_master_id == view.node_id {
                    // I am the primary and I am alive!
                    return;
                }
                if !view.runtime.peer_is_fail(cand_master_id) {
                    return;
                }
            }
            // Redis throttles votes about each primary for twice node-timeout,
            // even across newer election epochs and manual FORCEACK requests.
            // Other failed primaries can still elect independently. None means
            // no vote yet, including when the deterministic clock starts at 0.
            let previous_vote = if cand_master_id == view.node_id {
                view.runtime.local_primary_vote_time_ms
            } else {
                view.runtime
                    .peer_runtime
                    .get(cand_master_id)
                    .and_then(|primary| primary.last_failover_vote_ms)
            };
            if previous_vote.is_some_and(|last| {
                now_ms.saturating_sub(last) < view.node_timeout_ms.saturating_mul(2)
            }) {
                return;
            }
            // FORCEACK bypasses the failed-primary requirement only. A
            // candidate must never replace a newer owner of any claimed slot,
            // even when that owner is no longer its configured primary.
            let stale_local_claim = *view.my_config_epoch > msg.config_epoch
                && view.assigned_slots.iter().any(|slot| msg.owns_slot(*slot));
            let stale_remote_claim = view.peers.values().any(|owner| {
                owner.replica_of.is_none()
                    && owner.config_epoch > msg.config_epoch
                    && owner.slots.iter().any(|slot| msg.owns_slot(*slot))
            });
            if stale_local_claim || stale_remote_claim {
                return;
            }
            // Grant vote!
            *view.current_epoch = (*view.current_epoch).max(msg.current_epoch);
            view.runtime.last_vote_epoch = msg.current_epoch;
            view.runtime.last_vote_time_ms = now_ms;
            if cand_master_id == view.node_id {
                view.runtime.local_primary_vote_time_ms = Some(now_ms);
            } else {
                view.runtime
                    .peer_runtime
                    .entry(cand_master_id.clone())
                    .or_default()
                    .last_failover_vote_ms = Some(now_ms);
            }
            // Persist lastVoteEpoch even if currentEpoch and all peer metadata
            // were already known. The host must complete this before ACK leaves.
            view.runtime
                .pending_actions
                .push(ClusterBusAction::SaveConfig);
            let mut ack = build_base_message(view, ClusterBusMessageKind::FailoverAuthAck);
            ack.current_epoch = msg.current_epoch;
            emit_send(view, Some(msg.sender), sender_ip, sender_bus_port, ack);
        }
        ClusterBusMessageKind::FailoverAuthAck => {
            if !view.runtime.election.active {
                return;
            }
            if msg.current_epoch != view.runtime.election.epoch {
                return;
            }
            // Count vote only from known voting primaries (owning >= 1 slot).
            let sender_is_voting_primary = view
                .peers
                .get(&msg.sender)
                .is_some_and(|p| p.replica_of.is_none() && !p.slots.is_empty());
            if !sender_is_voting_primary {
                return;
            }
            view.runtime.election.votes.insert(msg.sender);
            let total_voting_primaries = voting_primary_count(view);
            let quorum = total_voting_primaries / 2 + 1;
            if total_voting_primaries > 0 && view.runtime.election.votes.len() >= quorum {
                let winning_epoch = view.runtime.election.epoch;
                promote_self_to_primary(view, winning_epoch, now_ms);
            }
        }
        ClusterBusMessageKind::MfStart => {
            if view.replica_of.is_none() && msg.replica_of.as_deref() == Some(view.node_id) {
                let until_ms = now_ms.saturating_add(MANUAL_FAILOVER_PAUSE_MS);
                view.runtime.paused_for_mf_until_ms = until_ms;
                view.runtime
                    .pending_actions
                    .push(ClusterBusAction::PauseWritesForManualFailover {
                        replica_id: msg.sender.clone(),
                        until_ms,
                    });
                let pong = build_gossip_message(
                    view,
                    ClusterBusMessageKind::Pong,
                    Some(&msg.sender),
                    now_ms,
                    MESSAGE_PAUSED,
                );
                emit_send(view, Some(msg.sender), sender_ip, sender_bus_port, pong);
            }
        }
        ClusterBusMessageKind::Publish | ClusterBusMessageKind::PublishShard => {
            if let Some(p) = msg.publish {
                view.runtime
                    .pending_actions
                    .push(ClusterBusAction::DeliverPubSub {
                        sharded: msg.kind == ClusterBusMessageKind::PublishShard,
                        channel: p.channel,
                        message: p.message,
                    });
            }
        }
    }

    if topology_changed {
        view.reconcile_replica_parents();
        view.runtime
            .pending_actions
            .push(ClusterBusAction::SaveConfig);
    }
}

/// Count each relationship once. A suspected replica still protects its
/// primary from being declared orphaned, but cannot satisfy the donor's
/// safety margin. An established FAIL removes it from both counts.
fn migration_target(view: &mut ClusterBusView<'_>, now_ms: u64) -> Option<String> {
    #[derive(Default)]
    struct Replicas<'a> {
        working: usize,
        reachable: u64,
        first: Option<&'a str>,
    }

    let parent = view.replica_of.as_deref()?;
    let mut groups = BTreeMap::<&str, Replicas<'_>>::new();
    let replicas = std::iter::once((parent, view.node_id)).chain(
        view.peers
            .values()
            .filter_map(|peer| Some((peer.replica_of.as_deref()?, peer.node_id.as_str()))),
    );
    for (primary, replica) in replicas {
        let group = groups.entry(primary).or_default();
        // Redis ranks donors by live count but breaks ties over *all*
        // attached replica IDs. Two siblings can disagree about a timeout.
        // Neither should take the lowest ID's place while it is still attached.
        group.first = Some(group.first.map_or(replica, |first| first.min(replica)));
        if view.runtime.peer_is_fail(replica) {
            continue;
        }
        group.working += 1;
        if !view.runtime.peer_is_pfail(replica) {
            group.reachable += 1;
        }
    }

    let mut candidate: Option<&str> = None;
    let mut largest = 0;
    let mut primaries = 0;
    let mut reachable = 0;
    for peer in view.peers.values() {
        let id = peer.node_id.as_str();
        let Some(health) = view.runtime.peer_runtime.get(id) else {
            continue;
        };
        let primary = peer.replica_of.is_none() && !peer.slots.is_empty();
        let available = primary && !health.fail && !health.pfail;
        primaries += usize::from(primary);
        reachable += usize::from(available);
        if !available {
            continue;
        }
        if let Some(group) = groups.get(id)
            && let Some(first) = group.first
            && (group.working > largest
                || (group.working == largest && candidate.is_none_or(|old| first < old)))
        {
            largest = group.working;
            candidate = Some(first);
        }
    }
    let can_donate = reachable > primaries / 2
        && largest >= 2
        && candidate == Some(view.node_id)
        && groups.get(parent)?.reachable > view.migration_barrier;
    let mut target = None;
    for (id, health) in &mut view.runtime.peer_runtime {
        let group = groups.get(id.as_str());
        if can_donate
            && !health.fail
            && !health.pfail
            && view
                .peers
                .get(id)
                .is_some_and(|peer| peer.replica_of.is_none() && !peer.slots.is_empty())
            && group.is_none_or(|g| g.working == 0)
            && (health.migration_target || group.is_some())
        {
            let since = health.orphaned_since_ms.get_or_insert(now_ms);
            if target.is_none() && now_ms.saturating_sub(*since) > REPLICA_MIGRATION_DELAY_MS {
                target = Some(id.clone());
            }
        } else {
            health.orphaned_since_ms = None;
        }
    }
    target
}

fn migrate_orphaned_replica(view: &mut ClusterBusView<'_>, now_ms: u64) {
    if view.replica_of.is_none() {
        return;
    }
    if !view.allow_replica_migration
        || view.cluster_down
        || view.runtime.election.active
        || view.runtime.election.manual_waiting_pause
        || !view.migrating_slots_to.is_empty()
        || !view.importing_slots_from.is_empty()
    {
        for health in view.runtime.peer_runtime.values_mut() {
            health.orphaned_since_ms = None;
        }
        return;
    }
    if let Some(target) = migration_target(view, now_ms) {
        view.switch_upstream(&target);
        cluster_bus_broadcast_pong(view, now_ms);
    }
}

/// Periodic deterministic cluster cron tick (called every ~100ms in live server
/// and every simulated tick in DST).
pub fn cluster_bus_tick(view: &mut ClusterBusView<'_>, now_ms: u64) {
    // 1. Expire completed CLUSTER FORGET bans.
    view.runtime
        .forgotten_nodes
        .retain(|_, &mut exp| exp > now_ms);

    // 2. Retry pending MEET handshakes (bounded to 60s lifetime).
    let pending_meets: Vec<PendingClusterMeet> = view.runtime.pending_meets.clone();
    let mut keep_meets = Vec::with_capacity(pending_meets.len());
    for mut m in pending_meets {
        if now_ms.saturating_sub(m.created_ms) > CLUSTER_FORGET_BAN_MS {
            continue;
        }
        if now_ms.saturating_sub(m.last_sent_ms) >= 250 {
            m.last_sent_ms = now_ms;
            let msg = build_gossip_message(view, ClusterBusMessageKind::Meet, None, now_ms, 0);
            emit_send(view, None, m.ip.clone(), m.bus_port, msg);
        }
        keep_meets.push(m);
    }
    view.runtime.pending_meets = keep_meets;

    // 3. Periodic PING and PFAIL -> FAIL detection for every known peer.
    let node_timeout = view.node_timeout_ms.max(200);
    let ping_interval = (node_timeout / 2).clamp(200, 1_000);
    let fail_report_ttl = node_timeout.saturating_mul(2);
    let peer_snapshot: Vec<(String, String, u16)> = view
        .peers
        .values()
        .map(|p| (p.node_id.clone(), p.ip.clone(), p.bus_port))
        .collect();

    for (peer_id, peer_ip, peer_bus_port) in peer_snapshot {
        let rt = view
            .runtime
            .peer_runtime
            .entry(peer_id.clone())
            .or_insert_with(|| ClusterPeerRuntime {
                created_ms: now_ms,
                pong_received_ms: now_ms,
                last_data_received_ms: now_ms,
                ..ClusterPeerRuntime::default()
            });
        // Prune expired failure reports.
        rt.fail_reports
            .retain(|_, &mut ts| now_ms.saturating_sub(ts) <= fail_report_ttl);

        // Mark PFAIL if an outstanding PING has gone unanswered past node_timeout.
        let unanswered_ms = if rt.ping_sent_ms > rt.pong_received_ms {
            now_ms.saturating_sub(rt.ping_sent_ms)
        } else {
            0
        };
        let mut newly_pfail = false;
        if unanswered_ms > node_timeout && !rt.pfail && !rt.fail {
            rt.pfail = true;
            newly_pfail = true;
        }

        // Send periodic PING if due (and record first ping_sent_ms if no reply yet so timeout advances!).
        let should_ping = rt.ping_sent_ms == 0
            || (rt.pong_received_ms >= rt.ping_sent_ms
                && now_ms.saturating_sub(rt.pong_received_ms) >= ping_interval)
            || (rt.ping_sent_ms > rt.pong_received_ms
                && now_ms.saturating_sub(rt.ping_sent_ms) >= ping_interval
                && now_ms.saturating_sub(rt.last_data_received_ms) >= ping_interval);
        if should_ping {
            if rt.ping_sent_ms <= rt.pong_received_ms {
                rt.ping_sent_ms = now_ms;
            }
            let msg =
                build_gossip_message(view, ClusterBusMessageKind::Ping, Some(&peer_id), now_ms, 0);
            emit_send(view, Some(peer_id.clone()), peer_ip, peer_bus_port, msg);
        }

        if newly_pfail || view.runtime.peer_is_pfail(&peer_id) {
            check_promote_peer_to_fail(view, &peer_id, now_ms);
        }
    }

    // 4. Manual failover waiting on master pause + offset catch-up.
    if view.runtime.election.manual_waiting_pause {
        if let Some(target_off) = view.runtime.election.manual_target_offset
            && view.replication_offset >= target_off
        {
            begin_failover_election(view, now_ms, true);
        } else if now_ms >= view.runtime.election.manual_deadline_ms {
            view.runtime.election.manual_waiting_pause = false;
        }
    }

    // 5. Automatic failover on replicas when their primary is marked NODE_FAIL.
    if let Some(ref master_id) = view.replica_of.clone()
        && !view.replica_no_failover
        && view.runtime.peer_is_fail(master_id)
    {
        // Only trigger if the failed primary actually owns slots.
        let master_has_slots = view
            .peers
            .get(master_id)
            .is_some_and(|m| !m.slots.is_empty());
        if master_has_slots {
            if !view.runtime.election.active {
                if view.runtime.election.next_retry_ms == 0 {
                    // Deterministic rank-based election stagger by replication offset (higher offset starts earlier!).
                    let rank = view
                        .peers
                        .values()
                        .filter(|p| {
                            p.replica_of.as_deref() == Some(master_id.as_str())
                                && p.replication_offset > view.replication_offset
                        })
                        .count() as u64;
                    let delay = 200u64.saturating_add(rank.saturating_mul(250));
                    view.runtime.election.next_retry_ms = now_ms.saturating_add(delay);
                } else if now_ms >= view.runtime.election.next_retry_ms {
                    begin_failover_election(view, now_ms, false);
                }
            } else if now_ms >= view.runtime.election.next_retry_ms {
                // Previous election timed out (e.g. split vote or dropped ACKs): retry at higher epoch!
                begin_failover_election(view, now_ms, view.runtime.election.force_ack);
            }
        }
    }
    migrate_orphaned_replica(view, now_ms);
}

/// Broadcast an immediate `PONG` carrying updated topology/slots/forgotten-nodes
/// to all known peers (called after live admin topology mutations when links are active).
pub fn cluster_bus_broadcast_pong(view: &mut ClusterBusView<'_>, now_ms: u64) {
    if view.peers.is_empty() {
        return;
    }
    let pong = build_gossip_message(view, ClusterBusMessageKind::Pong, None, now_ms, 0);
    emit_broadcast(view, pong);
}

/// Drain all queued outbound actions from the FSM.
pub fn cluster_bus_drain_actions(view: &mut ClusterBusView<'_>) -> Vec<ClusterBusAction> {
    std::mem::take(&mut view.runtime.pending_actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fr_protocol::cluster_bus::{encode_cluster_bus_frame, parse_cluster_bus_frame};

    fn id(n: u8) -> String {
        format!("{n:040x}")
    }

    fn voting_node() -> ClusterBusNode {
        let mut node = ClusterBusNode::new(id(1), id(1), "127.0.0.1".into(), 7001, 17001);
        node.current_epoch = 10;
        node.my_config_epoch = 8;
        node.assigned_slots.insert(1);
        for (n, parent, epoch, slots) in [
            (2, None, 5, BTreeSet::from([2, 3])),
            (3, None, 9, BTreeSet::from([4])),
            (4, Some(2), 0, BTreeSet::new()),
            (5, Some(2), 0, BTreeSet::new()),
        ] {
            node.peers.insert(
                id(n),
                ClusterPeer {
                    node_id: id(n),
                    shard_id: id(parent.unwrap_or(n)),
                    replica_of: parent.map(id),
                    ip: "127.0.0.1".into(),
                    port: 7000 + u16::from(n),
                    bus_port: 17000 + u16::from(n),
                    hostname: None,
                    config_epoch: epoch,
                    replication_offset: 0,
                    slots,
                    auxiliary: BTreeMap::new(),
                },
            );
        }
        node.runtime.peer_runtime.entry(id(2)).or_default().fail = true;
        node
    }

    fn vote_request(candidate: u8, current_epoch: u64, force: bool) -> ClusterBusMessage {
        let mut request =
            ClusterBusMessage::new(ClusterBusMessageKind::FailoverAuthRequest, id(candidate));
        request.replica_of = Some(id(2));
        request.flags = NODE_REPLICA;
        request.ip = Some("127.0.0.1".parse().unwrap());
        request.port = 7000 + u16::from(candidate);
        request.bus_port = 17000 + u16::from(candidate);
        request.current_epoch = current_epoch;
        request.config_epoch = 5;
        request.set_slot(2, true).unwrap();
        if force {
            request.message_flags[0] |= MESSAGE_FORCEACK;
        }
        request
    }

    fn vote_count(actions: &[ClusterBusAction]) -> usize {
        actions
            .iter()
            .filter(|action| {
                matches!(
                    action,
                    ClusterBusAction::Send { message, .. }
                        if message.kind == ClusterBusMessageKind::FailoverAuthAck
                )
            })
            .count()
    }

    #[test]
    fn failover_vote_persists_even_when_the_epoch_and_topology_are_already_known() {
        let mut node = voting_node();
        let request = vote_request(4, 10, false);
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 1_000);
        let actions = cluster_bus_drain_actions(&mut node.as_view());
        assert_eq!(node.runtime.last_vote_epoch, 10);
        assert_eq!(vote_count(&actions), 1);
        assert!(matches!(
            actions.first(),
            Some(ClusterBusAction::SaveConfig)
        ));

        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(5, 10, false),
            1_001,
        );
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            0
        );
        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(5, 11, false),
            10_000,
        );
        let actions = cluster_bus_drain_actions(&mut node.as_view());
        assert_eq!(node.runtime.last_vote_epoch, 11);
        assert_eq!(vote_count(&actions), 1);
        assert!(matches!(
            actions.first(),
            Some(ClusterBusAction::SaveConfig)
        ));
    }

    #[test]
    fn failover_votes_wait_two_timeouts_even_with_new_epochs_and_forceack() {
        for force in [false, true] {
            let mut node = voting_node();
            node.runtime.peer_runtime.get_mut(&id(2)).unwrap().fail = !force;
            cluster_bus_on_message(
                &mut node.as_view(),
                "127.0.0.1",
                vote_request(4, 10, force),
                0,
            );
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                1
            );
            assert_eq!(
                node.runtime.peer_runtime[&id(2)].last_failover_vote_ms,
                Some(0)
            );

            cluster_bus_on_message(
                &mut node.as_view(),
                "127.0.0.1",
                vote_request(5, 11, force),
                3_999,
            );
            let actions = cluster_bus_drain_actions(&mut node.as_view());
            assert_eq!(vote_count(&actions), 0);
            assert!(actions.contains(&ClusterBusAction::SaveConfig));
            assert_eq!(node.current_epoch, 11);
            assert_eq!(node.runtime.last_vote_epoch, 10);
            assert_eq!(
                node.runtime.peer_runtime[&id(2)].last_failover_vote_ms,
                Some(0)
            );

            // Rejected attempts neither consume the newer epoch's vote nor
            // extend the primary's cooldown; its exact deadline is admissible.
            cluster_bus_on_message(
                &mut node.as_view(),
                "127.0.0.1",
                vote_request(5, 11, force),
                4_000,
            );
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                1
            );
            assert_eq!(
                node.runtime.peer_runtime[&id(2)].last_failover_vote_ms,
                Some(4_000)
            );
            cluster_bus_on_message(
                &mut node.as_view(),
                "127.0.0.1",
                vote_request(4, 12, force),
                3_999,
            );
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                0
            );
            cluster_bus_on_message(
                &mut node.as_view(),
                "127.0.0.1",
                vote_request(4, 12, force),
                8_000,
            );
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                1
            );
        }
    }

    #[test]
    fn failover_vote_cooldowns_are_independent_for_different_primaries() {
        let mut node = voting_node();
        let mut candidate = node.peers[&id(4)].clone();
        candidate.node_id = id(6);
        candidate.replica_of = Some(id(3));
        candidate.shard_id = id(3);
        candidate.port = 7006;
        candidate.bus_port = 17006;
        node.peers.insert(id(6), candidate);
        node.runtime.peer_runtime.entry(id(3)).or_default().fail = true;
        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(4, 10, false),
            10_000,
        );
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            1
        );

        let mut request = vote_request(6, 11, false);
        request.replica_of = Some(id(3));
        request.config_epoch = 9;
        request.set_slot(2, false).unwrap();
        request.set_slot(4, true).unwrap();
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 10_001);
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            1
        );
        assert_eq!(
            node.runtime.peer_runtime[&id(2)].last_failover_vote_ms,
            Some(10_000)
        );
        assert_eq!(
            node.runtime.peer_runtime[&id(3)].last_failover_vote_ms,
            Some(10_001)
        );

        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(5, 12, false),
            10_002,
        );
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            0
        );
        assert_eq!(node.runtime.last_vote_epoch, 11);
    }

    #[test]
    fn manual_failover_cooldown_for_our_own_replicas_survives_bus_reset() {
        let mut node = voting_node();
        node.peers.get_mut(&id(4)).unwrap().replica_of = Some(id(1));
        let mut request = vote_request(4, 10, true);
        request.replica_of = Some(id(1));
        request.config_epoch = node.my_config_epoch;
        request.set_slot(2, false).unwrap();
        request.set_slot(1, true).unwrap();
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request.clone(), 1_000);
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            1
        );
        assert_eq!(node.runtime.local_primary_vote_time_ms, Some(1_000));

        node.runtime.reset();
        assert!(node.runtime.peer_runtime.is_empty());
        assert_eq!(node.runtime.local_primary_vote_time_ms, Some(1_000));
        request.current_epoch = 11;
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request.clone(), 4_999);
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            0
        );
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 5_000);
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            1
        );
        assert_eq!(node.runtime.local_primary_vote_time_ms, Some(5_000));
    }

    #[test]
    fn failover_forceack_never_overrides_a_newer_claimed_slot_owner() {
        for force in [false, true] {
            for owner in ["parent", "local", "remote"] {
                let mut node = voting_node();
                let mut request = vote_request(4, 11, force);
                match owner {
                    "parent" => node.peers.get_mut(&id(2)).unwrap().config_epoch = 6,
                    "local" => request.set_slot(1, true).unwrap(),
                    "remote" => request.set_slot(4, true).unwrap(),
                    _ => unreachable!(),
                }
                if force {
                    node.runtime.peer_runtime.get_mut(&id(2)).unwrap().fail = false;
                }
                cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 1_000);
                assert_eq!(
                    vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                    0,
                    "force={force}, owner={owner}"
                );
                assert_eq!(node.runtime.last_vote_epoch, 0);
            }

            let mut node = voting_node();
            let mut request = vote_request(4, 11, force);
            request.set_slot(500, true).unwrap(); // No configured owner to supersede.
            if force {
                node.runtime.peer_runtime.get_mut(&id(2)).unwrap().fail = false;
            }
            cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 1_000);
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                1
            );

            // A live primary can vote for its own established replica during
            // manual failover, while ordinary failure detection must refuse it.
            let mut node = voting_node();
            node.peers.get_mut(&id(4)).unwrap().replica_of = Some(id(1));
            let mut request = vote_request(4, 11, force);
            request.replica_of = Some(id(1));
            request.config_epoch = node.my_config_epoch;
            request.set_slot(2, false).unwrap();
            request.set_slot(1, true).unwrap();
            cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 1_000);
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                usize::from(force),
            );
        }
    }

    #[test]
    fn failover_requires_an_established_replica_and_preserves_higher_terms() {
        for invalid in ["unknown", "new-parent", "primary", "role-flags"] {
            let mut node = voting_node();
            let mut request = vote_request(4, 11, true);
            match invalid {
                "unknown" => request.sender = id(99),
                "new-parent" => request.replica_of = Some(id(3)),
                "primary" => request.sender = id(3),
                "role-flags" => request.flags = NODE_PRIMARY,
                _ => unreachable!(),
            }
            cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", request, 1_000);
            assert_eq!(
                vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
                0,
                "{invalid}"
            );
            assert_eq!(node.runtime.last_vote_epoch, 0);
            assert_eq!(node.peers[&id(4)].replica_of, Some(id(2)));
            assert!(node.peers[&id(3)].replica_of.is_none());
        }

        let mut node = voting_node();
        let mut stale_claim = vote_request(4, 20, true);
        stale_claim.set_slot(4, true).unwrap();
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", stale_claim, 1_000);
        let actions = cluster_bus_drain_actions(&mut node.as_view());
        assert_eq!(vote_count(&actions), 0);
        assert!(actions.contains(&ClusterBusAction::SaveConfig));
        assert_eq!(node.current_epoch, 20);
        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(4, 19, true),
            2_000,
        );
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            0
        );
        cluster_bus_on_message(
            &mut node.as_view(),
            "127.0.0.1",
            vote_request(4, 21, true),
            10_000,
        );
        assert_eq!(
            vote_count(&cluster_bus_drain_actions(&mut node.as_view())),
            1
        );
    }

    #[test]
    fn starting_an_election_persists_its_term_before_requesting_votes() {
        let mut candidate = voting_node();
        candidate.replica_of = Some(id(2));
        candidate.assigned_slots.clear();
        cluster_bus_start_manual_failover(
            &mut candidate.as_view(),
            ClusterFailoverMode::Force,
            1_000,
        )
        .unwrap();
        let actions = cluster_bus_drain_actions(&mut candidate.as_view());
        assert!(matches!(
            actions.first(),
            Some(ClusterBusAction::SaveConfig)
        ));
        assert!(actions.iter().any(|action| matches!(
            action,
            ClusterBusAction::Broadcast(message)
                if message.kind == ClusterBusMessageKind::FailoverAuthRequest
                    && message.current_epoch == 11
        )));
    }

    // Primary 1 never had a replica. Primary 2 has replicas 4 and 5,
    // primary 3 has lost replica 6. Only 4 should switch to 3.
    fn migration_node(local: u8) -> ClusterBusNode {
        let mut node = ClusterBusNode::new(id(local), id(2), "127.0.0.1".into(), 7000, 17000);
        node.replica_of = Some(id(2));
        node.node_timeout_ms = 60_000;
        node.current_epoch = 8;
        for n in 1..=6 {
            if n == local {
                continue;
            }
            let parent = match n {
                4 | 5 => Some(2),
                6 => Some(3),
                _ => None,
            };
            node.peers.insert(
                id(n),
                ClusterPeer {
                    node_id: id(n),
                    shard_id: id(parent.unwrap_or(n)),
                    replica_of: parent.map(id),
                    ip: "127.0.0.1".into(),
                    port: 7000 + u16::from(n),
                    bus_port: 17000 + u16::from(n),
                    hostname: None,
                    config_epoch: u64::from(n),
                    replication_offset: 10,
                    slots: if parent.is_none() {
                        BTreeSet::from([u16::from(n)])
                    } else {
                        BTreeSet::new()
                    },
                    auxiliary: BTreeMap::new(),
                },
            );
        }
        node.runtime.peer_runtime.entry(id(6)).or_default().fail = true;
        node
    }

    #[test]
    fn migration_waits_for_continuous_loss_and_moves_only_the_lowest_replica() {
        let mut node = migration_node(4);
        cluster_bus_tick(&mut node.as_view(), 100);
        node.runtime.peer_runtime.get_mut(&id(6)).unwrap().fail = false;
        cluster_bus_tick(&mut node.as_view(), 5_000);
        node.runtime.peer_runtime.get_mut(&id(6)).unwrap().fail = true;
        cluster_bus_tick(&mut node.as_view(), 5_100);
        cluster_bus_tick(&mut node.as_view(), 10_100);
        assert_eq!(node.replica_of, Some(id(2)));
        cluster_bus_tick(&mut node.as_view(), 10_101);
        assert_eq!(node.replica_of, Some(id(3)));
        assert_eq!(node.shard_id, id(3));
        assert!(node.assigned_slots.is_empty());
        assert_eq!(node.current_epoch, 8);
        cluster_bus_tick(&mut node.as_view(), 20_000);
        let actions = cluster_bus_drain_actions(&mut node.as_view());
        let upstreams: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                ClusterBusAction::ReplicatePrimary { primary_id, .. } => Some(primary_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(upstreams, [id(3)]);
        let mut other = migration_node(5);
        for now in [100, 5_101] {
            cluster_bus_tick(&mut other.as_view(), now);
        }
        assert_eq!(other.replica_of, Some(id(2)));
    }

    #[test]
    fn a_failed_lower_id_still_wins_the_migration_tie_until_detached() {
        for confirmed in [false, true] {
            let mut node = migration_node(5);
            // Even without 4, both 5 and 7 are healthy so the barrier permits
            // a move. Only the ID comparison keeps 5 from volunteering.
            let mut extra = node.peers[&id(4)].clone();
            extra.node_id = id(7);
            extra.port = 7007;
            extra.bus_port = 17007;
            node.peers.insert(id(7), extra);
            let health = node.runtime.peer_runtime.entry(id(4)).or_default();
            health.pfail = !confirmed;
            health.fail = confirmed;
            for now in [1, 6_000] {
                cluster_bus_tick(&mut node.as_view(), now);
            }
            assert_eq!(node.replica_of, Some(id(2)));
            node.peers.remove(&id(4));
            node.runtime.peer_runtime.remove(&id(4));
            cluster_bus_tick(&mut node.as_view(), 6_001);
            assert_eq!(node.replica_of, Some(id(2)));
            cluster_bus_tick(&mut node.as_view(), 11_002);
            assert_eq!(node.replica_of, Some(id(3)));
        }
    }

    #[test]
    fn migration_respects_barrier_cluster_health_and_slot_handoffs() {
        for reason in [
            "disabled", "barrier", "down", "timeout", "handoff", "no-slots", "election",
        ] {
            let mut node = migration_node(4);
            for now in [1, 6_000] {
                let mut view = node.as_view();
                match reason {
                    "disabled" => view.allow_replica_migration = false,
                    "barrier" => view.migration_barrier = 2,
                    "down" => view.cluster_down = true,
                    "timeout" => view.runtime.peer_runtime.entry(id(5)).or_default().pfail = true,
                    "handoff" => {
                        view.importing_slots_from.insert(1, id(1));
                    }
                    "no-slots" => view.peers.get_mut(&id(3)).unwrap().slots.clear(),
                    "election" => view.runtime.election.active = true,
                    _ => unreachable!(),
                }
                cluster_bus_tick(&mut view, now);
            }
            assert_eq!(node.replica_of, Some(id(2)), "{reason}");
        }
    }

    #[test]
    fn higher_epoch_takeover_reparents_replicas_but_respects_disabled_resharding() {
        for (allow, takeover, expected) in [(true, false, 3), (false, true, 3), (false, false, 2)] {
            let mut node = migration_node(4);
            let claims = if takeover {
                BTreeSet::from([2])
            } else {
                BTreeSet::from([2, 3])
            };
            let mut view = node.as_view();
            view.allow_replica_migration = allow;
            reconcile_slots_for_primary(&mut view, &id(3), 1, &claims, None);
            assert_eq!(*view.replica_of, Some(id(2)));
            assert!(view.peers[&id(2)].slots.contains(&2));
            assert!(reconcile_slots_for_primary(
                &mut view,
                &id(3),
                9,
                &claims,
                None
            ));
            assert_eq!(*view.replica_of, Some(id(expected)));
            assert_eq!(*view.shard_id, id(expected));
            assert!(view.peers[&id(2)].slots.is_empty());
            assert!(view.peers[&id(3)].slots.contains(&2));
        }
    }

    #[test]
    fn importing_is_manual_and_an_announced_demotion_collapses_the_chain() {
        let mut node = migration_node(4);
        node.importing_slots_from.insert(2, id(2));
        let claims = BTreeSet::from([2, 3]);
        reconcile_slots_for_primary(&mut node.as_view(), &id(3), 9, &claims, None);
        assert!(node.peers[&id(2)].slots.contains(&2));
        assert!(!node.peers[&id(3)].slots.contains(&2));
        assert_eq!(node.importing_slots_from[&2], id(2));
        assert_eq!(node.replica_of, Some(id(2)));
        node.importing_slots_from.clear();

        let mut former = ClusterBusNode::new(id(2), id(3), "127.0.0.1".into(), 7002, 17002);
        former.replica_of = Some(id(3));
        let heartbeat = build_gossip_message(
            &mut former.as_view(),
            ClusterBusMessageKind::Pong,
            None,
            20,
            0,
        );
        cluster_bus_on_message(&mut node.as_view(), "127.0.0.1", heartbeat, 20);
        assert_eq!(node.replica_of, Some(id(3)));
        assert_eq!(node.shard_id, id(3));
        assert_eq!(node.peers[&id(5)].replica_of, Some(id(3)));
        assert_eq!(node.peers[&id(5)].shard_id, id(3));
        assert!(node.runtime.pending_actions.iter().any(|a| matches!(
            a, ClusterBusAction::ReplicatePrimary { primary_id, .. } if primary_id == &id(3)
        )));
    }

    #[test]
    fn meet_gossip_converges_and_roundtrips_wire_codec() {
        let mut a = ClusterBusNode::new(id(1), id(101), "127.0.0.1".into(), 7001, 17001);
        let mut b = ClusterBusNode::new(id(2), id(102), "127.0.0.1".into(), 7002, 17002);
        let mut c = ClusterBusNode::new(id(3), id(103), "127.0.0.1".into(), 7003, 17003);
        a.assigned_slots.insert(0);
        a.my_config_epoch = 1;
        a.current_epoch = 1;
        b.assigned_slots.insert(1);
        b.my_config_epoch = 2;
        b.current_epoch = 2;
        c.assigned_slots.insert(2);
        c.my_config_epoch = 3;
        c.current_epoch = 3;

        // A meets B, B meets C -> gossip should converge all 3 into full mesh!
        cluster_bus_meet(&mut a.as_view(), "127.0.0.1".into(), 7002, 17002, 1_000);
        cluster_bus_meet(&mut b.as_view(), "127.0.0.1".into(), 7003, 17003, 1_000);

        let mut nodes = [a, b, c];
        for tick in 0..20u64 {
            let now = 1_000 + tick * 200;
            let mut in_flight: Vec<(usize, String, Vec<u8>)> = Vec::new();
            for idx in 0..3 {
                cluster_bus_tick(&mut nodes[idx].as_view(), now);
                let actions = cluster_bus_drain_actions(&mut nodes[idx].as_view());
                for act in actions {
                    match act {
                        ClusterBusAction::Send {
                            bus_port, message, ..
                        } => {
                            let wire =
                                encode_cluster_bus_frame(&message).expect("encode bus frame");
                            if let Some(dst) = nodes.iter().position(|n| n.bus_port == bus_port) {
                                in_flight.push((dst, nodes[idx].ip.clone(), wire));
                            }
                        }
                        ClusterBusAction::Broadcast(message) => {
                            let wire =
                                encode_cluster_bus_frame(&message).expect("encode broadcast");
                            for dst in 0..3 {
                                if dst != idx {
                                    in_flight.push((dst, nodes[idx].ip.clone(), wire.clone()));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            for (dst, src_ip, wire) in in_flight {
                let (decoded, consumed) = parse_cluster_bus_frame(&wire)
                    .expect("valid wire frame")
                    .expect("complete wire frame");
                assert_eq!(consumed, wire.len());
                cluster_bus_on_message(&mut nodes[dst].as_view(), &src_ip, decoded, now + 10);
            }
        }

        for n in &nodes {
            assert_eq!(
                n.peers.len(),
                2,
                "node {} did not converge full mesh",
                n.node_id
            );
            assert!(n.runtime.stats.total_sent() > 0);
            assert!(n.runtime.stats.total_received() > 0);
        }
    }

    #[test]
    fn forget_blacklist_prevents_gossip_reintroduction_for_60s() {
        let mut a = ClusterBusNode::new(id(1), id(101), "127.0.0.1".into(), 7001, 17001);
        a.runtime.forget_node(&id(9), 1_000);
        assert!(a.runtime.is_forgotten(&id(9), 1_000));
        assert!(a.runtime.is_forgotten(&id(9), 60_999));
        assert!(!a.runtime.is_forgotten(&id(9), 61_000));
    }
}
