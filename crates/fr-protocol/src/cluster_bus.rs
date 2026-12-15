//! Redis 7.2.4 cluster-bus discovery messages.
//!
//! The fixed offsets below are the wire-layout assertions in upstream
//! `src/cluster.h` (`clusterMsg` and `clusterMsgDataGossip`). This is a binary
//! protocol, independent of RESP. PING/PONG/MEET carry gossip and Redis 7.2
//! extensions; UPDATE carries a primary's configuration epoch and slots.
//! Unknown optional extensions are skipped within their validated bounds, as
//! Redis does. This codec does not imply election, failure detection, or cluster
//! pub/sub support.
//!
//! Decode one bounded frame at a time. A partial frame consumes nothing; a
//! complete frame reports its exact length, allowing a caller to retain a
//! following frame from the same socket read. No untrusted length is used for
//! allocation before checking it against the complete frame and the hard cap.

use std::error::Error;
use std::fmt;
use std::net::IpAddr;

pub const CLUSTER_BUS_HEADER_LEN: usize = 2256;
pub const CLUSTER_BUS_GOSSIP_LEN: usize = 104;
pub const CLUSTER_SLOT_COUNT: usize = 16384;
pub const CLUSTER_SLOT_BITMAP_LEN: usize = CLUSTER_SLOT_COUNT / 8;
/// Hard cap checked before allocating or waiting for an advertised body.
pub const MAX_CLUSTER_BUS_FRAME_LEN: usize = 8 * 1024 * 1024;
const CLUSTER_BUS_FAIL_LEN: usize = 40;
const CLUSTER_BUS_PUBLISH_HDR_LEN: usize = 8;
const CLUSTER_BUS_UPDATE_LEN: usize = 8 + 40 + CLUSTER_SLOT_BITMAP_LEN;

pub const NODE_PRIMARY: u16 = 1;
pub const NODE_REPLICA: u16 = 2;
pub const NODE_PFAIL: u16 = 4;
pub const NODE_FAIL: u16 = 8;
pub const NODE_MYSELF: u16 = 16;
pub const NODE_HANDSHAKE: u16 = 32;
pub const NODE_NOADDR: u16 = 64;
pub const NODE_MEET: u16 = 128;
pub const NODE_MIGRATE_TO: u16 = 256;
pub const NODE_NOFAILOVER: u16 = 512;
const KNOWN_NODE_FLAGS: u16 = 1023;

pub const MESSAGE_PAUSED: u8 = 1;
pub const MESSAGE_FORCEACK: u8 = 2;
pub const MESSAGE_EXT_DATA: u8 = 4;
const KNOWN_MESSAGE_FLAGS: u8 = MESSAGE_PAUSED | MESSAGE_FORCEACK | MESSAGE_EXT_DATA;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClusterBusMessageKind {
    #[default]
    Ping,
    Pong,
    Meet,
    Fail,
    Publish,
    FailoverAuthRequest,
    FailoverAuthAck,
    Update,
    MfStart,
    PublishShard,
}

impl ClusterBusMessageKind {
    #[must_use]
    pub const fn is_gossip(self) -> bool {
        matches!(self, Self::Ping | Self::Pong | Self::Meet)
    }

    #[must_use]
    pub const fn is_header_only(self) -> bool {
        matches!(
            self,
            Self::FailoverAuthRequest | Self::FailoverAuthAck | Self::MfStart
        )
    }

    #[must_use]
    pub const fn is_publish(self) -> bool {
        matches!(self, Self::Publish | Self::PublishShard)
    }

    fn wire_type(self) -> u16 {
        match self {
            Self::Ping => 0,
            Self::Pong => 1,
            Self::Meet => 2,
            Self::Fail => 3,
            Self::Publish => 4,
            Self::FailoverAuthRequest => 5,
            Self::FailoverAuthAck => 6,
            Self::Update => 7,
            Self::MfStart => 8,
            Self::PublishShard => 10,
        }
    }

    fn from_wire(value: u16) -> Result<Self, ClusterBusError> {
        match value {
            0 => Ok(Self::Ping),
            1 => Ok(Self::Pong),
            2 => Ok(Self::Meet),
            3 => Ok(Self::Fail),
            4 => Ok(Self::Publish),
            5 => Ok(Self::FailoverAuthRequest),
            6 => Ok(Self::FailoverAuthAck),
            7 => Ok(Self::Update),
            8 => Ok(Self::MfStart),
            10 => Ok(Self::PublishShard),
            _ => Err(ClusterBusError::UnsupportedMessageType(value)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterBusGossip {
    pub node_id: String,
    pub ip: Option<IpAddr>,
    pub port: u16,
    pub bus_port: u16,
    pub secondary_port: u16,
    pub flags: u16,
    /// Upstream gossip timestamps are Unix seconds, unlike runtime tick times.
    pub ping_sent: u32,
    pub pong_received: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterBusForgottenNode {
    pub node_id: String,
    /// Remaining blacklist lifetime in seconds, encoded as a network-order u64.
    pub ttl: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClusterBusExtensions {
    pub hostname: Option<String>,
    pub human_nodename: Option<String>,
    pub shard_id: Option<String>,
    pub forgotten_nodes: Vec<ClusterBusForgottenNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterBusUpdate {
    pub config_epoch: u64,
    pub node_id: String,
    pub slots: [u8; CLUSTER_SLOT_BITMAP_LEN],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterBusPublish {
    pub channel: Vec<u8>,
    pub message: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterBusMessage {
    pub kind: ClusterBusMessageKind,
    pub sender: String,
    pub replica_of: Option<String>,
    /// None requests peer-address autodetection, as an empty Redis `myip` does.
    pub ip: Option<IpAddr>,
    pub port: u16,
    pub bus_port: u16,
    pub secondary_port: u16,
    pub current_epoch: u64,
    pub config_epoch: u64,
    pub replication_offset: u64,
    /// A replica advertises its primary's bitmap, never ownership of its own.
    pub slots: [u8; CLUSTER_SLOT_BITMAP_LEN],
    pub flags: u16,
    pub cluster_down: bool,
    /// Wire flags. Encoding derives EXT_DATA from `extensions` automatically.
    pub message_flags: [u8; 3],
    pub gossip: Vec<ClusterBusGossip>,
    pub extensions: ClusterBusExtensions,
    /// Present only for UPDATE; gossip and extensions must then be empty.
    pub update: Option<ClusterBusUpdate>,
    /// Present only for FAIL (40-byte target node ID).
    pub fail_node_id: Option<String>,
    /// Present only for PUBLISH and PUBLISHSHARD.
    pub publish: Option<ClusterBusPublish>,
}

impl Default for ClusterBusMessage {
    fn default() -> Self {
        Self {
            kind: ClusterBusMessageKind::Ping,
            sender: String::new(),
            replica_of: None,
            ip: None,
            port: 0,
            bus_port: 0,
            secondary_port: 0,
            current_epoch: 0,
            config_epoch: 0,
            replication_offset: 0,
            slots: [0; CLUSTER_SLOT_BITMAP_LEN],
            flags: NODE_PRIMARY,
            cluster_down: false,
            message_flags: [0; 3],
            gossip: Vec::new(),
            extensions: ClusterBusExtensions::default(),
            update: None,
            fail_node_id: None,
            publish: None,
        }
    }
}

impl ClusterBusMessage {
    #[must_use]
    pub fn new(kind: ClusterBusMessageKind, sender: String) -> Self {
        Self {
            kind,
            sender,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn owns_slot(&self, slot: u16) -> bool {
        let slot = usize::from(slot);
        slot < CLUSTER_SLOT_COUNT && self.slots[slot / 8] & (1 << (slot % 8)) != 0
    }

    pub fn set_slot(&mut self, slot: u16, assigned: bool) -> Result<(), ClusterBusError> {
        let slot = usize::from(slot);
        if slot >= CLUSTER_SLOT_COUNT {
            return Err(ClusterBusError::InvalidSlot);
        }
        if assigned {
            self.slots[slot / 8] |= 1 << (slot % 8);
        } else {
            self.slots[slot / 8] &= !(1 << (slot % 8));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterBusError {
    InvalidSignature,
    InvalidLength,
    FrameTooLarge,
    UnsupportedVersion(u16),
    UnsupportedMessageType(u16),
    InvalidNodeId,
    InvalidIpAddress,
    InvalidFlags,
    InvalidRole,
    InvalidState,
    InvalidExtension,
    UnsupportedExtension(u16),
    InvalidSlot,
    InvalidPayload,
}

impl fmt::Display for ClusterBusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => f.write_str("invalid cluster-bus signature"),
            Self::InvalidLength => f.write_str("inconsistent cluster-bus frame length"),
            Self::FrameTooLarge => f.write_str("cluster-bus frame exceeds the size limit"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported cluster-bus version {version}")
            }
            Self::UnsupportedMessageType(kind) => {
                write!(f, "unsupported cluster-bus message type {kind}")
            }
            Self::InvalidNodeId => f.write_str("invalid cluster-bus node or shard ID"),
            Self::InvalidIpAddress => f.write_str("invalid cluster-bus IP address"),
            Self::InvalidFlags => f.write_str("unknown cluster-bus flags"),
            Self::InvalidRole => f.write_str("inconsistent cluster-bus node role"),
            Self::InvalidState => f.write_str("invalid cluster-bus cluster state"),
            Self::InvalidExtension => f.write_str("invalid cluster-bus extension"),
            Self::UnsupportedExtension(kind) => {
                write!(f, "unsupported cluster-bus extension type {kind}")
            }
            Self::InvalidSlot => f.write_str("cluster slot must be in 0..16383"),
            Self::InvalidPayload => f.write_str("inconsistent cluster-bus message payload"),
        }
    }
}

impl Error for ClusterBusError {}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn validate_id(bytes: &[u8]) -> Result<(), ClusterBusError> {
    // Redis's verifyClusterNodeId accepts lowercase ASCII a-z and 0-9, not
    // merely hexadecimal, even though generated identifiers are hexadecimal.
    if bytes.len() != 40
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    {
        return Err(ClusterBusError::InvalidNodeId);
    }
    Ok(())
}

fn read_id(bytes: &[u8]) -> Result<String, ClusterBusError> {
    validate_id(bytes)?;
    // Validated ASCII above; avoid a lossy conversion of an identity field.
    String::from_utf8(bytes.to_vec()).map_err(|_| ClusterBusError::InvalidNodeId)
}

fn read_ip(bytes: &[u8]) -> Result<Option<IpAddr>, ClusterBusError> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(ClusterBusError::InvalidIpAddress)?;
    if end == 0 {
        return Ok(None);
    }
    let address =
        std::str::from_utf8(&bytes[..end]).map_err(|_| ClusterBusError::InvalidIpAddress)?;
    address
        .parse()
        .map(Some)
        .map_err(|_| ClusterBusError::InvalidIpAddress)
}

fn validate_flags(flags: u16, message_flags: [u8; 3]) -> Result<(), ClusterBusError> {
    if flags & !KNOWN_NODE_FLAGS != 0
        || message_flags[0] & !KNOWN_MESSAGE_FLAGS != 0
        || message_flags[1] != 0
        || message_flags[2] != 0
    {
        return Err(ClusterBusError::InvalidFlags);
    }
    Ok(())
}

fn validate_role(message: &ClusterBusMessage) -> Result<(), ClusterBusError> {
    let role = message.flags & (NODE_PRIMARY | NODE_REPLICA);
    if (role == NODE_PRIMARY && message.replica_of.is_none())
        || (role == NODE_REPLICA
            && message
                .replica_of
                .as_ref()
                .is_some_and(|primary| primary != &message.sender))
    {
        Ok(())
    } else {
        Err(ClusterBusError::InvalidRole)
    }
}

fn read_extension_text(bytes: &[u8]) -> Result<String, ClusterBusError> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(ClusterBusError::InvalidExtension)?;
    let text = std::str::from_utf8(&bytes[..end]).map_err(|_| ClusterBusError::InvalidExtension)?;
    Ok(text.to_owned())
}

/// Parse one PING/PONG/MEET/UPDATE frame without consuming an incomplete frame or any
/// bytes belonging to the next frame. Errors require the transport to discard
/// the connection; attempting to resynchronize on an interior signature would
/// permit malformed-frame smuggling.
pub fn parse_cluster_bus_frame(
    bytes: &[u8],
) -> Result<Option<(ClusterBusMessage, usize)>, ClusterBusError> {
    let signature_bytes = bytes.len().min(4);
    if bytes[..signature_bytes] != b"RCmb"[..signature_bytes] {
        return Err(ClusterBusError::InvalidSignature);
    }
    if bytes.len() < 8 {
        return Ok(None);
    }
    let frame_len = u32_at(bytes, 4) as usize;
    if frame_len < CLUSTER_BUS_HEADER_LEN {
        return Err(ClusterBusError::InvalidLength);
    }
    if frame_len > MAX_CLUSTER_BUS_FRAME_LEN {
        return Err(ClusterBusError::FrameTooLarge);
    }
    if bytes.len() < 10 {
        return Ok(None);
    }
    let version = u16_at(bytes, 8);
    if version != 1 {
        return Err(ClusterBusError::UnsupportedVersion(version));
    }
    if bytes.len() < 16 {
        return Ok(None);
    }
    let kind = ClusterBusMessageKind::from_wire(u16_at(bytes, 12))?;
    let count = usize::from(u16_at(bytes, 14));
    let gossip_end = CLUSTER_BUS_HEADER_LEN + count * CLUSTER_BUS_GOSSIP_LEN;
    match kind {
        ClusterBusMessageKind::Update => {
            if count != 0 || frame_len != CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_UPDATE_LEN {
                return Err(ClusterBusError::InvalidLength);
            }
        }
        ClusterBusMessageKind::Fail => {
            if count != 0 || frame_len != CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_FAIL_LEN {
                return Err(ClusterBusError::InvalidLength);
            }
        }
        ClusterBusMessageKind::FailoverAuthRequest
        | ClusterBusMessageKind::FailoverAuthAck
        | ClusterBusMessageKind::MfStart => {
            if count != 0 || frame_len != CLUSTER_BUS_HEADER_LEN {
                return Err(ClusterBusError::InvalidLength);
            }
        }
        ClusterBusMessageKind::Publish | ClusterBusMessageKind::PublishShard => {
            if count != 0 || frame_len < CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_PUBLISH_HDR_LEN {
                return Err(ClusterBusError::InvalidLength);
            }
        }
        ClusterBusMessageKind::Ping | ClusterBusMessageKind::Pong | ClusterBusMessageKind::Meet => {
            if gossip_end > frame_len {
                return Err(ClusterBusError::InvalidLength);
            }
        }
    }
    if bytes.len() < CLUSTER_BUS_HEADER_LEN {
        return Ok(None);
    }
    let extension_count = usize::from(u16_at(bytes, 2214));
    let flags = u16_at(bytes, 2250);
    let message_flags = [bytes[2253], bytes[2254], bytes[2255]];
    validate_flags(flags, message_flags)?;
    if (message_flags[0] & MESSAGE_EXT_DATA != 0) != (extension_count > 0) {
        return Err(ClusterBusError::InvalidExtension);
    }
    if !kind.is_gossip() {
        if extension_count != 0 || message_flags[0] & MESSAGE_EXT_DATA != 0 {
            return Err(ClusterBusError::InvalidExtension);
        }
    } else if gossip_end + extension_count * 8 > frame_len
        || (extension_count == 0 && gossip_end != frame_len)
    {
        return Err(ClusterBusError::InvalidLength);
    }
    if bytes[2252] > 1 {
        return Err(ClusterBusError::InvalidState);
    }
    if bytes.len() < frame_len {
        return Ok(None);
    }
    // Variable fields may use only this declared frame, never a pipelined suffix.
    let frame = &bytes[..frame_len];
    let sender = read_id(&frame[40..80])?;
    let replica_of = if frame[2128..2168].iter().all(|byte| *byte == 0) {
        None
    } else {
        Some(read_id(&frame[2128..2168])?)
    };
    let mut message = ClusterBusMessage {
        kind,
        sender,
        replica_of,
        ip: read_ip(&frame[2168..2214])?,
        port: u16_at(frame, 10),
        bus_port: u16_at(frame, 2248),
        secondary_port: u16_at(frame, 2246),
        current_epoch: u64_at(frame, 16),
        config_epoch: u64_at(frame, 24),
        replication_offset: u64_at(frame, 32),
        flags,
        cluster_down: frame[2252] == 1,
        message_flags,
        ..ClusterBusMessage::default()
    };
    validate_role(&message)?;
    message.slots.copy_from_slice(&frame[80..2128]);
    if kind == ClusterBusMessageKind::Update {
        let mut slots = [0; CLUSTER_SLOT_BITMAP_LEN];
        slots.copy_from_slice(&frame[CLUSTER_BUS_HEADER_LEN + 48..]);
        message.update = Some(ClusterBusUpdate {
            config_epoch: u64_at(frame, CLUSTER_BUS_HEADER_LEN),
            node_id: read_id(&frame[CLUSTER_BUS_HEADER_LEN + 8..CLUSTER_BUS_HEADER_LEN + 48])?,
            slots,
        });
        return Ok(Some((message, frame_len)));
    }
    if kind == ClusterBusMessageKind::Fail {
        message.fail_node_id = Some(read_id(
            &frame[CLUSTER_BUS_HEADER_LEN..CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_FAIL_LEN],
        )?);
        return Ok(Some((message, frame_len)));
    }
    if kind.is_header_only() {
        return Ok(Some((message, frame_len)));
    }
    if kind.is_publish() {
        let channel_len = u32_at(frame, CLUSTER_BUS_HEADER_LEN) as usize;
        let message_len = u32_at(frame, CLUSTER_BUS_HEADER_LEN + 4) as usize;
        let expected_len = CLUSTER_BUS_HEADER_LEN
            .checked_add(CLUSTER_BUS_PUBLISH_HDR_LEN)
            .and_then(|n| n.checked_add(channel_len))
            .and_then(|n| n.checked_add(message_len))
            .ok_or(ClusterBusError::InvalidLength)?;
        if expected_len != frame_len {
            return Err(ClusterBusError::InvalidLength);
        }
        let ch_start = CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_PUBLISH_HDR_LEN;
        let msg_start = ch_start + channel_len;
        message.publish = Some(ClusterBusPublish {
            channel: frame[ch_start..msg_start].to_vec(),
            message: frame[msg_start..frame_len].to_vec(),
        });
        return Ok(Some((message, frame_len)));
    }
    for record in frame[CLUSTER_BUS_HEADER_LEN..gossip_end]
        .as_chunks::<CLUSTER_BUS_GOSSIP_LEN>()
        .0
    {
        let flags = u16_at(record, 98);
        validate_flags(flags, [0; 3])?;
        message.gossip.push(ClusterBusGossip {
            node_id: read_id(&record[..40])?,
            ip: read_ip(&record[48..94])?,
            port: u16_at(record, 94),
            bus_port: u16_at(record, 96),
            secondary_port: u16_at(record, 100),
            flags,
            ping_sent: u32_at(record, 40),
            pong_received: u32_at(record, 44),
        });
    }
    let mut cursor = gossip_end;
    for _ in 0..extension_count {
        if frame_len - cursor < 8 {
            return Err(ClusterBusError::InvalidExtension);
        }
        let length = u32_at(frame, cursor) as usize;
        if length < 8 || !length.is_multiple_of(8) || length > frame_len - cursor {
            return Err(ClusterBusError::InvalidExtension);
        }
        let kind = u16_at(frame, cursor + 4);
        let data = &frame[cursor + 8..cursor + length];
        match kind {
            0 => {
                let hostname = read_extension_text(data)?;
                if message.extensions.hostname.replace(hostname).is_some() {
                    return Err(ClusterBusError::InvalidExtension);
                }
            }
            1 => {
                let nodename = read_extension_text(data)?;
                if message
                    .extensions
                    .human_nodename
                    .replace(nodename)
                    .is_some()
                {
                    return Err(ClusterBusError::InvalidExtension);
                }
            }
            2 => {
                if data.len() != 48 {
                    return Err(ClusterBusError::InvalidExtension);
                }
                message
                    .extensions
                    .forgotten_nodes
                    .push(ClusterBusForgottenNode {
                        node_id: read_id(&data[..40])?,
                        ttl: u64_at(data, 40),
                    });
            }
            3 => {
                if data.len() != 40 {
                    return Err(ClusterBusError::InvalidExtension);
                }
                let shard_id = read_id(data)?;
                if message.extensions.shard_id.replace(shard_id).is_some() {
                    return Err(ClusterBusError::InvalidExtension);
                }
            }
            _ => {}
        }
        cursor += length;
    }
    if cursor != frame_len {
        return Err(ClusterBusError::InvalidLength);
    }
    Ok(Some((message, frame_len)))
}

fn extension_length(data_length: usize) -> Result<usize, ClusterBusError> {
    data_length
        .checked_add(7)
        .map(|length| length & !7)
        .and_then(|length| length.checked_add(8))
        .ok_or(ClusterBusError::FrameTooLarge)
}

fn write_ip(destination: &mut [u8], address: Option<IpAddr>) {
    if let Some(address) = address {
        let address = address.to_string();
        destination[..address.len()].copy_from_slice(address.as_bytes());
    }
}

fn append_extension(out: &mut Vec<u8>, kind: u16, data: &[u8], length: usize) {
    let start = out.len();
    out.resize(start + length, 0);
    out[start..start + 4].copy_from_slice(&(length as u32).to_be_bytes());
    out[start + 4..start + 6].copy_from_slice(&kind.to_be_bytes());
    out[start + 8..start + 8 + data.len()].copy_from_slice(data);
}

/// Encode a validated discovery or UPDATE message in Redis's fixed, network-order wire
/// layout. The extension-data flag and both record counts come from the actual
/// payload, preventing a caller from emitting inconsistent framing.
pub fn encode_cluster_bus_frame(message: &ClusterBusMessage) -> Result<Vec<u8>, ClusterBusError> {
    validate_id(message.sender.as_bytes())?;
    if let Some(primary) = &message.replica_of {
        validate_id(primary.as_bytes())?;
    }
    validate_flags(message.flags, message.message_flags)?;
    validate_role(message)?;
    if message.kind == ClusterBusMessageKind::Update {
        let update = message
            .update
            .as_ref()
            .ok_or(ClusterBusError::InvalidPayload)?;
        if !message.gossip.is_empty()
            || message.extensions != ClusterBusExtensions::default()
            || message.fail_node_id.is_some()
            || message.publish.is_some()
        {
            return Err(ClusterBusError::InvalidPayload);
        }
        validate_id(update.node_id.as_bytes())?;
    } else if message.update.is_some() {
        return Err(ClusterBusError::InvalidPayload);
    }
    if message.kind == ClusterBusMessageKind::Fail {
        let fail_id = message
            .fail_node_id
            .as_ref()
            .ok_or(ClusterBusError::InvalidPayload)?;
        if !message.gossip.is_empty()
            || message.extensions != ClusterBusExtensions::default()
            || message.publish.is_some()
        {
            return Err(ClusterBusError::InvalidPayload);
        }
        validate_id(fail_id.as_bytes())?;
    } else if message.fail_node_id.is_some() {
        return Err(ClusterBusError::InvalidPayload);
    }
    if message.kind.is_publish() {
        if message.publish.is_none()
            || !message.gossip.is_empty()
            || message.extensions != ClusterBusExtensions::default()
        {
            return Err(ClusterBusError::InvalidPayload);
        }
    } else if message.publish.is_some() {
        return Err(ClusterBusError::InvalidPayload);
    }
    if message.kind.is_header_only()
        && (!message.gossip.is_empty() || message.extensions != ClusterBusExtensions::default())
    {
        return Err(ClusterBusError::InvalidPayload);
    }
    let gossip_count =
        u16::try_from(message.gossip.len()).map_err(|_| ClusterBusError::InvalidLength)?;
    for entry in &message.gossip {
        validate_id(entry.node_id.as_bytes())?;
        validate_flags(entry.flags, [0; 3])?;
    }
    let mut extension_count = message.extensions.forgotten_nodes.len();
    let mut extension_bytes = extension_count
        .checked_mul(56)
        .ok_or(ClusterBusError::FrameTooLarge)?;
    for text in [
        message.extensions.hostname.as_ref(),
        message.extensions.human_nodename.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if text.as_bytes().contains(&0) {
            return Err(ClusterBusError::InvalidExtension);
        }
        let text_length = text
            .len()
            .checked_add(1)
            .ok_or(ClusterBusError::FrameTooLarge)?;
        extension_bytes = extension_bytes
            .checked_add(extension_length(text_length)?)
            .ok_or(ClusterBusError::FrameTooLarge)?;
        extension_count += 1;
    }
    if let Some(shard_id) = &message.extensions.shard_id {
        validate_id(shard_id.as_bytes())?;
        extension_bytes = extension_bytes
            .checked_add(48)
            .ok_or(ClusterBusError::FrameTooLarge)?;
        extension_count += 1;
    }
    for entry in &message.extensions.forgotten_nodes {
        validate_id(entry.node_id.as_bytes())?;
    }
    let extension_count =
        u16::try_from(extension_count).map_err(|_| ClusterBusError::InvalidLength)?;
    let discovery_len = (CLUSTER_BUS_HEADER_LEN + message.gossip.len() * CLUSTER_BUS_GOSSIP_LEN)
        .checked_add(extension_bytes)
        .ok_or(ClusterBusError::FrameTooLarge)?;
    let frame_len = match message.kind {
        ClusterBusMessageKind::Update => CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_UPDATE_LEN,
        ClusterBusMessageKind::Fail => CLUSTER_BUS_HEADER_LEN + CLUSTER_BUS_FAIL_LEN,
        ClusterBusMessageKind::FailoverAuthRequest
        | ClusterBusMessageKind::FailoverAuthAck
        | ClusterBusMessageKind::MfStart => CLUSTER_BUS_HEADER_LEN,
        ClusterBusMessageKind::Publish | ClusterBusMessageKind::PublishShard => {
            let pub_data = message
                .publish
                .as_ref()
                .ok_or(ClusterBusError::InvalidPayload)?;
            u32::try_from(pub_data.channel.len()).map_err(|_| ClusterBusError::FrameTooLarge)?;
            u32::try_from(pub_data.message.len()).map_err(|_| ClusterBusError::FrameTooLarge)?;
            CLUSTER_BUS_HEADER_LEN
                .checked_add(CLUSTER_BUS_PUBLISH_HDR_LEN)
                .and_then(|n| n.checked_add(pub_data.channel.len()))
                .and_then(|n| n.checked_add(pub_data.message.len()))
                .ok_or(ClusterBusError::FrameTooLarge)?
        }
        ClusterBusMessageKind::Ping | ClusterBusMessageKind::Pong | ClusterBusMessageKind::Meet => {
            discovery_len
        }
    };
    if frame_len > MAX_CLUSTER_BUS_FRAME_LEN {
        return Err(ClusterBusError::FrameTooLarge);
    }
    let mut out = Vec::with_capacity(frame_len);
    out.resize(CLUSTER_BUS_HEADER_LEN, 0);
    out[..4].copy_from_slice(b"RCmb");
    out[4..8].copy_from_slice(&(frame_len as u32).to_be_bytes());
    out[8..10].copy_from_slice(&1_u16.to_be_bytes());
    out[10..12].copy_from_slice(&message.port.to_be_bytes());
    out[12..14].copy_from_slice(&message.kind.wire_type().to_be_bytes());
    out[14..16].copy_from_slice(&gossip_count.to_be_bytes());
    out[16..24].copy_from_slice(&message.current_epoch.to_be_bytes());
    out[24..32].copy_from_slice(&message.config_epoch.to_be_bytes());
    out[32..40].copy_from_slice(&message.replication_offset.to_be_bytes());
    out[40..80].copy_from_slice(message.sender.as_bytes());
    out[80..2128].copy_from_slice(&message.slots);
    if let Some(primary) = &message.replica_of {
        out[2128..2168].copy_from_slice(primary.as_bytes());
    }
    write_ip(&mut out[2168..2214], message.ip);
    out[2214..2216].copy_from_slice(&extension_count.to_be_bytes());
    out[2246..2248].copy_from_slice(&message.secondary_port.to_be_bytes());
    out[2248..2250].copy_from_slice(&message.bus_port.to_be_bytes());
    out[2250..2252].copy_from_slice(&message.flags.to_be_bytes());
    out[2252] = u8::from(message.cluster_down);
    out[2253..2256].copy_from_slice(&message.message_flags);
    out[2253] &= !MESSAGE_EXT_DATA;
    if extension_count != 0 {
        out[2253] |= MESSAGE_EXT_DATA;
    }
    if let Some(update) = &message.update {
        out.extend_from_slice(&update.config_epoch.to_be_bytes());
        out.extend_from_slice(update.node_id.as_bytes());
        out.extend_from_slice(&update.slots);
        return Ok(out);
    }
    if let Some(fail_node_id) = &message.fail_node_id {
        out.extend_from_slice(fail_node_id.as_bytes());
        return Ok(out);
    }
    if let Some(pub_data) = &message.publish {
        out.extend_from_slice(&(pub_data.channel.len() as u32).to_be_bytes());
        out.extend_from_slice(&(pub_data.message.len() as u32).to_be_bytes());
        out.extend_from_slice(&pub_data.channel);
        out.extend_from_slice(&pub_data.message);
        return Ok(out);
    }
    if message.kind.is_header_only() {
        return Ok(out);
    }
    for entry in &message.gossip {
        let start = out.len();
        out.resize(start + CLUSTER_BUS_GOSSIP_LEN, 0);
        let record = &mut out[start..];
        record[..40].copy_from_slice(entry.node_id.as_bytes());
        record[40..44].copy_from_slice(&entry.ping_sent.to_be_bytes());
        record[44..48].copy_from_slice(&entry.pong_received.to_be_bytes());
        write_ip(&mut record[48..94], entry.ip);
        record[94..96].copy_from_slice(&entry.port.to_be_bytes());
        record[96..98].copy_from_slice(&entry.bus_port.to_be_bytes());
        record[98..100].copy_from_slice(&entry.flags.to_be_bytes());
        record[100..102].copy_from_slice(&entry.secondary_port.to_be_bytes());
    }
    for (kind, text) in [
        (0, message.extensions.hostname.as_ref()),
        (1, message.extensions.human_nodename.as_ref()),
    ] {
        if let Some(text) = text {
            // Space for the terminal NUL was included in the size validation.
            let length = extension_length(text.len() + 1)?;
            append_extension(&mut out, kind, text.as_bytes(), length);
        }
    }
    for entry in &message.extensions.forgotten_nodes {
        let mut data = [0; 48];
        data[..40].copy_from_slice(entry.node_id.as_bytes());
        data[40..].copy_from_slice(&entry.ttl.to_be_bytes());
        append_extension(&mut out, 2, &data, 56);
    }
    if let Some(shard_id) = &message.extensions.shard_id {
        append_extension(&mut out, 3, shard_id.as_bytes(), 48);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENDER: &str = "0123456789abcdef0123456789abcdef01234567";
    const PEER: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const SHARD: &str = "1111111111111111111111111111111111111111";

    fn message() -> ClusterBusMessage {
        ClusterBusMessage {
            sender: SENDER.to_owned(),
            ip: Some("127.0.0.1".parse().unwrap()),
            port: 7000,
            bus_port: 17000,
            flags: NODE_PRIMARY | NODE_MYSELF,
            current_epoch: 0x0123_4567_89ab_cdef,
            config_epoch: 0x0012_3456_789a_bcde,
            replication_offset: 0x0001_2345_6789_abcd,
            ..ClusterBusMessage::default()
        }
    }

    #[test]
    fn redis_724_fixed_header_and_gossip_layout() {
        // Independent wire fixture follows upstream cluster.h's asserted
        // offsets. Do not construct it with our encoder: it guards layout
        // errors that an encode/decode round-trip would otherwise conceal.
        let mut wire = vec![0; 2256 + 104 + 48];
        wire[..16].copy_from_slice(&[
            b'R', b'C', b'm', b'b', 0, 0, 9, 104, 0, 1, 0x1b, 0x58, 0, 2, 0, 1,
        ]);
        wire[16..24].copy_from_slice(&0x0123_4567_89ab_cdef_u64.to_be_bytes());
        wire[24..32].copy_from_slice(&9_u64.to_be_bytes());
        wire[32..40].copy_from_slice(&123456789_u64.to_be_bytes());
        wire[40..80].copy_from_slice(SENDER.as_bytes());
        wire[80] = 0x81; // Slots 0 and 7, least significant bit first.
        wire[81] = 1; // Slot 8.
        wire[2127] = 0x80; // Slot 16383.
        wire[2168..2177].copy_from_slice(b"127.0.0.1");
        wire[2214..2216].copy_from_slice(&1_u16.to_be_bytes());
        wire[2246..2256].copy_from_slice(&[0x1f, 0x40, 0x42, 0x68, 0, 17, 1, 4, 0, 0]);
        wire[2256..2296].copy_from_slice(PEER.as_bytes());
        wire[2296..2300].copy_from_slice(&123_u32.to_be_bytes());
        wire[2300..2304].copy_from_slice(&456_u32.to_be_bytes());
        wire[2304..2315].copy_from_slice(b"2001:db8::2");
        wire[2350..2360].copy_from_slice(&[0x1b, 0x59, 0x42, 0x69, 0, 2, 0x1f, 0x41, 0, 0]);
        wire[2360..2368].copy_from_slice(&[0, 0, 0, 48, 0, 3, 0, 0]);
        wire[2368..2408].copy_from_slice(SHARD.as_bytes());

        let (decoded, consumed) = parse_cluster_bus_frame(&wire).unwrap().unwrap();
        assert_eq!(consumed, 2408);
        assert_eq!(decoded.kind, ClusterBusMessageKind::Meet);
        assert_eq!(decoded.port, 7000);
        assert_eq!(decoded.bus_port, 17000);
        assert_eq!(decoded.secondary_port, 8000);
        assert_eq!(decoded.current_epoch, 0x0123_4567_89ab_cdef);
        assert_eq!(decoded.config_epoch, 9);
        assert_eq!(decoded.replication_offset, 123456789);
        assert_eq!(decoded.sender, SENDER);
        assert_eq!(decoded.ip, Some("127.0.0.1".parse().unwrap()));
        assert!(decoded.cluster_down);
        for slot in [0, 7, 8, 16383] {
            assert!(decoded.owns_slot(slot));
        }
        for slot in [1, 6, 9, 16382, 16384, u16::MAX] {
            assert!(!decoded.owns_slot(slot));
        }
        assert_eq!(decoded.gossip.len(), 1);
        assert_eq!(decoded.gossip[0].node_id, PEER);
        assert_eq!(decoded.gossip[0].ip, Some("2001:db8::2".parse().unwrap()));
        assert_eq!(decoded.gossip[0].port, 7001);
        assert_eq!(decoded.gossip[0].bus_port, 17001);
        assert_eq!(decoded.gossip[0].secondary_port, 8001);
        assert_eq!(decoded.gossip[0].flags, NODE_REPLICA);
        assert_eq!(decoded.gossip[0].ping_sent, 123);
        assert_eq!(decoded.gossip[0].pong_received, 456);
        assert_eq!(decoded.extensions.shard_id.as_deref(), Some(SHARD));
        assert_eq!(encode_cluster_bus_frame(&decoded).unwrap(), wire);
    }

    #[test]
    fn all_discovery_kinds_and_extensions_round_trip() {
        for kind in [
            ClusterBusMessageKind::Ping,
            ClusterBusMessageKind::Pong,
            ClusterBusMessageKind::Meet,
        ] {
            let mut message = message();
            message.kind = kind;
            message.flags = NODE_REPLICA | NODE_MYSELF | NODE_NOFAILOVER;
            message.replica_of = Some(PEER.to_owned());
            message.ip = Some("2001:db8::1".parse().unwrap());
            message.set_slot(8191, true).unwrap();
            message.set_slot(8192, true).unwrap();
            message.set_slot(8191, false).unwrap();
            assert_eq!(
                message.set_slot(16384, true),
                Err(ClusterBusError::InvalidSlot)
            );
            message.extensions = ClusterBusExtensions {
                hostname: Some("node.example".to_owned()),
                human_nodename: Some("replica-a".to_owned()),
                shard_id: Some(SHARD.to_owned()),
                forgotten_nodes: vec![ClusterBusForgottenNode {
                    node_id: "ffffffffffffffffffffffffffffffffffffffff".to_owned(),
                    ttl: 0x1234_5678_9abc_def0,
                }],
            };
            message.gossip = vec![ClusterBusGossip {
                node_id: PEER.to_owned(),
                ip: Some("127.0.0.2".parse().unwrap()),
                port: 7001,
                bus_port: 17001,
                flags: NODE_PRIMARY,
                ping_sent: u32::MAX,
                pong_received: 7,
                ..ClusterBusGossip::default()
            }];
            let wire = encode_cluster_bus_frame(&message).unwrap();
            let (decoded, used) = parse_cluster_bus_frame(&wire).unwrap().unwrap();
            message.message_flags[0] |= MESSAGE_EXT_DATA;
            assert_eq!(decoded, message);
            assert_eq!(used, wire.len());
        }
    }

    #[test]
    fn partial_and_coalesced_socket_frames_are_not_consumed_together() {
        let mut first = message();
        first.extensions.shard_id = Some(SHARD.to_owned());
        let wire = encode_cluster_bus_frame(&first).unwrap();
        for split in 0..wire.len() {
            assert_eq!(parse_cluster_bus_frame(&wire[..split]).unwrap(), None);
        }
        let mut second = message();
        second.kind = ClusterBusMessageKind::Pong;
        second.sender = PEER.to_owned();
        let second_wire = encode_cluster_bus_frame(&second).unwrap();
        let mut combined = wire.clone();
        combined.extend_from_slice(&second_wire);
        let (decoded, used) = parse_cluster_bus_frame(&combined).unwrap().unwrap();
        assert_eq!(decoded.sender, SENDER);
        assert_eq!(used, wire.len());
        let (decoded, used) = parse_cluster_bus_frame(&combined[used..]).unwrap().unwrap();
        assert_eq!(decoded, second);
        assert_eq!(used, second_wire.len());
    }

    #[test]
    fn malformed_header_lengths_and_flags_fail_closed() {
        let good = encode_cluster_bus_frame(&message()).unwrap();
        let mut bad = good.clone();
        bad[0] = b'*';
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidSignature)
        );
        for length in [0, 8, 2255] {
            let mut bad = good.clone();
            bad[4..8].copy_from_slice(&u32::to_be_bytes(length));
            assert_eq!(
                parse_cluster_bus_frame(&bad),
                Err(ClusterBusError::InvalidLength)
            );
        }
        let mut bad = good.clone();
        bad[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad[..8]),
            Err(ClusterBusError::FrameTooLarge)
        );
        let mut bad = good.clone();
        bad[8..10].copy_from_slice(&2_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::UnsupportedVersion(2))
        );
        let mut bad = good.clone();
        bad[12..14].copy_from_slice(&9_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::UnsupportedMessageType(9))
        );
        let mut bad = good.clone();
        bad[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidLength)
        );
        for (offset, value, error) in [
            (40, 0, ClusterBusError::InvalidNodeId),
            (40, b'A', ClusterBusError::InvalidNodeId),
            (2250, 0x80, ClusterBusError::InvalidFlags),
            (2251, 3, ClusterBusError::InvalidRole),
            (2252, 2, ClusterBusError::InvalidState),
            (2253, 0x80, ClusterBusError::InvalidFlags),
            (2254, 1, ClusterBusError::InvalidFlags),
            (2255, 1, ClusterBusError::InvalidFlags),
        ] {
            let mut bad = good.clone();
            bad[offset] = value;
            assert_eq!(parse_cluster_bus_frame(&bad), Err(error));
        }
        let mut bad = good.clone();
        bad[2168..2214].fill(b'1');
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidIpAddress)
        );
        let mut bad = good;
        bad[2168..2214].fill(0);
        bad[2168..2175].copy_from_slice(b"garbage");
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidIpAddress)
        );
    }

    #[test]
    fn malformed_extension_boundaries_and_duplicates_are_rejected() {
        let mut message = message();
        message.extensions.shard_id = Some(SHARD.to_owned());
        let good = encode_cluster_bus_frame(&message).unwrap();
        for length in [0, 7, 8, 40, 47, 49, 56, u32::MAX] {
            let mut bad = good.clone();
            bad[2256..2260].copy_from_slice(&u32::to_be_bytes(length));
            assert_eq!(
                parse_cluster_bus_frame(&bad),
                Err(ClusterBusError::InvalidExtension)
            );
        }
        let mut bad = good.clone();
        bad[2253] = 0;
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidExtension)
        );
        let mut bad = good.clone();
        bad[2260..2262].copy_from_slice(&99_u16.to_be_bytes());
        let (decoded, consumed) = parse_cluster_bus_frame(&bad).unwrap().unwrap();
        assert_eq!(consumed, bad.len());
        assert!(decoded.extensions.shard_id.is_none());
        let mut bad = good.clone();
        bad[2260..2262].copy_from_slice(&0_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidExtension)
        );
        let mut bad = good.clone();
        bad.extend_from_slice(&good[2256..]);
        let length = u32::try_from(bad.len()).unwrap();
        bad[4..8].copy_from_slice(&length.to_be_bytes());
        bad[2214..2216].copy_from_slice(&2_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidExtension)
        );
    }

    #[test]
    fn replica_parent_and_ip_autodetection_are_validated() {
        let mut message = message();
        message.ip = None;
        let wire = encode_cluster_bus_frame(&message).unwrap();
        assert_eq!(parse_cluster_bus_frame(&wire).unwrap().unwrap().0, message);
        message.flags = NODE_REPLICA;
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidRole)
        );
        message.replica_of = Some(SENDER.to_owned());
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidRole)
        );
        message.replica_of = Some(PEER.to_owned());
        let wire = encode_cluster_bus_frame(&message).unwrap();
        assert_eq!(parse_cluster_bus_frame(&wire).unwrap().unwrap().0, message);
        message.flags = NODE_PRIMARY;
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidRole)
        );
    }

    fn redis_ping_with_hostname_fixture() -> Vec<u8> {
        // Independent Redis 7.2.4 C layout: one gossip entry, a 24-byte
        // hostname extension, and a 48-byte shard-ID extension.
        let mut bytes = vec![0; 2432];
        bytes[..4].copy_from_slice(b"RCmb");
        bytes[4..8].copy_from_slice(&2432_u32.to_be_bytes());
        bytes[8..10].copy_from_slice(&1_u16.to_be_bytes());
        bytes[10..12].copy_from_slice(&6379_u16.to_be_bytes());
        bytes[14..16].copy_from_slice(&1_u16.to_be_bytes());
        bytes[16..24].copy_from_slice(&0x0102_0304_0506_0708_u64.to_be_bytes());
        bytes[24..32].copy_from_slice(&9_u64.to_be_bytes());
        bytes[32..40].copy_from_slice(&123456789_u64.to_be_bytes());
        bytes[40..80].copy_from_slice(SENDER.as_bytes());
        bytes[80] = 3;
        bytes[2127] = 128;
        bytes[2168..2176].copy_from_slice(b"10.0.0.1");
        bytes[2214..2216].copy_from_slice(&2_u16.to_be_bytes());
        bytes[2246..2248].copy_from_slice(&6380_u16.to_be_bytes());
        bytes[2248..2250].copy_from_slice(&16379_u16.to_be_bytes());
        bytes[2250..2252].copy_from_slice(&1_u16.to_be_bytes());
        bytes[2253] = 4;
        bytes[2256..2296].copy_from_slice(PEER.as_bytes());
        bytes[2296..2300].copy_from_slice(&1700000001_u32.to_be_bytes());
        bytes[2300..2304].copy_from_slice(&1700000002_u32.to_be_bytes());
        bytes[2304..2312].copy_from_slice(b"10.0.0.2");
        bytes[2350..2352].copy_from_slice(&7001_u16.to_be_bytes());
        bytes[2352..2354].copy_from_slice(&17001_u16.to_be_bytes());
        bytes[2354..2356].copy_from_slice(&2_u16.to_be_bytes());
        bytes[2356..2358].copy_from_slice(&7002_u16.to_be_bytes());
        bytes[2360..2364].copy_from_slice(&24_u32.to_be_bytes());
        bytes[2368..2380].copy_from_slice(b"node.example");
        bytes[2384..2388].copy_from_slice(&48_u32.to_be_bytes());
        bytes[2388..2390].copy_from_slice(&3_u16.to_be_bytes());
        bytes[2392..2432].copy_from_slice(SHARD.as_bytes());
        bytes
    }

    #[test]
    fn redis_hostname_gossip_fixture_preserves_alignment_at_every_fragment() {
        let bytes = redis_ping_with_hostname_fixture();
        let (message, consumed) = parse_cluster_bus_frame(&bytes).unwrap().unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(message.kind, ClusterBusMessageKind::Ping);
        assert_eq!(message.current_epoch, 0x0102_0304_0506_0708);
        assert_eq!(message.extensions.hostname.as_deref(), Some("node.example"));
        assert_eq!(message.extensions.shard_id.as_deref(), Some(SHARD));
        assert_eq!(message.gossip[0].ping_sent, 1700000001);
        assert_eq!(message.gossip[0].pong_received, 1700000002);
        assert_eq!(message.gossip[0].secondary_port, 7002);
        assert_eq!(encode_cluster_bus_frame(&message).unwrap(), bytes);
        for end in 0..bytes.len() {
            assert_eq!(
                parse_cluster_bus_frame(&bytes[..end]),
                Ok(None),
                "prefix {end}"
            );
        }
    }

    #[test]
    fn update_payload_matches_the_redis_epoch_identity_bitmap_layout() {
        let mut bytes = vec![0; 4352];
        bytes[..4].copy_from_slice(b"RCmb");
        bytes[4..8].copy_from_slice(&4352_u32.to_be_bytes());
        bytes[8..10].copy_from_slice(&1_u16.to_be_bytes());
        bytes[12..14].copy_from_slice(&7_u16.to_be_bytes());
        bytes[40..80].copy_from_slice(SENDER.as_bytes());
        bytes[2250..2252].copy_from_slice(&1_u16.to_be_bytes());
        bytes[2256..2264].copy_from_slice(&0x0102_0304_0506_0708_u64.to_be_bytes());
        bytes[2264..2304].copy_from_slice(PEER.as_bytes());
        bytes[2304 + 128] = 0x21;
        bytes[4351] = 0x80;
        let (message, consumed) = parse_cluster_bus_frame(&bytes).unwrap().unwrap();
        assert_eq!(consumed, 4352);
        assert_eq!(message.kind, ClusterBusMessageKind::Update);
        let update = message.update.as_ref().unwrap();
        assert_eq!(update.config_epoch, 0x0102_0304_0506_0708);
        assert_eq!(update.node_id, PEER);
        assert_eq!(update.slots[128], 0x21);
        assert_eq!(update.slots[2047], 0x80);
        assert_eq!(encode_cluster_bus_frame(&message).unwrap(), bytes);
        for end in [0, 4, 8, 10, 16, 2255, 2256, 2304, 4351] {
            assert_eq!(parse_cluster_bus_frame(&bytes[..end]), Ok(None));
        }
        bytes.extend_from_slice(&redis_ping_with_hostname_fixture());
        let (_, consumed) = parse_cluster_bus_frame(&bytes).unwrap().unwrap();
        assert_eq!(consumed, 4352);
    }

    #[test]
    fn update_rejects_mixed_payloads_and_inconsistent_frame_lengths() {
        let mut message = ClusterBusMessage::new(ClusterBusMessageKind::Update, SENDER.to_owned());
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidPayload)
        );
        message.update = Some(ClusterBusUpdate {
            config_epoch: 7,
            node_id: PEER.to_owned(),
            slots: [0; CLUSTER_SLOT_BITMAP_LEN],
        });
        let good = encode_cluster_bus_frame(&message).unwrap();
        for length in [2256_u32, 4351, 4353] {
            let mut prefix = good[..16].to_vec();
            prefix[4..8].copy_from_slice(&length.to_be_bytes());
            assert_eq!(
                parse_cluster_bus_frame(&prefix),
                Err(ClusterBusError::InvalidLength)
            );
        }
        let mut bad = good.clone();
        bad[14..16].copy_from_slice(&1_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidLength)
        );
        let mut bad = good;
        bad[2214..2216].copy_from_slice(&1_u16.to_be_bytes());
        bad[2253] |= MESSAGE_EXT_DATA;
        assert_eq!(
            parse_cluster_bus_frame(&bad),
            Err(ClusterBusError::InvalidExtension)
        );
        message.extensions.hostname = Some("unexpected.example".to_owned());
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidPayload)
        );
        message.extensions = ClusterBusExtensions::default();
        message.gossip.push(ClusterBusGossip {
            node_id: PEER.to_owned(),
            ..ClusterBusGossip::default()
        });
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidPayload)
        );
        message.gossip.clear();
        message.kind = ClusterBusMessageKind::Ping;
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidPayload)
        );
    }

    #[test]
    fn invalid_version_type_and_counts_are_rejected_before_waiting_for_body() {
        let bytes = redis_ping_with_hostname_fixture();
        let mut prefix = bytes[..10].to_vec();
        prefix[8..10].copy_from_slice(&2_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&prefix),
            Err(ClusterBusError::UnsupportedVersion(2))
        );
        let mut prefix = bytes[..16].to_vec();
        prefix[12..14].copy_from_slice(&9_u16.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&prefix),
            Err(ClusterBusError::UnsupportedMessageType(9))
        );
        let mut prefix = bytes[..16].to_vec();
        prefix[14..16].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&prefix),
            Err(ClusterBusError::InvalidLength)
        );
        let mut prefix = bytes[..2256].to_vec();
        prefix[2214..2216].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&prefix),
            Err(ClusterBusError::InvalidLength)
        );
    }

    #[test]
    fn unknown_extensions_skip_only_their_validated_frame_region() {
        let mut bytes = redis_ping_with_hostname_fixture();
        bytes[2364..2366].copy_from_slice(&65535_u16.to_be_bytes());
        let (message, consumed) = parse_cluster_bus_frame(&bytes).unwrap().unwrap();
        assert_eq!(consumed, bytes.len());
        assert!(message.extensions.hostname.is_none());
        assert_eq!(message.extensions.shard_id.as_deref(), Some(SHARD));
        for invalid in [0_u32, 7, 9, 80, u32::MAX] {
            let mut bad = bytes.clone();
            bad[2360..2364].copy_from_slice(&invalid.to_be_bytes());
            // The following valid frame cannot supply bytes to the broken one.
            bad.extend_from_slice(&redis_ping_with_hostname_fixture());
            assert_eq!(
                parse_cluster_bus_frame(&bad),
                Err(ClusterBusError::InvalidExtension)
            );
        }
    }

    #[test]
    fn extension_text_requires_terminated_utf8_inside_its_own_record() {
        let mut bytes = redis_ping_with_hostname_fixture();
        bytes[2368..2384].fill(b'x');
        assert_eq!(
            parse_cluster_bus_frame(&bytes),
            Err(ClusterBusError::InvalidExtension)
        );
        let mut bytes = redis_ping_with_hostname_fixture();
        bytes[2368] = 0xff;
        assert_eq!(
            parse_cluster_bus_frame(&bytes),
            Err(ClusterBusError::InvalidExtension)
        );
        let mut message = message();
        message.extensions.hostname = Some("x".repeat(MAX_CLUSTER_BUS_FRAME_LEN));
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::FrameTooLarge)
        );
        message.extensions.hostname = Some("bad\0host".to_owned());
        assert_eq!(
            encode_cluster_bus_frame(&message),
            Err(ClusterBusError::InvalidExtension)
        );
    }

    #[test]
    fn node_and_shard_identifiers_accept_redis_lowercase_alphanumeric_range() {
        let mut message = ClusterBusMessage::new(ClusterBusMessageKind::Meet, "z".repeat(40));
        message.extensions.shard_id = Some("y".repeat(40));
        message
            .extensions
            .forgotten_nodes
            .push(ClusterBusForgottenNode {
                node_id: "x".repeat(40),
                ttl: 60,
            });
        message.gossip.push(ClusterBusGossip {
            node_id: "w".repeat(40),
            flags: NODE_PRIMARY,
            ..ClusterBusGossip::default()
        });
        message.message_flags[0] |= MESSAGE_EXT_DATA;
        let bytes = encode_cluster_bus_frame(&message).unwrap();
        assert_eq!(parse_cluster_bus_frame(&bytes).unwrap().unwrap().0, message);
        message.extensions = ClusterBusExtensions::default();
        message.gossip.clear();
        message.message_flags = [0; 3];
        message.kind = ClusterBusMessageKind::Update;
        message.update = Some(ClusterBusUpdate {
            config_epoch: 1,
            node_id: "v".repeat(40),
            slots: [0; CLUSTER_SLOT_BITMAP_LEN],
        });
        let bytes = encode_cluster_bus_frame(&message).unwrap();
        assert_eq!(parse_cluster_bus_frame(&bytes).unwrap().unwrap().0, message);
    }

    #[test]
    fn fail_publish_failover_and_mfstart_roundtrip_wire_layouts() {
        // FAIL (type 3): 2256 + 40 bytes
        let mut fail_msg = message();
        fail_msg.kind = ClusterBusMessageKind::Fail;
        fail_msg.fail_node_id = Some(PEER.to_owned());
        let encoded = encode_cluster_bus_frame(&fail_msg).unwrap();
        assert_eq!(encoded.len(), CLUSTER_BUS_HEADER_LEN + 40);
        assert_eq!(u16::from_be_bytes([encoded[12], encoded[13]]), 3);
        assert_eq!(&encoded[CLUSTER_BUS_HEADER_LEN..], PEER.as_bytes());
        assert_eq!(
            parse_cluster_bus_frame(&encoded).unwrap().unwrap().0,
            fail_msg
        );

        // PUBLISH (type 4) & PUBLISHSHARD (type 10): 2256 + 8 + ch + msg
        for (kind, wire_id) in [
            (ClusterBusMessageKind::Publish, 4u16),
            (ClusterBusMessageKind::PublishShard, 10u16),
        ] {
            let mut pub_msg = message();
            pub_msg.kind = kind;
            pub_msg.publish = Some(ClusterBusPublish {
                channel: b"shard:chan:{42}".to_vec(),
                message: b"hello cluster".to_vec(),
            });
            let encoded = encode_cluster_bus_frame(&pub_msg).unwrap();
            assert_eq!(u16::from_be_bytes([encoded[12], encoded[13]]), wire_id);
            assert_eq!(
                encoded.len(),
                CLUSTER_BUS_HEADER_LEN + 8 + b"shard:chan:{42}".len() + b"hello cluster".len()
            );
            assert_eq!(
                parse_cluster_bus_frame(&encoded).unwrap().unwrap().0,
                pub_msg
            );
        }

        // Header-only failover/handover frames: FAILOVER_AUTH_REQUEST (5), ACK (6), MFSTART (8)
        for (kind, wire_id) in [
            (ClusterBusMessageKind::FailoverAuthRequest, 5u16),
            (ClusterBusMessageKind::FailoverAuthAck, 6u16),
            (ClusterBusMessageKind::MfStart, 8u16),
        ] {
            let mut hdr_msg = message();
            hdr_msg.kind = kind;
            if kind == ClusterBusMessageKind::FailoverAuthRequest {
                hdr_msg.flags = NODE_REPLICA | NODE_MYSELF;
                hdr_msg.replica_of = Some(PEER.to_owned());
                hdr_msg.message_flags[0] = MESSAGE_FORCEACK;
            }
            let encoded = encode_cluster_bus_frame(&hdr_msg).unwrap();
            assert_eq!(encoded.len(), CLUSTER_BUS_HEADER_LEN);
            assert_eq!(u16::from_be_bytes([encoded[12], encoded[13]]), wire_id);
            assert_eq!(
                parse_cluster_bus_frame(&encoded).unwrap().unwrap().0,
                hdr_msg
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn arbitrary_input_never_panics(bytes in proptest::collection::vec(proptest::num::u8::ANY, 0..5000)) {
            let _ = parse_cluster_bus_frame(&bytes);
        }
    }
}
