#![forbid(unsafe_code)]

pub mod commands;
pub mod consensus;
pub mod discovery;
pub mod failover;
pub mod health;

use std::collections::{HashMap, VecDeque};

pub const PING_PERIOD_MS: u64 = 1000;
pub const INFO_PERIOD_MS: u64 = 10000;
pub const ASK_PERIOD_MS: u64 = 1000;
pub const PUBLISH_PERIOD_MS: u64 = 2000;
pub const DEFAULT_DOWN_AFTER_MS: u64 = 30000;
pub const TILT_TRIGGER_MS: u64 = 2000;
pub const TILT_PERIOD_MS: u64 = 30000;
pub const SLAVE_RECONF_TIMEOUT_MS: u64 = 10000;
pub const MIN_LINK_RECONNECT_PERIOD_MS: u64 = 15000;
pub const ELECTION_TIMEOUT_MS: u64 = 10000;
pub const SCRIPT_MAX_RUNTIME_MS: u64 = 60000;
pub const SCRIPT_RETRY_DELAY_MS: u64 = 30000;
pub const DEFAULT_FAILOVER_TIMEOUT_MS: u64 = 180000;
pub const SENTINEL_SCRIPT_MAX_QUEUE: usize = 256;
pub const SENTINEL_SCRIPT_MAX_RUNNING: usize = 16;
pub const SENTINEL_SCRIPT_MAX_RETRY: u32 = 10;
pub const SENTINEL_PUBSUB_EVENT_MAX_QUEUE: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentinelDebugConfig {
    pub info_period: u64,
    pub ping_period: u64,
    pub ask_period: u64,
    pub publish_period: u64,
    pub default_down_after: u64,
    pub default_failover_timeout: u64,
    pub tilt_trigger: u64,
    pub tilt_period: u64,
    pub slave_reconf_timeout: u64,
    pub min_link_reconnect_period: u64,
    pub election_timeout: u64,
    pub script_max_runtime: u64,
    pub script_retry_delay: u64,
}

impl Default for SentinelDebugConfig {
    fn default() -> Self {
        Self {
            info_period: INFO_PERIOD_MS,
            ping_period: PING_PERIOD_MS,
            ask_period: ASK_PERIOD_MS,
            publish_period: PUBLISH_PERIOD_MS,
            default_down_after: DEFAULT_DOWN_AFTER_MS,
            default_failover_timeout: DEFAULT_FAILOVER_TIMEOUT_MS,
            tilt_trigger: TILT_TRIGGER_MS,
            tilt_period: TILT_PERIOD_MS,
            slave_reconf_timeout: SLAVE_RECONF_TIMEOUT_MS,
            min_link_reconnect_period: MIN_LINK_RECONNECT_PERIOD_MS,
            election_timeout: ELECTION_TIMEOUT_MS,
            script_max_runtime: SCRIPT_MAX_RUNTIME_MS,
            script_retry_delay: SCRIPT_RETRY_DELAY_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SimFailureFlags(u8);

impl SimFailureFlags {
    pub const CRASH_AFTER_ELECTION: Self = Self(1 << 0);
    pub const CRASH_AFTER_PROMOTION: Self = Self(1 << 1);

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InstanceFlags(u16);

impl InstanceFlags {
    pub const MASTER: Self = Self(1 << 0);
    pub const SLAVE: Self = Self(1 << 1);
    pub const SENTINEL: Self = Self(1 << 2);
    pub const S_DOWN: Self = Self(1 << 3);
    pub const O_DOWN: Self = Self(1 << 4);
    pub const MASTER_DOWN: Self = Self(1 << 5);
    pub const FAILOVER_IN_PROGRESS: Self = Self(1 << 6);
    pub const PROMOTED: Self = Self(1 << 7);
    pub const RECONF_SENT: Self = Self(1 << 8);
    pub const RECONF_INPROG: Self = Self(1 << 9);
    pub const RECONF_DONE: Self = Self(1 << 10);
    pub const FORCE_FAILOVER: Self = Self(1 << 11);
    pub const SCRIPT_KILL_SENT: Self = Self(1 << 12);
    pub const MASTER_REBOOT: Self = Self(1 << 13);

    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailoverState {
    #[default]
    None,
    WaitStart,
    SelectSlave,
    SendSlaveofNoone,
    WaitPromotion,
    ReconfSlaves,
    UpdateConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    #[default]
    Unknown,
    Master,
    Slave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkStatus {
    #[default]
    Down,
    Up,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentinelAddr {
    pub hostname: String,
    pub ip: String,
    pub port: u16,
}

impl SentinelAddr {
    #[must_use]
    pub fn new(hostname: impl Into<String>, port: u16) -> Self {
        let hostname = hostname.into();
        Self {
            ip: hostname.clone(),
            hostname,
            port,
        }
    }

    #[must_use]
    pub fn new_with_ip(hostname: impl Into<String>, ip: impl Into<String>, port: u16) -> Self {
        Self {
            hostname: hostname.into(),
            ip: ip.into(),
            port,
        }
    }

    #[must_use]
    pub fn announced_host(&self, announce_hostnames: bool) -> &str {
        if announce_hostnames {
            &self.hostname
        } else {
            &self.ip
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct InstanceLink {
    pub refcount: u32,
    pub disconnected: bool,
    pub pending_commands: u32,
    pub cc_conn_time: u64,
    pub pc_conn_time: u64,
    pub pc_last_activity: u64,
    pub last_avail_time: u64,
    pub act_ping_time: u64,
    pub last_ping_time: u64,
    pub last_pong_time: u64,
    pub last_reconn_time: u64,
}

#[derive(Debug, Clone)]
pub struct SentinelRedisInstance {
    pub flags: InstanceFlags,
    pub name: String,
    pub runid: Option<String>,
    pub config_epoch: u64,

    pub addr: SentinelAddr,
    pub link: InstanceLink,

    pub last_pub_time: u64,
    pub last_hello_time: u64,
    pub last_master_down_reply_time: u64,
    pub s_down_since_time: u64,
    pub o_down_since_time: u64,
    pub down_after_period: u64,
    pub info_refresh: u64,
    pub info: Option<String>,

    pub role_reported: Role,
    pub role_reported_time: u64,

    pub sentinels: HashMap<String, SentinelRedisInstance>,
    pub slaves: HashMap<String, SentinelRedisInstance>,
    pub quorum: u32,
    pub parallel_syncs: i32,
    pub auth_pass: Option<String>,
    pub auth_user: Option<String>,

    pub master_link_down_time: u64,
    pub slave_priority: u32,
    pub replica_announced: bool,
    pub slave_repl_offset: u64,
    pub slave_master_host: Option<String>,
    pub slave_master_port: Option<u16>,
    pub slave_master_link_status: LinkStatus,
    pub slave_conf_change_time: u64,
    pub slave_reconf_sent_time: u64,

    pub leader: Option<String>,
    pub leader_epoch: u64,
    pub failover_epoch: u64,
    pub failover_state: FailoverState,
    pub failover_state_change_time: u64,
    pub failover_start_time: u64,
    pub failover_timeout: u64,
    pub promoted_slave: Option<Box<SentinelRedisInstance>>,
    pub master_reboot_down_after_period: u64,

    pub renamed_commands: HashMap<String, String>,
    pub notification_script: Option<String>,
    pub client_reconfig_script: Option<String>,
    /// INFO-confirmed promotion, drained by the failover tick before topology reset.
    pub(crate) pending_client_reconfig: Option<(SentinelAddr, SentinelAddr)>,
}

impl SentinelRedisInstance {
    #[must_use]
    pub fn new_master(name: impl Into<String>, addr: SentinelAddr, quorum: u32) -> Self {
        Self {
            flags: InstanceFlags::MASTER,
            name: name.into(),
            runid: None,
            config_epoch: 0,
            addr,
            link: InstanceLink::default(),
            last_pub_time: 0,
            last_hello_time: 0,
            last_master_down_reply_time: 0,
            s_down_since_time: 0,
            o_down_since_time: 0,
            down_after_period: DEFAULT_DOWN_AFTER_MS,
            info_refresh: 0,
            info: None,
            role_reported: Role::Unknown,
            role_reported_time: 0,
            sentinels: HashMap::new(),
            slaves: HashMap::new(),
            quorum,
            parallel_syncs: 1,
            auth_pass: None,
            auth_user: None,
            master_link_down_time: 0,
            slave_priority: 100,
            replica_announced: true,
            slave_repl_offset: 0,
            slave_master_host: None,
            slave_master_port: None,
            slave_master_link_status: LinkStatus::Down,
            slave_conf_change_time: 0,
            slave_reconf_sent_time: 0,
            leader: None,
            leader_epoch: 0,
            failover_epoch: 0,
            failover_state: FailoverState::None,
            failover_state_change_time: 0,
            failover_start_time: 0,
            failover_timeout: DEFAULT_FAILOVER_TIMEOUT_MS,
            promoted_slave: None,
            master_reboot_down_after_period: 0,
            renamed_commands: HashMap::new(),
            notification_script: None,
            client_reconfig_script: None,
            pending_client_reconfig: None,
        }
    }

    pub fn initialize_created_link_state(&mut self, now: u64) {
        self.link.refcount = 1;
        self.link.disconnected = true;
        self.link.act_ping_time = now;
        self.link.last_ping_time = 0;
        self.link.last_avail_time = now;
        self.link.last_pong_time = now;
        self.last_pub_time = now;
        self.last_hello_time = now;
        self.last_master_down_reply_time = now;
        self.role_reported_time = now;
        self.slave_conf_change_time = now;
        self.role_reported = if self.is_master() {
            Role::Master
        } else if self.is_slave() {
            Role::Slave
        } else {
            Role::Unknown
        };
    }

    /// The INFO-confirmed primary is authoritative before the remaining
    /// replicas finish reconfiguration and the instance topology is reset.
    #[must_use]
    pub(crate) fn current_master_addr(&self) -> &SentinelAddr {
        if self.flags.contains(InstanceFlags::FAILOVER_IN_PROGRESS)
            && matches!(
                self.failover_state,
                FailoverState::ReconfSlaves | FailoverState::UpdateConfig
            )
            && let Some(promoted) = self.promoted_slave.as_deref()
        {
            return &promoted.addr;
        }
        &self.addr
    }

    #[must_use]
    pub fn is_master(&self) -> bool {
        self.flags.contains(InstanceFlags::MASTER)
    }

    #[must_use]
    pub fn is_slave(&self) -> bool {
        self.flags.contains(InstanceFlags::SLAVE)
    }

    #[must_use]
    pub fn is_sentinel(&self) -> bool {
        self.flags.contains(InstanceFlags::SENTINEL)
    }

    #[must_use]
    pub fn is_s_down(&self) -> bool {
        self.flags.contains(InstanceFlags::S_DOWN)
    }

    #[must_use]
    pub fn is_o_down(&self) -> bool {
        self.flags.contains(InstanceFlags::O_DOWN)
    }

    pub fn set_s_down(&mut self, down: bool, now: u64) {
        if down {
            if !self.is_s_down() {
                self.flags.insert(InstanceFlags::S_DOWN);
                self.s_down_since_time = now;
            }
        } else {
            self.flags.remove(InstanceFlags::S_DOWN);
            self.flags.remove(InstanceFlags::SCRIPT_KILL_SENT);
            // Retain the last down time for topology-repair grace periods.
        }
    }

    pub fn set_o_down(&mut self, down: bool, now: u64) {
        if down {
            if !self.is_o_down() {
                self.flags.insert(InstanceFlags::O_DOWN);
                self.o_down_since_time = now;
            }
        } else {
            self.flags.remove(InstanceFlags::O_DOWN);
            // Retain the last down time for topology-repair grace periods.
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScriptJob {
    pub path: String,
    pub args: Vec<String>,
    pub retry_count: u32,
    pub pid: Option<i64>,
    pub start_time_ms: u64,
}

#[derive(Debug)]
pub struct SentinelState {
    pub myid: [u8; 40],
    pub current_epoch: u64,
    pub masters: HashMap<String, SentinelRedisInstance>,
    pub tilt: bool,
    pub tilt_start_time: u64,
    pub previous_time: u64,
    pub running_scripts: usize,
    pub scripts_queue: Vec<ScriptJob>,
    pub announce_ip: Option<String>,
    pub announce_port: Option<u16>,
    pub listening_port: u16,
    pub sentinel_auth_pass: Option<String>,
    pub sentinel_auth_user: Option<String>,
    pub resolve_hostnames: bool,
    pub announce_hostnames: bool,
    pub deny_scripts_reconfig: bool,
    pub simfailure_flags: SimFailureFlags,
    pub loglevel: String,
    pub debug_config: SentinelDebugConfig,
    pub config_file_path: Option<std::path::PathBuf>,
    pub(crate) running_script_children: HashMap<i64, std::process::Child>,
    /// Sentinel Pub/Sub events (`+monitor`, `-monitor`, `+sentinel`, `+sdown`,
    /// `+odown`, `+switch-master`, etc.) queued for delivery to local
    /// `SUBSCRIBE` / `PSUBSCRIBE` clients (mirrors `sentinel.c::sentinelEvent`).
    pub pending_pubsub_events: VecDeque<(String, String)>,
}

impl Default for SentinelState {
    fn default() -> Self {
        Self::new()
    }
}

/// Generate a unique 40-char lowercase-hex run id for this sentinel instance,
/// the analogue of redis's `server.runid` (getRandomHexChars). It must differ
/// between instances: sentinels identify peers by run id, and a sentinel drops
/// its OWN hello messages by matching `hello.sentinel_runid == myid`
/// (discovery.rs) — a shared constant id would make every sentinel treat its
/// peers' hellos as its own and break multi-sentinel discovery/consensus.
/// (frankenredis-pkdgs)
///
/// Pure safe std: a SplitMix64 stream seeded from the wall-clock nanosecond
/// counter mixed with a process-global sequence counter, so two instances
/// constructed in the same process (or the same nanosecond) still diverge.
#[must_use]
pub fn generate_run_id() -> [u8; 40] {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u64, |d| d.as_nanos() as u64);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut state = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    let mut out = [0u8; 40];
    // 40 hex nibbles = 3 SplitMix64 words (16 + 16 + 8 nibbles).
    for chunk in out.chunks_mut(16) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        for (i, b) in chunk.iter_mut().enumerate() {
            let nibble = ((z >> (i * 4)) & 0xf) as u8;
            *b = if nibble < 10 {
                b'0' + nibble
            } else {
                b'a' + (nibble - 10)
            };
        }
    }
    out
}

impl SentinelState {
    #[must_use]
    pub fn new() -> Self {
        let myid = generate_run_id();
        Self {
            myid,
            current_epoch: 0,
            masters: HashMap::new(),
            tilt: false,
            tilt_start_time: 0,
            previous_time: 0,
            running_scripts: 0,
            scripts_queue: Vec::new(),
            announce_ip: None,
            announce_port: None,
            listening_port: 26379,
            sentinel_auth_pass: None,
            sentinel_auth_user: None,
            resolve_hostnames: false,
            announce_hostnames: false,
            deny_scripts_reconfig: true,
            simfailure_flags: SimFailureFlags::empty(),
            loglevel: "notice".to_string(),
            debug_config: SentinelDebugConfig::default(),
            config_file_path: None,
            running_script_children: HashMap::new(),
            pending_pubsub_events: VecDeque::new(),
        }
    }

    pub fn monitor(
        &mut self,
        name: impl Into<String>,
        hostname: impl Into<String>,
        port: u16,
        quorum: u32,
    ) -> Result<(), &'static str> {
        self.monitor_addr(name, SentinelAddr::new(hostname, port), quorum)
    }

    pub fn monitor_addr(
        &mut self,
        name: impl Into<String>,
        addr: SentinelAddr,
        quorum: u32,
    ) -> Result<(), &'static str> {
        if quorum == 0 {
            return Err("ERR Quorum must be 1 or greater.");
        }
        self.monitor_addr_after_quorum_validation(name, addr, quorum)
    }

    pub(crate) fn monitor_addr_after_quorum_validation(
        &mut self,
        name: impl Into<String>,
        addr: SentinelAddr,
        quorum: u32,
    ) -> Result<(), &'static str> {
        let name = name.into();
        if self.masters.contains_key(&name) {
            return Err("ERR Duplicate master name.");
        }
        let mut instance = SentinelRedisInstance::new_master(&name, addr, quorum);
        instance.initialize_created_link_state(self.previous_time);
        self.masters.insert(name, instance);
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<(), &'static str> {
        if self.masters.remove(name).is_some() {
            Ok(())
        } else {
            Err("ERR No such master with that name")
        }
    }

    #[must_use]
    pub fn get_master(&self, name: &str) -> Option<&SentinelRedisInstance> {
        self.masters.get(name)
    }

    #[must_use]
    pub fn get_master_mut(&mut self, name: &str) -> Option<&mut SentinelRedisInstance> {
        self.masters.get_mut(name)
    }

    pub fn check_tilt(&mut self, now: u64) {
        if self.previous_time == 0 {
            self.previous_time = now;
            return;
        }
        let moved_backward = now < self.previous_time;
        let moved_too_far_forward = now
            .checked_sub(self.previous_time)
            .is_some_and(|delta| delta > self.debug_config.tilt_trigger);
        if moved_backward || moved_too_far_forward {
            self.tilt = true;
            self.tilt_start_time = now;
            self.record_pubsub_event("+tilt", "#tilt mode entered");
        } else if self.tilt
            && now.saturating_sub(self.tilt_start_time) >= self.debug_config.tilt_period
        {
            self.tilt = false;
            self.record_pubsub_event("-tilt", "#tilt mode exited");
        }
        self.previous_time = now;
    }

    #[must_use]
    pub fn myid_hex(&self) -> String {
        String::from_utf8_lossy(&self.myid).into_owned()
    }

    pub fn flush_config_if_configured(&self) {
        if let Err(err) = self.flush_config() {
            eprintln!(
                "WARNING: Sentinel was not able to save the new configuration on disk!!!: {err}"
            );
        }
    }

    /// Persist the current Sentinel state without discarding the server directives
    /// in its shared configuration file. Explicit commands return the error;
    /// automatic state changes log it, matching Redis's sentinelFlushConfig.
    pub fn flush_config(&self) -> std::io::Result<()> {
        let Some(path) = &self.config_file_path else {
            return Ok(());
        };
        rewrite_sentinel_config_with_sync(self, path, std::fs::File::sync_all)
    }

    pub fn queue_script_job(&mut self, path: String, args: Vec<String>) {
        self.scripts_queue.push(ScriptJob {
            path,
            args,
            retry_count: 0,
            pid: None,
            start_time_ms: 0,
        });
        // sentinelScheduleScriptExecution retains the newest callback and
        // removes the oldest non-running job, including one awaiting retry.
        // Running children must stay tracked until they are reaped. The
        // scheduler's 16-child limit leaves waiting jobs in a full 256-job
        // queue; even an all-running injected state can safely discard the
        // newly appended job instead of a running child's record.
        if self.scripts_queue.len() > SENTINEL_SCRIPT_MAX_QUEUE
            && let Some(index) = self.scripts_queue.iter().position(|job| job.pid.is_none())
        {
            self.scripts_queue.remove(index);
        }
    }

    pub fn record_pubsub_event(&mut self, event_type: &str, event_description: &str) {
        if self.pending_pubsub_events.len() >= SENTINEL_PUBSUB_EVENT_MAX_QUEUE {
            self.pending_pubsub_events.pop_front();
        }
        self.pending_pubsub_events
            .push_back((event_type.to_string(), event_description.to_string()));
    }

    pub fn drain_pubsub_events(&mut self) -> Vec<(String, String)> {
        self.pending_pubsub_events.drain(..).collect()
    }

    /// Emit startup events only after the complete configuration has been read,
    /// when each master's notification-script and hostname policy are available.
    pub fn generate_initial_monitor_events(&mut self) {
        let mut names: Vec<_> = self.masters.keys().cloned().collect();
        names.sort();
        for name in names {
            if let Some(master) = self.masters.get(&name) {
                let description = format!(
                    "master {} {} {} quorum {}",
                    master.name,
                    master.addr.announced_host(self.announce_hostnames),
                    master.addr.port,
                    master.quorum
                );
                self.queue_notification_script(&name, "+monitor", &description);
            }
        }
    }

    /// Publish an instance-associated warning and queue its master's callback.
    /// Redis 7.2.4 only runs notification scripts for LL_WARNING events with a
    /// non-null instance. NOTICE/VERBOSE events and global +/-tilt events must
    /// use record_pubsub_event instead.
    pub fn queue_notification_script(
        &mut self,
        master_name: &str,
        event_type: &str,
        event_description: &str,
    ) {
        // Upstream sentinel.c::sentinelEvent publishes every Sentinel event on
        // local Pub/Sub unconditionally before checking notification-script.
        self.record_pubsub_event(event_type, event_description);
        let Some(path) = self
            .masters
            .get(master_name)
            .and_then(|m| m.notification_script.clone())
        else {
            return;
        };
        self.queue_script_job(
            path,
            vec![event_type.to_string(), event_description.to_string()],
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_client_reconfig_script(
        &mut self,
        master_name: &str,
        role: &str,
        state: &str,
        from_ip: &str,
        from_port: u16,
        to_ip: &str,
        to_port: u16,
    ) {
        let Some(path) = self
            .masters
            .get(master_name)
            .and_then(|m| m.client_reconfig_script.clone())
        else {
            return;
        };
        // Upstream sentinelRemoveMatchingScripts: cancel any older unstarted
        // client-reconfig jobs for the same master before queueing the newer state.
        self.scripts_queue.retain(|job| {
            !(job.pid.is_none()
                && job.path == path
                && job.args.first().is_some_and(|m| m == master_name))
        });
        self.queue_script_job(
            path,
            vec![
                master_name.to_string(),
                role.to_string(),
                state.to_string(),
                from_ip.to_string(),
                from_port.to_string(),
                to_ip.to_string(),
                to_port.to_string(),
            ],
        );
    }

    pub fn run_pending_scripts(&mut self, now_ms: u64) {
        let max_runtime = self.debug_config.script_max_runtime;
        let retry_delay = self.debug_config.script_retry_delay;

        // 1. Collect terminated scripts and kill timed-out scripts.
        let mut idx = 0;
        while idx < self.scripts_queue.len() {
            let Some(pid) = self.scripts_queue[idx].pid else {
                idx += 1;
                continue;
            };
            let Some(mut child) = self.running_script_children.remove(&pid) else {
                idx += 1;
                continue;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.running_scripts = self.running_scripts.saturating_sub(1);
                    let retryable = status.code().is_none_or(|c| c == 1);
                    if retryable
                        && self.scripts_queue[idx].retry_count + 1 < SENTINEL_SCRIPT_MAX_RETRY
                    {
                        let backoff = retry_delay
                            .saturating_mul(1u64 << self.scripts_queue[idx].retry_count.min(30));
                        self.scripts_queue[idx].retry_count += 1;
                        self.scripts_queue[idx].pid = None;
                        self.scripts_queue[idx].start_time_ms = now_ms.saturating_add(backoff);
                        idx += 1;
                    } else {
                        self.scripts_queue.remove(idx);
                    }
                }
                Ok(None) => {
                    if now_ms.saturating_sub(self.scripts_queue[idx].start_time_ms) > max_runtime {
                        let _ = child.kill();
                        let _ = child.wait();
                        self.running_scripts = self.running_scripts.saturating_sub(1);
                        if self.scripts_queue[idx].retry_count + 1 < SENTINEL_SCRIPT_MAX_RETRY {
                            let backoff = retry_delay.saturating_mul(
                                1u64 << self.scripts_queue[idx].retry_count.min(30),
                            );
                            self.scripts_queue[idx].retry_count += 1;
                            self.scripts_queue[idx].pid = None;
                            self.scripts_queue[idx].start_time_ms = now_ms.saturating_add(backoff);
                            idx += 1;
                        } else {
                            self.scripts_queue.remove(idx);
                        }
                    } else {
                        self.running_script_children.insert(pid, child);
                        idx += 1;
                    }
                }
                Err(_) => {
                    self.running_scripts = self.running_scripts.saturating_sub(1);
                    self.scripts_queue.remove(idx);
                }
            }
        }

        if self.tilt {
            return;
        }

        // 2. Spawn pending scripts up to SENTINEL_SCRIPT_MAX_RUNNING.
        let mut spawn_idx = 0;
        while spawn_idx < self.scripts_queue.len()
            && self.running_scripts < SENTINEL_SCRIPT_MAX_RUNNING
        {
            if self.scripts_queue[spawn_idx].pid.is_some()
                || self.scripts_queue[spawn_idx].start_time_ms > now_ms
            {
                spawn_idx += 1;
                continue;
            }
            let spawned = std::process::Command::new(&self.scripts_queue[spawn_idx].path)
                .args(&self.scripts_queue[spawn_idx].args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            match spawned {
                Ok(child) => {
                    let pid = i64::from(child.id());
                    self.scripts_queue[spawn_idx].pid = Some(pid);
                    self.scripts_queue[spawn_idx].start_time_ms = now_ms;
                    self.running_scripts += 1;
                    self.running_script_children.insert(pid, child);
                    spawn_idx += 1;
                }
                Err(_) => {
                    // Upstream child exits with _exit(2) on execve failure, which
                    // sentinelCollectTerminatedScripts removes without retrying.
                    self.scripts_queue.remove(spawn_idx);
                }
            }
        }
    }
}

fn parse_yes_no_token(token: &str) -> Result<bool, String> {
    if token.eq_ignore_ascii_case("yes") {
        Ok(true)
    } else if token.eq_ignore_ascii_case("no") {
        Ok(false)
    } else {
        Err(format!("Invalid yes/no value '{token}'"))
    }
}

struct ParsedSentinelDirective {
    line_number: usize,
    name: String,
    args: Vec<String>,
}

/// Prepare the whole replacement before touching the existing file. Non-Sentinel
/// lines retain their original bytes, including comments, quoting and line endings.
fn rewrite_sentinel_config(state: &SentinelState, original: &str) -> Result<String, String> {
    let mut rewritten = String::new();
    let mut had_loglevel = false;
    for (idx, line) in original.split_inclusive('\n').enumerate() {
        let tokens = tokenize_config_line(line, idx + 1)?;
        let Some(first) = tokens.first() else {
            rewritten.push_str(line);
            continue;
        };
        if first.eq_ignore_ascii_case("sentinel") {
            continue;
        }
        if first.eq_ignore_ascii_case("loglevel") {
            had_loglevel = true;
            if tokens
                .get(1)
                .is_none_or(|value| !value.eq_ignore_ascii_case(&state.loglevel))
            {
                rewritten.push_str("loglevel ");
                rewritten.push_str(&quote_sentinel_config_arg(&state.loglevel));
                rewritten.push('\n');
                continue;
            }
        }
        rewritten.push_str(line);
    }
    if !rewritten.is_empty() && !rewritten.ends_with('\n') {
        rewritten.push('\n');
    }
    if !had_loglevel && state.loglevel != "notice" {
        rewritten.push_str("loglevel ");
        rewritten.push_str(&quote_sentinel_config_arg(&state.loglevel));
        rewritten.push('\n');
    }
    rewritten.push_str(&format_sentinel_config(state));
    Ok(rewritten)
}

fn rewrite_sentinel_config_with_sync(
    state: &SentinelState,
    path: &std::path::Path,
    sync_file: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::fs::{File, OpenOptions};
    use std::io::{Error, ErrorKind, Write as _};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

    // Keep a configured symlink intact; the replacement belongs next to its
    // target so rename is atomic even when the link crosses filesystems.
    let path = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => return Err(err),
    };
    let (original, permissions) = match fr_config::SensitiveFile::Sentinel.open(&path) {
        Ok(file) => {
            let permissions = file.metadata()?.permissions();
            (std::io::read_to_string(file)?, Some(permissions))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => (String::new(), None),
        Err(err) => return Err(err),
    };
    let content = rewrite_sentinel_config(state, &original)
        .map_err(|err| Error::new(ErrorKind::InvalidData, err))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let directory = File::open(parent)?;
    let file_name = path.file_name().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            "Sentinel configuration has no file name",
        )
    })?;
    let mut temporary = None;
    for _ in 0..16 {
        let mut name = file_name.to_os_string();
        name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        let candidate = parent.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // The replacement can contain authentication credentials.
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                temporary = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (temporary_path, mut file) = temporary.ok_or_else(|| {
        Error::new(
            ErrorKind::AlreadyExists,
            "could not create a unique Sentinel configuration temporary file",
        )
    })?;
    let result = (|| {
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        fr_config::SensitiveFile::Sentinel.inspect(&file);
        file.write_all(content.as_bytes())?;
        sync_file(&file)?;
        std::fs::rename(&temporary_path, &path)?;
        // A successful file fsync alone does not make the new directory entry
        // durable. Failure here is reported even though the complete new file
        // may already be visible; rolling it back would introduce another race.
        directory.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    result
}

#[must_use]
pub fn quote_sentinel_config_arg(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|c| {
            !c.is_ascii_whitespace()
                && !c.is_ascii_control()
                && !matches!(c, '"' | '\'' | '\\' | '#')
        })
    {
        return value.to_string();
    }
    let mut quoted = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if c.is_ascii_control() => {
                use std::fmt::Write as _;
                let _ = write!(quoted, "\\x{:02x}", u32::from(c));
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn tokenize_config_line(line: &str, line_number: usize) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let bytes = line.as_bytes();
    let mut cursor = 0;
    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == bytes.len() || (tokens.is_empty() && bytes[cursor] == b'#') {
            break;
        }
        let mut token = Vec::new();
        let mut quote = None;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if let Some(delimiter) = quote {
                if byte == delimiter {
                    quote = None;
                    cursor += 1;
                    if cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
                        return Err(format!(
                            "line {line_number}: trailing characters after quoted argument"
                        ));
                    }
                    break;
                }
                if byte == b'\\' && cursor + 1 < bytes.len() {
                    let escaped = bytes[cursor + 1];
                    if delimiter == b'"' {
                        if escaped == b'x'
                            && cursor + 3 < bytes.len()
                            && let (Some(high), Some(low)) = (
                                (bytes[cursor + 2] as char).to_digit(16),
                                (bytes[cursor + 3] as char).to_digit(16),
                            )
                        {
                            token.push((high * 16 + low) as u8);
                            cursor += 4;
                            continue;
                        }
                        token.push(match escaped {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 8,
                            b'a' => 7,
                            other => other,
                        });
                        cursor += 2;
                        continue;
                    }
                    if escaped == b'\'' {
                        token.push(escaped);
                        cursor += 2;
                        continue;
                    }
                }
                token.push(byte);
                cursor += 1;
            } else if byte.is_ascii_whitespace() {
                break;
            } else if matches!(byte, b'"' | b'\'') {
                quote = Some(byte);
                cursor += 1;
            } else {
                token.push(byte);
                cursor += 1;
            }
        }
        if quote.is_some() {
            return Err(format!("line {line_number}: unbalanced quotes in config"));
        }
        tokens.push(String::from_utf8(token).map_err(|_| {
            format!("line {line_number}: configuration argument is not valid UTF-8")
        })?);
    }
    Ok(tokens)
}

pub fn parse_sentinel_config(state: &mut SentinelState, config_text: &str) -> Result<(), String> {
    let mut directives = Vec::new();
    for (idx, line) in config_text.lines().enumerate() {
        let line_number = idx + 1;
        let tokens = tokenize_config_line(line, line_number)?;
        if let Some((first, rest)) = tokens.split_first() {
            directives.push(ParsedSentinelDirective {
                line_number,
                name: first.clone(),
                args: rest.to_vec(),
            });
        }
    }
    // Mirror upstream sentinel.c:1780-1842 3-phase config ordering
    // (pre_monitor_cfg -> monitor_cfg -> post_monitor_cfg) so global options
    // such as `sentinel resolve-hostnames yes` take effect regardless of where
    // they appear in `sentinel.conf`.
    let mut pre_monitor = Vec::new();
    let mut monitor_directives = Vec::new();
    let mut post_monitor = Vec::new();
    for directive in directives {
        if !directive.name.eq_ignore_ascii_case("sentinel") {
            pre_monitor.push(directive);
            continue;
        }
        let sub_lower = directive.args.first().map(|s| s.to_ascii_lowercase());
        match sub_lower.as_deref() {
            Some(
                "resolve-hostnames"
                | "announce-hostnames"
                | "deny-scripts-reconfig"
                | "announce-ip"
                | "announce-port"
                | "sentinel-user"
                | "sentinel-pass"
                | "myid"
                | "current-epoch",
            ) => pre_monitor.push(directive),
            Some("monitor") => monitor_directives.push(directive),
            _ => post_monitor.push(directive),
        }
    }
    let ordered_directives = pre_monitor
        .into_iter()
        .chain(monitor_directives)
        .chain(post_monitor);
    let now = state.previous_time;
    for directive in ordered_directives {
        if !directive.name.eq_ignore_ascii_case("sentinel") {
            if directive.name.eq_ignore_ascii_case("loglevel") && directive.args.len() == 1 {
                state.loglevel = directive.args[0].to_ascii_lowercase();
            }
            continue;
        }
        let args = directive.args;
        let Some(sub) = args.first().map(|s| s.to_ascii_lowercase()) else {
            return Err(format!(
                "line {}: sentinel directive requires a subcommand",
                directive.line_number
            ));
        };
        match sub.as_str() {
            "monitor" => {
                if args.len() != 5 {
                    return Err(format!(
                        "line {}: sentinel monitor requires <name> <host> <port> <quorum>",
                        directive.line_number
                    ));
                }
                let port: u16 = args[3].parse().map_err(|_| {
                    format!(
                        "line {}: invalid port '{}' in sentinel monitor",
                        directive.line_number, args[3]
                    )
                })?;
                let quorum: u32 = args[4].parse().map_err(|_| {
                    format!(
                        "line {}: invalid quorum '{}' in sentinel monitor",
                        directive.line_number, args[4]
                    )
                })?;
                let resolved_ip =
                    match crate::commands::resolve_sentinel_ip(&args[2], state.resolve_hostnames) {
                        Some(ip) => ip,
                        None if state.resolve_hostnames && !args[2].is_empty() => String::new(),
                        None => {
                            return Err(format!(
                                "line {}: invalid IP address or hostname '{}' in sentinel monitor",
                                directive.line_number, args[2]
                            ));
                        }
                    };
                let addr = SentinelAddr::new_with_ip(&args[2], resolved_ip, port);
                state
                    .monitor_addr(&args[1], addr, quorum)
                    .map_err(|e| format!("line {}: {e}", directive.line_number))?;
            }
            "down-after-milliseconds" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel down-after-milliseconds requires <name> <ms>",
                        directive.line_number
                    ));
                }
                let ms: u64 = args[2].parse().map_err(|_| {
                    format!(
                        "line {}: invalid milliseconds '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.down_after_period = ms;
            }
            "parallel-syncs" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel parallel-syncs requires <name> <count>",
                        directive.line_number
                    ));
                }
                let count: i32 = args[2].parse().map_err(|_| {
                    format!(
                        "line {}: invalid parallel-syncs '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.parallel_syncs = count;
            }
            "failover-timeout" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel failover-timeout requires <name> <ms>",
                        directive.line_number
                    ));
                }
                let ms: u64 = args[2].parse().map_err(|_| {
                    format!(
                        "line {}: invalid failover-timeout '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.failover_timeout = ms;
            }
            "master-reboot-down-after-period" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel master-reboot-down-after-period requires <name> <ms>",
                        directive.line_number
                    ));
                }
                let period = args[2].parse::<u64>().map_err(|_| {
                    format!(
                        "line {}: invalid master-reboot-down-after-period '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.master_reboot_down_after_period = period;
            }
            "auth-pass" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel auth-pass requires <name> <password>",
                        directive.line_number
                    ));
                }
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.auth_pass = Some(args[2].clone());
            }
            "auth-user" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel auth-user requires <name> <username>",
                        directive.line_number
                    ));
                }
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.auth_user = Some(args[2].clone());
            }
            "notification-script" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel notification-script requires <name> <path>",
                        directive.line_number
                    ));
                }
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.notification_script = Some(args[2].clone());
            }
            "client-reconfig-script" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel client-reconfig-script requires <name> <path>",
                        directive.line_number
                    ));
                }
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.client_reconfig_script = Some(args[2].clone());
            }
            "config-epoch" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel config-epoch requires <name> <epoch>",
                        directive.line_number
                    ));
                }
                let epoch: u64 = args[2].parse().map_err(|_| {
                    format!(
                        "line {}: invalid config-epoch '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.config_epoch = epoch;
            }
            "leader-epoch" => {
                if args.len() != 3 {
                    return Err(format!(
                        "line {}: sentinel leader-epoch requires <name> <epoch>",
                        directive.line_number
                    ));
                }
                let epoch: u64 = args[2].parse().map_err(|_| {
                    format!(
                        "line {}: invalid leader-epoch '{}'",
                        directive.line_number, args[2]
                    )
                })?;
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master.leader_epoch = epoch;
            }
            "known-replica" | "known-slave" => {
                if args.len() != 4 {
                    return Err(format!(
                        "line {}: sentinel {} requires <name> <ip> <port>",
                        directive.line_number, sub
                    ));
                }
                let port: u16 = args[3].parse().map_err(|_| {
                    format!(
                        "line {}: invalid replica port '{}'",
                        directive.line_number, args[3]
                    )
                })?;
                let resolved_ip =
                    match crate::commands::resolve_sentinel_ip(&args[2], state.resolve_hostnames) {
                        Some(ip) => ip,
                        None if state.resolve_hostnames && !args[2].is_empty() => String::new(),
                        None => {
                            return Err(format!(
                                "line {}: invalid replica IP address or hostname '{}'",
                                directive.line_number, args[2]
                            ));
                        }
                    };
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                let addr = SentinelAddr::new_with_ip(&args[2], resolved_ip, port);
                let slave_key = crate::failover::sentinel_slave_key(&addr);
                let slave = crate::failover::reset_slave_instance(
                    &slave_key,
                    addr,
                    master.quorum,
                    master.down_after_period,
                    now,
                );
                master.slaves.insert(slave_key, slave);
            }
            "known-sentinel" => {
                if args.len() < 4 || args.len() > 5 {
                    return Err(format!(
                        "line {}: sentinel known-sentinel requires <name> <ip> <port> [runid]",
                        directive.line_number
                    ));
                }
                let port: u16 = args[3].parse().map_err(|_| {
                    format!(
                        "line {}: invalid sentinel port '{}'",
                        directive.line_number, args[3]
                    )
                })?;
                let resolved_ip =
                    match crate::commands::resolve_sentinel_ip(&args[2], state.resolve_hostnames) {
                        Some(ip) => ip,
                        None if state.resolve_hostnames && !args[2].is_empty() => String::new(),
                        None => {
                            return Err(format!(
                                "line {}: invalid sentinel IP address or hostname '{}'",
                                directive.line_number, args[2]
                            ));
                        }
                    };
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                let addr = SentinelAddr::new_with_ip(&args[2], resolved_ip, port);
                let host = if addr.ip.is_empty() {
                    addr.hostname.as_str()
                } else {
                    addr.ip.as_str()
                };
                let sentinel_key = format!("{host}:{}", addr.port);
                let mut sentinel = SentinelRedisInstance::new_master(&sentinel_key, addr, 0);
                sentinel.flags = InstanceFlags::SENTINEL;
                sentinel.down_after_period = master.down_after_period;
                sentinel.initialize_created_link_state(now);
                sentinel.runid = args.get(4).cloned();
                master.sentinels.insert(sentinel_key, sentinel);
            }
            "rename-command" => {
                if args.len() != 4 {
                    return Err(format!(
                        "line {}: sentinel rename-command requires <name> <cmd> <renamed>",
                        directive.line_number
                    ));
                }
                let master = state.get_master_mut(&args[1]).ok_or_else(|| {
                    format!(
                        "line {}: No such master '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                master
                    .renamed_commands
                    .insert(args[2].to_ascii_lowercase(), args[3].clone());
            }
            "announce-ip" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel announce-ip requires <ip>",
                        directive.line_number
                    ));
                }
                state.announce_ip = if args[1].is_empty() {
                    None
                } else {
                    Some(args[1].clone())
                };
            }
            "announce-port" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel announce-port requires <port>",
                        directive.line_number
                    ));
                }
                let port: u16 = args[1].parse().map_err(|_| {
                    format!(
                        "line {}: invalid announce-port '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                state.announce_port = if port == 0 { None } else { Some(port) };
            }
            "sentinel-user" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel sentinel-user requires <user>",
                        directive.line_number
                    ));
                }
                state.sentinel_auth_user = Some(args[1].clone());
            }
            "sentinel-pass" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel sentinel-pass requires <password>",
                        directive.line_number
                    ));
                }
                state.sentinel_auth_pass = Some(args[1].clone());
            }
            "myid" => {
                if args.len() != 2 || args[1].len() != 40 {
                    return Err(format!(
                        "line {}: sentinel myid requires a 40-char id",
                        directive.line_number
                    ));
                }
                state.myid.copy_from_slice(args[1].as_bytes());
            }
            "current-epoch" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel current-epoch requires <epoch>",
                        directive.line_number
                    ));
                }
                let epoch: u64 = args[1].parse().map_err(|_| {
                    format!(
                        "line {}: invalid current-epoch '{}'",
                        directive.line_number, args[1]
                    )
                })?;
                state.current_epoch = epoch;
            }
            "resolve-hostnames" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel resolve-hostnames requires <yes|no>",
                        directive.line_number
                    ));
                }
                state.resolve_hostnames = parse_yes_no_token(&args[1])
                    .map_err(|e| format!("line {}: {e}", directive.line_number))?;
            }
            "announce-hostnames" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel announce-hostnames requires <yes|no>",
                        directive.line_number
                    ));
                }
                state.announce_hostnames = parse_yes_no_token(&args[1])
                    .map_err(|e| format!("line {}: {e}", directive.line_number))?;
            }
            "deny-scripts-reconfig" => {
                if args.len() != 2 {
                    return Err(format!(
                        "line {}: sentinel deny-scripts-reconfig requires <yes|no>",
                        directive.line_number
                    ));
                }
                state.deny_scripts_reconfig = parse_yes_no_token(&args[1])
                    .map_err(|e| format!("line {}: {e}", directive.line_number))?;
            }
            other => {
                return Err(format!(
                    "line {}: Unrecognized sentinel configuration statement 'sentinel {other}'",
                    directive.line_number
                ));
            }
        }
    }
    Ok(())
}

#[must_use]
pub fn format_sentinel_config(state: &SentinelState) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "sentinel myid {}",
        quote_sentinel_config_arg(&state.myid_hex())
    );
    if state.deny_scripts_reconfig {
        let _ = writeln!(out, "sentinel deny-scripts-reconfig yes");
    } else {
        let _ = writeln!(out, "sentinel deny-scripts-reconfig no");
    }
    if state.resolve_hostnames {
        let _ = writeln!(out, "sentinel resolve-hostnames yes");
    }
    if state.announce_hostnames {
        let _ = writeln!(out, "sentinel announce-hostnames yes");
    }
    if let Some(ip) = &state.announce_ip {
        let _ = writeln!(
            out,
            "sentinel announce-ip {}",
            quote_sentinel_config_arg(ip)
        );
    }
    if let Some(port) = state.announce_port {
        let _ = writeln!(out, "sentinel announce-port {port}");
    }
    if let Some(user) = &state.sentinel_auth_user {
        let _ = writeln!(
            out,
            "sentinel sentinel-user {}",
            quote_sentinel_config_arg(user)
        );
    }
    if let Some(pass) = &state.sentinel_auth_pass {
        let _ = writeln!(
            out,
            "sentinel sentinel-pass {}",
            quote_sentinel_config_arg(pass)
        );
    }

    let mut master_names: Vec<&String> = state.masters.keys().collect();
    master_names.sort();
    for name in master_names {
        let master = &state.masters[name];
        let name = quote_sentinel_config_arg(&master.name);
        let master_addr = master.current_master_addr();
        let host = master_addr.announced_host(state.announce_hostnames);
        let _ = writeln!(
            out,
            "sentinel monitor {} {} {} {}",
            name,
            quote_sentinel_config_arg(host),
            master_addr.port,
            master.quorum
        );
        if master.down_after_period != DEFAULT_DOWN_AFTER_MS {
            let _ = writeln!(
                out,
                "sentinel down-after-milliseconds {} {}",
                name, master.down_after_period
            );
        }
        if master.failover_timeout != DEFAULT_FAILOVER_TIMEOUT_MS {
            let _ = writeln!(
                out,
                "sentinel failover-timeout {} {}",
                name, master.failover_timeout
            );
        }
        if master.parallel_syncs != 1 {
            let _ = writeln!(
                out,
                "sentinel parallel-syncs {} {}",
                name, master.parallel_syncs
            );
        }
        if let Some(pass) = &master.auth_pass {
            let _ = writeln!(
                out,
                "sentinel auth-pass {name} {}",
                quote_sentinel_config_arg(pass)
            );
        }
        if let Some(user) = &master.auth_user {
            let _ = writeln!(
                out,
                "sentinel auth-user {name} {}",
                quote_sentinel_config_arg(user)
            );
        }
        if let Some(script) = &master.notification_script {
            let _ = writeln!(
                out,
                "sentinel notification-script {name} {}",
                quote_sentinel_config_arg(script)
            );
        }
        if let Some(script) = &master.client_reconfig_script {
            let _ = writeln!(
                out,
                "sentinel client-reconfig-script {name} {}",
                quote_sentinel_config_arg(script)
            );
        }
        if master.master_reboot_down_after_period != 0 {
            let _ = writeln!(
                out,
                "sentinel master-reboot-down-after-period {name} {}",
                master.master_reboot_down_after_period
            );
        }
        let _ = writeln!(
            out,
            "sentinel config-epoch {} {}",
            name, master.config_epoch
        );
        let _ = writeln!(
            out,
            "sentinel leader-epoch {} {}",
            name, master.leader_epoch
        );

        let mut renamed_commands: Vec<_> = master.renamed_commands.iter().collect();
        renamed_commands.sort_by_key(|(left, _)| *left);
        for (command, renamed) in renamed_commands {
            let _ = writeln!(
                out,
                "sentinel rename-command {name} {} {}",
                quote_sentinel_config_arg(command),
                quote_sentinel_config_arg(renamed)
            );
        }

        let mut slave_keys: Vec<&String> = master.slaves.keys().collect();
        slave_keys.sort();
        for sk in slave_keys {
            let slave = &master.slaves[sk];
            // During reconfiguration the promoted replica is already the
            // persisted primary. Keep the old primary as a known replica so a
            // restart retains every other member of the same topology.
            let slave_addr = if slave.addr.port == master_addr.port
                && (slave.addr.ip.eq_ignore_ascii_case(&master_addr.ip)
                    || slave
                        .addr
                        .hostname
                        .eq_ignore_ascii_case(&master_addr.hostname))
            {
                &master.addr
            } else {
                &slave.addr
            };
            let host = slave_addr.announced_host(state.announce_hostnames);
            let _ = writeln!(
                out,
                "sentinel known-replica {} {} {}",
                name,
                quote_sentinel_config_arg(host),
                slave_addr.port
            );
        }

        let mut sentinel_keys: Vec<&String> = master.sentinels.keys().collect();
        sentinel_keys.sort();
        for sen_key in sentinel_keys {
            let sen = &master.sentinels[sen_key];
            if let Some(runid) = &sen.runid {
                let host = if state.announce_hostnames {
                    &sen.addr.hostname
                } else {
                    &sen.addr.ip
                };
                let _ = writeln!(
                    out,
                    "sentinel known-sentinel {} {} {} {}",
                    name,
                    quote_sentinel_config_arg(host),
                    sen.addr.port,
                    quote_sentinel_config_arg(runid)
                );
            }
        }
    }
    let _ = writeln!(out, "sentinel current-epoch {}", state.current_epoch);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentinel_config_test_path(label: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "fr-sentinel-{label}-{}-{}",
            std::process::id(),
            String::from_utf8_lossy(&generate_run_id())
        ));
        std::fs::create_dir(&directory).expect("create isolated sentinel config directory");
        directory.join("sentinel.conf")
    }

    fn sentinel_awaiting_promotion() -> SentinelState {
        let mut state = SentinelState::new();
        parse_sentinel_config(
            &mut state,
            concat!(
                "sentinel monitor mymaster 10.0.0.1 6379 2\n",
                "sentinel config-epoch mymaster 4\n",
                "sentinel leader-epoch mymaster 9\n",
                "sentinel current-epoch 9\n",
                "sentinel down-after-milliseconds mymaster 5000\n",
                "sentinel failover-timeout mymaster 60000\n",
                "sentinel parallel-syncs mymaster 2\n",
                "sentinel auth-user mymaster monitor\n",
                "sentinel auth-pass mymaster secret\n",
                "sentinel rename-command mymaster INFO monitor-info\n",
                "sentinel client-reconfig-script mymaster /reconfigure\n",
                "sentinel known-replica mymaster 10.0.0.2 6380\n",
                "sentinel known-replica mymaster 10.0.0.3 6381\n",
                "sentinel known-sentinel mymaster 10.0.1.1 26379 ",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n",
            ),
        )
        .expect("load failover configuration");
        let master = state.get_master_mut("mymaster").unwrap();
        master.flags.insert(InstanceFlags::FAILOVER_IN_PROGRESS);
        master.failover_state = FailoverState::WaitPromotion;
        master.failover_epoch = 9;
        master.failover_start_time = 50_000;
        master.failover_state_change_time = 50_000;
        let promoted = master.slaves.get_mut("10.0.0.2:6380").unwrap();
        promoted.flags.insert(InstanceFlags::PROMOTED);
        master.promoted_slave = Some(Box::new(promoted.clone()));
        state
    }

    fn assert_published_primary(state: &mut SentinelState, host: &str, port: u16, epoch: u64) {
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                state,
                &[b"GET-MASTER-ADDR-BY-NAME", b"mymaster"]
            ),
            fr_protocol::RespFrame::Array(Some(vec![
                fr_protocol::RespFrame::BulkString(Some(host.as_bytes().to_vec())),
                fr_protocol::RespFrame::BulkString(Some(port.to_string().into_bytes())),
            ]))
        );
        let master = state.get_master("mymaster").unwrap();
        let hello = crate::discovery::create_hello_message(state, master);
        assert_eq!(
            (
                hello.master_ip.as_str(),
                hello.master_port,
                hello.master_config_epoch
            ),
            (host, port, epoch)
        );
        let config = format_sentinel_config(state);
        assert!(config.contains(&format!("sentinel monitor mymaster {host} {port} 2\n")));
        assert!(config.contains(&format!("sentinel config-epoch mymaster {epoch}\n")));
    }

    #[test]
    fn confirmed_promotion_is_checkpointed_before_replica_reconfiguration_finishes() {
        let path = sentinel_config_test_path("confirmed-promotion");
        let server_config = "port 26481\nbind 127.0.0.1\n";
        std::fs::write(&path, server_config).expect("write server configuration");
        let mut state = sentinel_awaiting_promotion();
        state.config_file_path = Some(path.clone());
        state
            .flush_config()
            .expect("persist pre-promotion topology");
        let original = std::fs::read_to_string(&path).unwrap();

        assert_published_primary(&mut state, "10.0.0.1", 6379, 4);
        assert!(original.contains("sentinel known-replica mymaster 10.0.0.2 6380\n"));
        crate::failover::apply_replica_probe(
            state.get_master_mut("mymaster").unwrap(),
            "10.0.0.2:6380",
            50_001,
            Some("role:slave\r\nmaster_host:10.0.0.1\r\nmaster_port:6379\r\n"),
        );
        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_001).is_empty());
        assert_published_primary(&mut state, "10.0.0.1", 6379, 4);
        assert!(state.scripts_queue.is_empty());

        crate::failover::apply_replica_probe(
            state.get_master_mut("mymaster").unwrap(),
            "10.0.0.2:6380",
            50_002,
            Some("role:master\r\n"),
        );
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
        assert_eq!(
            master.addr.ip, "10.0.0.1",
            "topology reset is still pending"
        );
        assert_eq!(master.config_epoch, 9);
        assert_published_primary(&mut state, "10.0.0.2", 6380, 9);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(
            state.scripts_queue.is_empty(),
            "the state-level tick saves first"
        );

        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_003).is_empty());
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.failover_state, FailoverState::ReconfSlaves);
        assert!(master.pending_client_reconfig.is_none());
        assert_eq!(state.scripts_queue.len(), 1);
        assert_eq!(state.scripts_queue[0].args[1..3], ["leader", "start"]);
        let checkpoint = std::fs::read_to_string(&path).expect("read confirmed checkpoint");
        assert!(checkpoint.starts_with(server_config));
        assert_ne!(checkpoint, original);

        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &checkpoint).expect("reload confirmed topology");
        assert_published_primary(&mut reloaded, "10.0.0.2", 6380, 9);
        let master = reloaded.get_master("mymaster").unwrap();
        assert_eq!(master.slaves.len(), 2);
        assert!(master.slaves.contains_key("10.0.0.1:6379"));
        assert!(master.slaves.contains_key("10.0.0.3:6381"));
        assert!(!master.slaves.contains_key("10.0.0.2:6380"));
        assert_eq!(master.sentinels.len(), 1);
        assert_eq!(
            master.sentinels["10.0.1.1:26379"].runid.as_deref(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(master.down_after_period, 5000);
        assert_eq!(master.failover_timeout, 60000);
        assert_eq!(master.parallel_syncs, 2);
        assert_eq!(master.auth_user.as_deref(), Some("monitor"));
        assert_eq!(master.auth_pass.as_deref(), Some("secret"));
        assert_eq!(master.renamed_commands["info"], "monitor-info");
        assert_eq!(
            master.client_reconfig_script.as_deref(),
            Some("/reconfigure")
        );
        assert_eq!(master.leader_epoch, 9);
        assert_eq!(reloaded.current_epoch, 9);

        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_004).is_empty());
        assert_eq!(
            state.scripts_queue.len(),
            1,
            "a checkpoint queues one callback"
        );
    }

    #[test]
    fn confirmed_primary_rejects_stale_hellos_and_preserves_newer_epoch_on_finalize() {
        let mut state = sentinel_awaiting_promotion();
        crate::failover::apply_replica_probe(
            state.get_master_mut("mymaster").unwrap(),
            "10.0.0.2:6380",
            50_001,
            Some("role:master\r\n"),
        );
        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_002).is_empty());
        let mut hello = crate::discovery::HelloMessage {
            sentinel_ip: "10.0.1.1".to_string(),
            sentinel_port: 26379,
            sentinel_runid: "b".repeat(40),
            current_epoch: 9,
            master_name: "mymaster".to_string(),
            master_ip: "10.0.0.99".to_string(),
            master_port: 6399,
            master_config_epoch: 8,
        };
        for epoch in [8, 9] {
            hello.master_config_epoch = epoch;
            let action = crate::discovery::process_hello_message(&state, &hello, 50_003);
            crate::discovery::apply_discovery_action(&mut state, action, 50_003);
            assert_published_primary(&mut state, "10.0.0.2", 6380, 9);
            assert_eq!(
                state.get_master("mymaster").unwrap().failover_state,
                FailoverState::ReconfSlaves
            );
            assert_eq!(state.scripts_queue.len(), 1);
        }

        // A newer epoch for the unchanged stored address updates only the epoch.
        // The subsequent local topology reset must not restore failover epoch 9.
        hello.master_ip = "10.0.0.1".to_string();
        hello.master_port = 6379;
        hello.master_config_epoch = 12;
        hello.current_epoch = 12;
        let action = crate::discovery::process_hello_message(&state, &hello, 50_004);
        crate::discovery::apply_discovery_action(&mut state, action, 50_004);
        assert_published_primary(&mut state, "10.0.0.2", 6380, 12);
        state
            .get_master_mut("mymaster")
            .unwrap()
            .slaves
            .get_mut("10.0.0.3:6381")
            .unwrap()
            .flags
            .insert(InstanceFlags::RECONF_DONE);

        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_005).is_empty());
        assert_eq!(
            state.get_master("mymaster").unwrap().failover_state,
            FailoverState::UpdateConfig
        );
        assert_published_primary(&mut state, "10.0.0.2", 6380, 12);
        assert!(crate::failover::failover_step(&mut state, "mymaster", 50_006).is_empty());
        let master = state.get_master("mymaster").unwrap();
        assert_eq!(master.failover_state, FailoverState::None);
        assert_eq!(master.addr.ip, "10.0.0.2");
        assert_published_primary(&mut state, "10.0.0.2", 6380, 12);
        assert_eq!(
            state.scripts_queue.len(),
            1,
            "finalization has no second callback"
        );
    }

    #[test]
    fn confirmed_primary_publication_uses_announced_hostnames_in_both_finishing_states() {
        for announce_hostnames in [false, true] {
            let mut state = sentinel_awaiting_promotion();
            state.announce_hostnames = announce_hostnames;
            {
                let master = state.get_master_mut("mymaster").unwrap();
                master.addr.hostname = "old.example".to_string();
                master
                    .slaves
                    .get_mut("10.0.0.2:6380")
                    .unwrap()
                    .addr
                    .hostname = "new.example".to_string();
                crate::failover::apply_replica_probe(
                    master,
                    "10.0.0.2:6380",
                    50_001,
                    Some("role:master\r\n"),
                );
            }
            for phase in [FailoverState::ReconfSlaves, FailoverState::UpdateConfig] {
                state.get_master_mut("mymaster").unwrap().failover_state = phase;
                let (old_host, new_host) = if announce_hostnames {
                    ("old.example", "new.example")
                } else {
                    ("10.0.0.1", "10.0.0.2")
                };
                assert_published_primary(&mut state, new_host, 6380, 9);
                let config = format_sentinel_config(&state);
                assert!(config.contains(&format!(
                    "sentinel known-replica mymaster {old_host} 6379\n"
                )));
                assert!(!config.contains(&format!(
                    "sentinel known-replica mymaster {new_host} 6380\n"
                )));
            }
        }
    }

    #[test]
    fn sentinel_rewrite_preserves_server_configuration_and_removes_stale_state() {
        let path = sentinel_config_test_path("preserve");
        let server_config = "# operator configuration\r\nport 26481\r\nbind 127.0.0.1 ::1\r\nrequirepass \"secret with spaces\"\r\nlogfile \"/tmp/sentinel log\"\r\nloglevel warning\r\n";
        let original = format!(
            "{server_config}  SeNtInEl monitor mymaster 127.0.0.1 6379 2\nsentinel down-after-milliseconds mymaster 5000\nsentinel current-epoch 3\n"
        );
        std::fs::write(&path, &original).expect("write initial sentinel config");
        let mut state = SentinelState::new();
        parse_sentinel_config(&mut state, &original).expect("load initial configuration");
        state.config_file_path = Some(path.clone());

        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"SET", b"mymaster", b"down-after-milliseconds", b"9000"]
            ),
            fr_protocol::RespFrame::SimpleString("OK".into())
        );
        let updated = std::fs::read_to_string(&path).expect("read automatic rewrite");
        assert!(
            updated.starts_with(server_config),
            "ordinary server directives must retain their exact bytes"
        );
        assert!(!updated.contains("5000"));
        assert_eq!(updated.matches("sentinel monitor ").count(), 1);
        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &updated).expect("reload rewritten configuration");
        assert_eq!(reloaded.loglevel, "warning");
        assert_eq!(
            reloaded.get_master("mymaster").unwrap().down_after_period,
            9000
        );

        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"CONFIG", b"SET", b"loglevel", b"debug"]
            ),
            fr_protocol::RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"REMOVE", b"mymaster"]),
            fr_protocol::RespFrame::SimpleString("OK".into())
        );
        let removed = std::fs::read_to_string(&path).expect("read master removal");
        assert!(removed.contains("port 26481\r\n"));
        assert!(removed.contains("requirepass \"secret with spaces\"\r\n"));
        assert!(removed.contains("loglevel debug\n"));
        assert!(!removed.contains("mymaster"));
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"FLUSHCONFIG"]),
            fr_protocol::RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            removed,
            "repeated flushes must not accumulate stale lines"
        );
    }

    #[test]
    fn sentinel_rewrite_roundtrips_credentials_scripts_and_all_modeled_settings() {
        let path = sentinel_config_test_path("quoted");
        let mut state = SentinelState::new();
        state.monitor("main # 'é'", "127.0.0.1", 6379, 2).unwrap();
        state.sentinel_auth_user = Some("peer user".into());
        state.sentinel_auth_pass = Some("quote\" slash\\ hash# line\n\r\t\0".into());
        state.current_epoch = 19;
        state.announce_hostnames = true;
        let master = state.get_master_mut("main # 'é'").unwrap();
        master.auth_user = Some("acl user".into());
        master.auth_pass = Some("sëcret # with 'quotes' and \\\"".into());
        master.notification_script = Some("/tmp/notify with spaces".into());
        master.client_reconfig_script = Some("/tmp/reconfig #script".into());
        master.master_reboot_down_after_period = 7000;
        master
            .renamed_commands
            .insert("config".into(), "private config".into());
        master
            .renamed_commands
            .insert("debug".into(), String::new());
        master.config_epoch = 17;
        master.leader_epoch = 18;
        let replica = SentinelRedisInstance::new_master(
            "replica",
            SentinelAddr::new_with_ip("replica.example", "127.0.0.2", 6380),
            0,
        );
        master.slaves.insert("replica".into(), replica);
        let mut peer = SentinelRedisInstance::new_master(
            "peer",
            SentinelAddr::new_with_ip("sentinel.example", "127.0.0.3", 26379),
            0,
        );
        peer.runid = Some("0123456789abcdef0123456789abcdef01234567".into());
        master.sentinels.insert("peer".into(), peer);
        state.config_file_path = Some(path.clone());
        state.flush_config().expect("persist quoted configuration");

        let saved = std::fs::read_to_string(&path).unwrap();
        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &saved).expect("parse all escaped settings");
        assert_eq!(reloaded.sentinel_auth_user, state.sentinel_auth_user);
        assert_eq!(reloaded.sentinel_auth_pass, state.sentinel_auth_pass);
        assert_eq!(reloaded.current_epoch, 19);
        let original = state.get_master("main # 'é'").unwrap();
        let master = reloaded.get_master("main # 'é'").unwrap();
        assert_eq!(master.auth_user, original.auth_user);
        assert_eq!(master.auth_pass, original.auth_pass);
        assert_eq!(master.notification_script, original.notification_script);
        assert_eq!(
            master.client_reconfig_script,
            original.client_reconfig_script
        );
        assert_eq!(master.renamed_commands, original.renamed_commands);
        assert_eq!(master.master_reboot_down_after_period, 7000);
        assert_eq!(master.config_epoch, 17);
        assert_eq!(master.leader_epoch, 18);
        assert!(master.slaves.contains_key("replica.example:6380"));
        assert!(master.sentinels.contains_key("sentinel.example:26379"));
    }

    #[test]
    fn sentinel_rewrite_sync_failure_keeps_previous_file_and_can_retry() {
        let path = sentinel_config_test_path("sync-failure");
        let original = "port 26482\nrequirepass keep-me\nsentinel monitor mymaster 127.0.0.1 6379 1\nsentinel current-epoch 7\n";
        std::fs::write(&path, original).unwrap();
        let mut state = SentinelState::new();
        parse_sentinel_config(&mut state, original).unwrap();
        state.current_epoch = 8;
        let result = rewrite_sentinel_config_with_sync(&state, &path, |_| {
            Err(std::io::Error::other(
                "injected configuration fsync failure",
            ))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "failed replacement must not leave a credentials-bearing temporary file"
        );
        state.config_file_path = Some(path.clone());
        state
            .flush_config()
            .expect("retry without damaging the previous generation");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("sentinel current-epoch 8\n"));
        assert!(saved.contains("requirepass keep-me\n"));
    }

    #[test]
    fn sentinel_explicit_config_commands_report_io_failures_without_losing_live_changes() {
        let path = sentinel_config_test_path("command-failure");
        let original = "port 26483\nrequirepass \"unterminated\n";
        std::fs::write(&path, original).unwrap();
        let mut state = SentinelState::new();
        state.config_file_path = Some(path.clone());
        let expected = fr_protocol::RespFrame::Error(
            "ERR Failed to save config file. Check server logs.".into(),
        );
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"FLUSHCONFIG"]),
            expected
        );
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"MONITOR", b"mymaster", b"127.0.0.1", b"6379", b"1"]
            ),
            expected
        );
        assert!(state.get_master("mymaster").is_some());
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"SET", b"mymaster", b"quorum", b"2"]
            ),
            expected
        );
        assert_eq!(state.get_master("mymaster").unwrap().quorum, 2);
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"CONFIG", b"SET", b"announce-port", b"26484"]
            ),
            expected
        );
        assert_eq!(state.announce_port, Some(26484));
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"REMOVE", b"mymaster"]),
            expected
        );
        assert!(state.masters.is_empty());
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        assert_eq!(
            crate::commands::sentinel_vote_leader(&mut state, "mymaster", 5, "candidate", 100),
            (Some("candidate".into()), 5),
            "automatic flush failures retain the in-memory vote, as in Redis"
        );
        assert_eq!(state.current_epoch, 5);
        assert_eq!(state.get_master("mymaster").unwrap().leader_epoch, 5);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn sentinel_rewrite_preserves_permissions_and_config_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let path = sentinel_config_test_path("permissions");
        std::fs::write(&path, "port 26485\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = path.with_file_name("linked.conf");
        symlink(&path, &link).unwrap();
        let mut state = SentinelState::new();
        state.config_file_path = Some(link.clone());
        state.flush_config().unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("port 26485\n")
        );
    }

    #[test]
    fn sentinel_vote_epoch_is_persisted_before_reply_and_prevents_revote_after_restart() {
        let path = sentinel_config_test_path("vote");
        std::fs::write(&path, "port 26486\n").unwrap();
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 2).unwrap();
        state.config_file_path = Some(path.clone());
        let reply = crate::commands::dispatch_sentinel_command(
            &mut state,
            &[
                b"IS-MASTER-DOWN-BY-ADDR",
                b"127.0.0.1",
                b"6379",
                b"41",
                b"candidate-a",
            ],
        );
        assert_eq!(
            reply,
            fr_protocol::RespFrame::Array(Some(vec![
                fr_protocol::RespFrame::Integer(0),
                fr_protocol::RespFrame::BulkString(Some(b"candidate-a".to_vec())),
                fr_protocol::RespFrame::Integer(41)
            ]))
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("port 26486\n"));
        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &saved).unwrap();
        reloaded.config_file_path = Some(path.clone());
        assert_eq!(reloaded.current_epoch, 41);
        assert_eq!(reloaded.get_master("mymaster").unwrap().leader_epoch, 41);
        assert_eq!(
            crate::consensus::cast_vote(&mut reloaded, "mymaster", "candidate-b", 41),
            None
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert_eq!(
            crate::consensus::cast_vote(&mut reloaded, "mymaster", "candidate-b", 42),
            Some("candidate-b".into())
        );
        let mut after_next_vote = SentinelState::new();
        parse_sentinel_config(
            &mut after_next_vote,
            &std::fs::read_to_string(&path).unwrap(),
        )
        .unwrap();
        assert_eq!(after_next_vote.current_epoch, 42);
        assert_eq!(
            after_next_vote.get_master("mymaster").unwrap().leader_epoch,
            42
        );
    }

    #[test]
    fn sentinel_hello_persists_peer_discovery_and_new_master_configuration() {
        let path = sentinel_config_test_path("hello");
        std::fs::write(&path, "port 26487\nbind 127.0.0.1\n").unwrap();
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 2).unwrap();
        state.config_file_path = Some(path.clone());
        crate::discovery::apply_discovery_action(
            &mut state,
            crate::discovery::DiscoveryAction::AddSentinel {
                master_name: "mymaster".into(),
                sentinel_key: "127.0.0.1:26390".into(),
                addr: SentinelAddr::new("127.0.0.1", 26390),
                runid: "0123456789abcdef0123456789abcdef01234567".into(),
                current_epoch: 10,
                master_addr: SentinelAddr::new("127.0.0.1", 6379),
                master_config_epoch: 8,
            },
            100,
        );
        let first_saved = std::fs::read_to_string(&path).unwrap();
        let mut first_reload = SentinelState::new();
        parse_sentinel_config(&mut first_reload, &first_saved).unwrap();
        assert_eq!(first_reload.current_epoch, 10);
        assert_eq!(first_reload.get_master("mymaster").unwrap().config_epoch, 8);
        assert!(
            first_reload
                .get_master("mymaster")
                .unwrap()
                .sentinels
                .contains_key("127.0.0.1:26390")
        );

        crate::discovery::apply_discovery_action(
            &mut state,
            crate::discovery::DiscoveryAction::UpdateSentinel {
                master_name: "mymaster".into(),
                sentinel_key: "127.0.0.1:26390".into(),
                addr: SentinelAddr::new("127.0.0.1", 26390),
                current_epoch: 11,
                master_addr: SentinelAddr::new("127.0.0.1", 6380),
                master_config_epoch: 11,
            },
            200,
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with("port 26487\nbind 127.0.0.1\n"));
        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &saved).unwrap();
        let master = reloaded.get_master("mymaster").unwrap();
        assert_eq!(master.addr.port, 6380);
        assert_eq!(master.config_epoch, 11);
        assert_eq!(reloaded.current_epoch, 11);
        assert!(master.slaves.contains_key("127.0.0.1:6379"));
    }

    #[test]
    fn sentinel_config_tokens_roundtrip_redis_escapes_without_line_injection() {
        for value in [
            "",
            "simple",
            "two words",
            "#not a comment",
            "a\"b'c\\d",
            "line\nreturn\r\tbell\u{7}\u{8}\0\u{7f}",
            "café 🦀",
        ] {
            let encoded = quote_sentinel_config_arg(value);
            assert!(!encoded.contains(['\n', '\r']));
            assert_eq!(tokenize_config_line(&encoded, 1).unwrap(), vec![value]);
        }
        assert_eq!(
            tokenize_config_line(r#"'literal\n' "\xc3\xa9" "\n\r\t\a\b""#, 1).unwrap(),
            vec!["literal\\n", "é", "\n\r\t\u{7}\u{8}"]
        );
        assert_eq!(
            tokenize_config_line("sentinel auth-pass mymaster secret#suffix", 1).unwrap(),
            vec!["sentinel", "auth-pass", "mymaster", "secret#suffix"]
        );
        assert_eq!(
            tokenize_config_line("port 26379 # inline", 1).unwrap(),
            vec!["port", "26379", "#", "inline"]
        );
        assert!(tokenize_config_line(r#""quoted"tail"#, 1).is_err());
        assert!(tokenize_config_line(r#""unfinished"#, 1).is_err());
    }

    #[test]
    fn instance_flags_operations() {
        let mut flags = InstanceFlags::MASTER;
        assert!(flags.contains(InstanceFlags::MASTER));
        assert!(!flags.contains(InstanceFlags::SLAVE));

        flags.insert(InstanceFlags::S_DOWN);
        assert!(flags.contains(InstanceFlags::S_DOWN));

        flags.remove(InstanceFlags::S_DOWN);
        assert!(!flags.contains(InstanceFlags::S_DOWN));

        let combined = InstanceFlags::MASTER.union(InstanceFlags::S_DOWN);
        assert!(combined.contains(InstanceFlags::MASTER));
        assert!(combined.contains(InstanceFlags::S_DOWN));
    }

    #[test]
    fn sentinel_state_monitor_remove() {
        let mut state = SentinelState::new();
        assert!(state.monitor("mymaster", "127.0.0.1", 6379, 2).is_ok());
        assert!(state.monitor("mymaster", "127.0.0.1", 6380, 2).is_err());
        assert!(state.get_master("mymaster").is_some());
        assert!(state.remove("mymaster").is_ok());
        assert!(state.remove("mymaster").is_err());
    }

    #[test]
    fn sentinel_state_monitor_rejects_zero_quorum() {
        let mut state = SentinelState::new();

        assert_eq!(
            state.monitor("zero", "127.0.0.1", 6379, 0),
            Err("ERR Quorum must be 1 or greater.")
        );
        assert!(state.get_master("zero").is_none());
    }

    #[test]
    fn instance_s_down_transitions() {
        let addr = SentinelAddr::new("127.0.0.1", 6379);
        let mut instance = SentinelRedisInstance::new_master("test", addr, 2);

        assert!(!instance.is_s_down());
        instance.set_s_down(true, 1000);
        assert!(instance.is_s_down());
        assert_eq!(instance.s_down_since_time, 1000);

        instance.set_s_down(false, 2000);
        assert!(!instance.is_s_down());
        assert_eq!(instance.s_down_since_time, 1000);

        instance.set_o_down(true, 3000);
        instance.set_o_down(false, 4000);
        assert!(!instance.is_o_down());
        assert_eq!(instance.o_down_since_time, 3000);
    }

    #[test]
    fn tilt_mode_detection() {
        let mut state = SentinelState::new();

        state.check_tilt(1000);
        assert!(!state.tilt);

        state.check_tilt(1100);
        assert!(!state.tilt);

        state.check_tilt(5000);
        assert!(state.tilt);

        state.previous_time = 35_999;
        state.check_tilt(36000);
        assert!(!state.tilt);
        let events = state.drain_pubsub_events();
        assert_eq!(
            events,
            vec![
                ("+tilt".to_string(), "#tilt mode entered".to_string()),
                ("-tilt".to_string(), "#tilt mode exited".to_string()),
            ]
        );
    }

    #[test]
    fn tilt_triggers_on_backward_clock_step_and_refreshes_start() {
        let mut state = SentinelState::new();
        state.check_tilt(1000);

        state.check_tilt(999);
        assert!(state.tilt);
        assert_eq!(state.tilt_start_time, 999);

        state.check_tilt(4000);
        assert!(state.tilt);
        assert_eq!(state.tilt_start_time, 4000);

        state.previous_time = 34_000;
        state.check_tilt(34_001);
        assert!(!state.tilt);
    }

    #[test]
    fn failover_state_default() {
        assert_eq!(FailoverState::default(), FailoverState::None);
    }

    #[test]
    fn myid_is_unique_well_formed_run_id_pkdgs() {
        // (frankenredis-pkdgs) Every sentinel instance must get a DISTINCT
        // 40-char lowercase-hex run id (not the old shared constant), else
        // self-hello filtering in discovery.rs collapses all peers into "self".
        let a = SentinelState::new();
        let b = SentinelState::new();
        assert_eq!(a.myid.len(), 40);
        assert!(
            a.myid
                .iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "run id must be lowercase hex: {:?}",
            a.myid_hex()
        );
        assert_ne!(a.myid, b.myid, "two instances must not share a run id");
        // Stable within an instance.
        assert_eq!(a.myid_hex(), a.myid_hex());
        // Not the old deterministic placeholder.
        assert_ne!(a.myid_hex(), "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn fuzz_sentinel_parsers_corpus_matches_documented_contract() -> Result<(), String> {
        use crate::discovery::{HelloMessage, parse_replica_info_from_master};
        use crate::{Role, health::parse_info_response};
        use std::{fs, path::Path};

        let corpus_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/fuzz_sentinel_parsers");
        if !corpus_root.exists() {
            return Ok(());
        }

        for entry in fs::read_dir(&corpus_root)
            .map_err(|err| format!("read fuzz_sentinel_parsers corpus: {err}"))?
        {
            let path = entry
                .map_err(|err| format!("read fuzz_sentinel_parsers entry: {err}"))?
                .path();
            if !path.is_file() {
                continue;
            }
            // Skip fuzz-generated binary seeds (40 hex char SHA-1 filenames).
            // Only human-readable text seeds are validated against the contract.
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.len() == 40
                && name.chars().all(|c| c.is_ascii_hexdigit())
            {
                continue;
            }
            let body = fs::read_to_string(&path).map_err(|err| {
                format!(
                    "sentinel parser seed {} must be UTF-8: {err}",
                    path.display()
                )
            })?;
            let _ = HelloMessage::parse(&body);
            let _ = parse_replica_info_from_master(&body);
            let _ = parse_info_response(&body);
        }

        let hello = fs::read_to_string(corpus_root.join("hello_valid_ipv4.txt"))
            .map_err(|err| format!("read valid hello seed: {err}"))?;
        assert_eq!(
            HelloMessage::parse(hello.trim_end()).map(|msg| (msg.sentinel_port, msg.master_port)),
            Some((26379, 6379))
        );
        assert_eq!(
            HelloMessage::parse(&read_seed(&corpus_root, "hello_invalid_port.txt")?)
                .map(|msg| (msg.sentinel_port, msg.master_port)),
            Some((0, 6379))
        );
        assert!(HelloMessage::parse(&read_seed(&corpus_root, "hello_extra_field.txt")?).is_none());

        let replicas =
            parse_replica_info_from_master(&read_seed(&corpus_root, "info_master_replicas.txt")?);
        assert_eq!(
            replicas
                .iter()
                .map(|replica| (replica.ip.as_str(), replica.port, replica.slave_repl_offset))
                .collect::<Vec<_>>(),
            vec![("10.0.0.10", 6379, 12345), ("10.0.0.11", 6380, 12340)]
        );

        let partial_replicas = parse_replica_info_from_master(&read_seed(
            &corpus_root,
            "info_replica_missing_ip_or_port.txt",
        )?);
        assert_eq!(partial_replicas.len(), 1);
        assert_eq!(partial_replicas[0].ip, "10.0.0.12");
        assert_eq!(partial_replicas[0].port, 6382);

        let slave = parse_info_response(&read_seed(&corpus_root, "info_slave_down.txt")?);
        assert_eq!(slave.role, Some(Role::Slave));
        assert_eq!(slave.master_link_status, Some(false));
        assert_eq!(slave.master_link_down_since, Some(42_000));

        let malformed_link = parse_info_response(&read_seed(
            &corpus_root,
            "info_slave_malformed_link_status.txt",
        )?);
        assert_eq!(malformed_link.master_link_status, Some(false));
        assert_eq!(malformed_link.master_link_down_since, Some(7_000));

        let noisy = parse_info_response(&read_seed(&corpus_root, "info_noise_colons.txt")?);
        assert_eq!(noisy.role, Some(Role::Master));
        assert_eq!(noisy.connected_slaves, Some(0));
        Ok(())
    }

    fn read_seed(root: &std::path::Path, name: &str) -> Result<String, String> {
        std::fs::read_to_string(root.join(name))
            .map_err(|err| format!("read sentinel fuzz seed {name}: {err}"))
    }

    #[test]
    fn sentinel_config_parse_and_flushconfig_roundtrip() {
        let cfg = "\
port 26379
sentinel myid 0123456789abcdef0123456789abcdef01234567
sentinel announce-ip 10.0.0.5
sentinel announce-port 26380
sentinel resolve-hostnames yes
sentinel announce-hostnames yes
sentinel monitor mymaster 127.0.0.1 6379 2
sentinel down-after-milliseconds mymaster 5000
sentinel failover-timeout mymaster 15000
sentinel parallel-syncs mymaster 3
sentinel auth-pass mymaster secretpass
sentinel auth-user mymaster sentineluser
sentinel config-epoch mymaster 4
sentinel leader-epoch mymaster 5
sentinel known-replica mymaster 127.0.0.1 6380
sentinel known-sentinel mymaster 127.0.0.1 26381 fedcba9876543210fedcba9876543210fedcba98
sentinel current-epoch 7
";
        let mut state = SentinelState::new();
        parse_sentinel_config(&mut state, cfg).expect("parse sentinel.conf");
        assert_eq!(state.myid_hex(), "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(state.announce_ip.as_deref(), Some("10.0.0.5"));
        assert_eq!(state.announce_port, Some(26380));
        assert!(state.resolve_hostnames);
        assert!(state.announce_hostnames);
        assert_eq!(state.current_epoch, 7);

        let master = state.get_master("mymaster").expect("mymaster registered");
        assert_eq!(master.addr.port, 6379);
        assert_eq!(master.quorum, 2);
        assert_eq!(master.down_after_period, 5000);
        assert_eq!(master.failover_timeout, 15000);
        assert_eq!(master.parallel_syncs, 3);
        assert_eq!(master.auth_pass.as_deref(), Some("secretpass"));
        assert_eq!(master.auth_user.as_deref(), Some("sentineluser"));
        assert_eq!(master.config_epoch, 4);
        assert_eq!(master.leader_epoch, 5);
        assert!(master.slaves.contains_key("127.0.0.1:6380"));
        assert!(master.sentinels.contains_key("127.0.0.1:26381"));

        // Verify SENTINEL FLUSHCONFIG writes out a re-parseable config to disk.
        let tmp_path =
            std::env::temp_dir().join(format!("fr_sentinel_flush_{}.conf", std::process::id()));
        state.config_file_path = Some(tmp_path.clone());
        let reply = crate::commands::dispatch_sentinel_command(&mut state, &[b"FLUSHCONFIG"]);
        assert_eq!(reply, fr_protocol::RespFrame::SimpleString("OK".into()));
        let flushed = std::fs::read_to_string(&tmp_path).expect("read flushed sentinel.conf");
        let _ = std::fs::remove_file(&tmp_path);

        let mut reloaded = SentinelState::new();
        parse_sentinel_config(&mut reloaded, &flushed).expect("re-parse flushed sentinel.conf");
        assert_eq!(reloaded.myid_hex(), state.myid_hex());
        assert_eq!(reloaded.current_epoch, 7);
        let reloaded_master = reloaded.get_master("mymaster").expect("reloaded mymaster");
        assert_eq!(reloaded_master.quorum, 2);
        assert_eq!(reloaded_master.down_after_period, 5000);
        assert_eq!(reloaded_master.failover_timeout, 15000);
        assert_eq!(reloaded_master.parallel_syncs, 3);
        assert!(reloaded_master.slaves.contains_key("127.0.0.1:6380"));
        assert!(reloaded_master.sentinels.contains_key("127.0.0.1:26381"));
    }

    #[test]
    fn sentinel_failover_queues_and_runs_scripts_and_auto_flushes_config() {
        let mut state = SentinelState::new();
        state
            .monitor("mymaster", "127.0.0.1", 6379, 1)
            .expect("monitor mymaster");
        let tmp_conf =
            std::env::temp_dir().join(format!("fr_sentinel_autoflush_{}.conf", std::process::id()));
        state.config_file_path = Some(tmp_conf.clone());

        if let Some(master) = state.get_master_mut("mymaster") {
            master.notification_script = Some("/bin/true".to_string());
            master.client_reconfig_script = Some("/bin/false".to_string());
            master.failover_epoch = 3;
            let addr = SentinelAddr::new("127.0.0.1", 6380);
            let mut slave =
                crate::failover::reset_slave_instance("127.0.0.1:6380", addr, 1, 5000, 100);
            slave.flags.insert(InstanceFlags::PROMOTED);
            master.promoted_slave = Some(Box::new(slave.clone()));
            master.failover_state = FailoverState::WaitPromotion;
            master.slaves.insert("127.0.0.1:6380".to_string(), slave);
            crate::failover::apply_replica_probe(
                master,
                "127.0.0.1:6380",
                150,
                Some("role:master\r\n"),
            );
        }

        let mut ctx = crate::failover::FailoverContext::new();
        ctx.promoted_slave_key = Some("127.0.0.1:6380".to_string());
        crate::failover::finalize_failover(&mut state, "mymaster", &ctx, 200);

        // Promotion queues the sole leader/start callback; finalization adds
        // the switch notification without replacing it with an invented end.
        assert_eq!(state.scripts_queue.len(), 2);
        assert_eq!(state.scripts_queue[0].path, "/bin/false");
        assert_eq!(
            state.scripts_queue[0].args,
            vec![
                "mymaster",
                "leader",
                "start",
                "127.0.0.1",
                "6379",
                "127.0.0.1",
                "6380"
            ]
        );
        assert_eq!(state.scripts_queue[1].path, "/bin/true");
        assert_eq!(state.scripts_queue[1].args[0], "+switch-master");

        // Auto-flush wrote the updated master address (port 6380) to sentinel.conf.
        let flushed = std::fs::read_to_string(&tmp_conf).expect("auto-flushed sentinel.conf");
        assert!(
            flushed.contains("sentinel monitor mymaster 127.0.0.1 6380 1"),
            "flushed config should reflect promoted master: {flushed}"
        );

        // Spawn scripts and reap them once they exit.
        state.run_pending_scripts(200);
        for _ in 0..50 {
            if state.running_scripts == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            state.run_pending_scripts(250);
        }
        assert_eq!(state.running_scripts, 0);
        // /bin/true exited 0 and was removed; /bin/false exited 1 and was scheduled for retry.
        assert_eq!(state.scripts_queue.len(), 1);
        assert_eq!(state.scripts_queue[0].path, "/bin/false");
        assert_eq!(state.scripts_queue[0].retry_count, 1);
        assert!(state.scripts_queue[0].pid.is_none());
        assert_eq!(
            state.scripts_queue[0].start_time_ms,
            250 + state.debug_config.script_retry_delay
        );
    }

    #[cfg(unix)]
    #[test]
    fn sentinel_full_ll_warning_notification_script_catalog_executes_and_redacts_secrets() {
        use std::os::unix::fs::PermissionsExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fr-sentinel-notif-catalog-{unique}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let log_file = dir.join("events.log");
        let script_path = dir.join("notify.sh");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$1\" \"$2\" >> \"{}\"\n",
                log_file.display()
            ),
        )
        .expect("write notify script");
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod notify script");

        let mut state = SentinelState::new();
        state.deny_scripts_reconfig = false;
        state.previous_time = 10_000;
        let script_str = script_path.to_str().unwrap().to_string();
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[b"MONITOR", b"mymaster", b"127.0.0.1", b"6379", b"1"],
            ),
            fr_protocol::RespFrame::SimpleString("OK".to_string())
        );
        // Set notification-script + down-after-milliseconds + auth-pass (secret must NOT leak).
        assert_eq!(
            crate::commands::dispatch_sentinel_command(
                &mut state,
                &[
                    b"SET",
                    b"mymaster",
                    b"notification-script",
                    script_str.as_bytes(),
                    b"down-after-milliseconds",
                    b"1500",
                    b"auth-pass",
                    b"super_secret_sentinel_pw",
                ],
            ),
            fr_protocol::RespFrame::SimpleString("OK".to_string())
        );

        // Trigger leader vote (`+new-epoch` + `+vote-for-leader`), forced failover
        // (`+new-epoch` + `+try-failover` + `+elected-leader` + `+failover-state-select-slave`
        // + `+selected-slave`), `+reset-master`, and `-monitor`.
        let mut replica = SentinelRedisInstance::new_master(
            "127.0.0.1:6380",
            SentinelAddr::new("127.0.0.1", 6380),
            0,
        );
        replica.flags = InstanceFlags::SLAVE;
        replica.role_reported = Role::Slave;
        replica.slave_priority = 100;
        replica.link.disconnected = false;
        replica.link.last_avail_time = 10_000;
        replica.info_refresh = 10_000;
        state
            .get_master_mut("mymaster")
            .unwrap()
            .slaves
            .insert("127.0.0.1:6380".to_string(), replica);

        let _ = crate::commands::sentinel_vote_leader(
            &mut state,
            "mymaster",
            1,
            &"a".repeat(40),
            10_000,
        );
        state.previous_time = 10_100;
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"FAILOVER", b"mymaster"]),
            fr_protocol::RespFrame::SimpleString("OK".to_string())
        );
        // WaitStart -> SelectSlave (`+elected-leader`, `+failover-state-select-slave`)
        let _ = crate::failover::failover_step(&mut state, "mymaster", 10_200);
        // SelectSlave -> SendSlaveofNoone (`+selected-slave`)
        let _ = crate::failover::failover_step(&mut state, "mymaster", 10_300);
        // Reset master (`+reset-master`) and remove (`-monitor`)
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"RESET", b"mymaster"]),
            fr_protocol::RespFrame::Integer(1)
        );
        assert_eq!(
            crate::commands::dispatch_sentinel_command(&mut state, &[b"REMOVE", b"mymaster"]),
            fr_protocol::RespFrame::SimpleString("OK".to_string())
        );

        // Execute every queued notification script to completion.
        for tick in 0..100u64 {
            state.run_pending_scripts(20_000 + tick * 20);
            if state.scripts_queue.is_empty() && state.running_scripts == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            state.scripts_queue.is_empty() && state.running_scripts == 0,
            "all notification scripts should finish cleanly"
        );

        let log = std::fs::read_to_string(&log_file).expect("read captured notification log");
        for expected in [
            "+set|master mymaster 127.0.0.1 6379 down-after-milliseconds 1500",
            "+set|master mymaster 127.0.0.1 6379 auth-pass",
            "+new-epoch|1",
            "+vote-for-leader|",
            "+try-failover|master mymaster 127.0.0.1 6379",
            "+elected-leader|master mymaster 127.0.0.1 6379",
            "+failover-state-select-slave|master mymaster 127.0.0.1 6379",
            "+selected-slave|slave 127.0.0.1:6380",
            "+reset-master|master mymaster 127.0.0.1 6379",
            "-monitor|master mymaster 127.0.0.1 6379",
        ] {
            assert!(
                log.contains(expected),
                "missing expected notification event `{expected}` in:\n{log}"
            );
        }
        assert!(
            !log.contains("super_secret_sentinel_pw"),
            "auth-pass secret leaked into notification script log!\n{log}"
        );
    }

    #[test]
    fn notification_queue_retains_latest_hooks_without_dropping_pubsub() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        state
            .get_master_mut("mymaster")
            .unwrap()
            .notification_script = Some("/notify".to_string());
        for epoch in 0..SENTINEL_SCRIPT_MAX_QUEUE + 10 {
            state.queue_notification_script("mymaster", "+new-epoch", &epoch.to_string());
        }
        assert_eq!(state.scripts_queue.len(), SENTINEL_SCRIPT_MAX_QUEUE);
        assert_eq!(state.scripts_queue[0].args, vec!["+new-epoch", "10"]);
        assert_eq!(
            state.scripts_queue.last().unwrap().args,
            vec![
                "+new-epoch".to_string(),
                (SENTINEL_SCRIPT_MAX_QUEUE + 9).to_string()
            ]
        );
        assert!(
            state
                .scripts_queue
                .iter()
                .all(|job| job.pid.is_none() && job.retry_count == 0 && job.start_time_ms == 0)
        );
        assert_eq!(
            state.drain_pubsub_events().len(),
            SENTINEL_SCRIPT_MAX_QUEUE + 10
        );
    }

    #[cfg(unix)]
    #[test]
    fn full_script_queue_retains_client_reconfiguration_and_running_children() {
        struct ReapScriptChildren(SentinelState);
        impl Drop for ReapScriptChildren {
            fn drop(&mut self) {
                for child in self.0.running_script_children.values_mut() {
                    drop(child.stdin.take());
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let mut guarded_state = ReapScriptChildren(SentinelState::new());
        let state = &mut guarded_state.0;
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        state
            .get_master_mut("mymaster")
            .unwrap()
            .client_reconfig_script = Some("/reconfigure".to_string());

        // A child blocked on its input stays alive deterministically. The
        // guard kills and reaps it even if an assertion fails before cleanup.
        let child = std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn running callback");
        let pid = i64::from(child.id());
        state.queue_script_job("/bin/cat".to_string(), Vec::new());
        state.scripts_queue[0].pid = Some(pid);
        state.scripts_queue[0].start_time_ms = 1_000;
        state.running_scripts = 1;
        state.running_script_children.insert(pid, child);
        for name in ["oldest-retry", "next-retry"] {
            state.queue_script_job("/notify".to_string(), vec![name.to_string()]);
            let retry = state.scripts_queue.last_mut().unwrap();
            retry.retry_count = 2;
            retry.start_time_ms = 1_000_000;
        }
        for index in 3..SENTINEL_SCRIPT_MAX_QUEUE {
            state.queue_script_job("/notify".to_string(), vec![format!("event-{index}")]);
        }

        state.queue_client_reconfig_script(
            "mymaster",
            "leader",
            "start",
            "127.0.0.1",
            6379,
            "127.0.0.1",
            6380,
        );

        assert_eq!(state.scripts_queue.len(), SENTINEL_SCRIPT_MAX_QUEUE);
        assert_eq!(state.scripts_queue[0].pid, Some(pid));
        assert_eq!(state.scripts_queue[0].start_time_ms, 1_000);
        assert_eq!(state.running_scripts, 1);
        assert_eq!(state.running_script_children.len(), 1);
        assert!(
            state
                .running_script_children
                .get_mut(&pid)
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
        );
        let retry = &state.scripts_queue[1];
        assert_eq!(retry.args, ["next-retry"]);
        assert_eq!(retry.retry_count, 2);
        assert_eq!(retry.start_time_ms, 1_000_000);
        assert!(retry.pid.is_none());
        for (job, index) in state.scripts_queue[2..SENTINEL_SCRIPT_MAX_QUEUE - 1]
            .iter()
            .zip(3..SENTINEL_SCRIPT_MAX_QUEUE)
        {
            assert_eq!(job.args, [format!("event-{index}")]);
        }
        let latest = state.scripts_queue.last().unwrap();
        assert_eq!(latest.path, "/reconfigure");
        assert_eq!(
            latest.args,
            [
                "mymaster",
                "leader",
                "start",
                "127.0.0.1",
                "6379",
                "127.0.0.1",
                "6380"
            ]
        );
        assert!(latest.pid.is_none());
        assert_eq!(latest.retry_count, 0);
        assert_eq!(latest.start_time_ms, 0);

        let mut child = state.running_script_children.remove(&pid).unwrap();
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn all_running_script_queue_remains_bounded_without_discarding_children() {
        let mut state = SentinelState::new();
        // The real scheduler caps running jobs below the queue limit. Exercise
        // a fully occupied injected state as well: only the new job is safe
        // to discard, and queueing must not panic or forget a child.
        for index in 0..SENTINEL_SCRIPT_MAX_QUEUE {
            state.queue_script_job("/running".to_string(), vec![index.to_string()]);
            state.scripts_queue.last_mut().unwrap().pid = Some(index as i64 + 1);
        }
        state.running_scripts = SENTINEL_SCRIPT_MAX_QUEUE;
        state.queue_script_job("/new".to_string(), Vec::new());
        assert_eq!(state.scripts_queue.len(), SENTINEL_SCRIPT_MAX_QUEUE);
        assert_eq!(state.running_scripts, SENTINEL_SCRIPT_MAX_QUEUE);
        for (index, job) in state.scripts_queue.iter().enumerate() {
            assert_eq!(job.path, "/running");
            assert_eq!(job.pid, Some(index as i64 + 1));
            assert_eq!(job.args, [index.to_string()]);
        }
    }

    #[test]
    fn tilt_events_remain_global_pubsub_events_without_script_callbacks() {
        let mut state = SentinelState::new();
        state.monitor("mymaster", "127.0.0.1", 6379, 1).unwrap();
        state
            .get_master_mut("mymaster")
            .unwrap()
            .notification_script = Some("/notify".to_string());
        state.check_tilt(1000);
        state.check_tilt(1000 + TILT_TRIGGER_MS + 1);
        let start = state.tilt_start_time;
        for now in (start + 1000..=start + TILT_PERIOD_MS).step_by(1000) {
            state.check_tilt(now);
        }
        assert!(!state.tilt);
        assert_eq!(
            state.drain_pubsub_events(),
            vec![
                ("+tilt".to_string(), "#tilt mode entered".to_string()),
                ("-tilt".to_string(), "#tilt mode exited".to_string())
            ]
        );
        assert!(state.scripts_queue.is_empty());
    }
}
