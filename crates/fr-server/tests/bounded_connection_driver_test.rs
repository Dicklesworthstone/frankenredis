//! Real-server, pinned-Redis differential, deterministic-time, and real-socket
//! acceptance tests for bounded connection work, cancellation, and separated
//! driver progression (#8).

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_eventloop::{ConnectionWorkBudget, OperationContext};
use fr_protocol::{RespFrame, parse_frame};
use fr_runtime::Runtime;
use fr_server::driver::{
    HostedServerDriver, MemoryTransportEndpoint, MioTcpDriver, ReadinessEvent,
};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_frankenredis")
}

fn find_pinned_redis_server() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("../../legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("legacy_redis_code/redis/src/redis-server"),
        PathBuf::from("/dp/frankenredis/legacy_redis_code/redis/src/redis-server"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn reserve_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(28000);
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
        let _ = stream.set_nodelay(true);
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write raw bytes");
        self.stream.flush().expect("flush raw bytes");
    }

    fn send_no_wait(&mut self, parts: &[&[u8]]) {
        let wire = encode_command(parts);
        self.write_raw(&wire);
    }

    fn read_frame(&mut self) -> RespFrame {
        let mut chunk = [0u8; 8192];
        loop {
            if let Ok(parsed) = parse_frame(&self.buf) {
                let frame = parsed.frame;
                self.buf.drain(..parsed.consumed);
                return frame;
            }
            let n = self.stream.read(&mut chunk).expect("read RESP frame");
            assert!(n > 0, "unexpected EOF while reading RESP frame");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn cmd(&mut self, parts: &[&[u8]]) -> RespFrame {
        self.send_no_wait(parts);
        self.read_frame()
    }
}

fn parse_all_frames(bytes: &[u8]) -> Vec<RespFrame> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let parsed = parse_frame(&bytes[pos..]).expect("complete RESP frame in output");
        out.push(parsed.frame);
        pos += parsed.consumed;
    }
    out
}

fn info_field_u64(client: &mut RespClient, section: &str, field: &str) -> u64 {
    let RespFrame::BulkString(Some(bytes)) = client.cmd(&[b"INFO", section.as_bytes()]) else {
        panic!("expected INFO {section} bulk string");
    };
    let text = String::from_utf8_lossy(&bytes);
    let prefix = format!("{field}:");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            return rest.trim().parse::<u64>().unwrap_or_else(|e| {
                panic!("failed to parse {field} from {line:?}: {e}");
            });
        }
    }
    panic!("missing field {field} in INFO {section}:\n{text}");
}

struct ManagedServer {
    child: Child,
    addr: SocketAddr,
}

impl ManagedServer {
    fn spawn_frankenredis(dir: &Path) -> Self {
        let port = reserve_port();
        let log_path = dir.join("frankenredis.log");
        let log_file = fs::File::create(&log_path).expect("create log");
        let child = Command::new(bin_path())
            .args([
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--save",
                "",
                "--appendonly",
                "no",
            ])
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .expect("spawn frankenredis");
        Self::wait_ready(child.id(), child, port, &log_path)
    }

    fn spawn_redis(redis_bin: &Path, dir: &Path) -> Self {
        let port = reserve_port();
        let log_path = dir.join("redis.log");
        let log_file = fs::File::create(&log_path).expect("create redis log");
        let child = Command::new(redis_bin)
            .args([
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--save",
                "",
                "--appendonly",
                "no",
                "--dir",
                dir.to_str().expect("utf8 dir"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .expect("spawn pinned redis-server");
        Self::wait_ready(child.id(), child, port, &log_path)
    }

    fn wait_ready(_pid: u32, mut child: Child, port: u16, log_path: &Path) -> Self {
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("socket addr");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if TcpStream::connect(addr).is_ok() {
                return Self { child, addr };
            }
            if let Ok(Some(status)) = child.try_wait() {
                let logs = fs::read_to_string(log_path).unwrap_or_default();
                panic!("server exited early ({status}) before binding {addr}:\n{logs}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {addr}:\n{}",
                fs::read_to_string(log_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for ManagedServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_mixed_workload_against(addr: SocketAddr, engine_name: &str) {
    let mut admin = RespClient::connect(addr);
    assert_eq!(
        admin.cmd(&[
            b"CONFIG",
            b"SET",
            b"client-output-buffer-limit",
            b"normal 262144 131072 1",
        ]),
        RespFrame::SimpleString("OK".to_string()),
        "{engine_name}: set client-output-buffer-limit"
    );
    assert_eq!(
        admin.cmd(&[b"SET", b"small:key", b"small-ok"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let big_val = vec![b'V'; 32 * 1024];
    assert_eq!(
        admin.cmd(&[b"SET", b"big:val", &big_val]),
        RespFrame::SimpleString("OK".to_string())
    );

    // 1. Start a blocked BLPOP client.
    let mut blocker = RespClient::connect(addr);
    blocker.send_no_wait(&[b"BLPOP", b"mix:queue", b"5"]);
    let wait_blocked_deadline = Instant::now() + Duration::from_secs(3);
    while info_field_u64(&mut admin, "clients", "blocked_clients") < 1 {
        assert!(
            Instant::now() < wait_blocked_deadline,
            "{engine_name}: blocker did not register in INFO clients"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // 2. Start a slow consumer that requests ~8 MiB of output without reading.
    let slow_done = Arc::new(AtomicBool::new(false));
    let slow_done_bg = Arc::clone(&slow_done);
    let slow_handle = thread::spawn(move || {
        let mut sock = TcpStream::connect(addr).expect("connect slow consumer");
        let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
        let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
        let req = encode_command(&[b"GET", b"big:val"]);
        let mut burst = Vec::with_capacity(req.len() * 64);
        for _ in 0..64 {
            burst.extend_from_slice(&req);
        }
        // Keep pushing until server disconnects the slow consumer for exceeding output limit.
        let mut disconnected = false;
        for _ in 0..8 {
            if sock.write_all(&burst).is_err() {
                disconnected = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // Even if writes landed in kernel send buffer, reading must eventually hit EOF/error.
        if !disconnected {
            let mut drain = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                match sock.read(&mut drain) {
                    Ok(0) | Err(_) => {
                        disconnected = true;
                        break;
                    }
                    Ok(_) => {
                        // Do not keep draining fast; pause to let soft/hard limit trigger.
                        let _ = sock.write_all(&burst);
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        slow_done_bg.store(true, Ordering::Release);
        disconnected
    });

    // 3. Drive a large 3,000-command pipeline on one thread while running small interactive
    //    reads on another thread concurrently.
    const PIPE_COUNT: usize = 3_000;
    let pipe_handle = thread::spawn(move || {
        let mut pipe = RespClient::connect(addr);
        let mut batch = Vec::with_capacity(PIPE_COUNT * 40);
        for _ in 0..PIPE_COUNT {
            batch.extend_from_slice(&encode_command(&[b"INCR", b"mix:pipe:counter"]));
        }
        // Stream from a writer thread so TCP receive/send buffers never deadlock.
        let mut writer = pipe.stream.try_clone().expect("clone pipeline stream");
        let write_thr = thread::spawn(move || {
            writer.write_all(&batch).expect("write pipeline batch");
            writer.flush().expect("flush pipeline batch");
        });
        for expected in 1..=(PIPE_COUNT as i64) {
            assert_eq!(
                pipe.read_frame(),
                RespFrame::Integer(expected),
                "pipeline reply out of order at {expected}"
            );
        }
        write_thr.join().expect("pipeline writer join");
    });

    let small_handle = thread::spawn(move || {
        let mut small = RespClient::connect(addr);
        let mut max_single_ms = 0u128;
        for _ in 0..80 {
            let start = Instant::now();
            assert_eq!(
                small.cmd(&[b"GET", b"small:key"]),
                RespFrame::BulkString(Some(b"small-ok".to_vec()))
            );
            max_single_ms = max_single_ms.max(start.elapsed().as_millis());
        }
        max_single_ms
    });

    // 4. Wake the blocked client during the active mixed workload.
    assert_eq!(
        admin.cmd(&[b"RPUSH", b"mix:queue", b"job-42"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        blocker.read_frame(),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"mix:queue".to_vec())),
            RespFrame::BulkString(Some(b"job-42".to_vec())),
        ])),
        "{engine_name}: BLPOP waiter must wake with exact item"
    );

    pipe_handle.join().expect("pipeline thread join");
    let max_small_ms = small_handle.join().expect("small reads thread join");
    let slow_disconnected = slow_handle.join().expect("slow consumer thread join");

    assert!(
        max_small_ms < 2_000,
        "{engine_name}: interactive small GET stalled for {max_small_ms}ms under pipeline + slow consumer"
    );
    assert!(
        slow_disconnected,
        "{engine_name}: slow consumer must be disconnected under client-output-buffer-limit"
    );
    assert_eq!(
        admin.cmd(&[b"GET", b"mix:pipe:counter"]),
        RespFrame::BulkString(Some(PIPE_COUNT.to_string().into_bytes())),
        "{engine_name}: pipeline final counter mismatch"
    );
    assert_eq!(
        info_field_u64(&mut admin, "clients", "blocked_clients"),
        0,
        "{engine_name}: blocked_clients must return to 0"
    );
}

#[test]
fn real_server_mixed_workload_bounds_and_redis_protocol_parity() {
    let fr_dir = unique_temp_dir("fr-mixed-workload");
    let fr = ManagedServer::spawn_frankenredis(&fr_dir);
    run_mixed_workload_against(fr.addr, "frankenredis");

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("redis-mixed-workload");
        let rd = ManagedServer::spawn_redis(&redis_bin, &rd_dir);
        run_mixed_workload_against(rd.addr, "redis-7.2.4");
    }
}

fn run_disconnect_expire_tx_checks(addr: SocketAddr, engine_name: &str) {
    let mut admin = RespClient::connect(addr);

    // A. Disconnect two blocked BLPOP clients and one WAIT client; surviving BLPOP waiter
    //    gets ONLY the first pushed item, and the second stays in the list (zero stolen items).
    let mut dead1 = RespClient::connect(addr);
    let mut dead2 = RespClient::connect(addr);
    let mut dead_wait = RespClient::connect(addr);
    let mut survivor = RespClient::connect(addr);

    dead1.send_no_wait(&[b"BLPOP", b"disc:list", b"10"]);
    dead2.send_no_wait(&[b"BLPOP", b"disc:list", b"10"]);
    dead_wait.send_no_wait(&[b"WAIT", b"1", b"5000"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while info_field_u64(&mut admin, "clients", "blocked_clients") < 3 {
        assert!(
            Instant::now() < deadline,
            "{engine_name}: 3 initial waiters did not block"
        );
        thread::sleep(Duration::from_millis(10));
    }
    survivor.send_no_wait(&[b"BLPOP", b"disc:list", b"10"]);
    while info_field_u64(&mut admin, "clients", "blocked_clients") < 4 {
        assert!(
            Instant::now() < deadline,
            "{engine_name}: 4th waiter did not block"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Abruptly close dead1, dead2, and dead_wait.
    let _ = dead1.stream.shutdown(Shutdown::Both);
    let _ = dead2.stream.shutdown(Shutdown::Both);
    let _ = dead_wait.stream.shutdown(Shutdown::Both);
    drop(dead1);
    drop(dead2);
    drop(dead_wait);

    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    while info_field_u64(&mut admin, "clients", "blocked_clients") != 1 {
        assert!(
            Instant::now() < cleanup_deadline,
            "{engine_name}: orphan waiters remained after disconnect (blocked_clients={})",
            info_field_u64(&mut admin, "clients", "blocked_clients")
        );
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        admin.cmd(&[b"RPUSH", b"disc:list", b"elem-1", b"elem-2"]),
        RespFrame::Integer(2)
    );
    assert_eq!(
        survivor.read_frame(),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"disc:list".to_vec())),
            RespFrame::BulkString(Some(b"elem-1".to_vec())),
        ])),
        "{engine_name}: surviving waiter must receive elem-1"
    );
    assert_eq!(
        admin.cmd(&[b"LRANGE", b"disc:list", b"0", b"-1"]),
        RespFrame::Array(Some(vec![RespFrame::BulkString(Some(b"elem-2".to_vec()))])),
        "{engine_name}: dead waiters must NOT steal elem-2"
    );
    assert_eq!(info_field_u64(&mut admin, "clients", "blocked_clients"), 0);
    assert_eq!(
        info_field_u64(&mut admin, "clients", "total_blocking_keys"),
        0
    );

    // B. CLIENT KILL and CLIENT UNBLOCK on blocked waiters leave zero orphan waiters.
    let mut kill_waiter = RespClient::connect(addr);
    let RespFrame::Integer(kill_id) = kill_waiter.cmd(&[b"CLIENT", b"ID"]) else {
        panic!("expected CLIENT ID integer");
    };
    kill_waiter.send_no_wait(&[b"BLPOP", b"kill:list", b"10"]);

    let mut unblock_err_waiter = RespClient::connect(addr);
    let RespFrame::Integer(unblock_err_id) = unblock_err_waiter.cmd(&[b"CLIENT", b"ID"]) else {
        panic!("expected CLIENT ID integer");
    };
    unblock_err_waiter.send_no_wait(&[b"BLPOP", b"kill:list", b"10"]);

    let wait_two = Instant::now() + Duration::from_secs(3);
    while info_field_u64(&mut admin, "clients", "blocked_clients") < 2 {
        assert!(Instant::now() < wait_two);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        admin.cmd(&[b"CLIENT", b"KILL", b"ID", kill_id.to_string().as_bytes()]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        admin.cmd(&[
            b"CLIENT",
            b"UNBLOCK",
            unblock_err_id.to_string().as_bytes(),
            b"ERROR",
        ]),
        RespFrame::Integer(1)
    );
    assert!(
        matches!(unblock_err_waiter.read_frame(), RespFrame::Error(ref e) if e.starts_with("UNBLOCKED")),
        "{engine_name}: CLIENT UNBLOCK ERROR reply mismatch"
    );
    let zero_deadline = Instant::now() + Duration::from_secs(3);
    while info_field_u64(&mut admin, "clients", "blocked_clients") != 0
        || info_field_u64(&mut admin, "clients", "total_blocking_keys") != 0
    {
        assert!(Instant::now() < zero_deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        admin.cmd(&[b"RPUSH", b"kill:list", b"kept"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        admin.cmd(&[b"LRANGE", b"kill:list", b"0", b"-1"]),
        RespFrame::Array(Some(vec![RespFrame::BulkString(Some(b"kept".to_vec()))]))
    );

    // C. Blocked client timeout expiry leaves zero orphan waiters and zero stolen elements.
    let mut exp1 = RespClient::connect(addr);
    let mut exp2 = RespClient::connect(addr);
    exp1.send_no_wait(&[b"BLPOP", b"exp:list", b"0.15"]);
    exp2.send_no_wait(&[b"BLPOP", b"exp:list", b"0.15"]);
    assert_eq!(exp1.read_frame(), RespFrame::Array(None));
    assert_eq!(exp2.read_frame(), RespFrame::Array(None));
    assert_eq!(info_field_u64(&mut admin, "clients", "blocked_clients"), 0);
    assert_eq!(
        info_field_u64(&mut admin, "clients", "total_blocking_keys"),
        0
    );
    assert_eq!(
        admin.cmd(&[b"RPUSH", b"exp:list", b"after-expiry"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        admin.cmd(&[b"LRANGE", b"exp:list", b"0", b"-1"]),
        RespFrame::Array(Some(vec![RespFrame::BulkString(Some(
            b"after-expiry".to_vec()
        ))]))
    );

    // D. Disconnect mid-WATCH/MULTI + non-blocking BLPOP inside EXEC + no-rollback semantics.
    assert_eq!(
        admin.cmd(&[b"SET", b"tx:key", b"orig"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        admin.cmd(&[b"SET", b"tx:str", b"not-an-int"]),
        RespFrame::SimpleString("OK".to_string())
    );
    {
        let mut tx_abort = RespClient::connect(addr);
        assert_eq!(
            tx_abort.cmd(&[b"WATCH", b"tx:key"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            tx_abort.cmd(&[b"MULTI"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            tx_abort.cmd(&[b"SET", b"tx:key", b"never-committed"]),
            RespFrame::SimpleString("QUEUED".to_string())
        );
        let _ = tx_abort.stream.shutdown(Shutdown::Both);
    }
    assert_eq!(
        admin.cmd(&[b"GET", b"tx:key"]),
        RespFrame::BulkString(Some(b"orig".to_vec())),
        "{engine_name}: disconnected uncommitted MULTI must not mutate store"
    );

    // BLPOP inside MULTI/EXEC never blocks and Redis never rolls back prior commands in EXEC.
    let mut tx_client = RespClient::connect(addr);
    assert_eq!(
        tx_client.cmd(&[b"MULTI"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        tx_client.cmd(&[b"BLPOP", b"empty:tx:list", b"5"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    assert_eq!(
        tx_client.cmd(&[b"SET", b"tx:committed", b"kept"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    assert_eq!(
        tx_client.cmd(&[b"INCR", b"tx:str"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    let RespFrame::Array(Some(exec_replies)) = tx_client.cmd(&[b"EXEC"]) else {
        panic!("{engine_name}: expected EXEC array reply");
    };
    assert_eq!(exec_replies.len(), 3);
    assert_eq!(exec_replies[0], RespFrame::Array(None));
    assert_eq!(exec_replies[1], RespFrame::SimpleString("OK".to_string()));
    assert!(matches!(exec_replies[2], RespFrame::Error(_)));
    assert_eq!(
        admin.cmd(&[b"GET", b"tx:committed"]),
        RespFrame::BulkString(Some(b"kept".to_vec())),
        "{engine_name}: Redis EXEC must not roll back committed SET after sibling error"
    );
    assert_eq!(info_field_u64(&mut admin, "clients", "blocked_clients"), 0);
}

#[test]
fn real_server_disconnect_and_expire_blocked_clients_during_commands_and_transactions() {
    let fr_dir = unique_temp_dir("fr-disc-exp-tx");
    let fr = ManagedServer::spawn_frankenredis(&fr_dir);
    run_disconnect_expire_tx_checks(fr.addr, "frankenredis");

    if let Some(redis_bin) = find_pinned_redis_server() {
        let rd_dir = unique_temp_dir("redis-disc-exp-tx");
        let rd = ManagedServer::spawn_redis(&redis_bin, &rd_dir);
        run_disconnect_expire_tx_checks(rd.addr, "redis-7.2.4");
    }
}

#[test]
fn separated_driver_deterministic_time_budgets_cancellation_and_zero_leaks() {
    let budget = ConnectionWorkBudget {
        max_read_bytes_per_turn: 256,
        max_commands_per_turn: 4,
        max_uncontended_commands_per_turn: 4,
        max_reply_bytes_per_turn: 512,
        max_write_bytes_per_turn: 128,
        max_commands_per_tick: 12,
        max_query_buffer_bytes: 64 * 1024,
        max_output_buffer_bytes: 2048,
    };
    let mut driver = HostedServerDriver::new(Runtime::default_strict(), budget);
    let mut now_ms = 10_000u64;

    // Seed small & large values via an admin connection.
    let (admin_ep, admin_peer) = MemoryTransportEndpoint::pair();
    let admin_id = driver
        .accept_connection(admin_ep, OperationContext::new(1, "host:admin"), now_ms)
        .expect("accept admin");
    admin_peer.push_command(&[b"SET", b"small", b"ok"]);
    let big_payload = vec![b'X'; 1024];
    admin_peer.push_command(&[b"SET", b"big", &big_payload]);
    driver.step(&[ReadinessEvent::readable(admin_id)], now_ms);
    assert_eq!(
        parse_all_frames(&admin_peer.take_output()),
        vec![
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::SimpleString("OK".to_string()),
        ]
    );

    // 1. Mixed large pipeline vs small interactive read under tight per-turn bounds.
    let (pipe_ep, pipe_peer) = MemoryTransportEndpoint::pair();
    let pipe_id = driver
        .accept_connection(
            pipe_ep,
            OperationContext::new(101, "zone:batch/pipe"),
            now_ms,
        )
        .expect("accept pipe");

    let (small_ep, small_peer) = MemoryTransportEndpoint::pair();
    let small_id = driver
        .accept_connection(
            small_ep,
            OperationContext::new(102, "zone:interactive/small"),
            now_ms,
        )
        .expect("accept small");

    for _ in 0..24 {
        pipe_peer.push_command(&[b"INCR", b"det:pipe"]);
    }
    small_peer.push_command(&[b"GET", b"small"]);

    // Separated phases: transport reads bounded chunks, then execution runs bounded commands.
    let tr = driver.step_transport(
        &[
            ReadinessEvent::readable(pipe_id),
            ReadinessEvent::readable(small_id),
        ],
        now_ms,
    );
    assert!(
        tr.read_budget_yields >= 1,
        "large pipeline must yield on per-turn read byte cap: {tr:?}"
    );
    let ex = driver.step_commands_and_timers(now_ms);
    assert!(
        ex.command_budget_yields >= 1,
        "large pipeline must yield on per-turn command budget: {ex:?}"
    );
    // Flush outputs in separated transport step.
    driver.step_transport(
        &[
            ReadinessEvent::writable(pipe_id),
            ReadinessEvent::writable(small_id),
        ],
        now_ms,
    );
    // Small interactive read finished IMMEDIATELY on Tick 1 while pipeline is still draining!
    assert_eq!(
        parse_all_frames(&small_peer.take_output()),
        vec![RespFrame::BulkString(Some(b"ok".to_vec()))],
        "small read must complete on tick 1 without waiting for large pipeline"
    );

    // Drain remaining pipeline turns deterministically.
    let mut pipe_out = pipe_peer.take_output();
    for _ in 0..40 {
        now_ms += 1;
        driver.step(&[], now_ms);
        pipe_out.extend_from_slice(&pipe_peer.take_output());
        if !driver.has_immediate_work() && !driver.needs_writable(pipe_id) {
            break;
        }
    }
    let pipe_replies = parse_all_frames(&pipe_out);
    assert_eq!(pipe_replies.len(), 24);
    for (idx, frame) in pipe_replies.into_iter().enumerate() {
        assert_eq!(frame, RespFrame::Integer((idx + 1) as i64));
    }
    let pipe_acct = driver.owner_accounting(101);
    assert_eq!(pipe_acct.commands_executed, 24);
    assert!(pipe_acct.yields_read_budget >= 1);
    assert!(pipe_acct.yields_command_budget >= 1);

    // 2. Slow consumer hits bounded write budget and hard output ceiling without harming peers.
    let (slow_ep, slow_peer) = MemoryTransportEndpoint::pair();
    slow_peer.set_write_window(Some(64));
    let slow_id = driver
        .accept_connection(
            slow_ep,
            OperationContext::new(103, "zone:slow-consumer"),
            now_ms,
        )
        .expect("accept slow");
    for _ in 0..8 {
        slow_peer.push_command(&[b"GET", b"big"]);
    }
    for _ in 0..10 {
        now_ms += 1;
        driver.step(&[ReadinessEvent::readable(slow_id)], now_ms);
        if !driver.is_connected(slow_id) {
            break;
        }
    }
    assert!(
        !driver.is_connected(slow_id) && slow_peer.is_server_closed(),
        "slow consumer must be aborted once queued output exceeds max_output_buffer_bytes"
    );
    let slow_acct = driver.owner_accounting(103);
    assert_eq!(slow_acct.output_limit_aborts, 1);

    // Healthy peer still answers cleanly.
    small_peer.push_command(&[b"PING"]);
    driver.step(&[ReadinessEvent::readable(small_id)], now_ms);
    assert_eq!(
        parse_all_frames(&small_peer.take_output()),
        vec![RespFrame::SimpleString("PONG".to_string())]
    );

    // 3. Explicit cancellation, op-context deadline expiry, command timeout expiry,
    //    and abrupt disconnect of blocked clients — zero orphan waiters, zero stolen items,
    //    zero duplicate wakes!
    let (c_cancel_ep, c_cancel_peer) = MemoryTransportEndpoint::pair();
    let c_cancel_id = driver
        .accept_connection(
            c_cancel_ep,
            OperationContext::new(201, "zone:wait/cancel"),
            now_ms,
        )
        .expect("accept cancel waiter");
    c_cancel_peer.push_command(&[b"BLPOP", b"det:q", b"10"]);

    let (c_opdl_ep, c_opdl_peer) = MemoryTransportEndpoint::pair();
    let op_deadline = now_ms + 500;
    let c_opdl_id = driver
        .accept_connection(
            c_opdl_ep,
            OperationContext::new(202, "zone:wait/op-deadline").with_deadline(op_deadline),
            now_ms,
        )
        .expect("accept op-deadline waiter");
    c_opdl_peer.push_command(&[b"BLPOP", b"det:q", b"10"]);

    let (c_cmddl_ep, c_cmddl_peer) = MemoryTransportEndpoint::pair();
    let c_cmddl_id = driver
        .accept_connection(
            c_cmddl_ep,
            OperationContext::new(203, "zone:wait/cmd-deadline"),
            now_ms,
        )
        .expect("accept cmd-deadline waiter");
    c_cmddl_peer.push_command(&[b"BLPOP", b"det:q", b"0.2"]);

    let (c_disc_ep, c_disc_peer) = MemoryTransportEndpoint::pair();
    let c_disc_id = driver
        .accept_connection(
            c_disc_ep,
            OperationContext::new(204, "zone:wait/disconnect"),
            now_ms,
        )
        .expect("accept disconnect waiter");
    c_disc_peer.push_command(&[b"BLPOP", b"det:q", b"10"]);

    let (c_live_ep, c_live_peer) = MemoryTransportEndpoint::pair();
    let c_live_id = driver
        .accept_connection(
            c_live_ep,
            OperationContext::new(205, "zone:wait/survivor"),
            now_ms,
        )
        .expect("accept survivor waiter");
    c_live_peer.push_command(&[b"BLPOP", b"det:q", b"10"]);

    driver.step(
        &[
            ReadinessEvent::readable(c_cancel_id),
            ReadinessEvent::readable(c_opdl_id),
            ReadinessEvent::readable(c_cmddl_id),
            ReadinessEvent::readable(c_disc_id),
            ReadinessEvent::readable(c_live_id),
        ],
        now_ms,
    );
    let snap_blocked = driver.snapshot();
    assert_eq!(snap_blocked.live_blocked_waiters, 5);
    assert_eq!(snap_blocked.live_blocking_keys, 1);
    assert_eq!(snap_blocked.runtime_blocked_client_ids, 5);
    // Exact deterministic next timer matches the 0.2s = 200ms command timeout.
    assert_eq!(driver.next_deadline_ms(now_ms), Some(now_ms + 200));

    // Cancel c_cancel via CancellationToken AND abruptly close c_disc.
    assert!(driver.cancel_connection(c_cancel_id));
    c_disc_peer.close_client();
    driver.step(&[ReadinessEvent::closed(c_disc_id)], now_ms);
    assert_eq!(
        parse_all_frames(&c_cancel_peer.take_output()),
        vec![RespFrame::Error("ERR operation cancelled".to_string())]
    );
    assert!(!driver.is_connected(c_cancel_id));
    assert!(!driver.is_connected(c_disc_id));
    assert_eq!(driver.snapshot().live_blocked_waiters, 3);

    // Advance deterministic clock to now_ms + 200: c_cmddl times out with Redis `*-1`.
    now_ms += 200;
    driver.step(&[], now_ms);
    assert_eq!(
        parse_all_frames(&c_cmddl_peer.take_output()),
        vec![RespFrame::Array(None)]
    );
    assert_eq!(driver.snapshot().live_blocked_waiters, 2);
    // Exact next deadline is now op_deadline!
    assert_eq!(driver.next_deadline_ms(now_ms), Some(op_deadline));

    // Advance deterministic clock to op_deadline: c_opdl stops with deadline exceeded.
    now_ms = op_deadline;
    driver.step(&[], now_ms);
    assert_eq!(
        parse_all_frames(&c_opdl_peer.take_output()),
        vec![RespFrame::Error(
            "ERR operation deadline exceeded".to_string()
        )]
    );
    assert!(!driver.is_connected(c_opdl_id));
    assert_eq!(driver.snapshot().live_blocked_waiters, 1);

    // Push 2 items to det:q -> ONLY survivor c_live pops item-1; item-2 stays in list!
    admin_peer.push_command(&[b"RPUSH", b"det:q", b"item-1", b"item-2"]);
    driver.step(&[ReadinessEvent::readable(admin_id)], now_ms);
    assert_eq!(
        parse_all_frames(&admin_peer.take_output()),
        vec![RespFrame::Integer(2)]
    );
    assert_eq!(
        parse_all_frames(&c_live_peer.take_output()),
        vec![RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"det:q".to_vec())),
            RespFrame::BulkString(Some(b"item-1".to_vec())),
        ]))]
    );
    admin_peer.push_command(&[b"LRANGE", b"det:q", b"0", b"-1"]);
    driver.step(&[ReadinessEvent::readable(admin_id)], now_ms);
    assert_eq!(
        parse_all_frames(&admin_peer.take_output()),
        vec![RespFrame::Array(Some(vec![RespFrame::BulkString(Some(
            b"item-2".to_vec()
        ))]))]
    );

    // 4. Transaction WATCH/MULTI cancellation before EXEC -> zero mutation & zero leaked reservations.
    let (tx_ep, tx_peer) = MemoryTransportEndpoint::pair();
    let tx_id = driver
        .accept_connection(tx_ep, OperationContext::new(301, "zone:tx/cancel"), now_ms)
        .expect("accept tx client");
    tx_peer.push_command(&[b"WATCH", b"small"]);
    tx_peer.push_command(&[b"MULTI"]);
    tx_peer.push_command(&[b"SET", b"small", b"cancelled-tx-write"]);
    driver.step(&[ReadinessEvent::readable(tx_id)], now_ms);
    assert_eq!(
        parse_all_frames(&tx_peer.take_output()),
        vec![
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::SimpleString("QUEUED".to_string()),
        ]
    );
    let snap_in_tx = driver.snapshot();
    assert_eq!(snap_in_tx.active_watch_reservations, 1);
    assert_eq!(snap_in_tx.active_multi_queued_commands, 1);

    // Cancel BEFORE EXEC arrives -> EXEC must NOT mutate `small`, and reservations drop to 0!
    assert!(driver.cancel_connection(tx_id));
    tx_peer.push_command(&[b"EXEC"]);
    driver.step(&[ReadinessEvent::readable(tx_id)], now_ms);
    assert_eq!(
        parse_all_frames(&tx_peer.take_output()),
        vec![RespFrame::Error("ERR operation cancelled".to_string())]
    );
    assert!(!driver.is_connected(tx_id));

    admin_peer.push_command(&[b"GET", b"small"]);
    driver.step(&[ReadinessEvent::readable(admin_id)], now_ms);
    assert_eq!(
        parse_all_frames(&admin_peer.take_output()),
        vec![RespFrame::BulkString(Some(b"ok".to_vec()))],
        "cancelled pre-EXEC transaction must not mutate store"
    );

    let final_snap = driver.snapshot();
    assert_eq!(final_snap.live_blocked_waiters, 0);
    assert_eq!(final_snap.live_blocking_keys, 0);
    assert_eq!(final_snap.live_timeout_entries, 0);
    assert_eq!(final_snap.runtime_blocked_client_ids, 0);
    assert_eq!(final_snap.active_watch_reservations, 0);
    assert_eq!(final_snap.active_multi_queued_commands, 0);
    assert_eq!(driver.owner_accounting(201).cancellations, 1);
    assert_eq!(driver.owner_accounting(202).deadline_expirations, 1);
    assert_eq!(driver.owner_accounting(301).cancellations, 1);
}

#[test]
fn separated_driver_real_sockets_mio_tcp_adapter() {
    let budget = ConnectionWorkBudget {
        max_read_bytes_per_turn: 4096,
        max_commands_per_turn: 32,
        max_uncontended_commands_per_turn: 32,
        max_reply_bytes_per_turn: 64 * 1024,
        max_write_bytes_per_turn: 4096,
        max_commands_per_tick: 256,
        max_query_buffer_bytes: 2 * 1024 * 1024,
        max_output_buffer_bytes: 512 * 1024,
    };
    let mut mio_driver = MioTcpDriver::bind(
        "127.0.0.1:0".parse().expect("loopback addr"),
        Runtime::default_strict(),
        budget,
    )
    .expect("bind MioTcpDriver");
    let addr = mio_driver.local_addr();

    let stop = Arc::new(AtomicBool::new(false));
    let cancel_newest = Arc::new(AtomicBool::new(false));

    let stop_bg = Arc::clone(&stop);
    let cancel_newest_bg = Arc::clone(&cancel_newest);

    let driver_thr = thread::spawn(move || {
        let start = Instant::now();
        while !stop_bg.load(Ordering::Acquire) {
            if cancel_newest_bg.swap(false, Ordering::AcqRel)
                && let Some(&newest_id) = mio_driver.live_connection_ids().last()
            {
                let _ = mio_driver.driver().cancel_connection(newest_id);
            }
            let now_ms = 1_000 + start.elapsed().as_millis() as u64;
            let _ = mio_driver.poll_once(Duration::from_millis(5), now_ms);
        }
        // Final drain tick before snapshot.
        let now_ms = 1_000 + start.elapsed().as_millis() as u64;
        let _ = mio_driver.poll_once(Duration::from_millis(5), now_ms);
        mio_driver.driver().snapshot()
    });

    // 1. Seed key and verify basic TCP roundtrip through the separated driver.
    let mut admin = RespClient::connect(addr);
    assert_eq!(
        admin.cmd(&[b"SET", b"sock:key", b"hello-mio"]),
        RespFrame::SimpleString("OK".to_string())
    );

    // 2. Drive a 500-command real-socket pipeline concurrently with small reads.
    let pipe_thr = thread::spawn(move || {
        let mut pipe = RespClient::connect(addr);
        let mut batch = Vec::new();
        for _ in 0..500 {
            batch.extend_from_slice(&encode_command(&[b"INCR", b"sock:pipe"]));
        }
        let mut w = pipe.stream.try_clone().expect("clone sock");
        let wt = thread::spawn(move || {
            w.write_all(&batch).expect("write real-socket pipeline");
            w.flush().expect("flush real-socket pipeline");
        });
        for expected in 1..=500i64 {
            assert_eq!(pipe.read_frame(), RespFrame::Integer(expected));
        }
        wt.join().expect("wt join");
    });

    let mut small = RespClient::connect(addr);
    for _ in 0..40 {
        assert_eq!(
            small.cmd(&[b"GET", b"sock:key"]),
            RespFrame::BulkString(Some(b"hello-mio".to_vec()))
        );
    }
    pipe_thr.join().expect("pipe_thr join");

    // 3. Real-socket blocked BLPOP waiter + abruptly disconnected waiter + survivor wake.
    let mut disc_waiter = RespClient::connect(addr);
    disc_waiter.send_no_wait(&[b"BLPOP", b"sock:q", b"10"]);
    let mut live_waiter = RespClient::connect(addr);
    live_waiter.send_no_wait(&[b"BLPOP", b"sock:q", b"10"]);
    thread::sleep(Duration::from_millis(40));

    let _ = disc_waiter.stream.shutdown(Shutdown::Both);
    drop(disc_waiter);
    thread::sleep(Duration::from_millis(40));

    assert_eq!(
        admin.cmd(&[b"RPUSH", b"sock:q", b"v1", b"v2"]),
        RespFrame::Integer(2)
    );
    assert_eq!(
        live_waiter.read_frame(),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"sock:q".to_vec())),
            RespFrame::BulkString(Some(b"v1".to_vec())),
        ]))
    );
    assert_eq!(
        admin.cmd(&[b"LRANGE", b"sock:q", b"0", b"-1"]),
        RespFrame::Array(Some(vec![RespFrame::BulkString(Some(b"v2".to_vec()))]))
    );

    // 4. Real-socket cooperative cancellation of a blocked waiter via CancellationToken.
    let mut cancelled_waiter = RespClient::connect(addr);
    cancelled_waiter.send_no_wait(&[b"BLPOP", b"sock:cancel_q", b"10"]);
    thread::sleep(Duration::from_millis(40));
    cancel_newest.store(true, Ordering::Release);
    assert_eq!(
        cancelled_waiter.read_frame(),
        RespFrame::Error("ERR operation cancelled".to_string())
    );
    drop(cancelled_waiter);

    // 5. Real-socket MULTI/EXEC preserves ordering and Redis no-rollback semantics.
    assert_eq!(
        admin.cmd(&[b"MULTI"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        admin.cmd(&[b"SET", b"sock:tx", b"done"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    assert_eq!(
        admin.cmd(&[b"INCR", b"sock:key"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    let RespFrame::Array(Some(exec_out)) = admin.cmd(&[b"EXEC"]) else {
        panic!("expected EXEC array");
    };
    assert_eq!(exec_out[0], RespFrame::SimpleString("OK".to_string()));
    assert!(matches!(exec_out[1], RespFrame::Error(_)));
    assert_eq!(
        admin.cmd(&[b"GET", b"sock:tx"]),
        RespFrame::BulkString(Some(b"done".to_vec()))
    );

    // Close all client sockets cleanly so the driver reaps them.
    drop(admin);
    drop(small);
    drop(live_waiter);
    thread::sleep(Duration::from_millis(40));
    stop.store(true, Ordering::Release);

    let snap = driver_thr.join().expect("driver thread join");
    assert_eq!(snap.live_blocked_waiters, 0);
    assert_eq!(snap.live_blocking_keys, 0);
    assert_eq!(snap.live_timeout_entries, 0);
    assert_eq!(snap.runtime_blocked_client_ids, 0);
    assert_eq!(snap.active_watch_reservations, 0);
    assert_eq!(snap.active_multi_queued_commands, 0);
    assert!(
        snap.aggregate_accounting.yields_command_budget >= 1,
        "real-socket 500-command pipeline must trigger bounded command-budget yields: {:?}",
        snap.aggregate_accounting
    );
    assert!(
        snap.aggregate_accounting.cancellations >= 1,
        "expected >= 1 real-socket cooperative cancellation, got {:?}",
        snap.aggregate_accounting
    );
    assert!(
        snap.aggregate_accounting.commands_executed >= 540,
        "expected >= 540 executed commands, got {}",
        snap.aggregate_accounting.commands_executed
    );
}

#[test]
fn large_reply_under_multi_client_write_budget_never_stalls_on_epollet() {
    let dir = unique_temp_dir("fr-budget-write-epollet");
    let _server = ManagedServer::spawn_frankenredis(&dir);

    // Keep a second idle connection open so `active_client_count() >= 2` and the
    // server enforces the contended 256 KiB per-turn synchronous write budget.
    let mut peer_idle = RespClient::connect(_server.addr);
    assert_eq!(
        peer_idle.cmd(&[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );

    let mut client = RespClient::connect(_server.addr);
    // 1. Single bulk reply > 3 * 256 KiB (exceeds multiple write_limit slices).
    let payload = vec![b'z'; 900 * 1024];
    assert_eq!(
        client.cmd(&[b"SET", b"big:blob", &payload]),
        RespFrame::SimpleString("OK".to_string())
    );
    let started = Instant::now();
    assert_eq!(
        client.cmd(&[b"GET", b"big:blob"]),
        RespFrame::BulkString(Some(payload))
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "900 KiB GET under 2-client write budget stalled ({:?})",
        started.elapsed()
    );

    // 2. Multi-element XRANGE reply > 2 * 256 KiB (the exact shape that previously
    //    deadlocked on turn 2 when `try_flush_bounded` stopped without WouldBlock).
    let mut batch = Vec::new();
    for idx in 0..5000usize {
        let val = format!("entry-payload-{idx:05}-0123456789abcdef0123456789abcdef");
        batch.extend_from_slice(&encode_command(&[
            b"XADD",
            b"big:stream",
            b"*",
            b"field",
            val.as_bytes(),
        ]));
    }
    let mut writer_sock = client.stream.try_clone().expect("clone client socket");
    let writer_thr = thread::spawn(move || {
        writer_sock.write_all(&batch).expect("write XADD batch");
        writer_sock.flush().expect("flush XADD batch");
    });
    for _ in 0..5000 {
        assert!(matches!(
            client.read_frame(),
            RespFrame::BulkString(Some(_))
        ));
    }
    writer_thr.join().expect("join XADD writer");

    let xrange_started = Instant::now();
    let RespFrame::Array(Some(entries)) = client.cmd(&[b"XRANGE", b"big:stream", b"-", b"+"])
    else {
        panic!("expected XRANGE array");
    };
    assert_eq!(entries.len(), 5000);
    assert!(
        xrange_started.elapsed() < Duration::from_secs(5),
        "5000-entry XRANGE under 2-client write budget stalled ({:?})",
        xrange_started.elapsed()
    );

    // Verify peer connection remains responsive afterwards.
    assert_eq!(
        peer_idle.cmd(&[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
}

#[test]
fn mio_tcp_driver_budget_yielded_writes_do_not_sleep_for_max_wait() {
    let budget = ConnectionWorkBudget {
        max_read_bytes_per_turn: 4096,
        max_commands_per_turn: 32,
        max_uncontended_commands_per_turn: 32,
        max_reply_bytes_per_turn: 256 * 1024,
        max_write_bytes_per_turn: 4096,
        max_commands_per_tick: 256,
        max_query_buffer_bytes: 2 * 1024 * 1024,
        max_output_buffer_bytes: 2 * 1024 * 1024,
    };
    let mut mio_driver = MioTcpDriver::bind(
        "127.0.0.1:0".parse().expect("loopback addr"),
        Runtime::default_strict(),
        budget,
    )
    .expect("bind MioTcpDriver");
    let addr = mio_driver.local_addr();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let driver_thr = thread::spawn(move || {
        let start = Instant::now();
        while !stop_bg.load(Ordering::Acquire) {
            let now_ms = 1_000 + start.elapsed().as_millis() as u64;
            // Deliberately huge max_wait (2 seconds): if write_budget_yielded
            // failed to force a 0ms poll timeout, a 64 KiB reply at 4 KiB/turn
            // would stall for 20+ seconds instead of finishing in milliseconds.
            let _ = mio_driver.poll_once(Duration::from_secs(2), now_ms);
        }
        mio_driver.driver().snapshot()
    });

    let mut idle = RespClient::connect(addr);
    assert_eq!(
        idle.cmd(&[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );

    let mut client = RespClient::connect(addr);
    let blob = vec![b'q'; 64 * 1024];
    assert_eq!(
        client.cmd(&[b"SET", b"mio:big", &blob]),
        RespFrame::SimpleString("OK".to_string())
    );
    let started = Instant::now();
    assert_eq!(
        client.cmd(&[b"GET", b"mio:big"]),
        RespFrame::BulkString(Some(blob))
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "MioTcpDriver stalled on budgeted multi-slice write ({:?})",
        started.elapsed()
    );

    drop(client);
    drop(idle);
    stop.store(true, Ordering::Release);
    let snap = driver_thr.join().expect("driver join");
    assert!(
        snap.aggregate_accounting.yields_write_budget >= 8,
        "expected >= 8 write-budget yields for 64 KiB reply at 4 KiB cap, got {:?}",
        snap.aggregate_accounting
    );
}

#[test]
fn debug_reload_preserves_connected_clients_for_client_kill_skipme() {
    let dir = unique_temp_dir("fr-debug-reload-clients");
    let port = reserve_port();
    let log_path = dir.join("frankenredis.log");
    let log_file = fs::File::create(&log_path).expect("create log");
    let child = Command::new(bin_path())
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--save",
            "",
            "--appendonly",
            "no",
            "--enable-debug-command",
            "yes",
        ])
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file))
        .spawn()
        .expect("spawn frankenredis");
    let server = ManagedServer::wait_ready(child.id(), child, port, &log_path);

    let mut main_client = RespClient::connect(server.addr);
    let mut peer1 = RespClient::connect(server.addr);
    let mut peer2 = RespClient::connect(server.addr);
    let mut peer3 = RespClient::connect(server.addr);
    for c in [&mut main_client, &mut peer1, &mut peer2, &mut peer3] {
        assert_eq!(
            c.cmd(&[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );
    }
    assert_eq!(
        info_field_u64(&mut main_client, "clients", "connected_clients"),
        4
    );

    // Reload dataset in-place while 4 clients remain connected.
    assert_eq!(
        main_client.cmd(&[b"SET", b"reload:key", b"hello"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        main_client.cmd(&[b"DEBUG", b"RELOAD"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        main_client.cmd(&[b"GET", b"reload:key"]),
        RespFrame::BulkString(Some(b"hello".to_vec()))
    );

    // connected_clients must still reflect all 4 live connections and match CLIENT KILL SKIPME YES.
    let connected = info_field_u64(&mut main_client, "clients", "connected_clients");
    assert_eq!(connected, 4, "DEBUG RELOAD must not zero connected_clients");
    let killed = main_client.cmd(&[b"CLIENT", b"KILL", b"SKIPME", b"YES"]);
    assert_eq!(
        killed,
        RespFrame::Integer((connected - 1) as i64),
        "CLIENT KILL SKIPME YES count must equal connected_clients - 1 after DEBUG RELOAD"
    );
}
