use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_protocol::{RespFrame, parse_frame};

fn encode_command(parts: &[&[u8]]) -> Vec<u8> {
    RespFrame::Array(Some(
        parts
            .iter()
            .map(|part| RespFrame::BulkString(Some(part.to_vec())))
            .collect(),
    ))
    .to_bytes()
}

fn read_response(stream: &mut TcpStream) -> RespFrame {
    let mut buf = vec![0_u8; 65_536];
    let mut accumulated = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);

    loop {
        match stream.read(&mut buf) {
            Ok(0) => panic!("server closed connection unexpectedly"),
            Ok(n) => {
                accumulated.extend_from_slice(&buf[..n]);
                match parse_frame(&accumulated) {
                    Ok(parsed) => return parsed.frame,
                    Err(_) => continue,
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for server response"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("read from server: {err}"),
        }
    }
}

fn send_command(stream: &mut TcpStream, parts: &[&[u8]]) -> RespFrame {
    stream
        .write_all(&encode_command(parts))
        .expect("write command to server");
    read_response(stream)
}

fn config_get(stream: &mut TcpStream, key: &str) -> String {
    let reply = send_command(stream, &[b"CONFIG", b"GET", key.as_bytes()]);
    match reply {
        RespFrame::Array(Some(items)) if items.len() == 2 => match &items[1] {
            RespFrame::BulkString(Some(v)) => String::from_utf8_lossy(v).into_owned(),
            other => panic!("unexpected CONFIG GET {key} value: {other:?}"),
        },
        other => panic!("unexpected CONFIG GET {key} reply: {other:?}"),
    }
}

fn reserve_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(38_500);
    for _ in 0..1000 {
        let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        if port < 38_500 {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("could not reserve a free TCP port");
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

struct ManagedChild {
    child: Child,
    log_path: PathBuf,
}

impl ManagedChild {
    fn spawn_ready(mut cmd: Command, log_path: PathBuf, port: u16) -> Self {
        let log_file = fs::File::create(&log_path).expect("create stderr log");
        cmd.stdout(Stdio::null()).stderr(Stdio::from(log_file));
        let mut child = cmd.spawn().expect("spawn frankenredis");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Self { child, log_path };
            }
            if let Ok(Some(status)) = child.try_wait() {
                let logs = fs::read_to_string(&log_path).unwrap_or_default();
                panic!("frankenredis exited early ({status}) before binding port {port}:\n{logs}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for frankenredis on port {port};\nlogs:\n{}",
                fs::read_to_string(&log_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn shutdown_clean(mut self, port: u16) {
        if let Ok(mut client) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = client.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = &self.log_path;
    }
}

fn connect_client(port: u16) -> TcpStream {
    let mut retries = 0_u8;
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .expect("set read timeout");
                return stream;
            }
            Err(_) if retries < 50 => {
                retries += 1;
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => panic!("connect to 127.0.0.1:{port}: {err}"),
        }
    }
}

fn base_command(port: u16, dir: &Path, conf: Option<&Path>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    cmd.arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .current_dir(dir);
    if let Some(conf) = conf {
        cmd.arg("--config").arg(conf);
    }
    cmd
}

#[cfg(target_os = "linux")]
fn linux_listen_backlog_for_port(port: u16) -> Option<u32> {
    let out = Command::new("ss")
        .args(["-lntH", &format!("sport = :{port}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // Columns with -lntH: State Recv-Q Send-Q Local Peer
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 && cols[0] == "LISTEN" {
            return cols[2].parse::<u32>().ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn linux_somaxconn() -> u32 {
    fs::read_to_string("/proc/sys/net/core/somaxconn")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(4096)
}

#[cfg(target_os = "linux")]
fn linux_server_socket_keepalive_secs(server_port: u16, client_local_port: u16) -> Option<f64> {
    // While the server's last reply segment is awaiting the client's loopback TCP ACK,
    // Linux displays `timer:(on,...)` (retransmit timer) in the shared socket timer slot
    // before switching back to `timer:(keepalive,...)` (or no timer when keepalive=0).
    // Wait briefly for any transient `timer:(on,` to settle so the steady-state keepalive
    // timer is read deterministically.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let out = Command::new("ss")
            .args([
                "-tnoH",
                "state",
                "established",
                &format!("( sport = :{server_port} and dport = :{client_local_port} )"),
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(pos) = text.find("timer:(keepalive,") {
            let rest = &text[pos + "timer:(keepalive,".len()..];
            let dur_str = rest.split(',').next()?;
            return parse_ss_duration_secs(dur_str);
        }
        if (text.contains("timer:(on,") || text.trim().is_empty()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
            continue;
        }
        return None;
    }
}

#[cfg(target_os = "linux")]
fn parse_ss_duration_secs(s: &str) -> Option<f64> {
    // Examples from `ss -tno`: "14sec", "4min59sec", "200ms", "1sec200ms"
    let mut remaining = s.trim();
    let mut total = 0.0_f64;
    let mut matched = false;
    for (unit, scale) in [("min", 60.0), ("sec", 1.0), ("ms", 0.001)] {
        if let Some(pos) = remaining.find(unit) {
            let num: f64 = remaining[..pos].parse().ok()?;
            total += num * scale;
            remaining = &remaining[pos + unit.len()..];
            matched = true;
        }
    }
    matched.then_some(total)
}

#[test]
fn tcp_backlog_reaches_kernel_listener_rebind_and_refuses_runtime_mutation() {
    let dir = unique_temp_dir("fr-audit12-backlog");

    // 1. Invalid startup values (CLI and config file) fail closed before opening a listener.
    for bad in ["-1", "2147483648", "abc"] {
        let port = reserve_port();
        let out = base_command(port, &dir, None)
            .args(["--tcp-backlog", bad])
            .output()
            .expect("run frankenredis with bad --tcp-backlog");
        assert!(
            !out.status.success(),
            "--tcp-backlog {bad} must fail closed at startup"
        );
    }
    let bad_conf = dir.join("bad_backlog.conf");
    fs::write(&bad_conf, "save \"\"\nappendonly no\ntcp-backlog -1\n").unwrap();
    let bad_conf_out = base_command(reserve_port(), &dir, Some(&bad_conf))
        .output()
        .expect("run frankenredis with bad config tcp-backlog");
    assert!(
        !bad_conf_out.status.success(),
        "config file `tcp-backlog -1` must fail closed at startup"
    );

    // 2. Startup config `tcp-backlog 313` reaches the real listening socket and refuses runtime CONFIG SET.
    let port1 = reserve_port();
    let conf = dir.join("backlog.conf");
    fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nappendonly no\ntcp-backlog 313\n",
            dir.display()
        ),
    )
    .unwrap();
    let server = ManagedChild::spawn_ready(
        base_command(port1, &dir, Some(&conf)),
        dir.join("backlog.log"),
        port1,
    );
    let mut client = connect_client(port1);
    assert_eq!(config_get(&mut client, "tcp-backlog"), "313");

    #[cfg(target_os = "linux")]
    {
        let expected = 313_u32.min(linux_somaxconn());
        let observed = linux_listen_backlog_for_port(port1)
            .expect("ss -lntH must report LISTEN backlog for frankenredis");
        assert_eq!(
            observed, expected,
            "kernel listen(2) backlog Send-Q must reflect startup tcp-backlog=313"
        );
    }

    // Runtime CONFIG SET tcp-backlog must fail as immutable even for bad values.
    for val in [b"1024".as_slice(), b"-1", b"abc"] {
        let reply = send_command(&mut client, &[b"CONFIG", b"SET", b"tcp-backlog", val]);
        assert_eq!(
            reply,
            RespFrame::Error(
                "ERR CONFIG SET failed (possibly related to argument 'tcp-backlog') - can't set immutable config"
                    .to_string()
            )
        );
    }
    assert_eq!(config_get(&mut client, "tcp-backlog"), "313");

    // 3. Rebinding via `CONFIG SET port` preserves the startup `tcp-backlog` on the new listener.
    let port2 = reserve_port();
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"port", port2.to_string().as_bytes()]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let mut client2 = connect_client(port2);
    assert_eq!(
        send_command(&mut client2, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let expected = 313_u32.min(linux_somaxconn());
        let observed = linux_listen_backlog_for_port(port2)
            .expect("ss -lntH must report LISTEN backlog after CONFIG SET port rebind");
        assert_eq!(
            observed, expected,
            "rebound listener must preserve startup tcp-backlog=313"
        );
    }

    drop(client2);
    drop(client);
    server.shutdown_clean(port2);
}

#[test]
fn tcp_keepalive_reaches_accepted_sockets_and_persists_across_rewrite_restart() {
    let dir = unique_temp_dir("fr-audit12-keepalive");
    let port = reserve_port();
    let conf = dir.join("keepalive.conf");
    fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nappendonly no\ntcp-keepalive 45\n",
            dir.display()
        ),
    )
    .unwrap();

    let server = ManagedChild::spawn_ready(
        base_command(port, &dir, Some(&conf)),
        dir.join("keepalive1.log"),
        port,
    );

    let mut conn1 = connect_client(port);
    assert_eq!(
        send_command(&mut conn1, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    assert_eq!(config_get(&mut conn1, "tcp-keepalive"), "45");

    #[cfg(target_os = "linux")]
    {
        let p1 = conn1.local_addr().unwrap().port();
        let ka1 = linux_server_socket_keepalive_secs(port, p1)
            .expect("conn1 server socket must have SO_KEEPALIVE enabled (~45s)");
        assert!(
            (25.0..=46.0).contains(&ka1),
            "conn1 keepalive timer should reflect 45s, got {ka1}s"
        );
    }

    // Disable keepalive for NEW connections; pre-existing conn1 stays untouched.
    assert_eq!(
        send_command(&mut conn1, &[b"CONFIG", b"SET", b"tcp-keepalive", b"0"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(config_get(&mut conn1, "tcp-keepalive"), "0");

    let mut conn2 = connect_client(port);
    assert_eq!(
        send_command(&mut conn2, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let p2 = conn2.local_addr().unwrap().port();
        assert_eq!(
            linux_server_socket_keepalive_secs(port, p2),
            None,
            "conn2 accepted under tcp-keepalive=0 must NOT have keepalive timer"
        );
    }

    // Re-enable keepalive at 15s for NEW connections; conn2 stays without keepalive.
    assert_eq!(
        send_command(&mut conn1, &[b"CONFIG", b"SET", b"tcp-keepalive", b"15"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(config_get(&mut conn1, "tcp-keepalive"), "15");

    let mut conn3 = connect_client(port);
    assert_eq!(
        send_command(&mut conn3, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let p1 = conn1.local_addr().unwrap().port();
        let p2 = conn2.local_addr().unwrap().port();
        let p3 = conn3.local_addr().unwrap().port();
        let ka3 = linux_server_socket_keepalive_secs(port, p3)
            .expect("conn3 server socket must have keepalive (~15s)");
        assert!(
            (5.0..=16.0).contains(&ka3),
            "conn3 keepalive timer should reflect 15s, got {ka3}s"
        );
        assert_eq!(
            linux_server_socket_keepalive_secs(port, p2),
            None,
            "existing conn2 must remain without keepalive after CONFIG SET tcp-keepalive 15"
        );
        // conn1 was idle since its last command; once ACKed its timer remains ~45s (> 16s).
        if let Some(ka1_still) = linux_server_socket_keepalive_secs(port, p1) {
            assert!(
                ka1_still > 16.0,
                "existing conn1 must retain its original ~45s keepalive, got {ka1_still}s"
            );
        }
    }

    // CONFIG REWRITE + full restart must persist tcp-keepalive 15 and apply it to new sockets.
    assert_eq!(
        send_command(&mut conn1, &[b"CONFIG", b"REWRITE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let rewritten = fs::read_to_string(&conf).expect("read rewritten keepalive.conf");
    assert!(
        rewritten.contains("tcp-keepalive 15"),
        "rewritten config must contain `tcp-keepalive 15`, got:\n{rewritten}"
    );
    drop(conn3);
    drop(conn2);
    drop(conn1);
    server.shutdown_clean(port);

    let port_restart = reserve_port();
    let server2 = ManagedChild::spawn_ready(
        base_command(port_restart, &dir, Some(&conf)),
        dir.join("keepalive2.log"),
        port_restart,
    );
    let mut conn4 = connect_client(port_restart);
    assert_eq!(config_get(&mut conn4, "tcp-keepalive"), "15");
    #[cfg(target_os = "linux")]
    {
        let p4 = conn4.local_addr().unwrap().port();
        let ka4 = linux_server_socket_keepalive_secs(port_restart, p4)
            .expect("post-restart socket must inherit rewritten tcp-keepalive=15");
        assert!(
            (5.0..=16.0).contains(&ka4),
            "post-restart keepalive timer should reflect 15s, got {ka4}s"
        );
    }
    drop(conn4);
    server2.shutdown_clean(port_restart);
}

#[test]
fn io_threads_enforces_bounds_refuses_multithreaded_and_runtime_immutable() {
    let dir = unique_temp_dir("fr-audit12-iothreads");

    // Out-of-range and non-integer values fail closed with Redis 7.2.4 [1, 128] error messages.
    for (bad, expect_substr) in [
        ("0", "between 1 and 128 inclusive"),
        ("-1", "between 1 and 128 inclusive"),
        ("129", "between 1 and 128 inclusive"),
        ("abc", "couldn't be parsed into an integer"),
        ("4", "not supported"),
    ] {
        let out = base_command(reserve_port(), &dir, None)
            .args(["--io-threads", bad])
            .output()
            .expect("run frankenredis with --io-threads");
        assert!(
            !out.status.success(),
            "--io-threads {bad} must exit non-zero"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expect_substr),
            "--io-threads {bad} expected stderr containing {expect_substr:?}, got:\n{stderr}"
        );
    }

    // Config file with `io-threads 4` fails closed before opening any listener.
    let bad_conf = dir.join("iothreads4.conf");
    fs::write(
        &bad_conf,
        format!(
            "dir {}\nsave \"\"\nappendonly no\nio-threads 4\n",
            dir.display()
        ),
    )
    .unwrap();
    let conf_out = base_command(reserve_port(), &dir, Some(&bad_conf))
        .output()
        .expect("run frankenredis with config io-threads 4");
    assert!(
        !conf_out.status.success(),
        "config file `io-threads 4` must fail closed"
    );
    let conf_stderr = String::from_utf8_lossy(&conf_out.stderr);
    assert!(
        conf_stderr.contains("not supported"),
        "expected unsupported diagnostic for config io-threads 4, got:\n{conf_stderr}"
    );

    // Explicit CLI `--io-threads 1` overrides config file `io-threads 4` and runs single-threaded.
    let port = reserve_port();
    let mut cmd = base_command(port, &dir, Some(&bad_conf));
    cmd.args(["--io-threads", "1"]);
    let server = ManagedChild::spawn_ready(cmd, dir.join("iothreads1.log"), port);
    let mut client = connect_client(port);
    assert_eq!(config_get(&mut client, "io-threads"), "1");

    let info = match send_command(&mut client, &[b"INFO", b"server"]) {
        RespFrame::BulkString(Some(b)) => String::from_utf8_lossy(&b).into_owned(),
        other => panic!("unexpected INFO server reply: {other:?}"),
    };
    assert!(
        info.contains("io_threads_active:0\r\n"),
        "INFO server must report io_threads_active:0, got:\n{info}"
    );
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string(format!("/proc/{}/status", server.pid()))
            .expect("read /proc/<pid>/status");
        let threads = status
            .lines()
            .find_map(|l| l.strip_prefix("Threads:"))
            .and_then(|v| v.trim().parse::<u32>().ok())
            .expect("parse Threads from /proc/<pid>/status");
        assert_eq!(
            threads, 1,
            "single-threaded io-threads=1 server must keep OS thread count at 1"
        );
    }

    // Runtime CONFIG SET io-threads is immutable even for invalid arguments.
    for val in [b"4".as_slice(), b"1", b"0", b"abc"] {
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"SET", b"io-threads", val]),
            RespFrame::Error(
                "ERR CONFIG SET failed (possibly related to argument 'io-threads') - can't set immutable config"
                    .to_string()
            )
        );
    }
    assert_eq!(config_get(&mut client, "io-threads"), "1");

    drop(client);
    server.shutdown_clean(port);
}

#[test]
fn lfu_log_factor_positive_control_and_rewrite_restart() {
    let dir = unique_temp_dir("fr-audit12-lfu");
    let port = reserve_port();
    let conf = dir.join("lfu.conf");
    fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nappendonly no\nmaxmemory-policy allkeys-lfu\nlfu-log-factor 0\n",
            dir.display()
        ),
    )
    .unwrap();

    let server = ManagedChild::spawn_ready(
        base_command(port, &dir, Some(&conf)),
        dir.join("lfu1.log"),
        port,
    );
    let mut client = connect_client(port);
    assert_eq!(config_get(&mut client, "lfu-log-factor"), "0");

    // With lfu-log-factor 0, every access increments LFU frequency deterministically (denom=1).
    assert_eq!(
        send_command(&mut client, &[b"SET", b"k_fast", b"v"]),
        RespFrame::SimpleString("OK".to_string())
    );
    for _ in 0..60 {
        let _ = send_command(&mut client, &[b"GET", b"k_fast"]);
    }
    let freq_fast = match send_command(&mut client, &[b"OBJECT", b"FREQ", b"k_fast"]) {
        RespFrame::Integer(n) => n,
        other => panic!("expected integer OBJECT FREQ, got {other:?}"),
    };
    assert!(
        freq_fast >= 55,
        "lfu-log-factor=0 must grow OBJECT FREQ rapidly (expected >= 55, got {freq_fast})"
    );

    // Raise lfu-log-factor to 100000: growth flattens sharply on newly accessed keys.
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"lfu-log-factor", b"100000"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(config_get(&mut client, "lfu-log-factor"), "100000");
    assert_eq!(
        send_command(&mut client, &[b"SET", b"k_slow", b"v"]),
        RespFrame::SimpleString("OK".to_string())
    );
    for _ in 0..60 {
        let _ = send_command(&mut client, &[b"GET", b"k_slow"]);
    }
    let freq_slow = match send_command(&mut client, &[b"OBJECT", b"FREQ", b"k_slow"]) {
        RespFrame::Integer(n) => n,
        other => panic!("expected integer OBJECT FREQ, got {other:?}"),
    };
    assert!(
        freq_slow <= 10 && freq_slow + 30 < freq_fast,
        "lfu-log-factor=100000 must suppress OBJECT FREQ growth (got slow={freq_slow}, fast={freq_fast})"
    );

    // CONFIG REWRITE + restart must preserve lfu-log-factor 100000 and drive the live consumer.
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"REWRITE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let rewritten = fs::read_to_string(&conf).expect("read rewritten lfu.conf");
    assert!(rewritten.contains("lfu-log-factor 100000"));
    drop(client);
    server.shutdown_clean(port);

    let port2 = reserve_port();
    let server2 = ManagedChild::spawn_ready(
        base_command(port2, &dir, Some(&conf)),
        dir.join("lfu2.log"),
        port2,
    );
    let mut client2 = connect_client(port2);
    assert_eq!(config_get(&mut client2, "lfu-log-factor"), "100000");
    assert_eq!(
        send_command(&mut client2, &[b"SET", b"k_after_restart", b"v"]),
        RespFrame::SimpleString("OK".to_string())
    );
    for _ in 0..60 {
        let _ = send_command(&mut client2, &[b"GET", b"k_after_restart"]);
    }
    let freq_after = match send_command(&mut client2, &[b"OBJECT", b"FREQ", b"k_after_restart"]) {
        RespFrame::Integer(n) => n,
        other => panic!("expected integer OBJECT FREQ after restart, got {other:?}"),
    };
    assert!(
        freq_after <= 10,
        "post-restart lfu-log-factor=100000 must still suppress OBJECT FREQ growth, got {freq_after}"
    );
    drop(client2);
    server2.shutdown_clean(port2);
}

#[test]
fn list_compress_depth_reaches_real_quicklist_consumer_and_persists_across_restart() {
    let dir = unique_temp_dir("fr-audit12-listcomp");
    let port = reserve_port();
    let conf = dir.join("listcomp.conf");
    fs::write(
        &conf,
        format!(
            "dir {}\ndbfilename dump.rdb\nsave \"\"\nappendonly no\nrdbcompression no\nlist-max-listpack-size 4\nlist-compress-depth 0\n",
            dir.display()
        ),
    )
    .unwrap();

    let mut cmd1 = base_command(port, &dir, Some(&conf));
    cmd1.args(["--enable-debug-command", "yes"]);
    let server = ManagedChild::spawn_ready(cmd1, dir.join("listcomp1.log"), port);
    let mut client = connect_client(port);

    assert_eq!(config_get(&mut client, "list-compress-depth"), "0");
    let elem = vec![b'A'; 200];
    let mut push_l0: Vec<&[u8]> = vec![b"RPUSH", b"l0"];
    for _ in 0..20 {
        push_l0.push(&elem);
    }
    assert_eq!(send_command(&mut client, &push_l0), RespFrame::Integer(20));

    let dbg_l0 = match send_command(&mut client, &[b"DEBUG", b"OBJECT", b"l0"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l0 failed: {other:?}"),
    };
    assert!(
        dbg_l0.contains("ql_nodes:5") && dbg_l0.contains("ql_compressed:0"),
        "l0 must be 5-node uncompressed quicklist, got: {dbg_l0}"
    );
    let mem_l0 = match send_command(&mut client, &[b"MEMORY", b"USAGE", b"l0", b"SAMPLES", b"0"]) {
        RespFrame::Integer(n) => n,
        other => panic!("MEMORY USAGE l0 failed: {other:?}"),
    };
    let dump_l0_len = match send_command(&mut client, &[b"DUMP", b"l0"]) {
        RespFrame::BulkString(Some(b)) => b.len(),
        other => panic!("DUMP l0 failed: {other:?}"),
    };

    // Enable list-compress-depth 1 and create identical list l1.
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"list-compress-depth", b"1"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(config_get(&mut client, "list-compress-depth"), "1");
    let mut push_l1: Vec<&[u8]> = vec![b"RPUSH", b"l1"];
    for _ in 0..20 {
        push_l1.push(&elem);
    }
    assert_eq!(send_command(&mut client, &push_l1), RespFrame::Integer(20));

    let dbg_l1 = match send_command(&mut client, &[b"DEBUG", b"OBJECT", b"l1"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l1 failed: {other:?}"),
    };
    assert!(
        dbg_l1.contains("ql_nodes:5") && dbg_l1.contains("ql_compressed:1"),
        "l1 must be 5-node compressed quicklist, got: {dbg_l1}"
    );
    let mem_l1 = match send_command(&mut client, &[b"MEMORY", b"USAGE", b"l1", b"SAMPLES", b"0"]) {
        RespFrame::Integer(n) => n,
        other => panic!("MEMORY USAGE l1 failed: {other:?}"),
    };
    let dump_l1_len = match send_command(&mut client, &[b"DUMP", b"l1"]) {
        RespFrame::BulkString(Some(b)) => b.len(),
        other => panic!("DUMP l1 failed: {other:?}"),
    };
    assert!(
        mem_l1 * 2 < mem_l0 + 1000 && mem_l1 < mem_l0,
        "compressed list MEMORY USAGE ({mem_l1}) must drop substantially below uncompressed ({mem_l0})"
    );
    assert!(
        dump_l1_len < dump_l0_len / 2,
        "compressed quicklist DUMP ({dump_l1_len} B) must emit LZF interior nodes even with rdbcompression=no (uncompressed was {dump_l0_len} B)"
    );

    // Pre-existing quicklist l0 stays uncompressed even after push under depth=1 (matches Redis 7.2.4).
    assert_eq!(
        send_command(&mut client, &[b"RPUSH", b"l0", &elem]),
        RespFrame::Integer(21)
    );
    let dbg_l0_after = match send_command(&mut client, &[b"DEBUG", b"OBJECT", b"l0"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l0 after push failed: {other:?}"),
    };
    assert!(
        dbg_l0_after.contains("ql_compressed:0"),
        "pre-existing quicklist l0 must stay ql_compressed:0, got: {dbg_l0_after}"
    );

    // Verify full data integrity of compressed list l1.
    match send_command(&mut client, &[b"LRANGE", b"l1", b"0", b"-1"]) {
        RespFrame::Array(Some(vals)) => {
            assert_eq!(vals.len(), 20);
            for v in vals {
                assert_eq!(v, RespFrame::BulkString(Some(elem.clone())));
            }
        }
        other => panic!("LRANGE l1 failed: {other:?}"),
    }

    // CONFIG REWRITE + SAVE + restart: persisted list-compress-depth=1 must compress
    // both newly created lists AND RDB-reloaded quicklists after restart.
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"REWRITE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"SAVE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let rewritten = fs::read_to_string(&conf).expect("read rewritten listcomp.conf");
    assert!(rewritten.contains("list-compress-depth 1"));
    drop(client);
    server.shutdown_clean(port);

    let port2 = reserve_port();
    let mut cmd2 = base_command(port2, &dir, Some(&conf));
    cmd2.args(["--enable-debug-command", "yes"]);
    let server2 = ManagedChild::spawn_ready(cmd2, dir.join("listcomp2.log"), port2);
    let mut client2 = connect_client(port2);
    assert_eq!(config_get(&mut client2, "list-compress-depth"), "1");

    // RDB-reloaded l0 now picks up startup list-compress-depth=1 (matching Redis rdb.c:2167).
    let dbg_l0_reloaded = match send_command(&mut client2, &[b"DEBUG", b"OBJECT", b"l0"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l0 after restart failed: {other:?}"),
    };
    assert!(
        dbg_l0_reloaded.contains("ql_compressed:1"),
        "RDB-reloaded quicklist l0 must adopt persisted list-compress-depth=1, got: {dbg_l0_reloaded}"
    );

    // Newly created l2 after restart is also compressed.
    let mut push_l2: Vec<&[u8]> = vec![b"RPUSH", b"l2"];
    for _ in 0..20 {
        push_l2.push(&elem);
    }
    assert_eq!(send_command(&mut client2, &push_l2), RespFrame::Integer(20));
    let dbg_l2 = match send_command(&mut client2, &[b"DEBUG", b"OBJECT", b"l2"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l2 after restart failed: {other:?}"),
    };
    assert!(
        dbg_l2.contains("ql_compressed:1"),
        "post-restart list l2 must be compressed, got: {dbg_l2}"
    );
    let dump_l2_len = match send_command(&mut client2, &[b"DUMP", b"l2"]) {
        RespFrame::BulkString(Some(b)) => b.len(),
        other => panic!("DUMP l2 failed: {other:?}"),
    };
    assert_eq!(
        dump_l2_len, dump_l1_len,
        "post-restart compressed quicklist DUMP size must match pre-restart compressed size"
    );

    drop(client2);
    server2.shutdown_clean(port2);
}

#[test]
fn atomic_multi_key_config_set_prevents_stored_and_consumer_state_divergence() {
    let dir = unique_temp_dir("fr-audit12-atomic");
    let port = reserve_port();
    let conf = dir.join("atomic.conf");
    fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nappendonly no\nrdbcompression no\nmaxmemory-policy allkeys-lfu\ntcp-keepalive 45\nlfu-log-factor 100000\nlist-max-listpack-size 4\nlist-compress-depth 0\n",
            dir.display()
        ),
    )
    .unwrap();

    let mut cmd = base_command(port, &dir, Some(&conf));
    cmd.args(["--enable-debug-command", "yes"]);
    let server = ManagedChild::spawn_ready(cmd, dir.join("atomic.log"), port);
    let mut client = connect_client(port);

    // Combine valid keys with invalid/boundary/out-of-range/immutable keys in single requests.
    let bad_batches: &[&[&[u8]]] = &[
        &[
            b"CONFIG",
            b"SET",
            b"tcp-keepalive",
            b"10",
            b"lfu-log-factor",
            b"-1",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"lfu-log-factor",
            b"0",
            b"list-compress-depth",
            b"2147483648",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"list-compress-depth",
            b"1",
            b"tcp-keepalive",
            b"4294967295",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"tcp-keepalive",
            b"0",
            b"lfu-log-factor",
            b"0",
            b"list-compress-depth",
            b"1",
            b"tcp-backlog",
            b"128",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"tcp-keepalive",
            b"0",
            b"lfu-log-factor",
            b"0",
            b"list-compress-depth",
            b"1",
            b"io-threads",
            b"2",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"tcp-backlog",
            b"128",
            b"tcp-keepalive",
            b"0",
        ],
        &[
            b"CONFIG",
            b"SET",
            b"tcp-keepalive",
            b"10",
            b"list-compress-depth",
            b"notanint",
        ],
    ];

    for batch in bad_batches {
        let reply = send_command(&mut client, batch);
        assert!(
            matches!(reply, RespFrame::Error(_)),
            "atomic batch {:?} must fail, got {reply:?}",
            batch
        );
    }

    // Stored readback must remain completely untouched.
    assert_eq!(config_get(&mut client, "tcp-keepalive"), "45");
    assert_eq!(config_get(&mut client, "lfu-log-factor"), "100000");
    assert_eq!(config_get(&mut client, "list-compress-depth"), "0");
    assert_eq!(config_get(&mut client, "tcp-backlog"), "511");
    assert_eq!(config_get(&mut client, "io-threads"), "1");

    // Independently verify real consumers ALSO remained untouched:
    // 1) New TCP connection still inherits 45s keepalive (not 0s or 10s).
    let mut probe_conn = connect_client(port);
    assert_eq!(
        send_command(&mut probe_conn, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    #[cfg(target_os = "linux")]
    {
        let p = probe_conn.local_addr().unwrap().port();
        let ka = linux_server_socket_keepalive_secs(port, p)
            .expect("probe_conn must still have ~45s keepalive after failed batches");
        assert!(
            (25.0..=46.0).contains(&ka),
            "keepalive consumer drifted after failed atomic batches: got {ka}s"
        );
    }
    drop(probe_conn);

    // 2) LFU consumer still uses 100000 (not 0).
    assert_eq!(
        send_command(&mut client, &[b"SET", b"k_check", b"v"]),
        RespFrame::SimpleString("OK".to_string())
    );
    for _ in 0..50 {
        let _ = send_command(&mut client, &[b"GET", b"k_check"]);
    }
    let freq = match send_command(&mut client, &[b"OBJECT", b"FREQ", b"k_check"]) {
        RespFrame::Integer(n) => n,
        other => panic!("OBJECT FREQ failed: {other:?}"),
    };
    assert!(
        freq <= 10,
        "lfu-log-factor consumer drifted after failed atomic batches: got freq={freq}"
    );

    // 3) List consumer still uses list-compress-depth=0 (not 1).
    let elem = vec![b'Z'; 200];
    let mut push: Vec<&[u8]> = vec![b"RPUSH", b"l_check"];
    for _ in 0..20 {
        push.push(&elem);
    }
    assert_eq!(send_command(&mut client, &push), RespFrame::Integer(20));
    let dbg = match send_command(&mut client, &[b"DEBUG", b"OBJECT", b"l_check"]) {
        RespFrame::SimpleString(s) => s,
        other => panic!("DEBUG OBJECT l_check failed: {other:?}"),
    };
    assert!(
        dbg.contains("ql_compressed:0"),
        "list-compress-depth consumer drifted after failed atomic batches: {dbg}"
    );

    // Valid boundary values (0 and i32::MAX) still succeed cleanly.
    assert_eq!(
        send_command(
            &mut client,
            &[
                b"CONFIG",
                b"SET",
                b"tcp-keepalive",
                b"2147483647",
                b"lfu-log-factor",
                b"0",
                b"list-compress-depth",
                b"2147483647",
            ]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(config_get(&mut client, "tcp-keepalive"), "2147483647");
    assert_eq!(config_get(&mut client, "lfu-log-factor"), "0");
    assert_eq!(config_get(&mut client, "list-compress-depth"), "2147483647");

    drop(client);
    server.shutdown_clean(port);
}
