//! Durable Redis Cluster identity and static primary/replica topology.
//!
//! Primary and replica records from Redis 7.2 nodes.conf form a static topology.
//! Accepted flags are `master` or `slave`, optionally accompanied by `myself`.
//! Additional flags, including `nofailover` and failure state, are rejected rather
//! than silently discarded. Local importing/migrating slots survive restarts
//! alongside static ownership; cluster-bus discovery and failover remain separate.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{File, OpenOptions, TryLockError},
    io::{self, Read, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use fr_store::{ClusterPeer, Store};

const MAX_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClusterConfig {
    node_id: String,
    shard_id: String,
    replica_of: Option<String>,
    ip: String,
    hostname: Option<String>,
    auxiliary: BTreeMap<String, String>,
    current_epoch: u64,
    config_epoch: u64,
    pub(super) last_vote_epoch: u64,
    slots: BTreeSet<u16>,
    peers: BTreeMap<String, ClusterPeer>,
    migrating_slots_to: BTreeMap<u16, String>,
    importing_slots_from: BTreeMap<u16, String>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn node_id(value: &str) -> io::Result<String> {
    if value.len() != 40 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(
            "cluster node and shard IDs must contain 40 hexadecimal digits",
        ));
    }
    Ok(value.to_ascii_lowercase())
}

fn unsigned(value: &str) -> io::Result<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid("invalid unsigned integer in cluster configuration"));
    }
    value
        .parse()
        .map_err(|_| invalid("cluster configuration integer overflow"))
}

fn slot(value: &str) -> io::Result<u16> {
    let parsed = unsigned(value)?;
    if parsed >= 16_384 {
        return Err(invalid("cluster hash slot is outside 0..16383"));
    }
    Ok(parsed as u16)
}

fn parse_address(value: &str, local: bool) -> io::Result<ClusterPeer> {
    let address: Vec<_> = value.split(',').collect();
    let (host, ports) = address[0]
        .rsplit_once(':')
        .ok_or_else(|| invalid("invalid cluster node address"))?;
    if host.is_empty() {
        if !local {
            return Err(invalid("remote cluster primary has no IP address"));
        }
    } else {
        let ip = host
            .parse::<std::net::IpAddr>()
            .map_err(|_| invalid("invalid cluster node IP address"))?;
        if !local && (ip.is_unspecified() || ip.is_multicast()) {
            return Err(invalid("remote cluster primary has no routable IP address"));
        }
    }
    let (port, bus_port) = ports.split_once('@').unwrap_or((ports, "0"));
    let port = u16::try_from(unsigned(port)?).map_err(|_| invalid("invalid cluster node port"))?;
    let bus_port =
        u16::try_from(unsigned(bus_port)?).map_err(|_| invalid("invalid cluster node bus port"))?;
    if !local && port == 0 {
        return Err(invalid(
            "remote cluster primary requires a nonzero client port",
        ));
    }
    let hostname = address
        .get(1)
        .filter(|hostname| !hostname.is_empty())
        .map(|hostname| hostname.to_string());
    let mut shard_id = None;
    let mut auxiliary = BTreeMap::new();
    for field in address.iter().skip(2) {
        let (name, value) = field
            .split_once('=')
            .ok_or_else(|| invalid("invalid cluster auxiliary field"))?;
        match name {
            "shard-id" => {
                if shard_id.replace(node_id(value)?).is_some() {
                    return Err(invalid("duplicate cluster shard ID"));
                }
                continue;
            }
            "tcp-port" | "tls-port" => {
                if unsigned(value)? > u64::from(u16::MAX) {
                    return Err(invalid("invalid cluster auxiliary port"));
                }
            }
            "nodename" => {}
            _ => return Err(invalid("unsupported cluster auxiliary field")),
        }
        if auxiliary
            .insert(name.to_string(), value.to_string())
            .is_some()
        {
            return Err(invalid("duplicate cluster auxiliary field"));
        }
    }
    if !local
        && auxiliary
            .get("tcp-port")
            .is_some_and(|value| value.parse::<u16>().ok() != Some(port))
    {
        return Err(invalid(
            "cluster TLS endpoint records require a matching TCP client port",
        ));
    }
    Ok(ClusterPeer {
        ip: host.to_string(),
        port,
        bus_port,
        hostname,
        // Resolve old-format IDs after reading the whole topology, so replicas
        // inherit their primary's shard even when their record appears first.
        shard_id: shard_id.unwrap_or_default(),
        auxiliary,
        ..ClusterPeer::default()
    })
}

fn encode_address(
    ip: &str,
    port: u16,
    bus_port: u16,
    hostname: Option<&str>,
    shard_id: &str,
    auxiliary: &BTreeMap<String, String>,
) -> String {
    let mut address = format!(
        "{ip}:{port}@{bus_port},{},shard-id={shard_id}",
        hostname.unwrap_or("")
    );
    for (name, value) in auxiliary {
        let _ = write!(address, ",{name}={value}");
    }
    address
}

fn encode_node(
    out: &mut String,
    node_id: &str,
    address: &str,
    local: bool,
    replica_of: Option<&str>,
    config_epoch: u64,
    slots: &BTreeSet<u16>,
) {
    let flags = match (local, replica_of.is_some()) {
        (true, true) => "myself,slave",
        (true, false) => "myself,master",
        (false, true) => "slave",
        (false, false) => "master",
    };
    let primary = replica_of.unwrap_or("-");
    let _ = write!(
        out,
        "{node_id} {address} {flags} {primary} 0 0 {config_epoch} connected"
    );
    let mut slots = slots.iter().copied();
    if let Some(mut start) = slots.next() {
        let mut end = start;
        for value in slots.chain(std::iter::once(u16::MAX)) {
            if value == end + 1 {
                end = value;
                continue;
            }
            if start == end {
                let _ = write!(out, " {start}");
            } else {
                let _ = write!(out, " {start}-{end}");
            }
            start = value;
            end = value;
        }
    }
}

impl ClusterConfig {
    pub(super) fn from_store(store: &Store, last_vote_epoch: u64) -> Self {
        let peers = store
            .cluster_peers
            .iter()
            .map(|(id, peer)| {
                let mut peer = peer.clone();
                peer.replication_offset = 0;
                (id.clone(), peer)
            })
            .collect();
        Self {
            node_id: store.cluster_node_id.clone(),
            shard_id: store.cluster_shard_id.clone(),
            replica_of: store.cluster_replica_of.clone(),
            ip: store.cluster_node_ip.clone(),
            hostname: store.cluster_node_hostname.clone(),
            auxiliary: store.cluster_node_auxiliary.clone(),
            current_epoch: store.cluster_current_epoch,
            config_epoch: store.cluster_my_config_epoch,
            last_vote_epoch,
            slots: store.cluster_assigned_slots.clone(),
            peers,
            migrating_slots_to: store.cluster_migrating_slots_to.clone(),
            importing_slots_from: store.cluster_importing_slots_from.clone(),
        }
    }

    pub(super) fn apply(&self, store: &mut Store) {
        store.cluster_node_id.clone_from(&self.node_id);
        store.cluster_shard_id.clone_from(&self.shard_id);
        store.cluster_replica_of.clone_from(&self.replica_of);
        store.cluster_node_ip.clone_from(&self.ip);
        store.cluster_node_hostname.clone_from(&self.hostname);
        store.cluster_node_auxiliary.clone_from(&self.auxiliary);
        store.cluster_current_epoch = self.current_epoch;
        store.cluster_my_config_epoch = self.config_epoch;
        store.cluster_assigned_slots.clone_from(&self.slots);
        store.cluster_peers.clone_from(&self.peers);
        store
            .cluster_migrating_slots_to
            .clone_from(&self.migrating_slots_to);
        store
            .cluster_importing_slots_from
            .clone_from(&self.importing_slots_from);
    }

    pub(super) fn parse(input: &str) -> io::Result<Self> {
        if input
            .bytes()
            .any(|byte| byte.is_ascii_control() && !byte.is_ascii_whitespace())
        {
            return Err(invalid(
                "invalid control character in cluster configuration",
            ));
        }
        let mut local = None;
        let mut peers = BTreeMap::new();
        let mut node_ids = BTreeSet::new();
        let mut assigned_slots = BTreeSet::new();
        let mut migrating_slots_to = BTreeMap::new();
        let mut importing_slots_from = BTreeMap::new();
        let mut highest_config_epoch = 0_u64;
        let mut current_epoch = None;
        let mut last_vote_epoch = None;
        for line in input.lines().filter(|line| !line.trim().is_empty()) {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if fields
                .first()
                .is_some_and(|field| field.eq_ignore_ascii_case("vars"))
            {
                if fields.len().is_multiple_of(2) {
                    return Err(invalid("cluster vars must be name/value pairs"));
                }
                for [name, raw_value] in fields[1..].as_chunks::<2>().0 {
                    let value = unsigned(raw_value)?;
                    let destination = if name.eq_ignore_ascii_case("currentEpoch") {
                        &mut current_epoch
                    } else if name.eq_ignore_ascii_case("lastVoteEpoch") {
                        &mut last_vote_epoch
                    } else {
                        return Err(invalid("unsupported cluster configuration variable"));
                    };
                    if destination.replace(value).is_some() {
                        return Err(invalid("duplicate cluster configuration variable"));
                    }
                }
                continue;
            }
            if fields.len() < 8 {
                return Err(invalid(
                    "cluster node record requires at least eight fields",
                ));
            }
            let id = node_id(fields[0])?;
            if !node_ids.insert(id.clone()) {
                return Err(invalid("duplicate cluster node ID"));
            }
            let flags: Vec<_> = fields[2].split(',').collect();
            let is_local = flags.contains(&"myself");
            let is_replica = flags.contains(&"slave");
            if flags.contains(&"master") == is_replica
                || flags.len() != if is_local { 2 } else { 1 }
                || flags
                    .iter()
                    .any(|flag| !matches!(*flag, "myself" | "master" | "slave"))
            {
                return Err(invalid(
                    "only primary and replica cluster records without failure flags are supported",
                ));
            }
            let replica_of = if is_replica {
                Some(node_id(fields[3])?)
            } else if fields[3] == "-" {
                None
            } else {
                return Err(invalid("cluster primary cannot have an upstream node"));
            };
            if is_replica && fields.len() != 8 {
                return Err(invalid("cluster replica cannot own slots or slot handoffs"));
            }
            if is_local && local.is_some() {
                return Err(invalid("cluster configuration has multiple local nodes"));
            }
            let mut node = parse_address(fields[1], is_local)?;
            node.node_id = id;
            node.replica_of = replica_of;
            unsigned(fields[4])?;
            unsigned(fields[5])?;
            let config_epoch = unsigned(fields[6])?;
            node.config_epoch = config_epoch;
            highest_config_epoch = highest_config_epoch.max(config_epoch);
            if !matches!(fields[7], "connected" | "disconnected") {
                return Err(invalid("invalid cluster link state"));
            }
            let mut slots = BTreeSet::new();
            for range in &fields[8..] {
                if range.starts_with('[') {
                    if !is_local {
                        return Err(invalid(
                            "cluster slot handoffs must belong to the local node",
                        ));
                    }
                    let marker = range
                        .strip_prefix('[')
                        .and_then(|value| value.strip_suffix(']'))
                        .ok_or_else(|| invalid("invalid cluster slot handoff marker"))?;
                    let (raw_slot, target, destination) =
                        if let Some((raw_slot, target)) = marker.split_once("->-") {
                            (raw_slot, target, &mut migrating_slots_to)
                        } else if let Some((raw_slot, target)) = marker.split_once("-<-") {
                            (raw_slot, target, &mut importing_slots_from)
                        } else {
                            return Err(invalid("invalid cluster slot handoff direction"));
                        };
                    if destination
                        .insert(slot(raw_slot)?, node_id(target)?)
                        .is_some()
                    {
                        return Err(invalid("duplicate cluster slot handoff marker"));
                    }
                    continue;
                }
                let (first, last) = range.split_once('-').unwrap_or((range, range));
                let first = slot(first)?;
                let last = slot(last)?;
                if first > last {
                    return Err(invalid("cluster slot range is reversed"));
                }
                for value in first..=last {
                    if !assigned_slots.insert(value) {
                        return Err(invalid("cluster hash slot is assigned more than once"));
                    }
                    slots.insert(value);
                }
            }
            if is_local {
                local = Some(Self {
                    node_id: node.node_id,
                    shard_id: node.shard_id,
                    replica_of: node.replica_of,
                    ip: node.ip,
                    hostname: node.hostname,
                    auxiliary: node.auxiliary,
                    current_epoch: 0,
                    config_epoch,
                    last_vote_epoch: 0,
                    slots,
                    peers: BTreeMap::new(),
                    migrating_slots_to: BTreeMap::new(),
                    importing_slots_from: BTreeMap::new(),
                });
            } else {
                node.slots = slots;
                peers.insert(node.node_id.clone(), node);
            }
        }
        let mut local = local.ok_or_else(|| invalid("cluster configuration has no local node"))?;
        // Redis protects against a manually edited currentEpoch below configEpoch.
        local.current_epoch = current_epoch.unwrap_or(0).max(highest_config_epoch);
        local.last_vote_epoch = last_vote_epoch.unwrap_or(0);
        local.peers = peers;
        let mut primary_shards = BTreeMap::<String, String>::new();
        for (id, replica_of, shard) in std::iter::once((
            local.node_id.as_str(),
            local.replica_of.as_deref(),
            local.shard_id.as_str(),
        ))
        .chain(local.peers.values().map(|peer| {
            (
                peer.node_id.as_str(),
                peer.replica_of.as_deref(),
                peer.shard_id.as_str(),
            )
        })) {
            let primary = if let Some(primary) = replica_of {
                if primary == id {
                    return Err(invalid("cluster replica cannot replicate itself"));
                }
                let upstream_is_primary = if primary == local.node_id {
                    local.replica_of.is_none()
                } else {
                    local
                        .peers
                        .get(primary)
                        .ok_or_else(|| invalid("cluster replica references an unknown primary"))?
                        .replica_of
                        .is_none()
                };
                if !upstream_is_primary {
                    return Err(invalid("cluster replica upstream must be a primary"));
                }
                primary
            } else {
                id
            };
            let shared_shard = primary_shards.entry(primary.to_string()).or_default();
            if !shard.is_empty() {
                if !shared_shard.is_empty() && shared_shard.as_str() != shard {
                    return Err(invalid("cluster primary and replica shard IDs disagree"));
                }
                if shared_shard.is_empty() {
                    shard.clone_into(shared_shard);
                }
            }
        }
        // Old-format topologies need one new ID per primary, shared by every
        // replica. Explicit IDs, wherever first supplied, are never replaced.
        for shard in primary_shards.values_mut() {
            if shard.is_empty() {
                *shard = fr_store::generate_run_id_hex();
            }
        }
        if primary_shards.values().collect::<BTreeSet<_>>().len() != primary_shards.len() {
            return Err(invalid("multiple primary nodes share a cluster shard ID"));
        }
        local.shard_id =
            primary_shards[local.replica_of.as_deref().unwrap_or(&local.node_id)].clone();
        for peer in local.peers.values_mut() {
            peer.shard_id =
                primary_shards[peer.replica_of.as_deref().unwrap_or(&peer.node_id)].clone();
        }
        // A valid target may occur after the local row. Ownership is separate:
        // DELSLOTS intentionally leaves migration state on an unassigned slot.
        for target in migrating_slots_to
            .values()
            .chain(importing_slots_from.values())
        {
            if !node_ids.contains(target) {
                return Err(invalid("cluster slot handoff references an unknown node"));
            }
            if (target == &local.node_id && local.replica_of.is_some())
                || local
                    .peers
                    .get(target)
                    .is_some_and(|peer| peer.replica_of.is_some())
            {
                return Err(invalid("cluster slot handoff must reference a primary"));
            }
        }
        local.migrating_slots_to = migrating_slots_to;
        local.importing_slots_from = importing_slots_from;
        if local.last_vote_epoch > local.current_epoch {
            return Err(invalid("cluster lastVoteEpoch exceeds currentEpoch"));
        }
        Ok(local)
    }

    pub(super) fn encode(&self, port: u16, bus_port: u16) -> String {
        let mut out = String::new();
        let mut local_auxiliary = self.auxiliary.clone();
        if let Some(tcp_port) = local_auxiliary.get_mut("tcp-port") {
            // A live port override must not leave a contradictory auxiliary
            // endpoint for Redis or another server reading the rewritten file.
            *tcp_port = port.to_string();
        }
        encode_node(
            &mut out,
            &self.node_id,
            &encode_address(
                &self.ip,
                port,
                bus_port,
                self.hostname.as_deref(),
                &self.shard_id,
                &local_auxiliary,
            ),
            true,
            self.replica_of.as_deref(),
            self.config_epoch,
            &self.slots,
        );
        let handoff_slots: BTreeSet<_> = self
            .migrating_slots_to
            .keys()
            .chain(self.importing_slots_from.keys())
            .copied()
            .collect();
        for slot in handoff_slots {
            if let Some(target) = self.migrating_slots_to.get(&slot) {
                let _ = write!(out, " [{slot}->-{target}]");
            }
            if let Some(source) = self.importing_slots_from.get(&slot) {
                // Both directions can coexist after DELSLOTS then IMPORTING.
                // Persist both accepted markers so a restart loses no state.
                let _ = write!(out, " [{slot}-<-{source}]");
            }
        }
        out.push('\n');
        for peer in self.peers.values() {
            encode_node(
                &mut out,
                &peer.node_id,
                &encode_address(
                    &peer.ip,
                    peer.port,
                    peer.bus_port,
                    peer.hostname.as_deref(),
                    &peer.shard_id,
                    &peer.auxiliary,
                ),
                false,
                peer.replica_of.as_deref(),
                peer.config_epoch,
                &peer.slots,
            );
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "vars currentEpoch {} lastVoteEpoch {}",
            self.current_epoch, self.last_vote_epoch
        );
        out
    }
}

/// The stable companion lock survives atomic replacement of nodes.conf. The
/// published file is also locked, interoperating with Redis's config-file lock.
#[derive(Debug)]
pub(super) struct ClusterConfigFile {
    path: PathBuf,
    _lease: File,
    published: File,
}

fn lock(file: &File) -> io::Result<()> {
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "cluster configuration is already in use by another server",
        ),
        TryLockError::Error(error) => error,
    })
}

impl ClusterConfigFile {
    pub(super) fn open(path: &Path) -> io::Result<(Self, Option<ClusterConfig>)> {
        let filename = path
            .file_name()
            .ok_or_else(|| invalid("invalid cluster config filename"))?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let canonical = parent.canonicalize()?.join(filename);
        // Resolve an existing symlink before locking and replacing the target.
        let path = match canonical.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => canonical,
            Err(error) => return Err(error),
        };
        if let Ok(metadata) = path.metadata()
            && !metadata.is_file()
        {
            return Err(invalid("cluster configuration must be a regular file"));
        }
        let mut lease_path = path.as_os_str().to_os_string();
        lease_path.push(".lock");
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(lease_path))?;
        lock(&lease)?;
        let published = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        lock(&published)?;
        if !published.metadata()?.is_file() {
            return Err(invalid("cluster configuration must be a regular file"));
        }
        fr_config::SensitiveFile::Cluster.inspect(&published);
        fr_config::SensitiveFile::Cluster.inspect_parent_dir(&path);
        let mut bytes = Vec::new();
        (&published)
            .take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(invalid("cluster configuration exceeds the size limit"));
        }
        let state = if bytes.is_empty() {
            None
        } else {
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| invalid("cluster configuration is not UTF-8"))?;
            Some(ClusterConfig::parse(text)?)
        };
        Ok((
            Self {
                path,
                _lease: lease,
                published,
            },
            state,
        ))
    }

    pub(super) fn publish(&mut self, bytes: &[u8]) -> io::Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("cluster config has no parent directory"))?;
        let permissions = self.published.metadata()?.permissions();
        let mut staged = None;
        for _ in 0..128 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut name = self.path.as_os_str().to_os_string();
            name.push(format!(".tmp-{}-{sequence}", std::process::id()));
            let path = PathBuf::from(name);
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    staged = Some((path, file));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let (path, mut file) = staged.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "cannot reserve cluster configuration staging file",
            )
        })?;
        let result = (|| {
            lock(&file)?;
            file.write_all(bytes)?;
            file.set_permissions(permissions)?;
            file.sync_all()?;
            std::fs::rename(&path, &self.path)?;
            // Hold the new inode's lock even if directory fsync reports an error.
            self.published = file;
            #[cfg(unix)]
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{ClusterConfig, ClusterConfigFile};
    use crate::{Runtime, RuntimePolicy};
    use fr_protocol::RespFrame;
    use std::path::{Path, PathBuf};

    const NODE: &str = "0123456789abcdef0123456789abcdef01234567";
    const SHARD: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PEER_SHARD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const CANDIDATE_A: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const CANDIDATE_B: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn fixture(slots: &str) -> String {
        format!(
            "{NODE} 127.0.0.1:6379@16379,,shard-id={SHARD} myself,master - 0 0 7 connected {slots}\nvars currentEpoch 9 lastVoteEpoch 8\n"
        )
    }

    fn peer_fixture(slots: &str) -> String {
        format!(
            "{PEER} 2001:db8::2:6380@16380,peer.example,shard-id={PEER_SHARD},nodename=remote,tcp-port=6380,tls-port=0 master - 2 3 23 connected {slots}\n"
        )
    }

    fn directory(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "fr_cluster_config_{label}_{}_{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn command(runtime: &mut Runtime, parts: &[&[u8]]) -> RespFrame {
        runtime.execute_frame(
            RespFrame::Array(Some(
                parts
                    .iter()
                    .map(|part| RespFrame::BulkString(Some(part.to_vec())))
                    .collect(),
            )),
            0,
        )
    }

    fn runtime(directory: &Path) -> Runtime {
        let mut runtime = Runtime::new(RuntimePolicy::default());
        runtime.set_server_port(6379);
        runtime.set_cluster_enabled(true);
        runtime.initialize_cluster_config(directory).unwrap();
        runtime
    }

    fn voting_fixture() -> String {
        format!(
            "{}{}{CANDIDATE_A} 127.0.0.3:6381@16381,,shard-id={PEER_SHARD} slave {PEER} 0 0 0 connected\n{CANDIDATE_B} 127.0.0.4:6382@16382,,shard-id={PEER_SHARD} slave {PEER} 0 0 0 connected\n",
            fixture("0-8191"),
            peer_fixture("8192-16383"),
        )
    }

    fn vote_request(candidate: &str, epoch: u64) -> fr_protocol::cluster_bus::ClusterBusMessage {
        use fr_protocol::cluster_bus::{
            ClusterBusMessage, ClusterBusMessageKind, MESSAGE_FORCEACK, NODE_REPLICA,
        };
        let mut request =
            ClusterBusMessage::new(ClusterBusMessageKind::FailoverAuthRequest, candidate.into());
        request.replica_of = Some(PEER.into());
        request.flags = NODE_REPLICA;
        let (ip, port) = if candidate == CANDIDATE_A {
            ("127.0.0.3", 6381)
        } else {
            ("127.0.0.4", 6382)
        };
        request.ip = Some(ip.parse().unwrap());
        request.port = port;
        request.bus_port = port + 10000;
        request.current_epoch = epoch;
        request.config_epoch = 23;
        request.message_flags[0] |= MESSAGE_FORCEACK;
        request.set_slot(8192, true).unwrap();
        request
    }

    fn vote_count(actions: &[fr_store::ClusterBusAction]) -> usize {
        actions
            .iter()
            .filter(|action| {
                matches!(
                    action,
                    fr_store::ClusterBusAction::Send { message, .. }
                        if message.kind
                            == fr_protocol::cluster_bus::ClusterBusMessageKind::FailoverAuthAck
                )
            })
            .count()
    }

    fn relearn_voting_topology(runtime: &mut Runtime, now_ms: u64) {
        use fr_protocol::cluster_bus::{
            ClusterBusMessage, ClusterBusMessageKind, NODE_PRIMARY, NODE_REPLICA,
        };
        assert_eq!(
            command(runtime, &[b"CLUSTER", b"ADDSLOTSRANGE", b"0", b"8191"]),
            RespFrame::SimpleString("OK".to_string())
        );
        let topology = ClusterConfig::parse(&voting_fixture()).unwrap();
        for peer in topology.peers.values() {
            let mut message =
                ClusterBusMessage::new(ClusterBusMessageKind::Pong, peer.node_id.clone());
            message.flags = if peer.replica_of.is_some() {
                NODE_REPLICA
            } else {
                NODE_PRIMARY
            };
            message.replica_of = peer.replica_of.clone();
            message.ip = Some(peer.ip.parse().unwrap());
            message.port = peer.port;
            message.bus_port = peer.bus_port;
            message.current_epoch = topology.current_epoch;
            message.extensions.shard_id = Some(peer.shard_id.clone());
            let owner = peer
                .replica_of
                .as_ref()
                .and_then(|primary| topology.peers.get(primary))
                .unwrap_or(peer);
            message.config_epoch = owner.config_epoch;
            for slot in &owner.slots {
                message.set_slot(*slot, true).unwrap();
            }
            runtime.cluster_bus_on_message(&peer.ip, message, now_ms);
        }
        assert_eq!(
            vote_count(&runtime.cluster_bus_drain_and_apply_actions(now_ms)),
            0
        );
    }

    #[test]
    fn soft_reset_preserves_same_epoch_vote_refusal_and_hard_reset_starts_a_new_identity() {
        for explicit_soft in [false, true] {
            let directory = directory("vote_reset");
            let path = directory.join("nodes.conf");
            std::fs::write(&path, voting_fixture()).unwrap();
            let mut node = runtime(&directory);
            node.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 23), 1000);
            assert_eq!(
                vote_count(&node.cluster_bus_drain_and_apply_actions(1000)),
                1
            );

            let reset: &[&[u8]] = if explicit_soft {
                &[b"CLUSTER", b"RESET", b"SOFT"]
            } else {
                &[b"CLUSTER", b"RESET"]
            };
            assert_eq!(
                command(&mut node, reset),
                RespFrame::SimpleString("OK".to_string())
            );
            assert_eq!(node.server.store.cluster_node_id, NODE);
            assert_eq!(node.server.store.cluster_current_epoch, 23);
            assert_eq!(node.server.store.cluster_bus.last_vote_epoch, 23);
            assert_eq!(node.server.cluster_last_vote_epoch, 23);
            assert!(node.server.store.cluster_peers.is_empty());
            assert!(node.server.store.cluster_assigned_slots.is_empty());
            let saved = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved.node_id, NODE);
            assert_eq!(saved.last_vote_epoch, 23);

            // Rebuild membership through the real command and heartbeat paths;
            // a same-term request must still respect the pre-reset promise.
            relearn_voting_topology(&mut node, 2000);
            node.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 23), 3000);
            assert_eq!(
                vote_count(&node.cluster_bus_drain_and_apply_actions(3000)),
                0
            );
            node.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 24), 4000);
            assert_eq!(
                vote_count(&node.cluster_bus_drain_and_apply_actions(4000)),
                1
            );
            drop(node);

            let mut node = runtime(&directory);
            node.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 24), 5000);
            assert_eq!(
                vote_count(&node.cluster_bus_drain_and_apply_actions(5000)),
                0
            );
            assert_eq!(
                command(&mut node, &[b"CLUSTER", b"RESET", b"HARD"]),
                RespFrame::SimpleString("OK".to_string())
            );
            let new_identity = node.server.store.cluster_node_id.clone();
            assert_ne!(new_identity, NODE);
            assert_eq!(node.server.store.cluster_current_epoch, 0);
            assert_eq!(node.server.store.cluster_my_config_epoch, 0);
            assert_eq!(node.server.store.cluster_bus.last_vote_epoch, 0);
            assert_eq!(node.server.cluster_last_vote_epoch, 0);
            let saved = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved.node_id, new_identity);
            assert_eq!(saved.current_epoch, 0);
            assert_eq!(saved.last_vote_epoch, 0);

            // HARD explicitly creates a new voter. Its new identity can make
            // a fresh promise after it learns the configured cluster again.
            relearn_voting_topology(&mut node, 6000);
            node.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 24), 7000);
            let actions = node.cluster_bus_drain_and_apply_actions(7000);
            assert_eq!(vote_count(&actions), 1);
            assert!(actions.iter().any(|action| {
                matches!(
                    action,
                    fr_store::ClusterBusAction::Send { message, .. }
                        if message.kind
                            == fr_protocol::cluster_bus::ClusterBusMessageKind::FailoverAuthAck
                            && message.sender == new_identity
                )
            }));
        }
    }

    #[test]
    fn failover_vote_is_durable_before_ack_and_cannot_be_repeated_after_restart() {
        let directory = directory("vote_restart");
        let path = directory.join("nodes.conf");
        std::fs::write(&path, voting_fixture()).unwrap();
        let mut first = runtime(&directory);
        assert_eq!(first.server.store.cluster_current_epoch, 23);
        first.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 23), 1000);
        assert_eq!(
            ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .last_vote_epoch,
            8,
        );
        assert_eq!(
            vote_count(&first.cluster_bus_drain_and_apply_actions(1000)),
            1
        );
        let saved = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.current_epoch, 23);
        assert_eq!(saved.last_vote_epoch, 23);
        drop(first);

        let mut second = runtime(&directory);
        second.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 23), 10000);
        assert_eq!(
            vote_count(&second.cluster_bus_drain_and_apply_actions(10000)),
            0
        );
        second.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 24), 20000);
        assert_eq!(
            vote_count(&second.cluster_bus_drain_and_apply_actions(20000)),
            1
        );

        // Even a rejected request advances the durable term. A restart must
        // not subsequently grant an older request that was reordered in flight.
        let mut stale_claim = vote_request(CANDIDATE_A, 30);
        stale_claim.config_epoch = 1;
        second.cluster_bus_on_message("127.0.0.3", stale_claim, 30000);
        assert_eq!(
            vote_count(&second.cluster_bus_drain_and_apply_actions(30000)),
            0
        );
        let saved = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.current_epoch, 30);
        assert_eq!(saved.last_vote_epoch, 24);
        drop(second);

        let mut third = runtime(&directory);
        third.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 29), 40000);
        assert_eq!(
            vote_count(&third.cluster_bus_drain_and_apply_actions(40000)),
            0
        );
        third.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 31), 50000);
        assert_eq!(
            vote_count(&third.cluster_bus_drain_and_apply_actions(50000)),
            1
        );
        assert_eq!(
            ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .last_vote_epoch,
            31,
        );
    }

    #[test]
    fn failed_vote_publication_suppresses_ack_but_allows_gossip_and_later_recovery() {
        let directory = directory("vote_save_failure");
        let path = directory.join("nodes.conf");
        let saved_path = directory.join("saved.conf");
        std::fs::write(&path, voting_fixture()).unwrap();
        let mut first = runtime(&directory);
        let before = std::fs::read(&path).unwrap();
        std::fs::rename(&path, &saved_path).unwrap();
        std::fs::create_dir(&path).unwrap();

        first.cluster_bus_tick(1000);
        first.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 24), 1001);
        let actions = first.cluster_bus_drain_and_apply_actions(1001);
        assert_eq!(vote_count(&actions), 0);
        assert!(actions.iter().any(|action| {
            matches!(
                action,
                fr_store::ClusterBusAction::Send { message, .. }
                    if message.kind == fr_protocol::cluster_bus::ClusterBusMessageKind::Ping
            )
        }));
        assert_eq!(first.server.cluster_last_vote_epoch, 24);
        assert_eq!(first.server.store.cluster_bus.last_vote_epoch, 24);
        assert_eq!(std::fs::read(&saved_path).unwrap(), before);

        std::fs::rename(&path, directory.join("blocked-publication-target")).unwrap();
        std::fs::rename(&saved_path, &path).unwrap();
        first.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 24), 2000);
        assert_eq!(
            vote_count(&first.cluster_bus_drain_and_apply_actions(2000)),
            0
        );
        first.cluster_bus_on_message("127.0.0.4", vote_request(CANDIDATE_B, 25), 100000);
        assert_eq!(
            vote_count(&first.cluster_bus_drain_and_apply_actions(100000)),
            1
        );
        let saved = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.current_epoch, 25);
        assert_eq!(saved.last_vote_epoch, 25);
        drop(first);

        let mut restarted = runtime(&directory);
        restarted.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 25), 200000);
        assert_eq!(
            vote_count(&restarted.cluster_bus_drain_and_apply_actions(200000)),
            0
        );
    }

    #[test]
    fn unbound_runtime_cannot_release_a_vote_even_without_a_save_action() {
        let state = ClusterConfig::parse(&voting_fixture()).unwrap();
        let mut runtime = Runtime::new(RuntimePolicy::default());
        runtime.set_cluster_enabled(true);
        state.apply(&mut runtime.server.store);
        runtime.server.cluster_last_vote_epoch = state.last_vote_epoch;
        runtime.server.store.cluster_bus.last_vote_epoch = state.last_vote_epoch;
        runtime.cluster_bus_on_message("127.0.0.3", vote_request(CANDIDATE_A, 23), 1000);
        // A transport boundary must enforce durability independently of the
        // producer's bookkeeping, including in embedded/unconfigured runtimes.
        runtime
            .server
            .store
            .cluster_bus
            .pending_actions
            .retain(|action| !matches!(action, fr_store::ClusterBusAction::SaveConfig));
        assert_eq!(
            vote_count(&runtime.cluster_bus_drain_and_apply_actions(1000)),
            0
        );
        assert_eq!(runtime.server.cluster_last_vote_epoch, 23);
        assert!(runtime.server.cluster_config.is_none());
    }

    #[test]
    fn cluster_config_roundtrips_identity_epochs_and_noncontiguous_slots() {
        let state = ClusterConfig::parse(&fixture("0-2 42 16000-16383")).unwrap();
        let encoded = state.encode(6380, 16380);
        assert!(encoded.contains(":6380@16380,,shard-id="));
        assert!(encoded.contains("connected 0-2 42 16000-16383\n"));
        assert_eq!(ClusterConfig::parse(&encoded).unwrap(), state);
        assert_eq!(state.last_vote_epoch, 8);
    }

    #[test]
    fn cluster_config_roundtrips_primary_topology_and_endpoint_metadata() {
        let local = fixture("0-8191")
            .replace(
                "127.0.0.1:6379@16379,,",
                "192.0.2.10:6379@16379,local.example,",
            )
            .replace(" myself,master", ",nodename=local myself,master");
        let other_id = "dddddddddddddddddddddddddddddddddddddddd";
        let other = peer_fixture("12288-16383")
            .replace(PEER, other_id)
            .replace(PEER_SHARD, "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
            .replace("2001:db8::2:6380@16380", "192.0.2.12:6381@16381")
            .replace("tcp-port=6380", "tcp-port=6381")
            .replace(" 23 connected", " 31 disconnected");
        let state =
            ClusterConfig::parse(&format!("{other}{local}{}", peer_fixture("8192-12287"))).unwrap();
        assert_eq!(state.current_epoch, 31);
        assert_eq!(state.last_vote_epoch, 8);
        assert_eq!(state.ip, "192.0.2.10");
        assert_eq!(state.hostname.as_deref(), Some("local.example"));
        assert_eq!(state.auxiliary["nodename"], "local");
        assert_eq!(state.peers.len(), 2);
        let peer = &state.peers[PEER];
        assert_eq!(peer.ip, "2001:db8::2");
        assert_eq!(peer.hostname.as_deref(), Some("peer.example"));
        assert_eq!(peer.port, 6380);
        assert_eq!(peer.bus_port, 16380);
        assert_eq!(peer.shard_id, PEER_SHARD);
        assert_eq!(peer.auxiliary["tcp-port"], "6380");
        assert_eq!(peer.auxiliary["tls-port"], "0");
        assert_eq!(peer.auxiliary["nodename"], "remote");

        let encoded = state.encode(7300, 17300);
        assert!(encoded.contains("192.0.2.10:7300@17300,local.example,"));
        assert!(encoded.find(PEER).unwrap() < encoded.find(other_id).unwrap());
        assert_eq!(ClusterConfig::parse(&encoded).unwrap(), state);
        let mut store = fr_store::Store::new();
        state.apply(&mut store);
        assert_eq!(store.cluster_assigned_slot_count(), 16384);
        assert_eq!(store.cluster_primary_count(), 3);
        assert!(!store.cluster_is_down());
        assert_eq!(store.cluster_slot_owner(8192), Some(PEER));
        assert_eq!(store.cluster_slot_owner(16383), Some(other_id));
        assert_eq!(ClusterConfig::from_store(&store, 8), state);
    }

    #[test]
    fn cluster_config_roundtrips_local_replica_and_shared_shard_topology() {
        let sibling = "dddddddddddddddddddddddddddddddddddddddd";
        let local = fixture("")
            .replace(SHARD, PEER_SHARD)
            .replace("myself,master -", &format!("myself,slave {PEER}"));
        let sibling_record = format!(
            "{sibling} 192.0.2.3:6381@16381,,shard-id={PEER_SHARD} slave {PEER} 0 0 23 disconnected\n"
        );
        // Both replicas precede their primary, as a real nodes.conf may do.
        let state = ClusterConfig::parse(&format!(
            "{sibling_record}{local}{}",
            peer_fixture("0-16383")
        ))
        .unwrap();
        assert_eq!(state.replica_of.as_deref(), Some(PEER));
        assert_eq!(state.shard_id, PEER_SHARD);
        assert!(state.slots.is_empty());
        assert_eq!(state.peers[sibling].replica_of.as_deref(), Some(PEER));
        assert!(state.peers[PEER].replica_of.is_none());
        let encoded = state.encode(6379, 16379);
        assert!(encoded.contains(&format!("myself,slave {PEER} 0 0 7 connected\n")));
        assert!(encoded.contains(&format!("slave {PEER} 0 0 23 connected\n")));
        assert_eq!(ClusterConfig::parse(&encoded).unwrap(), state);

        let mut store = fr_store::Store::new();
        state.apply(&mut store);
        assert_eq!(store.cluster_replica_of.as_deref(), Some(PEER));
        assert_eq!(store.cluster_replica_primary().unwrap().node_id, PEER);
        assert_eq!(store.cluster_slot_owner(42), Some(PEER));
        assert_eq!(store.cluster_primary_count(), 1);
        assert_eq!(store.cluster_assigned_slot_count(), 16384);
        assert!(!store.cluster_is_down());
        assert_eq!(ClusterConfig::from_store(&store, 8), state);

        // Discovery frontiers are live observations, never evidence that a
        // replica is ready after loading a saved configuration.
        store.cluster_replication_offset = 123;
        store
            .cluster_peers
            .get_mut(sibling)
            .unwrap()
            .replication_offset = 123;
        assert_eq!(ClusterConfig::from_store(&store, 8), state);
    }

    #[test]
    fn cluster_config_accepts_replicas_of_the_local_primary() {
        let replica = peer_fixture("")
            .replace(PEER_SHARD, SHARD)
            .replace(" master -", &format!(" slave {NODE}"));
        let state = ClusterConfig::parse(&format!("{replica}{}", fixture("0-16383"))).unwrap();
        assert!(state.replica_of.is_none());
        assert_eq!(state.peers[PEER].replica_of.as_deref(), Some(NODE));
        assert_eq!(state.peers[PEER].shard_id, SHARD);
        assert!(state.peers[PEER].slots.is_empty());
        assert_eq!(
            ClusterConfig::parse(&state.encode(6379, 16379)).unwrap(),
            state
        );
    }

    #[test]
    fn cluster_config_legacy_replicas_inherit_one_durable_primary_shard_id() {
        for explicit_replica_shard in [false, true] {
            let shard_field = if explicit_replica_shard {
                format!(",,shard-id={PEER_SHARD}")
            } else {
                String::new()
            };
            let input = format!(
                "{NODE} :6379{shard_field} myself,slave {PEER} 0 0 7 connected\n\
                 {PEER} 127.0.0.1:6380 master - 0 0 23 connected 0-16383\n\
                 vars currentEpoch 23 lastVoteEpoch 0\n"
            );
            let state = ClusterConfig::parse(&input).unwrap();
            assert_eq!(state.shard_id.len(), 40);
            assert_eq!(state.shard_id, state.peers[PEER].shard_id);
            if explicit_replica_shard {
                assert_eq!(state.shard_id, PEER_SHARD);
            }
            assert_eq!(
                ClusterConfig::parse(&state.encode(6379, 16379)).unwrap(),
                state
            );
        }
    }

    #[test]
    fn cluster_config_rejects_ambiguous_replica_roles_and_upstream_graphs() {
        let local = fixture("")
            .replace(SHARD, PEER_SHARD)
            .replace("myself,master -", &format!("myself,slave {PEER}"));
        let primary = peer_fixture("0-16383");
        let unknown = "dddddddddddddddddddddddddddddddddddddddd";
        for input in [
            format!(
                "{}{}",
                local.replace(&format!("slave {PEER}"), &format!("slave {NODE}")),
                primary
            ),
            format!(
                "{}{}",
                local.replace(&format!("slave {PEER}"), &format!("slave {unknown}")),
                primary
            ),
            format!(
                "{local}{}",
                primary.replace(" master -", &format!(" master {NODE}"))
            ),
            format!(
                "{}{}",
                local.replace("myself,slave", "myself,master,slave"),
                primary
            ),
            format!("{}{}", local.replace(PEER_SHARD, SHARD), primary),
            format!(
                "{}{}",
                local.replace("connected \n", "connected 42\n"),
                primary
            ),
            format!(
                "{}{}",
                local.replace("connected \n", &format!("connected [42-<-{PEER}]\n")),
                primary
            ),
            format!(
                "{}{}",
                local.replace("connected \n", &format!("connected [42->-{PEER}]\n")),
                primary
            ),
            local.clone(),
        ] {
            assert!(ClusterConfig::parse(&input).is_err(), "accepted {input:?}");
        }

        let cycle = format!(
            "{local}{}",
            peer_fixture("").replace(" master -", &format!(" slave {NODE}"))
        );
        assert_eq!(
            ClusterConfig::parse(&cycle).unwrap_err().to_string(),
            "cluster replica upstream must be a primary"
        );
        // A chain remains invalid even when it eventually reaches a primary.
        let intermediate = format!(
            "{unknown} 192.0.2.3:6381@16381,,shard-id={PEER_SHARD} slave {PEER} 0 0 23 connected\n"
        );
        let chain = format!(
            "{}{}{}",
            local.replace(&format!("slave {PEER}"), &format!("slave {unknown}")),
            intermediate,
            primary
        );
        assert_eq!(
            ClusterConfig::parse(&chain).unwrap_err().to_string(),
            "cluster replica upstream must be a primary"
        );
    }

    #[test]
    fn cluster_config_rejects_handoffs_to_replica_nodes() {
        let replica = "dddddddddddddddddddddddddddddddddddddddd";
        let replica_record = format!(
            "{replica} 192.0.2.3:6381@16381,,shard-id={PEER_SHARD} slave {PEER} 0 0 23 connected\n"
        );
        for marker in [format!("[42->-{replica}]"), format!("[8192-<-{replica}]")] {
            let input = format!(
                "{}{}{replica_record}",
                fixture(&format!("0-8191 {marker}")),
                peer_fixture("8192-16383")
            );
            assert_eq!(
                ClusterConfig::parse(&input).unwrap_err().to_string(),
                "cluster slot handoff must reference a primary"
            );
        }
    }

    #[test]
    fn cluster_config_roundtrips_local_slot_handoffs_without_losing_either_direction() {
        let local = fixture(&format!(
            "0-41 43-8191 [8192-<-{PEER}] [42-<-{PEER}] [43->-{NODE}] [42->-{}]",
            PEER.to_ascii_uppercase()
        ));
        let state =
            ClusterConfig::parse(&format!("{local}{}", peer_fixture("8192-16383"))).unwrap();
        assert_eq!(state.migrating_slots_to[&42], PEER);
        assert_eq!(state.importing_slots_from[&42], PEER);
        assert_eq!(state.migrating_slots_to[&43], NODE);
        assert_eq!(state.importing_slots_from[&8192], PEER);
        assert!(!state.slots.contains(&42));
        let encoded = state.encode(6379, 16379);
        assert!(encoded.contains(&format!(
            " [42->-{PEER}] [42-<-{PEER}] [43->-{NODE}] [8192-<-{PEER}]\n"
        )));
        assert_eq!(ClusterConfig::parse(&encoded).unwrap(), state);
        assert!(!encoded.lines().nth(1).unwrap().contains('['));

        let mut store = fr_store::Store::new();
        state.apply(&mut store);
        assert_eq!(store.cluster_migrating_slots_to, state.migrating_slots_to);
        assert_eq!(
            store.cluster_importing_slots_from,
            state.importing_slots_from
        );
        assert_eq!(
            ClusterConfig::from_store(&store, state.last_vote_epoch),
            state
        );
    }

    #[test]
    fn cluster_config_rejects_malformed_or_unknown_slot_handoffs() {
        let unknown = "dddddddddddddddddddddddddddddddddddddddd";
        for markers in [
            format!("[42->-{PEER}] [42->-{PEER}]"),
            format!("[42-<-{PEER}] [42-<-{PEER}]"),
            format!("[16384->-{PEER}]"),
            format!("[-1-<-{PEER}]"),
            format!("[42->-{unknown}]"),
            "[42->-short]".to_string(),
            "[42-<-]".to_string(),
            format!("[42->{PEER}]"),
            format!("[42-{PEER}]"),
            format!("[42->-{PEER}"),
            format!("[42-<-{PEER}]suffix"),
        ] {
            let input = format!(
                "{}{}",
                fixture(&format!("0-8191 {markers}")),
                peer_fixture("8192-16383")
            );
            assert!(
                ClusterConfig::parse(&input).is_err(),
                "accepted {markers:?}"
            );
        }
        let remote_marker = format!(
            "{}{}",
            fixture("0-8191"),
            peer_fixture(&format!("8192-16383 [8192->-{NODE}]"))
        );
        assert!(ClusterConfig::parse(&remote_marker).is_err());
    }

    #[test]
    fn slot_handoff_commands_persist_both_directions_and_stable_clears_them() {
        let directory = directory("handoff_restart");
        let path = directory.join("nodes.conf");
        std::fs::write(
            &path,
            format!("{}{}", fixture("0-8191"), peer_fixture("8192-16383")),
        )
        .unwrap();
        let mut first = runtime(&directory);
        let ok = RespFrame::SimpleString("OK".to_string());
        assert_eq!(
            command(
                &mut first,
                &[b"CLUSTER", b"SETSLOT", b"42", b"MIGRATING", PEER.as_bytes()]
            ),
            ok
        );
        assert_eq!(command(&mut first, &[b"CLUSTER", b"DELSLOTS", b"42"]), ok);
        assert_eq!(
            command(
                &mut first,
                &[b"CLUSTER", b"SETSLOT", b"42", b"IMPORTING", PEER.as_bytes()]
            ),
            ok
        );
        assert_eq!(
            command(
                &mut first,
                &[
                    b"CLUSTER",
                    b"SETSLOT",
                    b"8192",
                    b"IMPORTING",
                    PEER.as_bytes()
                ]
            ),
            ok
        );
        let persisted = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(persisted.migrating_slots_to[&42], PEER);
        assert_eq!(persisted.importing_slots_from[&42], PEER);
        assert_eq!(persisted.importing_slots_from[&8192], PEER);
        drop(first);

        let mut second = runtime(&directory);
        assert_eq!(
            second.server.store.cluster_migrating_slots_to,
            persisted.migrating_slots_to
        );
        assert_eq!(
            second.server.store.cluster_importing_slots_from,
            persisted.importing_slots_from
        );
        assert_eq!(
            command(&mut second, &[b"CLUSTER", b"SETSLOT", b"42", b"STABLE"]),
            ok
        );
        drop(second);
        let third = runtime(&directory);
        assert!(third.server.store.cluster_migrating_slots_to.is_empty());
        assert!(
            !third
                .server
                .store
                .cluster_importing_slots_from
                .contains_key(&42)
        );
        assert_eq!(third.server.store.cluster_importing_slots_from[&8192], PEER);
    }

    #[test]
    fn cluster_config_port_override_updates_existing_local_tcp_metadata() {
        let local = fixture("0-8191").replace(
            &format!("shard-id={SHARD}"),
            &format!("shard-id={SHARD},tcp-port=6379,tls-port=0"),
        );
        let state =
            ClusterConfig::parse(&format!("{local}{}", peer_fixture("8192-16383"))).unwrap();
        let rewritten = ClusterConfig::parse(&state.encode(7300, 17300)).unwrap();
        assert_eq!(rewritten.auxiliary["tcp-port"], "7300");
        assert_eq!(rewritten.auxiliary["tls-port"], "0");
        assert_eq!(rewritten.peers, state.peers);
        assert_eq!(rewritten.slots, state.slots);
    }

    #[test]
    fn cluster_config_rejects_ambiguous_or_unroutable_peer_topology() {
        let local = fixture("0-8191");
        let peer = peer_fixture("8192-16383");
        for invalid_peer in [
            peer_fixture("8191-16383"),
            peer.replace(PEER, &NODE.to_ascii_uppercase()),
            peer.replace(PEER_SHARD, &SHARD.to_ascii_uppercase()),
            peer.replace(" master -", " myself,master -"),
            peer.replace(" master -", " slave -"),
            peer.replace(" master -", " master,fail -"),
            peer.replace("2001:db8::2:6380", "invalid-ip:6380"),
            peer.replace("2001:db8::2:6380", ":6380"),
            peer.replace("2001:db8::2:6380", "0.0.0.0:6380"),
            peer.replace("2001:db8::2:6380", "2001:db8::2:0"),
            peer.replace("@16380", "@65536"),
            peer.replace("tcp-port=6380", "tcp-port=6381"),
            peer.replace("tcp-port=6380", "tcp-port=6380,tcp-port=6380"),
            peer.replace("nodename=remote", "unsupported=value"),
            peer.replace("8192-16383", "[8192->-unknown]"),
        ] {
            let text = format!("{local}{invalid_peer}");
            assert!(ClusterConfig::parse(&text).is_err(), "accepted {text:?}");
        }
        assert!(ClusterConfig::parse(&peer).is_err(), "missing local node");
    }

    #[test]
    fn cluster_config_rejects_corrupt_or_unsupported_topology() {
        for text in [
            fixture("0-2 2"),
            fixture("16384"),
            fixture("4-2"),
            fixture(&format!("[0->-{SHARD}]")),
            fixture("0").replace("myself,master", "myself,slave"),
            fixture("0").replace(NODE, "short"),
            fixture("0").replace("currentEpoch 9", "currentEpoch -1"),
            fixture("0").replace("currentEpoch 9", "currentEpoch 18446744073709551616"),
            fixture("0").replace("lastVoteEpoch 8", "lastVoteEpoch 10"),
            format!("{}{}", fixture("0"), fixture("1")),
            format!("{}vars currentEpoch 10\n", fixture("0")),
            "vars currentEpoch 1 lastVoteEpoch 0\n".to_string(),
        ] {
            assert!(ClusterConfig::parse(&text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn cluster_config_accepts_old_format_and_raises_current_epoch() {
        let state = ClusterConfig::parse(&format!("{NODE} :6379 myself,master - 0 0 7 connected 0-16383\nvars currentEpoch 3 lastVoteEpoch 2\n")).unwrap();
        assert_eq!(state.current_epoch, 7);
        assert_eq!(state.shard_id.len(), 40);
        assert_eq!(state.slots.len(), 16_384);
        assert_eq!(
            ClusterConfig::parse(&state.encode(6379, 16379)).unwrap(),
            state
        );
    }

    #[test]
    fn cluster_config_lock_survives_atomic_publication_and_releases_on_drop() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fr_cluster_config_{}_{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nodes.conf");
        let (mut file, initial) = ClusterConfigFile::open(&path).unwrap();
        assert!(initial.is_none());
        let expected =
            ClusterConfig::parse(&format!("{}{}", fixture("1-3 9"), peer_fixture("10-20")))
                .unwrap();
        file.publish(expected.encode(6379, 16379).as_bytes())
            .unwrap();
        assert_eq!(
            ClusterConfigFile::open(&path).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        file.publish(expected.encode(6380, 16380).as_bytes())
            .unwrap();
        assert_eq!(
            ClusterConfigFile::open(&path).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(file);
        let (_reopened, restored) = ClusterConfigFile::open(&path).unwrap();
        assert_eq!(restored.unwrap(), expected);
    }

    #[test]
    fn cluster_mutations_and_explicit_save_survive_runtime_restart() {
        let directory = directory("restart");
        let mut first = runtime(&directory);
        let identity = command(&mut first, &[b"CLUSTER", b"MYID"]);
        let shard = command(&mut first, &[b"CLUSTER", b"MYSHARDID"]);
        assert_eq!(
            command(&mut first, &[b"CLUSTER", b"ADDSLOTSRANGE", b"0", b"16383"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            command(&mut first, &[b"CLUSTER", b"SET-CONFIG-EPOCH", b"17"]),
            RespFrame::SimpleString("OK".to_string())
        );
        // Automatic persistence must be complete without an explicit SAVECONFIG.
        drop(first);
        let mut second = runtime(&directory);
        assert_eq!(command(&mut second, &[b"CLUSTER", b"MYID"]), identity);
        assert_eq!(command(&mut second, &[b"CLUSTER", b"MYSHARDID"]), shard);
        assert_eq!(second.server.store.cluster_assigned_slots.len(), 16_384);
        assert_eq!(second.server.store.cluster_current_epoch, 17);
        assert_eq!(second.server.store.cluster_my_config_epoch, 17);
        assert_eq!(
            command(&mut second, &[b"CLUSTER", b"SAVECONFIG"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            command(&mut second, &[b"CLUSTER", b"RESET", b"HARD"]),
            RespFrame::SimpleString("OK".to_string())
        );
        let reset_identity = command(&mut second, &[b"CLUSTER", b"MYID"]);
        assert_ne!(reset_identity, identity);
        drop(second);
        let mut third = runtime(&directory);
        assert_eq!(command(&mut third, &[b"CLUSTER", b"MYID"]), reset_identity);
        assert!(third.server.store.cluster_assigned_slots.is_empty());
        assert_eq!(third.server.store.cluster_current_epoch, 0);
        assert_eq!(third.server.store.cluster_my_config_epoch, 0);
    }

    #[test]
    fn custom_config_preserves_imported_vote_epoch_and_hard_reset_clears_it() {
        let directory = directory("custom");
        let path = directory.join("local.conf");
        std::fs::write(&path, fixture("1-3 9")).unwrap();
        let mut runtime = Runtime::new(RuntimePolicy::default());
        runtime.set_server_port(6379);
        runtime.set_cluster_enabled(true);
        assert_eq!(
            runtime.execute_startup_config_directive(b"cluster-config-file", b"local.conf", 0),
            RespFrame::SimpleString("OK".to_string())
        );
        runtime.initialize_cluster_config(&directory).unwrap();
        assert_eq!(runtime.server.cluster_last_vote_epoch, 8);
        assert_eq!(
            command(&mut runtime, &[b"CLUSTER", b"DELSLOTS", b"9"]),
            RespFrame::SimpleString("OK".to_string())
        );
        let persisted = ClusterConfig::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(persisted.node_id, NODE);
        assert_eq!(persisted.shard_id, SHARD);
        assert_eq!(persisted.last_vote_epoch, 8);
        assert!(!persisted.slots.contains(&9));
        assert!(!directory.join("nodes.conf").exists());
        assert_eq!(
            command(&mut runtime, &[b"CLUSTER", b"RESET", b"HARD"]),
            RespFrame::SimpleString("OK".to_string())
        );
        let reset = ClusterConfig::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(reset.last_vote_epoch, 0);
        assert_eq!(reset.current_epoch, 0);
    }

    #[test]
    fn invalid_configuration_does_not_replace_live_identity_or_disk_contents() {
        let directory = directory("invalid");
        let path = directory.join("nodes.conf");
        let invalid = fixture("1 1");
        std::fs::write(&path, &invalid).unwrap();
        let mut runtime = Runtime::new(RuntimePolicy::default());
        runtime.set_server_port(6379);
        runtime.set_cluster_enabled(true);
        let identity = runtime.server.store.cluster_node_id.clone();
        assert!(runtime.initialize_cluster_config(&directory).is_err());
        assert_eq!(runtime.server.store.cluster_node_id, identity);
        assert_eq!(std::fs::read_to_string(path).unwrap(), invalid);
    }

    #[test]
    fn saveconfig_reports_unbound_and_publication_failures() {
        let mut unbound = Runtime::new(RuntimePolicy::default());
        unbound.set_cluster_enabled(true);
        assert!(matches!(
            command(&mut unbound, &[b"CLUSTER", b"SAVECONFIG"]),
            RespFrame::Error(_)
        ));
        let directory = directory("save_failure");
        let mut runtime = runtime(&directory);
        let path = directory.join("nodes.conf");
        let saved = directory.join("saved.conf");
        let before = std::fs::read(&path).unwrap();
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            command(&mut runtime, &[b"CLUSTER", b"SAVECONFIG"]),
            RespFrame::Error(_)
        ));
        assert!(matches!(
            command(&mut runtime, &[b"CLUSTER", b"ADDSLOTS", b"42"]),
            RespFrame::Error(_)
        ));
        assert!(runtime.server.store.cluster_assigned_slots.contains(&42));
        assert_eq!(std::fs::read(saved).unwrap(), before);
    }
}
