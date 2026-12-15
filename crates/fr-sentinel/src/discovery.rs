#![forbid(unsafe_code)]

use crate::{InstanceFlags, PUBLISH_PERIOD_MS, SentinelAddr, SentinelRedisInstance, SentinelState};

pub const HELLO_CHANNEL: &str = "__sentinel__:hello";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloMessage {
    pub sentinel_ip: String,
    pub sentinel_port: u16,
    pub sentinel_runid: String,
    pub current_epoch: u64,
    pub master_name: String,
    pub master_ip: String,
    pub master_port: u16,
    pub master_config_epoch: u64,
}

impl HelloMessage {
    pub fn encode(&self) -> String {
        format!(
            "{},{},{},{},{},{},{},{}",
            self.sentinel_ip,
            self.sentinel_port,
            self.sentinel_runid,
            self.current_epoch,
            self.master_name,
            self.master_ip,
            self.master_port,
            self.master_config_epoch
        )
    }

    #[cfg_attr(feature = "bench-reference", inline(never))]
    pub fn parse(message: &str) -> Option<HelloMessage> {
        let mut parts = message.split(',');
        let sentinel_ip = parts.next()?;
        let sentinel_port = parts.next()?;
        let sentinel_runid = parts.next()?;
        let current_epoch = parts.next()?;
        let master_name = parts.next()?;
        let master_ip = parts.next()?;
        let master_port = parts.next()?;
        let master_config_epoch = parts.next()?;
        if parts.next().is_some() {
            return None;
        }

        Some(HelloMessage {
            sentinel_ip: sentinel_ip.to_string(),
            sentinel_port: parse_redis_hello_port(sentinel_port)?,
            sentinel_runid: sentinel_runid.to_string(),
            current_epoch: parse_redis_strtoull_prefix(current_epoch),
            master_name: master_name.to_string(),
            master_ip: master_ip.to_string(),
            master_port: parse_redis_hello_port(master_port)?,
            master_config_epoch: parse_redis_strtoull_prefix(master_config_epoch),
        })
    }
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_parse_hello_collect_reference(message: &str) -> Option<HelloMessage> {
    let parts: Vec<&str> = message.split(',').collect();
    if parts.len() != 8 {
        return None;
    }

    Some(HelloMessage {
        sentinel_ip: parts[0].to_string(),
        sentinel_port: parse_redis_hello_port(parts[1])?,
        sentinel_runid: parts[2].to_string(),
        current_epoch: parse_redis_strtoull_prefix(parts[3]),
        master_name: parts[4].to_string(),
        master_ip: parts[5].to_string(),
        master_port: parse_redis_hello_port(parts[6])?,
        master_config_epoch: parse_redis_strtoull_prefix(parts[7]),
    })
}

fn parse_redis_hello_port(value: &str) -> Option<u16> {
    let port = parse_redis_atoi_prefix(value);
    u16::try_from(port).ok()
}

fn parse_redis_atoi_prefix(value: &str) -> i64 {
    let bytes = value.as_bytes();
    let mut cursor = skip_ascii_space(bytes);
    let negative = match bytes.get(cursor) {
        Some(b'-') => {
            cursor += 1;
            true
        }
        Some(b'+') => {
            cursor += 1;
            false
        }
        _ => false,
    };

    let mut parsed = 0i64;
    let mut saw_digit = false;
    while let Some(byte) = bytes.get(cursor).filter(|byte| byte.is_ascii_digit()) {
        parsed = parsed
            .saturating_mul(10)
            .saturating_add(i64::from(*byte - b'0'));
        saw_digit = true;
        cursor += 1;
    }

    if !saw_digit {
        return 0;
    }
    if negative {
        parsed.saturating_neg()
    } else {
        parsed
    }
}

fn parse_redis_strtoull_prefix(value: &str) -> u64 {
    let bytes = value.as_bytes();
    let mut cursor = skip_ascii_space(bytes);
    let negative = match bytes.get(cursor) {
        Some(b'-') => {
            cursor += 1;
            true
        }
        Some(b'+') => {
            cursor += 1;
            false
        }
        _ => false,
    };

    let mut parsed = 0u64;
    let mut saw_digit = false;
    while let Some(byte) = bytes.get(cursor).filter(|byte| byte.is_ascii_digit()) {
        parsed = parsed
            .saturating_mul(10)
            .saturating_add(u64::from(*byte - b'0'));
        saw_digit = true;
        cursor += 1;
    }

    if !saw_digit {
        return 0;
    }
    if negative {
        0u64.wrapping_sub(parsed)
    } else {
        parsed
    }
}

fn skip_ascii_space(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len())
}

pub fn create_hello_message(state: &SentinelState, master: &SentinelRedisInstance) -> HelloMessage {
    let sentinel_ip = state
        .announce_ip
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let sentinel_port = state
        .announce_port
        .filter(|port| *port != 0)
        .unwrap_or(state.listening_port);
    let master_addr = master.current_master_addr();

    HelloMessage {
        sentinel_ip,
        sentinel_port,
        sentinel_runid: state.myid_hex(),
        current_epoch: state.current_epoch,
        master_name: master.name.clone(),
        master_ip: master_addr
            .announced_host(state.announce_hostnames)
            .to_string(),
        master_port: master_addr.port,
        master_config_epoch: master.config_epoch,
    }
}

pub fn should_publish_hello(master: &SentinelRedisInstance, now: u64) -> bool {
    now.saturating_sub(master.last_pub_time) > PUBLISH_PERIOD_MS
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryAction {
    AddSentinel {
        master_name: String,
        sentinel_key: String,
        addr: SentinelAddr,
        runid: String,
        current_epoch: u64,
        master_addr: SentinelAddr,
        master_config_epoch: u64,
    },
    UpdateSentinel {
        master_name: String,
        sentinel_key: String,
        addr: SentinelAddr,
        current_epoch: u64,
        master_addr: SentinelAddr,
        master_config_epoch: u64,
    },
    None,
}

#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn process_hello_message(
    state: &SentinelState,
    hello: &HelloMessage,
    now: u64,
) -> DiscoveryAction {
    if hello.sentinel_runid.as_str() == String::from_utf8_lossy(&state.myid).as_ref() {
        return DiscoveryAction::None;
    }

    process_hello_message_non_self(state, hello, now)
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_process_hello_owned_self_id_reference(
    state: &SentinelState,
    hello: &HelloMessage,
    now: u64,
) -> DiscoveryAction {
    if hello.sentinel_runid == state.myid_hex() {
        return DiscoveryAction::None;
    }

    process_hello_message_non_self(state, hello, now)
}

#[inline]
fn process_hello_message_non_self(
    state: &SentinelState,
    hello: &HelloMessage,
    _now: u64,
) -> DiscoveryAction {
    let master = match state.get_master(&hello.master_name) {
        Some(m) => m,
        None => return DiscoveryAction::None,
    };

    let sentinel_key = format!("{}:{}", hello.sentinel_ip, hello.sentinel_port);
    let master_addr = SentinelAddr::new(&hello.master_ip, hello.master_port);
    let same_addr_same_runid = master
        .sentinels
        .get(&sentinel_key)
        .is_some_and(|sentinel| sentinel.runid.as_deref() == Some(hello.sentinel_runid.as_str()));

    if !same_addr_same_runid {
        return DiscoveryAction::AddSentinel {
            master_name: hello.master_name.clone(),
            sentinel_key,
            addr: SentinelAddr::new(&hello.sentinel_ip, hello.sentinel_port),
            runid: hello.sentinel_runid.clone(),
            current_epoch: hello.current_epoch,
            master_addr,
            master_config_epoch: hello.master_config_epoch,
        };
    }

    DiscoveryAction::UpdateSentinel {
        master_name: hello.master_name.clone(),
        sentinel_key,
        addr: SentinelAddr::new(&hello.sentinel_ip, hello.sentinel_port),
        current_epoch: hello.current_epoch,
        master_addr,
        master_config_epoch: hello.master_config_epoch,
    }
}

pub fn apply_discovery_action(state: &mut SentinelState, action: DiscoveryAction, now: u64) {
    match action {
        DiscoveryAction::AddSentinel {
            master_name,
            sentinel_key,
            addr,
            runid,
            current_epoch,
            master_addr,
            master_config_epoch,
        } => {
            let should_update_runid_address =
                state.get_master(&master_name).is_some_and(|master| {
                    master
                        .sentinels
                        .values()
                        .any(|sentinel| sentinel.runid.as_deref() == Some(runid.as_str()))
                });
            let announce_hostnames = state.announce_hostnames;
            let obsolete_sentinel = state.get_master(&master_name).and_then(|master| {
                let other = master.sentinels.get(&sentinel_key)?;
                let existing_runid = other.runid.clone()?;
                if existing_runid == runid {
                    return None;
                }
                let desc = format!(
                    "sentinel {existing_runid} {} {} @ {} {} {}",
                    other.addr.announced_host(announce_hostnames),
                    other.addr.port,
                    master.name,
                    master.addr.announced_host(announce_hostnames),
                    master.addr.port,
                );
                Some((existing_runid, desc))
            });
            if let Some((obsolete_runid, desc)) = obsolete_sentinel {
                state.record_pubsub_event("+sentinel-invalid-addr", &desc);
                remove_sentinel_runid_from_all_masters(state, &obsolete_runid);
            }
            let epoch_advanced = current_epoch > state.current_epoch;
            advance_current_epoch(state, current_epoch);
            let mut sentinel_event: Option<(&'static str, String)> = None;
            let mut config_update_desc: Option<String> = None;
            let switched_addrs = if let Some(master) = state.get_master_mut(&master_name) {
                remove_matching_sentinel_from_master(master, &runid);
                let mut sentinel =
                    SentinelRedisInstance::new_master(&sentinel_key, addr.clone(), 0);
                sentinel.flags = InstanceFlags::SENTINEL;
                sentinel.down_after_period = master.down_after_period;
                sentinel.initialize_created_link_state(now);
                sentinel.runid = Some(runid.clone());
                sentinel.last_hello_time = now;
                let sentinel_desc = format!(
                    "sentinel {runid} {} {} @ {} {} {}",
                    addr.announced_host(announce_hostnames),
                    addr.port,
                    master.name,
                    master.addr.announced_host(announce_hostnames),
                    master.addr.port,
                );
                sentinel_event = Some(if should_update_runid_address {
                    // Upstream sentinel.c:2886-2888: address switch emits
                    // `+sentinel-address-switch` on the master instead of `+sentinel`.
                    (
                        "+sentinel-address-switch",
                        format!(
                            "master {} {} {} ip {} port {} for {runid}",
                            master.name,
                            master.addr.announced_host(announce_hostnames),
                            master.addr.port,
                            addr.announced_host(announce_hostnames),
                            addr.port,
                        ),
                    )
                } else {
                    ("+sentinel", sentinel_desc.clone())
                });
                master.sentinels.insert(sentinel_key.clone(), sentinel);
                let switched =
                    apply_master_config_from_hello(master, master_addr, master_config_epoch, now);
                if switched.is_some() {
                    config_update_desc = Some(sentinel_desc);
                }
                switched
            } else {
                None
            };
            if let Some((event_type, desc)) = sentinel_event {
                state.record_pubsub_event(event_type, &desc);
            }
            if epoch_advanced {
                // Upstream sentinel.c:2937 emits LL_WARNING `+new-epoch`.
                state.queue_notification_script(
                    &master_name,
                    "+new-epoch",
                    &current_epoch.to_string(),
                );
            }
            if let Some(desc) = config_update_desc {
                // Upstream sentinel.c:2949 emits LL_WARNING `+config-update-from`.
                state.queue_notification_script(&master_name, "+config-update-from", &desc);
            }
            queue_observer_reconfiguration(state, &master_name, switched_addrs);
            if should_update_runid_address {
                update_sentinel_address_in_all_masters(state, &runid, &sentinel_key, &addr);
            }
            state.flush_config_if_configured();
        }
        DiscoveryAction::UpdateSentinel {
            master_name,
            sentinel_key,
            addr,
            current_epoch,
            master_addr,
            master_config_epoch,
        } => {
            let epoch_advanced = current_epoch > state.current_epoch;
            let mut config_changed = epoch_advanced;
            advance_current_epoch(state, current_epoch);
            let announce_hostnames = state.announce_hostnames;
            let mut config_update_desc: Option<String> = None;
            let switched_addrs = if let Some(master) = state.get_master_mut(&master_name) {
                let mut sentinel_desc: Option<String> = None;
                if let Some(sentinel) = master.sentinels.get_mut(&sentinel_key) {
                    config_changed |= sentinel.addr != addr;
                    sentinel.addr = addr;
                    sentinel.last_hello_time = now;
                    let peer_id = sentinel.runid.as_deref().unwrap_or(&sentinel.name);
                    sentinel_desc = Some(format!(
                        "sentinel {peer_id} {} {} @ {} {} {}",
                        sentinel.addr.announced_host(announce_hostnames),
                        sentinel.addr.port,
                        master.name,
                        master.addr.announced_host(announce_hostnames),
                        master.addr.port,
                    ));
                }
                config_changed |= master_config_epoch > master.config_epoch;
                let switched =
                    apply_master_config_from_hello(master, master_addr, master_config_epoch, now);
                if switched.is_some() {
                    config_update_desc = sentinel_desc;
                }
                switched
            } else {
                None
            };
            if epoch_advanced {
                // Upstream sentinel.c:2937 emits LL_WARNING `+new-epoch`.
                state.queue_notification_script(
                    &master_name,
                    "+new-epoch",
                    &current_epoch.to_string(),
                );
            }
            if let Some(desc) = config_update_desc {
                // Upstream sentinel.c:2949 emits LL_WARNING `+config-update-from`.
                state.queue_notification_script(&master_name, "+config-update-from", &desc);
            }
            queue_observer_reconfiguration(state, &master_name, switched_addrs);
            if config_changed {
                state.flush_config_if_configured();
            }
        }
        DiscoveryAction::None => {}
    }
}

fn remove_sentinel_runid_from_all_masters(state: &mut SentinelState, runid: &str) {
    for master in state.masters.values_mut() {
        remove_matching_sentinel_from_master(master, runid);
    }
}

fn remove_matching_sentinel_from_master(master: &mut SentinelRedisInstance, runid: &str) {
    master
        .sentinels
        .retain(|_, sentinel| sentinel.runid.as_deref() != Some(runid));
}

fn update_sentinel_address_in_all_masters(
    state: &mut SentinelState,
    runid: &str,
    sentinel_key: &str,
    addr: &SentinelAddr,
) {
    for master in state.masters.values_mut() {
        let stale_keys: Vec<String> = master
            .sentinels
            .iter()
            .filter(|(key, sentinel)| {
                key.as_str() != sentinel_key && sentinel.runid.as_deref() == Some(runid)
            })
            .map(|(key, _)| key.clone())
            .collect();

        for stale_key in stale_keys {
            let Some(mut sentinel) = master.sentinels.remove(&stale_key) else {
                continue;
            };
            sentinel.name = sentinel_key.to_string();
            sentinel.addr = addr.clone();
            master.sentinels.insert(sentinel_key.to_string(), sentinel);
        }
    }
}

fn advance_current_epoch(state: &mut SentinelState, current_epoch: u64) {
    if current_epoch > state.current_epoch {
        state.current_epoch = current_epoch;
    }
}

fn queue_observer_reconfiguration(
    state: &mut SentinelState,
    master_name: &str,
    switched_addrs: Option<(SentinelAddr, SentinelAddr)>,
) {
    let Some((old_addr, new_addr)) = switched_addrs else {
        return;
    };
    // Redis emits these only when an authoritative hello changes the address,
    // not for repeated announcements or an epoch-only update.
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
    state.queue_client_reconfig_script(
        master_name,
        "observer",
        "start",
        from_host,
        old_addr.port,
        to_host,
        new_addr.port,
    );
}

fn apply_master_config_from_hello(
    master: &mut SentinelRedisInstance,
    master_addr: SentinelAddr,
    master_config_epoch: u64,
    now: u64,
) -> Option<(SentinelAddr, SentinelAddr)> {
    let mut switched_addrs = None;
    if master_config_epoch > master.config_epoch {
        // (frankenredis-rc-sentinel-peer-votes) A peer that completed a
        // failover announces the new master with a higher config epoch. Follow
        // it the way sentinelResetMasterAndChangeAddress does: the promoted
        // instance stops being one of our replicas and the old master becomes
        // one, so this sentinel's own replica probing and demotion logic act
        // on the right instances instead of telling the new master to follow
        // itself.
        if master.addr.port != master_addr.port
            || !(master.addr.ip.eq_ignore_ascii_case(&master_addr.ip)
                || master
                    .addr
                    .hostname
                    .eq_ignore_ascii_case(&master_addr.hostname))
        {
            let old_addr = master.addr.clone();
            switched_addrs = Some((old_addr.clone(), master_addr.clone()));
            master.pending_client_reconfig = None;
            let quorum = master.quorum;
            let down_after_period = master.down_after_period;
            // Retain addresses, not observations from the superseded topology.
            // In particular, PROMOTED on an abandoned local candidate would
            // otherwise prevent stable-topology repair from demoting it.
            let slave_addrs: Vec<_> = master
                .slaves
                .values()
                .filter(|slave| {
                    slave.addr.port != master_addr.port
                        || !(slave.addr.ip.eq_ignore_ascii_case(&master_addr.ip)
                            || slave
                                .addr
                                .hostname
                                .eq_ignore_ascii_case(&master_addr.hostname))
                })
                .map(|slave| slave.addr.clone())
                .collect();
            master.slaves.clear();
            for addr in slave_addrs.into_iter().chain(std::iter::once(old_addr)) {
                let key = crate::failover::sentinel_slave_key(&addr);
                let slave = crate::failover::reset_slave_instance(
                    &key,
                    addr,
                    quorum,
                    down_after_period,
                    now,
                );
                master.slaves.insert(key, slave);
            }
            // Keep configuration, voting epochs and peer sentinels, but require
            // fresh probes of the new address before treating it as healthy.
            master.runid = None;
            master.flags = InstanceFlags::MASTER;
            master.leader = None;
            master.failover_state = crate::FailoverState::None;
            master.failover_state_change_time = 0;
            master.failover_start_time = 0;
            master.promoted_slave = None;
            master.s_down_since_time = 0;
            master.o_down_since_time = 0;
            master.info_refresh = 0;
            master.info = None;
            master.slave_master_host = None;
            master.slave_master_port = None;
            master.slave_master_link_status = crate::LinkStatus::Down;
            master.master_link_down_time = 0;
            master.link = crate::InstanceLink::default();
            master.initialize_created_link_state(now);
        }
        master.addr = master_addr;
        master.config_epoch = master_config_epoch;
    }
    switched_addrs
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaInfo {
    pub ip: String,
    pub port: u16,
    pub runid: Option<String>,
    pub flags: String,
    pub master_link_status: String,
    pub master_link_down_time: u64,
    pub slave_priority: u32,
    pub slave_repl_offset: u64,
}

pub fn parse_replica_info_from_master(info_output: &str) -> Vec<ReplicaInfo> {
    let mut replicas = Vec::new();

    for line in info_output.lines() {
        let line = line.trim();
        if !line.starts_with("slave") || !line.contains(':') {
            continue;
        }

        if let Some(value) = line.split_once(':').map(|(_, v)| v) {
            let mut replica = ReplicaInfo {
                ip: String::new(),
                port: 0,
                runid: None,
                flags: String::new(),
                master_link_status: String::new(),
                master_link_down_time: 0,
                slave_priority: 100,
                slave_repl_offset: 0,
            };

            if value.contains("ip=") {
                for part in value.split(',') {
                    if let Some((k, v)) = part.split_once('=') {
                        match k {
                            "ip" => replica.ip = v.to_string(),
                            "port" => replica.port = v.parse().unwrap_or(0),
                            "state" => replica.flags = v.to_string(),
                            "offset" => replica.slave_repl_offset = v.parse().unwrap_or(0),
                            "lag" => {}
                            _ => {}
                        }
                    }
                }
            } else {
                let mut parts = value.split(',');
                replica.ip = parts.next().unwrap_or_default().to_string();
                replica.port = parts.next().and_then(|port| port.parse().ok()).unwrap_or(0);
                replica.flags = parts.next().unwrap_or_default().to_string();
            }

            if replica.port > 0 && !replica.ip.is_empty() {
                replicas.push(replica);
            }
        }
    }

    replicas
}

pub fn discover_replicas_from_info(
    master: &mut SentinelRedisInstance,
    replicas: &[ReplicaInfo],
    now: u64,
) {
    for replica in replicas {
        let key = format!("{}:{}", replica.ip, replica.port);

        match master.slaves.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                let key = entry.key().clone();
                let addr = SentinelAddr::new(&replica.ip, replica.port);
                let mut slave = SentinelRedisInstance::new_master(&key, addr, 0);
                slave.flags = InstanceFlags::SLAVE;
                slave.down_after_period = master.down_after_period;
                slave.initialize_created_link_state(now);
                slave.slave_repl_offset = replica.slave_repl_offset;
                slave.info_refresh = now;
                entry.insert(slave);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let slave = entry.get_mut();
                slave.slave_repl_offset = replica.slave_repl_offset;
                slave.info_refresh = now;
            }
        }
    }
}

#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn prune_stale_sentinels(master: &mut SentinelRedisInstance, now: u64, max_age_ms: u64) {
    master
        .sentinels
        .retain(|_, sentinel| now.saturating_sub(sentinel.last_hello_time) <= max_age_ms);
}

/// Frozen pre-`frankenredis-29i8k` comparator for the same-binary performance proof.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_prune_stale_sentinels_collect_reference(
    master: &mut SentinelRedisInstance,
    now: u64,
    max_age_ms: u64,
) {
    let stale_keys: Vec<String> = master
        .sentinels
        .iter()
        .filter(|(_, s)| now.saturating_sub(s.last_hello_time) > max_age_ms)
        .map(|(k, _)| k.clone())
        .collect();

    for key in stale_keys {
        master.sentinels.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_message_roundtrip() {
        let msg = HelloMessage {
            sentinel_ip: "192.168.1.1".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "abc123".to_string(),
            current_epoch: 5,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 3,
        };

        let encoded = msg.encode();
        let decoded = HelloMessage::parse(&encoded).unwrap();

        assert_eq!(decoded.sentinel_ip, "192.168.1.1");
        assert_eq!(decoded.sentinel_port, 26379);
        assert_eq!(decoded.sentinel_runid, "abc123");
        assert_eq!(decoded.current_epoch, 5);
        assert_eq!(decoded.master_name, "mymaster");
        assert_eq!(decoded.master_ip, "10.0.0.1");
        assert_eq!(decoded.master_port, 6379);
        assert_eq!(decoded.master_config_epoch, 3);
    }

    #[test]
    fn hello_message_parse_invalid() {
        assert!(HelloMessage::parse("not,enough,parts").is_none());
        assert!(HelloMessage::parse("").is_none());
        assert!(HelloMessage::parse("ip,-1,runid,1,mymaster,host,6379,1").is_none());
        assert!(HelloMessage::parse("ip,26379,runid,1,mymaster,host,6379,1,extra").is_none());
    }

    #[test]
    fn hello_message_parse_uses_redis_numeric_prefixes() {
        let decoded =
            HelloMessage::parse("192.0.2.1,abc,runid,12epoch,mymaster,10.0.0.1,6379tail,7cfg")
                .unwrap();

        assert_eq!(decoded.sentinel_port, 0);
        assert_eq!(decoded.current_epoch, 12);
        assert_eq!(decoded.master_port, 6379);
        assert_eq!(decoded.master_config_epoch, 7);
    }

    #[test]
    fn create_hello_message_uses_defaults() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        let master = state.get_master("mymaster").unwrap();

        let msg = create_hello_message(&state, master);
        assert_eq!(msg.sentinel_ip, "127.0.0.1");
        assert_eq!(msg.sentinel_port, 26379);
        assert_eq!(msg.master_name, "mymaster");
        assert_eq!(msg.master_ip, "10.0.0.1");
        assert_eq!(msg.master_port, 6379);
    }

    #[test]
    fn create_hello_message_treats_zero_announce_port_as_default() {
        let mut state = SentinelState::new();
        state.announce_port = Some(0);
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        let master = state.get_master("mymaster").unwrap();

        let msg = create_hello_message(&state, master);
        assert_eq!(msg.sentinel_port, 26379);

        let result = crate::commands::dispatch_sentinel_command(
            &mut state,
            &[b"CONFIG", b"GET", b"announce-port"],
        );
        assert_eq!(
            result,
            fr_protocol::RespFrame::Map(Some(vec![(
                fr_protocol::RespFrame::BulkString(Some(b"announce-port".to_vec())),
                fr_protocol::RespFrame::BulkString(Some(b"0".to_vec())),
            )]))
        );
    }

    #[test]
    fn process_hello_discovers_new_sentinel() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        let master = state.get_master_mut("mymaster").unwrap();
        master.down_after_period = 7_000;

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "other123".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));

        apply_discovery_action(&mut state, action, 1000);
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.sentinels.len(), 1);
        let Some(sentinel) = master.sentinels.get("192.168.1.2:26379") else {
            assert!(
                master.sentinels.contains_key("192.168.1.2:26379"),
                "sentinel was inserted"
            );
            return;
        };
        assert_eq!(sentinel.link.refcount, 1);
        assert!(sentinel.link.disconnected);
        assert_eq!(sentinel.link.act_ping_time, 1000);
        assert_eq!(sentinel.link.last_avail_time, 1000);
        assert_eq!(sentinel.link.last_pong_time, 1000);
        assert_eq!(sentinel.role_reported_time, 1000);
        assert_eq!(sentinel.down_after_period, 7_000);
    }

    #[test]
    fn process_hello_ignores_self() {
        let state = SentinelState::new();

        let hello = HelloMessage {
            sentinel_ip: "127.0.0.1".to_string(),
            sentinel_port: 26379,
            sentinel_runid: state.myid_hex(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert_eq!(action, DiscoveryAction::None);
    }

    #[test]
    fn process_hello_self_id_comparison_preserves_lossy_invalid_utf8() {
        let mut state = SentinelState::new();
        state.myid = [0xff; 40];
        let hello = HelloMessage {
            sentinel_ip: "127.0.0.1".to_string(),
            sentinel_port: 26379,
            sentinel_runid: String::from_utf8_lossy(&state.myid).into_owned(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert_eq!(action, DiscoveryAction::None);
        #[cfg(feature = "bench-reference")]
        assert_eq!(
            action,
            bench_process_hello_owned_self_id_reference(&state, &hello, 1000)
        );
    }

    #[test]
    fn authoritative_hello_switch_notifies_and_reconfigures_observers_once() {
        for known_peer in [false, true] {
            let mut state = SentinelState::new();
            state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
            {
                let master = state.get_master_mut("mymaster").unwrap();
                master.notification_script = Some("/notify".to_string());
                master.client_reconfig_script = Some("/reconfigure".to_string());
            }
            let mut hello = HelloMessage {
                sentinel_ip: "192.168.1.2".to_string(),
                sentinel_port: 26379,
                sentinel_runid: "other123".to_string(),
                current_epoch: 5,
                master_name: "mymaster".to_string(),
                master_ip: "10.0.0.1".to_string(),
                master_port: 6379,
                master_config_epoch: 0,
            };
            if known_peer {
                let action = process_hello_message(&state, &hello, 900);
                apply_discovery_action(&mut state, action, 900);
                // Advancing current_epoch 0 -> 5 fires LL_WARNING `+new-epoch` (sentinel.c:2937).
                assert_eq!(state.scripts_queue.len(), 1);
                assert_eq!(state.scripts_queue[0].args, vec!["+new-epoch", "5"]);
            }

            hello.master_ip = "10.0.0.2".to_string();
            hello.master_port = 6380;
            hello.master_config_epoch = 5;
            let action = process_hello_message(&state, &hello, 1000);
            if known_peer {
                assert!(matches!(action, DiscoveryAction::UpdateSentinel { .. }));
            } else {
                assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));
            }
            apply_discovery_action(&mut state, action, 1000);
            let master = state.get_master("mymaster").unwrap();
            assert_eq!(master.addr, SentinelAddr::new("10.0.0.2", 6380));
            assert_eq!(master.config_epoch, 5);
            assert_eq!(state.scripts_queue.len(), 4);
            assert_eq!(state.scripts_queue[0].path, "/notify");
            assert_eq!(state.scripts_queue[0].args, vec!["+new-epoch", "5"]);
            assert_eq!(state.scripts_queue[1].path, "/notify");
            assert_eq!(
                state.scripts_queue[1].args,
                vec![
                    "+config-update-from",
                    "sentinel other123 192.168.1.2 26379 @ mymaster 10.0.0.1 6379"
                ]
            );
            assert_eq!(state.scripts_queue[2].path, "/notify");
            assert_eq!(
                state.scripts_queue[2].args,
                vec!["+switch-master", "mymaster 10.0.0.1 6379 10.0.0.2 6380"]
            );
            assert_eq!(state.scripts_queue[3].path, "/reconfigure");
            assert_eq!(
                state.scripts_queue[3].args,
                vec![
                    "mymaster", "observer", "start", "10.0.0.1", "6379", "10.0.0.2", "6380"
                ]
            );

            // The same announcement and an epoch-only update must not repeat
            // an external failover action.
            for epoch in [5, 6] {
                hello.master_config_epoch = epoch;
                let action = process_hello_message(&state, &hello, 1100);
                apply_discovery_action(&mut state, action, 1100);
                assert_eq!(state.scripts_queue.len(), 4);
            }
            hello.master_config_epoch = 5;
            hello.master_ip = "10.0.0.9".to_string();
            hello.master_port = 6390;
            let action = process_hello_message(&state, &hello, 1200);
            apply_discovery_action(&mut state, action, 1200);
            assert_eq!(state.scripts_queue.len(), 4);
            assert_eq!(
                state.get_master("mymaster").unwrap().addr,
                SentinelAddr::new("10.0.0.2", 6380)
            );
        }
    }

    #[test]
    fn newer_hello_supersedes_a_confirmed_but_unqueued_leader_callback() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 1).unwrap();
        {
            let master = state.get_master_mut("mymaster").unwrap();
            master.notification_script = Some("/notify".to_string());
            master.client_reconfig_script = Some("/reconfigure".to_string());
            master.failover_state = crate::FailoverState::WaitPromotion;
            master.failover_epoch = 1;
            let mut promoted = SentinelRedisInstance::new_master(
                "10.0.0.2:6380",
                SentinelAddr::new("10.0.0.2", 6380),
                0,
            );
            promoted.flags = InstanceFlags::SLAVE.union(InstanceFlags::PROMOTED);
            master.promoted_slave = Some(Box::new(promoted.clone()));
            master.slaves.insert(promoted.name.clone(), promoted);
            crate::failover::apply_replica_probe(
                master,
                "10.0.0.2:6380",
                1000,
                Some("role:master\r\n"),
            );
            assert_eq!(master.failover_state, crate::FailoverState::ReconfSlaves);
        }
        assert!(state.scripts_queue.is_empty());

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "other123".to_string(),
            current_epoch: 2,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.3".to_string(),
            master_port: 6381,
            master_config_epoch: 2,
        };
        let action = process_hello_message(&state, &hello, 1001);
        apply_discovery_action(&mut state, action, 1001);
        assert!(crate::failover::failover_step(&mut state, "mymaster", 1002).is_empty());
        assert_eq!(state.scripts_queue.len(), 4);
        assert_eq!(state.scripts_queue[0].args, vec!["+new-epoch", "2"]);
        assert_eq!(
            state.scripts_queue[1].args,
            vec![
                "+config-update-from",
                "sentinel other123 192.168.1.2 26379 @ mymaster 10.0.0.1 6379"
            ]
        );
        assert_eq!(
            state.scripts_queue[2].args,
            vec!["+switch-master", "mymaster 10.0.0.1 6379 10.0.0.3 6381"]
        );
        assert_eq!(
            state.scripts_queue[3].args,
            vec![
                "mymaster", "observer", "start", "10.0.0.1", "6379", "10.0.0.3", "6381"
            ]
        );
        assert_eq!(
            state.get_master("mymaster").unwrap().addr,
            SentinelAddr::new("10.0.0.3", 6381)
        );
    }

    #[test]
    fn newer_hello_resets_abandoned_promotion_and_repairs_it_after_fresh_probes() {
        for known_peer in [false, true] {
            let mut state = SentinelState::new();
            state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
            let now = 1_000_000;
            let mut hello = HelloMessage {
                sentinel_ip: "192.168.1.2".to_string(),
                sentinel_port: 26379,
                sentinel_runid: "sender".to_string(),
                current_epoch: 4,
                master_name: "mymaster".to_string(),
                master_ip: "10.0.0.1".to_string(),
                master_port: 6379,
                master_config_epoch: 4,
            };
            if known_peer {
                let action = process_hello_message(&state, &hello, now - 1);
                apply_discovery_action(&mut state, action, now - 1);
            }
            let abandoned_key = "10.0.0.2:6380";
            let stale_flags = InstanceFlags::SLAVE
                .union(InstanceFlags::PROMOTED)
                .union(InstanceFlags::RECONF_SENT)
                .union(InstanceFlags::RECONF_INPROG)
                .union(InstanceFlags::RECONF_DONE)
                .union(InstanceFlags::S_DOWN)
                .union(InstanceFlags::O_DOWN);
            {
                let master = state.get_master_mut("mymaster").unwrap();
                master.config_epoch = 4;
                master.flags = InstanceFlags::MASTER
                    .union(InstanceFlags::S_DOWN)
                    .union(InstanceFlags::O_DOWN)
                    .union(InstanceFlags::FAILOVER_IN_PROGRESS)
                    .union(InstanceFlags::FORCE_FAILOVER);
                master.runid = Some("old-primary".to_string());
                master.role_reported = crate::Role::Slave;
                master.role_reported_time = 100;
                master.info_refresh = now - 1;
                master.info = Some("role:slave\r\n".to_string());
                master.link.disconnected = false;
                master.link.pending_commands = 3;
                master.s_down_since_time = 200;
                master.o_down_since_time = 300;
                master.leader = Some("local-leader".to_string());
                master.leader_epoch = 3;
                master.failover_epoch = 4;
                master.failover_state = crate::FailoverState::ReconfSlaves;
                master.failover_state_change_time = 400;
                master.failover_start_time = 500;
                master.down_after_period = 7_000;
                master.failover_timeout = 19_000;
                master.parallel_syncs = 3;
                master.auth_user = Some("sentinel-user".to_string());
                master.auth_pass = Some("sentinel-password".to_string());
                master.notification_script = Some("/notify".to_string());
                master.client_reconfig_script = Some("/reconfigure".to_string());
                master
                    .renamed_commands
                    .insert("SLAVEOF".to_string(), "custom-slaveof".to_string());
                for (ip, port) in [
                    ("10.0.0.1", 6379),
                    ("10.0.0.2", 6380),
                    ("10.0.0.3", 6381),
                    ("10.0.0.4", 6382),
                ] {
                    let addr = SentinelAddr::new(ip, port);
                    let key = crate::failover::sentinel_slave_key(&addr);
                    let mut slave = SentinelRedisInstance::new_master(&key, addr, 0);
                    slave.flags = stale_flags;
                    slave.runid = Some("stale-replica".to_string());
                    slave.role_reported = crate::Role::Master;
                    slave.role_reported_time = 100;
                    slave.info_refresh = now - 1;
                    slave.info = Some("role:master\r\n".to_string());
                    slave.link.pending_commands = 5;
                    slave.s_down_since_time = 200;
                    slave.o_down_since_time = 300;
                    slave.slave_reconf_sent_time = now - 1;
                    slave.slave_master_host = Some("obsolete-primary".to_string());
                    slave.slave_master_port = Some(9999);
                    master.slaves.insert(key, slave);
                }
                master.promoted_slave = Some(Box::new(master.slaves[abandoned_key].clone()));
                let mut peer = SentinelRedisInstance::new_master(
                    "192.168.1.9:26379",
                    SentinelAddr::new("192.168.1.9", 26379),
                    0,
                );
                peer.flags = InstanceFlags::SENTINEL;
                peer.runid = Some("retained-peer".to_string());
                peer.leader = Some("retained-vote".to_string());
                peer.leader_epoch = 4;
                peer.last_hello_time = 1234;
                master.sentinels.insert(peer.name.clone(), peer);
            }

            hello.current_epoch = 5;
            hello.master_config_epoch = 5;
            hello.master_ip = "10.0.0.3".to_string();
            hello.master_port = 6381;
            let action = process_hello_message(&state, &hello, now);
            apply_discovery_action(&mut state, action, now);
            {
                let master = state.get_master("mymaster").unwrap();
                assert_eq!(master.addr, SentinelAddr::new("10.0.0.3", 6381));
                assert_eq!(master.config_epoch, 5);
                assert_eq!(master.flags, InstanceFlags::MASTER);
                assert!(master.runid.is_none());
                assert!(master.leader.is_none());
                assert_eq!(master.leader_epoch, 3);
                assert_eq!(master.failover_epoch, 4);
                assert_eq!(master.failover_state, crate::FailoverState::None);
                assert_eq!(master.failover_state_change_time, 0);
                assert_eq!(master.failover_start_time, 0);
                assert!(master.promoted_slave.is_none());
                assert_eq!(master.s_down_since_time, 0);
                assert_eq!(master.o_down_since_time, 0);
                assert!(master.link.disconnected);
                assert_eq!(master.link.pending_commands, 0);
                assert_eq!(master.link.act_ping_time, now);
                assert_eq!(master.role_reported, crate::Role::Master);
                assert_eq!(master.role_reported_time, now);
                assert_eq!(master.info_refresh, 0);
                assert!(master.info.is_none());
                assert_eq!(master.quorum, 2);
                assert_eq!(master.down_after_period, 7_000);
                assert_eq!(master.failover_timeout, 19_000);
                assert_eq!(master.parallel_syncs, 3);
                assert_eq!(master.auth_user.as_deref(), Some("sentinel-user"));
                assert_eq!(master.auth_pass.as_deref(), Some("sentinel-password"));
                assert_eq!(master.notification_script.as_deref(), Some("/notify"));
                assert_eq!(
                    master.client_reconfig_script.as_deref(),
                    Some("/reconfigure")
                );
                assert_eq!(master.renamed_commands["SLAVEOF"], "custom-slaveof");
                assert_eq!(master.sentinels.len(), 2);
                let peer = &master.sentinels["192.168.1.9:26379"];
                assert_eq!(peer.runid.as_deref(), Some("retained-peer"));
                assert_eq!(peer.leader.as_deref(), Some("retained-vote"));
                assert_eq!(peer.leader_epoch, 4);
                assert_eq!(peer.last_hello_time, 1234);
                assert_eq!(master.slaves.len(), 3);
                assert!(!master.slaves.contains_key("10.0.0.3:6381"));
                for key in ["10.0.0.1:6379", abandoned_key, "10.0.0.4:6382"] {
                    let slave = &master.slaves[key];
                    assert_eq!(slave.flags, InstanceFlags::SLAVE);
                    assert!(slave.runid.is_none());
                    assert!(slave.link.disconnected);
                    assert_eq!(slave.link.pending_commands, 0);
                    assert_eq!(slave.link.act_ping_time, now);
                    assert_eq!(slave.link.last_avail_time, now);
                    assert_eq!(slave.link.last_pong_time, now);
                    assert_eq!(slave.role_reported, crate::Role::Slave);
                    assert_eq!(slave.role_reported_time, now);
                    assert_eq!(slave.info_refresh, 0);
                    assert!(slave.info.is_none());
                    assert_eq!(slave.s_down_since_time, 0);
                    assert_eq!(slave.o_down_since_time, 0);
                    assert_eq!(slave.slave_reconf_sent_time, 0);
                    assert!(slave.slave_master_host.is_none());
                    assert!(slave.slave_master_port.is_none());
                    assert_eq!(slave.down_after_period, 7_000);
                    assert_eq!(slave.quorum, 2);
                }
            }
            assert!(crate::failover::failover_step(&mut state, "mymaster", now).is_empty());

            // Fresh probes reveal that the abandoned candidate really became a
            // primary. Honor the normal grace period, then demote it toward the
            // authoritative primary through the production repair state machine.
            let probed = now + 1;
            {
                let master = state.get_master_mut("mymaster").unwrap();
                crate::health::record_info_response(master, "role:master\r\n", probed);
                crate::failover::apply_replica_probe(
                    master,
                    abandoned_key,
                    probed,
                    Some("role:master\r\n"),
                );
            }
            let grace = state.debug_config.publish_period * 4;
            assert!(
                crate::failover::failover_step(&mut state, "mymaster", probed + grace).is_empty()
            );
            let repaired = probed + grace + 1;
            {
                let master = state.get_master_mut("mymaster").unwrap();
                crate::health::record_info_response(master, "role:master\r\n", repaired);
                crate::failover::apply_replica_probe(
                    master,
                    abandoned_key,
                    repaired,
                    Some("role:master\r\n"),
                );
            }
            let actions = crate::failover::failover_step(&mut state, "mymaster", repaired);
            assert_eq!(
                actions,
                vec![crate::failover::FailoverIo::ReconfigureReplica {
                    master_name: "mymaster".to_string(),
                    replica_key: abandoned_key.to_string(),
                    ip: "10.0.0.2".to_string(),
                    port: 6380,
                    new_ip: "10.0.0.3".to_string(),
                    new_port: 6381,
                }]
            );
            crate::failover::apply_failover_io_result(&mut state, &actions[0], true, repaired);
            {
                let master = state.get_master_mut("mymaster").unwrap();
                crate::failover::apply_replica_probe(
                    master,
                    abandoned_key,
                    repaired + 1,
                    Some(concat!(
                        "role:slave\r\n",
                        "master_host:10.0.0.3\r\n",
                        "master_port:6381\r\n",
                        "master_link_status:up\r\n",
                    )),
                );
                assert_eq!(master.slaves[abandoned_key].flags, InstanceFlags::SLAVE);
            }
            assert!(
                crate::failover::failover_step(&mut state, "mymaster", repaired + 2).is_empty()
            );
        }
    }

    #[test]
    fn epoch_only_hello_preserves_failover_and_replica_observations() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        let flags = InstanceFlags::MASTER
            .union(InstanceFlags::FAILOVER_IN_PROGRESS)
            .union(InstanceFlags::FORCE_FAILOVER);
        let slave_flags = InstanceFlags::SLAVE
            .union(InstanceFlags::PROMOTED)
            .union(InstanceFlags::RECONF_SENT);
        {
            let master = state.get_master_mut("mymaster").unwrap();
            master.flags = flags;
            master.runid = Some("same-primary".to_string());
            master.info_refresh = 900;
            master.info = Some("role:master\r\n".to_string());
            master.link.pending_commands = 2;
            master.leader = Some("leader".to_string());
            master.failover_state = crate::FailoverState::WaitPromotion;
            master.failover_start_time = 800;
            master.failover_state_change_time = 850;
            let mut slave = SentinelRedisInstance::new_master(
                "10.0.0.2:6380",
                SentinelAddr::new("10.0.0.2", 6380),
                2,
            );
            slave.flags = slave_flags;
            slave.runid = Some("same-replica".to_string());
            slave.info_refresh = 901;
            slave.slave_reconf_sent_time = 902;
            master.promoted_slave = Some(Box::new(slave.clone()));
            master.slaves.insert(slave.name.clone(), slave);
        }
        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "sender".to_string(),
            current_epoch: 5,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 5,
        };
        let action = process_hello_message(&state, &hello, 1000);
        apply_discovery_action(&mut state, action, 1000);
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.config_epoch, 5);
        assert_eq!(master.flags, flags);
        assert_eq!(master.runid.as_deref(), Some("same-primary"));
        assert_eq!(master.info_refresh, 900);
        assert_eq!(master.info.as_deref(), Some("role:master\r\n"));
        assert_eq!(master.link.pending_commands, 2);
        assert_eq!(master.leader.as_deref(), Some("leader"));
        assert_eq!(master.failover_state, crate::FailoverState::WaitPromotion);
        assert_eq!(master.failover_start_time, 800);
        assert_eq!(master.failover_state_change_time, 850);
        assert!(master.promoted_slave.is_some());
        assert_eq!(master.slaves.len(), 1);
        let slave = &master.slaves["10.0.0.2:6380"];
        assert_eq!(slave.flags, slave_flags);
        assert_eq!(slave.runid.as_deref(), Some("same-replica"));
        assert_eq!(slave.info_refresh, 901);
        assert_eq!(slave.slave_reconf_sent_time, 902);
        assert!(!slave.link.disconnected);
        assert!(state.scripts_queue.is_empty());
    }

    #[test]
    fn process_hello_updates_master_addr() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "other123".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.2".to_string(),
            master_port: 6380,
            master_config_epoch: 5,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));

        apply_discovery_action(&mut state, action, 1000);
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.addr.hostname, "10.0.0.2");
        assert_eq!(master.addr.port, 6380);
        assert_eq!(master.config_epoch, 5);
    }

    #[test]
    fn process_hello_advances_current_epoch() {
        let mut state = SentinelState::new();
        state.current_epoch = 2;
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "other123".to_string(),
            current_epoch: 7,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        apply_discovery_action(&mut state, action, 1000);

        assert_eq!(state.current_epoch, 7);
    }

    #[test]
    fn process_hello_updates_master_config_epoch_without_address_change() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "other123".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 5,
        };

        let action = process_hello_message(&state, &hello, 1000);
        apply_discovery_action(&mut state, action, 1000);

        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.addr.hostname, "10.0.0.1");
        assert_eq!(master.addr.port, 6379);
        assert_eq!(master.config_epoch, 5);
    }

    #[test]
    fn process_hello_replaces_same_runid_at_new_address() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        let old_key = "192.168.1.2:26379".to_string();
        let old_addr = SentinelAddr::new("192.168.1.2", 26379);
        let mut old_sentinel = SentinelRedisInstance::new_master(&old_key, old_addr, 0);
        old_sentinel.flags = InstanceFlags::SENTINEL;
        old_sentinel.runid = Some("same-runid".to_string());
        state
            .get_master_mut("mymaster")
            .unwrap()
            .sentinels
            .insert(old_key.clone(), old_sentinel);

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.3".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "same-runid".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));
        apply_discovery_action(&mut state, action, 1000);

        let master = state.get_master("mymaster").unwrap();
        assert!(!master.sentinels.contains_key(&old_key));
        let moved = master.sentinels.get("192.168.1.3:26379").unwrap();
        assert_eq!(moved.runid.as_deref(), Some("same-runid"));
        assert_eq!(master.sentinels.len(), 1);
    }

    #[test]
    fn process_hello_updates_same_runid_address_across_masters() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        state.monitor("othermaster", "10.0.0.2", 6379, 2).unwrap();

        let old_key = "192.168.1.2:26379".to_string();
        for master_name in ["mymaster", "othermaster"] {
            let mut old_sentinel = SentinelRedisInstance::new_master(
                &old_key,
                SentinelAddr::new("192.168.1.2", 26379),
                0,
            );
            old_sentinel.flags = InstanceFlags::SENTINEL;
            old_sentinel.runid = Some("same-runid".to_string());
            old_sentinel.leader = Some(format!("{master_name}-leader"));
            state
                .get_master_mut(master_name)
                .unwrap()
                .sentinels
                .insert(old_key.clone(), old_sentinel);
        }

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.3".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "same-runid".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));
        apply_discovery_action(&mut state, action, 1000);

        let new_key = "192.168.1.3:26379";
        let master = state.get_master("mymaster").unwrap();
        assert!(!master.sentinels.contains_key(&old_key));
        assert_eq!(
            master
                .sentinels
                .get(new_key)
                .and_then(|sentinel| sentinel.runid.as_deref()),
            Some("same-runid")
        );

        let other_master = state.get_master("othermaster").unwrap();
        assert!(!other_master.sentinels.contains_key(&old_key));
        let updated = other_master.sentinels.get(new_key).unwrap();
        assert_eq!(updated.addr.hostname, "192.168.1.3");
        assert_eq!(updated.runid.as_deref(), Some("same-runid"));
        assert_eq!(updated.leader.as_deref(), Some("othermaster-leader"));
    }

    #[test]
    fn process_hello_replaces_same_address_new_runid_across_masters() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "10.0.0.1", 6379, 2).unwrap();
        state.monitor("othermaster", "10.0.0.2", 6379, 2).unwrap();

        let stale_key = "192.168.1.2:26379".to_string();
        let mut stale_for_master = SentinelRedisInstance::new_master(
            &stale_key,
            SentinelAddr::new("192.168.1.2", 26379),
            0,
        );
        stale_for_master.flags = InstanceFlags::SENTINEL;
        stale_for_master.runid = Some("old-runid".to_string());
        state
            .get_master_mut("mymaster")
            .unwrap()
            .sentinels
            .insert(stale_key.clone(), stale_for_master);

        let other_key = "192.168.1.9:26379".to_string();
        let mut stale_for_other = SentinelRedisInstance::new_master(
            &other_key,
            SentinelAddr::new("192.168.1.9", 26379),
            0,
        );
        stale_for_other.flags = InstanceFlags::SENTINEL;
        stale_for_other.runid = Some("old-runid".to_string());
        state
            .get_master_mut("othermaster")
            .unwrap()
            .sentinels
            .insert(other_key, stale_for_other);

        let hello = HelloMessage {
            sentinel_ip: "192.168.1.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "new-runid".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };

        let action = process_hello_message(&state, &hello, 1000);
        assert!(matches!(action, DiscoveryAction::AddSentinel { .. }));
        apply_discovery_action(&mut state, action, 1000);

        let master = state.get_master("mymaster").unwrap();
        let replacement = master.sentinels.get(&stale_key).unwrap();
        assert_eq!(replacement.runid.as_deref(), Some("new-runid"));
        let other_master = state.get_master("othermaster").unwrap();
        assert!(other_master.sentinels.is_empty());
    }

    #[test]
    fn parse_replica_info() {
        let info = r#"
# Replication
role:master
connected_slaves:2
slave0:ip=10.0.0.10,port=6379,state=online,offset=12345,lag=0
slave1:ip=10.0.0.11,port=6379,state=online,offset=12340,lag=1
"#;

        let replicas = parse_replica_info_from_master(info);
        assert_eq!(replicas.len(), 2);
        assert_eq!(replicas[0].ip, "10.0.0.10");
        assert_eq!(replicas[0].port, 6379);
        assert_eq!(replicas[0].slave_repl_offset, 12345);
        assert_eq!(replicas[1].ip, "10.0.0.11");
    }

    #[test]
    fn parse_replica_info_accepts_legacy_slave_rows() {
        let info = r#"
# Replication
role:master
connected_slaves:1
slave0:10.0.0.10,6379,online
"#;

        let replicas = parse_replica_info_from_master(info);
        assert_eq!(replicas.len(), 1);
        assert_eq!(replicas[0].ip, "10.0.0.10");
        assert_eq!(replicas[0].port, 6379);
        assert_eq!(replicas[0].flags, "online");
    }

    #[test]
    fn discover_replicas_adds_new() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        master.down_after_period = 7_000;

        let replicas = vec![ReplicaInfo {
            ip: "10.0.0.10".to_string(),
            port: 6379,
            runid: None,
            flags: "online".to_string(),
            master_link_status: "up".to_string(),
            master_link_down_time: 0,
            slave_priority: 100,
            slave_repl_offset: 12345,
        }];

        discover_replicas_from_info(&mut master, &replicas, 1000);
        assert_eq!(master.slaves.len(), 1);
        assert!(master.slaves.contains_key("10.0.0.10:6379"));
        let Some(replica) = master.slaves.get("10.0.0.10:6379") else {
            assert!(
                master.slaves.contains_key("10.0.0.10:6379"),
                "replica was inserted"
            );
            return;
        };
        assert_eq!(replica.link.refcount, 1);
        assert!(replica.link.disconnected);
        assert_eq!(replica.link.act_ping_time, 1000);
        assert_eq!(replica.link.last_avail_time, 1000);
        assert_eq!(replica.link.last_pong_time, 1000);
        assert_eq!(replica.role_reported_time, 1000);
        assert_eq!(replica.down_after_period, 7_000);
    }

    #[test]
    fn prune_stale_sentinels_removes_old() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);

        for (key, last_hello_time) in [
            ("stale", 39_999),
            ("boundary", 40_000),
            ("live", 99_999),
            ("future", 100_001),
        ] {
            let sentinel_addr = SentinelAddr::new(key, 26_379);
            let mut sentinel = SentinelRedisInstance::new_master(key, sentinel_addr, 0);
            sentinel.flags = InstanceFlags::SENTINEL;
            sentinel.last_hello_time = last_hello_time;
            master.sentinels.insert(key.to_string(), sentinel);
        }

        assert_eq!(master.sentinels.len(), 4);
        prune_stale_sentinels(&mut master, 100000, 60000);
        assert_eq!(master.sentinels.len(), 3);
        assert!(!master.sentinels.contains_key("stale"));
        assert!(master.sentinels.contains_key("boundary"));
        assert!(master.sentinels.contains_key("live"));
        assert!(master.sentinels.contains_key("future"));
    }

    #[test]
    fn should_publish_hello_checks_interval() {
        let addr = SentinelAddr::new("10.0.0.1", 6379);
        let mut master = SentinelRedisInstance::new_master("mymaster", addr, 2);
        master.last_pub_time = 1000;

        assert!(!should_publish_hello(&master, 1500));
        assert!(!should_publish_hello(&master, 3000));
        assert!(should_publish_hello(&master, 3001));
    }

    #[test]
    fn sentinel_address_switch_emits_address_switch_not_plus_sentinel() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 2).unwrap();
        let _ = state.drain_pubsub_events();

        let peer_runid = "1111111111111111111111111111111111111111".to_string();
        let first_hello = HelloMessage {
            sentinel_ip: "10.0.0.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: peer_runid.clone(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "127.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };
        let action1 = process_hello_message(&state, &first_hello, 1000);
        apply_discovery_action(&mut state, action1, 1000);
        let events1 = state.drain_pubsub_events();
        assert_eq!(events1.len(), 2);
        assert_eq!(events1[0].0, "+sentinel");
        assert_eq!(events1[1], ("+new-epoch".to_string(), "1".to_string()));

        let switched_hello = HelloMessage {
            sentinel_ip: "10.0.0.9".to_string(),
            sentinel_port: 26380,
            ..first_hello
        };
        let action2 = process_hello_message(&state, &switched_hello, 2000);
        apply_discovery_action(&mut state, action2, 2000);
        let events2 = state.drain_pubsub_events();
        assert_eq!(events2.len(), 1);
        assert_eq!(events2[0].0, "+sentinel-address-switch");
        assert!(
            events2[0]
                .1
                .contains("master mymaster 127.0.0.1 6379 ip 10.0.0.9 port 26380 for 1111"),
            "{:?}",
            events2[0]
        );

        // New sentinel runid reusing the same ip:port emits +sentinel-invalid-addr
        // before removing the obsolete sentinel and adding the new one.
        let replaced_hello = HelloMessage {
            sentinel_ip: "10.0.0.9".to_string(),
            sentinel_port: 26380,
            sentinel_runid: "2222222222222222222222222222222222222222".to_string(),
            current_epoch: 1,
            master_name: "mymaster".to_string(),
            master_ip: "127.0.0.1".to_string(),
            master_port: 6379,
            master_config_epoch: 0,
        };
        let action3 = process_hello_message(&state, &replaced_hello, 3000);
        apply_discovery_action(&mut state, action3, 3000);
        let events3 = state.drain_pubsub_events();
        assert_eq!(events3.len(), 2);
        assert_eq!(events3[0].0, "+sentinel-invalid-addr");
        assert!(events3[0].1.contains(&peer_runid), "{:?}", events3[0]);
        assert_eq!(events3[1].0, "+sentinel");
    }

    #[test]
    fn pending_pubsub_events_queue_is_bounded() {
        let mut state = SentinelState::new();
        for i in 0..(crate::SENTINEL_PUBSUB_EVENT_MAX_QUEUE + 10) {
            state.record_pubsub_event("+sdown", &format!("ev-{i}"));
        }
        let events = state.drain_pubsub_events();
        assert_eq!(events.len(), crate::SENTINEL_PUBSUB_EVENT_MAX_QUEUE);
        assert_eq!(events[0].1, "ev-10");
    }

    #[test]
    fn hello_notifies_epoch_and_configuration_warnings_but_not_discovery_notice() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 2).unwrap();
        state
            .get_master_mut("mymaster")
            .unwrap()
            .notification_script = Some("/notify".to_string());
        let peer = "a".repeat(40);
        let hello = HelloMessage {
            sentinel_ip: "10.0.0.2".to_string(),
            sentinel_port: 26379,
            sentinel_runid: peer.clone(),
            current_epoch: 5,
            master_name: "mymaster".to_string(),
            master_ip: "127.0.0.9".to_string(),
            master_port: 6380,
            master_config_epoch: 5,
        };
        let action = process_hello_message(&state, &hello, 1000);
        apply_discovery_action(&mut state, action, 1000);
        let peer_description = format!("sentinel {peer} 10.0.0.2 26379 @ mymaster 127.0.0.1 6379");
        let events = state.drain_pubsub_events();
        assert_eq!(
            events,
            vec![
                ("+sentinel".to_string(), peer_description.clone()),
                ("+new-epoch".to_string(), "5".to_string()),
                ("+config-update-from".to_string(), peer_description.clone()),
                (
                    "+switch-master".to_string(),
                    "mymaster 127.0.0.1 6379 127.0.0.9 6380".to_string()
                )
            ]
        );
        assert_eq!(state.scripts_queue.len(), 3);
        assert_eq!(state.scripts_queue[0].args, vec!["+new-epoch", "5"]);
        assert_eq!(
            state.scripts_queue[1].args,
            vec!["+config-update-from".to_string(), peer_description]
        );
        assert_eq!(
            state.scripts_queue[2].args,
            vec!["+switch-master", "mymaster 127.0.0.1 6379 127.0.0.9 6380"]
        );
        let action = process_hello_message(&state, &hello, 2000);
        apply_discovery_action(&mut state, action, 2000);
        assert!(state.drain_pubsub_events().is_empty());
        assert_eq!(state.scripts_queue.len(), 3);
    }
}
