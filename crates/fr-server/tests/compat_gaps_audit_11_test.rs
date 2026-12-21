//! Live end-to-end and differential compatibility acceptance tests for #11.
//!
//! Compares protocol replies and independently observable side effects directly
//! against pinned Redis 7.2.4 (when available on disk) across:
//! 1. ACL rule declaration ordering (`-get +@read`, `-get`, `+get`, `ACL DRYRUN`,
//!    live authenticated execution) and `CLIENT PAUSE WRITE` admission order.
//! 2. Memory pressure with `CLIENT TRACKING` eviction push ordering and broken
//!    redirects (`REDIRECT` to nonexistent ID and live-then-closed ID).
//! 3. Tied GEO distances (`ASC`/`DESC`/`COUNT`/`ANY`/`BYRADIUS`/`BYBOX`) and
//!    antimeridian / `exact180` boundary semantics.
//! 4. Stored functions imported from quoted metadata (`#!lua name="prices"`,
//!    single quotes), `FUNCTION LIST WITHCODE`, `FCALL`, and RDB + AOF restarts.
//! 5. Hash field expiry across restart with `--enable-hash-field-ttl yes` AND
//!    `--enable-hash-field-ttl no`.
//! 6. Real interactive `SCRIPT DEBUG` stepping + rollback isolation (`YES` vs
//!    `SYNC`), explicit fail-closed refusal of `DEBUG HTSTATS-KEY` and other
//!    unavailable no-op `DEBUG` commands, and real consumers for
//!    `DEBUG QUICKLIST-PACKED-THRESHOLD`, `DEBUG STRINGMATCH-TEST`, and
//!    `DEBUG CHANGE-REPL-ID`.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_protocol::{ParserConfig, RespFrame, parse_frame_with_config};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_frankenredis")
}

fn find_pinned_redis_server() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../../legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("/dp/frankenredis/legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("../../legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("legacy_redis_code/redis/src/redis-server"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn reserve_port() -> u16 {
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
    fn try_connect(addr: SocketAddr) -> Result<Self, std::io::Error> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(200))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            buf: Vec::with_capacity(4096),
        })
    }

    fn connect(addr: SocketAddr) -> Self {
        Self::try_connect(addr).expect("connect TCP client")
    }

    fn send_only(&mut self, parts: &[&[u8]]) {
        let encoded = encode_command(parts);
        self.stream.write_all(&encoded).expect("write command");
    }

    fn cmd(&mut self, parts: &[&[u8]]) -> RespFrame {
        self.send_only(parts);
        self.read_frame()
    }

    fn try_cmd_str(&mut self, parts: &[&str]) -> Option<RespFrame> {
        let bytes: Vec<&[u8]> = parts.iter().map(|s| s.as_bytes()).collect();
        let encoded = encode_command(&bytes);
        if self.stream.write_all(&encoded).is_err() {
            return None;
        }
        let prev = self.stream.read_timeout().ok()?;
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(250)));
        let out = loop {
            if let Some(frame) = self.decode_buf() {
                break Some(frame);
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) | Err(_) => break None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            }
        };
        let _ = self.stream.set_read_timeout(prev);
        out
    }

    fn cmd_str(&mut self, parts: &[&str]) -> RespFrame {
        let bytes: Vec<&[u8]> = parts.iter().map(|s| s.as_bytes()).collect();
        self.cmd(&bytes)
    }

    fn decode_buf(&mut self) -> Option<RespFrame> {
        if self.buf.is_empty() {
            return None;
        }
        let is_push = self.buf[0] == b'>';
        let cfg = ParserConfig {
            allow_resp3: true,
            ..ParserConfig::default()
        };
        match parse_frame_with_config(&self.buf, &cfg) {
            Ok(parsed) => {
                self.buf.drain(..parsed.consumed);
                if is_push && let RespFrame::Array(Some(items)) = parsed.frame {
                    return Some(RespFrame::Push(items));
                }
                Some(parsed.frame)
            }
            Err(fr_protocol::RespParseError::Incomplete) => None,
            Err(err) => panic!(
                "RESP parse error: {err:?} on buffer {:?}",
                String::from_utf8_lossy(&self.buf)
            ),
        }
    }

    fn read_frame(&mut self) -> RespFrame {
        loop {
            if let Some(frame) = self.decode_buf() {
                return frame;
            }
            let mut chunk = [0u8; 4096];
            let n = self.stream.read(&mut chunk).expect("read from socket");
            assert!(n > 0, "unexpected EOF while waiting for RESP frame");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn try_read_frame_timeout(&mut self, timeout: Duration) -> Option<RespFrame> {
        let prev = self.stream.read_timeout().expect("get read timeout");
        self.stream
            .set_read_timeout(Some(timeout))
            .expect("set short read timeout");
        let res = loop {
            if let Some(frame) = self.decode_buf() {
                break Some(frame);
            }
            let mut chunk = [0u8; 4096];
            match self.stream.read(&mut chunk) {
                Ok(0) => break None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break None;
                }
                Err(e) => panic!("socket read failed: {e}"),
            }
        };
        self.stream
            .set_read_timeout(prev)
            .expect("restore read timeout");
        res
    }
}

impl Drop for RespClient {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

struct ServerGuard {
    child: Child,
    addr: SocketAddr,
}

impl ServerGuard {
    fn spawn_cmd(
        mut cmd: Command,
        label: &str,
        args: &[String],
        workdir: &Path,
        port: u16,
    ) -> Self {
        cmd.args(args)
            .current_dir(workdir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn server");
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket addr");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                let mut stderr = String::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_string(&mut stderr);
                }
                panic!("server {label} exited early with {status}: {stderr}");
            }
            if let Ok(mut client) = RespClient::try_connect(addr)
                && client.try_cmd_str(&["PING"])
                    == Some(RespFrame::SimpleString("PONG".to_string()))
                && let Some(RespFrame::BulkString(Some(info_bytes))) =
                    client.try_cmd_str(&["INFO", "server"])
                && parse_info_field(&String::from_utf8_lossy(&info_bytes), "process_id").as_deref()
                    == Some(child.id().to_string().as_str())
            {
                return Self { child, addr };
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("timed out waiting for server {label} on {addr}");
    }

    fn spawn_fr(workdir: &Path, extra_args: &[&str]) -> Self {
        let port = reserve_port();
        let mut args = vec![
            "--bind".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--dir".to_string(),
            workdir.display().to_string(),
            "--save".to_string(),
            String::new(),
            "--appendonly".to_string(),
            "no".to_string(),
        ];
        args.extend(extra_args.iter().map(|s| (*s).to_string()));
        Self::spawn_cmd(
            Command::new(bin_path()),
            "frankenredis",
            &args,
            workdir,
            port,
        )
    }

    fn spawn_redis(redis_bin: &Path, workdir: &Path, extra_args: &[&str]) -> Self {
        let port = reserve_port();
        let mut args = vec![
            "--bind".to_string(),
            "127.0.0.1".to_string(),
            "--port".to_string(),
            port.to_string(),
            "--dir".to_string(),
            workdir.display().to_string(),
            "--save".to_string(),
            String::new(),
            "--appendonly".to_string(),
            "no".to_string(),
        ];
        args.extend(extra_args.iter().map(|s| (*s).to_string()));
        Self::spawn_cmd(
            Command::new(redis_bin),
            "redis-server",
            &args,
            workdir,
            port,
        )
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bulk_string(frame: &RespFrame) -> String {
    match frame {
        RespFrame::BulkString(Some(b)) => String::from_utf8_lossy(b).into_owned(),
        other => panic!("expected BulkString, got {other:?}"),
    }
}

fn parse_info_field(info: &str, field: &str) -> Option<String> {
    let prefix = format!("{field}:");
    info.lines()
        .find_map(|line| line.trim().strip_prefix(&prefix).map(str::to_owned))
}

fn run_acl_and_pause_scenario(addr: SocketAddr) -> Vec<RespFrame> {
    let mut c = RespClient::connect(addr);
    let mut out = Vec::new();
    out.push(c.cmd_str(&[
        "ACL", "SETUSER", "guide", "reset", "on", "nopass", "~cache:*", "-@all", "-get", "+@read",
    ]));
    out.push(c.cmd_str(&["ACL", "DRYRUN", "guide", "GET", "cache:foo"]));
    out.push(c.cmd_str(&["SET", "cache:foo", "okval"]));

    // Live authenticated execution must honor declaration order (`+@read` overrides earlier `-get`).
    let mut authed = RespClient::connect(addr);
    out.push(authed.cmd_str(&["AUTH", "guide", "ignored"]));
    out.push(authed.cmd_str(&["GET", "cache:foo"]));

    out.push(c.cmd_str(&["ACL", "SETUSER", "guide", "-get"]));
    out.push(c.cmd_str(&["ACL", "DRYRUN", "guide", "GET", "cache:foo"]));
    out.push(authed.cmd_str(&["GET", "cache:foo"]));

    out.push(c.cmd_str(&["ACL", "SETUSER", "guide", "+get"]));
    out.push(c.cmd_str(&["ACL", "DRYRUN", "guide", "GET", "outside"]));
    out.push(authed.cmd_str(&["GET", "outside"]));
    drop(authed);
    out.push(c.cmd_str(&["ACL", "DELUSER", "guide"]));

    // CLIENT PAUSE WRITE admission ordering: arity and ACL errors must fail
    // immediately without waiting for UNPAUSE, while a valid write waits.
    out.push(c.cmd_str(&["ACL", "SETUSER", "viewer", "on", "nopass", "~FOO", "+get"]));
    let mut c_arity = RespClient::connect(addr);
    let mut c_noperm = RespClient::connect(addr);
    assert_eq!(
        c_noperm.cmd_str(&["AUTH", "viewer", "ignored"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let mut c_writer = RespClient::connect(addr);
    out.push(c.cmd_str(&["CLIENT", "PAUSE", "3000", "WRITE"]));
    c_arity.send_only(&[b"SET", b"FOO"]);
    c_noperm.send_only(&[b"INCR", b"FOO"]);
    c_writer.send_only(&[b"INCR", b"FOO"]);
    thread::sleep(Duration::from_millis(80));
    out.push(
        c_arity
            .try_read_frame_timeout(Duration::from_millis(200))
            .expect("bad-arity SET must fail immediately during CLIENT PAUSE WRITE"),
    );
    out.push(
        c_noperm
            .try_read_frame_timeout(Duration::from_millis(200))
            .expect("NOPERM INCR must fail immediately during CLIENT PAUSE WRITE"),
    );
    assert!(
        c_writer
            .try_read_frame_timeout(Duration::from_millis(120))
            .is_none(),
        "valid write must remain parked while CLIENT PAUSE WRITE is active"
    );
    out.push(c.cmd_str(&["CLIENT", "UNPAUSE"]));
    out.push(c_writer.read_frame());
    out
}

#[test]
fn acl_rule_ordering_and_pause_admission_match_redis_724() {
    let fr_dir = unique_temp_dir("audit11-acl-fr");
    let fr = ServerGuard::spawn_fr(&fr_dir, &[]);
    let fr_out = run_acl_and_pause_scenario(fr.addr);

    assert_eq!(fr_out[1], RespFrame::SimpleString("OK".to_string()));
    assert_eq!(fr_out[4], RespFrame::BulkString(Some(b"okval".to_vec())));
    assert_eq!(
        fr_out[7],
        RespFrame::Error(
            "NOPERM User guide has no permissions to run the 'get' command".to_string()
        )
    );
    assert_eq!(
        fr_out[10],
        RespFrame::Error("NOPERM No permissions to access a key".to_string())
    );
    assert_eq!(fr_out.last(), Some(&RespFrame::Integer(1)));

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("audit11-acl-rd");
        let rd = ServerGuard::spawn_redis(&redis_bin, &rd_dir, &[]);
        let rd_out = run_acl_and_pause_scenario(rd.addr);
        assert_eq!(
            fr_out, rd_out,
            "ACL ordering + CLIENT PAUSE WRITE must match pinned Redis 7.2.4 verbatim"
        );
    }
}

fn run_tracking_pressure_and_broken_redirect(
    addr: SocketAddr,
) -> (Vec<RespFrame>, RespFrame, bool) {
    let mut c = RespClient::connect(addr);
    let _ = c.cmd_str(&["HELLO", "3"]);

    // 1. Broken redirect to a nonexistent client ID.
    let missing_redir = c.cmd_str(&["CLIENT", "TRACKING", "ON", "REDIRECT", "999999"]);

    // 2. Broken redirect after a live target disconnects.
    let mut target = RespClient::connect(addr);
    let RespFrame::Integer(target_id) = target.cmd_str(&["CLIENT", "ID"]) else {
        panic!("expected integer CLIENT ID");
    };
    let target_id_str = target_id.to_string();
    assert_eq!(
        c.cmd_str(&["CLIENT", "TRACKING", "ON", "REDIRECT", &target_id_str]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        c.cmd_str(&["SET", "redir-key", "v1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        c.cmd_str(&["GET", "redir-key"]),
        RespFrame::BulkString(Some(b"v1".to_vec()))
    );
    drop(target);
    thread::sleep(Duration::from_millis(80));
    let mut writer = RespClient::connect(addr);
    assert_eq!(
        writer.cmd_str(&["SET", "redir-key", "v2"]),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(writer);
    thread::sleep(Duration::from_millis(80));

    c.send_only(&[b"PING"]);
    let mut saw_broken_push = false;
    let mut saw_pong = false;
    for _ in 0..4 {
        let Some(frame) = c.try_read_frame_timeout(Duration::from_millis(500)) else {
            break;
        };
        if let RespFrame::Push(items) = &frame
            && items.len() == 2
            && items[0] == RespFrame::BulkString(Some(b"tracking-redir-broken".to_vec()))
            && items[1] == RespFrame::Integer(target_id)
        {
            saw_broken_push = true;
        } else if frame == RespFrame::SimpleString("PONG".to_string()) {
            saw_pong = true;
            break;
        }
    }
    assert!(
        saw_broken_push && saw_pong,
        "expected tracking-redir-broken push for id={target_id} followed by PONG"
    );
    drop(c);

    // 3. Memory pressure + tracked eviction ordering on a single RESP3 connection.
    let mut t = RespClient::connect(addr);
    let _ = t.cmd_str(&["FLUSHALL"]);
    let _ = t.cmd_str(&["HELLO", "3"]);
    let mem_info = bulk_string(&t.cmd_str(&["INFO", "memory"]));
    let used_memory: u64 = parse_info_field(&mem_info, "used_memory")
        .expect("used_memory field")
        .parse()
        .expect("parse used_memory");
    let limit = (used_memory + 102_400).to_string();
    assert_eq!(
        t.cmd_str(&["CONFIG", "SET", "maxmemory-policy", "volatile-random"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        t.cmd_str(&["CONFIG", "SET", "maxmemory", &limit]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        t.cmd_str(&["CLIENT", "TRACKING", "ON"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        t.cmd_str(&["SETEX", "volatile-key", "10000", "x"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        t.cmd_str(&["GET", "volatile-key"]),
        RespFrame::BulkString(Some(b"x".to_vec()))
    );
    assert_eq!(
        t.cmd_str(&["SETBIT", "big-key", "1600000", "0"]),
        RespFrame::Integer(0)
    );
    // Pipeline GETBIT, EXISTS, PING without an intervening INFO call.
    t.send_only(&[b"GETBIT", b"big-key", b"0"]);
    t.send_only(&[b"EXISTS", b"volatile-key"]);
    t.send_only(&[b"PING"]);
    let mut seq = Vec::new();
    for _ in 0..4 {
        let frame = t.read_frame();
        let done = frame == RespFrame::SimpleString("PONG".to_string());
        seq.push(frame);
        if done {
            break;
        }
    }
    assert_eq!(
        t.cmd_str(&["STRLEN", "big-key"]),
        RespFrame::Integer(200_001)
    );
    (seq, missing_redir, saw_broken_push)
}

#[test]
fn memory_pressure_tracking_eviction_and_broken_redirect_match_redis_724() {
    let fr_dir = unique_temp_dir("audit11-track-fr");
    let fr = ServerGuard::spawn_fr(&fr_dir, &[]);
    let (fr_seq, fr_missing, fr_broken) = run_tracking_pressure_and_broken_redirect(fr.addr);

    assert!(fr_broken);
    assert_eq!(
        fr_missing,
        RespFrame::Error("ERR The client ID you want redirect to does not exist".to_string())
    );
    let expected_eviction_seq = vec![
        RespFrame::Push(vec![
            RespFrame::BulkString(Some(b"invalidate".to_vec())),
            RespFrame::Array(Some(vec![RespFrame::BulkString(Some(
                b"volatile-key".to_vec(),
            ))])),
        ]),
        RespFrame::Integer(0),
        RespFrame::Integer(0),
        RespFrame::SimpleString("PONG".to_string()),
    ];
    assert_eq!(
        fr_seq, expected_eviction_seq,
        "eviction invalidation push must precede GETBIT reply"
    );

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("audit11-track-rd");
        let rd = ServerGuard::spawn_redis(&redis_bin, &rd_dir, &[]);
        let (rd_seq, rd_missing, rd_broken) = run_tracking_pressure_and_broken_redirect(rd.addr);
        assert_eq!(fr_missing, rd_missing);
        assert_eq!(fr_broken, rd_broken);
        assert_eq!(
            fr_seq, rd_seq,
            "tracked eviction push ordering must match pinned Redis 7.2.4 byte-for-byte"
        );
    }
}

fn run_geo_scenario(addr: SocketAddr) -> Vec<RespFrame> {
    let mut c = RespClient::connect(addr);
    let mut out = Vec::new();
    // 1. Symmetric equidistant cardinal ring around (0, 0).
    out.push(c.cmd_str(&[
        "GEOADD", "ring", "0", "1", "north", "0", "-1", "south", "1", "0", "east", "-1", "0",
        "west",
    ]));
    for query in [
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYRADIUS",
            "200",
            "km",
            "ASC",
        ][..],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYRADIUS",
            "200",
            "km",
            "DESC",
        ],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYRADIUS",
            "200",
            "km",
            "ASC",
            "COUNT",
            "2",
        ],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYRADIUS",
            "200",
            "km",
            "DESC",
            "COUNT",
            "2",
        ],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYRADIUS",
            "200",
            "km",
            "COUNT",
            "2",
            "ANY",
        ],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYBOX",
            "300",
            "300",
            "km",
            "ASC",
        ],
        &[
            "GEOSEARCH",
            "ring",
            "FROMLONLAT",
            "0",
            "0",
            "BYBOX",
            "300",
            "300",
            "km",
            "DESC",
        ],
        &["GEORADIUS", "ring", "0", "0", "200", "km", "ASC"],
        &["GEORADIUS", "ring", "0", "0", "200", "km", "DESC"],
    ] {
        out.push(c.cmd_str(query));
    }

    // 2. Antimeridian + exact180 boundary cases (formerly pb7zp divergences).
    out.push(c.cmd_str(&[
        "GEOADD",
        "g",
        "180",
        "0",
        "exact180",
        "-180",
        "0",
        "exactneg180",
        "179.99",
        "10",
        "east",
        "-179.99",
        "10",
        "west",
        "179.5",
        "10.5",
        "e2",
        "-179.5",
        "10.5",
        "w2",
    ]));
    for query in [
        &[
            "GEOSEARCH",
            "g",
            "FROMLONLAT",
            "179.99",
            "84",
            "BYBOX",
            "100",
            "40000",
            "km",
            "ASC",
            "WITHCOORD",
        ][..],
        &[
            "GEOSEARCH",
            "g",
            "FROMLONLAT",
            "179.99",
            "84",
            "BYBOX",
            "40000",
            "40000",
            "km",
            "ASC",
            "WITHCOORD",
        ],
        &[
            "GEOSEARCH",
            "g",
            "FROMMEMBER",
            "exact180",
            "BYRADIUS",
            "5000",
            "km",
            "ASC",
        ],
        &[
            "GEOSEARCH",
            "g",
            "FROMMEMBER",
            "exact180",
            "BYBOX",
            "1000",
            "1000",
            "km",
            "ASC",
            "WITHDIST",
        ],
        &[
            "GEOSEARCH",
            "g",
            "FROMMEMBER",
            "exactneg180",
            "BYBOX",
            "1000",
            "1000",
            "km",
            "ASC",
            "WITHDIST",
        ],
        &[
            "GEOSEARCHSTORE",
            "outbox",
            "g",
            "FROMMEMBER",
            "exact180",
            "BYBOX",
            "1000",
            "1000",
            "km",
            "ASC",
            "STOREDIST",
        ],
        &["ZRANGE", "outbox", "0", "-1", "WITHSCORES"],
    ] {
        out.push(c.cmd_str(query));
    }
    out
}

#[test]
fn geo_tied_distances_and_antimeridian_match_redis_724() {
    let fr_dir = unique_temp_dir("audit11-geo-fr");
    let fr = ServerGuard::spawn_fr(&fr_dir, &[]);
    let fr_out = run_geo_scenario(fr.addr);

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("audit11-geo-rd");
        let rd = ServerGuard::spawn_redis(&redis_bin, &rd_dir, &[]);
        let rd_out = run_geo_scenario(rd.addr);
        for (idx, (got, exp)) in fr_out.iter().zip(rd_out.iter()).enumerate() {
            assert_eq!(
                got, exp,
                "GEO query #{idx} diverged from pinned Redis 7.2.4"
            );
        }
        assert_eq!(fr_out.len(), rd_out.len());
    }
}

fn run_quoted_function_scenario(addr: SocketAddr) -> Vec<RespFrame> {
    let mut c = RespClient::connect(addr);
    let lib_dq = "#!lua name=\"prices\"\nredis.register_function(\"price\", function(keys, args) return 7 end)";
    let lib_sq = "#!lua name='prices_sq'\nredis.register_function('price_sq', function(keys, args) return 9 end)";
    let mut out = vec![
        c.cmd_str(&["FUNCTION", "LOAD", lib_dq]),
        c.cmd_str(&["FCALL", "price", "0"]),
        c.cmd_str(&["FUNCTION", "LOAD", lib_sq]),
        c.cmd_str(&["FCALL", "price_sq", "0"]),
        c.cmd_str(&["FUNCTION", "LIST", "WITHCODE"]),
    ];
    let dumped = c.cmd_str(&["FUNCTION", "DUMP"]);
    let RespFrame::BulkString(Some(dump_bytes)) = dumped else {
        panic!("expected bulk string from FUNCTION DUMP, got {dumped:?}");
    };
    out.push(c.cmd_str(&["FUNCTION", "FLUSH"]));
    out.push(c.cmd(&[b"FUNCTION", b"RESTORE", &dump_bytes]));
    out.push(c.cmd_str(&["FCALL", "price", "0"]));
    out.push(c.cmd_str(&["FCALL", "price_sq", "0"]));
    out
}

#[test]
fn quoted_function_metadata_survives_rdb_and_aof_restart_and_matches_redis_724() {
    let fr_dir = unique_temp_dir("audit11-fn-fr");
    let fr = ServerGuard::spawn_fr(&fr_dir, &["--dbfilename", "fn.rdb"]);
    let fr_out = run_quoted_function_scenario(fr.addr);
    assert_eq!(fr_out[0], RespFrame::BulkString(Some(b"prices".to_vec())));
    assert_eq!(fr_out[1], RespFrame::Integer(7));
    assert_eq!(
        fr_out[2],
        RespFrame::BulkString(Some(b"prices_sq".to_vec()))
    );
    assert_eq!(fr_out[3], RespFrame::Integer(9));
    assert_eq!(fr_out[7], RespFrame::Integer(7));
    assert_eq!(fr_out[8], RespFrame::Integer(9));

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("audit11-fn-rd");
        let rd = ServerGuard::spawn_redis(&redis_bin, &rd_dir, &[]);
        let rd_out = run_quoted_function_scenario(rd.addr);
        // Compare all non-order-sensitive replies (LOAD/FCALL/FLUSH/RESTORE/FCALL).
        for idx in [0, 1, 2, 3, 5, 6, 7, 8] {
            assert_eq!(
                fr_out[idx], rd_out[idx],
                "quoted FUNCTION step #{idx} diverged from pinned Redis 7.2.4"
            );
        }
    }

    // Persist to RDB, restart cleanly, verify both quoted-header libraries reload.
    {
        let mut c = RespClient::connect(fr.addr);
        assert_eq!(
            c.cmd_str(&["SAVE"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    fr.stop();

    let fr_restarted = ServerGuard::spawn_fr(&fr_dir, &["--dbfilename", "fn.rdb"]);
    {
        let mut c = RespClient::connect(fr_restarted.addr);
        assert_eq!(c.cmd_str(&["FCALL", "price", "0"]), RespFrame::Integer(7));
        assert_eq!(
            c.cmd_str(&["FCALL", "price_sq", "0"]),
            RespFrame::Integer(9)
        );
    }
    fr_restarted.stop();

    // Also test AOF persistence & restart for quoted-header libraries.
    let aof_dir = unique_temp_dir("audit11-fn-aof");
    let fr_aof = ServerGuard::spawn_fr(
        &aof_dir,
        &["--appendonly", "yes", "--appendfsync", "always"],
    );
    {
        let mut c = RespClient::connect(fr_aof.addr);
        let lib_dq = "#!lua name=\"prices\"\nredis.register_function(\"price\", function(keys, args) return 7 end)";
        assert_eq!(
            c.cmd_str(&["FUNCTION", "LOAD", lib_dq]),
            RespFrame::BulkString(Some(b"prices".to_vec()))
        );
        assert_eq!(c.cmd_str(&["FCALL", "price", "0"]), RespFrame::Integer(7));
    }
    fr_aof.stop();

    let fr_aof_restarted = ServerGuard::spawn_fr(
        &aof_dir,
        &["--appendonly", "yes", "--appendfsync", "always"],
    );
    {
        let mut c = RespClient::connect(fr_aof_restarted.addr);
        assert_eq!(c.cmd_str(&["FCALL", "price", "0"]), RespFrame::Integer(7));
    }
}

#[test]
fn hash_field_expiry_restart_with_flag_enabled_and_disabled() {
    let dir = unique_temp_dir("audit11-field-ttl");

    // 1. Boot with --enable-hash-field-ttl yes, create expiring + persistent fields, SAVE.
    let srv_on = ServerGuard::spawn_fr(
        &dir,
        &["--enable-hash-field-ttl", "yes", "--dbfilename", "fttl.rdb"],
    );
    {
        let mut c = RespClient::connect(srv_on.addr);
        assert_eq!(
            c.cmd_str(&[
                "HSET",
                "acct",
                "short_tok",
                "s1",
                "long_tok",
                "l1",
                "keep",
                "stable"
            ]),
            RespFrame::Integer(3)
        );
        assert_eq!(
            c.cmd_str(&["HEXPIRE", "acct", "2", "FIELDS", "1", "short_tok"]),
            RespFrame::Array(Some(vec![RespFrame::Integer(1)]))
        );
        assert_eq!(
            c.cmd_str(&["HEXPIRE", "acct", "3600", "FIELDS", "1", "long_tok"]),
            RespFrame::Array(Some(vec![RespFrame::Integer(1)]))
        );
        assert_eq!(
            c.cmd_str(&["SAVE"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    srv_on.stop();

    // 2. Restart with --enable-hash-field-ttl yes: live deadlines persist across restart.
    let srv_restarted_on = ServerGuard::spawn_fr(
        &dir,
        &["--enable-hash-field-ttl", "yes", "--dbfilename", "fttl.rdb"],
    );
    {
        let mut c = RespClient::connect(srv_restarted_on.addr);
        let RespFrame::Array(Some(ttls)) =
            c.cmd_str(&["HTTL", "acct", "FIELDS", "2", "long_tok", "keep"])
        else {
            panic!("expected array from HTTL");
        };
        assert_eq!(ttls.len(), 2);
        let RespFrame::Integer(long_ttl) = ttls[0] else {
            panic!("expected integer HTTL, got {:?}", ttls[0]);
        };
        assert!(
            (3500..=3600).contains(&long_ttl),
            "expected live long_tok HTTL near 3600 after restart, got {long_ttl}"
        );
        assert_eq!(ttls[1], RespFrame::Integer(-1));
        assert_eq!(
            c.cmd_str(&["HGET", "acct", "long_tok"]),
            RespFrame::BulkString(Some(b"l1".to_vec()))
        );
        assert_eq!(
            c.cmd_str(&["HGET", "acct", "keep"]),
            RespFrame::BulkString(Some(b"stable".to_vec()))
        );
    }
    srv_restarted_on.stop();

    // Wait past short_tok's 2-second deadline before restarting with flag disabled.
    thread::sleep(Duration::from_millis(2300));

    // 3. Restart the SAME snapshot with --enable-hash-field-ttl no (default 7.2.4 parity):
    //    - HTTL / HEXPIRE / HPERSIST must be refused as unknown commands,
    //    - live fields remain readable,
    //    - elapsed short_tok deadline is honored (not resurrected!).
    let srv_restarted_off = ServerGuard::spawn_fr(
        &dir,
        &["--enable-hash-field-ttl", "no", "--dbfilename", "fttl.rdb"],
    );
    {
        let mut c = RespClient::connect(srv_restarted_off.addr);
        match c.cmd_str(&["HTTL", "acct", "FIELDS", "1", "long_tok"]) {
            RespFrame::Error(msg) => assert!(
                msg.contains("unknown command"),
                "HTTL with flag disabled must be unknown command, got {msg}"
            ),
            other => panic!("expected unknown command error for HTTL, got {other:?}"),
        }
        match c.cmd_str(&["HEXPIRE", "acct", "60", "FIELDS", "1", "keep"]) {
            RespFrame::Error(msg) => assert!(
                msg.contains("unknown command"),
                "HEXPIRE with flag disabled must be unknown command, got {msg}"
            ),
            other => panic!("expected unknown command error for HEXPIRE, got {other:?}"),
        }
        assert_eq!(
            c.cmd_str(&["HGET", "acct", "long_tok"]),
            RespFrame::BulkString(Some(b"l1".to_vec()))
        );
        assert_eq!(
            c.cmd_str(&["HGET", "acct", "keep"]),
            RespFrame::BulkString(Some(b"stable".to_vec()))
        );
        assert_eq!(
            c.cmd_str(&["HGET", "acct", "short_tok"]),
            RespFrame::BulkString(None),
            "elapsed field deadline must remain expired even when flag is disabled on restart"
        );
    }
}

#[test]
fn script_debug_real_stepping_and_debug_noop_rejection() {
    let dir = unique_temp_dir("audit11-debug");
    let srv = ServerGuard::spawn_fr(&dir, &["--enable-debug-command", "yes"]);

    // 1. SCRIPT DEBUG YES: real line-by-line stepping on repeat..until + write rollback!
    let mut dbg = RespClient::connect(srv.addr);
    let mut observer = RespClient::connect(srv.addr);
    assert_eq!(
        dbg.cmd_str(&["SCRIPT", "DEBUG", "YES"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let repeat_script = "local n = 0\nrepeat\n redis.call('SET', 'dbg_k', tostring(n + 1))\n n = n + 1\nuntil n == 2\nreturn n";
    let stop1 = dbg.cmd_str(&["EVAL", repeat_script, "0"]);
    let RespFrame::Array(Some(lines1)) = stop1 else {
        panic!("expected debugger stop array on line 1, got {stop1:?}");
    };
    let joined1: String = lines1
        .iter()
        .map(|f| match f {
            RespFrame::BulkString(Some(b)) => String::from_utf8_lossy(b).into_owned(),
            RespFrame::SimpleString(s) => s.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined1.contains("* Stopped at 1,"),
        "SCRIPT DEBUG YES must genuinely stop at line 1, got:\n{joined1}"
    );
    // Step to completion (`c` continues until `<endsession>`).
    let cont_reply = dbg.cmd_str(&["c"]);
    let RespFrame::Array(Some(cont_lines)) = cont_reply else {
        panic!("expected continue frame array, got {cont_reply:?}");
    };
    assert!(
        cont_lines.iter().any(|f| match f {
            RespFrame::BulkString(Some(b)) => b == b"<endsession>",
            RespFrame::SimpleString(s) => s == "<endsession>",
            _ => false,
        }),
        "expected <endsession> marker, got {cont_lines:?}"
    );
    let final_result = dbg.read_frame();
    assert_eq!(final_result, RespFrame::Integer(2));
    // YES mode MUST have rolled back `dbg_k` so the second connection never sees it!
    assert_eq!(
        observer.cmd_str(&["GET", "dbg_k"]),
        RespFrame::BulkString(None),
        "SCRIPT DEBUG YES must isolate and roll back writes"
    );
    drop(dbg);

    // SCRIPT DEBUG SYNC MUST persist writes.
    let mut dbg_sync = RespClient::connect(srv.addr);
    assert_eq!(
        dbg_sync.cmd_str(&["SCRIPT", "DEBUG", "SYNC"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let _stop = dbg_sync.cmd_str(&[
        "EVAL",
        "redis.call('SET', 'dbg_sync_k', '4')\nreturn 4",
        "0",
    ]);
    let _cont = dbg_sync.cmd_str(&["c"]);
    assert_eq!(dbg_sync.read_frame(), RespFrame::Integer(4));
    assert_eq!(
        observer.cmd_str(&["GET", "dbg_sync_k"]),
        RespFrame::BulkString(Some(b"4".to_vec())),
        "SCRIPT DEBUG SYNC must persist writes"
    );
    drop(dbg_sync);

    // 2. DEBUG HTSTATS-KEY & DEBUG HTSTATS must fail closed (never fake "No stats available").
    let mut c = RespClient::connect(srv.addr);
    // Populate a hashtable-encoded hash (>512 fields) and skiplist zset (>128 members).
    let mut hargs: Vec<String> = vec!["HSET".into(), "bighash".into()];
    for i in 0..520 {
        hargs.push(format!("f{i}"));
        hargs.push(format!("v{i}"));
    }
    let hrefs: Vec<&str> = hargs.iter().map(String::as_str).collect();
    assert_eq!(c.cmd_str(&hrefs), RespFrame::Integer(520));
    assert_eq!(
        c.cmd_str(&["OBJECT", "ENCODING", "bighash"]),
        RespFrame::BulkString(Some(b"hashtable".to_vec()))
    );
    match c.cmd_str(&["DEBUG", "HTSTATS-KEY", "bighash"]) {
        RespFrame::Error(msg) => assert!(
            msg.contains("not supported"),
            "DEBUG HTSTATS-KEY on hashtable must return explicit unsupported error, got: {msg}"
        ),
        other => panic!("DEBUG HTSTATS-KEY must not fabricate stats, got: {other:?}"),
    }
    assert_eq!(
        c.cmd_str(&["DEBUG", "HTSTATS-KEY", "missing_key"]),
        RespFrame::Error("ERR no such key".to_string())
    );
    assert_eq!(
        c.cmd_str(&["SET", "plainstr", "hello"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        c.cmd_str(&["DEBUG", "HTSTATS-KEY", "plainstr"]),
        RespFrame::Error(
            "ERR The value stored at the specified key is not represented using an hash table"
                .to_string()
        )
    );
    match c.cmd_str(&["DEBUG", "HTSTATS", "0"]) {
        RespFrame::Error(msg) => assert!(
            msg.contains("not supported"),
            "DEBUG HTSTATS must return explicit unsupported error, got: {msg}"
        ),
        other => panic!("DEBUG HTSTATS must not fabricate stats, got: {other:?}"),
    }

    // 3. All other unavailable no-op DEBUG subcommands must fail closed (never fake +OK).
    assert_eq!(
        c.cmd_str(&["RPUSH", "lp_list", "a", "b"]),
        RespFrame::Integer(2)
    );
    let mut biglist: Vec<String> = vec!["RPUSH".into(), "ql_list".into()];
    for _ in 0..200 {
        biglist.push("x".repeat(100));
    }
    let biglist_refs: Vec<&str> = biglist.iter().map(String::as_str).collect();
    assert_eq!(c.cmd_str(&biglist_refs), RespFrame::Integer(200));

    for cmd in [
        &["DEBUG", "LEAK", "payload"][..],
        &["DEBUG", "AOF-FLUSH-SLEEP", "1000"],
        &["DEBUG", "SET-SKIP-CHECKSUM-VALIDATION", "1"],
        &["DEBUG", "LISTPACK", "lp_list"],
        &["DEBUG", "QUICKLIST", "ql_list"],
        &["DEBUG", "DROP-CLUSTER-PACKET-FILTER", "0"],
        &["DEBUG", "REPLYBUFFER", "PEAK-RESET-TIME", "NEVER"],
        &["DEBUG", "REPLYBUFFER", "RESIZING", "0"],
    ] {
        match c.cmd_str(cmd) {
            RespFrame::Error(msg) => assert!(
                msg.contains("not supported"),
                "{cmd:?} must return explicit unsupported error, got: {msg}"
            ),
            other => panic!("{cmd:?} must not return a fake OK/canned reply, got: {other:?}"),
        }
    }

    // 4. Wired DEBUG subcommands have independently observable real effects.
    assert_eq!(
        c.cmd_str(&[
            "RPUSH",
            "qpt_list",
            "tiny",
            "longer-than-ten-bytes",
            "also-exceeds-ten"
        ]),
        RespFrame::Integer(3)
    );
    assert_eq!(
        c.cmd_str(&["OBJECT", "ENCODING", "qpt_list"]),
        RespFrame::BulkString(Some(b"listpack".to_vec()))
    );
    assert_eq!(
        c.cmd_str(&["DEBUG", "QUICKLIST-PACKED-THRESHOLD", "10b"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        c.cmd_str(&["OBJECT", "ENCODING", "qpt_list"]),
        RespFrame::BulkString(Some(b"quicklist".to_vec()))
    );
    let RespFrame::SimpleString(dbg_obj) = c.cmd_str(&["DEBUG", "OBJECT", "qpt_list"]) else {
        panic!("expected SimpleString from DEBUG OBJECT");
    };
    assert!(
        dbg_obj.contains("ql_nodes:3 "),
        "DEBUG QUICKLIST-PACKED-THRESHOLD must split >=10b items into plain nodes: {dbg_obj}"
    );
    assert_eq!(
        c.cmd_str(&["DEBUG", "QUICKLIST-PACKED-THRESHOLD", "0"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        c.cmd_str(&["DEBUG", "STRINGMATCH-TEST"]),
        RespFrame::SimpleString("Apparently Redis did not crash: test passed".to_string())
    );

    let repl_before = bulk_string(&c.cmd_str(&["INFO", "replication"]));
    let id_before = parse_info_field(&repl_before, "master_replid").expect("master_replid before");
    assert_eq!(
        c.cmd_str(&["DEBUG", "CHANGE-REPL-ID"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let repl_after = bulk_string(&c.cmd_str(&["INFO", "replication"]));
    let id_after = parse_info_field(&repl_after, "master_replid").expect("master_replid after");
    assert_ne!(
        id_before, id_after,
        "DEBUG CHANGE-REPL-ID must genuinely rotate master_replid"
    );
}
