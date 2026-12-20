//! Acceptance tests for the fork-free bounded snapshot path and optional
//! external allocator route (#9).
//!
//! Covers:
//! 1. Capture under concurrent writes, expirations, and database changes
//!    (`SELECT`, `SWAPDB`, `FLUSHDB`, `FUNCTION LOAD`), verified by loading
//!    the resulting RDB in pinned Redis 7.2.4 and comparing against the exact
//!    accepted cut.
//! 2. Fork-free bounded `BGREWRITEAOF` (both RDB-preamble and RESP-base) under
//!    concurrent writes, verified by loading the Redis 7 `appendonlydir`
//!    manifest + base + incremental in pinned Redis 7.2.4.
//! 3. Fault injection: insufficient memory budget, cooperative cancellation /
//!    deadline exceeded, interrupted sync, and publication failure — verifying
//!    byte-for-byte preservation of the last good snapshot and zero leaked
//!    temporary buffers or staging files.
//! 4. Portable route (`--no-default-features`, std system allocator, no `fork`)
//!    vs default route (`mimalloc` + `host-fork`): verifying startup refusal of
//!    unavailable `host-fork`, comparing memory, pause latency, and exact
//!    snapshot correctness against pinned Redis 7.2.4.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_eventloop::{CancellationToken, ConnectionWorkBudget};
use fr_protocol::{RespFrame, parse_frame};
use fr_runtime::{Runtime, SnapshotBudget, SnapshotError, SnapshotFault, SnapshotStrategy};
use fr_server::driver::{HostedServerDriver, MemoryTransportEndpoint};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_frankenredis")
}

fn find_pinned_redis_server() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../../legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("../../legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("legacy_redis_code/redis/src/redis-server"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn reserve_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(29100);
    for _ in 0..256 {
        let candidate = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        if candidate < 1024 {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", candidate)) {
            let port = listener.local_addr().expect("local addr").port();
            drop(listener);
            return port;
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .expect("ephemeral bind")
        .local_addr()
        .expect("local addr")
        .port()
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU16 = AtomicU16::new(1);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("{prefix}-{}-{stamp}-{seq}", std::process::id()));
    fs::create_dir_all(&path).expect("create temp dir");
    path
}

fn encode_command(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", parts.len()).into_bytes();
    for part in parts {
        out.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out
}

struct RespClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl RespClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect TCP client");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("set write timeout");
        stream.set_nodelay(true).expect("set nodelay");
        Self {
            stream,
            buf: Vec::with_capacity(4096),
        }
    }

    fn cmd(&mut self, parts: &[&[u8]]) -> RespFrame {
        let encoded = encode_command(parts);
        self.stream.write_all(&encoded).expect("write command");
        self.read_frame()
    }

    fn read_frame(&mut self) -> RespFrame {
        let mut scratch = [0u8; 8192];
        loop {
            match parse_frame(&self.buf) {
                Ok(parsed) => {
                    self.buf.drain(..parsed.consumed);
                    return parsed.frame;
                }
                Err(fr_protocol::RespParseError::Incomplete) => {
                    let n = self.stream.read(&mut scratch).expect("read reply");
                    assert!(n > 0, "unexpected EOF waiting for RESP reply");
                    self.buf.extend_from_slice(&scratch[..n]);
                }
                Err(err) => panic!("invalid RESP reply: {err:?}"),
            }
        }
    }
}

struct ManagedServer {
    child: Child,
    addr: SocketAddr,
    stderr_path: PathBuf,
}

impl ManagedServer {
    fn spawn_frankenredis(dir: &Path, extra_args: &[&str]) -> Self {
        let port = reserve_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket addr");
        let stderr_path = dir.join(format!("frankenredis-{port}.stderr.log"));
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
        let mut cmd = Command::new(bin_path());
        cmd.arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        let child = cmd.spawn().expect("spawn frankenredis");
        let server = Self {
            child,
            addr,
            stderr_path,
        };
        server.wait_ready();
        server
    }

    fn spawn_pinned_redis(redis_bin: &Path, dir: &Path, extra_args: &[&str]) -> Self {
        let port = reserve_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket addr");
        let stderr_path = dir.join(format!("redis-{port}.stderr.log"));
        let stderr_file = fs::File::create(&stderr_path).expect("create redis stderr log");
        let mut cmd = Command::new(redis_bin);
        cmd.arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--save")
            .arg("")
            .arg("--dir")
            .arg(dir)
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        let child = cmd.spawn().expect("spawn pinned redis-server");
        let server = Self {
            child,
            addr,
            stderr_path,
        };
        server.wait_ready();
        server
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(stream) = TcpStream::connect_timeout(&self.addr, Duration::from_millis(50)) {
                drop(stream);
                let mut client = RespClient::connect(self.addr);
                if client.cmd(&[b"PING"]) == RespFrame::SimpleString("PONG".to_string()) {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        let log = fs::read_to_string(&self.stderr_path).unwrap_or_default();
        panic!(
            "server at {} did not become ready in time; stderr:\n{log}",
            self.addr
        );
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_info_fields(client: &mut RespClient, section: &[u8]) -> BTreeMap<String, String> {
    let RespFrame::BulkString(Some(raw)) = client.cmd(&[b"INFO", section]) else {
        panic!("expected BulkString from INFO");
    };
    let text = String::from_utf8_lossy(&raw);
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn wait_for_field_eq(
    client: &mut RespClient,
    section: &[u8],
    field: &str,
    expected: &str,
    timeout: Duration,
) -> BTreeMap<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let fields = parse_info_fields(client, section);
        if fields.get(field).map(String::as_str) == Some(expected) {
            return fields;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for INFO {field} == {expected}; last={fields:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn count_snap_temp_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .expect("read snapshot dir")
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(".frankenredis-snap-"))
        })
        .count()
}

fn read_proc_status_kib(pid: u32, key: &str) -> Option<u64> {
    let content = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let val = rest.split_whitespace().next()?;
            return val.parse::<u64>().ok();
        }
    }
    None
}

fn verify_cut_dataset(client: &mut RespClient, label: &str) {
    // DB 0 checks
    assert_eq!(
        client.cmd(&[b"SELECT", b"0"]),
        RespFrame::SimpleString("OK".to_string()),
        "{label}: SELECT 0"
    );
    for i in 0..120 {
        let key = format!("k:{i:03}");
        let expected = format!("cut-val-{i:03}").into_bytes();
        assert_eq!(
            client.cmd(&[b"GET", key.as_bytes()]),
            RespFrame::BulkString(Some(expected)),
            "{label}: DB0 {key} must match exact pre-cut value"
        );
    }
    for i in 0..20 {
        let key = format!("int:{i:03}");
        let expected = format!("{}", 1000 + i).into_bytes();
        assert_eq!(
            client.cmd(&[b"GET", key.as_bytes()]),
            RespFrame::BulkString(Some(expected)),
            "{label}: DB0 {key}"
        );
    }
    assert_eq!(
        client.cmd(&[b"GET", b"post:new"]),
        RespFrame::BulkString(None),
        "{label}: post-cut key must not leak into snapshot"
    );
    assert_eq!(
        client.cmd(&[b"GET", b"exp:soon"]),
        RespFrame::BulkString(None),
        "{label}: key expired before cut must not survive"
    );
    assert_eq!(
        client.cmd(&[b"GET", b"exp:later"]),
        RespFrame::BulkString(Some(b"alive-at-cut".to_vec())),
        "{label}: volatile key alive at cut must survive even if deleted after cut"
    );
    let RespFrame::Integer(pttl) = client.cmd(&[b"PTTL", b"exp:later"]) else {
        panic!("{label}: expected integer PTTL");
    };
    assert!(
        pttl > 1000,
        "{label}: exp:later must retain positive TTL (got {pttl})"
    );

    assert_eq!(
        client.cmd(&[b"LRANGE", b"list:cut", b"0", b"-1"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"a".to_vec())),
            RespFrame::BulkString(Some(b"b".to_vec())),
            RespFrame::BulkString(Some(b"c".to_vec())),
        ])),
        "{label}: list:cut must match exact cut"
    );
    assert_eq!(
        client.cmd(&[b"SCARD", b"set:ints"]),
        RespFrame::Integer(3),
        "{label}: set:ints card"
    );
    assert_eq!(
        client.cmd(&[b"SISMEMBER", b"set:ints", b"20"]),
        RespFrame::Integer(1),
        "{label}: set:ints member"
    );
    assert_eq!(
        client.cmd(&[b"SISMEMBER", b"set:str", b"alpha"]),
        RespFrame::Integer(1),
        "{label}: set:str member"
    );
    assert_eq!(
        client.cmd(&[b"HGET", b"hash:cut", b"f1"]),
        RespFrame::BulkString(Some(b"v1".to_vec())),
        "{label}: hash:cut f1"
    );
    assert_eq!(
        client.cmd(&[b"HGET", b"hash:cut", b"post_f"]),
        RespFrame::BulkString(None),
        "{label}: hash:cut post_f must not leak"
    );
    assert_eq!(
        client.cmd(&[b"ZSCORE", b"zset:cut", b"m1"]),
        RespFrame::BulkString(Some(b"1.5".to_vec())),
        "{label}: zset:cut m1"
    );
    assert_eq!(
        client.cmd(&[b"ZSCORE", b"zset:cut", b"post_m"]),
        RespFrame::BulkString(None),
        "{label}: zset:cut post_m must not leak"
    );
    assert_eq!(
        client.cmd(&[b"XLEN", b"stream:cut"]),
        RespFrame::Integer(1),
        "{label}: stream:cut must have exact 1 pre-cut entry"
    );
    let RespFrame::Array(Some(groups)) = client.cmd(&[b"XINFO", b"GROUPS", b"stream:cut"]) else {
        panic!("{label}: expected XINFO GROUPS array");
    };
    assert_eq!(
        groups.len(),
        1,
        "{label}: stream:cut consumer group must survive"
    );

    // Function library from cut must be present; post-cut library must be absent.
    assert_eq!(
        client.cmd(&[b"FCALL", b"cutfn", b"0"]),
        RespFrame::BulkString(Some(b"from-cut".to_vec())),
        "{label}: pre-cut function library must survive"
    );
    assert!(
        matches!(
            client.cmd(&[b"FCALL", b"postfn", b"0"]),
            RespFrame::Error(_)
        ),
        "{label}: post-cut function library must not leak"
    );

    // DB 1 checks (must NOT reflect post-cut SWAPDB 0 1)
    assert_eq!(
        client.cmd(&[b"SELECT", b"1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"GET", b"db1:keep"]),
        RespFrame::BulkString(Some(b"from-db1".to_vec())),
        "{label}: DB1 must not be swapped with DB0"
    );
    assert_eq!(
        client.cmd(&[b"GET", b"k:000"]),
        RespFrame::BulkString(None),
        "{label}: DB0 keys must not appear in DB1"
    );

    // DB 2 checks (must NOT reflect post-cut FLUSHDB on DB 2)
    assert_eq!(
        client.cmd(&[b"SELECT", b"2"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"GET", b"db2:flushme"]),
        RespFrame::BulkString(Some(b"still-in-cut".to_vec())),
        "{label}: DB2 must preserve pre-cut data despite post-cut FLUSHDB"
    );
}

#[test]
fn bounded_snapshot_under_concurrent_writes_expirations_and_db_changes_matches_redis_7_2_4() {
    let dir = unique_temp_dir("fr_bounded_snap_cut");
    let rdb_path = dir.join("dump.rdb");
    let rdb_str = rdb_path.to_str().expect("utf8 rdb path");

    let server = ManagedServer::spawn_frankenredis(
        &dir,
        &[
            "--rdb",
            rdb_str,
            "--snapshot-strategy",
            "bounded-view",
            "--snapshot-max-entries-per-step",
            "8",
            "--snapshot-io-budget",
            "2048",
            "--snapshot-io-chunk",
            "2048",
        ],
    );
    let stderr = server.stderr_contents();
    assert!(
        stderr.contains("snapshot_strategy=bounded-view"),
        "startup banner must disclose bounded-view strategy:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("allocator={}", fr_server::ACTIVE_ALLOCATOR_NAME)),
        "startup banner must disclose active allocator:\n{stderr}"
    );

    let mut client = RespClient::connect(server.addr);
    for i in 0..120 {
        let key = format!("k:{i:03}");
        let val = format!("cut-val-{i:03}");
        assert_eq!(
            client.cmd(&[b"SET", key.as_bytes(), val.as_bytes()]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    for i in 0..20 {
        let key = format!("int:{i:03}");
        let val = format!("{}", 1000 + i);
        assert_eq!(
            client.cmd(&[b"SET", key.as_bytes(), val.as_bytes()]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    assert_eq!(
        client.cmd(&[b"SET", b"exp:soon", b"should-expire", b"PX", b"40"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"SET", b"exp:later", b"alive-at-cut", b"PX", b"60000"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"RPUSH", b"list:cut", b"a", b"b", b"c"]),
        RespFrame::Integer(3)
    );
    assert_eq!(
        client.cmd(&[b"SADD", b"set:ints", b"10", b"20", b"30"]),
        RespFrame::Integer(3)
    );
    assert_eq!(
        client.cmd(&[b"SADD", b"set:str", b"alpha", b"beta"]),
        RespFrame::Integer(2)
    );
    assert_eq!(
        client.cmd(&[b"HSET", b"hash:cut", b"f1", b"v1", b"f2", b"v2"]),
        RespFrame::Integer(2)
    );
    assert_eq!(
        client.cmd(&[b"ZADD", b"zset:cut", b"1.5", b"m1", b"2.25", b"m2"]),
        RespFrame::Integer(2)
    );
    assert!(matches!(
        client.cmd(&[b"XADD", b"stream:cut", b"1000-0", b"a", b"1"]),
        RespFrame::BulkString(Some(_))
    ));
    assert_eq!(
        client.cmd(&[b"XGROUP", b"CREATE", b"stream:cut", b"grp1", b"0"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[
            b"FUNCTION",
            b"LOAD",
            b"#!lua name=cutlib\nredis.register_function('cutfn', function() return 'from-cut' end)",
        ]),
        RespFrame::BulkString(Some(b"cutlib".to_vec()))
    );

    assert_eq!(
        client.cmd(&[b"SELECT", b"1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"SET", b"db1:keep", b"from-db1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"SELECT", b"2"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"SET", b"db2:flushme", b"still-in-cut"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.cmd(&[b"SELECT", b"0"]),
        RespFrame::SimpleString("OK".to_string())
    );

    // Wait past exp:soon's 40ms TTL so it is expired at cut time.
    thread::sleep(Duration::from_millis(120));

    // Trigger bounded-view BGSAVE, then immediately hammer concurrent mutations,
    // expirations, DB swaps, DB flushes, and a post-cut FUNCTION LOAD.
    assert_eq!(
        client.cmd(&[b"BGSAVE"]),
        RespFrame::SimpleString("Background saving started".to_string())
    );

    let mut writer = RespClient::connect(server.addr);
    for i in 0..20 {
        let key = format!("k:{i:03}");
        assert_eq!(
            writer.cmd(&[b"SET", key.as_bytes(), b"mutated-after-cut"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    for i in 20..40 {
        let key = format!("k:{i:03}");
        assert_eq!(writer.cmd(&[b"DEL", key.as_bytes()]), RespFrame::Integer(1));
    }
    assert_eq!(
        writer.cmd(&[b"SET", b"post:new", b"should-not-appear"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(writer.cmd(&[b"DEL", b"exp:later"]), RespFrame::Integer(1));
    assert_eq!(
        writer.cmd(&[b"RPUSH", b"list:cut", b"post-elem"]),
        RespFrame::Integer(4)
    );
    assert_eq!(
        writer.cmd(&[b"HSET", b"hash:cut", b"post_f", b"post_v"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        writer.cmd(&[b"ZADD", b"zset:cut", b"99.0", b"post_m"]),
        RespFrame::Integer(1)
    );
    assert!(matches!(
        writer.cmd(&[b"XADD", b"stream:cut", b"*", b"post", b"1"]),
        RespFrame::BulkString(Some(_))
    ));
    assert_eq!(
        writer.cmd(&[
            b"FUNCTION",
            b"LOAD",
            b"#!lua name=postlib\nredis.register_function('postfn', function() return 'from-post' end)",
        ]),
        RespFrame::BulkString(Some(b"postlib".to_vec()))
    );
    assert_eq!(
        writer.cmd(&[b"SWAPDB", b"0", b"1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        writer.cmd(&[b"SELECT", b"2"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        writer.cmd(&[b"FLUSHDB"]),
        RespFrame::SimpleString("OK".to_string())
    );

    let info = wait_for_field_eq(
        &mut client,
        b"persistence",
        "rdb_bgsave_in_progress",
        "0",
        Duration::from_secs(10),
    );
    assert_eq!(
        info.get("rdb_last_bgsave_status").map(String::as_str),
        Some("ok")
    );
    let dirty_after: u64 = info
        .get("rdb_changes_since_last_save")
        .expect("dirty counter")
        .parse()
        .expect("parse dirty");
    assert!(
        dirty_after > 0,
        "post-cut writes must remain dirty after cut publication"
    );
    assert_eq!(
        count_snap_temp_files(&dir),
        0,
        "no stray staging files may remain"
    );
    server.stop();

    // Verify by loading dump.rdb in a fresh FrankenRedis server.
    let fr_reload = ManagedServer::spawn_frankenredis(
        &dir,
        &["--rdb", rdb_str, "--snapshot-strategy", "bounded-view"],
    );
    let mut fr_client = RespClient::connect(fr_reload.addr);
    verify_cut_dataset(&mut fr_client, "frankenredis-reload");
    fr_reload.stop();

    // Verify by loading the EXACT SAME dump.rdb in pinned Redis 7.2.4!
    let redis_bin = find_pinned_redis_server()
        .expect("pinned Redis 7.2.4 binary must exist at legacy_redis_code/redis/src/redis-server");
    let redis_reload =
        ManagedServer::spawn_pinned_redis(&redis_bin, &dir, &["--dbfilename", "dump.rdb"]);
    let mut redis_client = RespClient::connect(redis_reload.addr);
    verify_cut_dataset(&mut redis_client, "redis-7.2.4-reload");
    redis_reload.stop();
}

#[test]
fn bounded_aof_rewrite_preserves_concurrent_writes_and_loads_in_redis_7_2_4() {
    let redis_bin = find_pinned_redis_server()
        .expect("pinned Redis 7.2.4 binary must exist at legacy_redis_code/redis/src/redis-server");

    for use_rdb_preamble in [true, false] {
        let label = if use_rdb_preamble {
            "rdb-preamble"
        } else {
            "resp-base"
        };
        let dir = unique_temp_dir(&format!("fr_bounded_aof_{label}"));
        let aof_dir = dir.join("appendonlydir");
        fs::create_dir_all(&aof_dir).expect("create appendonlydir");
        let aof_path = aof_dir.join("appendonly.aof");
        let aof_str = aof_path.to_str().expect("utf8 aof path");
        let preamble_str = if use_rdb_preamble { "yes" } else { "no" };

        let server = ManagedServer::spawn_frankenredis(
            &dir,
            &[
                "--aof",
                aof_str,
                "--aof-use-rdb-preamble",
                preamble_str,
                "--appendfsync",
                "always",
                "--snapshot-strategy",
                "bounded-view",
                "--snapshot-max-entries-per-step",
                "8",
                "--snapshot-io-budget",
                "2048",
                "--snapshot-io-chunk",
                "2048",
            ],
        );

        let mut client = RespClient::connect(server.addr);
        for i in 0..80 {
            let k = format!("pre:{i:03}");
            let v = format!("val:{i:03}");
            assert_eq!(
                client.cmd(&[b"SET", k.as_bytes(), v.as_bytes()]),
                RespFrame::SimpleString("OK".to_string())
            );
        }
        assert_eq!(
            client.cmd(&[b"HSET", b"pre:hash", b"a", b"1", b"b", b"2"]),
            RespFrame::Integer(2)
        );
        assert_eq!(
            client.cmd(&[b"RPUSH", b"pre:list", b"x", b"y"]),
            RespFrame::Integer(2)
        );
        assert_eq!(
            client.cmd(&[b"SADD", b"pre:set", b"10", b"20"]),
            RespFrame::Integer(2)
        );
        assert_eq!(
            client.cmd(&[b"ZADD", b"pre:zset", b"3.5", b"member"]),
            RespFrame::Integer(1)
        );
        assert!(matches!(
            client.cmd(&[b"XADD", b"pre:stream", b"2000-0", b"k", b"v"]),
            RespFrame::BulkString(Some(_))
        ));
        assert_eq!(
            client.cmd(&[b"XGROUP", b"CREATE", b"pre:stream", b"g1", b"0"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            client.cmd(&[b"SELECT", b"1"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            client.cmd(&[b"SET", b"db1:pre", b"before-rewrite"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            client.cmd(&[b"SELECT", b"0"]),
            RespFrame::SimpleString("OK".to_string())
        );

        assert_eq!(
            client.cmd(&[b"BGREWRITEAOF"]),
            RespFrame::SimpleString("Background append only file rewriting started".to_string())
        );

        // Concurrent writes while bounded AOF rewrite streams its base file.
        let mut writer = RespClient::connect(server.addr);
        for i in 0..25 {
            assert_eq!(
                writer.cmd(&[b"INCR", b"post:counter"]),
                RespFrame::Integer(i + 1)
            );
        }
        assert_eq!(
            writer.cmd(&[b"SET", b"pre:000", b"updated-during-rewrite"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            writer.cmd(&[b"SELECT", b"1"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            writer.cmd(&[b"SET", b"db1:post", b"after-rewrite-start"]),
            RespFrame::SimpleString("OK".to_string())
        );

        let info = wait_for_field_eq(
            &mut client,
            b"persistence",
            "aof_rewrite_in_progress",
            "0",
            Duration::from_secs(10),
        );
        assert_eq!(
            info.get("aof_last_bgrewrite_status").map(String::as_str),
            Some("ok"),
            "{label}: bounded BGREWRITEAOF must succeed"
        );
        assert_eq!(
            count_snap_temp_files(&aof_dir),
            0,
            "{label}: zero stray temp files in appendonlydir"
        );
        server.stop();

        // Load the Redis 7 multipart appendonlydir natively in pinned Redis 7.2.4!
        let redis_reload = ManagedServer::spawn_pinned_redis(
            &redis_bin,
            &dir,
            &[
                "--appendonly",
                "yes",
                "--appenddirname",
                "appendonlydir",
                "--appendfilename",
                "appendonly.aof",
            ],
        );
        let mut rclient = RespClient::connect(redis_reload.addr);
        assert_eq!(
            rclient.cmd(&[b"GET", b"pre:000"]),
            RespFrame::BulkString(Some(b"updated-during-rewrite".to_vec())),
            "{label}: post-cut update must survive via incremental AOF"
        );
        assert_eq!(
            rclient.cmd(&[b"GET", b"pre:079"]),
            RespFrame::BulkString(Some(b"val:079".to_vec())),
            "{label}: pre-cut key must survive via rewritten base"
        );
        assert_eq!(
            rclient.cmd(&[b"GET", b"post:counter"]),
            RespFrame::BulkString(Some(b"25".to_vec())),
            "{label}: all 25 concurrent INCRs must survive"
        );
        assert_eq!(
            rclient.cmd(&[b"HGET", b"pre:hash", b"b"]),
            RespFrame::BulkString(Some(b"2".to_vec()))
        );
        assert_eq!(
            rclient.cmd(&[b"LRANGE", b"pre:list", b"0", b"-1"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"x".to_vec())),
                RespFrame::BulkString(Some(b"y".to_vec())),
            ]))
        );
        assert_eq!(
            rclient.cmd(&[b"ZSCORE", b"pre:zset", b"member"]),
            RespFrame::BulkString(Some(b"3.5".to_vec()))
        );
        assert_eq!(
            rclient.cmd(&[b"XLEN", b"pre:stream"]),
            RespFrame::Integer(1)
        );
        assert_eq!(
            rclient.cmd(&[b"SELECT", b"1"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            rclient.cmd(&[b"GET", b"db1:pre"]),
            RespFrame::BulkString(Some(b"before-rewrite".to_vec()))
        );
        assert_eq!(
            rclient.cmd(&[b"GET", b"db1:post"]),
            RespFrame::BulkString(Some(b"after-rewrite-start".to_vec()))
        );
        redis_reload.stop();
    }
}

#[test]
fn fault_injection_insufficient_memory_cancellation_sync_and_publish_preserves_last_good() {
    let dir = unique_temp_dir("fr_bounded_snap_faults");
    let rdb_path = dir.join("dump.rdb");
    let aof_dir = dir.join("appendonlydir");
    fs::create_dir_all(&aof_dir).expect("create aof dir");
    let aof_path = aof_dir.join("appendonly.aof");

    let mut driver = HostedServerDriver::<MemoryTransportEndpoint>::new(
        Runtime::default_strict(),
        ConnectionWorkBudget::default(),
    );
    driver.runtime_mut().set_rdb_path(rdb_path.clone());
    driver.runtime_mut().set_aof_path(aof_path.clone());
    driver
        .runtime_mut()
        .set_snapshot_strategy(SnapshotStrategy::BoundedView)
        .expect("select bounded-view");
    driver.runtime_mut().set_snapshot_budget(SnapshotBudget {
        memory_budget_bytes: 8 * 1024 * 1024,
        io_chunk_bytes: 512,
        io_budget_bytes_per_step: 512,
        max_entries_per_step: 4,
    });

    // Establish verified baseline good RDB and baseline good AOF manifest+base.
    for i in 0..32 {
        let cmd = RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"SET".to_vec())),
            RespFrame::BulkString(Some(format!("good:{i:02}").into_bytes())),
            RespFrame::BulkString(Some(vec![b'G'; 128])),
        ]));
        assert_eq!(
            driver.runtime_mut().execute_frame(cmd, 1_000),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(1_010, CancellationToken::new(), None)
        .expect("start baseline RDB");
    let mut now = 1_011;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    let baseline_acct = driver
        .runtime()
        .last_snapshot_accounting()
        .expect("baseline accounting");
    assert!(baseline_acct.published && baseline_acct.sync_completed);
    assert_eq!(baseline_acct.total_live_bytes(), 0);
    assert_eq!(baseline_acct.live_temp_files, 0);
    let baseline_rdb = fs::read(&rdb_path).expect("read baseline RDB");
    assert!(!baseline_rdb.is_empty());

    // Baseline AOF rewrite so manifest exists on disk.
    driver
        .runtime_mut()
        .start_bounded_aof_rewrite(1_100, CancellationToken::new(), None)
        .expect("start baseline AOF rewrite");
    now = 1_101;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    let manifest_path = aof_dir.join("appendonly.aof.manifest");
    let baseline_manifest = fs::read(&manifest_path).expect("read baseline manifest");

    // Mutate state so any accidental partial publication would differ from baseline.
    let mutate = RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"SET".to_vec())),
        RespFrame::BulkString(Some(b"good:00".to_vec())),
        RespFrame::BulkString(Some(b"uncommitted-v2".to_vec())),
    ]));
    assert_eq!(
        driver.runtime_mut().execute_frame(mutate, 2_000),
        RespFrame::SimpleString("OK".to_string())
    );

    // Fault 1a: Insufficient memory budget during cut capture.
    driver.runtime_mut().set_snapshot_budget(SnapshotBudget {
        memory_budget_bytes: 64,
        io_chunk_bytes: 64,
        io_budget_bytes_per_step: 512,
        max_entries_per_step: 4,
    });
    let err = driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_010, CancellationToken::new(), None)
        .expect_err("64-byte budget must fail");
    assert!(matches!(err, SnapshotError::MemoryBudgetExceeded { .. }));
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Fault 1b: Injected mid-capture memory budget limit.
    driver.runtime_mut().set_snapshot_budget(SnapshotBudget {
        memory_budget_bytes: 8 * 1024 * 1024,
        io_chunk_bytes: 512,
        io_budget_bytes_per_step: 512,
        max_entries_per_step: 4,
    });
    driver
        .runtime_mut()
        .set_snapshot_fault_injection(SnapshotFault::FailMemoryBudgetAfterBytes(512));
    let err = driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_020, CancellationToken::new(), None)
        .expect_err("injected memory ceiling must fail");
    assert!(matches!(err, SnapshotError::MemoryBudgetExceeded { .. }));
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Fault 2a: Cooperative cancellation mid-stream after partial temp-file flush.
    let cancel = CancellationToken::new();
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_030, cancel.clone(), None)
        .expect("start cancellable snapshot");
    driver.step_commands_and_timers(2_031);
    assert!(
        driver.runtime().has_active_bounded_snapshot(),
        "snapshot should span multiple steps"
    );
    let mid_acct = driver
        .runtime()
        .active_snapshot_accounting()
        .expect("mid-stream accounting");
    assert_eq!(mid_acct.live_temp_files, 1);
    assert!(mid_acct.cut_entries_encoded > 0);
    cancel.cancel();
    driver.step_commands_and_timers(2_032);
    assert!(!driver.runtime().has_active_bounded_snapshot());
    assert_eq!(
        driver.runtime().last_snapshot_error(),
        Some(SnapshotError::Cancelled)
    );
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert_eq!(acct.temp_files_cleaned, 1);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Fault 2b: Deterministic deadline exceeded mid-stream.
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_040, CancellationToken::new(), Some(2_045))
        .expect("start deadline snapshot");
    driver.step_commands_and_timers(2_041);
    assert!(driver.runtime().has_active_bounded_snapshot());
    driver.step_commands_and_timers(2_045);
    assert!(!driver.runtime().has_active_bounded_snapshot());
    assert_eq!(
        driver.runtime().last_snapshot_error(),
        Some(SnapshotError::DeadlineExceeded)
    );
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Fault 3: Interrupted sync (`FailSync`) on RDB.
    driver
        .runtime_mut()
        .set_snapshot_fault_injection(SnapshotFault::FailSync);
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_050, CancellationToken::new(), None)
        .expect("start sync-fault snapshot");
    now = 2_051;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    assert!(matches!(
        driver.runtime().last_snapshot_error(),
        Some(SnapshotError::SyncFailed(_))
    ));
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert!(!acct.sync_completed);
    assert!(!acct.published);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Fault 4: Publication failure (`FailPublish`) on RDB AND on AOF rewrite.
    driver
        .runtime_mut()
        .set_snapshot_fault_injection(SnapshotFault::FailPublish);
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_060, CancellationToken::new(), None)
        .expect("start publish-fault RDB");
    now = 2_061;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    assert!(matches!(
        driver.runtime().last_snapshot_error(),
        Some(SnapshotError::PublishFailed(_))
    ));
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert!(acct.sync_completed);
    assert!(!acct.published);
    assert_eq!(fs::read(&rdb_path).expect("rdb"), baseline_rdb);
    assert_eq!(count_snap_temp_files(&dir), 0);

    // Publication failure on AOF rewrite: manifest preserves prior base + incremental bridge
    // and never leaks temp files.
    driver
        .runtime_mut()
        .set_snapshot_fault_injection(SnapshotFault::FailPublish);
    driver
        .runtime_mut()
        .start_bounded_aof_rewrite(2_070, CancellationToken::new(), None)
        .expect("start publish-fault AOF");
    now = 2_071;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    assert!(matches!(
        driver.runtime().last_snapshot_error(),
        Some(SnapshotError::PublishFailed(_))
    ));
    let acct = driver.runtime().last_snapshot_accounting().expect("acct");
    assert_eq!(acct.total_live_bytes(), 0);
    assert_eq!(acct.live_temp_files, 0);
    assert_eq!(count_snap_temp_files(&aof_dir), 0);
    // Bridge manifest must still reference the prior good base (never a missing new base!).
    let after_aof_fault_manifest = fr_persist::read_aof_manifest_file(&manifest_path)
        .expect("bridge manifest must remain valid");
    let baseline_parsed = fr_persist::parse_aof_manifest(
        std::str::from_utf8(&baseline_manifest).expect("utf8 manifest"),
    )
    .expect("parse baseline manifest");
    assert_eq!(
        after_aof_fault_manifest.base, baseline_parsed.base,
        "failed AOF rewrite publication must keep the last good base"
    );

    // Recovery: a healthy snapshot immediately succeeds and publishes v2!
    driver
        .runtime_mut()
        .start_bounded_rdb_snapshot(2_100, CancellationToken::new(), None)
        .expect("start recovery snapshot");
    now = 2_101;
    while driver.runtime().has_active_bounded_snapshot() {
        driver.step_commands_and_timers(now);
        now += 1;
    }
    let rec_acct = driver
        .runtime()
        .last_snapshot_accounting()
        .expect("recovery acct");
    assert!(rec_acct.published && rec_acct.sync_completed);
    assert_eq!(rec_acct.total_live_bytes(), 0);
    assert_eq!(rec_acct.live_temp_files, 0);
    let (decoded, _) = fr_persist::read_rdb_file(&rdb_path).expect("decode recovered RDB");
    assert!(decoded.iter().any(|e| {
        e.key == b"good:00" && e.value == fr_persist::RdbValue::String(b"uncommitted-v2".to_vec())
    }));
}

#[derive(Debug)]
struct RouteMeasurement {
    route: String,
    allocator: &'static str,
    host_fork_compiled: bool,
    pause_p50_us: u128,
    pause_p99_us: u128,
    pause_max_us: u128,
    probe_samples: usize,
    bgsave_wall_ms: u128,
    vm_rss_kib: u64,
    vm_hwm_kib: u64,
    used_memory: u64,
    rdb_bytes: u64,
    rdb_path: PathBuf,
}

fn measure_snapshot_route(dir: &Path, strategy: &str) -> RouteMeasurement {
    let rdb_path = dir.join(format!("dump-{strategy}.rdb"));
    let rdb_str = rdb_path.to_str().expect("utf8 path");
    let mut args = vec!["--rdb", rdb_str, "--snapshot-strategy", strategy];
    if strategy == "bounded-view" {
        args.extend_from_slice(&[
            "--snapshot-max-entries-per-step",
            "64",
            "--snapshot-io-budget",
            "65536",
            "--snapshot-io-chunk",
            "32768",
        ]);
    }
    let server = ManagedServer::spawn_frankenredis(dir, &args);
    let mut setup = RespClient::connect(server.addr);
    let payload = vec![b'P'; 512];
    for i in 0..2000 {
        let key = format!("bench:{i:04}");
        assert_eq!(
            setup.cmd(&[b"SET", key.as_bytes(), &payload]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    assert_eq!(
        setup.cmd(&[b"SELECT", b"1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    for i in 0..200 {
        let key = format!("db1:item:{i:03}");
        assert_eq!(
            setup.cmd(&[b"HSET", key.as_bytes(), b"a", b"1", b"b", b"2"]),
            RespFrame::Integer(2)
        );
    }
    assert_eq!(
        setup.cmd(&[b"SELECT", b"0"]),
        RespFrame::SimpleString("OK".to_string())
    );

    // Background latency probe measuring client pause distribution during BGSAVE.
    let stop_probe = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_probe);
    let probe_addr = server.addr;
    let probe_handle = thread::spawn(move || {
        let mut probe = RespClient::connect(probe_addr);
        let mut samples_us = Vec::with_capacity(512);
        let mut idx = 0usize;
        while !stop_clone.load(Ordering::Relaxed) {
            let key = format!("bench:{:04}", idx % 2000);
            let t0 = Instant::now();
            let reply = probe.cmd(&[b"GET", key.as_bytes()]);
            let elapsed = t0.elapsed().as_micros();
            assert!(matches!(reply, RespFrame::BulkString(Some(_))));
            samples_us.push(elapsed);
            idx = idx.wrapping_add(1);
        }
        samples_us
    });

    // Give probe a moment to warm up before starting BGSAVE.
    thread::sleep(Duration::from_millis(15));
    let save_start = Instant::now();
    assert_eq!(
        setup.cmd(&[b"BGSAVE"]),
        RespFrame::SimpleString("Background saving started".to_string())
    );
    let info_p = wait_for_field_eq(
        &mut setup,
        b"persistence",
        "rdb_bgsave_in_progress",
        "0",
        Duration::from_secs(15),
    );
    let bgsave_wall_ms = save_start.elapsed().as_millis();
    assert_eq!(
        info_p.get("rdb_last_bgsave_status").map(String::as_str),
        Some("ok")
    );
    stop_probe.store(true, Ordering::Relaxed);
    let mut samples = probe_handle.join().expect("join probe thread");
    samples.sort_unstable();
    let p50 = samples.get(samples.len() / 2).copied().unwrap_or(0);
    let p99 = samples
        .get((samples.len().saturating_mul(99)) / 100)
        .copied()
        .unwrap_or(0);
    let max_us = samples.last().copied().unwrap_or(0);

    let mem_info = parse_info_fields(&mut setup, b"memory");
    let used_memory: u64 = mem_info
        .get("used_memory")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let vm_rss_kib = read_proc_status_kib(server.pid(), "VmRSS:").unwrap_or(0);
    let vm_hwm_kib = read_proc_status_kib(server.pid(), "VmHWM:").unwrap_or(0);
    let rdb_bytes = fs::metadata(&rdb_path).expect("rdb metadata").len();
    assert_eq!(count_snap_temp_files(dir), 0);
    server.stop();

    RouteMeasurement {
        route: strategy.to_string(),
        allocator: fr_server::ACTIVE_ALLOCATOR_NAME,
        host_fork_compiled: fr_server::HOST_FORK_COMPILED,
        pause_p50_us: p50,
        pause_p99_us: p99,
        pause_max_us: max_us,
        probe_samples: samples.len(),
        bgsave_wall_ms,
        vm_rss_kib,
        vm_hwm_kib,
        used_memory,
        rdb_bytes,
        rdb_path,
    }
}

#[test]
fn portable_vs_default_route_memory_pause_and_correctness_comparison() {
    let dir = unique_temp_dir("fr_portable_vs_default");
    let redis_bin = find_pinned_redis_server()
        .expect("pinned Redis 7.2.4 binary must exist at legacy_redis_code/redis/src/redis-server");

    if !fr_server::HOST_FORK_COMPILED {
        // Portable build (`--no-default-features`) must NOT link mimalloc/jemalloc
        // and must fail closed if an operator explicitly requests `host-fork`.
        assert_eq!(fr_server::ACTIVE_ALLOCATOR_NAME, "std-system");
        let port = reserve_port();
        let output = Command::new(bin_path())
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--snapshot-strategy")
            .arg("host-fork")
            .output()
            .expect("spawn frankenredis with unsupported host-fork");
        assert!(
            !output.status.success(),
            "portable build without host-fork must fail closed when --snapshot-strategy host-fork is requested"
        );
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            err.contains("host-fork"),
            "diagnostic should explain unavailable host-fork strategy: {err}"
        );

        // Default startup without --snapshot-strategy automatically uses bounded-view.
        let rdb_default = dir.join("default-portable.rdb");
        let portable_server = ManagedServer::spawn_frankenredis(
            &dir,
            &["--rdb", rdb_default.to_str().expect("utf8 path")],
        );
        let banner = portable_server.stderr_contents();
        assert!(
            banner.contains("snapshot_strategy=bounded-view")
                && banner.contains("host_fork_compiled=false")
                && banner.contains("allocator=std-system"),
            "portable build banner mismatch:\n{banner}"
        );
        portable_server.stop();
    }

    let bounded = measure_snapshot_route(&dir, "bounded-view");
    eprintln!(
        "COMPARE route={} allocator={} host_fork_compiled={} pause_p50_us={} pause_p99_us={} pause_max_us={} samples={} wall_ms={} vm_rss_kib={} vm_hwm_kib={} used_memory={} rdb_bytes={}",
        bounded.route,
        bounded.allocator,
        bounded.host_fork_compiled,
        bounded.pause_p50_us,
        bounded.pause_p99_us,
        bounded.pause_max_us,
        bounded.probe_samples,
        bounded.bgsave_wall_ms,
        bounded.vm_rss_kib,
        bounded.vm_hwm_kib,
        bounded.used_memory,
        bounded.rdb_bytes,
    );

    // Load bounded-view RDB in pinned Redis 7.2.4 and verify exact counts/values.
    let bounded_entries =
        fr_persist::read_rdb_file(&bounded.rdb_path).expect("decode bounded-view RDB");
    assert_eq!(bounded_entries.0.len(), 2200);
    {
        let redis_srv = ManagedServer::spawn_pinned_redis(
            &redis_bin,
            &dir,
            &[
                "--dbfilename",
                bounded
                    .rdb_path
                    .file_name()
                    .expect("file name")
                    .to_str()
                    .expect("utf8"),
            ],
        );
        let mut rc = RespClient::connect(redis_srv.addr);
        assert_eq!(rc.cmd(&[b"DBSIZE"]), RespFrame::Integer(2000));
        assert_eq!(
            rc.cmd(&[b"GET", b"bench:1999"]),
            RespFrame::BulkString(Some(vec![b'P'; 512]))
        );
        assert_eq!(
            rc.cmd(&[b"SELECT", b"1"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(rc.cmd(&[b"DBSIZE"]), RespFrame::Integer(200));
        assert_eq!(
            rc.cmd(&[b"HGET", b"db1:item:199", b"b"]),
            RespFrame::BulkString(Some(b"2".to_vec()))
        );
        redis_srv.stop();
    }

    // When `host-fork` is compiled in (default route), also benchmark and compare
    // exact decoded RDB parity against `host-fork`.
    if fr_server::HOST_FORK_COMPILED {
        let forked = measure_snapshot_route(&dir, "host-fork");
        eprintln!(
            "COMPARE route={} allocator={} host_fork_compiled={} pause_p50_us={} pause_p99_us={} pause_max_us={} samples={} wall_ms={} vm_rss_kib={} vm_hwm_kib={} used_memory={} rdb_bytes={}",
            forked.route,
            forked.allocator,
            forked.host_fork_compiled,
            forked.pause_p50_us,
            forked.pause_p99_us,
            forked.pause_max_us,
            forked.probe_samples,
            forked.bgsave_wall_ms,
            forked.vm_rss_kib,
            forked.vm_hwm_kib,
            forked.used_memory,
            forked.rdb_bytes,
        );
        let forked_entries =
            fr_persist::read_rdb_file(&forked.rdb_path).expect("decode host-fork RDB");
        assert_eq!(
            bounded_entries.0, forked_entries.0,
            "bounded-view and host-fork RDB decoded keyspaces must match entry-for-entry"
        );
        assert_eq!(
            bounded.rdb_bytes, forked.rdb_bytes,
            "bounded-view streaming encoder must produce exact same RDB size as host-fork"
        );
    }
}
