//! Integration tests for AOF persistence round-trip: execute commands, save AOF,
//! create fresh runtime, load AOF, verify data survived.

use std::path::{Path, PathBuf};

use fr_persist::{AofRecord, PersistError, RdbEntry, RdbValue};
use fr_protocol::RespFrame;
use fr_runtime::Runtime;

fn command(parts: &[&[u8]]) -> RespFrame {
    RespFrame::Array(Some(
        parts
            .iter()
            .map(|part| RespFrame::BulkString(Some((*part).to_vec())))
            .collect(),
    ))
}

fn temp_aof_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("frankenredis_test");
    std::fs::create_dir_all(&dir).ok();
    dir.join(format!("{name}.aof"))
}

fn setup_runtime_with_aof(name: &str) -> (Runtime, PathBuf) {
    let path = temp_aof_path(name);
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    (rt, path)
}

fn load_fresh_runtime(path: &Path) -> Runtime {
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.to_path_buf());
    let count = rt.load_aof(0);
    assert!(count.is_ok(), "AOF load should succeed");
    rt
}

fn aof_roundtrip_strings() {
    let (mut rt, path) = setup_runtime_with_aof("strings");

    rt.execute_frame(command(&[b"SET", b"key1", b"hello"]), 0);
    rt.execute_frame(command(&[b"SET", b"key2", b"world"]), 0);
    rt.execute_frame(command(&[b"MSET", b"k3", b"v3", b"k4", b"v4"]), 0);
    rt.execute_frame(command(&[b"INCR", b"counter"]), 0);
    rt.execute_frame(command(&[b"INCR", b"counter"]), 0);
    rt.execute_frame(command(&[b"APPEND", b"key1", b" world"]), 0);

    // Save
    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    // Load into fresh runtime
    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"key1"]), 2),
        RespFrame::BulkString(Some(b"hello world".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"key2"]), 2),
        RespFrame::BulkString(Some(b"world".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"k3"]), 2),
        RespFrame::BulkString(Some(b"v3".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"counter"]), 2),
        RespFrame::BulkString(Some(b"2".to_vec()))
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_list() {
    let (mut rt, path) = setup_runtime_with_aof("list");

    rt.execute_frame(command(&[b"RPUSH", b"mylist", b"a", b"b", b"c"]), 0);
    rt.execute_frame(command(&[b"LPUSH", b"mylist", b"z"]), 0);

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"LLEN", b"mylist"]), 2),
        RespFrame::Integer(4)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"LRANGE", b"mylist", b"0", b"-1"]), 2),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"z".to_vec())),
            RespFrame::BulkString(Some(b"a".to_vec())),
            RespFrame::BulkString(Some(b"b".to_vec())),
            RespFrame::BulkString(Some(b"c".to_vec())),
        ]))
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_hash() {
    let (mut rt, path) = setup_runtime_with_aof("hash");

    rt.execute_frame(
        command(&[b"HSET", b"myhash", b"f1", b"v1", b"f2", b"v2"]),
        0,
    );
    rt.execute_frame(command(&[b"HINCRBY", b"myhash", b"count", b"5"]), 0);

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"HGET", b"myhash", b"f1"]), 2),
        RespFrame::BulkString(Some(b"v1".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"HGET", b"myhash", b"count"]), 2),
        RespFrame::BulkString(Some(b"5".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"HLEN", b"myhash"]), 2),
        RespFrame::Integer(3)
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_set_and_sorted_set() {
    let (mut rt, path) = setup_runtime_with_aof("sets");

    rt.execute_frame(command(&[b"SADD", b"myset", b"a", b"b", b"c"]), 0);
    rt.execute_frame(
        command(&[b"ZADD", b"myzset", b"1.5", b"x", b"2.5", b"y"]),
        0,
    );

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"SCARD", b"myset"]), 2),
        RespFrame::Integer(3)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"SISMEMBER", b"myset", b"b"]), 2),
        RespFrame::Integer(1)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"ZCARD", b"myzset"]), 2),
        RespFrame::Integer(2)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"ZSCORE", b"myzset", b"x"]), 2),
        RespFrame::BulkString(Some(b"1.5".to_vec()))
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_stream() {
    let (mut rt, path) = setup_runtime_with_aof("stream");

    rt.execute_frame(
        command(&[b"XADD", b"mystream", b"1-0", b"name", b"Alice"]),
        0,
    );
    rt.execute_frame(command(&[b"XADD", b"mystream", b"2-0", b"name", b"Bob"]), 0);

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"XLEN", b"mystream"]), 2),
        RespFrame::Integer(2)
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_delete_and_overwrite() {
    let (mut rt, path) = setup_runtime_with_aof("delete");

    rt.execute_frame(command(&[b"SET", b"temp", b"will_be_deleted"]), 0);
    rt.execute_frame(command(&[b"SET", b"kept", b"original"]), 0);
    rt.execute_frame(command(&[b"DEL", b"temp"]), 0);
    rt.execute_frame(command(&[b"SET", b"kept", b"overwritten"]), 0);

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    assert_eq!(
        rt2.execute_frame(command(&[b"EXISTS", b"temp"]), 2),
        RespFrame::Integer(0)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"kept"]), 2),
        RespFrame::BulkString(Some(b"overwritten".to_vec()))
    );

    std::fs::remove_file(&path).ok();
}

fn aof_roundtrip_mixed_types() {
    let (mut rt, path) = setup_runtime_with_aof("mixed");

    // Create keys of all major types
    rt.execute_frame(command(&[b"SET", b"str", b"hello"]), 0);
    rt.execute_frame(command(&[b"RPUSH", b"list", b"1", b"2", b"3"]), 0);
    rt.execute_frame(command(&[b"SADD", b"set", b"a", b"b"]), 0);
    rt.execute_frame(command(&[b"HSET", b"hash", b"k", b"v"]), 0);
    rt.execute_frame(command(&[b"ZADD", b"zset", b"1", b"m"]), 0);

    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    let mut rt2 = load_fresh_runtime(&path);

    // Verify all types survived
    assert_eq!(
        rt2.execute_frame(command(&[b"TYPE", b"str"]), 2),
        RespFrame::SimpleString("string".to_string())
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"TYPE", b"list"]), 2),
        RespFrame::SimpleString("list".to_string())
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"TYPE", b"set"]), 2),
        RespFrame::SimpleString("set".to_string())
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"TYPE", b"hash"]), 2),
        RespFrame::SimpleString("hash".to_string())
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"TYPE", b"zset"]), 2),
        RespFrame::SimpleString("zset".to_string())
    );

    // Verify values
    assert_eq!(
        rt2.execute_frame(command(&[b"GET", b"str"]), 2),
        RespFrame::BulkString(Some(b"hello".to_vec()))
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"LLEN", b"list"]), 2),
        RespFrame::Integer(3)
    );
    assert_eq!(
        rt2.execute_frame(command(&[b"SCARD", b"set"]), 2),
        RespFrame::Integer(2)
    );

    std::fs::remove_file(&path).ok();
}

fn aof_empty_save_and_load() {
    let (mut rt, path) = setup_runtime_with_aof("empty");

    // Save empty database
    let save = rt.execute_frame(command(&[b"SAVE"]), 1);
    assert_eq!(save, RespFrame::SimpleString("OK".to_string()));

    // Load should succeed with 0 records
    let mut rt2 = Runtime::default_strict();
    rt2.set_aof_path(path.clone());
    let count = rt2.load_aof(0).unwrap();
    assert_eq!(count, 0);

    // Verify store is empty
    assert_eq!(
        rt2.execute_frame(command(&[b"DBSIZE"]), 1),
        RespFrame::Integer(0)
    );

    std::fs::remove_file(&path).ok();
}

fn expiry_aof_path(name: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    temp_aof_path(&format!("expiry_{name}_{}_{nonce}", std::process::id()))
}

fn aof_record(parts: &[&[u8]]) -> AofRecord {
    AofRecord::from_resp_frame(&command(parts)).expect("valid command record")
}

fn settle_aof_rewrite_at(runtime: &mut Runtime, now_ms: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while runtime.server.aof_rewrite_pid.is_some() || runtime.server.aof_rewrite_scheduled {
        runtime.check_child_processes(now_ms);
        assert!(
            std::time::Instant::now() < deadline,
            "AOF rewrite did not finish"
        );
        if runtime.server.aof_rewrite_pid.is_some() || runtime.server.aof_rewrite_scheduled {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn resp_aof_base_preserves_data_functions_and_incremental_database_context() {
    let dir = expiry_aof_path("resp_base_roundtrip").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    assert_eq!(
        rt.execute_frame(
            command(&[
                b"CONFIG",
                b"SET",
                b"aof-use-rdb-preamble",
                b"no",
                b"aof-disable-auto-gc",
                b"yes",
            ]),
            1000,
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let library = b"#!lua name=aofbase\nredis.register_function('aofbase_get', function(keys, args) return redis.call('GET', keys[1]) end)";
    let setup: &[&[&[u8]]] = &[
        &[b"FUNCTION", b"LOAD", library],
        &[b"SET", b"counter", b"41"],
        &[b"SET", b"binary\0key", b"value\r\n\0\xff"],
        &[b"SET", b"ttl", b"retained", b"PXAT", b"90000"],
        &[b"RPUSH", b"list", b"first", b"second"],
        &[b"HSET", b"hash", b"field", b"value"],
        &[b"SADD", b"set", b"one", b"two"],
        &[b"ZADD", b"zset", b"1.25", b"one", b"2.5", b"two"],
        &[b"PFADD", b"hll", b"one", b"two"],
        &[b"XADD", b"stream", b"1-0", b"field", b"first"],
        &[b"XADD", b"stream", b"2-0", b"field", b"second"],
        &[b"XGROUP", b"CREATE", b"stream", b"group", b"0-0"],
        &[
            b"XREADGROUP",
            b"GROUP",
            b"group",
            b"consumer",
            b"COUNT",
            b"1",
            b"STREAMS",
            b"stream",
            b">",
        ],
        &[
            b"XGROUP",
            b"CREATE",
            b"empty-stream",
            b"group",
            b"0-0",
            b"MKSTREAM",
        ],
        &[b"SELECT", b"3"],
        &[b"SET", b"counter", b"other-database"],
        &[b"RPUSH", b"list", b"db-three"],
    ];
    for argv in setup {
        let reply = rt.execute_frame(command(argv), 1000);
        assert!(!matches!(reply, RespFrame::Error(_)), "{argv:?}: {reply:?}");
    }
    assert_eq!(
        rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
        RespFrame::SimpleString("Background append only file rewriting started".to_string())
    );
    settle_aof_rewrite_at(&mut rt, 1000);
    let manifest = fr_persist::read_aof_manifest_file(&dir.join("appendonly.aof.manifest"))
        .expect("read RESP base manifest");
    let base = manifest.base.expect("published base");
    assert!(base.file_name.ends_with(".base.aof"));
    let bytes = std::fs::read(dir.join(&base.file_name)).expect("read RESP base");
    let records = fr_persist::decode_aof_stream(&bytes).expect("base is RESP commands");
    for expected in [b"FUNCTION".as_slice(), b"XCLAIM", b"PEXPIREAT"] {
        assert!(
            records
                .iter()
                .any(|record| record.argv.first().map(Vec::as_slice) == Some(expected)),
            "missing {expected:?} in RESP base"
        );
    }

    // The base ends in database 3. The first incremental write must explicitly
    // select database 0 even if that was the old append cursor's database.
    assert_eq!(
        rt.execute_frame(command(&[b"SELECT", b"0"]), 1100),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
        RespFrame::Integer(42)
    );
    rt.flush_aof_to_disk(1100);

    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    restored.load_aof(2000).expect("reload RESP base and tail");
    let checks: &[(u32, &[&[u8]])] = &[
        (0, &[b"GET", b"counter"]),
        (0, &[b"GET", b"binary\0key"]),
        (0, &[b"PEXPIRETIME", b"ttl"]),
        (0, &[b"LRANGE", b"list", b"0", b"-1"]),
        (0, &[b"HGET", b"hash", b"field"]),
        (0, &[b"SCARD", b"set"]),
        (0, &[b"SISMEMBER", b"set", b"two"]),
        (0, &[b"ZRANGE", b"zset", b"0", b"-1", b"WITHSCORES"]),
        (0, &[b"PFCOUNT", b"hll"]),
        (0, &[b"XRANGE", b"stream", b"-", b"+"]),
        (0, &[b"XPENDING", b"stream", b"group"]),
        (0, &[b"XINFO", b"GROUPS", b"stream"]),
        (0, &[b"XINFO", b"STREAM", b"empty-stream"]),
        (0, &[b"FCALL", b"aofbase_get", b"1", b"counter"]),
        (3, &[b"GET", b"counter"]),
        (3, &[b"LRANGE", b"list", b"0", b"-1"]),
    ];
    for &(db, argv) in checks {
        let db = db.to_string();
        for runtime in [&mut rt, &mut restored] {
            assert_eq!(
                runtime.execute_frame(command(&[b"SELECT", db.as_bytes()]), 2000),
                RespFrame::SimpleString("OK".to_string())
            );
        }
        let expected = rt.execute_frame(command(argv), 2000);
        assert!(
            !matches!(expected, RespFrame::Error(_)),
            "db {db}, {argv:?}: {expected:?}"
        );
        assert_eq!(
            restored.execute_frame(command(argv), 2000),
            expected,
            "db {db}, {argv:?}"
        );
    }
    restored.execute_frame(command(&[b"SELECT", b"0"]), 2000);
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"42".to_vec()))
    );
}

fn aof_base_format_can_change_between_generations_without_losing_tail_writes() {
    let dir = expiry_aof_path("base_format_switch").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    assert_eq!(
        rt.execute_frame(
            command(&[b"CONFIG", b"SET", b"aof-disable-auto-gc", b"yes"]),
            1000,
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.execute_frame(command(&[b"SET", b"counter", b"41"]), 1000);
    let mut previous_seq = 0;
    for (step, preamble) in [b"no".as_slice(), b"yes", b"no"].into_iter().enumerate() {
        assert_eq!(
            rt.execute_frame(
                command(&[b"CONFIG", b"SET", b"aof-use-rdb-preamble", preamble]),
                1000,
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
            RespFrame::SimpleString("Background append only file rewriting started".to_string())
        );
        settle_aof_rewrite_at(&mut rt, 1000);
        let manifest = fr_persist::read_aof_manifest_file(&dir.join("appendonly.aof.manifest"))
            .expect("read format-switch manifest");
        let base = manifest.base.expect("published base");
        assert!(base.file_seq > previous_seq);
        previous_seq = base.file_seq;
        let bytes = std::fs::read(dir.join(&base.file_name)).expect("read generation base");
        if preamble == b"yes" {
            assert!(base.file_name.ends_with(".base.rdb"));
            assert!(bytes.starts_with(b"REDIS"));
        } else {
            assert!(base.file_name.ends_with(".base.aof"));
            fr_persist::decode_aof_stream(&bytes).expect("RESP generation base");
        }
        let expected = 42 + i64::try_from(step).expect("small test step");
        assert_eq!(
            rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
            RespFrame::Integer(expected)
        );
        rt.flush_aof_to_disk(1100);
        let mut restored = Runtime::default_strict();
        restored.set_aof_path(path.clone());
        restored.load_aof(2000).expect("load switched generation");
        assert_eq!(
            restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
            RespFrame::BulkString(Some(expected.to_string().into_bytes()))
        );
    }
}

#[cfg(unix)]
fn background_aof_rewrite_preserves_live_writes_before_and_after_publication() {
    for preamble in [b"yes".as_slice(), b"no"] {
        let dir = expiry_aof_path("background_rewrite").with_extension("dir");
        std::fs::create_dir_all(&dir).expect("create AOF directory");
        let path = dir.join("appendonly.aof");
        let manifest_path = dir.join("appendonly.aof.manifest");
        let mut rt = Runtime::default_strict();
        rt.set_aof_path(path.clone());
        assert_eq!(
            rt.execute_frame(
                command(&[
                    b"CONFIG",
                    b"SET",
                    b"aof-use-rdb-preamble",
                    preamble,
                    b"appendfsync",
                    b"always",
                    b"auto-aof-rewrite-percentage",
                    b"0",
                    b"save",
                    b"",
                ]),
                1000,
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        for argv in [
            &[b"SET".as_slice(), b"counter", b"41"][..],
            &[b"RPUSH", b"list", b"before"],
            &[b"SELECT", b"3"],
            &[b"SET", b"counter", b"400"],
        ] {
            let reply = rt.execute_frame(command(argv), 1000);
            assert!(!matches!(reply, RespFrame::Error(_)), "{argv:?}: {reply:?}");
        }
        rt.flush_aof_to_disk(1000);
        let original =
            fr_persist::read_aof_manifest_file(&manifest_path).expect("read original generation");
        assert_eq!(
            rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
            RespFrame::SimpleString("Background append only file rewriting started".to_string())
        );
        assert!(rt.server.aof_rewrite_pid.is_some());
        let RespFrame::BulkString(Some(info)) =
            rt.execute_frame(command(&[b"INFO", b"persistence"]), 1000)
        else {
            panic!("expected INFO persistence reply");
        };
        assert!(String::from_utf8_lossy(&info).contains("aof_rewrite_in_progress:1\r\n"));
        assert_eq!(
            rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
            RespFrame::Error(
                "ERR Background append only file rewriting already in progress".to_string()
            )
        );

        // No child-reaping call occurs before these writes. Even if the child
        // has exited, only the parent can replace the bridge manifest.
        assert_eq!(
            rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
            RespFrame::Integer(401)
        );
        rt.execute_frame(command(&[b"SELECT", b"0"]), 1100);
        assert_eq!(
            rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
            RespFrame::Integer(42)
        );
        assert_eq!(
            rt.execute_frame(command(&[b"RPUSH", b"list", b"after"]), 1100),
            RespFrame::Integer(2)
        );
        assert_eq!(
            rt.execute_frame(command(&[b"SET", b"binary\0key", b"value\r\n\0\xff"]), 1100),
            RespFrame::SimpleString("OK".to_string())
        );
        rt.flush_aof_to_disk(1100);
        let bridge =
            fr_persist::read_aof_manifest_file(&manifest_path).expect("read bridge manifest");
        assert_eq!(bridge.base, original.base);
        assert_eq!(bridge.incremental.len(), original.incremental.len() + 1);
        assert!(bridge.curr_incr_file_seq > original.curr_incr_file_seq);

        let assert_restored = |restored: &mut Runtime| {
            for (db, value) in [(b"0".as_slice(), b"42".as_slice()), (b"3", b"401")] {
                assert_eq!(
                    restored.execute_frame(command(&[b"SELECT", db]), 2000),
                    RespFrame::SimpleString("OK".to_string())
                );
                assert_eq!(
                    restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
                    RespFrame::BulkString(Some(value.to_vec())),
                    "a rewrite must neither lose nor replay an increment twice"
                );
            }
            restored.execute_frame(command(&[b"SELECT", b"0"]), 2000);
            assert_eq!(
                restored.execute_frame(command(&[b"LRANGE", b"list", b"0", b"-1"]), 2000),
                RespFrame::Array(Some(vec![
                    RespFrame::BulkString(Some(b"before".to_vec())),
                    RespFrame::BulkString(Some(b"after".to_vec())),
                ]))
            );
            assert_eq!(
                restored.execute_frame(command(&[b"GET", b"binary\0key"]), 2000),
                RespFrame::BulkString(Some(b"value\r\n\0\xff".to_vec()))
            );
        };
        let mut from_bridge = Runtime::default_strict();
        from_bridge.set_aof_path(path.clone());
        from_bridge
            .load_aof(2000)
            .expect("recover bridge generation");
        assert_restored(&mut from_bridge);

        settle_aof_rewrite_at(&mut rt, 1100);
        let compacted =
            fr_persist::read_aof_manifest_file(&manifest_path).expect("read compacted manifest");
        assert_eq!(compacted.incremental.len(), 1);
        assert_eq!(compacted.incremental.last(), bridge.incremental.last());
        assert!(compacted.curr_base_file_seq > original.curr_base_file_seq);
        let RespFrame::BulkString(Some(info)) =
            rt.execute_frame(command(&[b"INFO", b"persistence"]), 1100)
        else {
            panic!("expected INFO persistence reply");
        };
        let info = String::from_utf8_lossy(&info);
        assert!(info.contains("aof_rewrite_in_progress:0\r\n"), "{info}");
        assert!(info.contains("aof_last_bgrewrite_status:ok\r\n"), "{info}");
        let mut from_compacted = Runtime::default_strict();
        from_compacted.set_aof_path(path);
        from_compacted
            .load_aof(2000)
            .expect("recover compacted generation");
        assert_restored(&mut from_compacted);
    }
}

#[cfg(unix)]
fn debug_loadaof_during_rewrite_keeps_the_new_incremental_database_context() {
    let dir = expiry_aof_path("reload_during_rewrite").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    rt.set_enable_debug_command("yes");
    rt.flush_aof_to_disk(1000);
    rt.execute_frame(command(&[b"SELECT", b"2"]), 1000);
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"counter"]), 1000),
        RespFrame::Integer(1)
    );
    rt.flush_aof_to_disk(1000);
    assert_eq!(
        rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
        RespFrame::SimpleString("Background append only file rewriting started".to_string())
    );
    assert!(rt.server.aof_rewrite_pid.is_some());
    assert_eq!(
        rt.execute_frame(command(&[b"DEBUG", b"LOADAOF"]), 1100),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
        RespFrame::Integer(2)
    );
    rt.flush_aof_to_disk(1100);
    settle_aof_rewrite_at(&mut rt, 1100);

    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    restored.load_aof(2000).expect("load rewritten AOF");
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(None),
        "the new incremental must not inherit SELECT from an older replay file"
    );
    restored.execute_frame(command(&[b"SELECT", b"2"]), 2000);
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"2".to_vec()))
    );
}

#[cfg(unix)]
fn recovering_bridge_gives_the_new_incremental_its_own_database_context() {
    let dir = expiry_aof_path("bridge_database_context").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut original = Runtime::default_strict();
    original.set_aof_path(path.clone());
    original.flush_aof_to_disk(1000);
    original.execute_frame(command(&[b"SELECT", b"2"]), 1000);
    assert_eq!(
        original.execute_frame(command(&[b"INCR", b"counter"]), 1000),
        RespFrame::Integer(1)
    );
    original.flush_aof_to_disk(1000);
    assert_eq!(
        original.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
        RespFrame::SimpleString("Background append only file rewriting started".to_string())
    );

    // Recover before the original parent publishes the child's base. The old
    // incremental ends in DB2, but the new incremental has no SELECT yet.
    let mut recovered = Runtime::default_strict();
    recovered.set_aof_path(path.clone());
    recovered.load_aof(1100).expect("load live bridge");
    recovered.execute_frame(command(&[b"SELECT", b"2"]), 1100);
    assert_eq!(
        recovered.execute_frame(command(&[b"INCR", b"counter"]), 1100),
        RespFrame::Integer(2)
    );
    recovered.flush_aof_to_disk(1100);
    settle_aof_rewrite_at(&mut original, 1100);

    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    restored.load_aof(2000).expect("load completed generation");
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(None)
    );
    restored.execute_frame(command(&[b"SELECT", b"2"]), 2000);
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"2".to_vec()))
    );
}

#[cfg(unix)]
fn debug_reload_during_rewrite_rebases_aof_on_the_restored_snapshot() {
    let dir = expiry_aof_path("reload_older_rdb_during_rewrite").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create persistence directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    rt.set_rdb_path(dir.join("dump.rdb"));
    rt.set_enable_debug_command("yes");
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"snapshot", b"old"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"SAVE"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"snapshot", b"new"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
        RespFrame::SimpleString("Background append only file rewriting started".to_string())
    );
    assert!(rt.server.aof_rewrite_pid.is_some());
    assert_eq!(
        rt.execute_frame(command(&[b"DEBUG", b"RELOAD", b"NOSAVE"]), 1100),
        RespFrame::SimpleString("OK".to_string())
    );
    assert!(rt.server.aof_rewrite_pid.is_none());
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"snapshot"]), 1100),
        RespFrame::BulkString(Some(b"old".to_vec()))
    );
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"after-reload", b"present"]), 1100),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1100);

    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    restored.load_aof(2000).expect("load replacement AOF");
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"snapshot"]), 2000),
        RespFrame::BulkString(Some(b"old".to_vec())),
        "completion of an older child must not resurrect the replaced dataset"
    );
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"after-reload"]), 2000),
        RespFrame::BulkString(Some(b"present".to_vec()))
    );
}

#[cfg(unix)]
fn enabling_aof_during_an_offline_rewrite_includes_later_writes() {
    let dir = expiry_aof_path("enable_during_rewrite").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"counter", b"41"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"CONFIG", b"SET", b"appendonly", b"no"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"BGREWRITEAOF"]), 1000),
        RespFrame::SimpleString("Background append only file rewriting started".to_string())
    );
    assert!(rt.server.aof_rewrite_pid.is_some());
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
        RespFrame::Integer(42)
    );
    assert_eq!(
        rt.execute_frame(command(&[b"CONFIG", b"SET", b"appendonly", b"yes"]), 1100),
        RespFrame::SimpleString("OK".to_string())
    );
    assert!(rt.server.aof_rewrite_scheduled);
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"counter"]), 1100),
        RespFrame::Integer(43)
    );
    settle_aof_rewrite_at(&mut rt, 1100);
    rt.flush_aof_to_disk(1100);

    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    restored.load_aof(2000).expect("load reenabled AOF");
    assert_eq!(
        restored.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"43".to_vec())),
        "a base forked with AOF off cannot certify writes made before AOF was reenabled"
    );
}

fn empty_resp_aof_base_is_a_valid_generation() {
    let dir = expiry_aof_path("empty_resp_base").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF directory");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    assert_eq!(
        rt.execute_frame(
            command(&[b"CONFIG", b"SET", b"aof-use-rdb-preamble", b"no"]),
            1000,
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);
    let manifest = fr_persist::read_aof_manifest_file(&dir.join("appendonly.aof.manifest"))
        .expect("read empty RESP manifest");
    let base = manifest.base.expect("published empty base");
    assert!(base.file_name.ends_with(".base.aof"));
    assert!(
        std::fs::read(dir.join(base.file_name))
            .expect("read empty RESP base")
            .is_empty()
    );
    let mut restored = Runtime::default_strict();
    restored.set_aof_path(path);
    assert_eq!(restored.load_aof(2000).expect("load empty RESP base"), 0);
    assert_eq!(
        restored.execute_frame(command(&[b"DBSIZE"]), 2000),
        RespFrame::Integer(0)
    );
}

fn aof_replay_does_not_revive_an_elapsed_counter_as_an_immortal_one() {
    // These writes happened before 1500. Restarting at 2000 must replay the
    // original counter and its TTL, not delete it before INCR recreates it.
    let records = vec![
        aof_record(&[b"SET", b"counter", b"41"]),
        aof_record(&[b"PEXPIREAT", b"counter", b"1500"]),
        aof_record(&[b"INCR", b"counter"]),
    ];
    let path = expiry_aof_path("elapsed_counter");
    fr_persist::write_aof_file(&path, &records).expect("write history");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path);

    assert_eq!(rt.load_aof(2000), Ok(records.len()));
    assert_eq!(rt.aof_records(), records.as_slice());
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(None),
        "the original elapsed TTL must survive the replayed INCR"
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"counter"]), 2000),
        RespFrame::Integer(-2)
    );
}

fn aof_replay_persist_and_keepttl_preserve_historical_values() {
    let records = vec![
        aof_record(&[b"SET", b"counter", b"41"]),
        aof_record(&[b"PEXPIREAT", b"counter", b"1500"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"PERSIST", b"counter"]),
        aof_record(&[b"SET", b"kept", b"old", b"PXAT", b"1500"]),
        aof_record(&[b"SET", b"kept", b"new", b"KEEPTTL"]),
        aof_record(&[b"PERSIST", b"kept"]),
        aof_record(&[b"SET", b"elapsed", b"old", b"PXAT", b"1500"]),
        aof_record(&[b"SET", b"elapsed", b"new", b"KEEPTTL"]),
    ];
    let path = expiry_aof_path("persist_keepttl");
    fr_persist::write_aof_file(&path, &records).expect("write history");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path);

    assert_eq!(rt.load_aof(2000), Ok(records.len()));
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"42".to_vec())),
        "PERSIST must rescue the original incremented value"
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"counter"]), 2000),
        RespFrame::Integer(-1)
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"kept"]), 2000),
        RespFrame::BulkString(Some(b"new".to_vec()))
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"kept"]), 2000),
        RespFrame::Integer(-1)
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"elapsed"]), 2000),
        RespFrame::BulkString(None),
        "KEEPTTL must not silently make an elapsed key persistent"
    );
}

fn elapsed_base_and_tail() -> (Vec<RdbEntry>, Vec<AofRecord>) {
    let entries = vec![
        RdbEntry {
            db: 2,
            key: b"counter".to_vec(),
            value: RdbValue::String(b"41".to_vec()),
            expire_ms: Some(1500),
        },
        RdbEntry {
            db: 2,
            key: b"list".to_vec(),
            value: RdbValue::List(vec![b"first".to_vec()]),
            expire_ms: Some(1500),
        },
        RdbEntry {
            db: 2,
            key: b"elapsed".to_vec(),
            value: RdbValue::String(b"41".to_vec()),
            expire_ms: Some(1500),
        },
    ];
    let records = vec![
        aof_record(&[b"SELECT", b"2"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"RPUSH", b"list", b"second"]),
        aof_record(&[b"PERSIST", b"counter"]),
        aof_record(&[b"PERSIST", b"list"]),
        aof_record(&[b"INCR", b"elapsed"]),
    ];
    (entries, records)
}

fn assert_elapsed_base_was_replayed(rt: &mut Runtime) {
    assert_eq!(
        rt.execute_frame(command(&[b"SELECT", b"2"]), 2000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"42".to_vec())),
        "the elapsed base value is needed by the incremental INCR"
    );
    assert_eq!(
        rt.execute_frame(command(&[b"LRANGE", b"list", b"0", b"-1"]), 2000),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"first".to_vec())),
            RespFrame::BulkString(Some(b"second".to_vec())),
        ])),
        "collection reconstruction must also retain the expired base value"
    );
    for key in [b"counter".as_slice(), b"list".as_slice()] {
        assert_eq!(
            rt.execute_frame(command(&[b"PTTL", key]), 2000),
            RespFrame::Integer(-1)
        );
    }
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"elapsed"]), 2000),
        RespFrame::BulkString(None),
        "normal expiry resumes after all incremental records are applied"
    );
}

fn aof_replay_retains_elapsed_rdb_preamble_values_for_the_tail() {
    let (entries, records) = elapsed_base_and_tail();
    let mut bytes = fr_persist::encode_rdb(&entries, &[]);
    bytes.extend(fr_persist::encode_aof_stream(&records));
    let path = expiry_aof_path("rdb_preamble");
    std::fs::write(&path, bytes).expect("write RDB preamble and RESP tail");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path);

    assert_eq!(rt.load_aof(2000), Ok(entries.len() + records.len()));
    assert_elapsed_base_was_replayed(&mut rt);
}

fn aof_replay_retains_elapsed_multipart_base_across_incremental_files() {
    let (entries, records) = elapsed_base_and_tail();
    let dir = expiry_aof_path("multipart").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create multipart directory");
    std::fs::write(
        dir.join("appendonly.aof.1.base.rdb"),
        fr_persist::encode_rdb(&entries, &[]),
    )
    .expect("write base");
    // The first incremental mutates the elapsed base; the second persists
    // those mutations. Loading must span the entire committed generation.
    fr_persist::write_aof_file(&dir.join("appendonly.aof.1.incr.aof"), &records[..3])
        .expect("write first incremental");
    let mut second_records = vec![aof_record(&[b"SELECT", b"2"])];
    second_records.extend_from_slice(&records[3..]);
    fr_persist::write_aof_file(&dir.join("appendonly.aof.2.incr.aof"), &second_records)
        .expect("write second incremental");
    let manifest = dir.join("appendonly.aof.manifest");
    std::fs::write(
        &manifest,
        "file appendonly.aof.1.base.rdb seq 1 type b\n\
         file appendonly.aof.1.incr.aof seq 1 type i\n\
         file appendonly.aof.2.incr.aof seq 2 type i\n",
    )
    .expect("write manifest");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(manifest);

    assert_eq!(rt.load_aof(2000), Ok(entries.len() + records.len() + 1));
    assert_elapsed_base_was_replayed(&mut rt);
}

fn aof_replay_transaction_mutations_see_the_original_elapsed_value() {
    let records = vec![
        aof_record(&[b"SELECT", b"3"]),
        aof_record(&[b"SET", b"counter", b"40", b"PXAT", b"1500"]),
        aof_record(&[b"MULTI"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"PERSIST", b"counter"]),
        aof_record(&[b"EXEC"]),
    ];
    let path = expiry_aof_path("transaction");
    fr_persist::write_aof_file(&path, &records).expect("write transaction");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path);

    assert_eq!(rt.load_aof(2000), Ok(records.len()));
    assert_eq!(
        rt.execute_frame(command(&[b"SELECT", b"3"]), 2000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"42".to_vec()))
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"counter"]), 2000),
        RespFrame::Integer(-1)
    );
}

fn aof_replay_public_apis_preserve_elapsed_effects_and_recaptured_history() {
    for use_stream in [false, true] {
        let records = vec![
            aof_record(&[b"SET", b"counter", b"41"]),
            aof_record(&[b"PEXPIREAT", b"counter", b"1500"]),
            aof_record(&[b"INCR", b"counter"]),
            aof_record(&[b"PERSIST", b"counter"]),
        ];
        let mut rt = Runtime::default_strict();
        rt.set_aof_path(expiry_aof_path("public_replay"));
        let replies = if use_stream {
            rt.replay_aof_stream(&fr_persist::encode_aof_stream(&records), 2000)
                .expect("decode replay stream")
        } else {
            rt.replay_aof_records(&records, 2000)
        };
        assert_eq!(
            replies,
            vec![
                RespFrame::SimpleString("OK".to_string()),
                RespFrame::Integer(1),
                RespFrame::Integer(42),
                RespFrame::Integer(1),
            ]
        );
        let captured = rt.aof_records().to_vec();
        assert!(
            captured.iter().any(|record| record == &records[1]),
            "the elapsed PEXPIREAT must not be recaptured as DEL"
        );
        let mut restored = Runtime::default_strict();
        let replies = restored.replay_aof_records(&captured, 3000);
        assert!(
            replies
                .iter()
                .all(|reply| !matches!(reply, RespFrame::Error(_))),
            "recaptured history must remain executable: {replies:?}"
        );
        assert_eq!(
            restored.execute_frame(command(&[b"GET", b"counter"]), 3000),
            RespFrame::BulkString(Some(b"42".to_vec()))
        );
    }
}

fn aof_replay_getex_retains_elapsed_deadlines_until_later_persist() {
    let records = vec![
        aof_record(&[b"SET", b"counter", b"41"]),
        aof_record(&[b"GETEX", b"counter", b"PXAT", b"1500"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"GETEX", b"counter", b"PERSIST"]),
    ];
    let mut rt = Runtime::default_strict();
    assert_eq!(
        rt.replay_aof_records(&records, 2000),
        vec![
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::BulkString(Some(b"41".to_vec())),
            RespFrame::Integer(42),
            RespFrame::BulkString(Some(b"42".to_vec())),
        ]
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"counter"]), 2000),
        RespFrame::BulkString(Some(b"42".to_vec()))
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"counter"]), 2000),
        RespFrame::Integer(-1)
    );
}

fn aof_replay_expiry_conditions_compare_original_absolute_deadlines() {
    let records = vec![
        aof_record(&[b"SET", b"counter", b"41", b"PXAT", b"1500"]),
        aof_record(&[b"PEXPIREAT", b"counter", b"1750", b"GT"]),
        aof_record(&[b"PEXPIRETIME", b"counter"]),
        aof_record(&[b"PEXPIREAT", b"counter", b"1600", b"LT"]),
        aof_record(&[b"PEXPIRETIME", b"counter"]),
        aof_record(&[b"PTTL", b"counter"]),
        aof_record(&[b"PERSIST", b"counter"]),
    ];
    let mut rt = Runtime::default_strict();
    assert_eq!(
        rt.replay_aof_records(&records, 2000),
        vec![
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::Integer(1),
            RespFrame::Integer(1750),
            RespFrame::Integer(1),
            RespFrame::Integer(1600),
            RespFrame::Integer(0),
            RespFrame::Integer(1),
        ],
        "GT/LT must compare with the stored deadline, not now plus clamped PTTL"
    );
}

fn aof_replay_does_not_advance_the_supplied_clock_per_record() {
    let records = vec![
        aof_record(&[b"SET", b"counter", b"0"]),
        aof_record(&[b"INCR", b"counter"]),
        aof_record(&[b"SET", b"relative", b"value", b"PX", b"10"]),
    ];
    for mode in 0..3 {
        let mut rt = Runtime::default_strict();
        match mode {
            0 => {
                let path = expiry_aof_path("relative_clock");
                fr_persist::write_aof_file(&path, &records).expect("write history");
                rt.set_aof_path(path);
                assert_eq!(rt.load_aof(2000), Ok(records.len()));
            }
            1 => {
                let replies = rt.replay_aof_records(&records, 2000);
                assert!(replies.iter().all(|r| !matches!(r, RespFrame::Error(_))));
            }
            _ => {
                let replies = rt
                    .replay_aof_stream(&fr_persist::encode_aof_stream(&records), 2000)
                    .expect("decode replay stream");
                assert!(replies.iter().all(|r| !matches!(r, RespFrame::Error(_))));
            }
        }
        assert_eq!(
            rt.execute_frame(command(&[b"PEXPIRETIME", b"relative"]), 2000),
            RespFrame::Integer(2010),
            "record indexes are not elapsed milliseconds (replay mode {mode})"
        );
    }
}

fn aof_replay_failure_restores_live_state_and_normal_expiration() {
    let records = vec![
        aof_record(&[b"SET", b"imported", b"41", b"PXAT", b"1500"]),
        aof_record(&[b"INCR", b"imported"]),
        aof_record(&[b"NOT-A-REDIS-COMMAND"]),
    ];
    let path = expiry_aof_path("failed_replay");
    fr_persist::write_aof_file(&path, &records).expect("write invalid history");
    let source_bytes = std::fs::read(&path).expect("read source history");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"keep", b"safe", b"PXAT", b"3000"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        rt.execute_frame(
            command(&[b"SET", b"elapsed", b"old", b"PXAT", b"1500"]),
            1000
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let original_records = rt.aof_records().to_vec();

    assert_eq!(rt.load_aof(2000), Err(PersistError::InvalidFrame));
    assert_eq!(rt.aof_records(), original_records.as_slice());
    assert_eq!(
        std::fs::read(path).expect("unchanged history"),
        source_bytes
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"keep"]), 2000),
        RespFrame::BulkString(Some(b"safe".to_vec()))
    );
    assert_eq!(
        rt.execute_frame(command(&[b"PTTL", b"keep"]), 2000),
        RespFrame::Integer(1000)
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"elapsed"]), 2000),
        RespFrame::BulkString(None),
        "a failed load must not leave ordinary client expiration disabled"
    );
    assert_eq!(
        rt.execute_frame(command(&[b"GET", b"imported"]), 2000),
        RespFrame::BulkString(None)
    );
}

fn repeated_expiry_options_preserve_final_deadlines_in_aof_and_replication() {
    const NOW: u64 = 1_000_000;
    // The command grammar validates only the last occurrence of an expiry
    // kind. Earlier values can be valid, already elapsed, or even invalid.
    let cases: &[(&[&[u8]], i64)] = &[
        (
            &[
                b"SET", b"set-ex", b"value", b"EX", b"5", b"GET", b"EX", b"10",
            ],
            1_010_000,
        ),
        (
            &[b"SET", b"set-px", b"value", b"PX", b"5000", b"PX", b"10000"],
            1_010_000,
        ),
        (
            &[
                b"SET",
                b"set-exat",
                b"value",
                b"EXAT",
                b"1",
                b"EXAT",
                b"1020",
            ],
            1_020_000,
        ),
        (
            &[
                b"SET",
                b"set-pxat",
                b"value",
                b"PXAT",
                b"1",
                b"PXAT",
                b"1020000",
            ],
            1_020_000,
        ),
        (
            &[b"SET", b"set-invalid", b"value", b"EX", b"EX", b"EX", b"10"],
            1_010_000,
        ),
        (
            &[b"GETEX", b"getex-ex", b"EX", b"5", b"EX", b"10"],
            1_010_000,
        ),
        (
            &[b"GETEX", b"getex-px", b"PX", b"5000", b"PX", b"10000"],
            1_010_000,
        ),
        (
            &[b"GETEX", b"getex-exat", b"EXAT", b"1", b"EXAT", b"1020"],
            1_020_000,
        ),
        (
            &[b"GETEX", b"getex-pxat", b"PXAT", b"1", b"PXAT", b"1020000"],
            1_020_000,
        ),
        (
            &[b"GETEX", b"getex-invalid", b"ex", b"invalid", b"eX", b"10"],
            1_010_000,
        ),
    ];

    for route in ["direct", "transaction", "script"] {
        // Exercise both logical DB 0 backed by a nonzero physical DB and a
        // nonzero logical DB backed by physical DB 0 after SWAPDB.
        for db in [b"0".as_slice(), b"3".as_slice()] {
            let mut source = Runtime::default_strict();
            source.set_aof_path(expiry_aof_path("repeated_options_source"));
            assert_eq!(
                source.execute_frame(command(&[b"SWAPDB", b"0", b"3"]), NOW),
                RespFrame::SimpleString("OK".to_string())
            );
            assert_eq!(
                source.execute_frame(command(&[b"SELECT", db]), NOW),
                RespFrame::SimpleString("OK".to_string())
            );

            for (argv, _) in cases {
                if argv[0] == b"GETEX" {
                    assert_eq!(
                        source.execute_frame(command(&[b"SET", argv[1], b"value"]), NOW),
                        RespFrame::SimpleString("OK".to_string())
                    );
                }
                let reply = match route {
                    "direct" => source.execute_frame(command(argv), NOW),
                    "transaction" => {
                        assert_eq!(
                            source.execute_frame(command(&[b"MULTI"]), NOW),
                            RespFrame::SimpleString("OK".to_string())
                        );
                        assert_eq!(
                            source.execute_frame(
                                command(&[b"SET", b"transaction-marker", b"present"]),
                                NOW,
                            ),
                            RespFrame::SimpleString("QUEUED".to_string())
                        );
                        assert_eq!(
                            source.execute_frame(command(argv), NOW),
                            RespFrame::SimpleString("QUEUED".to_string())
                        );
                        let RespFrame::Array(Some(mut replies)) =
                            source.execute_frame(command(&[b"EXEC"]), NOW)
                        else {
                            panic!("EXEC must return its command replies");
                        };
                        assert_eq!(replies.len(), 2);
                        assert_eq!(replies[0], RespFrame::SimpleString("OK".to_string()));
                        replies.pop().expect("expiry command reply")
                    }
                    "script" => {
                        let mut eval: Vec<&[u8]> = vec![
                            b"EVAL",
                            b"redis.call('SET','script-marker','present'); return redis.call(unpack(ARGV))",
                            b"0",
                        ];
                        eval.extend_from_slice(argv);
                        source.execute_frame(command(&eval), NOW)
                    }
                    _ => unreachable!(),
                };
                assert!(
                    !matches!(reply, RespFrame::Error(_)),
                    "{route}: {argv:?} returned {reply:?}"
                );
            }

            let aof_bytes = source.encoded_aof_stream();
            let replication_bytes = source.encoded_aof_stream_from_offset(0);
            assert_eq!(aof_bytes, replication_bytes);
            let path = expiry_aof_path("repeated_options_replay");
            std::fs::write(&path, aof_bytes).expect("write captured incremental AOF");
            let mut reloaded = Runtime::default_strict();
            reloaded.set_aof_path(path);
            reloaded.load_aof(NOW + 6000).expect("reload captured AOF");

            let mut replica = Runtime::default_strict();
            replica.configure_startup_replica("127.0.0.1", 6380);
            let empty_snapshot = Runtime::default_strict().encoded_rdb_snapshot(NOW);
            replica
                .apply_replication_sync_payload(
                    "FULLRESYNC aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 0",
                    &empty_snapshot,
                    NOW,
                )
                .expect("initialize replica");
            for record in fr_persist::decode_aof_stream(&replication_bytes)
                .expect("decode captured replication stream")
            {
                let reply = replica.execute_replication_frame(&record.to_resp_frame(), NOW + 6000);
                assert!(
                    !matches!(reply, RespFrame::Error(_)),
                    "{route}: replication rejected {:?}: {reply:?}",
                    record.argv
                );
            }

            for (label, runtime) in [
                ("primary", &mut source),
                ("AOF reload", &mut reloaded),
                ("replica", &mut replica),
            ] {
                assert_eq!(
                    runtime.execute_frame(command(&[b"SELECT", db]), NOW + 6000),
                    RespFrame::SimpleString("OK".to_string())
                );
                for (argv, deadline) in cases {
                    assert_eq!(
                        runtime.execute_frame(command(&[b"GET", argv[1]]), NOW + 6000),
                        RespFrame::BulkString(Some(b"value".to_vec())),
                        "{route} {label}: superseded deadline must not expire {:?}",
                        argv[1]
                    );
                    assert_eq!(
                        runtime.execute_frame(command(&[b"PEXPIRETIME", argv[1]]), NOW + 6000),
                        RespFrame::Integer(*deadline),
                        "{route} {label}: final expiry must survive for {:?}",
                        argv[1]
                    );
                }
            }
        }
    }
}

// These snapshots have valid Redis checksums and a valid leading key. The
// corruption is in collection membership, so a successful envelope check must
// not permit a loader to publish the prefix or silently collapse the duplicate.
fn duplicate_plain_collection_snapshot(rdb_type: u8, expire_ms: Option<u64>) -> Vec<u8> {
    let mut bytes = b"REDIS0011\x00\x06staged\x03new".to_vec();
    if let Some(deadline) = expire_ms {
        bytes.push(0xfc);
        bytes.extend_from_slice(&deadline.to_le_bytes());
    }
    bytes.push(rdb_type);
    bytes.extend_from_slice(b"\x07corrupt\x02");
    match rdb_type {
        2 => bytes.extend_from_slice(b"\x01m\x01m"),
        3 => bytes.extend_from_slice(b"\x01m\x011\x01m\x012"),
        5 => {
            for score in [1.0_f64, 2.0_f64] {
                bytes.extend_from_slice(b"\x01m");
                bytes.extend_from_slice(&score.to_le_bytes());
            }
        }
        _ => panic!("unexpected plain collection type"),
    }
    bytes.push(0xff);
    let checksum = fr_persist::crc64_redis(&bytes);
    bytes.extend_from_slice(&checksum.to_le_bytes());
    bytes
}

fn assert_rejected_snapshot_preserved_dataset(runtime: &mut Runtime) {
    assert_eq!(
        runtime.execute_frame(command(&[b"GET", b"keep"]), 2000),
        RespFrame::BulkString(Some(b"safe".to_vec()))
    );
    assert_eq!(
        runtime.execute_frame(command(&[b"PTTL", b"keep"]), 2000),
        RespFrame::Integer(7000)
    );
    assert_eq!(
        runtime.execute_frame(command(&[b"EXISTS", b"staged", b"corrupt", b"tail"]), 2000),
        RespFrame::Integer(0)
    );
}

fn rdb_load_rejects_duplicate_collections_before_publishing_or_expiring_them() {
    for rdb_type in [2, 3, 5] {
        for expire_ms in [None, Some(1500)] {
            let path = expiry_aof_path(&format!("duplicate_rdb_{rdb_type}_{expire_ms:?}"))
                .with_extension("rdb");
            let bytes = duplicate_plain_collection_snapshot(rdb_type, expire_ms);
            std::fs::write(&path, &bytes).expect("write corrupt snapshot");
            let mut runtime = Runtime::default_strict();
            runtime.set_rdb_path(path.clone());
            assert_eq!(
                runtime.execute_frame(
                    command(&[b"SET", b"keep", b"safe", b"PXAT", b"9000"]),
                    1000,
                ),
                RespFrame::SimpleString("OK".to_string())
            );
            let original_records = runtime.aof_records().to_vec();

            assert_eq!(
                runtime.load_rdb(2000),
                Err(PersistError::InvalidFrame),
                "type {rdb_type}, expiry {expire_ms:?}"
            );
            assert_eq!(runtime.aof_records(), original_records.as_slice());
            assert_eq!(std::fs::read(&path).expect("read original snapshot"), bytes);
            assert_rejected_snapshot_preserved_dataset(&mut runtime);
        }
    }
}

fn corrupt_aof_preamble_is_not_published_or_repaired_as_a_torn_tail() {
    for rdb_type in [2, 3, 5] {
        let path = expiry_aof_path(&format!("duplicate_aof_preamble_{rdb_type}"));
        let mut bytes = duplicate_plain_collection_snapshot(rdb_type, None);
        bytes.extend_from_slice(&fr_persist::encode_aof_stream(&[aof_record(&[
            b"SET", b"tail", b"unsafe",
        ])]));
        bytes.extend_from_slice(b"*2\r\n$3\r\nSET\r\n$4\r\n");
        std::fs::write(&path, &bytes).expect("write corrupt preamble and torn tail");

        let mut runtime = Runtime::default_strict();
        runtime.set_aof_path(path.clone());
        assert_eq!(
            runtime.execute_frame(
                command(&[b"CONFIG", b"SET", b"aof-load-truncated", b"yes"]),
                1000,
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            runtime.execute_frame(
                command(&[b"SET", b"keep", b"safe", b"PXAT", b"9000"]),
                1000,
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        let original_records = runtime.aof_records().to_vec();

        assert_eq!(runtime.load_aof(2000), Err(PersistError::InvalidFrame));
        assert_eq!(runtime.aof_records(), original_records.as_slice());
        assert_eq!(
            std::fs::read(&path).expect("read unrepaired source"),
            bytes,
            "an invalid RDB body must not authorize truncating the AOF"
        );
        assert_rejected_snapshot_preserved_dataset(&mut runtime);
    }
}

fn fullresync_rejects_duplicate_collections_without_replacing_replica_history() {
    let original_snapshot = fr_persist::encode_rdb(
        &[RdbEntry {
            db: 0,
            key: b"keep".to_vec(),
            value: RdbValue::String(b"safe".to_vec()),
            expire_ms: Some(9000),
        }],
        &[],
    );
    for rdb_type in [2, 3, 5] {
        let path = expiry_aof_path(&format!("duplicate_fullresync_{rdb_type}"))
            .with_extension("rdb");
        let mut runtime = Runtime::default_strict();
        runtime.set_rdb_path(path.clone());
        assert_eq!(
            runtime.configure_startup_replica("127.0.0.1", 6380),
            RespFrame::SimpleString("OK".to_string())
        );
        runtime
            .apply_replication_sync_payload(
                "FULLRESYNC aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 123",
                &original_snapshot,
                1000,
            )
            .expect("initialize replica with a valid snapshot");
        runtime.set_replica_connection_state("reconnect");
        let original_request = runtime.replica_psync_request();
        assert_eq!(original_request, Some(("a".repeat(40), 124)));
        let original_offset = runtime.replication_primary_offset();
        let original_records = runtime.aof_records().to_vec();

        assert_eq!(
            runtime.apply_replication_sync_payload(
                "FULLRESYNC bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 999",
                &duplicate_plain_collection_snapshot(rdb_type, None),
                2000,
            ),
            Err(PersistError::InvalidFrame)
        );
        assert_eq!(runtime.replica_psync_request(), original_request);
        assert_eq!(runtime.replication_primary_offset(), original_offset);
        assert_eq!(runtime.aof_records(), original_records.as_slice());
        assert_eq!(
            std::fs::read(&path).expect("read retained replica snapshot"),
            original_snapshot
        );
        assert_rejected_snapshot_preserved_dataset(&mut runtime);
    }
}

fn aof_fast_buf_preserves_fifo_order_with_aof_records_and_reload() {
    let (mut rt, path) = setup_runtime_with_aof("fast_buf_fifo_order");
    rt.enable_aof_fast_buf();

    // Before the AOF manifest is initialized (aof_current_seq == 0), fast path declines safely.
    let wire1 = b"*3\r\n$3\r\nset\r\n$3\r\nk:1\r\n$2\r\nv1\r\n";
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:1", b"v1", wire1, 1000),
        None
    );
    // Bootstrap the initial AOF generation via one normal write + flush (sets aof_selected_db = usize::MAX).
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"seed", b"ok"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);
    // A brand-new incremental file has no SELECT context yet (aof_selected_db == usize::MAX),
    // so fast_buf declines until the first normal write establishes `SELECT 0` in the file.
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:1", b"v1", wire1, 1000),
        None
    );
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"seed2", b"ok2"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);

    // First write via borrowed SET fast path (lowercase command verb tests canonicalization).
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:1", b"v1", wire1, 1000),
        Some(())
    );
    // Interleaved regular command via aof_records must flush fast_buf first (strict FIFO).
    assert_eq!(
        rt.execute_frame(command(&[b"APPEND", b"k:1", b":tail"]), 1001),
        RespFrame::Integer(7)
    );
    // While APPEND sits unflushed in aof_records, fast_buf refuses to jump ahead of it.
    let wire2 = b"*3\r\n$3\r\nSET\r\n$3\r\nk:2\r\n$5\r\nhello\r\n";
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:2", b"hello", wire2, 1002),
        None
    );
    rt.flush_aof_to_disk(1002);

    // Once aof_records is flushed, subsequent borrowed SETs take fast_buf cleanly.
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:2", b"hello", wire2, 1003),
        Some(())
    );
    let wire3 = b"*3\r\n$3\r\nSet\r\n$3\r\nk:3\r\n$5\r\nfinal\r\n";
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k:3", b"final", wire3, 1004),
        Some(())
    );
    rt.flush_aof_to_disk(1005);

    let mut reloaded = load_fresh_runtime(&path);
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"seed"]), 2000),
        RespFrame::BulkString(Some(b"ok".to_vec()))
    );
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"seed2"]), 2000),
        RespFrame::BulkString(Some(b"ok2".to_vec()))
    );
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"k:1"]), 2000),
        RespFrame::BulkString(Some(b"v1:tail".to_vec()))
    );
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"k:2"]), 2000),
        RespFrame::BulkString(Some(b"hello".to_vec()))
    );
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"k:3"]), 2000),
        RespFrame::BulkString(Some(b"final".to_vec()))
    );
}

fn aof_fast_buf_preserves_order_when_active_expire_reaps_same_key() {
    let dir = expiry_aof_path("fast_buf_active_expire_race").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF dir");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path.clone());
    rt.enable_aof_fast_buf();

    // Bootstrap AOF generation and establish `SELECT 0` in the active incremental file.
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"seed", b"1"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"k_race", b"ephemeral", b"PX", b"50"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);

    // At t=1500, `k_race` is expired. `execute_plain_set_borrowed_with_aof_fast_buf`
    // runs an active-expire Fast cycle first (emitting `DEL k_race` into `aof_records`),
    // then writes `SET k_race reborn`. The SET MUST land strictly AFTER `DEL k_race`
    // on disk — never before it via `aof_fast_buf`.
    let wire = b"*3\r\n$3\r\nSET\r\n$6\r\nk_race\r\n$6\r\nreborn\r\n";
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"k_race", b"reborn", wire, 1500),
        Some(())
    );
    rt.flush_aof_to_disk(1500);

    let mut reloaded = load_fresh_runtime(&path);
    assert_eq!(
        reloaded.execute_frame(command(&[b"GET", b"k_race"]), 2000),
        RespFrame::BulkString(Some(b"reborn".to_vec())),
        "SET after active-expire of same key must not be inverted behind DEL on AOF replay"
    );
}

fn aof_fast_buf_preserves_replication_offset_and_info_buffer_len() {
    let dir = expiry_aof_path("fast_buf_repl_offset").with_extension("dir");
    std::fs::create_dir_all(&dir).expect("create AOF dir");
    let path = dir.join("appendonly.aof");
    let mut rt = Runtime::default_strict();
    rt.set_aof_path(path);
    rt.enable_aof_fast_buf();

    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"seed", b"1"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);
    assert_eq!(
        rt.execute_frame(command(&[b"SET", b"seed2", b"2"]), 1000),
        RespFrame::SimpleString("OK".to_string())
    );
    rt.flush_aof_to_disk(1000);

    let wire = b"*3\r\n$3\r\nSET\r\n$3\r\nf:1\r\n$4\r\nval1\r\n";
    assert_eq!(
        rt.execute_plain_set_borrowed_with_aof_fast_buf(b"f:1", b"val1", wire, 1001),
        Some(())
    );

    // `INFO persistence` must reflect the staged `aof_fast_buf` bytes before flush.
    let RespFrame::BulkString(Some(info_before)) =
        rt.execute_frame(command(&[b"INFO", b"persistence"]), 1001)
    else {
        panic!("expected INFO persistence bulk reply");
    };
    let info_before_str = String::from_utf8_lossy(&info_before);
    let expected_buf_line = format!("aof_buffer_length:{}\r\n", wire.len());
    assert!(
        info_before_str.contains(&expected_buf_line),
        "expected {expected_buf_line:?} in INFO persistence, got:\n{info_before_str}"
    );

    // Replication offset invariant must stay exact after fast_buf writes.
    assert_eq!(
        rt.aof_base_offset() + rt.encoded_aof_stream().len() as u64,
        rt.replication_primary_offset().0
    );

    rt.flush_aof_to_disk(1002);
    let RespFrame::BulkString(Some(info_after)) =
        rt.execute_frame(command(&[b"INFO", b"persistence"]), 1002)
    else {
        panic!("expected INFO persistence bulk reply");
    };
    assert!(String::from_utf8_lossy(&info_after).contains("aof_buffer_length:0\r\n"));

    // Simulate a replica connecting via PSYNC after fast_buf traffic and verify
    // subsequent replication stream offsets remain exact for partial resync.
    let psync_reply = rt.execute_frame(command(&[b"PSYNC", b"?", b"-1"]), 1003);
    assert!(
        matches!(psync_reply, RespFrame::SimpleString(ref s) if s.starts_with("FULLRESYNC ")),
        "expected FULLRESYNC reply, got {psync_reply:?}"
    );
    let offset_before_incr = rt.replication_primary_offset().0;
    assert_eq!(
        rt.execute_frame(command(&[b"INCR", b"post_repl"]), 1004),
        RespFrame::Integer(1)
    );
    let delta = rt.encoded_aof_stream_from_offset(offset_before_incr);
    let delta_str = String::from_utf8_lossy(&delta);
    assert!(
        delta_str.contains("INCR") && delta_str.contains("post_repl"),
        "expected post-PSYNC INCR in replication stream from offset {offset_before_incr}, got: {delta_str:?}"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let list_only = args.iter().any(|a| a == "--list");
    let exact = args.iter().any(|a| a == "--exact");
    let mut filters = Vec::new();
    let mut skip_next = false;
    for arg in &args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--test-threads" | "--format" | "--color" | "--logfile" | "--skip"
        ) {
            skip_next = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        filters.push(arg.as_str());
    }

    let tests: &[(&str, fn())] = &[
        ("aof_roundtrip_strings", aof_roundtrip_strings),
        ("aof_roundtrip_list", aof_roundtrip_list),
        ("aof_roundtrip_hash", aof_roundtrip_hash),
        (
            "aof_roundtrip_set_and_sorted_set",
            aof_roundtrip_set_and_sorted_set,
        ),
        ("aof_roundtrip_stream", aof_roundtrip_stream),
        (
            "aof_roundtrip_delete_and_overwrite",
            aof_roundtrip_delete_and_overwrite,
        ),
        ("aof_roundtrip_mixed_types", aof_roundtrip_mixed_types),
        ("aof_empty_save_and_load", aof_empty_save_and_load),
        (
            "resp_aof_base_preserves_data_functions_and_incremental_database_context",
            resp_aof_base_preserves_data_functions_and_incremental_database_context,
        ),
        (
            "aof_base_format_can_change_between_generations_without_losing_tail_writes",
            aof_base_format_can_change_between_generations_without_losing_tail_writes,
        ),
        #[cfg(unix)]
        (
            "background_aof_rewrite_preserves_live_writes_before_and_after_publication",
            background_aof_rewrite_preserves_live_writes_before_and_after_publication,
        ),
        #[cfg(unix)]
        (
            "debug_loadaof_during_rewrite_keeps_the_new_incremental_database_context",
            debug_loadaof_during_rewrite_keeps_the_new_incremental_database_context,
        ),
        #[cfg(unix)]
        (
            "recovering_bridge_gives_the_new_incremental_its_own_database_context",
            recovering_bridge_gives_the_new_incremental_its_own_database_context,
        ),
        #[cfg(unix)]
        (
            "debug_reload_during_rewrite_rebases_aof_on_the_restored_snapshot",
            debug_reload_during_rewrite_rebases_aof_on_the_restored_snapshot,
        ),
        #[cfg(unix)]
        (
            "enabling_aof_during_an_offline_rewrite_includes_later_writes",
            enabling_aof_during_an_offline_rewrite_includes_later_writes,
        ),
        (
            "empty_resp_aof_base_is_a_valid_generation",
            empty_resp_aof_base_is_a_valid_generation,
        ),
        (
            "aof_replay_does_not_revive_an_elapsed_counter_as_an_immortal_one",
            aof_replay_does_not_revive_an_elapsed_counter_as_an_immortal_one,
        ),
        (
            "aof_replay_persist_and_keepttl_preserve_historical_values",
            aof_replay_persist_and_keepttl_preserve_historical_values,
        ),
        (
            "aof_replay_retains_elapsed_rdb_preamble_values_for_the_tail",
            aof_replay_retains_elapsed_rdb_preamble_values_for_the_tail,
        ),
        (
            "aof_replay_retains_elapsed_multipart_base_across_incremental_files",
            aof_replay_retains_elapsed_multipart_base_across_incremental_files,
        ),
        (
            "aof_replay_transaction_mutations_see_the_original_elapsed_value",
            aof_replay_transaction_mutations_see_the_original_elapsed_value,
        ),
        (
            "aof_replay_public_apis_preserve_elapsed_effects_and_recaptured_history",
            aof_replay_public_apis_preserve_elapsed_effects_and_recaptured_history,
        ),
        (
            "aof_replay_getex_retains_elapsed_deadlines_until_later_persist",
            aof_replay_getex_retains_elapsed_deadlines_until_later_persist,
        ),
        (
            "aof_replay_expiry_conditions_compare_original_absolute_deadlines",
            aof_replay_expiry_conditions_compare_original_absolute_deadlines,
        ),
        (
            "aof_replay_does_not_advance_the_supplied_clock_per_record",
            aof_replay_does_not_advance_the_supplied_clock_per_record,
        ),
        (
            "aof_replay_failure_restores_live_state_and_normal_expiration",
            aof_replay_failure_restores_live_state_and_normal_expiration,
        ),
        (
            "repeated_expiry_options_preserve_final_deadlines_in_aof_and_replication",
            repeated_expiry_options_preserve_final_deadlines_in_aof_and_replication,
        ),
        (
            "rdb_load_rejects_duplicate_collections_before_publishing_or_expiring_them",
            rdb_load_rejects_duplicate_collections_before_publishing_or_expiring_them,
        ),
        (
            "corrupt_aof_preamble_is_not_published_or_repaired_as_a_torn_tail",
            corrupt_aof_preamble_is_not_published_or_repaired_as_a_torn_tail,
        ),
        (
            "fullresync_rejects_duplicate_collections_without_replacing_replica_history",
            fullresync_rejects_duplicate_collections_without_replacing_replica_history,
        ),
        (
            "aof_fast_buf_preserves_fifo_order_with_aof_records_and_reload",
            aof_fast_buf_preserves_fifo_order_with_aof_records_and_reload,
        ),
        (
            "aof_fast_buf_preserves_order_when_active_expire_reaps_same_key",
            aof_fast_buf_preserves_order_when_active_expire_reaps_same_key,
        ),
        (
            "aof_fast_buf_preserves_replication_offset_and_info_buffer_len",
            aof_fast_buf_preserves_replication_offset_and_info_buffer_len,
        ),
    ];

    let selected: Vec<(&str, fn())> = tests
        .iter()
        .copied()
        .filter(|(name, _)| {
            filters.is_empty()
                || filters
                    .iter()
                    .any(|f| if exact { name == f } else { name.contains(f) })
        })
        .collect();

    if list_only {
        for (name, _) in &selected {
            println!("{name}: test");
        }
        return;
    }

    println!("running {} tests", selected.len());
    for (name, func) in &selected {
        func();
        println!("test {name} ... ok");
    }
    println!(
        "\ntest result: ok. {} passed; 0 failed; 0 ignored; 0 measured; {} filtered out",
        selected.len(),
        tests.len().saturating_sub(selected.len())
    );
}
