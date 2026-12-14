//! Exercise persisted static Cluster topology through the public runtime API.
//! Each runtime has its own dataset and nodes.conf, as separate servers do.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use fr_protocol::{
    RespFrame,
    cluster_bus::{ClusterBusMessage, ClusterBusMessageKind},
};
use fr_runtime::Runtime;

const IDS: [&str; 2] = [
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
];
const IPS: [&str; 2] = ["127.0.0.1", "127.0.0.2"];
const HOSTNAMES: [&str; 2] = ["left.cluster.test", "right.cluster.test"];
const PORTS: [u16; 2] = [7300, 7301];
const ENDPOINTS: [&str; 2] = ["127.0.0.1:7300", "127.0.0.2:7301"];
const LEFT: &[u8] = b"{bar}:left";
const RIGHT: &[u8] = b"{foo}:right";
const OTHER_LEFT: &[u8] = b"{abc}:other";
const LEFT_SLOT: u16 = 5061;
const RIGHT_SLOT: u16 = 12182;
const CROSSSLOT: &str = "CROSSSLOT Keys in request don't hash to the same slot";
const REPLICA_ID: &str = "cccccccccccccccccccccccccccccccccccccccc";
const REPLICA_PORT: u16 = 7302;
const SECOND_LEFT: &[u8] = b"{bar}:second";
static DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn run(runtime: &mut Runtime, parts: &[&[u8]]) -> RespFrame {
    runtime.execute_frame(
        RespFrame::Array(Some(
            parts
                .iter()
                .map(|part| RespFrame::BulkString(Some(part.to_vec())))
                .collect(),
        )),
        1,
    )
}

fn ok() -> RespFrame {
    RespFrame::SimpleString("OK".to_owned())
}

fn bulk(value: &[u8]) -> RespFrame {
    RespFrame::BulkString(Some(value.to_vec()))
}

fn error(value: &str) -> RespFrame {
    RespFrame::Error(value.to_owned())
}

fn moved(slot: u16, owner: usize) -> RespFrame {
    error(&format!("MOVED {slot} {}", ENDPOINTS[owner]))
}

fn text(frame: &RespFrame) -> &str {
    match frame {
        RespFrame::BulkString(Some(bytes)) => std::str::from_utf8(bytes).unwrap(),
        RespFrame::SimpleString(value) | RespFrame::Verbatim(value) => value,
        other => panic!("expected text, got {other:?}"),
    }
}

fn array(frame: &RespFrame) -> &[RespFrame] {
    match frame {
        RespFrame::Array(Some(items)) => items,
        other => panic!("expected array, got {other:?}"),
    }
}

fn field<'a>(frame: &'a RespFrame, key: &str) -> &'a RespFrame {
    match frame {
        RespFrame::Array(Some(items)) => items
            .as_chunks::<2>()
            .0
            .iter()
            .find(|pair| text(&pair[0]) == key)
            .map(|pair| &pair[1]),
        RespFrame::Map(Some(items)) => items
            .iter()
            .find(|(name, _)| text(name) == key)
            .map(|(_, value)| value),
        other => panic!("expected named fields, got {other:?}"),
    }
    .unwrap_or_else(|| panic!("missing field {key:?} in {frame:?}"))
}

fn directory(label: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "fr_cluster_multi_{label}_{}_{stamp}_{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn configuration(local: usize) -> String {
    let mut output = String::new();
    for index in 0..2 {
        let flags = if index == local {
            "myself,master"
        } else {
            "master"
        };
        let slots = if index == 0 { "0-8191" } else { "8192-16383" };
        output.push_str(&format!(
            "{} {}:{}@{},{},shard-id={} {flags} - 0 0 {} connected {slots}\n",
            IDS[index],
            IPS[index],
            PORTS[index],
            PORTS[index] + 10000,
            HOSTNAMES[index],
            IDS[index],
            index + 1,
        ));
    }
    output.push_str("vars currentEpoch 2 lastVoteEpoch 0\n");
    output
}

fn open_runtime(directory: &Path, index: usize) -> Runtime {
    let mut runtime = Runtime::default_strict();
    runtime.set_server_port(PORTS[index]);
    runtime.set_cluster_enabled(true);
    runtime.initialize_cluster_config(directory).unwrap();
    runtime
}

fn two_primaries() -> ([PathBuf; 2], [Runtime; 2]) {
    let directories = [directory("left"), directory("right")];
    for (index, dir) in directories.iter().enumerate() {
        std::fs::write(dir.join("nodes.conf"), configuration(index)).unwrap();
    }
    let runtimes = [
        open_runtime(&directories[0], 0),
        open_runtime(&directories[1], 1),
    ];
    (directories, runtimes)
}

fn open_static_replica(directory: &Path) -> Runtime {
    let mut runtime = Runtime::default_strict();
    runtime.set_server_port(REPLICA_PORT);
    runtime.set_cluster_enabled(true);
    runtime.initialize_cluster_config(directory).unwrap();
    runtime
}

fn static_replica() -> (PathBuf, Runtime) {
    let directory = directory("replica");
    // Neither primary is local in this third node's persisted topology.
    let mut topology = configuration(2);
    let replica = format!(
        "{REPLICA_ID} 127.0.0.3:{REPLICA_PORT}@17302,replica.cluster.test,shard-id={} myself,slave {} 0 0 0 connected\n",
        IDS[0], IDS[0]
    );
    topology.insert_str(topology.find("vars ").unwrap(), &replica);
    std::fs::write(directory.join("nodes.conf"), topology).unwrap();
    let runtime = open_static_replica(&directory);
    (directory, runtime)
}

fn sync_static_replica(replica: &mut Runtime) {
    let (_, mut primaries) = two_primaries();
    let primary = &mut primaries[0];
    for (key, value) in [
        (LEFT, b"left-value".as_slice()),
        (SECOND_LEFT, b"second-value"),
        (OTHER_LEFT, b"other-value"),
    ] {
        assert_eq!(run(primary, &[b"SET", key, value]), ok());
    }
    let library = b"#!lua name=replica_reads\nredis.register_function{function_name='read_parent', callback=function(keys,args) return redis.call('GET',keys[1]) end, flags={'no-writes'}}";
    assert_eq!(
        run(primary, &[b"FUNCTION", b"LOAD", library]),
        bulk(b"replica_reads")
    );
    replica
        .apply_replication_sync_payload(
            &format!("FULLRESYNC {} 256", IDS[0]),
            &primary.encoded_rdb_snapshot(1),
            1,
        )
        .unwrap();
}

/// Follow the actual returned endpoint, just as a Cluster client would.
fn follow_redirect(
    nodes: &mut [Runtime; 2],
    first: usize,
    parts: &[&[u8]],
) -> (usize, u16, RespFrame) {
    let initial = run(&mut nodes[first], parts);
    let RespFrame::Error(message) = initial else {
        panic!("expected a redirect from node {first}, got {initial:?}");
    };
    let fields: Vec<_> = message.split_ascii_whitespace().collect();
    assert_eq!(fields.len(), 3, "invalid redirect: {message}");
    assert_eq!(fields[0], "MOVED", "unexpected failure: {message}");
    let slot = fields[1].parse().unwrap();
    let owner = ENDPOINTS
        .iter()
        .position(|endpoint| *endpoint == fields[2])
        .unwrap_or_else(|| panic!("unknown redirect endpoint: {message}"));
    assert_ne!(owner, first, "redirect points back to its sender");
    (owner, slot, run(&mut nodes[owner], parts))
}

fn assert_info(runtime: &mut Runtime, expected: &[&str]) {
    let reply = run(runtime, &[b"CLUSTER", b"INFO"]);
    let lines: Vec<_> = text(&reply).lines().collect();
    for line in expected {
        assert!(lines.contains(line), "missing {line:?} in {reply:?}");
    }
}

fn primary_heartbeat(index: usize) -> ClusterBusMessage {
    let mut message = ClusterBusMessage::new(ClusterBusMessageKind::Pong, IDS[index].to_owned());
    message.port = PORTS[index];
    message.bus_port = PORTS[index] + 10000;
    message.current_epoch = 2;
    message.config_epoch = index as u64 + 1;
    message.extensions.shard_id = Some(IDS[index].to_owned());
    for slot in (index * 8192)..((index + 1) * 8192) {
        message.set_slot(slot as u16, true).unwrap();
    }
    message
}

#[test]
fn minority_partition_fences_writes_before_fail_consensus_and_notifies_waiters() {
    for coverage in [b"yes".as_slice(), b"no"] {
        let (_, mut nodes) = two_primaries();
        let runtime = &mut nodes[0];
        assert_eq!(run(runtime, &[b"SET", LEFT, b"original"]), ok());
        assert_eq!(
            run(
                runtime,
                &[
                    b"CONFIG",
                    b"SET",
                    b"cluster-require-full-coverage",
                    coverage
                ]
            ),
            ok()
        );
        assert_eq!(run(runtime, &[b"MULTI"]), ok());
        assert_eq!(
            run(runtime, &[b"SET", LEFT, b"queued-must-not-run"]),
            RespFrame::SimpleString("QUEUED".to_owned())
        );
        runtime.cluster_bus_tick(1_000);
        runtime.cluster_bus_tick(2_000);
        let _ = runtime.take_cluster_topology_change();
        // The other primary's outstanding PING exceeds node-timeout. This
        // node alone cannot collect the majority required to publish FAIL.
        runtime.cluster_bus_tick(18_001);
        assert!(runtime.server.store().cluster_bus.peer_is_pfail(IDS[1]));
        assert!(!runtime.server.store().cluster_bus.peer_is_fail(IDS[1]));
        assert!(runtime.take_cluster_topology_change());
        assert!(!runtime.take_cluster_topology_change());
        assert_eq!(
            runtime.blocked_cluster_redirect(&[LEFT.to_vec()], false),
            Some(error("CLUSTERDOWN The cluster is down"))
        );
        assert_eq!(
            run(runtime, &[b"EXEC"]),
            error("CLUSTERDOWN The cluster is down")
        );
        assert_eq!(run(runtime, &[b"EXEC"]), error("ERR EXEC without MULTI"));
        assert_eq!(
            run(runtime, &[b"GET", LEFT]),
            error("CLUSTERDOWN The cluster is down")
        );
        for key in [LEFT, RIGHT] {
            assert_eq!(
                run(runtime, &[b"SET", key, b"must-not-run"]),
                error("CLUSTERDOWN The cluster is down")
            );
        }
        assert_info(
            runtime,
            &[
                "cluster_state:fail",
                "cluster_slots_assigned:16384",
                "cluster_slots_fail:0",
            ],
        );
        assert_eq!(
            run(runtime, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_owned())
        );
        assert_eq!(
            run(
                runtime,
                &[b"CONFIG", b"SET", b"cluster-allow-reads-when-down", b"yes"]
            ),
            ok()
        );
        assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"original"));
        assert_eq!(run(runtime, &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
        assert_eq!(
            run(runtime, &[b"SET", LEFT, b"must-not-run"]),
            error("CLUSTERDOWN The cluster is down and only accepts read commands")
        );
        // A keyless EVAL reaches the nested redis.call admission path.
        assert_eq!(
            run(runtime, &[b"EVAL", b"local r=redis.pcall('SET',ARGV[1],'wrong'); return r.err", b"0", LEFT]),
            bulk(b"ERR Script attempted to execute a write command while the cluster is down and readonly")
        );
        assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"original"));

        runtime.cluster_bus_on_message(IPS[1], primary_heartbeat(1), 18_100);
        // Redis gives a primary time to learn a newer slot owner before it
        // resumes writes after a minority partition. The default node timeout
        // clamps this rejoin grace to five seconds from the final minority
        // observation immediately before the recovering PONG is applied.
        let _ = runtime.take_cluster_topology_change();
        assert_info(runtime, &["cluster_state:fail"]);
        assert_eq!(
            run(runtime, &[b"SET", LEFT, b"too-early"]),
            error("CLUSTERDOWN The cluster is down and only accepts read commands")
        );
        assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"original"));

        runtime.cluster_bus_tick(23_099);
        assert!(!runtime.take_cluster_topology_change());
        assert_info(runtime, &["cluster_state:fail"]);
        assert_eq!(
            run(runtime, &[b"SET", LEFT, b"still-too-early"]),
            error("CLUSTERDOWN The cluster is down and only accepts read commands")
        );
        assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"original"));

        runtime.cluster_bus_tick(23_100);
        assert!(runtime.take_cluster_topology_change());
        assert_info(runtime, &["cluster_state:ok"]);
        assert_eq!(run(runtime, &[b"SET", LEFT, b"after-recovery"]), ok());
        assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"after-recovery"));
    }
}

#[test]
fn readonly_replica_obeys_primary_quorum_and_explicit_read_availability_policy() {
    let (_, mut replica) = static_replica();
    sync_static_replica(&mut replica);
    assert_eq!(run(&mut replica, &[b"READONLY"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
    replica.cluster_bus_tick(1_000);
    replica.cluster_bus_tick(2_000);
    // Keep this replica's own primary healthy while the other primary is
    // unreachable. A replica plus its parent still supplies only one vote.
    replica.cluster_bus_on_message(IPS[0], primary_heartbeat(0), 18_000);
    let _ = replica.take_cluster_topology_change();
    replica.cluster_bus_tick(18_001);
    assert!(replica.take_cluster_topology_change());
    assert_eq!(
        run(&mut replica, &[b"GET", LEFT]),
        error("CLUSTERDOWN The cluster is down")
    );
    assert_eq!(
        run(
            &mut replica,
            &[b"CONFIG", b"SET", b"cluster-require-full-coverage", b"no"]
        ),
        ok()
    );
    assert_eq!(
        run(&mut replica, &[b"GET", LEFT]),
        error("CLUSTERDOWN The cluster is down")
    );
    assert_eq!(
        run(
            &mut replica,
            &[b"CONFIG", b"SET", b"cluster-allow-reads-when-down", b"yes"]
        ),
        ok()
    );
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
    assert_eq!(
        run(&mut replica, &[b"SET", LEFT, b"must-not-run"]),
        error("CLUSTERDOWN The cluster is down and only accepts read commands")
    );
    assert_eq!(
        replica.blocked_cluster_redirect(&[LEFT.to_vec()], true),
        Some(error("CLUSTERDOWN The cluster is down"))
    );
}

#[test]
fn redirects_execute_only_on_the_owner_and_preserve_local_datasets() {
    let (_, mut nodes) = two_primaries();
    assert_eq!(
        run(&mut nodes[0], &[b"CLUSTER", b"KEYSLOT", LEFT]),
        RespFrame::Integer(i64::from(LEFT_SLOT))
    );
    assert_eq!(
        run(&mut nodes[0], &[b"CLUSTER", b"KEYSLOT", RIGHT]),
        RespFrame::Integer(i64::from(RIGHT_SLOT))
    );
    assert_eq!(
        follow_redirect(&mut nodes, 1, &[b"SET", LEFT, b"left-value"]),
        (0, LEFT_SLOT, ok())
    );
    assert_eq!(
        follow_redirect(&mut nodes, 0, &[b"SET", RIGHT, b"right-value"]),
        (1, RIGHT_SLOT, ok())
    );
    assert_eq!(
        follow_redirect(&mut nodes, 1, &[b"GET", LEFT]),
        (0, LEFT_SLOT, bulk(b"left-value"))
    );
    assert_eq!(
        follow_redirect(&mut nodes, 0, &[b"GET", RIGHT]),
        (1, RIGHT_SLOT, bulk(b"right-value"))
    );
    for (index, key) in [LEFT, RIGHT].into_iter().enumerate() {
        assert_eq!(run(&mut nodes[index], &[b"DBSIZE"]), RespFrame::Integer(1));
        assert_eq!(
            run(&mut nodes[index], &[b"KEYS", b"*"]),
            RespFrame::Array(Some(vec![bulk(key)]))
        );
    }
    assert_eq!(
        run(&mut nodes[0], &[b"MSET", RIGHT, b"wrong", LEFT, b"wrong"]),
        error(CROSSSLOT)
    );
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), bulk(b"left-value"));
    assert_eq!(run(&mut nodes[1], &[b"GET", RIGHT]), bulk(b"right-value"));
}

#[test]
fn discovery_reports_complete_topology_in_resp2_and_resp3() {
    let (_, mut nodes) = two_primaries();
    for (local, runtime) in nodes.iter_mut().enumerate() {
        assert_eq!(
            run(runtime, &[b"CLUSTER", b"MYSHARDID"]),
            bulk(IDS[local].as_bytes())
        );
        for protocol in [b"2".as_slice(), b"3"] {
            let hello = run(runtime, &[b"HELLO", protocol]);
            assert!(!matches!(hello, RespFrame::Error(_)), "{hello:?}");
            assert_info(
                runtime,
                &[
                    "cluster_state:ok",
                    "cluster_slots_assigned:16384",
                    "cluster_slots_ok:16384",
                    "cluster_known_nodes:2",
                    "cluster_size:2",
                ],
            );
            let slots = run(runtime, &[b"CLUSTER", b"SLOTS"]);
            let ranges = array(&slots);
            assert_eq!(ranges.len(), 2);
            for (owner, range) in ranges.iter().enumerate() {
                let parts = array(range);
                assert_eq!(parts.len(), 3);
                assert_eq!(parts[0], RespFrame::Integer((owner * 8192) as i64));
                assert_eq!(parts[1], RespFrame::Integer((owner * 8192 + 8191) as i64));
                let node = array(&parts[2]);
                assert_eq!(node.len(), 4);
                assert_eq!(text(&node[0]), IPS[owner]);
                assert_eq!(node[1], RespFrame::Integer(i64::from(PORTS[owner])));
                assert_eq!(text(&node[2]), IDS[owner]);
                if protocol == b"3" {
                    assert!(matches!(&node[3], RespFrame::Map(Some(_))));
                } else {
                    assert!(matches!(&node[3], RespFrame::Array(Some(_))));
                }
                assert_eq!(text(field(&node[3], "hostname")), HOSTNAMES[owner]);
            }
            let shards = run(runtime, &[b"CLUSTER", b"SHARDS"]);
            assert_eq!(array(&shards).len(), 2);
            let mut seen = [false; 2];
            for shard in array(&shards) {
                let shard_nodes = array(field(shard, "nodes"));
                assert_eq!(shard_nodes.len(), 1);
                let node = &shard_nodes[0];
                let owner = IDS
                    .iter()
                    .position(|id| *id == text(field(node, "id")))
                    .unwrap();
                assert!(!seen[owner], "primary appears in two shards");
                seen[owner] = true;
                assert_eq!(
                    array(field(shard, "slots")),
                    &[
                        RespFrame::Integer((owner * 8192) as i64),
                        RespFrame::Integer((owner * 8192 + 8191) as i64),
                    ]
                );
                assert_eq!(text(field(node, "ip")), IPS[owner]);
                assert_eq!(text(field(node, "endpoint")), IPS[owner]);
                assert_eq!(
                    field(node, "port"),
                    &RespFrame::Integer(i64::from(PORTS[owner]))
                );
                assert_eq!(text(field(node, "role")), "master");
                assert_eq!(text(field(node, "health")), "online");
            }
            assert_eq!(seen, [true, true]);
            let node_list = run(runtime, &[b"CLUSTER", b"NODES"]);
            let lines: Vec<_> = text(&node_list).lines().collect();
            assert_eq!(lines.len(), 2);
            for owner in 0..2 {
                let line = lines
                    .iter()
                    .find(|line| line.starts_with(IDS[owner]))
                    .unwrap();
                let fields: Vec<_> = line.split_ascii_whitespace().collect();
                assert_eq!(
                    fields[1],
                    format!(
                        "{}@{},{}",
                        ENDPOINTS[owner],
                        PORTS[owner] + 10000,
                        HOSTNAMES[owner]
                    )
                );
                assert_eq!(
                    fields[2].split(',').any(|flag| flag == "myself"),
                    owner == local
                );
                assert_eq!(
                    fields[7],
                    if owner == local {
                        "connected"
                    } else {
                        "disconnected"
                    }
                );
            }
        }
    }
}

#[test]
fn coverage_and_crossslot_checks_precede_remote_redirects() {
    let (_, mut nodes) = two_primaries();
    assert_eq!(run(&mut nodes[0], &[b"CLUSTER", b"DELSLOTS", b"0"]), ok());
    assert_eq!(
        run(&mut nodes[0], &[b"GET", RIGHT]),
        error("CLUSTERDOWN The cluster is down")
    );
    assert_eq!(
        run(&mut nodes[0], &[b"MGET", RIGHT, LEFT]),
        error(CROSSSLOT)
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[b"CONFIG", b"SET", b"cluster-allow-reads-when-down", b"yes"]
        ),
        ok()
    );
    assert_eq!(run(&mut nodes[0], &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
    assert_eq!(
        run(&mut nodes[0], &[b"SET", RIGHT, b"must-not-run"]),
        error("CLUSTERDOWN The cluster is down and only accepts read commands")
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[b"CONFIG", b"SET", b"cluster-require-full-coverage", b"no"]
        ),
        ok()
    );
    assert_eq!(
        run(&mut nodes[0], &[b"SET", RIGHT, b"not-run"]),
        moved(RIGHT_SLOT, 1)
    );
    assert_eq!(
        run(&mut nodes[1], &[b"GET", RIGHT]),
        RespFrame::BulkString(None)
    );
    assert_info(
        &mut nodes[0],
        &["cluster_state:ok", "cluster_slots_assigned:16383"],
    );
}

#[test]
fn endpoint_preferences_change_redirects_and_discovery_only_after_valid_config() {
    let (_, mut nodes) = two_primaries();
    let runtime = &mut nodes[0];
    let rejected = run(
        runtime,
        &[
            b"CONFIG",
            b"SET",
            b"cluster-preferred-endpoint-type",
            b"hostname",
            b"cluster-allow-replica-migration",
            b"no",
            b"maxmemory",
            b"invalid",
        ],
    );
    assert!(matches!(rejected, RespFrame::Error(_)), "{rejected:?}");
    for (name, expected) in [
        (
            b"cluster-preferred-endpoint-type".as_slice(),
            b"ip".as_slice(),
        ),
        (
            b"cluster-allow-replica-migration".as_slice(),
            b"yes".as_slice(),
        ),
    ] {
        assert_eq!(
            run(runtime, &[b"CONFIG", b"GET", name]),
            RespFrame::Array(Some(vec![bulk(name), bulk(expected)]))
        );
    }
    assert_eq!(run(runtime, &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
    for protocol in [b"2".as_slice(), b"3"] {
        let hello = run(runtime, &[b"HELLO", protocol]);
        assert!(!matches!(hello, RespFrame::Error(_)), "{hello:?}");
        for (preference, endpoint) in [
            ("ip", IPS[1]),
            ("hostname", HOSTNAMES[1]),
            ("unknown-endpoint", ""),
        ] {
            assert_eq!(
                run(
                    runtime,
                    &[
                        b"CONFIG",
                        b"SET",
                        b"cluster-preferred-endpoint-type",
                        preference.as_bytes()
                    ]
                ),
                ok()
            );
            assert_eq!(
                run(runtime, &[b"GET", RIGHT]),
                error(&format!("MOVED {RIGHT_SLOT} {endpoint}:{}", PORTS[1]))
            );
            let slots = run(runtime, &[b"CLUSTER", b"SLOTS"]);
            let node = array(&array(&array(&slots)[1])[2]);
            if preference == "unknown-endpoint" {
                assert_eq!(node[0], RespFrame::BulkString(None));
            } else {
                assert_eq!(node[0], bulk(endpoint.as_bytes()));
            }
            if preference != "ip" {
                assert_eq!(text(field(&node[3], "ip")), IPS[1]);
            }
            if preference != "hostname" {
                assert_eq!(text(field(&node[3], "hostname")), HOSTNAMES[1]);
            }
        }
    }
}

#[test]
fn slot_transfer_requires_an_empty_source_and_survives_restart() {
    let (directories, mut nodes) = two_primaries();
    assert_eq!(run(&mut nodes[0], &[b"SET", LEFT, b"keep"]), ok());
    let path = directories[0].join("nodes.conf");
    let before = std::fs::read(&path).unwrap();
    let slot = LEFT_SLOT.to_string();
    let assign = [
        b"CLUSTER".as_slice(),
        b"SETSLOT",
        slot.as_bytes(),
        b"NODE",
        IDS[1].as_bytes(),
    ];
    assert_eq!(
        run(&mut nodes[0], &assign),
        error(&format!(
            "ERR Can't assign hashslot {LEFT_SLOT} to a different node while I still hold keys for this hash slot."
        ))
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), bulk(b"keep"));
    assert_eq!(run(&mut nodes[0], &[b"DEL", LEFT]), RespFrame::Integer(1));
    // Static topology changes must be published to both participants explicitly.
    for runtime in &mut nodes {
        assert_eq!(run(runtime, &assign), ok());
    }
    assert_eq!(
        follow_redirect(&mut nodes, 0, &[b"SET", LEFT, b"new-owner"]),
        (1, LEFT_SLOT, ok())
    );
    assert_eq!(run(&mut nodes[0], &[b"DBSIZE"]), RespFrame::Integer(0));
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), bulk(b"new-owner"));
    drop(nodes);
    let mut reopened = [
        open_runtime(&directories[0], 0),
        open_runtime(&directories[1], 1),
    ];
    assert_eq!(run(&mut reopened[0], &[b"GET", LEFT]), moved(LEFT_SLOT, 1));
    assert_eq!(
        follow_redirect(&mut reopened, 0, &[b"SET", LEFT, b"after-restart"]),
        (1, LEFT_SLOT, ok())
    );
    assert_eq!(
        run(&mut reopened[0], &[b"SET", OTHER_LEFT, b"still-local"]),
        ok()
    );
    for runtime in &mut reopened {
        assert_info(
            runtime,
            &["cluster_state:ok", "cluster_slots_assigned:16384"],
        );
    }
}

#[test]
fn final_slot_transfer_can_explicitly_retain_an_empty_primary() {
    let directory = directory("last_slot");
    let path = directory.join("nodes.conf");
    let topology = configuration(0)
        .replace("0-8191", "5061")
        .replace("8192-16383", "0-5060 5062-16383");
    std::fs::write(&path, topology).unwrap();
    let mut runtime = open_runtime(&directory, 0);
    let before = std::fs::read(&path).unwrap();
    let transfer = [
        b"CLUSTER".as_slice(),
        b"SETSLOT",
        b"5061",
        b"NODE",
        IDS[1].as_bytes(),
    ];
    assert_eq!(run(&mut runtime, &[b"SET", LEFT, b"held"]), ok());
    assert_eq!(
        run(&mut runtime, &transfer),
        error(
            "ERR Can't assign hashslot 5061 to a different node while I still hold keys for this hash slot."
        )
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(run(&mut runtime, &[b"GET", LEFT]), bulk(b"held"));
    assert_eq!(run(&mut runtime, &[b"DEL", LEFT]), RespFrame::Integer(1));
    assert_eq!(
        run(&mut runtime, &[b"GET", LEFT]),
        RespFrame::BulkString(None)
    );
    assert_eq!(
        run(
            &mut runtime,
            &[b"CONFIG", b"SET", b"cluster-allow-replica-migration", b"no"]
        ),
        ok()
    );
    assert_eq!(run(&mut runtime, &transfer), ok());
    assert_eq!(runtime.replica_sync_target(), None);
    assert_eq!(array(&run(&mut runtime, &[b"ROLE"]))[0], bulk(b"master"));
    assert_eq!(run(&mut runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 1));
    drop(runtime);
    let mut reopened = open_runtime(&directory, 0);
    assert_eq!(reopened.replica_sync_target(), None);
    assert_eq!(array(&run(&mut reopened, &[b"ROLE"]))[0], bulk(b"master"));
    assert_eq!(
        run(&mut reopened, &[b"CLUSTER", b"MYID"]),
        bulk(IDS[0].as_bytes())
    );
    assert_eq!(run(&mut reopened, &[b"GET", LEFT]), moved(LEFT_SLOT, 1));
    assert_info(
        &mut reopened,
        &[
            "cluster_state:ok",
            "cluster_size:1",
            "cluster_known_nodes:2",
            "cluster_slots_assigned:16384",
        ],
    );
}

#[test]
fn final_slot_transfer_reparents_the_entire_shard_and_survives_restart() {
    let dir = directory("last_slot_replica");
    let path = dir.join("nodes.conf");
    let topology = configuration(0)
        .replace("0-8191", "5061")
        .replace("8192-16383", "0-5060 5062-16383")
        .replace(
            "vars currentEpoch",
            &format!(
                "{REPLICA_ID} 127.0.0.3:7302@17302,,shard-id={} slave {} 0 0 0 connected\nvars currentEpoch",
                IDS[0], IDS[0]
            ),
        );
    std::fs::write(&path, topology).unwrap();
    let mut local = open_runtime(&dir, 0);
    let target = IDS[1].as_bytes();
    let transfer = [b"CLUSTER".as_slice(), b"SETSLOT", b"5061", b"NODE", target];
    assert_eq!(
        run(
            &mut local,
            &[b"CLUSTER", b"SETSLOT", b"5061", b"MIGRATING", target]
        ),
        ok()
    );
    assert_eq!(run(&mut local, &transfer), ok());
    assert!(local.take_replica_reconfigure_request());
    assert!(!local.take_replica_reconfigure_request());
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(!saved.contains("[5061"));
    for id in [IDS[0], REPLICA_ID] {
        let line = saved.lines().find(|line| line.starts_with(id)).unwrap();
        assert!(line.contains(&format!("shard-id={}", IDS[1])), "{line}");
        assert_eq!(line.split_whitespace().nth(3), Some(IDS[1]));
    }
    let verify = |rt: &mut Runtime| {
        assert_eq!(
            rt.replica_sync_target(),
            Some((IPS[1].to_owned(), PORTS[1]))
        );
        rt.set_replica_connection_state_at("reconnect", 2);
        assert_eq!(rt.replica_psync_request(), Some(("?".to_owned(), -1)));
        assert!(
            rt.apply_replication_sync_payload("CONTINUE", &[], 3)
                .is_err()
        );
        assert_eq!(array(&run(rt, &[b"ROLE"]))[0], bulk(b"slave"));
        assert_eq!(run(rt, &[b"CLUSTER", b"MYSHARDID"]), bulk(target));
        assert_eq!(run(rt, &[b"GET", LEFT]), moved(LEFT_SLOT, 1));
        assert_info(rt, &["cluster_my_epoch:2", "cluster_slots_assigned:16384"]);
    };
    verify(&mut local);
    drop(local);
    let mut restarted = open_runtime(&dir, 0);
    verify(&mut restarted);
    let mut primary = Runtime::default_strict();
    assert_eq!(run(&mut primary, &[b"SET", LEFT, b"fresh"]), ok());
    restarted
        .apply_replication_sync_payload(
            &format!("FULLRESYNC {} 40", IDS[1]),
            &primary.encoded_rdb_snapshot(4),
            4,
        )
        .unwrap();
    assert_eq!(run(&mut restarted, &[b"READONLY"]), ok());
    assert_eq!(run(&mut restarted, &[b"GET", LEFT]), bulk(b"fresh"));
    restarted.set_replica_connection_state_at("reconnect", 5);
    assert_eq!(
        restarted.replica_psync_request(),
        Some((IDS[1].to_owned(), 41))
    );
}

#[test]
fn forget_and_reset_persist_without_reviving_removed_peers_or_slots() {
    for mode in [b"SOFT".as_slice(), b"HARD"] {
        let (directories, mut nodes) = two_primaries();
        assert_eq!(
            run(&mut nodes[0], &[b"CLUSTER", b"FORGET", IDS[1].as_bytes()]),
            ok()
        );
        assert_eq!(
            run(&mut nodes[0], &[b"GET", RIGHT]),
            error("CLUSTERDOWN Hash slot not served")
        );
        assert_eq!(run(&mut nodes[1], &[b"CLUSTER", b"RESET", mode]), ok());
        let reset_identity = run(&mut nodes[1], &[b"CLUSTER", b"MYID"]);
        if mode == b"SOFT" {
            assert_eq!(reset_identity, bulk(IDS[1].as_bytes()));
        } else {
            assert_ne!(reset_identity, bulk(IDS[1].as_bytes()));
        }
        drop(nodes);
        let mut left = open_runtime(&directories[0], 0);
        let mut right = open_runtime(&directories[1], 1);
        assert_eq!(
            run(&mut left, &[b"CLUSTER", b"MYID"]),
            bulk(IDS[0].as_bytes())
        );
        assert_eq!(run(&mut right, &[b"CLUSTER", b"MYID"]), reset_identity);
        assert_info(
            &mut left,
            &["cluster_known_nodes:1", "cluster_slots_assigned:8192"],
        );
        assert_info(
            &mut right,
            &["cluster_known_nodes:1", "cluster_slots_assigned:0"],
        );
        assert_eq!(
            run(&mut left, &[b"GET", RIGHT]),
            error("CLUSTERDOWN Hash slot not served")
        );
        assert_eq!(
            run(&mut right, &[b"GET", LEFT]),
            error("CLUSTERDOWN Hash slot not served")
        );
        let remaining = run(&mut left, &[b"CLUSTER", b"NODES"]);
        assert!(!text(&remaining).contains(IDS[1]));
        let reset = run(&mut right, &[b"CLUSTER", b"NODES"]);
        assert!(!text(&reset).contains(IDS[0]));
    }
}

#[test]
fn script_and_transaction_admission_prevents_wrong_primary_writes() {
    let (_, mut nodes) = two_primaries();
    let script = b"return redis.call('INCR',KEYS[1])";
    assert_eq!(
        follow_redirect(&mut nodes, 0, &[b"EVAL", script, b"1", RIGHT]),
        (1, RIGHT_SLOT, RespFrame::Integer(1))
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[
                b"EVAL",
                b"local r=redis.pcall('SET',ARGV[1],'wrong'); return r.err",
                b"0",
                RIGHT
            ]
        ),
        bulk(b"ERR Script attempted to access a non local key in a cluster node")
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[
                b"EVAL",
                b"return redis.call('SET',KEYS[1],'wrong')",
                b"2",
                RIGHT,
                LEFT
            ]
        ),
        error(CROSSSLOT)
    );
    assert_eq!(run(&mut nodes[0], &[b"MULTI"]), ok());
    assert_eq!(
        run(&mut nodes[0], &[b"SET", RIGHT, b"wrong"]),
        moved(RIGHT_SLOT, 1)
    );
    assert_eq!(
        run(&mut nodes[0], &[b"EXEC"]),
        error("EXECABORT Transaction discarded because of previous errors.")
    );
    assert_eq!(run(&mut nodes[0], &[b"MULTI"]), ok());
    for key in [LEFT, OTHER_LEFT] {
        assert_eq!(
            run(&mut nodes[0], &[b"SET", key, b"wrong"]),
            RespFrame::SimpleString("QUEUED".to_owned())
        );
    }
    assert_eq!(run(&mut nodes[0], &[b"EXEC"]), error(CROSSSLOT));
    assert_eq!(
        run(&mut nodes[0], &[b"EXEC"]),
        error("ERR EXEC without MULTI")
    );
    assert_eq!(run(&mut nodes[0], &[b"DBSIZE"]), RespFrame::Integer(0));
    assert_eq!(run(&mut nodes[1], &[b"GET", RIGHT]), bulk(b"1"));
    // Failed routing must not leave a poisoned transaction on this connection.
    assert_eq!(run(&mut nodes[0], &[b"MULTI"]), ok());
    for key in [LEFT, b"{bar}:same-slot"] {
        assert_eq!(
            run(&mut nodes[0], &[b"SET", key, b"valid"]),
            RespFrame::SimpleString("QUEUED".to_owned())
        );
    }
    assert_eq!(
        run(&mut nodes[0], &[b"EXEC"]),
        RespFrame::Array(Some(vec![ok(), ok()]))
    );
    assert_eq!(run(&mut nodes[0], &[b"DBSIZE"]), RespFrame::Integer(2));
}

#[test]
fn malformed_topology_preserves_the_file_and_live_identity_until_a_valid_retry() {
    let valid = configuration(0);
    for invalid in [
        valid.replace("8192-16383", "8191-16383"),
        valid.replace(IDS[1], &IDS[0].to_ascii_uppercase()),
        valid.replace("master - 0 0 2", "slave - 0 0 2"),
        valid.replace("127.0.0.2:7301", "127.0.0.2:0"),
    ] {
        let directory = directory("invalid");
        let path = directory.join("nodes.conf");
        std::fs::write(&path, &invalid).unwrap();
        let mut runtime = Runtime::default_strict();
        runtime.set_server_port(PORTS[0]);
        runtime.set_cluster_enabled(true);
        let identity = run(&mut runtime, &[b"CLUSTER", b"MYID"]);
        assert_eq!(
            run(
                &mut runtime,
                &[b"CONFIG", b"SET", b"cluster-require-full-coverage", b"no"]
            ),
            ok()
        );
        assert_eq!(run(&mut runtime, &[b"CLUSTER", b"ADDSLOTS", b"5061"]), ok());
        assert_eq!(run(&mut runtime, &[b"SET", LEFT, b"retained"]), ok());
        assert!(
            runtime.initialize_cluster_config(&directory).is_err(),
            "accepted {invalid}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        assert_eq!(run(&mut runtime, &[b"CLUSTER", b"MYID"]), identity);
        assert_eq!(run(&mut runtime, &[b"GET", LEFT]), bulk(b"retained"));
        assert_info(
            &mut runtime,
            &["cluster_known_nodes:1", "cluster_slots_assigned:1"],
        );
        // A rejected load must release its lock and leave initialization retryable.
        std::fs::write(&path, &valid).unwrap();
        runtime.initialize_cluster_config(&directory).unwrap();
        assert_eq!(
            run(&mut runtime, &[b"CLUSTER", b"MYID"]),
            bulk(IDS[0].as_bytes())
        );
        assert_eq!(run(&mut runtime, &[b"GET", LEFT]), bulk(b"retained"));
        assert_eq!(run(&mut runtime, &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
        assert_info(
            &mut runtime,
            &["cluster_known_nodes:2", "cluster_slots_assigned:16384"],
        );
    }
}

fn begin_slot_migration(nodes: &mut [Runtime; 2]) {
    assert_eq!(
        run(
            &mut nodes[1],
            &[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"IMPORTING",
                IDS[0].as_bytes()
            ],
        ),
        ok()
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[
                b"CLUSTER",
                b"SETSLOT",
                b"5061",
                b"MIGRATING",
                IDS[1].as_bytes()
            ],
        ),
        ok()
    );
}

fn ask(owner: usize) -> RespFrame {
    error(&format!("ASK {LEFT_SLOT} {}", ENDPOINTS[owner]))
}

fn run_bytes(runtime: &mut Runtime, parts: &[&[u8]]) -> RespFrame {
    let request = RespFrame::Array(Some(parts.iter().map(|part| bulk(part)).collect()));
    let reply = runtime.execute_bytes(&request.to_bytes(), 1);
    fr_protocol::parse_frame_with_config(&reply, &fr_protocol::ParserConfig::default())
        .unwrap()
        .frame
}

#[test]
fn migrating_requests_use_ask_or_tryagain_without_partial_writes() {
    let (_, mut nodes) = two_primaries();
    let missing: &[u8] = b"{bar}:missing";
    let another: &[u8] = b"{bar}:another";
    assert_eq!(run(&mut nodes[0], &[b"SET", LEFT, b"original"]), ok());
    begin_slot_migration(&mut nodes);

    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), bulk(b"original"));
    assert_eq!(run(&mut nodes[0], &[b"GET", missing]), ask(1));
    assert_eq!(run(&mut nodes[0], &[b"MGET", missing, another]), ask(1));
    assert_eq!(
        run(&mut nodes[0], &[b"MGET", LEFT, missing]),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[b"MSET", LEFT, b"changed", missing, b"created"]
        ),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert_eq!(
        run(&mut nodes[0], &[b"MGET", missing, RIGHT]),
        error(CROSSSLOT)
    );
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), bulk(b"original"));
    assert_eq!(run(&mut nodes[0], &[b"DBSIZE"]), RespFrame::Integer(1));

    // MIGRATE's destination command carries its own ASKING permission.
    let RespFrame::BulkString(Some(payload)) = run(&mut nodes[0], &[b"DUMP", LEFT]) else {
        panic!("existing key must have a DUMP payload");
    };
    assert_eq!(
        run(&mut nodes[1], &[b"RESTORE-ASKING", LEFT, b"0", &payload]),
        ok()
    );
    assert!(!nodes[1].is_cluster_asking());
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
    assert_eq!(run(&mut nodes[0], &[b"DEL", LEFT]), RespFrame::Integer(1));
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), ask(1));
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), bulk(b"original"));
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
}

#[test]
fn importing_requests_distinguish_duplicate_keys_from_split_multikey_access() {
    let (_, mut nodes) = two_primaries();
    begin_slot_migration(&mut nodes);
    let runtime = &mut nodes[1];
    let first: &[u8] = b"{bar}:first";
    let second: &[u8] = b"{bar}:second";

    assert_eq!(
        run(runtime, &[b"SET", first, b"unasked"]),
        moved(LEFT_SLOT, 0)
    );
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(
        run(runtime, &[b"MSET", first, b"one", second, b"two"]),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert!(!runtime.is_cluster_asking());
    assert_eq!(run(runtime, &[b"DBSIZE"]), RespFrame::Integer(0));

    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(
        run(runtime, &[b"MGET", first, first]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(None),
            RespFrame::BulkString(None)
        ]))
    );
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(
        run(runtime, &[b"MSET", first, b"one", first, b"last"]),
        ok()
    );
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(
        run(runtime, &[b"MGET", first, second]),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"SET", second, b"two"]), ok());
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(
        run(runtime, &[b"MGET", first, second]),
        RespFrame::Array(Some(vec![bulk(b"last"), bulk(b"two")]))
    );
    assert_eq!(run(runtime, &[b"GET", first]), moved(LEFT_SLOT, 0));
}

#[test]
fn asking_is_one_shot_in_both_dispatch_paths_and_isolated_between_sessions() {
    for use_bytes in [false, true] {
        let (_, mut nodes) = two_primaries();
        begin_slot_migration(&mut nodes);
        let runtime = &mut nodes[1];
        let invoke = |runtime: &mut Runtime, parts: &[&[u8]]| {
            if use_bytes {
                run_bytes(runtime, parts)
            } else {
                run(runtime, parts)
            }
        };
        assert_eq!(invoke(runtime, &[b"ASKING"]), ok());
        assert_eq!(
            invoke(runtime, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_owned())
        );
        assert!(!runtime.is_cluster_asking());
        assert_eq!(invoke(runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));

        assert_eq!(invoke(runtime, &[b"ASKING"]), ok());
        assert_eq!(invoke(runtime, &[b"ASKING"]), ok());
        assert!(matches!(
            invoke(runtime, &[b"ASKING", b"extra"]),
            RespFrame::Error(_)
        ));
        assert!(runtime.is_cluster_asking());
        assert_eq!(
            invoke(runtime, &[b"GET", LEFT]),
            RespFrame::BulkString(None)
        );
        assert!(!runtime.is_cluster_asking());

        assert_eq!(invoke(runtime, &[b"ASKING"]), ok());
        assert!(matches!(invoke(runtime, &[b"GET"]), RespFrame::Error(_)));
        assert!(!runtime.is_cluster_asking());
        assert_eq!(invoke(runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));

        assert_eq!(invoke(runtime, &[b"ASKING"]), ok());
        let other = runtime.new_session();
        let asking_client = runtime.swap_session(other);
        assert!(asking_client.is_cluster_asking());
        assert_eq!(invoke(runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
        let ordinary_client = runtime.swap_session(asking_client);
        assert!(!ordinary_client.is_cluster_asking());
        assert_eq!(
            invoke(runtime, &[b"GET", LEFT]),
            RespFrame::BulkString(None)
        );
        assert_eq!(invoke(runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
    }
}

#[test]
fn asking_covers_one_transaction_and_exec_checks_the_complete_imported_keyset() {
    let (_, mut nodes) = two_primaries();
    begin_slot_migration(&mut nodes);
    let runtime = &mut nodes[1];
    let queued = RespFrame::SimpleString("QUEUED".to_owned());

    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"MULTI"]), ok());
    assert_eq!(run(runtime, &[b"SET", LEFT, b"committed"]), queued);
    assert_eq!(run(runtime, &[b"GET", LEFT]), queued);
    assert!(runtime.is_cluster_asking());
    assert_eq!(
        run(runtime, &[b"EXEC"]),
        RespFrame::Array(Some(vec![ok(), bulk(b"committed")]))
    );
    assert!(!runtime.is_cluster_asking());
    assert_eq!(run(runtime, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));

    // Individually these commands are legal; the whole unit spans two distinct
    // imported keys, one of which has not arrived, so neither write may run.
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"MULTI"]), ok());
    assert_eq!(run(runtime, &[b"SET", LEFT, b"wrong"]), queued);
    assert_eq!(
        run(runtime, &[b"SET", b"{bar}:not-arrived", b"wrong"]),
        queued
    );
    assert_eq!(
        run(runtime, &[b"EXEC"]),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert!(!runtime.is_cluster_asking());
    assert_eq!(run(runtime, &[b"EXEC"]), error("ERR EXEC without MULTI"));
    assert_eq!(run(runtime, &[b"DBSIZE"]), RespFrame::Integer(1));

    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"MULTI"]), ok());
    assert_eq!(run(runtime, &[b"SET", LEFT, b"wrong"]), queued);
    assert_eq!(run(runtime, &[b"SET", RIGHT, b"wrong"]), queued);
    assert_eq!(run(runtime, &[b"EXEC"]), error(CROSSSLOT));
    assert!(!runtime.is_cluster_asking());
    assert_eq!(run(runtime, &[b"GET", RIGHT]), RespFrame::BulkString(None));

    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"MULTI"]), ok());
    assert_eq!(run(runtime, &[b"GET", LEFT]), queued);
    assert_eq!(run(runtime, &[b"DISCARD"]), ok());
    assert!(!runtime.is_cluster_asking());
    assert_eq!(run(runtime, &[b"ASKING"]), ok());
    assert_eq!(run(runtime, &[b"GET", LEFT]), bulk(b"committed"));
}

#[test]
fn scripts_inherit_asking_and_reject_unstable_dynamic_keys_before_effects() {
    let (_, mut nodes) = two_primaries();
    begin_slot_migration(&mut nodes);
    let script = b"redis.call('SET',KEYS[1],ARGV[1]); return redis.call('GET',KEYS[1])";
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(
        run(
            &mut nodes[1],
            &[b"EVAL", script, b"1", LEFT, b"script-value"]
        ),
        bulk(b"script-value")
    );
    assert!(!nodes[1].is_cluster_asking());
    assert_eq!(
        run(&mut nodes[1], &[b"EVAL", script, b"1", LEFT, b"wrong"]),
        moved(LEFT_SLOT, 0)
    );
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(
        run(
            &mut nodes[1],
            &[b"EVAL", script, b"2", LEFT, b"{bar}:missing", b"wrong"]
        ),
        error("TRYAGAIN Multiple keys request during rehashing of slot")
    );
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(
        run(
            &mut nodes[1],
            &[
                b"EVAL",
                b"local r=redis.pcall('MGET',ARGV[1],ARGV[2]); return r.err",
                b"0",
                LEFT,
                b"{bar}:missing"
            ],
        ),
        bulk(b"ERR Script attempted to access a non local key in a cluster node")
    );
    assert_eq!(
        run(
            &mut nodes[0],
            &[
                b"EVAL",
                b"local r=redis.pcall('SET',ARGV[1],'wrong'); return r.err",
                b"0",
                LEFT
            ],
        ),
        bulk(b"ERR Script attempted to access a non local key in a cluster node")
    );
    assert_eq!(run(&mut nodes[0], &[b"DBSIZE"]), RespFrame::Integer(0));
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), bulk(b"script-value"));
}

#[test]
fn open_migration_survives_restart_and_final_ownership_clears_transient_routing() {
    let (directories, mut nodes) = two_primaries();
    begin_slot_migration(&mut nodes);
    drop(nodes);
    let mut nodes = [
        open_runtime(&directories[0], 0),
        open_runtime(&directories[1], 1),
    ];
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), ask(1));
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
    assert_eq!(run(&mut nodes[1], &[b"ASKING"]), ok());
    assert_eq!(run(&mut nodes[1], &[b"SET", LEFT, b"received"]), ok());
    // Complete the receiving side first, as redis-cli's reshard flow does.
    for owner in [1, 0] {
        assert_eq!(
            run(
                &mut nodes[owner],
                &[b"CLUSTER", b"SETSLOT", b"5061", b"NODE", IDS[1].as_bytes()]
            ),
            ok()
        );
        let description = run(&mut nodes[owner], &[b"CLUSTER", b"NODES"]);
        assert!(!text(&description).contains("[5061"));
    }
    assert_eq!(run(&mut nodes[0], &[b"GET", LEFT]), moved(LEFT_SLOT, 1));
    assert_eq!(run(&mut nodes[1], &[b"GET", LEFT]), bulk(b"received"));
    drop(nodes);
    let mut reopened = [
        open_runtime(&directories[0], 0),
        open_runtime(&directories[1], 1),
    ];
    assert_eq!(
        follow_redirect(&mut reopened, 0, &[b"SET", LEFT, b"after-finalization"]),
        (1, LEFT_SLOT, ok())
    );
    assert_eq!(
        run(&mut reopened[1], &[b"GET", LEFT]),
        bulk(b"after-finalization")
    );
}

#[test]
fn static_replica_startup_and_fullresync_preserve_role_and_discovery() {
    let (directory, mut replica) = static_replica();
    assert_eq!(
        replica.replica_sync_target(),
        Some((IPS[0].to_owned(), PORTS[0]))
    );
    let role = run(&mut replica, &[b"ROLE"]);
    assert_eq!(
        &array(&role)[..3],
        &[
            bulk(b"slave"),
            bulk(IPS[0].as_bytes()),
            RespFrame::Integer(i64::from(PORTS[0]))
        ]
    );
    assert_info(
        &mut replica,
        &[
            "cluster_state:ok",
            "cluster_known_nodes:3",
            "cluster_size:2",
            "cluster_slots_assigned:16384",
            "cluster_my_epoch:1",
        ],
    );
    assert_eq!(
        run(&mut replica, &[b"CLUSTER", b"MYID"]),
        bulk(REPLICA_ID.as_bytes())
    );
    assert_eq!(
        run(&mut replica, &[b"CLUSTER", b"MYSHARDID"]),
        bulk(IDS[0].as_bytes())
    );
    let before_nodes = run(&mut replica, &[b"CLUSTER", b"NODES"]);
    assert!(text(&before_nodes).contains(&format!("myself,slave {} 0 0 1 connected", IDS[0])));
    let before_slots = run(&mut replica, &[b"CLUSTER", b"SLOTS"]);
    assert!(
        array(&before_slots)
            .iter()
            .all(|range| array(range).len() == 3)
    );

    sync_static_replica(&mut replica);
    assert_eq!(replica.replication_primary_offset().0, 256);
    assert!(replica.replica_sync_target().is_none());
    assert_eq!(run(&mut replica, &[b"CLUSTER", b"NODES"]), before_nodes);
    assert_eq!(
        run(&mut replica, &[b"CLUSTER", b"MYID"]),
        bulk(REPLICA_ID.as_bytes())
    );
    assert_eq!(
        run(&mut replica, &[b"CLUSTER", b"MYSHARDID"]),
        bulk(IDS[0].as_bytes())
    );
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
    assert_eq!(run(&mut replica, &[b"READONLY"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));

    for protocol in [b"2".as_slice(), b"3"] {
        assert!(!matches!(
            run(&mut replica, &[b"HELLO", protocol]),
            RespFrame::Error(_)
        ));
        let slots = run(&mut replica, &[b"CLUSTER", b"SLOTS"]);
        let left = array(&array(&slots)[0]);
        assert_eq!(left.len(), 4);
        assert_eq!(array(&left[3])[2], bulk(REPLICA_ID.as_bytes()));
        assert_eq!(array(&array(&slots)[1]).len(), 3);
        let shards = run(&mut replica, &[b"CLUSTER", b"SHARDS"]);
        assert_eq!(array(&shards).len(), 2);
        let left_nodes = array(field(&array(&shards)[0], "nodes"));
        assert_eq!(left_nodes.len(), 2);
        let local = left_nodes
            .iter()
            .find(|node| text(field(node, "id")) == REPLICA_ID)
            .unwrap();
        assert_eq!(text(field(local, "role")), "replica");
        assert_eq!(text(field(local, "health")), "online");
        assert_eq!(field(local, "replication-offset"), &RespFrame::Integer(256));
    }
    replica.set_replica_connection_state("connecting");
    let slots = run(&mut replica, &[b"CLUSTER", b"SLOTS"]);
    assert_eq!(
        array(&array(&slots)[0]).len(),
        3,
        "disconnected replicas stop being advertised for reads"
    );
    let shards = run(&mut replica, &[b"CLUSTER", b"SHARDS"]);
    let nodes = array(field(&array(&shards)[0], "nodes"));
    let local = nodes
        .iter()
        .find(|node| text(field(node, "id")) == REPLICA_ID)
        .unwrap();
    assert_eq!(text(field(local, "health")), "loading");

    drop(replica);
    let mut reopened = open_static_replica(&directory);
    assert_eq!(
        reopened.replica_sync_target(),
        Some((IPS[0].to_owned(), PORTS[0]))
    );
    assert_eq!(run(&mut reopened, &[b"CLUSTER", b"NODES"]), before_nodes);
    assert_eq!(run(&mut reopened, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
}

#[test]
fn static_replica_readonly_routes_reads_and_isolates_sessions_in_both_dispatch_paths() {
    for use_bytes in [false, true] {
        let (_, mut replica) = static_replica();
        sync_static_replica(&mut replica);
        let invoke = |runtime: &mut Runtime, parts: &[&[u8]]| {
            if use_bytes {
                run_bytes(runtime, parts)
            } else {
                run(runtime, parts)
            }
        };
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
        assert_eq!(invoke(&mut replica, &[b"READONLY"]), ok());
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
        assert_eq!(
            invoke(&mut replica, &[b"MGET", LEFT, SECOND_LEFT]),
            RespFrame::Array(Some(vec![bulk(b"left-value"), bulk(b"second-value")]))
        );
        assert_eq!(invoke(&mut replica, &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
        assert_eq!(
            invoke(&mut replica, &[b"MGET", LEFT, RIGHT]),
            error(CROSSSLOT)
        );
        assert_eq!(
            invoke(&mut replica, &[b"MGET", LEFT, OTHER_LEFT]),
            error(CROSSSLOT)
        );
        assert_eq!(
            invoke(&mut replica, &[b"SET", LEFT, b"wrong"]),
            moved(LEFT_SLOT, 0)
        );
        assert_eq!(
            invoke(&mut replica, &[b"SPUBLISH", LEFT, b"message"]),
            moved(LEFT_SLOT, 0)
        );
        assert_eq!(
            invoke(&mut replica, &[b"SSUBSCRIBE", LEFT]),
            moved(LEFT_SLOT, 0)
        );
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));

        let ordinary = replica.new_session();
        let readonly = replica.swap_session(ordinary);
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
        assert_eq!(invoke(&mut replica, &[b"READWRITE"]), ok());
        let ordinary = replica.swap_session(readonly);
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
        assert_eq!(invoke(&mut replica, &[b"READWRITE"]), ok());
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
        replica.swap_session(ordinary);
        assert_eq!(invoke(&mut replica, &[b"GET", LEFT]), moved(LEFT_SLOT, 0));
    }
}

#[test]
fn static_replica_readonly_scripts_and_functions_use_parent_slot_permissions() {
    let (_, mut replica) = static_replica();
    sync_static_replica(&mut replica);
    let read = b"return redis.call('GET',KEYS[1])";
    assert_eq!(
        run(&mut replica, &[b"EVAL_RO", read, b"1", LEFT]),
        moved(LEFT_SLOT, 0)
    );
    assert_eq!(
        run(&mut replica, &[b"FCALL_RO", b"read_parent", b"1", LEFT]),
        moved(LEFT_SLOT, 0)
    );
    assert_eq!(run(&mut replica, &[b"READONLY"]), ok());
    for script_command in [b"EVAL_RO".as_slice(), b"EVAL"] {
        let script = if script_command == b"EVAL" {
            b"#!lua flags=no-writes\nreturn redis.call('GET',KEYS[1])".as_slice()
        } else {
            read
        };
        assert_eq!(
            run(&mut replica, &[script_command, script, b"1", LEFT]),
            bulk(b"left-value")
        );
        assert_eq!(
            run(&mut replica, &[script_command, script, b"1", RIGHT]),
            moved(RIGHT_SLOT, 1)
        );
        assert_eq!(
            run(&mut replica, &[script_command, script, b"2", LEFT, RIGHT]),
            error(CROSSSLOT)
        );
    }
    for function_command in [b"FCALL_RO".as_slice(), b"FCALL"] {
        assert_eq!(
            run(
                &mut replica,
                &[function_command, b"read_parent", b"1", LEFT]
            ),
            bulk(b"left-value")
        );
        assert_eq!(
            run(
                &mut replica,
                &[function_command, b"read_parent", b"1", RIGHT]
            ),
            moved(RIGHT_SLOT, 1)
        );
    }
    // Undeclared keys are checked by the inner script dispatcher as well.
    assert_eq!(
        run(
            &mut replica,
            &[b"EVAL_RO", b"return redis.call('GET',ARGV[1])", b"0", LEFT]
        ),
        bulk(b"left-value")
    );
    assert_eq!(
        run(
            &mut replica,
            &[
                b"EVAL_RO",
                b"return redis.pcall('GET',ARGV[1]).err",
                b"0",
                RIGHT
            ]
        ),
        bulk(b"ERR Script attempted to access a non local key in a cluster node")
    );
    let write = run(
        &mut replica,
        &[
            b"EVAL_RO",
            b"return redis.call('SET',KEYS[1],'wrong')",
            b"1",
            LEFT,
        ],
    );
    assert!(
        matches!(&write, RespFrame::Error(message) if message.contains("Write commands are not allowed from read-only scripts")),
        "{write:?}"
    );
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
    assert_eq!(run(&mut replica, &[b"READWRITE"]), ok());
    assert_eq!(
        run(
            &mut replica,
            &[
                b"EVAL_RO",
                b"return redis.pcall('GET',ARGV[1]).err",
                b"0",
                LEFT
            ]
        ),
        bulk(b"ERR Script attempted to access a non local key in a cluster node")
    );
}

#[test]
fn static_replica_readonly_exec_admits_one_parent_slot_and_uses_aggregate_flags() {
    let (_, mut replica) = static_replica();
    sync_static_replica(&mut replica);
    assert_eq!(run(&mut replica, &[b"READONLY"]), ok());
    let queued = RespFrame::SimpleString("QUEUED".to_owned());
    assert_eq!(run(&mut replica, &[b"MULTI"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), queued);
    assert_eq!(
        run(&mut replica, &[b"FCALL_RO", b"read_parent", b"1", LEFT]),
        queued
    );
    assert_eq!(
        run(
            &mut replica,
            &[
                b"EVAL_RO",
                b"return redis.call('GET',KEYS[1])",
                b"1",
                SECOND_LEFT
            ]
        ),
        queued
    );
    assert_eq!(
        run(&mut replica, &[b"EXEC"]),
        RespFrame::Array(Some(vec![
            bulk(b"left-value"),
            bulk(b"left-value"),
            bulk(b"second-value")
        ]))
    );

    assert_eq!(run(&mut replica, &[b"MULTI"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), queued);
    assert_eq!(run(&mut replica, &[b"GET", OTHER_LEFT]), queued);
    assert_eq!(run(&mut replica, &[b"EXEC"]), error(CROSSSLOT));
    assert_eq!(run(&mut replica, &[b"MULTI"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", RIGHT]), moved(RIGHT_SLOT, 1));
    assert_eq!(
        run(&mut replica, &[b"EXEC"]),
        error("EXECABORT Transaction discarded because of previous errors.")
    );

    // The cluster routing rule must prevent writes even when the ordinary
    // replica-write policy is disabled and a write was queued successfully.
    assert_eq!(
        run(
            &mut replica,
            &[b"CONFIG", b"SET", b"replica-read-only", b"no"]
        ),
        ok()
    );
    assert_eq!(run(&mut replica, &[b"MULTI"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), queued);
    assert_eq!(run(&mut replica, &[b"FLUSHDB"]), queued);
    assert_eq!(run(&mut replica, &[b"EXEC"]), moved(LEFT_SLOT, 0));
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
}

#[test]
fn static_replica_psync_failover_cannot_split_runtime_and_cluster_roles() {
    let (directory, mut replica) = static_replica();
    sync_static_replica(&mut replica);
    let before_nodes = run(&mut replica, &[b"CLUSTER", b"NODES"]);
    let before_config = std::fs::read(directory.join("nodes.conf")).unwrap();
    assert_eq!(
        run(
            &mut replica,
            &[b"PSYNC", IDS[0].as_bytes(), b"257", b"FAILOVER"]
        ),
        error("ERR PSYNC FAILOVER is not supported in cluster mode")
    );
    assert_eq!(array(&run(&mut replica, &[b"ROLE"]))[0], bulk(b"slave"));
    assert_eq!(run(&mut replica, &[b"CLUSTER", b"NODES"]), before_nodes);
    assert_eq!(
        std::fs::read(directory.join("nodes.conf")).unwrap(),
        before_config
    );
    assert_eq!(replica.replication_primary_offset().0, 256);
    assert_eq!(run(&mut replica, &[b"READONLY"]), ok());
    assert_eq!(run(&mut replica, &[b"GET", LEFT]), bulk(b"left-value"));
}

#[test]
fn queued_cluster_replicate_and_reset_update_runtime_and_persisted_roles() {
    let (directories, [mut local, mut primary]) = two_primaries();
    let queued = RespFrame::SimpleString("QUEUED".to_owned());
    // An empty primary can become a replica after releasing its slots.
    assert_eq!(run(&mut local, &[b"CLUSTER", b"FLUSHSLOTS"]), ok());
    assert_eq!(run(&mut local, &[b"MULTI"]), ok());
    assert_eq!(
        run(&mut local, &[b"CLUSTER", b"REPLICATE", IDS[1].as_bytes()]),
        queued
    );
    assert_eq!(
        run(&mut local, &[b"EXEC"]),
        RespFrame::Array(Some(vec![ok()]))
    );
    assert_eq!(
        local.replica_sync_target(),
        Some((IPS[1].to_owned(), PORTS[1]))
    );
    assert_eq!(array(&run(&mut local, &[b"ROLE"]))[0], bulk(b"slave"));
    assert!(text(&run(&mut local, &[b"INFO", b"replication"])).contains("role:slave\r\n"));
    assert_eq!(
        run(&mut local, &[b"CLUSTER", b"MYSHARDID"]),
        bulk(IDS[1].as_bytes())
    );

    // EXEC must publish the new parent, not only mutate the in-memory Store.
    drop(local);
    let mut local = open_runtime(&directories[0], 0);
    assert_eq!(
        local.replica_sync_target(),
        Some((IPS[1].to_owned(), PORTS[1]))
    );
    let description = run(&mut local, &[b"CLUSTER", b"NODES"]);
    assert!(text(&description).contains(&format!("myself,slave {} ", IDS[1])));

    assert_eq!(run(&mut primary, &[b"SET", RIGHT, b"replicated"]), ok());
    local
        .apply_replication_sync_payload(
            &format!("FULLRESYNC {} 256", IDS[1]),
            &primary.encoded_rdb_snapshot(1),
            1,
        )
        .unwrap();
    assert_eq!(run(&mut local, &[b"DBSIZE"]), RespFrame::Integer(1));
    assert_eq!(run(&mut local, &[b"MULTI"]), ok());
    assert_eq!(run(&mut local, &[b"CLUSTER", b"RESET", b"SOFT"]), queued);
    assert_eq!(
        run(&mut local, &[b"EXEC"]),
        RespFrame::Array(Some(vec![ok()]))
    );
    assert!(local.replica_sync_target().is_none());
    assert_eq!(array(&run(&mut local, &[b"ROLE"]))[0], bulk(b"master"));
    assert!(text(&run(&mut local, &[b"INFO", b"replication"])).contains("role:master\r\n"));
    assert_eq!(run(&mut local, &[b"DBSIZE"]), RespFrame::Integer(0));
    assert_eq!(
        run(&mut local, &[b"CLUSTER", b"MYID"]),
        bulk(IDS[0].as_bytes())
    );

    // A child with the pre-reset history must receive the emptied snapshot.
    // CONTINUE would leave its old keys alive after the parent flushed them.
    let downstream = local.new_session();
    let admin = local.swap_session(downstream);
    let resync = run(&mut local, &[b"PSYNC", IDS[1].as_bytes(), b"257"]);
    assert!(
        matches!(&resync, RespFrame::SimpleString(reply) if reply.starts_with("FULLRESYNC ")),
        "{resync:?}"
    );
    local.swap_session(admin);

    drop(local);
    let mut reopened = open_runtime(&directories[0], 0);
    assert!(reopened.replica_sync_target().is_none());
    assert_eq!(array(&run(&mut reopened, &[b"ROLE"]))[0], bulk(b"master"));
    let nodes = run(&mut reopened, &[b"CLUSTER", b"NODES"]);
    assert_eq!(text(&nodes).lines().count(), 1);
    assert!(text(&nodes).contains("myself,master -"));
    assert_eq!(run(&mut reopened, &[b"DBSIZE"]), RespFrame::Integer(0));
}
