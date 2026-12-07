use fr_command::{CommandError, dispatch_argv};
use fr_protocol::RespFrame;
use fr_store::{ClusterPeer, Store};

fn cluster_disabled_error() -> CommandError {
    CommandError::Custom("ERR This instance has cluster support disabled".to_string())
}

#[test]
fn test_cluster_keyslot() {
    let mut store = Store::new();
    store.cluster_enabled = true;
    let out = dispatch_argv(
        &[b"CLUSTER".to_vec(), b"KEYSLOT".to_vec(), b"hello".to_vec()],
        &mut store,
        0,
    )
    .unwrap();

    // Hash of "hello" is 866
    assert_eq!(out, RespFrame::Integer(866));
}

#[test]
fn test_cluster_keyslot_hashtag() {
    let mut store = Store::new();
    store.cluster_enabled = true;
    let out = dispatch_argv(
        &[
            b"CLUSTER".to_vec(),
            b"KEYSLOT".to_vec(),
            b"{foo}bar".to_vec(),
        ],
        &mut store,
        0,
    )
    .unwrap();

    // Hash of "{foo}bar" is just the hash of "foo" = 12182
    assert_eq!(out, RespFrame::Integer(12182));
}

#[test]
fn test_cluster_getkeysinslot_and_countkeysinslot() {
    let mut store = Store::new();
    store.cluster_enabled = true;

    // The keys "foo" and "{foo}bar" will both hash to slot 12182
    dispatch_argv(
        &[b"SET".to_vec(), b"foo".to_vec(), b"val".to_vec()],
        &mut store,
        0,
    )
    .unwrap();
    dispatch_argv(
        &[b"SET".to_vec(), b"{foo}bar".to_vec(), b"val".to_vec()],
        &mut store,
        0,
    )
    .unwrap();

    // 1. COUNTKEYSINSLOT
    let out = dispatch_argv(
        &[
            b"CLUSTER".to_vec(),
            b"COUNTKEYSINSLOT".to_vec(),
            b"12182".to_vec(),
        ],
        &mut store,
        0,
    )
    .unwrap();
    assert_eq!(out, RespFrame::Integer(2));

    // 2. GETKEYSINSLOT count 1
    let out = dispatch_argv(
        &[
            b"CLUSTER".to_vec(),
            b"GETKEYSINSLOT".to_vec(),
            b"12182".to_vec(),
            b"1".to_vec(),
        ],
        &mut store,
        0,
    )
    .unwrap();

    match out {
        RespFrame::Array(Some(arr)) => {
            assert_eq!(arr.len(), 1);
        }
        other => assert_eq!(other, RespFrame::Array(Some(Vec::new()))),
    }

    // 3. GETKEYSINSLOT count 10
    let out = dispatch_argv(
        &[
            b"CLUSTER".to_vec(),
            b"GETKEYSINSLOT".to_vec(),
            b"12182".to_vec(),
            b"10".to_vec(),
        ],
        &mut store,
        0,
    )
    .unwrap();

    match out {
        RespFrame::Array(Some(arr)) => {
            assert_eq!(arr.len(), 2);
        }
        other => assert_eq!(other, RespFrame::Array(Some(Vec::new()))),
    }
}

#[test]
fn test_cluster_setslot_forms_return_cluster_disabled_when_off() {
    let mut store = Store::new();

    for argv in [
        vec![
            b"CLUSTER".to_vec(),
            b"SETSLOT".to_vec(),
            b"42".to_vec(),
            b"STABLE".to_vec(),
        ],
        vec![
            b"CLUSTER".to_vec(),
            b"SETSLOT".to_vec(),
            b"42".to_vec(),
            b"NODE".to_vec(),
            b"07c37dfeb2352e0b575fe7d96032e8c29a662a44".to_vec(),
        ],
        vec![
            b"CLUSTER".to_vec(),
            b"SETSLOT".to_vec(),
            b"42".to_vec(),
            b"MIGRATING".to_vec(),
            b"07c37dfeb2352e0b575fe7d96032e8c29a662a44".to_vec(),
        ],
        vec![
            b"CLUSTER".to_vec(),
            b"SETSLOT".to_vec(),
            b"42".to_vec(),
            b"IMPORTING".to_vec(),
            b"07c37dfeb2352e0b575fe7d96032e8c29a662a44".to_vec(),
        ],
    ] {
        let err = dispatch_argv(&argv, &mut store, 0).unwrap_err();
        assert_eq!(err, cluster_disabled_error(), "argv={argv:?}");
    }
}

#[test]
fn test_cluster_failover_force_takeover_returns_cluster_disabled_when_off() {
    let mut store = Store::new();

    for argv in [
        vec![
            b"CLUSTER".to_vec(),
            b"FAILOVER".to_vec(),
            b"FORCE".to_vec(),
            b"TAKEOVER".to_vec(),
        ],
        vec![
            b"CLUSTER".to_vec(),
            b"FAILOVER".to_vec(),
            b"TAKEOVER".to_vec(),
            b"FORCE".to_vec(),
        ],
    ] {
        let err = dispatch_argv(&argv, &mut store, 0).unwrap_err();
        assert_eq!(err, cluster_disabled_error(), "argv={argv:?}");
    }
}

fn cluster_command(store: &mut Store, args: &[&[u8]]) -> Result<RespFrame, CommandError> {
    dispatch_argv(
        &args.iter().map(|arg| arg.to_vec()).collect::<Vec<_>>(),
        store,
        1,
    )
}

fn replica_topology() -> Store {
    let mut store = Store::new();
    store.cluster_enabled = true;
    store.cluster_node_id = "b".repeat(40);
    store.cluster_node_ip = "127.0.0.1".to_string();
    store.server_port = 7001;
    store.cluster_shard_id = "1".repeat(40);
    store.cluster_replica_of = Some("a".repeat(40));
    store.cluster_replication_offset = 100;
    for peer in [
        ClusterPeer {
            node_id: "a".repeat(40),
            shard_id: "1".repeat(40),
            ip: "127.0.0.1".to_string(),
            port: 7000,
            bus_port: 17000,
            config_epoch: 7,
            slots: [0, 1, 2, 100].into_iter().collect(),
            ..ClusterPeer::default()
        },
        ClusterPeer {
            node_id: "c".repeat(40),
            shard_id: "1".repeat(40),
            replica_of: Some("a".repeat(40)),
            ip: "127.0.0.1".to_string(),
            port: 7002,
            bus_port: 17002,
            ..ClusterPeer::default()
        },
        ClusterPeer {
            node_id: "d".repeat(40),
            shard_id: "2".repeat(40),
            ip: "127.0.0.1".to_string(),
            port: 7003,
            bus_port: 17003,
            config_epoch: 9,
            slots: [500].into_iter().collect(),
            ..ClusterPeer::default()
        },
    ] {
        store.cluster_peers.insert(peer.node_id.clone(), peer);
    }
    store
}

fn array(frame: &RespFrame) -> &[RespFrame] {
    match frame {
        RespFrame::Array(Some(items)) => items,
        other => panic!("expected array, got {other:?}"),
    }
}

fn field<'a>(frame: &'a RespFrame, name: &[u8]) -> &'a RespFrame {
    let key = RespFrame::BulkString(Some(name.to_vec()));
    match frame {
        RespFrame::Map(Some(fields)) => &fields.iter().find(|(name, _)| *name == key).unwrap().1,
        RespFrame::Array(Some(fields)) => fields
            .as_chunks::<2>()
            .0
            .iter()
            .find(|pair| pair[0] == key)
            .map(|pair| &pair[1])
            .unwrap(),
        other => panic!("expected map or RESP2 map array, got {other:?}"),
    }
}

#[test]
fn cluster_replica_discovery_groups_nodes_by_primary_and_requires_sync_evidence() {
    for resp3 in [false, true] {
        let mut store = replica_topology();
        store.dispatch_client_ctx.resp_protocol_version = if resp3 { 3 } else { 2 };
        let primary = "a".repeat(40);
        let local = "b".repeat(40);
        let unsynced = "c".repeat(40);
        let nodes = cluster_command(&mut store, &[b"CLUSTER", b"NODES"]).unwrap();
        let RespFrame::BulkString(Some(nodes)) = nodes else {
            panic!("expected NODES text");
        };
        let nodes = String::from_utf8(nodes).unwrap();
        assert!(nodes.contains(&format!(
            "{local} 127.0.0.1:7001@17001 myself,slave {primary} 0 0 7 connected\n"
        )));
        assert!(nodes.contains(&format!(
            "{primary} 127.0.0.1:7000@17000 master - 0 0 7 disconnected 0-2 100\n"
        )));
        assert!(nodes.contains(&format!(
            "{unsynced} 127.0.0.1:7002@17002 slave {primary} 0 0 7 disconnected\n"
        )));
        let RespFrame::BulkString(Some(info)) =
            cluster_command(&mut store, &[b"CLUSTER", b"INFO"]).unwrap()
        else {
            panic!("expected INFO text");
        };
        let info = String::from_utf8(info).unwrap();
        assert!(info.contains("cluster_size:2\r\n"));
        assert!(info.contains("cluster_known_nodes:4\r\n"));
        assert!(info.contains("cluster_my_epoch:7\r\n"));

        let replicas =
            cluster_command(&mut store, &[b"CLUSTER", b"REPLICAS", primary.as_bytes()]).unwrap();
        assert_eq!(array(&replicas).len(), 2);
        assert_eq!(
            replicas,
            cluster_command(&mut store, &[b"CLUSTER", b"SLAVES", primary.as_bytes()]).unwrap()
        );
        assert_eq!(
            cluster_command(&mut store, &[b"CLUSTER", b"REPLICAS", local.as_bytes()]),
            Err(CommandError::Custom(
                "ERR The specified node is not a master".to_string()
            ))
        );

        let slots = cluster_command(&mut store, &[b"CLUSTER", b"SLOTS"]).unwrap();
        let ranges = array(&slots);
        assert_eq!(ranges.len(), 3);
        for range in &ranges[..2] {
            let range = array(range);
            assert_eq!(
                range.len(),
                4,
                "only the synced local replica is advertised"
            );
            assert_eq!(
                array(&range[2])[2],
                RespFrame::BulkString(Some(primary.as_bytes().to_vec()))
            );
            assert_eq!(
                array(&range[3])[2],
                RespFrame::BulkString(Some(local.as_bytes().to_vec()))
            );
        }
        assert_eq!(array(&ranges[2]).len(), 3, "another shard has no replicas");

        let shards = cluster_command(&mut store, &[b"CLUSTER", b"SHARDS"]).unwrap();
        let shards = array(&shards);
        assert_eq!(shards.len(), 2, "replicas do not create independent shards");
        assert_eq!(
            field(&shards[0], b"slots"),
            &RespFrame::Array(Some(vec![
                RespFrame::Integer(0),
                RespFrame::Integer(2),
                RespFrame::Integer(100),
                RespFrame::Integer(100),
            ]))
        );
        let nodes = array(field(&shards[0], b"nodes"));
        assert_eq!(nodes.len(), 3);
        assert_eq!(
            field(&nodes[0], b"role"),
            &RespFrame::BulkString(Some(b"master".to_vec()))
        );
        assert_eq!(
            field(&nodes[1], b"role"),
            &RespFrame::BulkString(Some(b"replica".to_vec()))
        );
        assert_eq!(
            field(&nodes[1], b"replication-offset"),
            &RespFrame::Integer(100)
        );
        assert_eq!(
            field(&nodes[1], b"health"),
            &RespFrame::BulkString(Some(b"online".to_vec()))
        );
        assert_eq!(
            field(&nodes[2], b"health"),
            &RespFrame::BulkString(Some(b"loading".to_vec()))
        );

        store
            .cluster_peers
            .get_mut(&unsynced)
            .unwrap()
            .replication_offset = 80;
        let slots = cluster_command(&mut store, &[b"CLUSTER", b"SLOTS"]).unwrap();
        assert_eq!(array(&array(&slots)[0]).len(), 5);
        store.cluster_replication_offset = 0;
        let slots = cluster_command(&mut store, &[b"CLUSTER", b"SLOTS"]).unwrap();
        let range = array(&array(&slots)[0]);
        assert_eq!(range.len(), 4);
        assert_eq!(
            array(&range[3])[2],
            RespFrame::BulkString(Some(unsynced.into_bytes()))
        );
    }
}

#[test]
fn cluster_replicate_validates_roles_and_keeps_existing_replica_data_until_sync() {
    let mut store = replica_topology();
    let primary = "a".repeat(40);
    let target = "d".repeat(40);
    let other_replica = "c".repeat(40);
    cluster_command(&mut store, &[b"SET", b"retained", b"before-sync"]).unwrap();
    assert_eq!(
        cluster_command(
            &mut store,
            &[b"CLUSTER", b"REPLICATE", other_replica.as_bytes()]
        ),
        Err(CommandError::Custom(
            "ERR I can only replicate a master, not a replica.".to_string()
        ))
    );
    assert_eq!(store.cluster_replica_of.as_deref(), Some(primary.as_str()));
    cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", primary.as_bytes()]).unwrap();
    assert_eq!(
        store.cluster_replication_offset, 100,
        "same-parent REPLICATE preserves sync state"
    );
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", target.as_bytes()]).unwrap(),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(store.cluster_replica_of.as_deref(), Some(target.as_str()));
    assert_eq!(store.cluster_shard_id, "2".repeat(40));
    assert_eq!(store.cluster_replication_offset, 0);
    assert_eq!(
        cluster_command(&mut store, &[b"GET", b"retained"]).unwrap(),
        RespFrame::BulkString(Some(b"before-sync".to_vec()))
    );
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"FORGET", target.as_bytes()]),
        Err(CommandError::Custom(
            "ERR Can't forget my master!".to_string()
        ))
    );
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"FORGET", primary.as_bytes()]),
        Err(CommandError::Custom(
            "ERR Forget this node's replicas before forgetting their master".to_string()
        ))
    );
    cluster_command(
        &mut store,
        &[b"CLUSTER", b"FORGET", other_replica.as_bytes()],
    )
    .unwrap();
    cluster_command(&mut store, &[b"CLUSTER", b"FORGET", primary.as_bytes()]).unwrap();
    assert!(!store.cluster_peers.contains_key(&primary));

    store.cluster_replica_of = None;
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", target.as_bytes()]),
        Err(CommandError::Custom(
            "ERR To set a master the node must be empty and without assigned slots.".to_string()
        ))
    );
    store.flushdb();
    store.cluster_assigned_slots.insert(700);
    assert!(cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", target.as_bytes()]).is_err());
    assert!(store.cluster_replica_of.is_none());
    store.cluster_assigned_slots.clear();
    let child = ClusterPeer {
        node_id: other_replica.clone(),
        shard_id: store.cluster_shard_id.clone(),
        replica_of: Some(store.cluster_node_id.clone()),
        ..ClusterPeer::default()
    };
    store.cluster_peers.insert(child.node_id.clone(), child);
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", target.as_bytes()]),
        Err(CommandError::Custom(
            "ERR Reconfigure this node's replicas before changing its master".to_string()
        ))
    );
    assert!(store.cluster_replica_of.is_none());
    cluster_command(
        &mut store,
        &[b"CLUSTER", b"FORGET", other_replica.as_bytes()],
    )
    .unwrap();
    cluster_command(&mut store, &[b"CLUSTER", b"REPLICATE", target.as_bytes()]).unwrap();
    assert_eq!(store.cluster_replica_of, Some(target));
}

#[test]
fn cluster_replica_reset_flushes_data_and_preserves_soft_identity() {
    for hard in [false, true] {
        let mut store = replica_topology();
        let node_id = store.cluster_node_id.clone();
        let shard_id = store.cluster_shard_id.clone();
        store.cluster_current_epoch = 9;
        store.cluster_my_config_epoch = 5;
        cluster_command(&mut store, &[b"SET", b"replicated", b"value"]).unwrap();
        cluster_command(
            &mut store,
            &[b"CLUSTER", b"RESET", if hard { b"HARD" } else { b"SOFT" }],
        )
        .unwrap();
        assert!(store.cluster_replica_of.is_none());
        assert!(store.cluster_peers.is_empty());
        assert_eq!(store.dbsize_in_db(0), 0);
        assert_eq!(store.cluster_replication_offset, 0);
        if hard {
            assert_ne!(store.cluster_node_id, node_id);
            assert_ne!(store.cluster_shard_id, shard_id);
            assert_eq!(store.cluster_current_epoch, 0);
            assert_eq!(store.cluster_my_config_epoch, 0);
        } else {
            assert_eq!(store.cluster_node_id, node_id);
            assert_eq!(store.cluster_shard_id, shard_id);
            assert_eq!(store.cluster_current_epoch, 9);
            assert_eq!(store.cluster_my_config_epoch, 5);
        }
    }
}

#[test]
fn cluster_slot_administration_refuses_replica_ownership() {
    let mut store = replica_topology();
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"SETSLOT", b"invalid", b"STABLE"]),
        Err(CommandError::Custom(
            "ERR Please use SETSLOT only with masters.".to_string()
        ))
    );
    assert_eq!(
        cluster_command(&mut store, &[b"CLUSTER", b"ADDSLOTS", b"1000"]),
        Err(CommandError::Custom(
            "ERR Please use ADDSLOTS only with masters.".to_string()
        ))
    );
    assert_eq!(
        cluster_command(
            &mut store,
            &[b"CLUSTER", b"ADDSLOTSRANGE", b"1000", b"1100"]
        ),
        Err(CommandError::Custom(
            "ERR Please use ADDSLOTSRANGE only with masters.".to_string()
        ))
    );
    assert!(store.cluster_assigned_slots.is_empty());
    store.cluster_replica_of = None;
    store.cluster_assigned_slots.insert(1000);
    let replica = "c".repeat(40);
    for (slot, action) in [
        (b"1000".as_slice(), b"MIGRATING".as_slice()),
        (b"500", b"IMPORTING"),
        (b"1000", b"NODE"),
    ] {
        assert_eq!(
            cluster_command(
                &mut store,
                &[b"CLUSTER", b"SETSLOT", slot, action, replica.as_bytes()]
            ),
            Err(CommandError::Custom(
                "ERR Target node is not a master".to_string()
            ))
        );
    }
    assert_eq!(
        store.cluster_slot_owner(1000),
        Some(store.cluster_node_id.as_str())
    );
    assert!(store.cluster_migrating_slots_to.is_empty());
    assert!(store.cluster_importing_slots_from.is_empty());
}

#[test]
fn cluster_script_readonly_replica_reads_only_its_primary_slots() {
    let mut store = replica_topology();
    store.cluster_require_full_coverage = false;
    let key = b"{local}:key";
    let foreign = b"{foreign}:key";
    let local_slot = fr_store::crc16_slot(key);
    let foreign_slot = fr_store::crc16_slot(foreign);
    assert_ne!(local_slot, foreign_slot);
    store
        .cluster_peers
        .get_mut(&"a".repeat(40))
        .unwrap()
        .slots
        .insert(local_slot);
    store
        .cluster_peers
        .get_mut(&"d".repeat(40))
        .unwrap()
        .slots
        .insert(foreign_slot);
    cluster_command(&mut store, &[b"SET", key, b"value"]).unwrap();
    store.script_nesting_level = 1;
    let nonlocal = CommandError::Custom(
        "ERR Script attempted to access a non local key in a cluster node".to_string(),
    );
    assert_eq!(
        cluster_command(&mut store, &[b"GET", key]),
        Err(nonlocal.clone())
    );
    store.cluster_command_readonly = true;
    assert_eq!(
        cluster_command(&mut store, &[b"GET", key]).unwrap(),
        RespFrame::BulkString(Some(b"value".to_vec()))
    );
    assert_eq!(
        cluster_command(&mut store, &[b"GET", foreign]),
        Err(nonlocal.clone())
    );
    assert_eq!(
        cluster_command(&mut store, &[b"SET", key, b"changed"]),
        Err(nonlocal.clone())
    );
    assert_eq!(
        cluster_command(&mut store, &[b"SPUBLISH", key, b"message"]),
        Err(nonlocal)
    );
    assert_eq!(
        cluster_command(&mut store, &[b"GET", key]).unwrap(),
        RespFrame::BulkString(Some(b"value".to_vec()))
    );
}
