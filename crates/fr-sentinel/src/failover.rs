#![forbid(unsafe_code)]

use crate::{
    FailoverState, INFO_PERIOD_MS, InstanceFlags, LinkStatus, PING_PERIOD_MS,
    SentinelRedisInstance, SentinelState,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlaveScore {
    pub key: String,
    pub priority: u32,
    pub repl_offset: u64,
    pub runid: Option<String>,
    pub is_connected: bool,
    pub master_link_up: bool,
}

impl SlaveScore {
    pub fn from_instance(key: &str, slave: &SentinelRedisInstance) -> Self {
        let master_link_up = slave.slave_master_link_status == LinkStatus::Up; // ubs:ignore - enum status comparison, not a secret
        Self {
            key: key.to_string(),
            priority: slave.slave_priority,
            repl_offset: slave.slave_repl_offset,
            runid: slave.runid.clone(),
            is_connected: !slave.link.disconnected,
            master_link_up,
        }
    }
}

pub fn select_slave(master: &SentinelRedisInstance) -> Option<String> {
    select_slave_at(master, 0, PING_PERIOD_MS, INFO_PERIOD_MS)
}

#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn select_slave_at(
    master: &SentinelRedisInstance,
    now_ms: u64,
    ping_period_ms: u64,
    info_period_ms: u64,
) -> Option<String> {
    let mut best = None;
    for (key, slave) in &master.slaves {
        if !is_slave_eligible(master, slave, now_ms, ping_period_ms, info_period_ms) {
            continue;
        }
        match best {
            Some((_, current))
                if compare_slave_instances(slave, current) != std::cmp::Ordering::Less => {} // ubs:ignore - rank ordering comparison, not a secret
            _ => best = Some((key, slave)),
        }
    }
    best.map(|(key, _)| key.clone())
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_select_slave_sort_all_reference(
    master: &SentinelRedisInstance,
    now_ms: u64,
    ping_period_ms: u64,
    info_period_ms: u64,
) -> Option<String> {
    let mut candidates: Vec<SlaveScore> = master
        .slaves
        .iter()
        .filter(|(_, slave)| {
            is_slave_eligible(master, slave, now_ms, ping_period_ms, info_period_ms)
        })
        .map(|(key, slave)| SlaveScore::from_instance(key, slave))
        .collect();

    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by(compare_slaves);

    Some(candidates[0].key.clone())
}

fn is_slave_eligible(
    master: &SentinelRedisInstance,
    slave: &SentinelRedisInstance,
    now_ms: u64,
    ping_period_ms: u64,
    info_period_ms: u64,
) -> bool {
    if slave.is_s_down() || slave.is_o_down() {
        return false;
    }
    if slave.link.disconnected {
        return false;
    }
    if slave.slave_priority == 0 {
        return false;
    }
    if !slave.flags.contains(InstanceFlags::SLAVE) {
        return false;
    }

    if now_ms.saturating_sub(slave.link.last_avail_time) > ping_period_ms.saturating_mul(5) {
        return false;
    }

    let info_validity_time = if master.flags.contains(InstanceFlags::S_DOWN) {
        ping_period_ms.saturating_mul(5)
    } else {
        info_period_ms.saturating_mul(3)
    };
    if now_ms.saturating_sub(slave.info_refresh) > info_validity_time {
        return false;
    }

    let mut max_master_down_time = master.down_after_period.saturating_mul(10);
    if master.flags.contains(InstanceFlags::S_DOWN) {
        max_master_down_time =
            max_master_down_time.saturating_add(now_ms.saturating_sub(master.s_down_since_time));
    }
    slave.master_link_down_time <= max_master_down_time
}

#[cfg(feature = "bench-reference")]
fn compare_slaves(a: &SlaveScore, b: &SlaveScore) -> std::cmp::Ordering {
    if a.priority != b.priority {
        return a.priority.cmp(&b.priority);
    }

    if a.repl_offset != b.repl_offset {
        return b.repl_offset.cmp(&a.repl_offset);
    }

    match (&a.runid, &b.runid) {
        (Some(ra), Some(rb)) => cmp_ascii_case_insensitive(ra, rb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn compare_slave_instances(
    a: &SentinelRedisInstance,
    b: &SentinelRedisInstance,
) -> std::cmp::Ordering {
    if a.slave_priority != b.slave_priority {
        return a.slave_priority.cmp(&b.slave_priority);
    }

    if a.slave_repl_offset != b.slave_repl_offset {
        return b.slave_repl_offset.cmp(&a.slave_repl_offset);
    }

    match (&a.runid, &b.runid) {
        (Some(ra), Some(rb)) => cmp_ascii_case_insensitive(ra, rb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

fn cmp_ascii_case_insensitive(left: &str, right: &str) -> std::cmp::Ordering {
    for (left_byte, right_byte) in left.bytes().zip(right.bytes()) {
        let ordering = left_byte
            .to_ascii_lowercase()
            .cmp(&right_byte.to_ascii_lowercase());
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverEvent {
    StartFailover,
    SlaveSelected(String),
    SlaveofNoOneSent,
    PromotionConfirmed,
    ReconfigurationComplete,
    Timeout,
    Abort(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverContext {
    pub promoted_slave_key: Option<String>,
    pub slaves_to_reconfig: Vec<String>,
    pub slaves_reconfigured: Vec<String>,
}

impl Default for FailoverContext {
    fn default() -> Self {
        Self::new()
    }
}

impl FailoverContext {
    pub fn new() -> Self {
        Self {
            promoted_slave_key: None,
            slaves_to_reconfig: Vec::new(),
            slaves_reconfigured: Vec::new(),
        }
    }
}

pub fn advance_failover_state(
    master: &mut SentinelRedisInstance,
    event: FailoverEvent,
    ctx: &mut FailoverContext,
    now: u64,
) -> FailoverState {
    let current = master.failover_state;
    let next = match (current, event) {
        (FailoverState::None, FailoverEvent::StartFailover) => {
            master.pending_client_reconfig = None;
            master.failover_start_time = now;
            master.failover_state_change_time = now;
            FailoverState::WaitStart
        }

        (
            FailoverState::WaitStart | FailoverState::SelectSlave,
            FailoverEvent::SlaveSelected(key),
        ) => {
            if promote_selected_slave(master, &key, ctx) {
                master.failover_state_change_time = now;
                FailoverState::SendSlaveofNoone
            } else {
                current
            }
        }

        (FailoverState::SendSlaveofNoone, FailoverEvent::SlaveofNoOneSent) => {
            master.failover_state_change_time = now;
            FailoverState::WaitPromotion
        }

        (FailoverState::WaitPromotion, FailoverEvent::PromotionConfirmed) => {
            master.config_epoch = master.failover_epoch;
            master.failover_state_change_time = now;
            // The probe owns only this instance. Retain the confirmed endpoints
            // until the state-level tick can persist the new configuration and
            // queue the client callback once.
            master.pending_client_reconfig = master
                .promoted_slave
                .as_ref()
                .map(|promoted| (master.addr.clone(), promoted.addr.clone()));
            FailoverState::ReconfSlaves
        }

        (FailoverState::ReconfSlaves, FailoverEvent::ReconfigurationComplete) => {
            master.failover_state_change_time = now;
            FailoverState::UpdateConfig
        }

        (
            FailoverState::ReconfSlaves | FailoverState::UpdateConfig,
            FailoverEvent::Timeout | FailoverEvent::Abort(_),
        ) => current,

        (_, FailoverEvent::Timeout | FailoverEvent::Abort(_)) => {
            clear_aborted_failover(master, now);
            FailoverState::None
        }

        _ => current,
    };

    master.failover_state = next;
    next
}

fn promote_selected_slave(
    master: &mut SentinelRedisInstance,
    key: &str,
    ctx: &mut FailoverContext,
) -> bool {
    let Some(slave) = master.slaves.get_mut(key) else {
        return false;
    };
    slave.flags.insert(InstanceFlags::PROMOTED);
    master.promoted_slave = Some(Box::new(slave.clone()));
    ctx.promoted_slave_key = Some(key.to_string());
    ctx.slaves_to_reconfig = master
        .slaves
        .iter()
        .filter(|(candidate, slave)| {
            candidate.as_str() != key && !slave.flags.contains(InstanceFlags::S_DOWN)
        })
        .map(|(candidate, _)| candidate.clone())
        .collect();
    true
}

fn clear_aborted_failover(master: &mut SentinelRedisInstance, now: u64) {
    master.pending_client_reconfig = None;
    master.failover_state_change_time = now;
    master.flags.remove(InstanceFlags::FAILOVER_IN_PROGRESS);
    master.flags.remove(InstanceFlags::FORCE_FAILOVER);
    if let Some(promoted) = master.promoted_slave.as_mut() {
        promoted.flags.remove(InstanceFlags::PROMOTED);
    }
    for slave in master.slaves.values_mut() {
        slave.flags.remove(InstanceFlags::PROMOTED);
    }
    master.promoted_slave = None;
}

pub fn check_failover_timeout(master: &SentinelRedisInstance, now: u64) -> bool {
    if master.failover_state == FailoverState::None {
        return false;
    }
    let timeout_base = if master.failover_state == FailoverState::WaitStart
        || master.failover_state_change_time == 0
    {
        master.failover_start_time
    } else {
        master.failover_state_change_time
    };
    now.saturating_sub(timeout_base) > master.failover_timeout
}

pub fn should_start_failover(master: &SentinelRedisInstance, _is_leader: bool, now: u64) -> bool {
    if !master.is_o_down() {
        return false;
    }
    if master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS) {
        return false;
    }
    if master.failover_state != FailoverState::None {
        return false;
    }
    if master.failover_start_time != 0
        && now.saturating_sub(master.failover_start_time)
            < master.failover_timeout.saturating_mul(2)
    {
        return false;
    }
    true
}

pub fn generate_slaveof_command(master_ip: &str, master_port: u16) -> Vec<Vec<u8>> {
    vec![
        b"SLAVEOF".to_vec(),
        master_ip.as_bytes().to_vec(),
        master_port.to_string().into_bytes(),
    ]
}

pub fn generate_slaveof_no_one() -> Vec<Vec<u8>> {
    vec![b"SLAVEOF".to_vec(), b"NO".to_vec(), b"ONE".to_vec()]
}

pub fn track_slave_reconfiguration(
    ctx: &mut FailoverContext,
    slave_key: &str,
    status: ReconfigStatus,
) {
    match status {
        ReconfigStatus::Sent => {}
        ReconfigStatus::InProgress => {}
        ReconfigStatus::Done => {
            if !ctx.slaves_reconfigured.contains(&slave_key.to_string()) {
                ctx.slaves_reconfigured.push(slave_key.to_string());
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconfigStatus {
    Sent,
    InProgress,
    Done,
}

pub fn is_reconfiguration_complete(ctx: &FailoverContext) -> bool {
    ctx.slaves_to_reconfig
        .iter()
        .all(|k| ctx.slaves_reconfigured.contains(k))
}

fn queue_confirmed_client_reconfiguration(state: &mut SentinelState, master_name: &str) {
    let Some((old_addr, new_addr)) = state.get_master_mut(master_name).and_then(|master| {
        let addrs = master.pending_client_reconfig.take()?;
        // A RESET or a newer hello can supersede the promotion before this tick.
        // Never redirect clients using an event from an obsolete topology.
        if !matches!(
            master.failover_state,
            FailoverState::ReconfSlaves | FailoverState::UpdateConfig
        ) || !sentinel_addr_eq(&master.addr, &addrs.0)
            || master
                .promoted_slave
                .as_ref()
                .is_none_or(|promoted| !sentinel_addr_eq(&promoted.addr, &addrs.1))
        {
            return None;
        }
        Some(addrs)
    }) else {
        return;
    };
    // Publish the confirmed configuration on disk before redirecting clients.
    // Automatic saves retain the usual warning on failure, as in Redis.
    state.flush_config_if_configured();
    let from_host = old_addr.announced_host(state.announce_hostnames);
    let to_host = new_addr.announced_host(state.announce_hostnames);
    state.queue_client_reconfig_script(
        master_name,
        "leader",
        "start",
        from_host,
        old_addr.port,
        to_host,
        new_addr.port,
    );
}

pub fn finalize_failover(
    state: &mut SentinelState,
    master_name: &str,
    ctx: &FailoverContext,
    now: u64,
) {
    queue_confirmed_client_reconfiguration(state, master_name);
    let current_epoch = state.current_epoch;
    let mut switched_addrs = None;
    if let Some(master) = state.get_master_mut(master_name)
        && let Some(ref promoted_key) = ctx.promoted_slave_key
        && let Some(promoted) = master.slaves.remove(promoted_key)
    {
        let old_addr = master.addr.clone();
        let new_addr = promoted.addr.clone();
        switched_addrs = Some((old_addr.clone(), new_addr.clone()));
        let mut slave_addrs: Vec<_> = master
            .slaves
            .values()
            .filter(|slave| !sentinel_addr_eq(&slave.addr, &new_addr))
            .map(|slave| slave.addr.clone())
            .collect();
        if !sentinel_addr_eq(&old_addr, &new_addr) {
            push_unique_addr(&mut slave_addrs, old_addr);
        }

        let quorum = master.quorum;
        let down_after_period = master.down_after_period;
        master.slaves.clear();
        master.addr = new_addr;
        master.runid = None;
        // A newer epoch-only hello can arrive while replicas reconfigure.
        // Finalizing the local topology must retain that configuration epoch.
        master.config_epoch = master.config_epoch.max(if master.failover_epoch == 0 {
            current_epoch
        } else {
            master.failover_epoch
        });
        master.flags = InstanceFlags::MASTER;
        master.leader = None;
        master.failover_state = FailoverState::None;
        master.failover_state_change_time = 0;
        master.failover_start_time = 0;
        master.promoted_slave = None;
        master.s_down_since_time = 0;
        master.o_down_since_time = 0;
        master.link.act_ping_time = now;
        master.link.last_ping_time = 0;
        master.link.last_avail_time = now;
        master.link.last_pong_time = now;
        master.role_reported_time = now;
        master.role_reported = crate::Role::Master;

        for addr in slave_addrs {
            let key = sentinel_slave_key(&addr);
            let slave = reset_slave_instance(&key, addr, quorum, down_after_period, now);
            master.slaves.insert(key, slave);
        }
    }
    if let Some((old_addr, new_addr)) = switched_addrs {
        let from_host = old_addr.announced_host(state.announce_hostnames);
        let to_host = new_addr.announced_host(state.announce_hostnames);
        state.queue_notification_script(
            master_name,
            "+switch-master",
            &format!(
                "{master_name} {from_host} {} {to_host} {}",
                old_addr.port, new_addr.port
            ),
        );
        state.flush_config_if_configured();
    }
}

fn sentinel_addr_eq(left: &crate::SentinelAddr, right: &crate::SentinelAddr) -> bool {
    left.port == right.port
        && (left.ip.eq_ignore_ascii_case(&right.ip)
            || left.hostname.eq_ignore_ascii_case(&right.hostname))
}

fn push_unique_addr(addrs: &mut Vec<crate::SentinelAddr>, addr: crate::SentinelAddr) {
    if !addrs
        .iter()
        .any(|existing| sentinel_addr_eq(existing, &addr))
    {
        addrs.push(addr);
    }
}

pub(crate) fn sentinel_slave_key(addr: &crate::SentinelAddr) -> String {
    format!("{}:{}", addr.hostname, addr.port)
}

pub(crate) fn reset_slave_instance(
    key: &str,
    addr: crate::SentinelAddr,
    quorum: u32,
    down_after_period: u64,
    now: u64,
) -> SentinelRedisInstance {
    let mut slave = SentinelRedisInstance::new_master(key, addr, quorum);
    slave.flags = InstanceFlags::SLAVE;
    slave.down_after_period = down_after_period;
    slave.initialize_created_link_state(now);
    slave
}

/// One socket operation fr-server performs on the sentinel's behalf: the
/// state machine above is pure, so every `SLAVEOF` it wants written to a real
/// instance comes out of [`failover_step`] as one of these, and the outcome is
/// folded back in through [`apply_failover_io_result`].
///
/// (frankenredis-rc-sentinel-failover) Before this existed the whole failover
/// module had no caller outside its own tests: a sentinel reached
/// `s_down,o_down` and then did nothing, and `SENTINEL FAILOVER` answered
/// NOGOODSLAVE against a healthy replica because replicas were discovered from
/// the master's INFO but never contacted, so `link.disconnected` never cleared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverIo {
    /// `SLAVEOF NO ONE` to the replica selected for promotion.
    PromoteReplica {
        master_name: String,
        replica_key: String,
        ip: String,
        port: u16,
    },
    /// `SLAVEOF <new_ip> <new_port>` to a replica that must follow the new
    /// master -- the remaining replicas during `ReconfSlaves`, and a former
    /// master that comes back reporting `role:master` after the failover.
    ReconfigureReplica {
        master_name: String,
        replica_key: String,
        ip: String,
        port: u16,
        new_ip: String,
        new_port: u16,
    },
}

/// Advance one master's failover by at most one state per call and return the
/// socket writes the server must perform. Mirrors `sentinelFailoverStateMachine`
/// plus `sentinelStartFailoverIfNeeded` in upstream sentinel.c, for the
/// single-sentinel case: the leader election is evaluated over the sentinels
/// this instance knows about with only its own vote, so a quorum that needs
/// peer votes does not start a failover here (that exchange is a separate
/// piece of work); `SENTINEL FAILOVER` (`FORCE_FAILOVER`) skips the election
/// exactly as upstream does.
///
/// Called once per probe tick, after the master and its replicas have been
/// probed, so `select_slave_at` sees fresh link and INFO state.
pub fn failover_step(state: &mut SentinelState, master_name: &str, now: u64) -> Vec<FailoverIo> {
    if state.tilt {
        return Vec::new();
    }
    queue_confirmed_client_reconfiguration(state, master_name);
    let my_runid = state.myid_hex();
    let epoch = state.current_epoch;
    let ping_period = state.debug_config.ping_period;
    let info_period = state.debug_config.info_period;
    let publish_period = state.debug_config.publish_period;
    let ask_period = state.debug_config.ask_period;
    let slave_reconf_timeout = state.debug_config.slave_reconf_timeout;
    let mut ios = Vec::new();
    let mut bump_epoch = None;
    let mut evaluate_election = false;
    let announce_hostnames = state.announce_hostnames;
    let mut finalize_ctx = None;
    let mut selected_promotion = None;
    let mut timed_out: Option<(&'static str, String)> = None;
    let mut pubsub_events: Vec<(&'static str, String)> = Vec::new();
    {
        let Some(master) = state.masters.get_mut(master_name) else {
            return ios;
        };
        crate::consensus::expire_peer_reports(master, now, ask_period);

        // Only an unconfirmed promotion can be abandoned. Once the new master
        // has been observed, a reconfiguration deadline finishes the switch;
        // forgetting that promotion would restore the obsolete topology.
        if check_failover_timeout(master, now)
            && !matches!(
                master.failover_state,
                FailoverState::ReconfSlaves | FailoverState::UpdateConfig
            )
        {
            let abort_event = match master.failover_state {
                FailoverState::WaitStart => "-failover-abort-not-elected",
                FailoverState::SelectSlave => "-failover-abort-no-good-slave",
                _ => "-failover-abort-slave-timeout",
            };
            let master_desc = format!(
                "master {} {} {}",
                master.name,
                master.addr.announced_host(announce_hostnames),
                master.addr.port
            );
            timed_out = Some((abort_event, master_desc));
            let mut ctx = FailoverContext::new();
            advance_failover_state(master, FailoverEvent::Timeout, &mut ctx, now);
        } else {
            if master.failover_state == FailoverState::None
                && should_start_failover(master, true, now)
            {
                // sentinelStartFailover: claim a new epoch and enter WaitStart. No
                // ballot is cast here; sentinelGetLeader casts it when the election
                // is evaluated below, so a candidate whose peers already back
                // someone else joins them instead of splitting the vote.
                let new_epoch = epoch.saturating_add(1);
                master.failover_epoch = new_epoch;
                master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
                let mut ctx = FailoverContext::new();
                advance_failover_state(master, FailoverEvent::StartFailover, &mut ctx, now);
                // failover_start_time is the base of the election timeout and of
                // the 2 x failover-timeout backoff before the next attempt;
                // sentinelStartFailover offsets it by a per-sentinel delay so the
                // losers of one election do not all retry in the same second.
                master.failover_start_time = crate::commands::sentinel_failover_start_time(
                    now,
                    new_epoch,
                    master_name,
                    &my_runid,
                );
                bump_epoch = Some(new_epoch);
                pubsub_events.push(("+new-epoch", new_epoch.to_string()));
                pubsub_events.push((
                    "+try-failover",
                    format!(
                        "master {} {} {}",
                        master.name,
                        master.addr.announced_host(announce_hostnames),
                        master.addr.port
                    ),
                ));
            }

            match master.failover_state {
                FailoverState::None => {
                    // Repair both a former master and a replica still following
                    // an obsolete primary. Respect upstream's distinct grace
                    // periods so a peer's promotion is not immediately undone.
                    let master_looks_sane = master.role_reported == crate::Role::Master
                        && !master.is_s_down()
                        && !master.is_o_down()
                        && now.saturating_sub(master.info_refresh) < info_period.saturating_mul(2);
                    for (key, slave) in &master.slaves {
                        let (wait_time, changed_at) = match slave.role_reported {
                            crate::Role::Master => {
                                (publish_period.saturating_mul(4), slave.role_reported_time)
                            }
                            crate::Role::Slave if !replica_follows(slave, &master.addr) => {
                                (master.failover_timeout, slave.slave_conf_change_time)
                            }
                            _ => continue,
                        };
                        let most_recent_down = slave.s_down_since_time.max(slave.o_down_since_time);
                        let no_down_for_grace = most_recent_down == 0
                            || now.saturating_sub(most_recent_down) > wait_time;
                        let reconfiguration_pending =
                            (slave.flags.contains(InstanceFlags::RECONF_SENT)
                                || slave.flags.contains(InstanceFlags::RECONF_INPROG))
                                && now.saturating_sub(slave.slave_reconf_sent_time)
                                    <= slave_reconf_timeout;
                        if master_looks_sane
                            && !slave.flags.contains(InstanceFlags::PROMOTED)
                            && !slave.link.disconnected
                            && !slave.is_s_down()
                            && !slave.is_o_down()
                            && no_down_for_grace
                            && now.saturating_sub(changed_at) > wait_time
                            && !reconfiguration_pending
                        {
                            ios.push(FailoverIo::ReconfigureReplica {
                                master_name: master_name.to_string(),
                                replica_key: key.clone(),
                                ip: slave.addr.ip.clone(),
                                port: slave.addr.port,
                                new_ip: master.addr.ip.clone(),
                                new_port: master.addr.port,
                            });
                        }
                    }
                }
                FailoverState::WaitStart => {
                    // Needs the state, not just this master: the ballot is cast
                    // through sentinel_vote_leader. Evaluated once the borrow ends.
                    evaluate_election = true;
                }
                FailoverState::SelectSlave => {
                    if let Some(key) = select_slave_at(master, now, ping_period, info_period) {
                        let mut ctx = FailoverContext::new();
                        advance_failover_state(
                            master,
                            FailoverEvent::SlaveSelected(key),
                            &mut ctx,
                            now,
                        );
                        selected_promotion = master.promoted_slave.as_ref().map(|p| {
                            (
                                master.addr.announced_host(announce_hostnames).to_string(),
                                master.addr.port,
                                p.name.clone(),
                                p.addr.announced_host(announce_hostnames).to_string(),
                                p.addr.port,
                            )
                        });
                    } else {
                        // Upstream sentinel.c:5146-5148 (`sentinelFailoverSelectSlave`):
                        // abort immediately when no eligible replica exists rather than
                        // waiting for `failover_timeout`.
                        let master_desc = format!(
                            "master {} {} {}",
                            master.name,
                            master.addr.announced_host(announce_hostnames),
                            master.addr.port
                        );
                        timed_out = Some(("-failover-abort-no-good-slave", master_desc));
                        let mut ctx = FailoverContext::new();
                        advance_failover_state(
                            master,
                            FailoverEvent::Abort("no good slave".to_string()),
                            &mut ctx,
                            now,
                        );
                    }
                }
                FailoverState::SendSlaveofNoone => {
                    if let Some((replica_key, ip, port)) = master
                        .promoted_slave
                        .as_ref()
                        .map(|p| (p.name.clone(), p.addr.ip.clone(), p.addr.port))
                    {
                        ios.push(FailoverIo::PromoteReplica {
                            master_name: master_name.to_string(),
                            replica_key,
                            ip,
                            port,
                        });
                    }
                }
                FailoverState::WaitPromotion => {
                    // Confirmed by `apply_replica_probe` when the promoted replica's
                    // INFO reports role:master.
                }
                FailoverState::ReconfSlaves => {
                    if let Some((promoted_key, new_ip, new_port)) = master
                        .promoted_slave
                        .as_ref()
                        .map(|p| (p.name.clone(), p.addr.ip.clone(), p.addr.port))
                    {
                        // A lost acknowledgement cannot occupy a parallel-sync
                        // slot forever. As upstream does, leave that replica for
                        // the stable-topology repair path after this failover.
                        for slave in master.slaves.values_mut() {
                            if slave.flags.contains(InstanceFlags::RECONF_SENT)
                                && now.saturating_sub(slave.slave_reconf_sent_time)
                                    > slave_reconf_timeout
                            {
                                slave.flags.remove(InstanceFlags::RECONF_SENT);
                                slave.flags.insert(InstanceFlags::RECONF_DONE);
                            }
                        }
                        let promoted_reachable = master
                            .slaves
                            .get(&promoted_key)
                            .is_some_and(|slave| !slave.is_s_down());
                        let finish_on_timeout =
                            promoted_reachable && check_failover_timeout(master, now);
                        let parallel = usize::try_from(master.parallel_syncs.max(1)).unwrap_or(1);
                        let in_flight = master
                            .slaves
                            .values()
                            .filter(|s| {
                                (s.flags.contains(InstanceFlags::RECONF_SENT)
                                    || s.flags.contains(InstanceFlags::RECONF_INPROG))
                                    && !s.flags.contains(InstanceFlags::RECONF_DONE)
                            })
                            .count();
                        let mut budget = parallel.saturating_sub(in_flight);
                        let mut pending = false;
                        for (key, slave) in &master.slaves {
                            if *key == promoted_key
                                || slave.flags.contains(InstanceFlags::PROMOTED)
                                || slave.flags.contains(InstanceFlags::RECONF_DONE)
                            {
                                continue;
                            }
                            if !slave.is_s_down() {
                                pending = true;
                            }
                            // On the overall deadline, make a final best-effort
                            // attempt even outside the normal parallel budget.
                            if slave.link.disconnected
                                || slave.flags.contains(InstanceFlags::RECONF_SENT)
                                || (!finish_on_timeout
                                    && (slave.is_s_down()
                                        || slave.flags.contains(InstanceFlags::RECONF_INPROG)
                                        || budget == 0))
                            {
                                continue;
                            }
                            budget = budget.saturating_sub(1);
                            ios.push(FailoverIo::ReconfigureReplica {
                                master_name: master_name.to_string(),
                                replica_key: key.clone(),
                                ip: slave.addr.ip.clone(),
                                port: slave.addr.port,
                                new_ip: new_ip.clone(),
                                new_port,
                            });
                        }
                        if promoted_reachable && (!pending || finish_on_timeout) {
                            let master_desc = format!(
                                "master {} {} {}",
                                master.name,
                                master.addr.announced_host(announce_hostnames),
                                master.addr.port
                            );
                            if finish_on_timeout {
                                pubsub_events
                                    .push(("+failover-end-for-timeout", master_desc.clone()));
                            }
                            pubsub_events.push(("+failover-end", master_desc));
                            let mut ctx = FailoverContext::new();
                            advance_failover_state(
                                master,
                                FailoverEvent::ReconfigurationComplete,
                                &mut ctx,
                                now,
                            );
                        }
                    }
                }
                FailoverState::UpdateConfig => {
                    let mut ctx = FailoverContext::new();
                    ctx.promoted_slave_key = master.promoted_slave.as_ref().map(|p| p.name.clone());
                    finalize_ctx = Some(ctx);
                }
            }
        }
    }
    for (event_type, desc) in pubsub_events {
        // Every event pushed here (`+new-epoch`, `+try-failover`,
        // `+failover-end-for-timeout`, `+failover-end`) is LL_WARNING in
        // upstream sentinel.c and fires both local Pub/Sub and notification-script.
        state.queue_notification_script(master_name, event_type, &desc);
    }
    if let Some((abort_event, master_desc)) = timed_out {
        state.queue_notification_script(master_name, abort_event, &master_desc);
        return ios;
    }
    if let Some((old_host, old_port, slave_name, new_host, new_port)) = selected_promotion {
        let slave_desc = format!(
            "slave {slave_name} {new_host} {new_port} @ {master_name} {old_host} {old_port}"
        );
        state.queue_notification_script(master_name, "+selected-slave", &slave_desc);
        state.record_pubsub_event("+failover-state-send-slaveof-noone", &slave_desc);
    }
    if let Some(ctx) = finalize_ctx {
        finalize_failover(state, master_name, &ctx, now);
    }
    if let Some(new_epoch) = bump_epoch {
        state.current_epoch = new_epoch;
        state.flush_config_if_configured();
    }
    if evaluate_election {
        evaluate_wait_start(state, master_name, &my_runid, now);
    }
    ios
}

/// sentinelFailoverWaitStart: decide whether this sentinel leads the failover
/// it started. A forced failover (SENTINEL FAILOVER) skips the election.
/// Otherwise the ballot is cast here, as sentinelGetLeader does: for the
/// candidate the peers' replies already back in this epoch if there is one,
/// else for ourselves (a ballot already given to a peer that asked first
/// stands), and the election is won with a majority of the sentinels we know
/// about and at least `quorum` votes. A lost election is abandoned past the
/// election timeout; the backoff in should_start_failover spaces the retry.
fn evaluate_wait_start(state: &mut SentinelState, master_name: &str, my_runid: &str, now: u64) {
    let (forced, failover_epoch, quorum, sentinel_count, mut votes) = {
        let Some(master) = state.get_master(master_name) else {
            return;
        };
        if master.failover_state != FailoverState::WaitStart {
            return;
        }
        (
            master.flags.contains(InstanceFlags::FORCE_FAILOVER),
            master.failover_epoch,
            master.quorum,
            u32::try_from(master.sentinels.len())
                .unwrap_or(u32::MAX)
                .saturating_add(1),
            crate::consensus::peer_leader_votes(master)
                .into_iter()
                .filter(|vote| vote.epoch == state.current_epoch)
                .collect::<Vec<_>>(),
        )
    };
    // The ballot is cast even for a forced failover, as sentinelGetLeader runs
    // before upstream's forced check: a peer that asks for our vote while we
    // are promoting by operator request must not be handed it and start a
    // second failover of its own.
    let elected = {
        let mut counts: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        // A HELLO or a vote for another monitored master may have advanced the
        // global epoch since this attempt began. Redis then counts only peer
        // reports for that current epoch, while retaining its local ballot
        // for this master's failover epoch below.
        for vote in &votes {
            *counts.entry(vote.leader_runid.as_str()).or_insert(0) += 1;
        }
        let candidate = counts
            .iter()
            .max_by_key(|(_, count)| **count)
            .map_or_else(|| my_runid.to_string(), |(runid, _)| (*runid).to_string());
        let (ballot, ballot_epoch) = crate::commands::sentinel_vote_leader(
            state,
            master_name,
            failover_epoch,
            &candidate,
            now,
        );
        if let Some(leader) = ballot
            && ballot_epoch == failover_epoch
        {
            votes.push(crate::consensus::LeaderVote {
                voter_runid: my_runid.to_string(),
                leader_runid: leader,
                epoch: failover_epoch,
            });
        }
        crate::consensus::tally_leader_votes(my_runid, sentinel_count, quorum, votes.iter())
            .is_winner
    };
    let won = forced || elected;
    let announce_hostnames = state.announce_hostnames;
    let mut events: Vec<(&'static str, String)> = Vec::new();
    {
        let Some(master) = state.masters.get_mut(master_name) else {
            return;
        };
        let master_desc = format!(
            "master {} {} {}",
            master.name,
            master.addr.announced_host(announce_hostnames),
            master.addr.port
        );
        if won {
            master.failover_state = FailoverState::SelectSlave;
            master.failover_state_change_time = now;
            events.push(("+elected-leader", master_desc.clone()));
            events.push(("+failover-state-select-slave", master_desc));
        } else {
            let election_timeout = crate::ELECTION_TIMEOUT_MS.min(master.failover_timeout);
            if now.saturating_sub(master.failover_start_time) > election_timeout {
                let mut ctx = FailoverContext::new();
                advance_failover_state(
                    master,
                    FailoverEvent::Abort("election timeout".to_string()),
                    &mut ctx,
                    now,
                );
                events.push(("-failover-abort-not-elected", master_desc));
            }
        }
    }
    for (event_type, desc) in events {
        // Upstream sentinel.c:5128-5138 emits LL_WARNING for `+elected-leader`,
        // `+failover-state-select-slave`, and `-failover-abort-not-elected`.
        state.queue_notification_script(master_name, event_type, &desc);
    }
}

/// Fold the outcome of one [`FailoverIo`] back into the state machine. A
/// failed write changes nothing: the next tick re-issues it, which is the
/// retry loop upstream gets from `sentinelSendSlaveOf` being called again on
/// every `sentinelFailoverStateMachine` pass.
pub fn apply_failover_io_result(state: &mut SentinelState, io: &FailoverIo, ok: bool, now: u64) {
    if !ok {
        return;
    }
    let announce_hostnames = state.announce_hostnames;
    let mut event: Option<(&'static str, String)> = None;
    match io {
        FailoverIo::PromoteReplica { master_name, .. } => {
            if let Some(master) = state.masters.get_mut(master_name)
                && master.failover_state == FailoverState::SendSlaveofNoone
            {
                let mut ctx = FailoverContext::new();
                advance_failover_state(master, FailoverEvent::SlaveofNoOneSent, &mut ctx, now);
                if let Some(promoted) = master.promoted_slave.as_ref() {
                    event = Some((
                        "+failover-state-wait-promotion",
                        format!(
                            "slave {} {} {} @ {} {} {}",
                            promoted.name,
                            promoted.addr.announced_host(announce_hostnames),
                            promoted.addr.port,
                            master.name,
                            master.addr.announced_host(announce_hostnames),
                            master.addr.port
                        ),
                    ));
                }
            }
        }
        FailoverIo::ReconfigureReplica {
            master_name,
            replica_key,
            ..
        } => {
            if let Some(master) = state.masters.get_mut(master_name)
                && let Some(slave) = master.slaves.get_mut(replica_key)
            {
                slave.flags.insert(InstanceFlags::RECONF_SENT);
                slave.flags.remove(InstanceFlags::RECONF_INPROG);
                slave.flags.remove(InstanceFlags::RECONF_DONE);
                slave.slave_reconf_sent_time = now;
                event = Some((
                    "+slave-reconf-sent",
                    format!(
                        "slave {} {} {} @ {} {} {}",
                        slave.name,
                        slave.addr.announced_host(announce_hostnames),
                        slave.addr.port,
                        master.name,
                        master.addr.announced_host(announce_hostnames),
                        master.addr.port
                    ),
                ));
            }
        }
    }
    if let Some((event_type, desc)) = event {
        state.record_pubsub_event(event_type, &desc);
    }
}

/// Fold one replica's PING + INFO probe into its instance: link liveness, the
/// INFO-derived role/offset/priority/master fields, subjective-down, and the
/// two confirmations the failover machine waits for -- the promoted replica
/// reporting `role:master` (WaitPromotion -> ReconfSlaves) and a reconfigured
/// replica reporting the expected `master_host`/`master_port` followed by an
/// upstream link that is up (`RECONF_DONE`, or the end of a post-failover
/// repair when no failover is in flight).
/// `info == None` is a failed probe and marks the link disconnected.
pub fn apply_replica_probe(
    master: &mut SentinelRedisInstance,
    replica_key: &str,
    now: u64,
    info: Option<&str>,
) {
    apply_replica_probe_with_tilt(master, replica_key, now, info, false);
}

pub fn apply_replica_probe_with_tilt(
    master: &mut SentinelRedisInstance,
    replica_key: &str,
    now: u64,
    info: Option<&str>,
    in_tilt: bool,
) {
    let failover_state = master.failover_state;
    let master_addr = master.addr.clone();
    let promoted_addr = master.promoted_slave.as_ref().map(|p| p.addr.clone());
    let mut promotion_confirmed = false;
    {
        let Some(slave) = master.slaves.get_mut(replica_key) else {
            return;
        };
        let confirming = !in_tilt
            && (failover_state == FailoverState::WaitPromotion
                || slave.flags.contains(InstanceFlags::RECONF_SENT)
                || slave.flags.contains(InstanceFlags::RECONF_INPROG));
        let observed = info
            .filter(|_| confirming)
            .map(crate::health::parse_info_response);
        crate::health::record_ping_sent(&mut slave.link, now);
        match info {
            Some(info) => {
                crate::health::record_pong(&mut slave.link, now);
                crate::health::record_reconnect(&mut slave.link, now);
                crate::health::record_info_response(slave, info, now);
            }
            None => crate::health::record_disconnect(&mut slave.link),
        }
        // Upstream sentinel.c:2666, 5457: during TILT mode we still collect
        // link/INFO telemetry so healthy replicas don't go stale and falsely
        // trip +sdown when TILT ends, but we do not act on health/failover.
        if in_tilt {
            return;
        }
        let health = crate::health::evaluate_instance_health(slave, now);
        crate::health::apply_health_result(slave, &health, now);

        if failover_state == FailoverState::WaitPromotion
            && slave.flags.contains(InstanceFlags::PROMOTED)
            && observed
                .as_ref()
                .is_some_and(|info| info.role == Some(crate::Role::Master))
        {
            promotion_confirmed = true;
        }

        if let Some(observed) = observed
            && observed.role == Some(crate::Role::Slave)
            && (slave.flags.contains(InstanceFlags::RECONF_SENT)
                || slave.flags.contains(InstanceFlags::RECONF_INPROG))
        {
            let reconfiguring = matches!(
                failover_state,
                FailoverState::ReconfSlaves | FailoverState::UpdateConfig
            );
            let target = if reconfiguring {
                promoted_addr.as_ref()
            } else {
                Some(&master_addr)
            };
            if let Some(target) = target
                && observed.master_port == Some(target.port)
                && observed.master_host.as_deref().is_some_and(|host| {
                    host.eq_ignore_ascii_case(&target.ip)
                        || host.eq_ignore_ascii_case(&target.hostname)
                })
            {
                slave.flags.remove(InstanceFlags::RECONF_SENT);
                slave.flags.insert(InstanceFlags::RECONF_INPROG);
                // Reporting the new address only confirms SLAVEOF was applied.
                // Keep the parallel-sync slot until replication is connected.
                if observed.master_link_status == Some(true) {
                    slave.flags.remove(InstanceFlags::RECONF_INPROG);
                    if reconfiguring {
                        slave.flags.insert(InstanceFlags::RECONF_DONE);
                    }
                }
            }
        }
    }
    if promotion_confirmed {
        if let Some(snapshot) = master.slaves.get(replica_key).cloned() {
            master.promoted_slave = Some(Box::new(snapshot));
        }
        let mut ctx = FailoverContext::new();
        advance_failover_state(master, FailoverEvent::PromotionConfirmed, &mut ctx, now);
    }
}

fn replica_follows(slave: &SentinelRedisInstance, target: &crate::SentinelAddr) -> bool {
    slave.slave_master_port == Some(target.port)
        && slave.slave_master_host.as_deref().is_some_and(|host| {
            host.eq_ignore_ascii_case(&target.ip) || host.eq_ignore_ascii_case(&target.hostname)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SentinelAddr;

    fn make_master_with_slaves() -> SentinelRedisInstance {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);

        let slave1_addr = SentinelAddr::new("10.0.0.10", 6379);
        let mut slave1 = SentinelRedisInstance::new_master("10.0.0.10:6379", slave1_addr, 0);
        slave1.flags = InstanceFlags::SLAVE;
        slave1.slave_priority = 100;
        slave1.slave_repl_offset = 1000;
        slave1.runid = Some("slave1_runid".to_string());

        let slave2_addr = SentinelAddr::new("10.0.0.11", 6379);
        let mut slave2 = SentinelRedisInstance::new_master("10.0.0.11:6379", slave2_addr, 0);
        slave2.flags = InstanceFlags::SLAVE;
        slave2.slave_priority = 100;
        slave2.slave_repl_offset = 2000;
        slave2.runid = Some("slave2_runid".to_string());

        master.slaves.insert("10.0.0.10:6379".to_string(), slave1);
        master.slaves.insert("10.0.0.11:6379".to_string(), slave2);

        master
    }

    fn replica_info(master_ip: &str, master_port: u16, offset: u64, runid: &str) -> String {
        format!(
            "# Replication\r\nrole:slave\r\nmaster_host:{master_ip}\r\nmaster_port:{master_port}\r\nmaster_link_status:up\r\nmaster_link_down_since_seconds:-1\r\nslave_repl_offset:{offset}\r\nslave_priority:100\r\nrun_id:{runid}\r\n"
        )
    }

    fn master_info(runid: &str) -> String {
        format!("# Replication\r\nrole:master\r\nconnected_slaves:0\r\nrun_id:{runid}\r\n")
    }

    /// A monitored master with two discovered replicas that have been probed
    /// (connected, fresh INFO), the shape fr-server builds before a failover.
    fn monitored_master_with_probed_replicas(state: &mut SentinelState, now: u64) {
        state.monitor("m1", "10.0.0.1", 6379, 1).unwrap();
        let master = state.get_master_mut("m1").unwrap();
        master.down_after_period = 1_000;
        master.failover_timeout = 10_000;
        for (ip, offset, runid) in [
            ("10.0.0.10", 100u64, "a".repeat(40)),
            ("10.0.0.11", 200u64, "b".repeat(40)),
        ] {
            let key = format!("{ip}:6379");
            let mut slave = SentinelRedisInstance::new_master(&key, SentinelAddr::new(ip, 6379), 0);
            slave.flags = InstanceFlags::SLAVE;
            slave.down_after_period = 1_000;
            slave.initialize_created_link_state(now);
            master.slaves.insert(key.clone(), slave);
            apply_replica_probe(
                master,
                &key,
                now,
                Some(&replica_info("10.0.0.1", 6379, offset, &runid)),
            );
        }
    }

    /// Run `failover_step` the way fr-server's tick does, answering each I/O
    /// request as a live instance would: `SLAVEOF NO ONE` makes the promoted
    /// replica report role:master, `SLAVEOF ip port` makes a replica report
    /// that master. Returns the promoted key once the machine finalizes.
    fn drive_to_finalize(state: &mut SentinelState, start: u64) -> String {
        let mut promoted = None;
        for tick in 0..40u64 {
            let now = start + tick * 500;
            for io in failover_step(state, "m1", now) {
                match &io {
                    FailoverIo::PromoteReplica {
                        replica_key, ip, ..
                    } => {
                        promoted = Some(replica_key.clone());
                        apply_failover_io_result(state, &io, true, now);
                        let master = state.get_master_mut("m1").unwrap();
                        assert_eq!(master.failover_state, FailoverState::WaitPromotion);
                        apply_replica_probe(
                            master,
                            replica_key,
                            now,
                            Some(&master_info(&format!("{:0>40}", ip.replace('.', "")))),
                        );
                        assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
                    }
                    FailoverIo::ReconfigureReplica {
                        replica_key,
                        new_ip,
                        new_port,
                        ..
                    } => {
                        apply_failover_io_result(state, &io, true, now);
                        let master = state.get_master_mut("m1").unwrap();
                        assert!(
                            master.slaves[replica_key]
                                .flags
                                .contains(InstanceFlags::RECONF_SENT)
                        );
                        apply_replica_probe(
                            master,
                            replica_key,
                            now,
                            Some(&replica_info(new_ip, *new_port, 300, &"c".repeat(40))),
                        );
                    }
                }
            }
            let master = state.get_master("m1").unwrap();
            if master.failover_state == FailoverState::None
                && let Some(key) = promoted.as_deref()
            {
                return key.to_string();
            }
        }
        panic!(
            "failover did not finalize; state={:?}",
            state.get_master("m1").unwrap().failover_state
        );
    }

    fn drive_to_reconfiguration(state: &mut SentinelState, start: u64) -> String {
        {
            let master = state.get_master_mut("m1").unwrap();
            master.set_s_down(true, start);
            master.set_o_down(true, start);
        }
        for tick in 0..10u64 {
            let now = start + tick * 500;
            for io in failover_step(state, "m1", now) {
                if let FailoverIo::PromoteReplica { replica_key, .. } = &io {
                    apply_failover_io_result(state, &io, true, now);
                    let master = state.get_master_mut("m1").unwrap();
                    apply_replica_probe(
                        master,
                        replica_key,
                        now,
                        Some(&master_info(&"b".repeat(40))),
                    );
                    assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
                    return replica_key.clone();
                }
            }
        }
        panic!("failover did not reach replica reconfiguration");
    }

    fn add_third_replica(state: &mut SentinelState, now: u64) {
        let key = "10.0.0.12:6379";
        let mut slave =
            SentinelRedisInstance::new_master(key, SentinelAddr::new("10.0.0.12", 6379), 0);
        slave.flags = InstanceFlags::SLAVE;
        slave.down_after_period = 1_000;
        slave.initialize_created_link_state(now);
        let master = state.get_master_mut("m1").unwrap();
        master.slaves.insert(key.to_string(), slave);
        apply_replica_probe(
            master,
            key,
            now,
            Some(&replica_info("10.0.0.1", 6379, 50, &"c".repeat(40))),
        );
    }

    #[test]
    fn client_reconfiguration_starts_only_after_confirmed_promotion() {
        let mut state = SentinelState::new();
        let start = 50_000;
        monitored_master_with_probed_replicas(&mut state, start);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.client_reconfig_script = Some("/reconfigure".to_string());
            master.failover_state = FailoverState::SelectSlave;
            master.failover_state_change_time = start;
            master.failover_start_time = start;
            master.failover_epoch = 3;
            master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        }

        assert!(failover_step(&mut state, "m1", start + 1).is_empty());
        assert!(state.scripts_queue.is_empty(), "selection is not promotion");
        let promotion = failover_step(&mut state, "m1", start + 2)
            .into_iter()
            .next()
            .expect("promotion command");
        let FailoverIo::PromoteReplica { replica_key, .. } = &promotion else {
            panic!("expected SLAVEOF NO ONE");
        };
        apply_failover_io_result(&mut state, &promotion, true, start + 2);
        assert!(
            state.scripts_queue.is_empty(),
            "command ACK is not promotion"
        );

        let still_replica = replica_info("10.0.0.1", 6379, 200, &"b".repeat(40));
        for (now, info) in [
            (start + 3, None),
            (start + 4, Some(still_replica.as_str())),
            (start + 5, Some("# Server\r\n")),
        ] {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(master, replica_key, now, info);
            assert_eq!(master.failover_state, FailoverState::WaitPromotion);
            assert!(failover_step(&mut state, "m1", now).is_empty());
            assert!(state.scripts_queue.is_empty());
        }

        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(
                master,
                replica_key,
                start + 6,
                Some(&master_info(&"b".repeat(40))),
            );
            assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
        }
        assert!(
            state.scripts_queue.is_empty(),
            "callback waits for the tick"
        );
        let reconfiguration = failover_step(&mut state, "m1", start + 6);
        assert_eq!(state.scripts_queue.len(), 1);
        assert_eq!(
            state.scripts_queue[0].args,
            vec![
                "m1",
                "leader",
                "start",
                "10.0.0.1",
                "6379",
                "10.0.0.11",
                "6379"
            ]
        );

        for io in &reconfiguration {
            let FailoverIo::ReconfigureReplica {
                replica_key,
                new_ip,
                new_port,
                ..
            } = io
            else {
                panic!("expected replica reconfiguration");
            };
            apply_failover_io_result(&mut state, io, true, start + 7);
            apply_replica_probe(
                state.get_master_mut("m1").unwrap(),
                replica_key,
                start + 7,
                Some(&replica_info(new_ip, *new_port, 300, &"c".repeat(40))),
            );
        }
        // Repeated role:master probes must not requeue the confirmed event.
        apply_replica_probe(
            state.get_master_mut("m1").unwrap(),
            replica_key,
            start + 8,
            Some(&master_info(&"b".repeat(40))),
        );
        assert!(failover_step(&mut state, "m1", start + 8).is_empty());
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::UpdateConfig
        );
        assert!(failover_step(&mut state, "m1", start + 9).is_empty());
        assert_eq!(state.get_master("m1").unwrap().addr.ip, "10.0.0.11");
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::None
        );
        assert_eq!(state.scripts_queue.len(), 1, "no repeated or end callback");
        assert_eq!(state.scripts_queue[0].args[2], "start");
    }

    #[test]
    fn failover_callback_endpoints_follow_announce_hostnames() {
        for (announce_hostnames, from_host, to_host) in [
            (false, "10.0.0.1", "10.0.0.11"),
            (true, "old.example", "new.example"),
        ] {
            let mut state = SentinelState::new();
            state.announce_hostnames = announce_hostnames;
            let start = 50_000;
            monitored_master_with_probed_replicas(&mut state, start);
            {
                let master = state.get_master_mut("m1").unwrap();
                master.addr.hostname = "old.example".to_string();
                master.client_reconfig_script = Some("/reconfigure".to_string());
                master
                    .slaves
                    .get_mut("10.0.0.11:6379")
                    .unwrap()
                    .addr
                    .hostname = "new.example".to_string();
            }
            let promoted = drive_to_reconfiguration(&mut state, start);
            state.get_master_mut("m1").unwrap().notification_script = Some("/notify".to_string());
            let mut ctx = FailoverContext::new();
            ctx.promoted_slave_key = Some(promoted);
            finalize_failover(&mut state, "m1", &ctx, start + 5_000);
            assert_eq!(state.scripts_queue.len(), 2);
            assert_eq!(
                state.scripts_queue[0].args,
                vec!["m1", "leader", "start", from_host, "6379", to_host, "6379"]
            );
            let switch_description = format!("m1 {from_host} 6379 {to_host} 6379");
            assert_eq!(
                state.scripts_queue[1].args,
                vec!["+switch-master".to_string(), switch_description.clone()]
            );

            let mut observer = SentinelState::new();
            observer.announce_hostnames = announce_hostnames;
            observer.monitor("m1", "10.0.0.1", 6379, 1).unwrap();
            {
                let master = observer.get_master_mut("m1").unwrap();
                master.addr.hostname = "old.example".to_string();
                master.notification_script = Some("/notify".to_string());
                master.client_reconfig_script = Some("/reconfigure".to_string());
            }
            crate::discovery::apply_discovery_action(
                &mut observer,
                crate::discovery::DiscoveryAction::AddSentinel {
                    master_name: "m1".to_string(),
                    sentinel_key: "192.168.1.2:26379".to_string(),
                    addr: SentinelAddr::new("192.168.1.2", 26379),
                    runid: "c".repeat(40),
                    current_epoch: 3,
                    master_addr: SentinelAddr::new_with_ip("new.example", "10.0.0.11", 6379),
                    master_config_epoch: 3,
                },
                start,
            );
            assert_eq!(observer.scripts_queue.len(), 4);
            assert_eq!(observer.scripts_queue[0].args, vec!["+new-epoch", "3"]);
            assert_eq!(
                observer.scripts_queue[1].args,
                vec![
                    "+config-update-from".to_string(),
                    format!(
                        "sentinel {} 192.168.1.2 26379 @ m1 {from_host} 6379",
                        "c".repeat(40)
                    )
                ]
            );
            assert_eq!(
                observer.scripts_queue[2].args,
                vec!["+switch-master".to_string(), switch_description]
            );
            assert_eq!(
                observer.scripts_queue[3].args,
                vec![
                    "m1", "observer", "start", from_host, "6379", to_host, "6379"
                ]
            );
        }
    }

    #[test]
    fn sentinel_reset_discards_a_confirmed_but_unqueued_client_callback() {
        let mut state = SentinelState::new();
        let start = 50_000;
        monitored_master_with_probed_replicas(&mut state, start);
        state.get_master_mut("m1").unwrap().client_reconfig_script =
            Some("/reconfigure".to_string());
        let _ = drive_to_reconfiguration(&mut state, start);
        assert!(state.scripts_queue.is_empty());

        let reply = crate::commands::dispatch_sentinel_command(&mut state, &[b"RESET", b"m1"]);
        assert_eq!(reply, fr_protocol::RespFrame::Integer(1));
        assert!(failover_step(&mut state, "m1", start + 5_000).is_empty());
        assert!(state.scripts_queue.is_empty());
    }

    #[test]
    fn unconfirmed_promotion_never_redirects_clients_after_failure_or_abort() {
        for (acknowledged, abort) in [(false, false), (true, false), (true, true)] {
            let mut state = SentinelState::new();
            let start = 50_000;
            monitored_master_with_probed_replicas(&mut state, start);
            {
                let master = state.get_master_mut("m1").unwrap();
                master.client_reconfig_script = Some("/reconfigure".to_string());
                master.failover_state = FailoverState::SelectSlave;
                master.failover_state_change_time = start;
                master.failover_start_time = start;
                master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
            }
            assert!(failover_step(&mut state, "m1", start + 1).is_empty());
            assert!(state.scripts_queue.is_empty());
            let promotion = failover_step(&mut state, "m1", start + 2)
                .into_iter()
                .next()
                .expect("promotion command");
            apply_failover_io_result(&mut state, &promotion, acknowledged, start + 2);
            assert!(state.scripts_queue.is_empty());

            if abort {
                let mut ctx = FailoverContext::new();
                advance_failover_state(
                    state.get_master_mut("m1").unwrap(),
                    FailoverEvent::Abort("promotion cancelled".to_string()),
                    &mut ctx,
                    start + 3,
                );
            } else {
                assert!(failover_step(&mut state, "m1", start + 20_000).is_empty());
            }
            assert_eq!(
                state.get_master("m1").unwrap().failover_state,
                FailoverState::None
            );
            assert!(state.scripts_queue.is_empty(), "no start or abort callback");
            assert!(failover_step(&mut state, "m1", start + 20_001).is_empty());
            assert!(state.scripts_queue.is_empty());
        }
    }

    #[test]
    fn reconfiguration_waits_for_fresh_link_up_and_holds_parallel_sync_slot() {
        let mut state = SentinelState::new();
        let start = 1_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        add_third_replica(&mut state, start);
        drive_to_reconfiguration(&mut state, start);
        let now = start + 3_000;
        let ios = failover_step(&mut state, "m1", now);
        assert_eq!(ios.len(), 1, "parallel-syncs defaults to one");
        let FailoverIo::ReconfigureReplica {
            replica_key,
            new_ip,
            new_port,
            ..
        } = &ios[0]
        else {
            panic!("expected replica reconfiguration");
        };
        apply_failover_io_result(&mut state, &ios[0], true, now);
        let syncing = replica_info(new_ip, *new_port, 300, &"d".repeat(40))
            .replace("master_link_status:up", "master_link_status:down");
        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(master, replica_key, now + 1, Some(&syncing));
            let slave = &master.slaves[replica_key];
            assert!(slave.flags.contains(InstanceFlags::RECONF_INPROG));
            assert!(!slave.flags.contains(InstanceFlags::RECONF_SENT));
            assert!(!slave.flags.contains(InstanceFlags::RECONF_DONE));
        }
        assert!(
            failover_step(&mut state, "m1", now + 2).is_empty(),
            "an accepted SLAVEOF must not free the slot before synchronization"
        );
        {
            let master = state.get_master_mut("m1").unwrap();
            // Neither a failed probe nor incomplete INFO may use a cached Up
            // value to finish synchronization.
            master
                .slaves
                .get_mut(replica_key)
                .unwrap()
                .slave_master_link_status = LinkStatus::Up;
            apply_replica_probe(master, replica_key, now + 3, None);
            apply_replica_probe(
                master,
                replica_key,
                now + 4,
                Some(&format!(
                    "role:slave\nmaster_host:{new_ip}\nmaster_port:{new_port}\n"
                )),
            );
            assert!(
                master.slaves[replica_key]
                    .flags
                    .contains(InstanceFlags::RECONF_INPROG)
            );
            assert!(
                !master.slaves[replica_key]
                    .flags
                    .contains(InstanceFlags::RECONF_DONE)
            );
            apply_replica_probe(
                master,
                replica_key,
                now + 5,
                Some(&replica_info(new_ip, *new_port, 300, &"d".repeat(40))),
            );
            assert!(
                master.slaves[replica_key]
                    .flags
                    .contains(InstanceFlags::RECONF_DONE)
            );
        }
        let next = failover_step(&mut state, "m1", now + 6);
        assert_eq!(next.len(), 1);
        assert!(matches!(
            &next[0],
            FailoverIo::ReconfigureReplica { replica_key: other, .. } if other != replica_key
        ));
    }

    #[test]
    fn failed_or_roleless_probe_cannot_confirm_cached_promotion() {
        let mut master = make_master_with_slaves();
        let key = "10.0.0.11:6379";
        let mut ctx = FailoverContext::new();
        master.failover_state = FailoverState::SelectSlave;
        advance_failover_state(
            &mut master,
            FailoverEvent::SlaveSelected(key.to_string()),
            &mut ctx,
            1_000,
        );
        advance_failover_state(
            &mut master,
            FailoverEvent::SlaveofNoOneSent,
            &mut ctx,
            1_100,
        );
        master.slaves.get_mut(key).unwrap().role_reported = crate::Role::Master;
        apply_replica_probe(&mut master, key, 1_200, None);
        assert_eq!(master.failover_state, FailoverState::WaitPromotion);
        apply_replica_probe(&mut master, key, 1_300, Some("# Server\n"));
        assert_eq!(master.failover_state, FailoverState::WaitPromotion);
        apply_replica_probe(&mut master, key, 1_400, Some(&master_info(&"b".repeat(40))));
        assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
    }

    #[test]
    fn confirmed_promotion_survives_reconfiguration_and_config_update_deadlines() {
        let mut state = SentinelState::new();
        let start = 2_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        let promoted = drive_to_reconfiguration(&mut state, start);
        let (deadline, epoch) = {
            let master = state.get_master_mut("m1").unwrap();
            let mut ctx = FailoverContext::new();
            assert_eq!(
                advance_failover_state(master, FailoverEvent::Timeout, &mut ctx, start + 2_000),
                FailoverState::ReconfSlaves,
                "a confirmed promotion cannot be rolled back"
            );
            (
                master.failover_state_change_time + master.failover_timeout,
                master.failover_epoch,
            )
        };
        assert_eq!(failover_step(&mut state, "m1", deadline).len(), 1);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::ReconfSlaves,
            "the deadline is exclusive"
        );
        let final_attempt = failover_step(&mut state, "m1", deadline + 1);
        assert_eq!(final_attempt.len(), 1, "best-effort reconfiguration");
        {
            let master = state.get_master_mut("m1").unwrap();
            assert_eq!(master.failover_state, FailoverState::UpdateConfig);
            assert!(master.promoted_slave.is_some());
            assert!(master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS));
            let mut ctx = FailoverContext::new();
            assert_eq!(
                advance_failover_state(
                    master,
                    FailoverEvent::Abort("late timeout".to_string()),
                    &mut ctx,
                    deadline + 2,
                ),
                FailoverState::UpdateConfig
            );
        }
        failover_step(&mut state, "m1", deadline + 100_000);
        let master = state.get_master("m1").unwrap();
        assert_eq!(promoted, "10.0.0.11:6379");
        assert_eq!(master.addr.ip, "10.0.0.11");
        assert_eq!(master.config_epoch, epoch);
        assert_eq!(master.failover_state, FailoverState::None);
        assert!(master.slaves.contains_key("10.0.0.1:6379"));
    }

    #[test]
    fn reconfiguration_deadline_waits_for_live_promoted_primary_to_recover() {
        let mut state = SentinelState::new();
        let start = 3_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        let promoted = drive_to_reconfiguration(&mut state, start);
        let deadline = {
            let master = state.get_master_mut("m1").unwrap();
            master
                .slaves
                .get_mut(&promoted)
                .unwrap()
                .set_s_down(true, start + 2_000);
            assert!(
                !master.promoted_slave.as_ref().unwrap().is_s_down(),
                "the cloned promotion snapshot deliberately remains stale"
            );
            master.failover_state_change_time + master.failover_timeout + 1
        };
        failover_step(&mut state, "m1", deadline);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::ReconfSlaves
        );
        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(
                master,
                &promoted,
                deadline + 1,
                Some(&master_info(&"b".repeat(40))),
            );
        }
        failover_step(&mut state, "m1", deadline + 2);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::UpdateConfig
        );
        failover_step(&mut state, "m1", deadline + 3);
        assert_eq!(state.get_master("m1").unwrap().addr.ip, "10.0.0.11");
    }

    #[test]
    fn unanswered_reconfiguration_releases_parallel_slot_after_its_timeout() {
        let mut state = SentinelState::new();
        let start = 4_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        add_third_replica(&mut state, start);
        state.debug_config.slave_reconf_timeout = 100;
        drive_to_reconfiguration(&mut state, start);
        let now = start + 3_000;
        let first = failover_step(&mut state, "m1", now);
        assert_eq!(first.len(), 1);
        apply_failover_io_result(&mut state, &first[0], true, now);
        assert!(failover_step(&mut state, "m1", now + 100).is_empty());
        let next = failover_step(&mut state, "m1", now + 101);
        assert_eq!(next.len(), 1);
        assert_ne!(next[0], first[0]);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::ReconfSlaves
        );
    }

    #[test]
    fn returned_replica_following_old_primary_is_repaired_and_retried() {
        let mut state = SentinelState::new();
        let start = 5_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.set_s_down(true, start);
            master.set_o_down(true, start);
        }
        drive_to_finalize(&mut state, start);
        let returned = start + 60_000;
        let key = "10.0.0.10:6379";
        let old_primary = replica_info("10.0.0.1", 6379, 300, &"a".repeat(40));
        {
            let master = state.get_master_mut("m1").unwrap();
            crate::health::record_info_response(master, master_info(&"b".repeat(40)), returned);
            apply_replica_probe(master, key, returned, Some(&old_primary));
        }
        let grace = state.get_master("m1").unwrap().failover_timeout;
        assert!(failover_step(&mut state, "m1", returned + grace).is_empty());
        let now = returned + grace + 1;
        let first = failover_step(&mut state, "m1", now);
        assert_eq!(
            first,
            vec![FailoverIo::ReconfigureReplica {
                master_name: "m1".to_string(),
                replica_key: key.to_string(),
                ip: "10.0.0.10".to_string(),
                port: 6379,
                new_ip: "10.0.0.11".to_string(),
                new_port: 6379,
            }]
        );
        apply_failover_io_result(&mut state, &first[0], true, now);
        assert!(failover_step(&mut state, "m1", now + 1).is_empty());

        let retry = now + state.debug_config.slave_reconf_timeout + 1;
        {
            let master = state.get_master_mut("m1").unwrap();
            crate::health::record_info_response(master, master_info(&"b".repeat(40)), retry);
            apply_replica_probe(master, key, retry, Some(&old_primary));
            assert_eq!(master.slaves[key].slave_conf_change_time, returned);
        }
        assert_eq!(failover_step(&mut state, "m1", retry), first);
        apply_failover_io_result(&mut state, &first[0], true, retry);
        {
            let master = state.get_master_mut("m1").unwrap();
            let syncing = replica_info("10.0.0.11", 6379, 400, &"a".repeat(40))
                .replace("master_link_status:up", "master_link_status:down");
            apply_replica_probe(master, key, retry + 1, Some(&syncing));
            assert!(
                master.slaves[key]
                    .flags
                    .contains(InstanceFlags::RECONF_INPROG)
            );
            // A replica can change its configured primary again while syncing.
            // INPROG must not suppress a later repair forever.
            apply_replica_probe(master, key, retry + 2, Some(&old_primary));
            assert_eq!(master.slaves[key].slave_conf_change_time, retry + 2);
        }
        let changed = retry + 2;
        assert!(failover_step(&mut state, "m1", changed + grace).is_empty());
        let retry_changed = changed + grace + 1;
        {
            let master = state.get_master_mut("m1").unwrap();
            crate::health::record_info_response(
                master,
                master_info(&"b".repeat(40)),
                retry_changed,
            );
            apply_replica_probe(master, key, retry_changed, Some(&old_primary));
        }
        assert_eq!(failover_step(&mut state, "m1", retry_changed), first);
        apply_failover_io_result(&mut state, &first[0], true, retry_changed);
        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(
                master,
                key,
                retry_changed + 1,
                Some(&replica_info("10.0.0.11", 6379, 400, &"a".repeat(40))),
            );
        }
        assert!(failover_step(&mut state, "m1", retry_changed + 2).is_empty());
    }

    #[test]
    fn recently_recovered_replica_observes_topology_repair_grace() {
        let mut state = SentinelState::new();
        let start = 6_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        let key = "10.0.0.10:6379";
        let wrong_primary = replica_info("10.0.0.99", 6379, 100, &"a".repeat(40));
        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(master, key, start, Some(&wrong_primary));
            master
                .slaves
                .get_mut(key)
                .unwrap()
                .set_s_down(true, start + 2_000);
            apply_replica_probe(master, key, start + 2_100, Some(&wrong_primary));
            assert!(!master.slaves[key].is_s_down());
            assert_eq!(master.slaves[key].s_down_since_time, start + 2_000);
            crate::health::record_info_response(
                master,
                master_info(&"z".repeat(40)),
                start + 10_001,
            );
        }
        assert!(
            failover_step(&mut state, "m1", start + 10_001).is_empty(),
            "stable configuration alone cannot erase recent-down grace"
        );
        assert_eq!(failover_step(&mut state, "m1", start + 12_001).len(), 1);
    }

    #[test]
    fn single_sentinel_failover_step_promotes_reconfigures_and_finalizes_after_o_down() {
        let mut state = SentinelState::new();
        let t0 = 1_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        // Nothing happens while the master is healthy.
        assert!(failover_step(&mut state, "m1", t0 + 500).is_empty());
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::None
        );

        // The detector marks the master down (quorum 1: the self vote suffices).
        {
            let master = state.get_master_mut("m1").unwrap();
            master.set_s_down(true, t0 + 1_000);
            master.set_o_down(true, t0 + 1_000);
        }
        let epoch_before = state.current_epoch;
        let promoted = drive_to_finalize(&mut state, t0 + 1_500);

        // The higher replication offset wins, exactly as select_slave_at ranks.
        assert_eq!(promoted, "10.0.0.11:6379");
        assert_eq!(state.current_epoch, epoch_before + 1);
        let master = state.get_master("m1").unwrap();
        assert_eq!(master.addr.ip, "10.0.0.11");
        assert_eq!(master.addr.port, 6379);
        assert_eq!(master.failover_state, FailoverState::None);
        assert!(!master.is_o_down() && !master.is_s_down());
        assert!(!master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS));
        // The old master and the other replica are now this master's replicas.
        assert!(master.slaves.contains_key("10.0.0.1:6379"));
        assert!(master.slaves.contains_key("10.0.0.10:6379"));
        assert!(!master.slaves.contains_key("10.0.0.11:6379"));

        // The former master comes back still believing it is a master. It is
        // told to follow the new one only once the picture is stable: our
        // master answers INFO as a live master and the returned instance has
        // reported role:master for more than four publish periods
        // (sentinelMasterLooksSane plus the convert-to-slave grace).
        let returned = t0 + 60_000;
        {
            let master = state.get_master_mut("m1").unwrap();
            crate::health::record_info_response(master, master_info(&"b".repeat(40)), returned);
            apply_replica_probe(
                master,
                "10.0.0.1:6379",
                returned,
                Some(&master_info(&"d".repeat(40))),
            );
        }
        assert!(
            failover_step(&mut state, "m1", returned + 1_000).is_empty(),
            "no demotion inside the grace period"
        );
        let now = returned + crate::PUBLISH_PERIOD_MS * 4 + 1_000;
        {
            let master = state.get_master_mut("m1").unwrap();
            crate::health::record_info_response(master, master_info(&"b".repeat(40)), now);
            apply_replica_probe(
                master,
                "10.0.0.1:6379",
                now,
                Some(&master_info(&"d".repeat(40))),
            );
        }
        let ios = failover_step(&mut state, "m1", now);
        assert_eq!(
            ios,
            vec![FailoverIo::ReconfigureReplica {
                master_name: "m1".into(),
                replica_key: "10.0.0.1:6379".into(),
                ip: "10.0.0.1".into(),
                port: 6379,
                new_ip: "10.0.0.11".into(),
                new_port: 6379,
            }]
        );
        apply_failover_io_result(&mut state, &ios[0], true, now);
        // Once it reports following the new master the demotion is over and it
        // is not told again.
        {
            let master = state.get_master_mut("m1").unwrap();
            apply_replica_probe(
                master,
                "10.0.0.1:6379",
                now + 500,
                Some(&replica_info("10.0.0.11", 6379, 400, &"d".repeat(40))),
            );
        }
        assert!(failover_step(&mut state, "m1", now + 1_000).is_empty());
    }

    #[test]
    fn manual_failover_request_is_driven_to_finalize_without_o_down() {
        let mut state = SentinelState::new();
        let t0 = 5_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        // What cmd_failover leaves behind for a forced failover.
        {
            let master = state.get_master_mut("m1").unwrap();
            master.flags.insert(InstanceFlags::FORCE_FAILOVER);
            master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
            master.failover_state = FailoverState::WaitStart;
            master.failover_start_time = t0 + 400;
            master.failover_state_change_time = t0;
        }
        let promoted = drive_to_finalize(&mut state, t0);
        assert_eq!(promoted, "10.0.0.11:6379");
        assert_eq!(state.get_master("m1").unwrap().addr.ip, "10.0.0.11");
    }

    /// Without peer votes a quorum-2 failover starts, waits in WaitStart for
    /// an election it cannot win, and is abandoned at the election timeout
    /// without ever promoting anyone -- sentinelFailoverWaitStart's path.
    #[test]
    fn a_quorum_that_needs_peer_votes_waits_and_aborts_without_them() {
        let mut state = SentinelState::new();
        let t0 = 9_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            master.set_s_down(true, t0);
            master.set_o_down(true, t0);
        }
        assert!(failover_step(&mut state, "m1", t0 + 500).is_empty());
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::WaitStart
        );
        for tick in 1..20u64 {
            assert!(
                failover_step(&mut state, "m1", t0 + 500 + tick * 500).is_empty(),
                "no I/O may be requested while the election is open"
            );
            assert_ne!(
                state.get_master("m1").unwrap().failover_state,
                FailoverState::SelectSlave
            );
        }
        // Past ELECTION_TIMEOUT_MS (measured from the desynchronised start,
        // which may sit up to a second after the tick that started it) the
        // attempt is abandoned.
        assert!(
            failover_step(
                &mut state,
                "m1",
                t0 + 500 + crate::ELECTION_TIMEOUT_MS + 1_100
            )
            .is_empty()
        );
        let master = state.get_master("m1").unwrap();
        assert_eq!(master.failover_state, FailoverState::None);
        assert!(!master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS));
    }

    fn add_peer(master: &mut SentinelRedisInstance, ip: &str, runid: &str, now: u64) {
        let key = format!("{ip}:26379");
        let mut peer = SentinelRedisInstance::new_master(&key, SentinelAddr::new(ip, 26379), 0);
        peer.flags = InstanceFlags::SENTINEL;
        peer.initialize_created_link_state(now);
        peer.runid = Some(runid.to_string());
        master.sentinels.insert(key, peer);
    }

    #[test]
    fn split_votes_need_a_fresh_majority_after_peer_reports_expire() {
        use crate::consensus::{PeerReply, apply_peer_reply};

        let mut state = SentinelState::new();
        let myid = state.myid_hex();
        let t0 = 11_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            for (ip, runid) in [
                ("10.0.0.20", "e"),
                ("10.0.0.21", "f"),
                ("10.0.0.22", "g"),
                ("10.0.0.23", "h"),
            ] {
                add_peer(master, ip, &runid.repeat(40), t0);
            }
            master.set_s_down(true, t0);
            master.set_o_down(true, t0);
        }
        assert!(failover_step(&mut state, "m1", t0).is_empty());
        let epoch = state.current_epoch;
        let other = "f".repeat(40);
        for (key, leader) in [
            ("10.0.0.20:26379", &myid),
            ("10.0.0.21:26379", &other),
            ("10.0.0.22:26379", &other),
        ] {
            apply_peer_reply(
                &mut state,
                "m1",
                key,
                Some(PeerReply {
                    is_down: true,
                    leader: Some(leader.clone()),
                    leader_epoch: epoch,
                }),
                t0 + 100,
            );
        }
        // Two votes for each candidate cannot authorize either one: quorum is
        // two, but the majority of five known Sentinels is three.
        assert!(failover_step(&mut state, "m1", t0 + 200).is_empty());
        assert_eq!(state.masters["m1"].failover_state, FailoverState::WaitStart);

        let resumed = t0 + 100 + state.debug_config.ask_period * 5 + 1;
        apply_peer_reply(
            &mut state,
            "m1",
            "10.0.0.23:26379",
            Some(PeerReply {
                is_down: true,
                leader: Some(myid.clone()),
                leader_epoch: epoch,
            }),
            resumed,
        );
        state.tilt = true;
        assert!(failover_step(&mut state, "m1", resumed).is_empty());
        assert!(
            state.masters["m1"].sentinels["10.0.0.20:26379"]
                .leader
                .is_some()
        );
        state.tilt = false;
        assert!(failover_step(&mut state, "m1", resumed).is_empty());
        let master = &state.masters["m1"];
        assert_eq!(master.failover_state, FailoverState::WaitStart);
        assert_eq!(
            master.sentinels.len(),
            4,
            "silent peers still count toward the majority"
        );
        assert!(master.sentinels["10.0.0.20:26379"].leader.is_none());
        assert_eq!(master.leader.as_deref(), Some(myid.as_str()));
        assert_eq!(master.leader_epoch, epoch);

        // An answer from that same peer restores a live majority. The expired
        // copy must neither count early nor prevent a later valid election.
        apply_peer_reply(
            &mut state,
            "m1",
            "10.0.0.20:26379",
            Some(PeerReply {
                is_down: true,
                leader: Some(myid),
                leader_epoch: epoch,
            }),
            resumed + 1,
        );
        assert!(failover_step(&mut state, "m1", resumed + 1).is_empty());
        assert_eq!(
            state.masters["m1"].failover_state,
            FailoverState::SelectSlave
        );
        apply_replica_probe(
            state.get_master_mut("m1").unwrap(),
            "10.0.0.11:6379",
            resumed + 1,
            Some(&replica_info("10.0.0.1", 6379, 200, &"b".repeat(40))),
        );
        assert!(failover_step(&mut state, "m1", resumed + 2).is_empty());
        assert!(matches!(
            failover_step(&mut state, "m1", resumed + 3).as_slice(),
            [FailoverIo::PromoteReplica { replica_key, .. }] if replica_key == "10.0.0.11:6379"
        ));
    }

    #[test]
    fn peer_ballots_follow_global_epoch_while_local_vote_keeps_failover_epoch() {
        use crate::consensus::{PeerReply, apply_peer_reply, cast_vote};

        let mut state = SentinelState::new();
        let myid = state.myid_hex();
        let t0 = 12_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            add_peer(master, "10.0.0.20", &"e".repeat(40), t0);
            add_peer(master, "10.0.0.21", &"f".repeat(40), t0);
            master.set_s_down(true, t0);
            master.set_o_down(true, t0);
        }
        assert!(failover_step(&mut state, "m1", t0).is_empty());
        let failover_epoch = state.current_epoch;
        state.monitor("m2", "10.1.0.1", 6379, 1).unwrap();
        assert!(cast_vote(&mut state, "m2", "other-candidate", failover_epoch + 1).is_some());
        let current_epoch = state.current_epoch;
        for (key, leader_epoch) in [
            ("10.0.0.20:26379", failover_epoch),
            ("10.0.0.21:26379", current_epoch + 1),
        ] {
            apply_peer_reply(
                &mut state,
                "m1",
                key,
                Some(PeerReply {
                    is_down: true,
                    leader: Some(myid.clone()),
                    leader_epoch,
                }),
                t0 + 100,
            );
        }
        assert!(failover_step(&mut state, "m1", t0 + 200).is_empty());
        assert_eq!(state.masters["m1"].failover_state, FailoverState::WaitStart);
        assert_eq!(state.current_epoch, current_epoch);

        // Redis counts the fresh current-epoch peer vote together with the
        // stored local vote for this master's still-active failover attempt.
        apply_peer_reply(
            &mut state,
            "m1",
            "10.0.0.20:26379",
            Some(PeerReply {
                is_down: true,
                leader: Some(myid.clone()),
                leader_epoch: current_epoch,
            }),
            t0 + 300,
        );
        assert!(failover_step(&mut state, "m1", t0 + 301).is_empty());
        let master = &state.masters["m1"];
        assert_eq!(master.failover_state, FailoverState::SelectSlave);
        assert_eq!(master.failover_epoch, failover_epoch);
        assert_eq!(master.leader_epoch, failover_epoch);
        assert_eq!(master.leader.as_deref(), Some(myid.as_str()));
    }

    #[test]
    fn healthy_master_expires_remote_ballots_without_erasing_restart_vote() {
        use crate::consensus::{PeerReply, apply_peer_reply, cast_vote};

        let mut state = SentinelState::new();
        let myid = state.myid_hex();
        let t0 = 10_000;
        state.monitor("m1", "10.0.0.1", 6379, 2).unwrap();
        assert_eq!(cast_vote(&mut state, "m1", &myid, 7), Some(myid.clone()));
        add_peer(
            state.get_master_mut("m1").unwrap(),
            "10.0.0.20",
            &"e".repeat(40),
            t0,
        );
        apply_peer_reply(
            &mut state,
            "m1",
            "10.0.0.20:26379",
            Some(PeerReply {
                is_down: true,
                leader: Some(myid.clone()),
                leader_epoch: 7,
            }),
            t0,
        );
        let before = crate::format_sentinel_config(&state);
        let deadline = t0 + state.debug_config.ask_period * 5;
        state.record_peer_pong("10.0.0.20:26379", t0, deadline);
        assert!(failover_step(&mut state, "m1", deadline + 1).is_empty());
        let master = &state.masters["m1"];
        assert!(!master.is_s_down());
        let peer = &master.sentinels["10.0.0.20:26379"];
        assert_eq!(peer.link.last_pong_time, deadline);
        assert!(!peer.flags.contains(InstanceFlags::MASTER_DOWN));
        assert!(
            peer.leader.is_none(),
            "PING health must not refresh a master-down report"
        );
        assert_eq!(master.leader.as_deref(), Some(myid.as_str()));
        assert_eq!(crate::format_sentinel_config(&state), before);

        let mut restarted = SentinelState::new();
        crate::parse_sentinel_config(&mut restarted, &before).unwrap();
        assert_eq!(restarted.masters["m1"].leader_epoch, 7);
        assert!(cast_vote(&mut restarted, "m1", "different-candidate", 7).is_none());
    }

    /// (frankenredis-rc-sentinel-peer-votes) Three sentinels, quorum 2: this
    /// one sees the master S_DOWN, asks its two peers, their down answers make
    /// O_DOWN, the failover starts in a new epoch, the peers' ballots for us
    /// win the election, and the machine proceeds to promote a replica.
    #[test]
    fn peer_votes_reach_o_down_and_elect_this_sentinel_leader() {
        use crate::consensus::{PeerReply, apply_peer_reply, peer_asks};
        let mut state = SentinelState::new();
        let myid = state.myid_hex();
        let t0 = 11_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            add_peer(master, "10.0.0.20", &"e".repeat(40), t0);
            add_peer(master, "10.0.0.21", &"f".repeat(40), t0);
        }
        // Nothing is asked while the master looks healthy.
        assert!(peer_asks(&state, "m1", t0 + 1_000).is_empty());

        state
            .get_master_mut("m1")
            .unwrap()
            .set_s_down(true, t0 + 1_000);
        let asks = peer_asks(&state, "m1", t0 + 1_500);
        assert_eq!(asks.len(), 2);
        assert!(asks.iter().all(|ask| ask.runid_arg == "*"), "{asks:?}");
        assert!(asks.iter().all(|ask| ask.master_port == 6379));
        for ask in &asks {
            apply_peer_reply(
                &mut state,
                "m1",
                &ask.sentinel_key,
                Some(PeerReply {
                    is_down: true,
                    leader: None,
                    leader_epoch: 0,
                }),
                t0 + 1_600,
            );
        }
        // The peers' answers plus our own view reach the quorum.
        {
            let master = state.get_master_mut("m1").unwrap();
            let votes = crate::consensus::peer_o_down_votes(master);
            let result = crate::consensus::evaluate_o_down(master, &votes, t0 + 1_700);
            assert!(result.should_mark_o_down, "{result:?}");
            crate::consensus::apply_o_down_result(master, &result, t0 + 1_700);
            assert!(master.is_o_down());
        }
        // The failover starts in a fresh epoch and asks for votes by run id.
        let epoch_before = state.current_epoch;
        assert!(failover_step(&mut state, "m1", t0 + 2_000).is_empty());
        let failover_epoch = state.get_master("m1").unwrap().failover_epoch;
        assert_eq!(failover_epoch, epoch_before + 1);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::WaitStart
        );
        let asks = peer_asks(&state, "m1", t0 + 2_100);
        assert_eq!(asks.len(), 2, "forced asks during a failover");
        assert!(asks.iter().all(|ask| ask.runid_arg == myid));
        for ask in &asks {
            apply_peer_reply(
                &mut state,
                "m1",
                &ask.sentinel_key,
                Some(PeerReply {
                    is_down: true,
                    leader: Some(myid.clone()),
                    leader_epoch: failover_epoch,
                }),
                t0 + 2_200,
            );
        }
        // Elected: the machine moves on and eventually asks to promote.
        let mut promoted = false;
        for tick in 0..6u64 {
            for io in failover_step(&mut state, "m1", t0 + 2_500 + tick * 500) {
                if matches!(io, FailoverIo::PromoteReplica { .. }) {
                    promoted = true;
                }
            }
        }
        assert!(promoted, "peer votes must let the failover proceed");
    }

    /// A losing election: the peers voted for someone else in this epoch, so
    /// this sentinel never promotes and abandons the attempt at the timeout.
    #[test]
    fn peer_votes_for_another_sentinel_stop_this_one_from_promoting() {
        use crate::consensus::{PeerReply, apply_peer_reply, peer_asks};
        let mut state = SentinelState::new();
        let t0 = 13_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            add_peer(master, "10.0.0.20", &"e".repeat(40), t0);
            add_peer(master, "10.0.0.21", &"f".repeat(40), t0);
            master.set_s_down(true, t0);
            master.set_o_down(true, t0);
        }
        assert!(failover_step(&mut state, "m1", t0 + 500).is_empty());
        let failover_epoch = state.get_master("m1").unwrap().failover_epoch;
        for ask in peer_asks(&state, "m1", t0 + 600) {
            apply_peer_reply(
                &mut state,
                "m1",
                &ask.sentinel_key,
                Some(PeerReply {
                    is_down: true,
                    leader: Some("e".repeat(40)),
                    leader_epoch: failover_epoch,
                }),
                t0 + 700,
            );
        }
        for tick in 0..30u64 {
            let ios = failover_step(&mut state, "m1", t0 + 1_000 + tick * 500);
            assert!(
                ios.is_empty(),
                "a losing candidate must not promote: {ios:?}"
            );
        }
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::None,
            "abandoned at the election timeout"
        );
    }

    /// (frankenredis-rc-sentinel-peer-votes) sentinelGetLeader's tie-break: a
    /// candidate that starts its own failover after its peers' replies already
    /// showed a vote for another sentinel in that epoch backs that sentinel
    /// instead of itself, so two sentinels reaching O_DOWN in the same epoch
    /// do not split the vote.
    #[test]
    fn a_candidate_backs_the_leader_its_peers_already_voted_for() {
        use crate::consensus::{PeerReply, apply_peer_reply};
        let mut state = SentinelState::new();
        let t0 = 15_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        let claimed = state.current_epoch + 1;
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            add_peer(master, "10.0.0.20", &"e".repeat(40), t0);
            add_peer(master, "10.0.0.21", &"f".repeat(40), t0);
            master.set_s_down(true, t0);
        }
        // Peer f's answer to our plain down question already carries its vote
        // for e in the epoch e claimed.
        apply_peer_reply(
            &mut state,
            "m1",
            "10.0.0.21:26379",
            Some(PeerReply {
                is_down: true,
                leader: Some("e".repeat(40)),
                leader_epoch: claimed,
            }),
            t0 + 100,
        );
        state
            .get_master_mut("m1")
            .unwrap()
            .set_o_down(true, t0 + 200);
        assert!(failover_step(&mut state, "m1", t0 + 300).is_empty());
        let master = state.get_master("m1").unwrap();
        assert_eq!(master.failover_epoch, claimed);
        assert_eq!(master.leader.as_deref(), Some("e".repeat(40).as_str()));
        assert_eq!(master.leader_epoch, claimed);
        assert_eq!(
            master.failover_state,
            FailoverState::WaitStart,
            "e has the majority, so this sentinel must not promote"
        );
    }

    /// The bug the three-sentinel e2e caught: a follower probing the replica a
    /// peer had just promoted saw role:master and, with no failover of its own
    /// in flight, told it to follow the dead master again. The convert-to-slave
    /// path needs the follower's own master to look sane (alive, fresh INFO)
    /// and the instance to have reported master for 4 x publish period.
    #[test]
    fn a_replica_promoted_by_a_peer_is_not_demoted_while_the_master_is_down() {
        let mut state = SentinelState::new();
        let t0 = 17_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.quorum = 2;
            master.set_s_down(true, t0 + 1_000);
            // The peer leader promoted 10.0.0.11; our next probe sees it.
            apply_replica_probe(
                master,
                "10.0.0.11:6379",
                t0 + 2_000,
                Some(&master_info(&"b".repeat(40))),
            );
        }
        for tick in 0..30u64 {
            let ios = failover_step(&mut state, "m1", t0 + 2_000 + tick * 500);
            assert!(
                ios.is_empty(),
                "a sentinel whose master is down must not demote the new one: {ios:?}"
            );
        }
        // The old master back and sane, and the instance still claiming to be
        // a master long past the grace: now it is converted, as upstream does.
        let back = t0 + 20_000;
        {
            let master = state.get_master_mut("m1").unwrap();
            master.flags.remove(InstanceFlags::S_DOWN);
            crate::health::record_info_response(master, master_info(&"a".repeat(40)), back);
        }
        let ios = failover_step(&mut state, "m1", back);
        assert!(
            matches!(
                ios.as_slice(),
                [FailoverIo::ReconfigureReplica { replica_key, .. }] if replica_key == "10.0.0.11:6379"
            ),
            "{ios:?}"
        );
    }

    #[test]
    fn failed_promotion_write_is_retried_on_the_next_tick() {
        let mut state = SentinelState::new();
        let t0 = 3_000_000;
        monitored_master_with_probed_replicas(&mut state, t0);
        {
            let master = state.get_master_mut("m1").unwrap();
            master.set_s_down(true, t0);
            master.set_o_down(true, t0);
        }
        let mut first = None;
        for tick in 0..6u64 {
            let ios = failover_step(&mut state, "m1", t0 + 500 + tick * 500);
            if let Some(io) = ios.into_iter().next() {
                first = Some(io);
                break;
            }
        }
        let io = first.expect("a promotion request");
        assert!(matches!(io, FailoverIo::PromoteReplica { .. }));
        apply_failover_io_result(&mut state, &io, false, t0 + 4_000);
        assert_eq!(
            state.get_master("m1").unwrap().failover_state,
            FailoverState::SendSlaveofNoone
        );
        let again = failover_step(&mut state, "m1", t0 + 4_500);
        assert_eq!(again, vec![io]);
    }

    #[test]
    fn select_slave_picks_highest_offset() {
        let master = make_master_with_slaves();
        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.11:6379");
    }

    #[test]
    fn select_slave_prefers_lower_priority() {
        let mut master = make_master_with_slaves();
        if let Some(slave) = master.slaves.get_mut("10.0.0.10:6379") {
            slave.slave_priority = 50;
        }
        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.10:6379");
    }

    #[test]
    fn select_slave_breaks_runid_ties_case_insensitively() {
        let mut master = make_master_with_slaves();
        let slave1 = master.slaves.get_mut("10.0.0.10:6379").unwrap();
        slave1.slave_repl_offset = 1000;
        slave1.runid = Some("a-runid".to_string());

        let slave2 = master.slaves.get_mut("10.0.0.11:6379").unwrap();
        slave2.slave_repl_offset = 1000;
        slave2.runid = Some("B-runid".to_string());

        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.10:6379");
    }

    #[test]
    fn select_slave_preserves_first_iteration_winner_for_exact_score_ties() {
        let mut master = make_master_with_slaves();
        for slave in master.slaves.values_mut() {
            slave.slave_repl_offset = 1_000;
            slave.runid = Some("same-runid".to_owned());
        }
        let first = master.slaves.keys().next().unwrap().clone();

        assert_eq!(select_slave(&master), Some(first));
    }

    #[test]
    fn select_slave_excludes_disconnected() {
        let mut master = make_master_with_slaves();
        if let Some(slave) = master.slaves.get_mut("10.0.0.11:6379") {
            slave.link.disconnected = true;
        }
        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.10:6379");
    }

    #[test]
    fn select_slave_excludes_zero_priority() {
        let mut master = make_master_with_slaves();
        master
            .slaves
            .get_mut("10.0.0.11:6379")
            .unwrap()
            .slave_priority = 0;
        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.10:6379");
    }

    #[test]
    fn select_slave_excludes_s_down() {
        let mut master = make_master_with_slaves();
        master
            .slaves
            .get_mut("10.0.0.11:6379")
            .unwrap()
            .flags
            .insert(InstanceFlags::S_DOWN);
        let selected = select_slave(&master).unwrap();
        assert_eq!(selected, "10.0.0.10:6379");
    }

    #[test]
    fn select_slave_at_excludes_stale_upstream_candidates() {
        let mut master = make_master_with_slaves();
        let now = 100_000;
        for slave in master.slaves.values_mut() {
            slave.link.last_avail_time = now;
            slave.info_refresh = 0;
        }

        assert_eq!(select_slave_at(&master, now, 1_000, 10_000), None);

        master
            .slaves
            .get_mut("10.0.0.10:6379")
            .unwrap()
            .info_refresh = now;
        assert_eq!(
            select_slave_at(&master, now, 1_000, 10_000),
            Some("10.0.0.10:6379".into())
        );

        let stale_master_link_time = master.down_after_period.saturating_mul(10) + 1;
        master
            .slaves
            .get_mut("10.0.0.10:6379")
            .unwrap()
            .master_link_down_time = stale_master_link_time;
        assert_eq!(select_slave_at(&master, now, 1_000, 10_000), None);
    }

    #[test]
    fn failover_state_progression() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        let slave =
            SentinelRedisInstance::new_master("replica-1", SentinelAddr::new("10.0.0.2", 6380), 0);
        master.slaves.insert("replica-1".to_string(), slave);
        let mut ctx = FailoverContext::new();

        let state =
            advance_failover_state(&mut master, FailoverEvent::StartFailover, &mut ctx, 1000);
        assert_eq!(state, FailoverState::WaitStart);

        let state = advance_failover_state(
            &mut master,
            FailoverEvent::SlaveSelected("10.0.0.10:6379".to_string()),
            &mut ctx,
            2000,
        );
        assert_eq!(state, FailoverState::WaitStart);

        let state = advance_failover_state(
            &mut master,
            FailoverEvent::SlaveSelected("replica-1".to_string()),
            &mut ctx,
            2500,
        );
        assert_eq!(state, FailoverState::SendSlaveofNoone);
        assert_eq!(ctx.promoted_slave_key, Some("replica-1".to_string()));
        assert!(ctx.slaves_to_reconfig.is_empty());
        assert!(master.promoted_slave.is_some());
        assert!(
            master
                .slaves
                .get("replica-1")
                .is_some_and(|slave| slave.flags.contains(InstanceFlags::PROMOTED))
        );

        let state =
            advance_failover_state(&mut master, FailoverEvent::SlaveofNoOneSent, &mut ctx, 3000);
        assert_eq!(state, FailoverState::WaitPromotion);

        let state = advance_failover_state(
            &mut master,
            FailoverEvent::PromotionConfirmed,
            &mut ctx,
            4000,
        );
        assert_eq!(state, FailoverState::ReconfSlaves);
    }

    #[test]
    fn failover_selection_skips_s_down_reconfiguration_targets_like_upstream() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        let promoted =
            SentinelRedisInstance::new_master("promoted", SentinelAddr::new("10.0.0.2", 6380), 0);
        let healthy =
            SentinelRedisInstance::new_master("healthy", SentinelAddr::new("10.0.0.3", 6381), 0);
        let mut s_down =
            SentinelRedisInstance::new_master("s-down", SentinelAddr::new("10.0.0.4", 6382), 0);
        s_down.flags.insert(InstanceFlags::S_DOWN);
        master.slaves.insert("promoted".to_string(), promoted);
        master.slaves.insert("healthy".to_string(), healthy);
        master.slaves.insert("s-down".to_string(), s_down);
        master.failover_state = FailoverState::SelectSlave;
        let mut ctx = FailoverContext::new();

        let state = advance_failover_state(
            &mut master,
            FailoverEvent::SlaveSelected("promoted".to_string()),
            &mut ctx,
            2500,
        );

        assert_eq!(state, FailoverState::SendSlaveofNoone);
        assert_eq!(ctx.slaves_to_reconfig, vec!["healthy".to_string()]);
        assert!(!is_reconfiguration_complete(&ctx));
        track_slave_reconfiguration(&mut ctx, "healthy", ReconfigStatus::Done);
        assert!(is_reconfiguration_complete(&ctx));
    }

    #[test]
    fn failover_timeout_detection() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        master.failover_state = FailoverState::WaitStart;
        master.failover_start_time = 0;
        master.failover_timeout = 180000;

        assert!(!check_failover_timeout(&master, 100000));
        assert!(check_failover_timeout(&master, 200000));
    }

    #[test]
    fn failover_timeout_uses_state_change_time_after_wait_start() {
        let mut master =
            SentinelRedisInstance::new_master("mymaster", SentinelAddr::new("10.0.0.1", 6379), 2);
        master.failover_state = FailoverState::WaitPromotion;
        master.failover_start_time = 1_000;
        master.failover_state_change_time = 200_000;
        master.failover_timeout = 30_000;

        assert!(!check_failover_timeout(&master, 229_999));
        assert!(!check_failover_timeout(&master, 230_000));
        assert!(check_failover_timeout(&master, 230_001));
    }

    #[test]
    fn failover_abort_resets_state() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        master.failover_state = FailoverState::SelectSlave;
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        master.flags.insert(InstanceFlags::FORCE_FAILOVER);
        let mut promoted =
            SentinelRedisInstance::new_master("replica-1", SentinelAddr::new("10.0.0.2", 6380), 0);
        promoted.flags.insert(InstanceFlags::PROMOTED);
        master.promoted_slave = Some(Box::new(promoted));
        let mut stored =
            SentinelRedisInstance::new_master("replica-1", SentinelAddr::new("10.0.0.2", 6380), 0);
        stored.flags.insert(InstanceFlags::PROMOTED);
        master.slaves.insert("replica-1".to_string(), stored);
        let mut ctx = FailoverContext::new();

        let state = advance_failover_state(
            &mut master,
            FailoverEvent::Abort("test abort".to_string()),
            &mut ctx,
            1000,
        );
        assert_eq!(state, FailoverState::None);
        assert!(!master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS));
        assert!(!master.flags.contains(InstanceFlags::FORCE_FAILOVER));
        assert!(master.promoted_slave.is_none());
        assert!(
            !master
                .slaves
                .get("replica-1")
                .is_some_and(|slave| slave.flags.contains(InstanceFlags::PROMOTED))
        );
    }

    #[test]
    fn failover_timeout_clears_forced_and_promoted_state() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        master.failover_state = FailoverState::WaitPromotion;
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        master.flags.insert(InstanceFlags::FORCE_FAILOVER);
        let mut promoted =
            SentinelRedisInstance::new_master("replica-1", SentinelAddr::new("10.0.0.2", 6380), 0);
        promoted.flags.insert(InstanceFlags::PROMOTED);
        master.promoted_slave = Some(Box::new(promoted));
        let mut stored =
            SentinelRedisInstance::new_master("replica-1", SentinelAddr::new("10.0.0.2", 6380), 0);
        stored.flags.insert(InstanceFlags::PROMOTED);
        master.slaves.insert("replica-1".to_string(), stored);
        let mut ctx = FailoverContext::new();

        let state = advance_failover_state(&mut master, FailoverEvent::Timeout, &mut ctx, 2000);

        assert_eq!(state, FailoverState::None);
        assert_eq!(master.failover_state, FailoverState::None);
        assert_eq!(master.failover_state_change_time, 2000);
        assert!(!master.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS));
        assert!(!master.flags.contains(InstanceFlags::FORCE_FAILOVER));
        assert!(master.promoted_slave.is_none());
        assert!(
            !master
                .slaves
                .get("replica-1")
                .is_some_and(|slave| slave.flags.contains(InstanceFlags::PROMOTED))
        );
    }

    #[test]
    fn generate_slaveof_commands() {
        let cmd = generate_slaveof_command("10.0.0.1", 6379);
        assert_eq!(cmd.len(), 3);
        assert_eq!(cmd[0], b"SLAVEOF");
        assert_eq!(cmd[1], b"10.0.0.1");
        assert_eq!(cmd[2], b"6379");

        let cmd = generate_slaveof_no_one();
        assert_eq!(cmd.len(), 3);
        assert_eq!(cmd[0], b"SLAVEOF");
        assert_eq!(cmd[1], b"NO");
        assert_eq!(cmd[2], b"ONE");
    }

    #[test]
    fn reconfiguration_tracking() {
        let mut ctx = FailoverContext::new();
        ctx.slaves_to_reconfig = vec!["10.0.0.10:6379".to_string(), "10.0.0.11:6379".to_string()];

        assert!(!is_reconfiguration_complete(&ctx));

        track_slave_reconfiguration(&mut ctx, "10.0.0.10:6379", ReconfigStatus::Done);
        assert!(!is_reconfiguration_complete(&ctx));

        track_slave_reconfiguration(&mut ctx, "10.0.0.11:6379", ReconfigStatus::Done);
        assert!(is_reconfiguration_complete(&ctx));
    }

    #[test]
    fn finalize_failover_readds_old_master_as_replica_like_upstream() {
        let mut state = SentinelState::new();
        state.current_epoch = 9;
        let mut master =
            SentinelRedisInstance::new_master("mymaster", SentinelAddr::new("10.0.0.1", 6379), 2);
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        master.flags.insert(InstanceFlags::S_DOWN);
        master.flags.insert(InstanceFlags::O_DOWN);
        master.failover_epoch = 7;
        master.failover_state = FailoverState::UpdateConfig;
        master.failover_state_change_time = 10_000;
        master.failover_start_time = 9_000;
        master.leader = Some("leader".to_string());
        master.down_after_period = 12_345;

        let mut promoted =
            SentinelRedisInstance::new_master("promoted", SentinelAddr::new("10.0.0.2", 6380), 0);
        promoted.flags = InstanceFlags::SLAVE.union(InstanceFlags::PROMOTED);
        promoted.runid = Some("promoted-runid".to_string());
        master.slaves.insert("promoted".to_string(), promoted);

        let mut existing =
            SentinelRedisInstance::new_master("existing", SentinelAddr::new("10.0.0.3", 6381), 0);
        existing.flags = InstanceFlags::SLAVE;
        master.slaves.insert("existing".to_string(), existing);

        let mut sentinel =
            SentinelRedisInstance::new_master("sentinel", SentinelAddr::new("10.0.0.4", 26379), 0);
        sentinel.flags = InstanceFlags::SENTINEL;
        master.sentinels.insert("sentinel".to_string(), sentinel);

        state.masters.insert("mymaster".to_string(), master);
        let ctx = FailoverContext {
            promoted_slave_key: Some("promoted".to_string()),
            slaves_to_reconfig: vec!["existing".to_string()],
            slaves_reconfigured: vec!["existing".to_string()],
        };

        finalize_failover(&mut state, "mymaster", &ctx, 50_000);

        let master = state.get_master("mymaster").expect("master retained");
        assert_eq!(master.addr, SentinelAddr::new("10.0.0.2", 6380));
        assert_eq!(master.runid, None);
        assert_eq!(master.config_epoch, 7);
        assert_eq!(master.flags, InstanceFlags::MASTER);
        assert_eq!(master.failover_state, FailoverState::None);
        assert_eq!(master.failover_state_change_time, 0);
        assert_eq!(master.failover_start_time, 0);
        assert!(master.promoted_slave.is_none());
        assert_eq!(master.leader, None);
        assert_eq!(master.s_down_since_time, 0);
        assert_eq!(master.o_down_since_time, 0);
        assert_eq!(master.role_reported, crate::Role::Master);
        assert_eq!(master.role_reported_time, 50_000);
        assert_eq!(master.link.act_ping_time, 50_000);
        assert_eq!(master.link.last_avail_time, 50_000);
        assert_eq!(master.sentinels.len(), 1);

        assert!(master.slaves.contains_key("10.0.0.1:6379"));
        assert!(master.slaves.contains_key("10.0.0.3:6381"));
        assert!(!master.slaves.contains_key("10.0.0.2:6380"));
        for slave in master.slaves.values() {
            assert_eq!(slave.flags, InstanceFlags::SLAVE);
            assert_eq!(slave.down_after_period, 12_345);
            assert_eq!(slave.role_reported, crate::Role::Slave);
            assert_eq!(slave.role_reported_time, 50_000);
        }
    }

    #[test]
    fn should_start_failover_checks() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        let now = 500_000;

        assert!(!should_start_failover(&master, true, now));

        let mut o_down_master =
            SentinelRedisInstance::new_master("mymaster", SentinelAddr::new("10.0.0.1", 6379), 2);
        o_down_master.flags.insert(InstanceFlags::O_DOWN);
        assert!(should_start_failover(&o_down_master, true, now));
        assert!(should_start_failover(&o_down_master, false, now));

        o_down_master.flags.insert(InstanceFlags::FORCE_FAILOVER);
        assert!(should_start_failover(&o_down_master, false, now));
    }

    #[test]
    fn should_start_failover_honors_recent_attempt_cooldown() {
        let mut master =
            SentinelRedisInstance::new_master("mymaster", SentinelAddr::new("10.0.0.1", 6379), 2);
        master.flags.insert(InstanceFlags::O_DOWN);
        master.failover_start_time = 1_000;
        master.failover_timeout = 10_000;

        assert!(!should_start_failover(&master, true, 20_999));
        assert!(should_start_failover(&master, true, 21_000));
    }

    #[test]
    fn should_start_failover_rejects_active_failover_flag() {
        let mut master =
            SentinelRedisInstance::new_master("mymaster", SentinelAddr::new("10.0.0.1", 6379), 2);
        master.flags.insert(InstanceFlags::O_DOWN);
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);

        assert!(!should_start_failover(&master, true, 500_000));
    }

    #[test]
    fn failover_step_returns_no_io_and_does_not_start_during_tilt() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        let master = state.get_master_mut("mymaster").unwrap();
        master.flags.insert(InstanceFlags::S_DOWN);
        master.flags.insert(InstanceFlags::O_DOWN);
        state.tilt = true;

        let ios = failover_step(&mut state, "mymaster", 100_000);
        assert!(ios.is_empty());
        assert_eq!(
            state.get_master("mymaster").unwrap().failover_state,
            FailoverState::None
        );
    }

    #[test]
    fn wave29_select_slave_aborts_immediately_without_good_slave_and_emits_events() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        let master = state.get_master_mut("mymaster").unwrap();
        master.failover_state = FailoverState::SelectSlave;
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        master.failover_state_change_time = 10_000;
        master.failover_start_time = 10_000;
        master.failover_timeout = 180_000;

        // No eligible replicas: must abort immediately rather than waiting 180s.
        let ios = failover_step(&mut state, "mymaster", 10_001);
        assert!(ios.is_empty());
        assert_eq!(
            state.get_master("mymaster").unwrap().failover_state,
            FailoverState::None
        );
        let events = state.drain_pubsub_events();
        assert!(
            events.iter().any(|(ev, desc)| {
                ev == "-failover-abort-no-good-slave" && desc == "master mymaster 127.0.0.1 6379"
            }),
            "expected immediate -failover-abort-no-good-slave, got {events:?}"
        );
    }

    #[test]
    fn failover_warning_notifications_follow_election_and_topology_transitions() {
        let mut state = SentinelState::new();
        let start = 1_000_000;
        monitored_master_with_probed_replicas(&mut state, start);
        let myid = state.myid_hex();
        {
            let master = state.get_master_mut("m1").unwrap();
            master.notification_script = Some("/notify".to_string());
            master.set_s_down(true, start);
            master.set_o_down(true, start);
        }
        let promoted = drive_to_finalize(&mut state, start);
        assert_eq!(promoted, "10.0.0.11:6379");
        let expected = [
            ("+new-epoch", "1".to_string()),
            ("+try-failover", "master m1 10.0.0.1 6379".to_string()),
            ("+vote-for-leader", format!("{myid} 1")),
            ("+elected-leader", "master m1 10.0.0.1 6379".to_string()),
            (
                "+failover-state-select-slave",
                "master m1 10.0.0.1 6379".to_string(),
            ),
            (
                "+selected-slave",
                "slave 10.0.0.11:6379 10.0.0.11 6379 @ m1 10.0.0.1 6379".to_string(),
            ),
            ("+failover-end", "master m1 10.0.0.1 6379".to_string()),
            (
                "+switch-master",
                "m1 10.0.0.1 6379 10.0.0.11 6379".to_string(),
            ),
        ];
        assert_eq!(state.scripts_queue.len(), expected.len());
        for (job, (event, description)) in state.scripts_queue.iter().zip(&expected) {
            assert_eq!(job.path, "/notify");
            assert_eq!(job.args, vec![(*event).to_string(), description.clone()]);
        }
        let events = state.drain_pubsub_events();
        assert!(
            events
                .iter()
                .any(|(event, _)| event == "+failover-state-send-slaveof-noone")
        );
        assert!(
            events
                .iter()
                .any(|(event, _)| event == "+failover-state-wait-promotion")
        );
        // NOTICE transitions above stay on Pub/Sub and never add script jobs.
        let _ = failover_step(&mut state, "m1", start + 20_000);
        assert_eq!(state.scripts_queue.len(), expected.len());
    }
}
