//! Real-binary acceptance tests for the external TLS proxy boundary (#7).
//!
//! Verifies:
//! 1. All active native TLS directives fail closed across config file, CLI, and
//!    runtime `CONFIG SET` in both `strict` and `hardened` modes without
//!    opening a plaintext listener or leaking paths/passphrases, while inert
//!    disablers (`0`/`no`/`""`) and CLI override precedence stay supported.
//! 2. Normal startup diagnostics and `INFO server` explicitly disclose the
//!    effective plaintext listener transport and external-proxy TLS boundary.
//! 3. A real TLS-terminating proxy with disposable certificates in front of
//!    both an isolated Unix-socket-only backend (`--port 0`) and an isolated
//!    loopback TCP backend enforces valid SNI/CA verification and prevents
//!    plaintext/unauthorized bypass.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_protocol::{RespFrame, parse_frame};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_frankenredis")
}

fn reserve_port() -> u16 {
    static NEXT_PORT: AtomicU16 = AtomicU16::new(26000);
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

fn send_command_stream<S: Read + Write>(stream: &mut S, parts: &[&[u8]]) -> RespFrame {
    let wire = encode_command(parts);
    stream.write_all(&wire).expect("write RESP command");
    stream.flush().expect("flush RESP command");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Ok(parsed) = parse_frame(&buf) {
            return parsed.frame;
        }
        let n = stream.read(&mut chunk).expect("read RESP reply");
        assert!(n > 0, "unexpected EOF waiting for RESP reply");
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn send_command(stream: &mut TcpStream, parts: &[&[u8]]) -> RespFrame {
    send_command_stream(stream, parts)
}

fn connect_client(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to frankenredis");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    stream
}

fn config_get(stream: &mut TcpStream, key: &str) -> String {
    match send_command(stream, &[b"CONFIG", b"GET", key.as_bytes()]) {
        RespFrame::Array(Some(items)) if items.len() == 2 => match &items[1] {
            RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
            other => panic!("unexpected CONFIG GET {key} value: {other:?}"),
        },
        other => panic!("unexpected CONFIG GET {key} reply: {other:?}"),
    }
}

fn info_server(stream: &mut TcpStream) -> String {
    match send_command(stream, &[b"INFO", b"server"]) {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        other => panic!("unexpected INFO server reply: {other:?}"),
    }
}

struct ManagedChild {
    child: Child,
    log_path: PathBuf,
}

impl ManagedChild {
    fn spawn_ready_tcp(mut cmd: Command, log_path: PathBuf, port: u16) -> Self {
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
                "timed out waiting for port {port}:\n{}",
                fs::read_to_string(&log_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(15));
        }
    }

    #[cfg(unix)]
    fn spawn_ready_unix(mut cmd: Command, log_path: PathBuf, sock_path: &Path) -> Self {
        let log_file = fs::File::create(&log_path).expect("create stderr log");
        cmd.stdout(Stdio::null()).stderr(Stdio::from(log_file));
        let mut child = cmd.spawn().expect("spawn frankenredis");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if std::os::unix::net::UnixStream::connect(sock_path).is_ok() {
                return Self { child, log_path };
            }
            if let Ok(Some(status)) = child.try_wait() {
                let logs = fs::read_to_string(&log_path).unwrap_or_default();
                panic!(
                    "frankenredis exited early ({status}) before binding unix socket {}:\n{logs}",
                    sock_path.display()
                );
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for unix socket {}:\n{}",
                sock_path.display(),
                fs::read_to_string(&log_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn log_contents(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_and_expect_startup_refusal(mut cmd: Command, port: u16, log_path: &Path) -> (i32, String) {
    let log_file = fs::File::create(log_path).expect("create refusal log");
    cmd.stdout(Stdio::null()).stderr(Stdio::from(log_file));
    let mut child = cmd.spawn().expect("spawn frankenredis refusal case");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        assert!(
            TcpStream::connect(("127.0.0.1", port)).is_err(),
            "refused TLS config must never open plaintext TCP port {port}"
        );
        if let Some(status) = child.try_wait().expect("poll child exit") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for startup refusal:\n{}",
            fs::read_to_string(log_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(10));
    };
    let logs = fs::read_to_string(log_path).unwrap_or_default();
    (status.code().unwrap_or(-1), logs)
}

#[test]
fn tls_directives_fail_closed_across_file_cli_override_and_runtime_in_both_modes() {
    let active_cases: &[(&str, &str, Option<&str>)] = &[
        ("tls-port", "6380", None),
        ("cluster-announce-tls-port", "7443", None),
        ("tls-replication", "yes", None),
        ("tls-cluster", "yes", None),
        ("tls-prefer-server-ciphers", "yes", None),
        ("tls-session-caching", "yes", None),
        ("tls-auth-clients", "yes", None),
        ("tls-auth-clients", "optional", None),
        ("tls-session-cache-size", "1024", None),
        ("tls-session-cache-timeout", "60", None),
        (
            "tls-cert-file",
            "/secret/tls/server.crt",
            Some("/secret/tls/server.crt"),
        ),
        (
            "tls-key-file",
            "/secret/tls/server.key",
            Some("/secret/tls/server.key"),
        ),
        (
            "tls-key-file-pass",
            "top-secret-key-passphrase",
            Some("top-secret-key-passphrase"),
        ),
        (
            "tls-ca-cert-file",
            "/secret/tls/ca.crt",
            Some("/secret/tls/ca.crt"),
        ),
        (
            "tls-ca-cert-dir",
            "/secret/tls/certs",
            Some("/secret/tls/certs"),
        ),
        (
            "tls-client-cert-file",
            "/secret/tls/client.crt",
            Some("/secret/tls/client.crt"),
        ),
        (
            "tls-client-key-file",
            "/secret/tls/client.key",
            Some("/secret/tls/client.key"),
        ),
        (
            "tls-client-key-file-pass",
            "top-secret-client-passphrase",
            Some("top-secret-client-passphrase"),
        ),
        (
            "tls-dh-params-file",
            "/secret/tls/dh.pem",
            Some("/secret/tls/dh.pem"),
        ),
        ("tls-protocols", "TLSv1.2 TLSv1.3", None),
        ("tls-ciphers", "HIGH:!aNULL", None),
        ("tls-ciphersuites", "TLS_AES_256_GCM_SHA384", None),
    ];

    for mode in ["strict", "hardened"] {
        // 1. Every active TLS directive fails closed from config file AND from CLI
        //    without binding the TCP port or leaking sensitive paths/passphrases.
        for &(key, val, must_not_leak) in active_cases {
            for from_file in [true, false] {
                let dir = unique_temp_dir("fr-tls-refuse");
                let port = reserve_port();
                let mut cmd = Command::new(bin_path());
                cmd.args(["--bind", "127.0.0.1", "--port"])
                    .arg(port.to_string())
                    .args(["--mode", mode, "--save", "", "--appendonly", "no"])
                    .current_dir(&dir);
                if from_file {
                    let conf = dir.join("redis.conf");
                    let formatted_val = if val.contains(' ') {
                        format!("\"{val}\"")
                    } else {
                        val.to_string()
                    };
                    fs::write(&conf, format!("{key} {formatted_val}\n")).expect("write conf");
                    cmd.arg("--config").arg(&conf);
                } else {
                    cmd.arg(format!("--{key}")).arg(val);
                }
                let (code, logs) =
                    spawn_and_expect_startup_refusal(cmd, port, &dir.join("stderr.log"));
                assert_eq!(
                    code, 1,
                    "mode={mode} from_file={from_file} {key}={val} must exit 1:\n{logs}"
                );
                assert!(
                    logs.contains(
                        "wire TLS is delegated to stunnel, spiped, or a TLS reverse proxy"
                    ),
                    "mode={mode} from_file={from_file} {key}={val} missing proxy boundary explanation:\n{logs}"
                );
                if let Some(secret) = must_not_leak {
                    assert!(
                        !logs.contains(secret),
                        "mode={mode} from_file={from_file} {key} leaked sensitive value {secret:?} in stderr:\n{logs}"
                    );
                }
            }
        }

        // 2. CLI inert disablers override active config-file TLS directives cleanly,
        //    startup diagnostics + INFO server disclose plaintext transport & external-proxy TLS,
        //    and runtime CONFIG SET refuses every active TLS directive atomically.
        let dir = unique_temp_dir("fr-tls-override");
        let port = reserve_port();
        let conf = dir.join("imported.conf");
        fs::write(
            &conf,
            "\
tls-port 6380
cluster-announce-tls-port 7443
tls-replication yes
tls-cluster yes
tls-prefer-server-ciphers yes
tls-session-caching yes
tls-auth-clients yes
tls-session-cache-size 20480
tls-session-cache-timeout 300
tls-cert-file /secret/imported/server.crt
tls-key-file /secret/imported/server.key
tls-key-file-pass imported-secret-pass
tls-ca-cert-file /secret/imported/ca.crt
tls-ca-cert-dir /secret/imported/certs
tls-client-cert-file /secret/imported/client.crt
tls-client-key-file /secret/imported/client.key
tls-client-key-file-pass imported-client-pass
tls-dh-params-file /secret/imported/dh.pem
tls-protocols \"TLSv1.2 TLSv1.3\"
tls-ciphers \"HIGH:!aNULL\"
tls-ciphersuites \"TLS_AES_256_GCM_SHA384\"
",
        )
        .expect("write imported conf");

        let mut cmd = Command::new(bin_path());
        cmd.args(["--bind", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .args(["--mode", mode, "--save", "", "--appendonly", "no"])
            .arg("--config")
            .arg(&conf)
            .args([
                "--tls-port",
                "0",
                "--cluster-announce-tls-port",
                "0",
                "--tls-replication",
                "no",
                "--tls-cluster",
                "no",
                "--tls-prefer-server-ciphers",
                "no",
                "--tls-session-caching",
                "no",
                "--tls-auth-clients",
                "no",
                "--tls-session-cache-size",
                "0",
                "--tls-session-cache-timeout",
                "0",
                "--tls-cert-file",
                "",
                "--tls-key-file",
                "",
                "--tls-key-file-pass",
                "",
                "--tls-ca-cert-file",
                "",
                "--tls-ca-cert-dir",
                "",
                "--tls-client-cert-file",
                "",
                "--tls-client-key-file",
                "",
                "--tls-client-key-file-pass",
                "",
                "--tls-dh-params-file",
                "",
                "--tls-protocols",
                "",
                "--tls-ciphers",
                "",
                "--tls-ciphersuites",
                "",
            ])
            .current_dir(&dir);

        let server = ManagedChild::spawn_ready_tcp(cmd, dir.join("server.log"), port);
        let mut client = connect_client(port);
        assert_eq!(
            send_command(&mut client, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );

        let logs = server.log_contents();
        assert!(
            logs.contains("transport=tcp-plaintext, tls=external-proxy"),
            "mode={mode} ready banner must disclose plaintext transport & proxy TLS:\n{logs}"
        );
        assert!(
            logs.contains("listener security: effective_transport=tcp-plaintext")
                && logs.contains("terminate TLS in stunnel, spiped, or a TLS reverse proxy")
                && logs.contains("isolate this plaintext backend"),
            "mode={mode} startup diagnostics must disclose proxy termination & backend isolation:\n{logs}"
        );

        let info = info_server(&mut client);
        let expected_listener = format!(
            "listener0:name=tcp,bind=127.0.0.1,port={port},transport=plaintext,tls=external-proxy\r\n"
        );
        assert!(
            info.contains(&expected_listener),
            "mode={mode} INFO server missing effective listener disclosure {expected_listener:?}:\n{info}"
        );

        // Runtime CONFIG SET accepts inert disablers.
        for &(k, v) in &[
            ("tls-port", "0"),
            ("tls-replication", "no"),
            ("tls-cluster", "no"),
            ("tls-auth-clients", "no"),
            ("tls-session-caching", "no"),
            ("tls-session-cache-size", "0"),
            ("tls-session-cache-timeout", "0"),
            ("tls-protocols", ""),
            ("tls-ciphers", ""),
            ("tls-key-file-pass", ""),
        ] {
            assert_eq!(
                send_command(
                    &mut client,
                    &[b"CONFIG", b"SET", k.as_bytes(), v.as_bytes()]
                ),
                RespFrame::SimpleString("OK".to_string()),
                "mode={mode} inert runtime disabler {k}={v} must succeed"
            );
        }

        // Runtime CONFIG SET refuses EVERY active TLS directive and preserves atomic multi-key rollback.
        let orig_maxclients = config_get(&mut client, "maxclients");
        for &(key, val, _) in active_cases {
            let before = config_get(&mut client, key);
            let reply = send_command(
                &mut client,
                &[
                    b"CONFIG",
                    b"SET",
                    b"maxclients",
                    b"4321",
                    key.as_bytes(),
                    val.as_bytes(),
                ],
            );
            assert!(
                matches!(reply, RespFrame::Error(ref err) if err.contains("wire TLS is delegated")),
                "mode={mode} runtime CONFIG SET {key}={val} must fail closed, got {reply:?}"
            );
            assert_eq!(
                config_get(&mut client, key),
                before,
                "mode={mode} failed CONFIG SET mutated {key}"
            );
            assert_eq!(
                config_get(&mut client, "maxclients"),
                orig_maxclients,
                "mode={mode} failed multi-key CONFIG SET mutated maxclients alongside {key}"
            );
        }
    }
}

/// Real TLS-terminating proxy script using Python's stdlib `ssl` + `socket`
/// (OpenSSL). Accepts TLS on `127.0.0.1:<tls_port>` and forwards bytes to
/// either a private Unix socket (`unix:<path>`) or loopback TCP (`tcp:<host>:<port>`).
const TLS_PROXY_SCRIPT: &str = r#"
import os
import socket
import ssl
import sys
import threading

listen_port = int(sys.argv[1])
cert_path = sys.argv[2]
key_path = sys.argv[3]
backend = sys.argv[4]

ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_2
ctx.load_cert_chain(certfile=cert_path, keyfile=key_path)

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", listen_port))
srv.listen(32)
print(f"PROXY_READY {listen_port}", flush=True)

def pipe(src, dst):
    try:
        while True:
            data = src.recv(8192)
            if not data:
                break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass

def handle(raw_conn):
    tls_conn = None
    up = None
    try:
        tls_conn = ctx.wrap_socket(raw_conn, server_side=True)
        if backend.startswith("unix:"):
            up = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            up.connect(backend[5:])
        elif backend.startswith("tcp:"):
            _, host, port_s = backend.split(":", 2)
            up = socket.create_connection((host, int(port_s)), timeout=5)
        else:
            raise ValueError(f"bad backend: {backend}")
        t1 = threading.Thread(target=pipe, args=(tls_conn, up), daemon=True)
        t2 = threading.Thread(target=pipe, args=(up, tls_conn), daemon=True)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
    except OSError:
        pass
    finally:
        for s in (tls_conn, up, raw_conn):
            if s is not None:
                try:
                    s.close()
                except OSError:
                    pass

while True:
    try:
        conn, _ = srv.accept()
    except OSError:
        break
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
"#;

const TLS_CLIENT_PROBE_SCRIPT: &str = r#"
import socket
import ssl
import sys

mode = sys.argv[1]
port = int(sys.argv[2])
ca_path = sys.argv[3]
server_name = sys.argv[4]
password = sys.argv[5]

def encode_cmd(*parts):
    out = [f"*{len(parts)}\r\n".encode()]
    for p in parts:
        b = p.encode()
        out.append(f"${len(b)}\r\n".encode() + b + b"\r\n")
    return b"".join(out)

def read_line(sock):
    buf = bytearray()
    while not buf.endswith(b"\r\n"):
        ch = sock.recv(1)
        if not ch:
            raise EOFError("unexpected EOF")
        buf.extend(ch)
    return bytes(buf[:-2])

def read_resp(sock):
    line = read_line(sock)
    prefix = line[:1]
    body = line[1:]
    if prefix in (b"+", b"-", b":"):
        return (prefix.decode(), body.decode())
    if prefix == b"$":
        n = int(body)
        if n < 0:
            return ("$", None)
        data = bytearray()
        while len(data) < n + 2:
            chunk = sock.recv(n + 2 - len(data))
            if not chunk:
                raise EOFError("unexpected EOF in bulk")
            data.extend(chunk)
        return ("$", bytes(data[:-2]).decode())
    raise RuntimeError(f"unexpected RESP prefix: {line!r}")

if mode == "plaintext_to_tls":
    with socket.create_connection(("127.0.0.1", port), timeout=3) as s:
        s.settimeout(2)
        s.sendall(encode_cmd("PING"))
        try:
            data = s.recv(128)
        except OSError:
            data = b""
        assert b"PONG" not in data, f"TLS frontend replied PONG to plaintext: {data!r}"
        print("PLAINTEXT_REJECTED")
        sys.exit(0)

ctx = ssl.create_default_context(ssl.Purpose.SERVER_AUTH, cafile=ca_path)
ctx.check_hostname = True
ctx.verify_mode = ssl.CERT_REQUIRED

try:
    with socket.create_connection(("127.0.0.1", port), timeout=5) as raw:
        with ctx.wrap_socket(raw, server_hostname=server_name) as s:
            s.settimeout(5)
            if mode != "valid":
                print(f"UNEXPECTED_HANDSHAKE_SUCCESS {mode}")
                sys.exit(2)
            assert read_resp(s) if False else True
            s.sendall(encode_cmd("AUTH", password))
            assert read_resp(s) == ("+", "OK")
            s.sendall(encode_cmd("PING"))
            assert read_resp(s) == ("+", "PONG")
            s.sendall(encode_cmd("SET", "tls:proxy:key", "verified-value"))
            assert read_resp(s) == ("+", "OK")
            s.sendall(encode_cmd("GET", "tls:proxy:key"))
            assert read_resp(s) == ("$", "verified-value")
            s.sendall(encode_cmd("INFO", "server"))
            kind, info = read_resp(s)
            assert kind == "$" and info is not None
            print(f"TLS_OK {s.version()}")
            for line in info.splitlines():
                if line.startswith("listener"):
                    print(line)
except ssl.SSLCertVerificationError as exc:
    if mode in ("wrong_hostname", "wrong_ca"):
        print(f"TLS_VERIFY_FAILED {exc.verify_code} {exc.verify_message}")
        sys.exit(0)
    raise
"#;

struct ProxyChild {
    child: Child,
}

impl ProxyChild {
    fn spawn(port: u16, cert: &Path, key: &Path, backend: &str) -> Self {
        let mut child = Command::new("python3")
            .args(["-B", "-c", TLS_PROXY_SCRIPT])
            .arg(port.to_string())
            .arg(cert)
            .arg(key)
            .arg(backend)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3 TLS proxy");
        let stdout = child.stdout.take().expect("proxy stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read proxy readiness");
        assert!(
            line.starts_with("PROXY_READY "),
            "TLS proxy failed to start: {line:?}"
        );
        Self { child }
    }
}

impl Drop for ProxyChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_openssl(args: &[&str], dir: &Path) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run openssl");
    assert!(
        out.status.success(),
        "openssl {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn generate_disposable_certs(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let ca_key = dir.join("ca.key");
    let ca_crt = dir.join("ca.crt");
    let other_ca_key = dir.join("other-ca.key");
    let other_ca_crt = dir.join("other-ca.crt");
    let srv_key = dir.join("server.key");
    let srv_csr = dir.join("server.csr");
    let srv_crt = dir.join("server.crt");
    let ext_cnf = dir.join("server-ext.cnf");

    fs::write(
        &ext_cnf,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:cache.frankenredis.test,IP:127.0.0.1\n",
    )
    .expect("write SAN ext file");

    // Primary disposable CA (with X.509v3 CA extensions required by OpenSSL 3.5 / Python 3.13).
    run_openssl(
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "ca.key",
            "-out",
            "ca.crt",
            "-days",
            "1",
            "-subj",
            "/CN=FrankenRedis Disposable Test CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ],
        dir,
    );
    // Unrelated CA to prove untrusted cert verification fails closed.
    run_openssl(
        &[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "other-ca.key",
            "-out",
            "other-ca.crt",
            "-days",
            "1",
            "-subj",
            "/CN=Untrusted Disposable CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ],
        dir,
    );
    // Server CSR + signed leaf cert.
    run_openssl(
        &[
            "req",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "server.key",
            "-out",
            "server.csr",
            "-subj",
            "/CN=cache.frankenredis.test",
        ],
        dir,
    );
    run_openssl(
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.crt",
            "-days",
            "1",
            "-extfile",
            "server-ext.cnf",
        ],
        dir,
    );
    let _ = (&ca_key, &other_ca_key, &srv_csr);
    (ca_crt, other_ca_crt, srv_crt, srv_key)
}

fn run_tls_probe(
    mode: &str,
    port: u16,
    ca_path: &Path,
    server_name: &str,
    password: &str,
) -> String {
    let out = Command::new("python3")
        .args(["-B", "-c", TLS_CLIENT_PROBE_SCRIPT])
        .arg(mode)
        .arg(port.to_string())
        .arg(ca_path)
        .arg(server_name)
        .arg(password)
        .output()
        .expect("run python3 TLS client probe");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "TLS probe mode={mode} failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

#[cfg(unix)]
#[test]
fn real_tls_terminating_proxy_enforces_sni_and_isolated_backend_boundary() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;

    let cert_dir = unique_temp_dir("fr-tls-certs");
    let (ca_crt, other_ca_crt, srv_crt, srv_key) = generate_disposable_certs(&cert_dir);
    let backend_pass = "proxy-boundary-ephemeral-secret";

    // =========================================================================
    // Topology A: Private Unix-socket-only backend (`--port 0`, mode 0600 in 0700 dir)
    // =========================================================================
    let unix_dir = unique_temp_dir("fr-tls-unix-backend");
    fs::set_permissions(&unix_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    let sock_path = unix_dir.join("backend.sock");
    let mut unix_cmd = Command::new(bin_path());
    unix_cmd
        .args([
            "--port",
            "0",
            "--unixsocket",
            sock_path.to_str().expect("utf8 sock path"),
            "--unixsocketperm",
            "600",
            "--requirepass",
            backend_pass,
            "--save",
            "",
            "--appendonly",
            "no",
        ])
        .current_dir(&unix_dir);
    let unix_server =
        ManagedChild::spawn_ready_unix(unix_cmd, unix_dir.join("server.log"), &sock_path);

    let sock_mode = fs::metadata(&sock_path)
        .expect("stat unix socket")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        sock_mode, 0o600,
        "isolated Unix backend socket must enforce 0600 permissions"
    );
    let unix_logs = unix_server.log_contents();
    assert!(
        unix_logs.contains("transport=unix-plaintext, tls=external-proxy")
            && unix_logs.contains("listener security: effective_transport=unix-plaintext"),
        "Unix backend startup logs must disclose unix-plaintext & external-proxy TLS:\n{unix_logs}"
    );

    let tls_port_unix = reserve_port();
    let _unix_proxy = ProxyChild::spawn(
        tls_port_unix,
        &srv_crt,
        &srv_key,
        &format!("unix:{}", sock_path.display()),
    );

    // 1. Valid TLS client with trusted CA + matching SNI succeeds end-to-end.
    let valid_out = run_tls_probe(
        "valid",
        tls_port_unix,
        &ca_crt,
        "cache.frankenredis.test",
        backend_pass,
    );
    assert!(
        valid_out.contains("TLS_OK TLSv1.")
            && valid_out.contains("listener0:name=unix,transport=plaintext,tls=external-proxy"),
        "valid TLS client over Unix backend must succeed and see unix listener disclosure:\n{valid_out}"
    );

    // 2. Wrong hostname fails closed at TLS verification.
    let bad_host_out = run_tls_probe(
        "wrong_hostname",
        tls_port_unix,
        &ca_crt,
        "wrong.frankenredis.test",
        backend_pass,
    );
    assert!(
        bad_host_out.contains("TLS_VERIFY_FAILED"),
        "mismatched hostname must fail TLS verification:\n{bad_host_out}"
    );

    // 3. Untrusted CA fails closed at TLS verification.
    let bad_ca_out = run_tls_probe(
        "wrong_ca",
        tls_port_unix,
        &other_ca_crt,
        "cache.frankenredis.test",
        backend_pass,
    );
    assert!(
        bad_ca_out.contains("TLS_VERIFY_FAILED"),
        "untrusted CA must fail TLS verification:\n{bad_ca_out}"
    );

    // 4. Plaintext client directly to the TLS proxy port is rejected.
    let plain_out = run_tls_probe(
        "plaintext_to_tls",
        tls_port_unix,
        &ca_crt,
        "cache.frankenredis.test",
        backend_pass,
    );
    assert!(plain_out.contains("PLAINTEXT_REJECTED"), "{plain_out}");

    // 5. Client outside the proxy cannot bypass to plaintext: TCP port is disabled
    //    (--port 0), and an unauthenticated probe to the private Unix socket gets NOAUTH.
    let mut unauth_unix = UnixStream::connect(&sock_path).expect("connect private unix socket");
    unauth_unix
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("read timeout");
    let unauth_reply = send_command_stream(&mut unauth_unix, &[b"PING"]);
    assert!(
        matches!(unauth_reply, RespFrame::Error(ref e) if e.starts_with("NOAUTH")),
        "unauthenticated direct Unix-socket probe must fail with NOAUTH, got {unauth_reply:?}"
    );

    // =========================================================================
    // Topology B: Isolated loopback TCP backend (`--bind 127.0.0.1` + requirepass)
    // =========================================================================
    let tcp_dir = unique_temp_dir("fr-tls-tcp-backend");
    let backend_port = reserve_port();
    let mut tcp_cmd = Command::new(bin_path());
    tcp_cmd
        .args(["--bind", "127.0.0.1", "--port"])
        .arg(backend_port.to_string())
        .args([
            "--requirepass",
            backend_pass,
            "--save",
            "",
            "--appendonly",
            "no",
        ])
        .current_dir(&tcp_dir);
    let _tcp_server =
        ManagedChild::spawn_ready_tcp(tcp_cmd, tcp_dir.join("server.log"), backend_port);

    let tls_port_tcp = reserve_port();
    let _tcp_proxy = ProxyChild::spawn(
        tls_port_tcp,
        &srv_crt,
        &srv_key,
        &format!("tcp:127.0.0.1:{backend_port}"),
    );

    let valid_tcp_out = run_tls_probe(
        "valid",
        tls_port_tcp,
        &ca_crt,
        "cache.frankenredis.test",
        backend_pass,
    );
    let expected_tcp_listener = format!(
        "listener0:name=tcp,bind=127.0.0.1,port={backend_port},transport=plaintext,tls=external-proxy"
    );
    assert!(
        valid_tcp_out.contains("TLS_OK TLSv1.") && valid_tcp_out.contains(&expected_tcp_listener),
        "valid TLS client over loopback TCP backend must succeed and report {expected_tcp_listener:?}:\n{valid_tcp_out}"
    );

    let bad_host_tcp = run_tls_probe(
        "wrong_hostname",
        tls_port_tcp,
        &ca_crt,
        "wrong.frankenredis.test",
        backend_pass,
    );
    assert!(bad_host_tcp.contains("TLS_VERIFY_FAILED"), "{bad_host_tcp}");

    // Unauthenticated direct plaintext bypass to backend TCP port is refused with NOAUTH.
    let mut unauth_tcp = connect_client(backend_port);
    let unauth_tcp_reply = send_command(&mut unauth_tcp, &[b"PING"]);
    assert!(
        matches!(unauth_tcp_reply, RespFrame::Error(ref e) if e.starts_with("NOAUTH")),
        "unauthenticated plaintext probe to backend must fail with NOAUTH, got {unauth_tcp_reply:?}"
    );
}
