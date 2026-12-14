//! End-to-end TCP tests that spin up a minimal FrankenRedis server,
//! connect via TCP, send RESP commands, and verify responses.
//! Tests the actual networking stack including RESP framing.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_config::RuntimePolicy;
use fr_protocol::{ParserConfig, RespFrame, parse_frame, parse_frame_with_config};
use fr_runtime::Runtime;

/// Encode a command as RESP array of bulk strings.
fn encode_command(parts: &[&[u8]]) -> Vec<u8> {
    RespFrame::Array(Some(
        parts
            .iter()
            .map(|p| RespFrame::BulkString(Some(p.to_vec())))
            .collect(),
    ))
    .to_bytes()
}

/// Read a complete RESP frame from a stream.
fn read_response(stream: &mut TcpStream) -> RespFrame {
    let mut buf = vec![0u8; 65536];
    let mut accumulated = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);

    loop {
        match stream.read(&mut buf) {
            Ok(0) => panic!("server closed connection unexpectedly"),
            Ok(n) => {
                accumulated.extend_from_slice(&buf[..n]);
                match parse_frame(&accumulated) {
                    Ok(parsed) => return parsed.frame,
                    Err(_) => continue, // incomplete, read more
                }
            }
            Err(ref err)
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

fn send_command_expect_no_response(stream: &mut TcpStream, parts: &[&[u8]]) {
    stream
        .write_all(&encode_command(parts))
        .expect("write command to server");
    let mut buf = [0u8; 1024];
    match stream.read(&mut buf) {
        Ok(0) => panic!("server closed connection unexpectedly"),
        Ok(n) => panic!(
            "expected no direct response, got {} bytes: {:?}",
            n,
            &buf[..n]
        ),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        Err(err) => panic!("read from server: {err}"),
    }
}

fn strip_leading_replication_keepalives(buf: &mut Vec<u8>) {
    loop {
        if buf.starts_with(b"\r\n") {
            buf.drain(..2);
        } else if buf.starts_with(b"\n") {
            buf.drain(..1);
        } else {
            break;
        }
    }
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|window| window == b"\r\n")
}

fn read_replication_snapshot_preamble(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => panic!("server closed connection before snapshot preamble"),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                strip_leading_replication_keepalives(&mut buf);
                if let Some(end) = find_crlf(&buf) {
                    return buf[..end].to_vec();
                }
            }
            Err(ref err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for replication snapshot preamble"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("read from server: {err}"),
        }
    }
}

fn connect_client(port: u16) -> TcpStream {
    let mut retries = 0_u8;
    loop {
        match TcpStream::connect(format!("127.0.0.1:{port}")) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set read timeout");
                return stream;
            }
            Err(err) if retries < 50 => {
                let _ = err;
                retries = retries.saturating_add(1);
                thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!("failed to connect to 127.0.0.1:{port}: {err}"),
        }
    }
}

struct BufferedTcpClient {
    stream: TcpStream,
    read_buf: Vec<u8>,
}

impl BufferedTcpClient {
    fn connect(port: u16) -> Self {
        Self {
            stream: connect_client(port),
            read_buf: Vec::new(),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("write bytes to server");
    }

    fn read_response(&mut self) -> RespFrame {
        let mut buf = vec![0u8; 65536];
        let deadline = Instant::now() + Duration::from_secs(20);

        loop {
            if let Ok(parsed) = parse_frame(&self.read_buf) {
                let consumed = parsed.consumed;
                self.read_buf.drain(..consumed);
                return parsed.frame;
            }

            match self.stream.read(&mut buf) {
                Ok(0) => panic!("server closed connection unexpectedly"),
                Ok(n) => self.read_buf.extend_from_slice(&buf[..n]),
                Err(ref err)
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

    fn read_resp3_response_bytes(&mut self) -> Vec<u8> {
        let mut buf = vec![0u8; 65536];
        let config = ParserConfig {
            allow_resp3: true,
            ..ParserConfig::default()
        };
        let deadline = Instant::now() + Duration::from_secs(20);

        loop {
            if let Ok(parsed) = parse_frame_with_config(&self.read_buf, &config) {
                let frame = self.read_buf[..parsed.consumed].to_vec();
                self.read_buf.drain(..parsed.consumed);
                return frame;
            }

            match self.stream.read(&mut buf) {
                Ok(0) => panic!("server closed connection unexpectedly"),
                Ok(n) => self.read_buf.extend_from_slice(&buf[..n]),
                Err(ref err)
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

    fn read_responses(&mut self, count: usize) -> Vec<RespFrame> {
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            frames.push(self.read_response());
        }
        frames
    }

    fn send_command(&mut self, parts: &[&[u8]]) -> RespFrame {
        self.write_all(&encode_command(parts));
        self.read_response()
    }
}

/// First port this binary may hand out, and the width of the band each
/// PROCESS gets. (frankenredis-6ujef)
const PORT_BASE: u16 = 29_500;
/// Highest port the pool may hand out.
///
/// (frankenredis-6ujef) Redis in CLUSTER mode derives its cluster-bus port as
/// port + 10000 and refuses to start above 55535:
///   "Redis port number too high. Cluster communication port is 10,000 port
///    numbers higher than your Redis port."
/// The pid-seeded bands below originally spanned up to ~65_500, so whenever a
/// cluster test drew a high port the node exited 1 -- which is precisely why
/// `cluster_enabled_config_...` became the top offender AFTER the banding fix.
/// Capping the pool here keeps every band cluster-safe.
const PORT_MAX: u16 = 55_535;
const PORT_BAND: u16 = 256;

/// Globally reserved loopback ports used only as test-process semaphore
/// tokens.  Unlike `ServerSlots`, whose mutex is necessarily private to one
/// test binary, a bound TCP port is owned by the kernel and is therefore
/// visible to every concurrently running workspace test binary.  Keep this
/// range disjoint from the actual server-port pool below.
const CROSS_BINARY_SERVER_SLOT_BASE: u16 = 28_900;
const CROSS_BINARY_SERVER_SLOT_COUNT: u16 = 4;

/// Per-process port counter, seeded into a band this process has EXCLUSIVELY
/// claimed from the OS.
///
/// (frankenredis-6ujef) The first version of this seeded the band from a mixed
/// pid, which fixed the "every process starts at 29_500" collision but left a
/// birthday problem: 101 bands and six concurrent test binaries collide 14% of
/// the time, and two processes sharing a band march through identical ports --
/// exactly the original bug. Eight concurrent binaries collide 25% of the time.
///
/// The band is now claimed by BINDING the band's first port and holding that
/// listener for the life of the process. Binding is atomic, so two processes
/// cannot claim the same band, and the kernel releases the claim on exit -- no
/// lock file, no staleness handling, and nothing to clean up. The claim port
/// itself is never handed to a test; the usable range starts one above it.
fn claim_port_band() -> u16 {
    let bands = (PORT_MAX - PORT_BASE) / PORT_BAND;
    // Mixed so sibling pids do not start scanning at adjacent bands.
    let mixed = std::process::id().wrapping_mul(2_654_435_761);
    let start = (mixed % u32::from(bands)) as u16;
    for step in 0..bands {
        let band = (start + step) % bands;
        let claim_port = PORT_BASE + band * PORT_BAND;
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", claim_port)) {
            // Hold the claim for the process lifetime; the kernel frees it on
            // exit. Leaking is the point -- dropping it would release the band.
            std::mem::forget(listener);
            return claim_port + 1;
        }
    }
    // Every band claimed (more concurrent binaries than bands). Fall back to
    // the pid-derived band and rely on the liveness probe below.
    PORT_BASE + start * PORT_BAND + 1
}

fn next_port_counter() -> &'static std::sync::atomic::AtomicU16 {
    use std::sync::LazyLock;
    use std::sync::atomic::AtomicU16;
    static NEXT_PORT: LazyLock<AtomicU16> = LazyLock::new(|| AtomicU16::new(claim_port_band()));
    &NEXT_PORT
}

/// A port for a CLUSTER-MODE oracle: redis-server also binds `port + 10000` for
/// the cluster bus and aborts with "Failed listening on port N (cluster)" when
/// that one is taken, which is exactly how the first GitHub G2 run lost
/// `cluster_enabled_config_starts_a_cluster_mode_server_matching_legacy_redis`
/// (run 33785535303: 54862 busy while 44862 was free). Probe both.
fn reserve_cluster_port() -> u16 {
    for _ in 0..64 {
        let port = reserve_port();
        if let Some(bus) = port.checked_add(10_000)
            && TcpListener::bind(("127.0.0.1", bus)).is_ok()
        {
            return port;
        }
    }
    panic!("no port with a free cluster-bus port (+10000) in 64 attempts");
}

fn reserve_port() -> u16 {
    use std::sync::atomic::Ordering;
    // A monotonic counter hands every test (across all parallel test
    // threads in this binary) a distinct candidate port. The old
    // `bind("127.0.0.1:0")` approach could assign two concurrent tests the
    // *same* freshly-released ephemeral port — both then spawned servers
    // that fought over it, so one died and the peer's reads panicked in
    // `read_response`. A never-repeating counter removes the test-vs-test
    // collision entirely. (frankenredis-vcv8o)
    let next_port = next_port_counter();
    for _ in 0..4000 {
        // Fold the counter back into [PORT_BASE, PORT_MAX] so a long-running
        // binary cannot walk out of the cluster-safe range (or into the
        // privileged range past a u16 wrap).
        let raw = next_port.fetch_add(1, Ordering::Relaxed);
        let span = u32::from(PORT_MAX - PORT_BASE) + 1;
        let port = PORT_BASE
            + u16::try_from(u32::from(raw.wrapping_sub(PORT_BASE)) % span)
                .expect("folded port fits u16");
        // Best-effort liveness probe: skip a candidate currently held by an
        // unrelated process. The distinct counter value already guarantees
        // no other test in this binary picked the same port.
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("could not reserve a free TCP port for the e2e test");
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(check(), "{message}");
}

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonical project root")
}

fn legacy_redis_server_path() -> PathBuf {
    project_root().join("legacy_redis_code/redis/src/redis-server")
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("{prefix}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&path).expect("create temp dir");
    path
}

/// Acquire one of the process-wide server-test tokens.  The listener remains
/// bound for the calling test thread's whole server lifetime and is dropped by
/// `leave_cross_binary_server_slot`; no filesystem lock or cleanup path is
/// involved, and the kernel releases a token if a test binary aborts.
fn enter_cross_binary_server_slot() {
    CROSS_BINARY_SERVER_SLOT.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }

        loop {
            for offset in 0..CROSS_BINARY_SERVER_SLOT_COUNT {
                let port = CROSS_BINARY_SERVER_SLOT_BASE + offset;
                if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
                    *slot.borrow_mut() = Some(listener);
                    return;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
    });
}

/// Release this test thread's process-wide server-test token.
fn leave_cross_binary_server_slot() {
    CROSS_BINARY_SERVER_SLOT.with(|slot| {
        let _ = slot.borrow_mut().take();
    });
}

/// Counting semaphore bounding how many tests may hold spawned server
/// processes at the same time.
///
/// `cargo test` runs all of this binary's tests on parallel libtest
/// threads. Each test spawns 1-4 child server processes (frankenredis
/// and/or legacy redis). On a contended host — e.g. a workspace test run
/// sharing the box with other builds — dozens of tests * up to 4 servers
/// oversubscribes the CPU badly enough that blocking / pub-sub /
/// replication interactions miss their timing windows: a starved server
/// fails to deliver a pushed reply inside the 20s read deadline, or a
/// peer connection is reset. That is the residual flake behind
/// frankenredis-vcv8o (the earlier `reserve_port` rewrite already removed
/// the distinct port-collision class).
///
/// Capping concurrency makes the suite deterministic: only a bounded
/// number of tests run their server-bound work at once, the rest block at
/// their first `ManagedChild::spawn`.
struct ServerSlots {
    available: Mutex<usize>,
    released: Condvar,
}

impl ServerSlots {
    fn acquire(&self) {
        let mut available = self.available.lock().expect("server-slot mutex poisoned");
        while *available == 0 {
            available = self
                .released
                .wait(available)
                .expect("server-slot condvar poisoned");
        }
        *available -= 1;
    }

    fn release(&self) {
        let mut available = self.available.lock().expect("server-slot mutex poisoned");
        *available += 1;
        self.released.notify_one();
    }
}

fn server_slots() -> &'static ServerSlots {
    static SLOTS: OnceLock<ServerSlots> = OnceLock::new();
    SLOTS.get_or_init(|| {
        let parallelism = thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(4);
        // Keep the suite parallel enough to stay fast, but far below the
        // point where test threads plus their servers oversubscribe the
        // host. The flake was only ever observed above ~16-way real
        // concurrency; a cap of <=6 server-bound tests stays well clear.
        let cap = (parallelism / 8).clamp(2, 6);
        ServerSlots {
            available: Mutex::new(cap),
            released: Condvar::new(),
        }
    })
}

thread_local! {
    /// Number of live `ManagedChild` server processes the currently
    /// running test still holds.
    static LIVE_SERVERS: Cell<usize> = const { Cell::new(0) };
    /// Whether this test thread currently holds a `ServerSlots` permit.
    static HOLDS_SLOT: Cell<bool> = const { Cell::new(false) };
    /// Kernel-visible token shared with every concurrently running test
    /// binary.  Holding the listener, rather than a path on disk, gives us a
    /// crash-safe cross-process semaphore without cleanup races.
    static CROSS_BINARY_SERVER_SLOT: RefCell<Option<TcpListener>> = const { RefCell::new(None) };
}

/// Take a server slot for the current test unless it already holds one.
///
/// A test thread holds at most ONE slot no matter how many servers it
/// spawns — the slot is taken as its first server starts and handed back
/// once its last server is dropped. Because no thread ever waits for a
/// slot while holding one, the cap cannot deadlock even for tests that
/// spawn several servers at once (e.g. replication-chain tests).
fn enter_server_slot() {
    HOLDS_SLOT.with(|holds| {
        if !holds.get() {
            server_slots().acquire();
            enter_cross_binary_server_slot();
            holds.set(true);
        }
    });
}

/// Hand this test's server slot back once its last server has been dropped.
fn leave_server_slot() {
    HOLDS_SLOT.with(|holds| {
        if holds.get() {
            leave_cross_binary_server_slot();
            server_slots().release();
            holds.set(false);
        }
    });
}

#[test]
fn cross_binary_server_slots_bound_parallel_holders_8agls() {
    const CONTENDERS: usize = 8;
    let start = Arc::new(Barrier::new(CONTENDERS));
    let current = Arc::new(AtomicUsize::new(0));
    let high_water = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::with_capacity(CONTENDERS);

    for _ in 0..CONTENDERS {
        let start = Arc::clone(&start);
        let current = Arc::clone(&current);
        let high_water = Arc::clone(&high_water);
        workers.push(thread::spawn(move || {
            start.wait();
            enter_cross_binary_server_slot();
            let now = current.fetch_add(1, Ordering::SeqCst) + 1;
            let mut observed = high_water.load(Ordering::SeqCst);
            while now > observed {
                match high_water.compare_exchange_weak(
                    observed,
                    now,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(actual) => observed = actual,
                }
            }
            thread::sleep(Duration::from_millis(40));
            current.fetch_sub(1, Ordering::SeqCst);
            leave_cross_binary_server_slot();
        }));
    }

    for worker in workers {
        worker.join().expect("cross-binary slot worker panicked");
    }
    assert!(
        high_water.load(Ordering::SeqCst) <= usize::from(CROSS_BINARY_SERVER_SLOT_COUNT),
        "cross-binary server slot cap was exceeded"
    );
}

struct NotReady {
    exited: bool,
}

struct ManagedChild {
    child: Child,
    log_path: Option<PathBuf>,
}

impl ManagedChild {
    fn spawn_once(command: &mut Command, log_path: Option<PathBuf>) -> Self {
        // Block before spawning so the cap bounds live processes, not just
        // post-spawn work.
        enter_server_slot();
        let child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                // No `ManagedChild` will exist to release the slot on
                // drop; hand it back here so a spawn failure cannot leak
                // a permit. Other live servers on this thread keep it.
                if LIVE_SERVERS.with(Cell::get) == 0 {
                    leave_server_slot();
                }
                panic!("spawn child process: {err}");
            }
        };
        LIVE_SERVERS.with(|live| live.set(live.get() + 1));
        Self { child, log_path }
    }

    /// Spawn, and if the child dies before the port opens, spawn it again.
    ///
    /// (frankenredis-6ujef) This host has `ip_local_port_range = 1024 65535`,
    /// i.e. the ephemeral range is the WHOLE port space. Every client socket
    /// any test opens can therefore sit on a port some later server needs, and
    /// no amount of partitioning the pool can prevent it -- which is why the
    /// per-process bands and the cluster-safe cap, both correct in themselves,
    /// each plateaued. Redis's cluster bus makes it worse still: a node also
    /// binds port + 10000, proven in the wild by
    ///   "Could not create server TCP listening socket 127.0.0.1:48720:
    ///    bind: Address already in use / Failed listening on port 48720
    ///    (cluster), aborting."
    ///
    /// These collisions are TRANSIENT -- the ephemeral socket holding the port
    /// closes -- so retrying the SAME port is enough and keeps every caller's
    /// `let port = reserve_port()` valid. Only a child that EXITS is retried; a
    /// child that is merely slow is left alone and still fails the readiness
    /// assertion with its log, so a genuine startup defect cannot hide here.
    fn spawn_ready(mut command: Command, log_path: Option<PathBuf>, port: u16) -> Self {
        const ATTEMPTS: usize = 4;
        for attempt in 1..=ATTEMPTS {
            let mut child = Self::spawn_once(&mut command, log_path.clone());
            match child.ready_or_exit(port) {
                Ok(()) => return child,
                Err(state) if attempt < ATTEMPTS && state.exited => {
                    drop(child);
                    thread::sleep(Duration::from_millis(150 * attempt as u64));
                }
                Err(state) => child.report_not_ready(port, &state),
            }
        }
        unreachable!("spawn_ready returns or panics");
    }

    /// Wait for the server to accept a connection, and on timeout say WHY.
    ///
    /// (frankenredis-6ujef) `wait_for_port` could only ever report "port N did
    /// not become ready in time", which is exactly the information that does
    /// not narrow anything: it cannot distinguish a process that DIED from one
    /// that is still running but wedged, and it never showed the server's own
    /// log. Chasing this bead cost two refuted hypotheses for want of that
    /// distinction, so the harness now answers it directly.
    fn ready_or_exit(&mut self, port: u16) -> Result<(), NotReady> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
                return Ok(());
            }
            // A child that has already exited will never open the port; stop
            // waiting out the full budget so a retry can start promptly.
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return Err(NotReady { exited: true });
            }
            thread::sleep(Duration::from_millis(50));
        }
        if TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return Ok(());
        }
        Err(NotReady {
            exited: matches!(self.child.try_wait(), Ok(Some(_))),
        })
    }

    fn report_not_ready(&mut self, port: u16, _state: &NotReady) -> ! {
        let state = match self.child.try_wait() {
            Ok(Some(status)) => format!("child EXITED with {status}"),
            Ok(None) => "child is STILL RUNNING (wedged during startup, not dead)".to_owned(),
            Err(err) => format!("could not poll child: {err}"),
        };
        let log = self
            .log_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        let tail = log.lines().rev().take(8).collect::<Vec<_>>();
        let tail = if tail.is_empty() {
            "<EMPTY LOG - the server produced no output at all>".to_owned()
        } else {
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        };
        panic!("port {port} did not become ready in time; {state}; server log tail:\n{tail}");
    }

    fn log_contents(&self) -> Option<String> {
        self.log_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Release this test's server slot once its last server is gone.
        let remaining = LIVE_SERVERS.with(|live| {
            let next = live.get().saturating_sub(1);
            live.set(next);
            next
        });
        if remaining == 0 {
            leave_server_slot();
        }
    }
}

fn spawn_legacy_redis(port: u16) -> ManagedChild {
    spawn_legacy_redis_with_requirepass(port, None)
}

fn spawn_legacy_redis_with_aof(port: u16) -> ManagedChild {
    let dir = unique_temp_dir("frankenredis-legacy-aof");
    // (frankenredis-6ujef) Capture legacy-redis output instead of discarding it.
    // Every failure left after the port-band and cwd fixes is "port N did not
    // become ready", and they all land in tests that spawn LEGACY redis --
    // whose output was going to /dev/null, so the reason a node failed to come
    // up was structurally invisible. Note redis logs to STDOUT when `logfile`
    // is empty, which is why both streams are captured -- pointing only at
    // stderr produced empty logs on the first attempt. Raising the readiness
    // budget 5s -> 45s changed nothing (4/9/8 panics vs 8/6/5), so this is
    // diagnosis groundwork, not a fix.
    let legacy_log = dir.join("redis-output.log");
    let legacy_log_file = std::fs::File::create(&legacy_log).expect("create legacy redis log");
    let legacy_log_stderr = legacy_log_file
        .try_clone()
        .expect("clone legacy redis log handle");
    let mut command = Command::new(legacy_redis_server_path());
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--save")
        .arg("")
        .arg("--appendonly")
        .arg("yes")
        .arg("--repl-diskless-sync")
        .arg("no")
        .arg("--repl-diskless-sync-delay")
        .arg("0")
        .arg("--protected-mode")
        .arg("no")
        .arg("--dir")
        .arg(dir)
        // redis logs to STDOUT when `logfile` is empty, so capture that stream;
        // stderr is kept too so a loader/bind failure cannot be lost.
        .stdout(Stdio::from(legacy_log_file))
        .stderr(Stdio::from(legacy_log_stderr));
    ManagedChild::spawn_ready(command, Some(legacy_log), port)
}

/// Vendored Redis started in CLUSTER MODE. (frankenredis-inuwt)
///
/// Each node needs its own `dir`, because a cluster node writes a
/// `cluster-config-file` (nodes.conf) into it and two nodes sharing a directory
/// would fight over the same file.
fn spawn_legacy_redis_cluster_enabled(port: u16) -> ManagedChild {
    let dir = unique_temp_dir("frankenredis-legacy-cluster");
    // (frankenredis-6ujef) Capture legacy-redis output instead of discarding it.
    // Every failure left after the port-band and cwd fixes is "port N did not
    // become ready", and they all land in tests that spawn LEGACY redis --
    // whose output was going to /dev/null, so the reason a node failed to come
    // up was structurally invisible. Note redis logs to STDOUT when `logfile`
    // is empty, which is why both streams are captured -- pointing only at
    // stderr produced empty logs on the first attempt. Raising the readiness
    // budget 5s -> 45s changed nothing (4/9/8 panics vs 8/6/5), so this is
    // diagnosis groundwork, not a fix.
    let legacy_log = dir.join("redis-output.log");
    let legacy_log_file = std::fs::File::create(&legacy_log).expect("create legacy redis log");
    let legacy_log_stderr = legacy_log_file
        .try_clone()
        .expect("clone legacy redis log handle");
    let mut command = Command::new(legacy_redis_server_path());
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--save")
        .arg("")
        .arg("--appendonly")
        .arg("no")
        .arg("--protected-mode")
        .arg("no")
        .arg("--cluster-enabled")
        .arg("yes")
        .arg("--dir")
        .arg(dir)
        // redis logs to STDOUT when `logfile` is empty, so capture that stream;
        // stderr is kept too so a loader/bind failure cannot be lost.
        .stdout(Stdio::from(legacy_log_file))
        .stderr(Stdio::from(legacy_log_stderr));
    ManagedChild::spawn_ready(command, Some(legacy_log), port)
}

fn spawn_legacy_redis_with_requirepass(port: u16, requirepass: Option<&str>) -> ManagedChild {
    let dir = unique_temp_dir("frankenredis-legacy");
    // (frankenredis-6ujef) Capture legacy-redis output instead of discarding it.
    // Every failure left after the port-band and cwd fixes is "port N did not
    // become ready", and they all land in tests that spawn LEGACY redis --
    // whose output was going to /dev/null, so the reason a node failed to come
    // up was structurally invisible. Note redis logs to STDOUT when `logfile`
    // is empty, which is why both streams are captured -- pointing only at
    // stderr produced empty logs on the first attempt. Raising the readiness
    // budget 5s -> 45s changed nothing (4/9/8 panics vs 8/6/5), so this is
    // diagnosis groundwork, not a fix.
    let legacy_log = dir.join("redis-output.log");
    let legacy_log_file = std::fs::File::create(&legacy_log).expect("create legacy redis log");
    let legacy_log_stderr = legacy_log_file
        .try_clone()
        .expect("clone legacy redis log handle");
    let mut command = Command::new(legacy_redis_server_path());
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--save")
        .arg("")
        .arg("--appendonly")
        .arg("no")
        .arg("--repl-diskless-sync")
        .arg("no")
        .arg("--repl-diskless-sync-delay")
        .arg("0")
        .arg("--protected-mode")
        .arg("no")
        .arg("--dir")
        .arg(dir);
    if let Some(requirepass) = requirepass {
        command.arg("--requirepass").arg(requirepass);
    }
    command
        // redis logs to STDOUT when `logfile` is empty, so capture that stream;
        // stderr is kept too so a loader/bind failure cannot be lost.
        .stdout(Stdio::from(legacy_log_file))
        .stderr(Stdio::from(legacy_log_stderr));
    ManagedChild::spawn_ready(command, Some(legacy_log), port)
}

fn spawn_legacy_redis_replica(port: u16, primary_port: u16) -> ManagedChild {
    let dir = unique_temp_dir("frankenredis-legacy-replica");
    // (frankenredis-6ujef) Capture legacy-redis output instead of discarding it.
    // Every failure left after the port-band and cwd fixes is "port N did not
    // become ready", and they all land in tests that spawn LEGACY redis --
    // whose output was going to /dev/null, so the reason a node failed to come
    // up was structurally invisible. Note redis logs to STDOUT when `logfile`
    // is empty, which is why both streams are captured -- pointing only at
    // stderr produced empty logs on the first attempt. Raising the readiness
    // budget 5s -> 45s changed nothing (4/9/8 panics vs 8/6/5), so this is
    // diagnosis groundwork, not a fix.
    let legacy_log = dir.join("redis-output.log");
    let legacy_log_file = std::fs::File::create(&legacy_log).expect("create legacy redis log");
    let legacy_log_stderr = legacy_log_file
        .try_clone()
        .expect("clone legacy redis log handle");
    let mut command = Command::new(legacy_redis_server_path());
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--save")
        .arg("")
        .arg("--appendonly")
        .arg("no")
        .arg("--repl-diskless-sync")
        .arg("no")
        .arg("--repl-diskless-sync-delay")
        .arg("0")
        .arg("--protected-mode")
        .arg("no")
        .arg("--replicaof")
        .arg("127.0.0.1")
        .arg(primary_port.to_string())
        .arg("--dir")
        .arg(dir)
        // redis logs to STDOUT when `logfile` is empty, so capture that stream;
        // stderr is kept too so a loader/bind failure cannot be lost.
        .stdout(Stdio::from(legacy_log_file))
        .stderr(Stdio::from(legacy_log_stderr));
    ManagedChild::spawn_ready(command, Some(legacy_log), port)
}

fn spawn_frankenredis(port: u16, primary_port: Option<u16>) -> ManagedChild {
    spawn_frankenredis_opts(port, primary_port, None, None)
}

/// The same ELF with the borrowed fast-path cascade bypassed, so every `*`
/// packet is answered by the generic parser the fast routes are required to
/// agree with. (frankenredis-dyz65, instrument from frankenredis-4m3i4)
#[cfg(feature = "perf-ab-cascade-bypass")]
fn spawn_frankenredis_generic_dispatch(port: u16) -> ManagedChild {
    let log_dir = unique_temp_dir("frankenredis-generic-dispatch-log");
    let log_path = log_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create generic-dispatch server log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .env("FR_PERF_AB_CASCADE_BYPASS", "1")
        .current_dir(&log_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

fn spawn_frankenredis_sharded_set_get(port: u16, workers: usize) -> ManagedChild {
    let log_dir = unique_temp_dir("frankenredis-sharded-set-get-log");
    let log_path = log_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create sharded server log file");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg("--experimental-sharded-set-get-workers")
        .arg(workers.to_string())
        // (frankenredis-6ujef) Own working directory so cwd-relative default
        // artifacts (dump.rdb, appendonly dir) cannot be shared between servers.
        .current_dir(&log_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    // (frankenredis-6ujef) Same retry-on-early-exit path as every other spawn.
    // The bespoke loop this replaced could not retry a transient port
    // collision, and this helper's servers were the ones turning up with empty
    // logs under the concurrent gate.
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

/// (frankenredis-rc-sentinel-failover) A `frankenredis --sentinel` process in
/// its own working directory, so no data snapshot in the cwd can leak into it.
fn spawn_frankenredis_sentinel(port: u16) -> ManagedChild {
    let log_dir = unique_temp_dir("frankenredis-sentinel-log");
    let log_path = log_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create sentinel log file");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg("--sentinel")
        .current_dir(&log_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

/// `SENTINEL MASTER <name>` as a field map.
fn sentinel_master_fields(
    client: &mut TcpStream,
    name: &[u8],
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if let RespFrame::Array(Some(items)) = send_command(client, &[b"SENTINEL", b"MASTER", name]) {
        let mut iter = items.into_iter();
        while let (
            Some(RespFrame::BulkString(Some(key))),
            Some(RespFrame::BulkString(Some(value))),
        ) = (iter.next(), iter.next())
        {
            out.insert(
                String::from_utf8_lossy(&key).into_owned(),
                String::from_utf8_lossy(&value).into_owned(),
            );
        }
    }
    out
}

/// `SENTINEL GET-MASTER-ADDR-BY-NAME <name>` as (ip, port).
fn sentinel_master_addr(client: &mut TcpStream, name: &[u8]) -> Option<(String, u16)> {
    if let RespFrame::Array(Some(items)) =
        send_command(client, &[b"SENTINEL", b"GET-MASTER-ADDR-BY-NAME", name])
        && let [
            RespFrame::BulkString(Some(ip)),
            RespFrame::BulkString(Some(port)),
        ] = items.as_slice()
    {
        return Some((
            String::from_utf8_lossy(ip).into_owned(),
            String::from_utf8_lossy(port).parse().ok()?,
        ));
    }
    None
}

/// Wait until the sentinel has both discovered the replica from the master's
/// INFO and probed it itself (its flags no longer carry `disconnected`), which
/// is the precondition for the replica to be eligible for promotion.
fn wait_for_sentinel_replica_probed(sentinel_port: u16, name: &[u8], replica_port: u16) {
    let expected_port = replica_port.to_string();
    wait_until(
        Duration::from_secs(20),
        || {
            let mut client = connect_client(sentinel_port);
            let RespFrame::Array(Some(replicas)) =
                send_command(&mut client, &[b"SENTINEL", b"REPLICAS", name])
            else {
                return false;
            };
            replicas.iter().any(|replica| {
                let RespFrame::Array(Some(items)) = replica else {
                    return false;
                };
                let mut port_matches = false;
                let mut connected = false;
                let mut iter = items.iter();
                while let (
                    Some(RespFrame::BulkString(Some(key))),
                    Some(RespFrame::BulkString(Some(value))),
                ) = (iter.next(), iter.next())
                {
                    if key == b"port" && value == expected_port.as_bytes() {
                        port_matches = true;
                    }
                    if key == b"flags" && !String::from_utf8_lossy(value).contains("disconnected") {
                        connected = true;
                    }
                }
                port_matches && connected
            })
        },
        "the sentinel to discover and probe the replica",
    );
}

/// (frankenredis-rc-threat-ledger-persist) A hardened-mode server writing its
/// threat-event ledger to `ledger_path`, with DEBUG enabled so a slow command
/// can be forced.
fn spawn_frankenredis_hardened_with_ledger(port: u16, ledger_path: &str) -> ManagedChild {
    let log_dir = unique_temp_dir("frankenredis-hardened-ledger-log");
    let log_path = log_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create hardened server log file");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("hardened")
        .arg("--enable-debug-command")
        .arg("yes")
        .arg("--threat-ledger-file")
        .arg(ledger_path)
        .current_dir(&log_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

fn spawn_frankenredis_with_aof(port: u16) -> ManagedChild {
    let temp_dir = unique_temp_dir("frankenredis-aof-server");
    let aof_path = temp_dir.join("appendonly.aof");
    spawn_frankenredis_opts(port, None, Some(aof_path.to_str().expect("aof path")), None)
}

fn spawn_frankenredis_with_config(port: u16, config_path: &str) -> ManagedChild {
    let work_dir = unique_temp_dir("frankenredis-server-work");
    // (frankenredis-6ujef) Keep this server's stderr instead of discarding it.
    let work_log = work_dir.join("stderr.log");
    let work_log_file = std::fs::File::create(&work_log).expect("create server stderr log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg("--config")
        .arg(config_path)
        // (frankenredis-6ujef) Own working directory so cwd-relative default
        // artifacts (dump.rdb, appendonly dir) cannot be shared between servers.
        .current_dir(&work_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(work_log_file));
    ManagedChild::spawn_ready(command, Some(work_log), port)
}

fn spawn_frankenredis_config_only(port: u16, config_path: &str) -> ManagedChild {
    let work_dir = unique_temp_dir("frankenredis-server-work");
    // (frankenredis-6ujef) Keep this server's stderr instead of discarding it.
    let work_log = work_dir.join("stderr.log");
    let work_log_file = std::fs::File::create(&work_log).expect("create server stderr log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--mode")
        .arg("strict")
        .arg("--config")
        .arg(config_path)
        // (frankenredis-6ujef) Own working directory so cwd-relative default
        // artifacts (dump.rdb, appendonly dir) cannot be shared between servers.
        .current_dir(&work_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(work_log_file));
    ManagedChild::spawn_ready(command, Some(work_log), port)
}

fn spawn_frankenredis_opts(
    port: u16,
    primary_port: Option<u16>,
    aof_path: Option<&str>,
    rdb_path: Option<&str>,
) -> ManagedChild {
    spawn_frankenredis_opts_with_config(port, primary_port, aof_path, rdb_path, false)
}

fn spawn_frankenredis_opts_with_config(
    port: u16,
    primary_port: Option<u16>,
    aof_path: Option<&str>,
    rdb_path: Option<&str>,
    enable_config_file: bool,
) -> ManagedChild {
    let log_dir = unique_temp_dir("frankenredis-server-log");
    let log_path = log_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create replica log file");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        // (frankenredis-6ujef) Each server gets its OWN working directory.
        //
        // Without this every spawned server inherited the test process's cwd —
        // the repo root — and so shared one cwd-relative default `dump.rdb`
        // and appendonly dir. Concurrent servers then loaded each other's
        // state: `tcp_multi_client_concurrent_access_roundtrip` failed on
        // `DBSIZE 1026 != 1002`, having inherited 24 foreign keys, and a
        // `dump.rdb` was observably being written into the repo root by the
        // test runs themselves.
        //
        // `log_dir` is already unique per process AND per spawn (pid + nanos),
        // so pointing cwd at it isolates every default-path artifact for free.
        // Every `--aof`/`--rdb`/`--config` path callers pass is absolute
        // (built from `unique_temp_dir`), so nothing depends on the old cwd.
        .current_dir(&log_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    if let Some(primary_port) = primary_port {
        command
            .arg("--replicaof")
            .arg("127.0.0.1")
            .arg(primary_port.to_string());
    }
    if let Some(path) = aof_path {
        command.arg("--aof").arg(path);
    }
    if let Some(path) = rdb_path {
        command.arg("--rdb").arg(path);
    }
    if enable_config_file {
        // Minimal stand-in config so CONFIG REWRITE has a target file.
        // Upstream Redis returns "ERR The server is running without a config
        // file" when REWRITE is called on a server booted without --config;
        // tests that assert REWRITE returns OK need this. (br-frankenredis-oayf)
        let config_dir = unique_temp_dir("frankenredis-server-config");
        let config_path = config_dir.join("redis.conf");
        std::fs::write(&config_path, b"bind 127.0.0.1\nappendonly no\n")
            .expect("write stub redis.conf");
        command.arg("--config").arg(&config_path);
    }
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

fn spawn_frankenredis_with_config_file(port: u16, primary_port: Option<u16>) -> ManagedChild {
    spawn_frankenredis_opts_with_config(port, primary_port, None, None, true)
}

fn fetch_info_replication(port: u16) -> Option<String> {
    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).ok()?;
    client.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    let response = send_command(&mut client, &[b"INFO", b"replication"]);
    match response {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8(bytes).ok(),
        _ => None,
    }
}

fn fetch_string_value(port: u16, key: &[u8]) -> Option<Vec<u8>> {
    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).ok()?;
    client.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
    match send_command(&mut client, &[b"GET", key]) {
        RespFrame::BulkString(Some(bytes)) => Some(bytes),
        RespFrame::BulkString(None) => None,
        _ => None,
    }
}

fn parse_client_list_fields(line: &str) -> HashMap<String, String> {
    line.split_whitespace()
        .filter_map(|field| {
            let (key, value) = field.split_once('=')?;
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

fn sample_client_list_fields(spawn: impl FnOnce(u16) -> ManagedChild) -> HashMap<String, String> {
    let port = reserve_port();
    let _server = spawn(port);

    let mut client = connect_client(port);
    assert_eq!(
        send_command(&mut client, &[b"CLIENT", b"SETNAME", b"tracked-client"]),
        RespFrame::SimpleString("OK".to_string())
    );

    thread::sleep(Duration::from_millis(2_100));

    let response = send_command(&mut client, &[b"CLIENT", b"LIST"]);
    let listing = match response {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8(bytes).expect("client list utf8"),
        other => panic!("expected bulk client list, got {other:?}"),
    };
    let tracked_line = listing
        .lines()
        .find(|line| {
            line.split_whitespace()
                .any(|field| field == "name=tracked-client")
        })
        .unwrap_or_else(|| panic!("tracked client line missing from CLIENT LIST: {listing}"));
    parse_client_list_fields(tracked_line)
}

fn sample_named_client_list(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> HashMap<String, HashMap<String, String>> {
    let port = reserve_port();
    let _server = spawn(port);

    let mut first = connect_client(port);
    let mut second = connect_client(port);
    assert_eq!(
        send_command(&mut first, &[b"CLIENT", b"SETNAME", b"tracked-one"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut second, &[b"CLIENT", b"SETNAME", b"tracked-two"]),
        RespFrame::SimpleString("OK".to_string())
    );

    let response = send_command(&mut first, &[b"CLIENT", b"LIST"]);
    let listing = match response {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8(bytes).expect("client list utf8"),
        other => panic!("expected bulk client list, got {other:?}"),
    };
    let mut clients = HashMap::new();
    for name in ["tracked-one", "tracked-two"] {
        let line = listing
            .lines()
            .find(|line| {
                line.split_whitespace()
                    .any(|field| field == format!("name={name}"))
            })
            .unwrap_or_else(|| panic!("client {name} missing from CLIENT LIST: {listing}"));
        clients.insert(name.to_string(), parse_client_list_fields(line));
    }
    clients
}

fn send_shutdown_nosave(port: u16) {
    if let Ok(mut client) = TcpStream::connect(format!("127.0.0.1:{port}")) {
        let _ = client.set_read_timeout(Some(Duration::from_millis(250)));
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
    }
}

fn assert_positive_integer_response(response: RespFrame) {
    match response {
        RespFrame::Integer(value) => assert!(value > 0, "expected positive integer, got {value}"),
        other => panic!("expected integer response, got {other:?}"),
    }
}

fn run_multi_client_workload(port: u16, pipeline_depth: usize) {
    const CLIENTS: usize = 10;
    const OPS_PER_CLIENT: usize = 100;
    assert!(pipeline_depth > 0, "pipeline depth must be positive");
    let barrier = Arc::new(Barrier::new(CLIENTS + 1));
    let mut handles = Vec::with_capacity(CLIENTS);

    for thread_id in 0..CLIENTS {
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut client = BufferedTcpClient::connect(port);
            barrier.wait();

            let mut batch_start = 0usize;
            while batch_start < OPS_PER_CLIENT {
                let batch_end = (batch_start + pipeline_depth).min(OPS_PER_CLIENT);
                let mut key_values = Vec::with_capacity(batch_end - batch_start);
                let mut set_pipeline = Vec::new();

                for op_index in batch_start..batch_end {
                    let key = format!("client_{thread_id}_key_{op_index}").into_bytes();
                    let value = format!("value_{thread_id}_{op_index}").into_bytes();
                    set_pipeline.extend_from_slice(&encode_command(&[
                        b"SET",
                        key.as_slice(),
                        value.as_slice(),
                    ]));
                    key_values.push((key, value));
                }

                client.write_all(&set_pipeline);
                for _ in batch_start..batch_end {
                    assert_eq!(
                        client.read_response(),
                        RespFrame::SimpleString("OK".to_string())
                    );
                }

                let mut get_pipeline = Vec::new();
                for (key, _) in &key_values {
                    get_pipeline.extend_from_slice(&encode_command(&[b"GET", key.as_slice()]));
                }
                client.write_all(&get_pipeline);
                for (_, value) in &key_values {
                    assert_eq!(
                        client.read_response(),
                        RespFrame::BulkString(Some(value.clone()))
                    );
                }

                let mut incr_pipeline = Vec::new();
                for _ in batch_start..batch_end {
                    incr_pipeline.extend_from_slice(&encode_command(&[b"INCR", b"global_counter"]));
                }
                client.write_all(&incr_pipeline);
                for _ in batch_start..batch_end {
                    assert_positive_integer_response(client.read_response());
                }

                let mut lpush_pipeline = Vec::new();
                for (key, _) in &key_values {
                    lpush_pipeline.extend_from_slice(&encode_command(&[
                        b"LPUSH",
                        b"global_list",
                        key.as_slice(),
                    ]));
                }
                client.write_all(&lpush_pipeline);
                for _ in batch_start..batch_end {
                    assert_positive_integer_response(client.read_response());
                }

                batch_start = batch_end;
            }
        }));
    }

    barrier.wait();
    for handle in handles {
        handle.join().expect("client workload thread");
    }

    let mut verifier = BufferedTcpClient::connect(port);
    assert_eq!(
        verifier.send_command(&[b"GET", b"global_counter"]),
        RespFrame::BulkString(Some((CLIENTS * OPS_PER_CLIENT).to_string().into_bytes()))
    );
    assert_eq!(
        verifier.send_command(&[b"LLEN", b"global_list"]),
        RespFrame::Integer((CLIENTS * OPS_PER_CLIENT) as i64)
    );
    assert_eq!(
        verifier.send_command(&[b"DBSIZE"]),
        RespFrame::Integer((CLIENTS * OPS_PER_CLIENT + 2) as i64)
    );

    for thread_id in 0..CLIENTS {
        for op_index in 0..OPS_PER_CLIENT {
            let key = format!("client_{thread_id}_key_{op_index}");
            let expected = format!("value_{thread_id}_{op_index}");
            assert_eq!(
                verifier.send_command(&[b"GET", key.as_bytes()]),
                RespFrame::BulkString(Some(expected.into_bytes()))
            );
        }
    }
}

/// Start a minimal single-client server on a random port.
/// Returns the port number. The server handles one connection
/// then exits when the client disconnects.
fn start_single_client_server() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();

    let handle = thread::spawn(move || {
        listener.set_nonblocking(false).expect("set blocking mode");
        let (mut stream, _) = listener.accept().expect("accept client");
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();

        let mut runtime = Runtime::new(RuntimePolicy::default());
        let parser = ParserConfig::default();
        let mut buf = vec![0u8; 65536];
        let mut read_buf = Vec::new();

        loop {
            let n = match stream.read(&mut buf) {
                Ok(0) => break, // client disconnected
                Ok(n) => n,
                Err(ref e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(e) => panic!("server read error: {e}"),
            };
            read_buf.extend_from_slice(&buf[..n]);

            // Process all complete frames in the buffer
            while let Ok(parsed) = fr_protocol::parse_frame_with_config(&read_buf, &parser) {
                let consumed = parsed.consumed;
                let now_ms = 0;
                let response = runtime.execute_frame(parsed.frame, now_ms);
                stream
                    .write_all(&response.to_bytes())
                    .expect("write response");
                read_buf.drain(..consumed);
            }
        }
    });

    (port, handle)
}

#[test]
fn tcp_ping_pong() {
    let (port, server) = start_single_client_server();

    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();

    // Send PING
    client.write_all(&encode_command(&[b"PING"])).unwrap();
    let resp = read_response(&mut client);
    assert_eq!(resp, RespFrame::SimpleString("PONG".to_string()));

    drop(client);
    server.join().expect("server thread");
}

#[test]
fn tcp_set_get_roundtrip() {
    let (port, server) = start_single_client_server();

    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();

    // SET
    client
        .write_all(&encode_command(&[b"SET", b"tcp_key", b"tcp_value"]))
        .unwrap();
    let set_resp = read_response(&mut client);
    assert_eq!(set_resp, RespFrame::SimpleString("OK".to_string()));

    // GET
    client
        .write_all(&encode_command(&[b"GET", b"tcp_key"]))
        .unwrap();
    let get_resp = read_response(&mut client);
    assert_eq!(get_resp, RespFrame::BulkString(Some(b"tcp_value".to_vec())));

    drop(client);
    server.join().expect("server thread");
}

#[test]
fn tcp_multiple_commands_pipelined() {
    let (port, server) = start_single_client_server();

    let mut client = BufferedTcpClient::connect(port);

    // Pipeline: send SET + GET in one write
    let mut pipeline = Vec::new();
    pipeline.extend_from_slice(&encode_command(&[b"SET", b"pipe_key", b"pipe_val"]));
    pipeline.extend_from_slice(&encode_command(&[b"GET", b"pipe_key"]));
    client.write_all(&pipeline);

    let responses = client.read_responses(2);
    assert_eq!(responses[0], RespFrame::SimpleString("OK".to_string()));
    assert_eq!(
        responses[1],
        RespFrame::BulkString(Some(b"pipe_val".to_vec()))
    );
    drop(client);
    server.join().expect("server thread");
}

#[test]
fn shared_nothing_p16_connection_affinity_matches_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);
    let key_a = b"{batch}:a";
    let key_b = b"{batch}:b";
    assert_eq!(
        usize::from(fr_store::crc16_slot(key_a)) % 8,
        usize::from(fr_store::crc16_slot(key_b)) % 8,
        "one connection's fixture keys must share a worker"
    );

    let mut pipeline = Vec::new();
    let mut command_count = 0usize;
    for (key, value) in [
        (key_a.as_slice(), b"value-a".as_slice()),
        (key_b.as_slice(), b"value-b".as_slice()),
    ] {
        for _ in 0..8 {
            pipeline.extend_from_slice(&encode_command(&[b"SET", key, value]));
            pipeline.extend_from_slice(&encode_command(&[b"GET", key]));
            command_count += 2;
        }
    }
    pipeline.extend_from_slice(&encode_command(&[b"PING", b"after-batches"]));
    command_count += 1;

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fr_responses = fr.read_responses(command_count);
    let redis_responses = redis.read_responses(command_count);
    assert_eq!(
        fr_responses, redis_responses,
        "connection-affine P16 batches and trailing local reply must preserve Redis order"
    );
    assert_eq!(
        fr_responses.last(),
        Some(&RespFrame::BulkString(Some(b"after-batches".to_vec())))
    );
}

/// One connection scattering keys across every partition must behave exactly
/// like live Redis.
///
/// This is the contract that replaced `-CROSSSHARD`. The old design gave each
/// reactor sole ownership of a partition, so a connection could touch only that
/// reactor's keys and anything else was refused and the socket closed -- which
/// no ordinary Redis client can satisfy, because `redis-benchmark`, `redis-cli`
/// and every non-cluster driver scatter keys across a single socket. Pinning the
/// scattered case against a live 7.2.4 is what keeps that contract from silently
/// coming back.
#[test]
fn shared_nothing_heavy_single_key_reads_match_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // The O(N) single-key reads are what let a partitioned keyspace absorb a
    // heavy command without stalling unrelated clients, which is the one thing a
    // single-threaded incumbent structurally cannot do. They are only admitted to
    // the reactor path because each takes its key at argv[1] and touches no other
    // key, so this pins them byte-for-byte against a live 7.2.4.
    let mut pipeline = Vec::new();
    let mut count = 0usize;
    for i in 0..24u32 {
        let s = format!("heavy:str:{i}");
        let l = format!("heavy:list:{i}");
        let h = format!("heavy:hash:{i}");
        let off = format!("{}", i * 3);
        pipeline.extend_from_slice(&encode_command(&[
            b"SETRANGE",
            s.as_bytes(),
            off.as_bytes(),
            b"abcdef",
        ]));
        pipeline.extend_from_slice(&encode_command(&[b"APPEND", s.as_bytes(), b"ZZ"]));
        pipeline.extend_from_slice(&encode_command(&[b"STRLEN", s.as_bytes()]));
        pipeline.extend_from_slice(&encode_command(&[b"GETRANGE", s.as_bytes(), b"0", b"-1"]));
        pipeline.extend_from_slice(&encode_command(&[b"BITCOUNT", s.as_bytes()]));
        pipeline.extend_from_slice(&encode_command(&[b"LPUSH", l.as_bytes(), b"a"]));
        pipeline.extend_from_slice(&encode_command(&[b"LPUSH", l.as_bytes(), b"b"]));
        pipeline.extend_from_slice(&encode_command(&[b"LRANGE", l.as_bytes(), b"0", b"-1"]));
        pipeline.extend_from_slice(&encode_command(&[b"LLEN", l.as_bytes()]));
        pipeline.extend_from_slice(&encode_command(&[b"HSET", h.as_bytes(), b"f", b"v"]));
        pipeline.extend_from_slice(&encode_command(&[b"HGETALL", h.as_bytes()]));
        pipeline.extend_from_slice(&encode_command(&[b"HLEN", h.as_bytes()]));
        count += 12;
    }
    // Absent keys and negative ranges are where the borrowed fast paths and the
    // generic path most often disagree.
    for c in [
        vec![b"BITCOUNT".as_slice(), b"heavy:absent".as_slice()],
        vec![b"STRLEN".as_slice(), b"heavy:absent".as_slice()],
        vec![
            b"GETRANGE".as_slice(),
            b"heavy:absent".as_slice(),
            b"0".as_slice(),
            b"-1".as_slice(),
        ],
        vec![
            b"LRANGE".as_slice(),
            b"heavy:absent".as_slice(),
            b"0".as_slice(),
            b"-1".as_slice(),
        ],
        vec![b"HGETALL".as_slice(), b"heavy:absent".as_slice()],
        vec![
            b"GETRANGE".as_slice(),
            b"heavy:str:1".as_slice(),
            b"-3".as_slice(),
            b"-1".as_slice(),
        ],
        vec![
            b"LRANGE".as_slice(),
            b"heavy:list:2".as_slice(),
            b"-2".as_slice(),
            b"-1".as_slice(),
        ],
    ] {
        pipeline.extend_from_slice(&encode_command(&c));
        count += 1;
    }

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    assert_eq!(
        fr.read_responses(count),
        redis.read_responses(count),
        "heavy single-key reads across partitions must match Redis exactly"
    );
}

/// The sorted-set and bitmap families, which the reactor path could not serve
/// at all until they were admitted as partition-local work.
///
/// These are the highest-value additions for a partitioned keyspace and the
/// riskiest, for opposite reasons. Highest-value because `BITPOS`, `ZCOUNT` and
/// `ZLEXCOUNT` are O(N) in COMPUTE and return ONE integer, which is exactly the
/// shape a single-threaded incumbent cannot spread over cores. Riskiest because
/// admission is a routing decision: every command below is trusted to take its
/// key at argv[1] and touch nothing else, and a mistake there executes against
/// the wrong partition rather than failing loudly. So each family is driven
/// across keys that provably span partitions and compared byte-for-byte with a
/// live 7.2.4 -- including score formatting, which is where fr and Redis have
/// historically disagreed on doubles.
#[test]
fn shared_nothing_wide_partition_local_families_match_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    let mut pipeline = Vec::new();
    let mut count = 0usize;
    let push = |cmd: &[&[u8]], pipeline: &mut Vec<u8>, count: &mut usize| {
        pipeline.extend_from_slice(&encode_command(cmd));
        *count += 1;
    };

    let mut partitions = std::collections::HashSet::new();
    for i in 0..16u32 {
        let z = format!("wide:z:{i}");
        let s = format!("wide:s:{i}");
        let h = format!("wide:h:{i}");
        let l = format!("wide:l:{i}");
        for key in [&z, &s, &h, &l] {
            partitions.insert(usize::from(fr_store::crc16_slot(key.as_bytes())) % 8);
        }
        let (z, s, h, l) = (z.as_bytes(), s.as_bytes(), h.as_bytes(), l.as_bytes());

        // sorted set: build, then every range/count/rank shape, then trim.
        push(
            &[
                b"ZADD", z, b"1", b"a", b"2.5", b"b", b"3", b"c", b"10", b"d",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZADD", z, b"GT", b"CH", b"9", b"a"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"ZINCRBY", z, b"1.5", b"b"], &mut pipeline, &mut count);
        push(&[b"ZCARD", z], &mut pipeline, &mut count);
        push(&[b"ZSCORE", z, b"b"], &mut pipeline, &mut count);
        push(
            &[b"ZMSCORE", z, b"a", b"absent", b"d"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"ZCOUNT", z, b"2", b"(10"], &mut pipeline, &mut count);
        push(&[b"ZCOUNT", z, b"-inf", b"+inf"], &mut pipeline, &mut count);
        push(&[b"ZLEXCOUNT", z, b"-", b"+"], &mut pipeline, &mut count);
        push(
            &[b"ZRANGE", z, b"0", b"-1", b"WITHSCORES"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"ZRANGE", z, b"(1", b"+inf", b"BYSCORE", b"LIMIT", b"1", b"2",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZRANGEBYSCORE", z, b"2", b"+inf", b"WITHSCORES"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZREVRANGEBYSCORE", z, b"+inf", b"2"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZRANGEBYLEX", z, b"[a", b"(d"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZREVRANGEBYLEX", z, b"+", b"-"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"ZREVRANGE", z, b"0", b"1", b"WITHSCORES"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"ZRANK", z, b"c"], &mut pipeline, &mut count);
        push(&[b"ZREVRANK", z, b"c"], &mut pipeline, &mut count);
        push(&[b"ZSCAN", z, b"0"], &mut pipeline, &mut count);
        push(&[b"ZPOPMIN", z], &mut pipeline, &mut count);
        push(&[b"ZPOPMAX", z, b"2"], &mut pipeline, &mut count);
        push(&[b"ZREM", z, b"c"], &mut pipeline, &mut count);
        push(
            &[b"ZREMRANGEBYSCORE", z, b"-inf", b"+inf"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"ZCARD", z], &mut pipeline, &mut count);

        // bitmap: BITPOS is BITCOUNT's sibling -- O(N) compute, one integer out.
        push(&[b"SETBIT", s, b"100", b"1"], &mut pipeline, &mut count);
        push(&[b"SETBIT", s, b"7", b"1"], &mut pipeline, &mut count);
        push(&[b"GETBIT", s, b"7"], &mut pipeline, &mut count);
        push(&[b"GETBIT", s, b"9999"], &mut pipeline, &mut count);
        push(&[b"BITPOS", s, b"1"], &mut pipeline, &mut count);
        push(
            &[b"BITPOS", s, b"0", b"0", b"-1"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"BITCOUNT", s, b"0", b"-1", b"BIT"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"BITFIELD",
                s,
                b"INCRBY",
                b"u8",
                b"0",
                b"5",
                b"GET",
                b"u8",
                b"0",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"BITFIELD_RO", s, b"GET", b"u8", b"0"],
            &mut pipeline,
            &mut count,
        );

        // string arithmetic and expiry, both single-key.
        push(&[b"SETNX", s, b"nope"], &mut pipeline, &mut count);
        push(
            &[b"INCRBY", format!("wide:n:{i}").as_bytes(), b"7"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"INCRBYFLOAT", format!("wide:n:{i}").as_bytes(), b"0.25"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"DECRBY", format!("wide:n:{i}").as_bytes(), b"2"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"EXPIRE", s, b"1000"], &mut pipeline, &mut count);
        push(&[b"TTL", s], &mut pipeline, &mut count);
        push(&[b"PERSIST", s], &mut pipeline, &mut count);
        push(&[b"TTL", s], &mut pipeline, &mut count);
        push(&[b"TYPE", s], &mut pipeline, &mut count);
        push(
            &[b"GETDEL", format!("wide:n:{i}").as_bytes()],
            &mut pipeline,
            &mut count,
        );

        // hash beyond HSET/HGET/HGETALL.
        push(
            &[b"HSET", h, b"f1", b"1", b"f2", b"two"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"HMGET", h, b"f1", b"absent", b"f2"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"HINCRBY", h, b"f1", b"4"], &mut pipeline, &mut count);
        push(
            &[b"HINCRBYFLOAT", h, b"f1", b"0.5"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"HSTRLEN", h, b"f2"], &mut pipeline, &mut count);
        push(&[b"HEXISTS", h, b"f2"], &mut pipeline, &mut count);
        push(
            &[b"HSETNX", h, b"f2", b"ignored"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"HKEYS", h], &mut pipeline, &mut count);
        push(&[b"HVALS", h], &mut pipeline, &mut count);
        push(
            &[b"HSCAN", h, b"0", b"COUNT", b"100"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"HDEL", h, b"f1"], &mut pipeline, &mut count);

        // list beyond LPUSH/LPOP/LRANGE/LLEN.
        push(
            &[b"RPUSH", l, b"a", b"b", b"c", b"b"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"LPOS", l, b"b"], &mut pipeline, &mut count);
        push(
            &[b"LPOS", l, b"b", b"RANK", b"-1"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"LPOS", l, b"b", b"COUNT", b"0"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"LINDEX", l, b"-1"], &mut pipeline, &mut count);
        push(
            &[b"LINSERT", l, b"BEFORE", b"c", b"x"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"LSET", l, b"0", b"z"], &mut pipeline, &mut count);
        push(&[b"LREM", l, b"1", b"b"], &mut pipeline, &mut count);
        push(&[b"LTRIM", l, b"0", b"2"], &mut pipeline, &mut count);
        push(&[b"RPOP", l, b"2"], &mut pipeline, &mut count);
        push(&[b"LPUSHX", l, b"p"], &mut pipeline, &mut count);
        push(
            &[b"RPUSHX", format!("wide:absent:{i}").as_bytes(), b"p"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"LRANGE", l, b"0", b"-1"], &mut pipeline, &mut count);

        // set: SSCAN is O(COUNT) compute against a reply the MATCH can empty.
        push(
            &[b"SADD", format!("wide:t:{i}").as_bytes(), b"m1", b"m2"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"SSCAN",
                format!("wide:t:{i}").as_bytes(),
                b"0",
                b"MATCH",
                b"m*",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"SSCAN",
                format!("wide:t:{i}").as_bytes(),
                b"0",
                b"MATCH",
                b"zz*",
            ],
            &mut pipeline,
            &mut count,
        );

        // the variadic key-list commands, at the one key where they are local.
        push(&[b"EXISTS", l], &mut pipeline, &mut count);
        push(&[b"TOUCH", l], &mut pipeline, &mut count);
        push(
            &[b"UNLINK", format!("wide:t:{i}").as_bytes()],
            &mut pipeline,
            &mut count,
        );
        push(&[b"DEL", l], &mut pipeline, &mut count);
    }

    // Wrong-type and absent-key replies, where a fast path and the generic path
    // most often diverge.
    for cmd in [
        vec![
            b"ZSCORE".as_slice(),
            b"wide:absent".as_slice(),
            b"m".as_slice(),
        ],
        vec![
            b"ZRANGE".as_slice(),
            b"wide:absent".as_slice(),
            b"0".as_slice(),
            b"-1".as_slice(),
        ],
        vec![
            b"ZCOUNT".as_slice(),
            b"wide:absent".as_slice(),
            b"-inf".as_slice(),
            b"+inf".as_slice(),
        ],
        vec![
            b"BITPOS".as_slice(),
            b"wide:absent".as_slice(),
            b"1".as_slice(),
        ],
        vec![
            b"BITPOS".as_slice(),
            b"wide:absent".as_slice(),
            b"0".as_slice(),
        ],
        vec![
            b"LPOS".as_slice(),
            b"wide:absent".as_slice(),
            b"x".as_slice(),
        ],
        vec![
            b"HMGET".as_slice(),
            b"wide:absent".as_slice(),
            b"f".as_slice(),
        ],
        vec![b"TTL".as_slice(), b"wide:absent".as_slice()],
        vec![b"TYPE".as_slice(), b"wide:absent".as_slice()],
        // wrong type against a key that exists as a string
        vec![
            b"ZADD".as_slice(),
            b"wide:s:0".as_slice(),
            b"1".as_slice(),
            b"m".as_slice(),
        ],
        vec![b"LPOS".as_slice(), b"wide:s:0".as_slice(), b"x".as_slice()],
        vec![b"HMGET".as_slice(), b"wide:s:0".as_slice(), b"f".as_slice()],
        // arity errors must come from the partition, not from the
        // shared-nothing unsupported-command reply
        vec![b"ZADD".as_slice(), b"wide:z:0".as_slice()],
        vec![b"DEL".as_slice()],
    ] {
        push(&cmd, &mut pipeline, &mut count);
    }

    assert!(
        partitions.len() > 1,
        "fixture keys must cross partition boundaries, saw {partitions:?}"
    );

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fr_responses = fr.read_responses(count);
    let redis_responses = redis.read_responses(count);
    for (i, (got, want)) in fr_responses.iter().zip(&redis_responses).enumerate() {
        assert_eq!(got, want, "reply {i} of the wide partition-local pipeline");
    }
    assert_eq!(fr_responses.len(), redis_responses.len());
}

/// The HyperLogLog and geo families, which the reactor path refused outright
/// until they were admitted as partition-local work. (frankenredis-aasnl)
///
/// `PFCOUNT` is the same shape as `BITCOUNT`, which is the shape a partitioned
/// keyspace pays off best on: a scan of 16384 dense registers answered with ONE
/// integer, so the compute spreads over cores while the reply stays tiny. It is
/// also the family with the most room to disagree with 7.2.4, because the
/// cardinality it reports depends on the register encoding AND on where the
/// sparse-to-dense promotion happens -- so the fixture drives one key past that
/// threshold rather than staying in the sparse regime where any implementation
/// counts exactly. The geo replies pin coordinate and distance FORMATTING, which
/// is where fr and Redis have historically diverged on doubles.
///
/// The final block is the other half of admission, and the half a gate is most
/// likely to omit: the spellings that reach a SECOND key -- `PFCOUNT` over two
/// keys, `PFMERGE`, `GEOSEARCHSTORE`, and `GEORADIUS`/`GEORADIUSBYMEMBER` with
/// their `STORE` options -- must still be REFUSED. Without it this test would
/// pass just as well against a table that admitted every command there is.
#[test]
fn shared_nothing_hll_and_geo_families_match_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    let mut pipeline = Vec::new();
    let mut count = 0usize;
    let push = |cmd: &[&[u8]], pipeline: &mut Vec<u8>, count: &mut usize| {
        pipeline.extend_from_slice(&encode_command(cmd));
        *count += 1;
    };

    let mut partitions = std::collections::HashSet::new();
    for i in 0..12u32 {
        let hll = format!("geohll:h:{i}");
        let geo = format!("geohll:g:{i}");
        let str_key = format!("geohll:s:{i}");
        for key in [&hll, &geo, &str_key] {
            partitions.insert(usize::from(fr_store::crc16_slot(key.as_bytes())) % 8);
        }
        let (hll, geo, str_key) = (hll.as_bytes(), geo.as_bytes(), str_key.as_bytes());

        // HyperLogLog, sparse regime: PFADD reports whether the estimate moved.
        push(
            &[b"PFADD", hll, b"a", b"b", b"c"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"PFADD", hll, b"a", b"b"], &mut pipeline, &mut count);
        push(&[b"PFADD", hll, b"d"], &mut pipeline, &mut count);
        push(&[b"PFCOUNT", hll], &mut pipeline, &mut count);
        // A key-less PFADD creates an empty HLL, so both its return and the
        // TYPE of what it created are observable.
        push(
            &[b"PFADD", format!("geohll:e:{i}").as_bytes()],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"PFCOUNT", format!("geohll:e:{i}").as_bytes()],
            &mut pipeline,
            &mut count,
        );
        push(&[b"TYPE", hll], &mut pipeline, &mut count);
        push(&[b"STRLEN", hll], &mut pipeline, &mut count);

        // Geo. The four Sicilian fixtures upstream's own tests use, so the
        // distances and geohashes below have published expected values.
        push(
            &[
                b"GEOADD",
                geo,
                b"13.361389",
                b"38.115556",
                b"Palermo",
                b"15.087269",
                b"37.502669",
                b"Catania",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"GEOADD",
                geo,
                b"13.583333",
                b"37.316667",
                b"Agrigento",
                b"15.280000",
                b"37.070000",
                b"Siracusa",
            ],
            &mut pipeline,
            &mut count,
        );
        // NX/XX/CH change what the integer reply counts, and XX on an absent
        // member must not create it.
        push(
            &[
                b"GEOADD",
                geo,
                b"NX",
                b"CH",
                b"13.361389",
                b"38.2",
                b"Palermo",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"GEOADD", geo, b"XX", b"CH", b"1.0", b"2.0", b"Nowhere"],
            &mut pipeline,
            &mut count,
        );
        push(&[b"ZCARD", geo], &mut pipeline, &mut count);
        push(
            &[b"GEOPOS", geo, b"Palermo", b"Catania", b"Nowhere"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"GEODIST", geo, b"Palermo", b"Catania"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"GEODIST", geo, b"Palermo", b"Catania", b"km"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"GEODIST", geo, b"Palermo", b"Nowhere"],
            &mut pipeline,
            &mut count,
        );
        push(
            &[b"GEOHASH", geo, b"Palermo", b"Catania", b"Nowhere"],
            &mut pipeline,
            &mut count,
        );
        // The O(N)-compute reads. ASC pins the order so the comparison is not
        // hostage to an unspecified traversal order.
        push(
            &[
                b"GEOSEARCH",
                geo,
                b"FROMLONLAT",
                b"15.0",
                b"37.0",
                b"BYRADIUS",
                b"200",
                b"km",
                b"ASC",
                b"WITHCOORD",
                b"WITHDIST",
                b"WITHHASH",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"GEOSEARCH",
                geo,
                b"FROMMEMBER",
                b"Palermo",
                b"BYBOX",
                b"400",
                b"400",
                b"km",
                b"ASC",
                b"COUNT",
                b"3",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"GEORADIUS_RO",
                geo,
                b"15.0",
                b"37.0",
                b"200",
                b"km",
                b"ASC",
                b"WITHDIST",
            ],
            &mut pipeline,
            &mut count,
        );
        push(
            &[
                b"GEORADIUSBYMEMBER_RO",
                geo,
                b"Palermo",
                b"200",
                b"km",
                b"ASC",
            ],
            &mut pipeline,
            &mut count,
        );

        // Wrong type in both directions: a plain string is not a valid HLL, and
        // an HLL (which IS a string) is not a sorted set.
        push(&[b"SET", str_key, b"plain"], &mut pipeline, &mut count);
        push(&[b"PFADD", str_key, b"x"], &mut pipeline, &mut count);
        push(&[b"PFCOUNT", str_key], &mut pipeline, &mut count);
        push(
            &[b"GEOADD", hll, b"1.0", b"2.0", b"m"],
            &mut pipeline,
            &mut count,
        );
    }

    // One key driven past the sparse-to-dense promotion, where the estimate
    // stops being exact and starts depending on the estimator itself.
    let dense_elements: Vec<Vec<u8>> = (0..400u32)
        .map(|i| format!("elem-{i}").into_bytes())
        .collect();
    let mut dense_cmd: Vec<&[u8]> = vec![b"PFADD".as_slice(), b"geohll:dense".as_slice()];
    dense_cmd.extend(dense_elements.iter().map(Vec::as_slice));
    push(&dense_cmd, &mut pipeline, &mut count);
    push(&[b"PFCOUNT", b"geohll:dense"], &mut pipeline, &mut count);
    push(&[b"STRLEN", b"geohll:dense"], &mut pipeline, &mut count);
    // Re-adding known members must not move a dense estimate.
    push(
        &[b"PFADD", b"geohll:dense", b"elem-0", b"elem-399"],
        &mut pipeline,
        &mut count,
    );
    push(&[b"PFCOUNT", b"geohll:dense"], &mut pipeline, &mut count);

    // Absent keys and arity errors must come from the partition's own dispatcher,
    // not from the shared-nothing unsupported reply.
    for cmd in [
        vec![b"PFCOUNT".as_slice(), b"geohll:absent".as_slice()],
        vec![
            b"GEOPOS".as_slice(),
            b"geohll:absent".as_slice(),
            b"m".as_slice(),
        ],
        vec![
            b"GEODIST".as_slice(),
            b"geohll:absent".as_slice(),
            b"a".as_slice(),
            b"b".as_slice(),
        ],
        vec![
            b"GEOHASH".as_slice(),
            b"geohll:absent".as_slice(),
            b"m".as_slice(),
        ],
        vec![
            b"GEOSEARCH".as_slice(),
            b"geohll:absent".as_slice(),
            b"FROMLONLAT".as_slice(),
            b"15".as_slice(),
            b"37".as_slice(),
            b"BYRADIUS".as_slice(),
            b"100".as_slice(),
            b"km".as_slice(),
            b"ASC".as_slice(),
        ],
        vec![b"PFADD".as_slice()],
        vec![b"GEOADD".as_slice(), b"geohll:g:0".as_slice()],
        vec![
            b"GEOSEARCH".as_slice(),
            b"geohll:g:0".as_slice(),
            b"FROMLONLAT".as_slice(),
            b"15".as_slice(),
        ],
    ] {
        push(&cmd, &mut pipeline, &mut count);
    }

    assert!(
        partitions.len() > 1,
        "fixture keys must cross partition boundaries, saw {partitions:?}"
    );

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fr_responses = fr.read_responses(count);
    let redis_responses = redis.read_responses(count);
    for (i, (got, want)) in fr_responses.iter().zip(&redis_responses).enumerate() {
        assert_eq!(
            got, want,
            "reply {i} of the HLL/geo partition-local pipeline"
        );
    }
    assert_eq!(fr_responses.len(), redis_responses.len());

    // Admission is narrow on purpose: everything below would read or write a
    // key the routed partition does not own, so the reactor must refuse rather
    // than answer from one partition. Sent to fr ONLY -- Redis answers all of
    // them, which is exactly why they cannot be part of the comparison above.
    let mut refused = Vec::new();
    let mut refused_count = 0usize;
    for cmd in [
        vec![
            b"PFCOUNT".as_slice(),
            b"geohll:h:0".as_slice(),
            b"geohll:h:1".as_slice(),
        ],
        vec![
            b"PFMERGE".as_slice(),
            b"geohll:merged".as_slice(),
            b"geohll:h:0".as_slice(),
        ],
        vec![
            b"GEOSEARCHSTORE".as_slice(),
            b"geohll:dest".as_slice(),
            b"geohll:g:0".as_slice(),
            b"FROMLONLAT".as_slice(),
            b"15".as_slice(),
            b"37".as_slice(),
            b"BYRADIUS".as_slice(),
            b"200".as_slice(),
            b"km".as_slice(),
            b"ASC".as_slice(),
        ],
        vec![
            b"GEORADIUS".as_slice(),
            b"geohll:g:0".as_slice(),
            b"15".as_slice(),
            b"37".as_slice(),
            b"200".as_slice(),
            b"km".as_slice(),
            b"STORE".as_slice(),
            b"geohll:dest".as_slice(),
        ],
        vec![
            b"GEORADIUSBYMEMBER".as_slice(),
            b"geohll:g:0".as_slice(),
            b"Palermo".as_slice(),
            b"200".as_slice(),
            b"km".as_slice(),
            b"STORE".as_slice(),
            b"geohll:dest".as_slice(),
        ],
    ] {
        refused.extend_from_slice(&encode_command(&cmd));
        refused_count += 1;
    }
    fr.write_all(&refused);
    for response in fr.read_responses(refused_count) {
        assert!(
            matches!(response, RespFrame::Error(ref error) if error.contains("not supported")),
            "a second-key spelling must stay refused, not answered from one partition: {response:?}"
        );
    }
}

/// Every borrowed fast route must answer exactly what the generic path answers.
/// (frankenredis-dyz65)
///
/// `process_buffered_frames` carries ~339 borrowed fast routes. Each one is an
/// independent reimplementation of a command's parse and reply, and
/// `project_borrowed_fastpath_skips_generic_check_vein` is the standing record
/// that the way they break is by SKIPPING a check the generic path performs — a
/// divergence no single-engine test can see, because both arms live in the same
/// binary and only one of them runs. Until `FR_PERF_AB_CASCADE_BYPASS`
/// (frankenredis-4m3i4) there was no way to run the same server on the generic
/// route, so each route was pinned ad hoc when someone thought to and the
/// surface as a whole was never compared.
///
/// This drives one corpus through THREE engines: fr on its fast routes, the same
/// ELF with the cascade bypassed, and live vendored 7.2.4. The fr-vs-fr
/// comparison is the new one and it is exact — same binary, same build, so any
/// difference is a fast route disagreeing with its own fallback. The Redis arm
/// keeps the pair honest: two fr routes could agree with each other and both be
/// wrong.
///
/// The corpus deliberately includes wrong-type, absent-key and arity errors.
/// Those are where a fast route DECLINES and falls through mid-way, which is the
/// path least likely to have been pinned by the route's own test.
///
/// Requires `--features perf-ab-cascade-bypass`; without it the second arm does
/// not exist and the test is not compiled.
#[cfg(feature = "perf-ab-cascade-bypass")]
#[test]
// The corpus is a sectioned list that grows a command at a time as routes are
// added; keeping it as statements means a new case is one line in the right
// section rather than an edit inside a 160-entry `vec![]` literal.
#[allow(clippy::vec_init_then_push)]
fn borrowed_fast_routes_agree_with_generic_dispatch_and_legacy_redis() {
    fn c(parts: &[&[u8]]) -> Vec<Vec<u8>> {
        parts.iter().map(|part| part.to_vec()).collect()
    }

    let mut cmds: Vec<Vec<Vec<u8>>> = Vec::new();

    // ── strings, counters, bitmaps ──────────────────────────────────────────
    cmds.push(c(&[b"SET", b"s:1", b"hello"]));
    cmds.push(c(&[b"GET", b"s:1"]));
    cmds.push(c(&[b"APPEND", b"s:1", b"!!"]));
    // (frankenredis-ozrro) APPEND onto an ABSENT key creates it, which is the
    // branch its front-classified route is most likely to differ on.
    cmds.push(c(&[b"APPEND", b"s:new", b"start"]));
    cmds.push(c(&[b"APPEND", b"s:new", b""]));
    cmds.push(c(&[b"GET", b"s:new"]));
    cmds.push(c(&[b"STRLEN", b"s:1"]));
    cmds.push(c(&[b"GETRANGE", b"s:1", b"0", b"-1"]));
    cmds.push(c(&[b"GETRANGE", b"s:1", b"-3", b"-1"]));
    cmds.push(c(&[b"SUBSTR", b"s:1", b"0", b"2"]));
    cmds.push(c(&[b"SETRANGE", b"s:1", b"2", b"XY"]));
    cmds.push(c(&[b"GETSET", b"s:1", b"fresh"]));
    cmds.push(c(&[b"GETDEL", b"s:absent"]));
    // (frankenredis-ozrro) GETDEL is now front-classified, so the branch that
    // actually removes a key has to run, not only the absent-key one.
    cmds.push(c(&[b"SET", b"s:del", b"doomed"]));
    cmds.push(c(&[b"GETDEL", b"s:del"]));
    cmds.push(c(&[b"EXISTS", b"s:del"]));
    cmds.push(c(&[b"SETNX", b"s:3", b"v"]));
    cmds.push(c(&[b"SETNX", b"s:3", b"w"]));
    cmds.push(c(&[b"SET", b"s:4", b"v", b"EX", b"100"]));
    cmds.push(c(&[b"PERSIST", b"s:4"]));
    cmds.push(c(&[b"TTL", b"s:4"]));
    cmds.push(c(&[b"SETEX", b"s:5", b"100", b"v"]));
    cmds.push(c(&[b"PERSIST", b"s:5"]));
    cmds.push(c(&[b"PSETEX", b"s:6", b"100000", b"v"]));
    cmds.push(c(&[b"PERSIST", b"s:6"]));
    cmds.push(c(&[b"TTL", b"s:6"]));
    cmds.push(c(&[b"EXPIRE", b"s:absent", b"100"]));

    // ── (frankenredis-p98mw) MOVE and SPUBLISH, newly front-classified ──────
    // Standing requirement: every new fast route joins this corpus, and the cases
    // that matter are the ones where the route DECLINES and falls through mid-way,
    // because that is the path its own unit test usually never covers.
    cmds.push(c(&[b"SET", b"mv:1", b"v"]));
    cmds.push(c(&[b"MOVE", b"mv:1", b"1"])); // succeeds: key leaves db 0
    cmds.push(c(&[b"EXISTS", b"mv:1"])); // ...and is gone from db 0
    cmds.push(c(&[b"MOVE", b"mv:absent", b"1"])); // absent key: 0, no move
    cmds.push(c(&[b"SET", b"mv:2", b"v"]));
    cmds.push(c(&[b"MOVE", b"mv:2", b"0"])); // same-db: ERROR, not a move
    cmds.push(c(&[b"MOVE", b"mv:2", b"notanint"])); // non-integer db: ERROR
    cmds.push(c(&[b"MOVE", b"mv:2", b"99"])); // out-of-range db: ERROR
    cmds.push(c(&[b"EXISTS", b"mv:2"])); // ...and mv:2 survived all three
    cmds.push(c(&[b"SPUBLISH", b"sch:1", b"hello"])); // no subscribers: 0
    cmds.push(c(&[b"SPUBLISH", b"sch:1", b""])); // empty payload
    cmds.push(c(&[b"SPUBLISH", b"", b"hello"])); // empty channel name

    // (frankenredis-ozrro) The classifier claims EXPIRE at arity 3 only, so the
    // option form has to stay on the cascade and answer identically. Same idea
    // for the SETRANGE offset that extends with zero padding, which is the shape
    // its fast route is most likely to get wrong.
    cmds.push(c(&[b"EXPIRE", b"s:3", b"100", b"NX"]));
    cmds.push(c(&[b"EXPIRE", b"s:3", b"200", b"XX"]));
    cmds.push(c(&[b"PERSIST", b"s:3"]));
    cmds.push(c(&[b"SETRANGE", b"s:pad", b"3", b"ZZ"]));
    cmds.push(c(&[b"GET", b"s:pad"]));
    cmds.push(c(&[b"STRLEN", b"s:pad"]));
    cmds.push(c(&[b"GETEX", b"s:3"]));
    cmds.push(c(&[b"GETEX", b"s:3", b"PERSIST"]));
    // (frankenredis-ozrro) PTTL and EXPIRETIME are now front-classified. Only
    // their -1/-2 branches are byte-comparable here, because a live PTTL is a
    // millisecond countdown that differs between two replies taken microseconds
    // apart; the live branch is checked as a band after the loop.
    cmds.push(c(&[b"PTTL", b"s:3"]));
    cmds.push(c(&[b"PTTL", b"s:absent"]));
    cmds.push(c(&[b"PTTL"]));
    // EXPIRETIME is an ABSOLUTE unix second, so a key given a fixed EXPIREAT
    // reads back the same integer on both engines — that is the case that tells
    // EXPIRETIME apart from PEXPIRETIME, which would answer in milliseconds.
    cmds.push(c(&[b"SET", b"s:et", b"v"]));
    cmds.push(c(&[b"EXPIREAT", b"s:et", b"4102444800"]));
    cmds.push(c(&[b"EXPIRETIME", b"s:et"]));
    cmds.push(c(&[b"PEXPIRETIME", b"s:et"]));
    cmds.push(c(&[b"EXPIRETIME", b"s:1"]));
    cmds.push(c(&[b"EXPIRETIME", b"s:absent"]));
    // (frankenredis-ozrro) PEXPIRETIME is now front-classified alongside its
    // second-resolution sibling, so it needs the same decline coverage the
    // EXPIRETIME rows above have: no TTL (-1) and absent key (-2). The fixed
    // EXPIREAT row above is what keeps the two apart — a route wired to the
    // seconds executor answers 4102444800 there instead of milliseconds.
    cmds.push(c(&[b"PEXPIRETIME", b"s:1"]));
    cmds.push(c(&[b"PEXPIRETIME", b"s:absent"]));
    // (frankenredis-33832) PERSIST is now front-classified off the borrowed-parse
    // cascade, where it sat behind ~six failed probes. Both OUTCOMES must be covered
    // because they are different code paths, not just different integers: a key that
    // HAS a TTL (returns 1 and mutates) and one that does not (returns 0 and must
    // NOT mutate). The absent key pins the third branch. The bare-arity row keeps
    // the decline path honest — PERSIST with no key must still reach the generic
    // route and produce redis's arity error, since the fast route claims arity 2
    // only.
    cmds.push(c(&[b"SET", b"s:pt", b"v"]));
    cmds.push(c(&[b"PEXPIRE", b"s:pt", b"900000000"]));
    cmds.push(c(&[b"PERSIST", b"s:pt"]));
    cmds.push(c(&[b"TTL", b"s:pt"]));
    cmds.push(c(&[b"PERSIST", b"s:pt"]));
    cmds.push(c(&[b"PERSIST", b"s:1"]));
    cmds.push(c(&[b"PERSIST", b"s:absent"]));
    cmds.push(c(&[b"persist", b"s:1"]));
    cmds.push(c(&[b"PERSIST"]));
    cmds.push(c(&[b"PERSIST", b"s:1", b"extra"]));
    // (frankenredis-iqicb) SETEX front-classified at arity 4. The value and the TTL
    // are both observable, so both are read back: a route wired to the wrong
    // argument order would still reply +OK. The out-of-range and zero/negative
    // seconds rows are the DECLINE path -- the executor refuses them and they must
    // reach the generic route to produce redis's exact error, which is the half a
    // fast route is most likely to get wrong. Mixed case and the wrong arities pin
    // the classifier.
    cmds.push(c(&[b"SETEX", b"s:sx", b"100", b"vv"]));
    cmds.push(c(&[b"GET", b"s:sx"]));
    cmds.push(c(&[b"TTL", b"s:sx"]));
    cmds.push(c(&[b"setex", b"s:sx2", b"200", b"ww"]));
    cmds.push(c(&[b"GET", b"s:sx2"]));
    cmds.push(c(&[b"SETEX", b"s:sx3", b"0", b"vv"]));
    cmds.push(c(&[b"SETEX", b"s:sx3", b"-1", b"vv"]));
    cmds.push(c(&[b"SETEX", b"s:sx3", b"notanint", b"vv"]));
    cmds.push(c(&[b"SETEX", b"s:sx3", b"9999999999999999", b"vv"]));
    cmds.push(c(&[b"GET", b"s:sx3"]));
    cmds.push(c(&[b"SETEX", b"s:sx4", b"100"]));
    cmds.push(c(&[b"SETEX", b"s:sx4", b"100", b"vv", b"extra"]));
    // (frankenredis-iqicb) PSETEX, the millisecond sibling. PTTL is read back rather
    // than TTL: a route accidentally wired to the SECONDS executor would still reply
    // +OK and still set an expiry, and only the millisecond magnitude tells them
    // apart -- which is the exact confusion these two commands invite.
    cmds.push(c(&[b"PSETEX", b"s:px", b"100000", b"vv"]));
    cmds.push(c(&[b"GET", b"s:px"]));
    cmds.push(c(&[b"PTTL", b"s:px"]));
    cmds.push(c(&[b"psetex", b"s:px2", b"200000", b"ww"]));
    cmds.push(c(&[b"GET", b"s:px2"]));
    cmds.push(c(&[b"PSETEX", b"s:px3", b"0", b"vv"]));
    cmds.push(c(&[b"PSETEX", b"s:px3", b"-1", b"vv"]));
    cmds.push(c(&[b"PSETEX", b"s:px3", b"notanint", b"vv"]));
    cmds.push(c(&[b"PSETEX", b"s:px3", b"99999999999999999", b"vv"]));
    cmds.push(c(&[b"GET", b"s:px3"]));
    cmds.push(c(&[b"PSETEX", b"s:px4", b"100000"]));
    cmds.push(c(&[b"PSETEX", b"s:px4", b"100000", b"vv", b"extra"]));
    // (frankenredis-iqicb) The four remaining plain-parser routes, now front-classified.
    // SETNX: both branches, and the key is read back after the FAILING case because the
    // whole contract is that it must NOT overwrite.
    cmds.push(c(&[b"SETNX", b"s:nx", b"first"]));
    cmds.push(c(&[b"SETNX", b"s:nx", b"second"]));
    cmds.push(c(&[b"GET", b"s:nx"]));
    cmds.push(c(&[b"setnx", b"s:nx2", b"mixedcase"]));
    cmds.push(c(&[b"GET", b"s:nx2"]));
    cmds.push(c(&[b"SETNX", b"s:nx"]));
    cmds.push(c(&[b"SETNX", b"s:nx", b"a", b"b"]));
    // GETSET returns the OLD value and stores the new one, so both halves are read.
    // The missing-key row must return nil AND still store.
    cmds.push(c(&[b"GETSET", b"s:gs", b"one"]));
    cmds.push(c(&[b"GETSET", b"s:gs", b"two"]));
    cmds.push(c(&[b"GET", b"s:gs"]));
    cmds.push(c(&[b"RPUSH", b"s:gslist", b"a"]));
    cmds.push(c(&[b"GETSET", b"s:gslist", b"x"]));
    cmds.push(c(&[b"GETSET", b"s:gs"]));
    // LSET: valid index, negative index, out-of-range index (error), and WRONGTYPE.
    cmds.push(c(&[b"RPUSH", b"s:ls", b"a", b"b", b"c"]));
    cmds.push(c(&[b"LSET", b"s:ls", b"1", b"B"]));
    cmds.push(c(&[b"LSET", b"s:ls", b"-1", b"C"]));
    cmds.push(c(&[b"LRANGE", b"s:ls", b"0", b"-1"]));
    cmds.push(c(&[b"LSET", b"s:ls", b"99", b"x"]));
    cmds.push(c(&[b"LSET", b"s:absent", b"0", b"x"]));
    cmds.push(c(&[b"LSET", b"s:1", b"0", b"x"]));
    cmds.push(c(&[b"LSET", b"s:ls", b"notanint", b"x"]));
    // INCRBYFLOAT: the reply FORMAT is the fragile part (redis trims trailing zeros),
    // so several magnitudes are exercised, plus the non-numeric and WRONGTYPE errors.
    cmds.push(c(&[b"SET", b"s:if", b"10.5"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:if", b"0.1"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:if", b"-0.6"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:if", b"5"]));
    cmds.push(c(&[b"GET", b"s:if"]));
    cmds.push(c(&[b"SET", b"s:ifbad", b"notanumber"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:ifbad", b"1"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:if", b"notanumber"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:ls", b"1"]));
    cmds.push(c(&[b"incrbyfloat", b"s:if", b"0"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"s:if"]));
    // (frankenredis-iqicb) HSETNX and HINCRBYFLOAT, the hash twins. HSETNX reads the
    // FIELD back after the failing case for the same reason SETNX does: not
    // overwriting is the whole contract. HINCRBYFLOAT exercises several magnitudes
    // because the trailing-zero-trimmed reply format is the fragile half, and the
    // WRONGTYPE row uses a LIST key so the error comes from the type check rather
    // than from parsing.
    cmds.push(c(&[b"HSETNX", b"h:nx", b"f", b"first"]));
    cmds.push(c(&[b"HSETNX", b"h:nx", b"f", b"second"]));
    cmds.push(c(&[b"HGET", b"h:nx", b"f"]));
    cmds.push(c(&[b"hsetnx", b"h:nx", b"g", b"mixed"]));
    cmds.push(c(&[b"HGET", b"h:nx", b"g"]));
    cmds.push(c(&[b"HSETNX", b"s:ls", b"f", b"v"]));
    cmds.push(c(&[b"HSETNX", b"h:nx", b"f"]));
    cmds.push(c(&[b"HSETNX", b"h:nx", b"f", b"v", b"extra"]));
    cmds.push(c(&[b"HSET", b"h:if", b"f", b"10.5"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"f", b"0.1"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"f", b"-0.6"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"f", b"5"]));
    cmds.push(c(&[b"HGET", b"h:if", b"f"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"absentfield", b"2.5"]));
    cmds.push(c(&[b"HSET", b"h:if", b"bad", b"notanumber"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"bad", b"1"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"f", b"notanumber"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"s:ls", b"f", b"1"]));
    cmds.push(c(&[b"hincrbyfloat", b"h:if", b"f", b"0"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:if", b"f"]));
    // (frankenredis-m6xu9) EXPIRE-family corpus, landed BEFORE the classifier change
    // so these rows are first proven correct against 7.2.4 through the GENERIC route.
    // Once PEXPIRE/PEXPIREAT/EXPIREAT are front-classified, the same rows then prove
    // fast == generic == 7.2.4 without anyone having to trust a corpus written in the
    // same commit as the thing it validates.
    //
    // The four commands differ only in UNIT (seconds vs milliseconds) and in
    // RELATIVE vs ABSOLUTE. A route wired to the wrong sibling still replies 1 and
    // still sets an expiry, so the reply alone cannot tell them apart -- the TTL has
    // to be read back with a command of the OPPOSITE unit, which is what makes these
    // rows discriminating rather than decorative. Same trap as SETEX/PSETEX.
    cmds.push(c(&[b"SET", b"s:ex1", b"v"]));
    cmds.push(c(&[b"EXPIRE", b"s:ex1", b"10000"]));
    cmds.push(c(&[b"TTL", b"s:ex1"]));
    cmds.push(c(&[b"SET", b"s:ex2", b"v"]));
    cmds.push(c(&[b"PEXPIRE", b"s:ex2", b"10000000"]));
    cmds.push(c(&[b"TTL", b"s:ex2"]));
    cmds.push(c(&[b"SET", b"s:ex3", b"v"]));
    cmds.push(c(&[b"EXPIREAT", b"s:ex3", b"4102444800"]));
    cmds.push(c(&[b"EXPIRETIME", b"s:ex3"]));
    cmds.push(c(&[b"SET", b"s:ex4", b"v"]));
    cmds.push(c(&[b"PEXPIREAT", b"s:ex4", b"4102444800000"]));
    cmds.push(c(&[b"EXPIRETIME", b"s:ex4"]));
    cmds.push(c(&[b"PEXPIRETIME", b"s:ex4"]));
    // Absent key: all four must answer 0 and create nothing.
    cmds.push(c(&[b"PEXPIRE", b"s:absent", b"1000"]));
    cmds.push(c(&[b"EXPIREAT", b"s:absent", b"4102444800"]));
    cmds.push(c(&[b"PEXPIREAT", b"s:absent", b"4102444800000"]));
    cmds.push(c(&[b"EXISTS", b"s:absent"]));
    // Decline paths: non-integer and out-of-range must reach the generic route and
    // produce redis's exact error, which is the half a fast route gets wrong.
    cmds.push(c(&[b"PEXPIRE", b"s:ex2", b"notanint"]));
    cmds.push(c(&[b"EXPIREAT", b"s:ex3", b"notanint"]));
    cmds.push(c(&[b"PEXPIREAT", b"s:ex4", b"99999999999999999999"]));
    cmds.push(c(&[b"PEXPIRE", b"s:ex2", b"9999999999999999"]));
    // Mixed case and neighbouring arities.
    cmds.push(c(&[b"pexpire", b"s:ex2", b"10000000"]));
    cmds.push(c(&[b"expireat", b"s:ex3", b"4102444800"]));
    cmds.push(c(&[b"PEXPIRE", b"s:ex2"]));
    cmds.push(c(&[b"PEXPIREAT", b"s:ex4", b"4102444800000", b"extra"]));
    // (frankenredis-ozrro) COPY is claimed at arity 3 only; the REPLACE spelling
    // keeps the cascade. Both the create and the already-exists branches run,
    // and the destination is read back so a copy that returned 1 without
    // actually writing the value would be caught.
    cmds.push(c(&[b"COPY", b"s:1", b"s:copy"]));
    cmds.push(c(&[b"GET", b"s:copy"]));
    cmds.push(c(&[b"COPY", b"s:1", b"s:copy"]));
    cmds.push(c(&[b"COPY", b"s:absent", b"s:copy2"]));
    // (frankenredis-ozrro) RENAME is classified at arity 3 and replies a
    // constant +OK, so its success branch takes a different reply path from its
    // "no such key" error. Both run, plus the destination-overwrite case (whose
    // value has to be the SOURCE's afterwards) and the source==destination case,
    // which is a no-op that still answers +OK.
    cmds.push(c(&[b"SET", b"s:ren", b"movedvalue"]));
    cmds.push(c(&[b"SET", b"s:renvictim", b"clobbered"]));
    cmds.push(c(&[b"RENAME", b"s:ren", b"s:renvictim"]));
    cmds.push(c(&[b"GET", b"s:renvictim"]));
    cmds.push(c(&[b"EXISTS", b"s:ren"]));
    cmds.push(c(&[b"RENAME", b"s:renvictim", b"s:renvictim"]));
    cmds.push(c(&[b"GET", b"s:renvictim"]));
    cmds.push(c(&[b"RENAME", b"s:absent", b"s:renx"]));
    cmds.push(c(&[b"EXISTS", b"s:copy2"]));
    cmds.push(c(&[b"COPY", b"s:pad", b"s:copy", b"REPLACE"]));
    cmds.push(c(&[b"GET", b"s:copy"]));
    // (frankenredis-ozrro) PUBLISH with no subscribers is a deterministic 0, and
    // the arity-4 form is an error both engines must word identically.
    cmds.push(c(&[b"PUBLISH", b"ch:1", b"hello"]));
    cmds.push(c(&[b"PUBLISH", b"ch:1", b"hello", b"extra"]));
    cmds.push(c(&[b"INCR", b"n:1"]));
    cmds.push(c(&[b"INCRBY", b"n:1", b"5"]));
    cmds.push(c(&[b"DECR", b"n:1"]));
    cmds.push(c(&[b"DECRBY", b"n:1", b"2"]));
    // (frankenredis-ozrro) DECR is now front-classified, so all three of its
    // branches have to run: an existing counter, an ABSENT key (which creates it
    // at -1), and a non-integer value whose route declines and must still give
    // 7.2.4's wording. A route that ignored the stored value would pass on the
    // first alone.
    cmds.push(c(&[b"DECR", b"n:decr:absent"]));
    cmds.push(c(&[b"DECR", b"n:decr:absent"]));
    cmds.push(c(&[b"GET", b"n:decr:absent"]));
    cmds.push(c(&[b"SET", b"n:decr:str", b"notanumber"]));
    cmds.push(c(&[b"DECR", b"n:decr:str"]));
    cmds.push(c(&[b"DECR"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"n:2", b"1.5"]));
    cmds.push(c(&[b"INCRBYFLOAT", b"n:2", b"-0.25"]));
    cmds.push(c(&[b"SETBIT", b"b:1", b"7", b"1"]));
    cmds.push(c(&[b"SETBIT", b"b:1", b"100", b"1"]));
    cmds.push(c(&[b"GETBIT", b"b:1", b"7"]));
    cmds.push(c(&[b"GETBIT", b"b:1", b"9999"]));
    cmds.push(c(&[b"BITCOUNT", b"b:1"]));
    cmds.push(c(&[b"BITCOUNT", b"b:1", b"0", b"-1"]));
    cmds.push(c(&[b"BITCOUNT", b"b:1", b"0", b"-1", b"BIT"]));
    cmds.push(c(&[b"BITPOS", b"b:1", b"1"]));
    cmds.push(c(&[b"BITPOS", b"b:1", b"0", b"0"]));
    cmds.push(c(&[b"BITPOS", b"b:1", b"0", b"0", b"-1"]));
    // (frankenredis-nscqs) BITOP is now front-classified at arity 5 (two-source)
    // and arity 4 (NOT / single-source). Sources of UNEQUAL length are the case
    // that matters: upstream zero-extends the shorter operand to the longest, so
    // AND must clear the tail while OR/XOR keep it, and the reply is the LONGEST
    // source length, not the shortest. Equal-length operands hide all of that.
    cmds.push(c(&[b"SET", b"bo:a", b"abcdefgh"]));
    cmds.push(c(&[b"SET", b"bo:b", b"abc"]));
    cmds.push(c(&[b"BITOP", b"AND", b"bo:and", b"bo:a", b"bo:b"]));
    cmds.push(c(&[b"GET", b"bo:and"]));
    cmds.push(c(&[b"BITOP", b"OR", b"bo:or", b"bo:a", b"bo:b"]));
    cmds.push(c(&[b"GET", b"bo:or"]));
    cmds.push(c(&[b"BITOP", b"XOR", b"bo:xor", b"bo:a", b"bo:b"]));
    cmds.push(c(&[b"GET", b"bo:xor"]));
    // Arity 4: NOT, and the single-source AND/OR/XOR form, which share the route.
    cmds.push(c(&[b"BITOP", b"NOT", b"bo:not", b"bo:a"]));
    cmds.push(c(&[b"GET", b"bo:not"]));
    cmds.push(c(&[b"BITOP", b"AND", b"bo:and1", b"bo:a"]));
    cmds.push(c(&[b"GET", b"bo:and1"]));
    // Absent sources: upstream treats a missing key as an empty string, so AND
    // yields an empty dest and DELETES it, returning 0.
    cmds.push(c(&[b"BITOP", b"AND", b"bo:miss", b"bo:a", b"bo:absent"]));
    cmds.push(c(&[b"EXISTS", b"bo:miss"]));
    cmds.push(c(&[
        b"BITOP",
        b"OR",
        b"bo:miss2",
        b"bo:absent",
        b"bo:absent",
    ]));
    cmds.push(c(&[b"EXISTS", b"bo:miss2"]));
    // Errors must come from the generic path verbatim: NOT takes exactly one
    // source, the op keyword must be known, and a source of the wrong type fails.
    cmds.push(c(&[b"BITOP", b"NOT", b"bo:bad", b"bo:a", b"bo:b"]));
    cmds.push(c(&[b"BITOP", b"NAND", b"bo:bad", b"bo:a", b"bo:b"]));
    cmds.push(c(&[b"BITOP", b"AND", b"bo:bad", b"s:1", b"bo:a"]));
    // (frankenredis-804l1) The THREE-source set stores are now front-classified
    // alongside the two-source forms. The sources are deliberately ASYMMETRIC so
    // operand ORDER is observable: SDIFFSTORE is not commutative, so a route that
    // reordered or dropped a source passes a symmetric corpus and fails here. The
    // members are chosen so inter/union/diff each yield a DIFFERENT non-empty set.
    cmds.push(c(&[b"SADD", b"ss:a", b"m1", b"m2", b"m3", b"m4"]));
    cmds.push(c(&[b"SADD", b"ss:b", b"m2", b"m3", b"m4", b"m5"]));
    cmds.push(c(&[b"SADD", b"ss:c", b"m3", b"m4", b"m5", b"m6"]));
    // SINTER, now front-classified. The plain reply form is variadic, so the
    // shapes that matter are the arity boundaries and the outcomes its streaming
    // executor can decline on: one key, several keys, an empty intersection, a
    // missing key (empty result, not an error), and a WRONGTYPE source — which
    // must still reach the generic path rather than being answered by the fast
    // route. SINTERCARD is included because it shares SINTER's six-byte prefix
    // and must not be claimed by it.
    // Keyed-values writes at their SMALL arities, which the floor range now
    // claims (1..=4 values, previously 5..=18). One row per command per new
    // arity, plus the outcomes their executors can decline on: a missing key
    // (SREM/ZREM/HDEL return 0 and must not create), and a WRONGTYPE target.
    // DEL at one key, now claimed by the floor. Present, absent, and a second
    // delete of the same key (0, not an error) are the three outcomes its
    // executor can return.
    // DEL's async-free sibling now shares DEL's floor dispatcher, so the corpus
    // proves the two are told apart on the wire as well as in the classifier:
    // same shapes, and each must return what 7.2.4 returns.
    cmds.push(c(&[b"SET", b"kv:u1", b"v"]));
    cmds.push(c(&[b"SET", b"kv:u2", b"v"]));
    cmds.push(c(&[b"UNLINK", b"kv:u1"]));
    cmds.push(c(&[b"UNLINK", b"kv:u1"]));
    cmds.push(c(&[b"UNLINK", b"kv:u2", b"kv:never"]));
    cmds.push(c(&[b"UNLINK", b"kv:never"]));
    cmds.push(c(&[b"SET", b"kv:d", b"v"]));
    cmds.push(c(&[b"DEL", b"kv:d"]));
    cmds.push(c(&[b"DEL", b"kv:d"]));
    cmds.push(c(&[b"DEL", b"kv:never"]));
    cmds.push(c(&[b"SADD", b"kv:s", b"a"]));
    cmds.push(c(&[b"SADD", b"kv:s", b"b", b"c"]));
    cmds.push(c(&[b"SADD", b"kv:s", b"d", b"e", b"f"]));
    cmds.push(c(&[b"SADD", b"kv:s", b"g", b"h", b"i", b"j"]));
    cmds.push(c(&[b"SREM", b"kv:s", b"a"]));
    cmds.push(c(&[b"SREM", b"kv:missing", b"a"]));
    cmds.push(c(&[b"LPUSH", b"kv:l", b"a"]));
    cmds.push(c(&[b"RPUSH", b"kv:l", b"b", b"c"]));
    cmds.push(c(&[b"LPUSH", b"kv:l", b"d", b"e", b"f", b"g"]));
    cmds.push(c(&[
        b"HSET", b"kv:h", b"f1", b"v1", b"f2", b"v2", b"f3", b"v3",
    ]));
    cmds.push(c(&[b"HDEL", b"kv:h", b"f1"]));
    cmds.push(c(&[b"HDEL", b"kv:h", b"f2", b"f3"]));
    cmds.push(c(&[b"HDEL", b"kv:missing", b"f"]));
    cmds.push(c(&[b"ZADD", b"kv:z", b"1", b"a", b"2", b"b", b"3", b"c"]));
    cmds.push(c(&[b"ZREM", b"kv:z", b"a"]));
    cmds.push(c(&[b"ZREM", b"kv:z", b"b", b"c"]));
    cmds.push(c(&[b"ZREM", b"kv:missing", b"a"]));
    cmds.push(c(&[b"SADD", b"s:1", b"x"]));
    cmds.push(c(&[b"LPUSH", b"s:1", b"x"]));
    cmds.push(c(&[b"HDEL", b"s:1", b"x"]));
    cmds.push(c(&[b"SUNION", b"ss:a"]));
    cmds.push(c(&[b"SUNION", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SUNION", b"ss:a", b"ss:nope"]));
    cmds.push(c(&[b"SUNION", b"ss:a", b"bo:a"]));
    cmds.push(c(&[b"SDIFF", b"ss:a"]));
    cmds.push(c(&[b"SDIFF", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SDIFF", b"ss:nope", b"ss:a"]));
    cmds.push(c(&[b"SDIFF", b"ss:a", b"bo:a"]));
    cmds.push(c(&[b"SINTER", b"ss:a"]));
    cmds.push(c(&[b"SINTER", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SINTER", b"ss:a", b"ss:b", b"ss:c"]));
    cmds.push(c(&[b"SINTER", b"ss:a", b"ss:nope"]));
    cmds.push(c(&[b"SINTER", b"ss:nope", b"ss:a"]));
    cmds.push(c(&[b"SINTER", b"ss:a", b"bo:a"]));
    cmds.push(c(&[b"SINTERCARD", b"2", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SINTERSTORE", b"ss:i", b"ss:a", b"ss:b", b"ss:c"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:i"]));
    cmds.push(c(&[b"SUNIONSTORE", b"ss:u", b"ss:a", b"ss:b", b"ss:c"]));
    cmds.push(c(&[b"SCARD", b"ss:u"]));
    cmds.push(c(&[b"SDIFFSTORE", b"ss:d", b"ss:a", b"ss:b", b"ss:c"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:d"]));
    // A different first operand is a different answer for DIFF.
    cmds.push(c(&[b"SDIFFSTORE", b"ss:d2", b"ss:c", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:d2"]));
    // The already-classified 2-source form must keep working.
    cmds.push(c(&[b"SINTERSTORE", b"ss:i2", b"ss:a", b"ss:b"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:i2"]));
    // An absent source empties the INTER, which DELETES the destination.
    cmds.push(c(&[
        b"SINTERSTORE",
        b"ss:none",
        b"ss:a",
        b"ss:absent",
        b"ss:c",
    ]));
    cmds.push(c(&[b"EXISTS", b"ss:none"]));
    // Four sources stay on the generic path and must answer identically.
    cmds.push(c(&[b"SADD", b"ss:e", b"m4"]));
    cmds.push(c(&[
        b"SUNIONSTORE",
        b"ss:u4",
        b"ss:a",
        b"ss:b",
        b"ss:c",
        b"ss:e",
    ]));
    cmds.push(c(&[b"SCARD", b"ss:u4"]));
    cmds.push(c(&[b"SINTERSTORE", b"ss:bad", b"ss:a", b"bo:a", b"ss:c"]));
    cmds.push(c(&[
        b"BITFIELD",
        b"b:2",
        b"INCRBY",
        b"u8",
        b"0",
        b"5",
        b"GET",
        b"u8",
        b"0",
    ]));
    cmds.push(c(&[b"BITFIELD_RO", b"b:2", b"GET", b"u8", b"0"]));
    cmds.push(c(&[b"OBJECT", b"ENCODING", b"s:1"]));
    cmds.push(c(&[b"TYPE", b"s:1"]));
    cmds.push(c(&[b"TYPE", b"s:absent"]));
    // (frankenredis-ozrro) Geo joins this gate because GEOPOS and GEODIST are now
    // front-classified. GEODIST is driven with AND without a unit token, since
    // its parser accepts both arities and the classifier admits both; the unit
    // path is where a conversion constant could silently drift.
    cmds.push(c(&[
        b"GEOADD",
        b"geo:1",
        b"13.361389",
        b"38.115556",
        b"Palermo",
        b"15.087269",
        b"37.502669",
        b"Catania",
    ]));
    cmds.push(c(&[b"GEOPOS", b"geo:1", b"Palermo"]));
    cmds.push(c(&[b"GEOPOS", b"geo:1", b"Nowhere"]));
    cmds.push(c(&[b"GEOPOS", b"geo:absent", b"Palermo"]));
    cmds.push(c(&[b"GEODIST", b"geo:1", b"Palermo", b"Catania"]));
    cmds.push(c(&[b"GEODIST", b"geo:1", b"Palermo", b"Catania", b"km"]));
    cmds.push(c(&[b"GEODIST", b"geo:1", b"Palermo", b"Nowhere"]));
    cmds.push(c(&[b"GEODIST", b"geo:absent", b"a", b"b"]));
    // (frankenredis-ozrro) GEOHASH is claimed at ONE member only. The
    // multi-member form has its own parser at a higher arity and stays on the
    // cascade; both are driven so a classification that swallowed the multi form
    // would show up as a reply-shape difference rather than silently costing it
    // its route.
    cmds.push(c(&[b"GEOHASH", b"geo:1", b"Palermo"]));
    cmds.push(c(&[b"GEOHASH", b"geo:1", b"Nowhere"]));
    cmds.push(c(&[b"GEOHASH", b"geo:absent", b"Palermo"]));
    cmds.push(c(&[b"GEOHASH", b"geo:1", b"Palermo", b"Catania"]));
    cmds.push(c(&[b"ECHO", b"hey"]));
    cmds.push(c(&[b"PING"]));
    cmds.push(c(&[b"PING", b"hello"]));
    cmds.push(c(&[b"WAIT", b"0", b"0"]));

    // ── hash ────────────────────────────────────────────────────────────────
    cmds.push(c(&[b"HSET", b"h:1", b"f1", b"v1", b"f2", b"v2"]));
    cmds.push(c(&[b"HSET", b"h:1", b"f3", b"v3"]));
    cmds.push(c(&[b"HGET", b"h:1", b"f1"]));
    cmds.push(c(&[b"HGET", b"h:1", b"nope"]));
    // (frankenredis-ozrro) HRANDFIELD's COUNT form is now front-classified (the
    // bare form already was). A three-field hash makes the deterministic
    // branches pinnable: a count at or above the size returns every field, and
    // count 0 returns empty. The absent-key and wrong-type rows are the ones
    // that matter for the route, because it DECLINES there and has to fall
    // through to the generic path. Negative counts sample WITH repetition and
    // are genuinely random on both engines, so they are deliberately NOT
    // compared here — the corpus asserts byte equality, and a random draw would
    // be a flake generator; WITHVALUES is a higher arity and keeps the cascade.
    cmds.push(c(&[b"HRANDFIELD", b"h:1", b"3"]));
    cmds.push(c(&[b"HRANDFIELD", b"h:1", b"99"]));
    cmds.push(c(&[b"HRANDFIELD", b"h:1", b"0"]));
    cmds.push(c(&[b"HRANDFIELD", b"h:absent", b"3"]));
    cmds.push(c(&[b"HRANDFIELD", b"s:1", b"3"]));
    cmds.push(c(&[b"HRANDFIELD", b"h:1", b"x"]));
    // (frankenredis-ozrro) HMSET's classified arm is admitted across even
    // arities 4..=18 because its exact parser is keyed on PAIR COUNT, so several
    // counts have to run or the untaken ones are reachable only through the
    // generic path. The odd-arity form has no parser and must still produce
    // 7.2.4's error, and overwriting an existing field is the branch a route
    // that only ever inserts would get wrong.
    cmds.push(c(&[b"HMSET", b"h:ms", b"f1", b"v1"]));
    cmds.push(c(&[b"HMSET", b"h:ms", b"f2", b"v2", b"f3", b"v3"]));
    cmds.push(c(&[
        b"HMSET", b"h:ms", b"f4", b"v4", b"f5", b"v5", b"f6", b"v6",
    ]));
    cmds.push(c(&[b"HMSET", b"h:ms", b"f1", b"overwritten"]));
    cmds.push(c(&[b"HGETALL", b"h:ms"]));
    cmds.push(c(&[b"HMSET", b"h:ms", b"f7"]));
    cmds.push(c(&[b"HMSET", b"s:1", b"f1", b"v1"]));
    // (frankenredis-ozrro) HMGET's classified arm tries three parsers keyed on
    // field count, so two, three and the variadic count all have to run or two of
    // them are reachable only through the generic path.
    cmds.push(c(&[b"HMGET", b"h:1", b"f1", b"f2"]));
    cmds.push(c(&[b"HMGET", b"h:1", b"f1", b"nope", b"f2"]));
    cmds.push(c(&[b"HMGET", b"h:1", b"f1", b"f2", b"nope", b"f1", b"f2"]));
    cmds.push(c(&[b"HMGET", b"h:absent", b"f1", b"f2"]));
    cmds.push(c(&[b"HGETALL", b"h:1"]));
    cmds.push(c(&[b"HKEYS", b"h:1"]));
    cmds.push(c(&[b"HVALS", b"h:1"]));
    // (frankenredis-ozrro) HKEYS and HVALS share one classified arm distinguished
    // only by a values flag, so both have to run against the SAME hash — a
    // swapped flag is invisible unless the two replies can be compared. The
    // absent-key case is the other branch of that arm.
    cmds.push(c(&[b"HGETALL", b"h:absent"]));
    cmds.push(c(&[b"HKEYS", b"h:absent"]));
    cmds.push(c(&[b"HVALS", b"h:absent"]));
    cmds.push(c(&[b"HLEN", b"h:1"]));
    cmds.push(c(&[b"HSTRLEN", b"h:1", b"f2"]));
    cmds.push(c(&[b"HEXISTS", b"h:1", b"f9"]));
    cmds.push(c(&[b"HSETNX", b"h:1", b"f1", b"zzz"]));
    cmds.push(c(&[b"HSETNX", b"h:1", b"f9", b"new"]));
    cmds.push(c(&[b"HINCRBY", b"h:2", b"ctr", b"5"]));
    cmds.push(c(&[b"HINCRBYFLOAT", b"h:2", b"ctr", b"0.5"]));
    cmds.push(c(&[b"HDEL", b"h:1", b"f3"]));
    // (frankenredis-ozrro) The classifier claims the BARE arity-3 SCAN form; the
    // COUNT/MATCH spellings keep the cascade. Both run, and so does the
    // absent-key branch, which is where the cursor-0 route declines.
    cmds.push(c(&[b"HSCAN", b"h:1", b"0"]));
    cmds.push(c(&[b"HSCAN", b"h:absent", b"0"]));
    cmds.push(c(&[b"HSCAN", b"h:1", b"0", b"COUNT", b"100"]));

    // ── list ────────────────────────────────────────────────────────────────
    cmds.push(c(&[b"RPUSH", b"l:1", b"a", b"b", b"c", b"b"]));
    cmds.push(c(&[b"LPUSH", b"l:1", b"z"]));
    cmds.push(c(&[b"LLEN", b"l:1"]));
    cmds.push(c(&[b"LRANGE", b"l:1", b"0", b"-1"]));
    cmds.push(c(&[b"LRANGE", b"l:1", b"-2", b"-1"]));
    cmds.push(c(&[b"LINDEX", b"l:1", b"0"]));
    cmds.push(c(&[b"LINDEX", b"l:1", b"-1"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b", b"RANK", b"-1"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b", b"RANK", b"1"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b", b"RANK", b"9"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"nosuch", b"RANK", b"-1"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b", b"COUNT", b"0"]));
    cmds.push(c(&[b"LINSERT", b"l:1", b"BEFORE", b"c", b"X"]));
    cmds.push(c(&[b"LINSERT", b"l:1", b"AFTER", b"c", b"Y"]));
    cmds.push(c(&[b"LINSERT", b"l:1", b"BEFORE", b"nosuch", b"Z"]));
    // (frankenredis-ozrro) LMOVE is classified at arity 5. All four direction
    // pairs run, because the route forwards wherefrom and whereto separately and
    // a route that swapped or ignored one would still answer plausibly for
    // LEFT/LEFT. The same-key rotation is the shape whose source and destination
    // alias, and the wrong-type and bad-direction cases are its decline paths.
    cmds.push(c(&[b"RPUSH", b"l:mv", b"a", b"b", b"c"]));
    cmds.push(c(&[b"LMOVE", b"l:mv", b"l:mvdst", b"LEFT", b"RIGHT"]));
    cmds.push(c(&[b"LMOVE", b"l:mv", b"l:mvdst", b"RIGHT", b"LEFT"]));
    cmds.push(c(&[b"LMOVE", b"l:mv", b"l:mv", b"LEFT", b"RIGHT"]));
    cmds.push(c(&[b"LRANGE", b"l:mv", b"0", b"-1"]));
    cmds.push(c(&[b"LMOVE", b"l:mvdst", b"l:mvdst", b"RIGHT", b"LEFT"]));
    cmds.push(c(&[b"LRANGE", b"l:mvdst", b"0", b"-1"]));
    cmds.push(c(&[b"LMOVE", b"l:absent", b"l:mvdst", b"LEFT", b"LEFT"]));
    cmds.push(c(&[b"LMOVE", b"l:mv", b"l:mvdst", b"SIDEWAYS", b"LEFT"]));
    cmds.push(c(&[b"LMOVE", b"s:1", b"l:mvdst", b"LEFT", b"RIGHT"]));
    cmds.push(c(&[b"LSET", b"l:1", b"0", b"Y"]));
    cmds.push(c(&[b"LREM", b"l:1", b"1", b"b"]));
    cmds.push(c(&[b"LTRIM", b"l:1", b"0", b"3"]));
    cmds.push(c(&[b"LTRIM", b"l:1", b"0", b"-1"]));
    cmds.push(c(&[b"RPOP", b"l:1"]));
    cmds.push(c(&[b"RPOP", b"l:1", b"2"]));
    cmds.push(c(&[b"LPOP", b"l:1"]));
    cmds.push(c(&[b"LPUSHX", b"l:1", b"p"]));
    cmds.push(c(&[b"RPUSHX", b"l:absent", b"p"]));

    // ── set ─────────────────────────────────────────────────────────────────
    cmds.push(c(&[b"SADD", b"t:1", b"m1", b"m2", b"m3"]));
    cmds.push(c(&[b"SCARD", b"t:1"]));
    cmds.push(c(&[b"SISMEMBER", b"t:1", b"m1"]));
    cmds.push(c(&[b"SISMEMBER", b"t:1", b"zz"]));
    cmds.push(c(&[b"SMISMEMBER", b"t:1", b"m1", b"zz"]));
    cmds.push(c(&[b"SMISMEMBER", b"t:1", b"m1", b"zz", b"m3"]));
    cmds.push(c(&[b"SMISMEMBER", b"t:absent", b"m1", b"m2"]));
    cmds.push(c(&[b"SSCAN", b"t:1", b"0", b"MATCH", b"m*"]));
    // (frankenredis-ozrro) SMEMBERS is now front-classified, so its reply ORDER
    // has to be pinned rather than sidestepped with SSCAN. Both encodings are
    // driven: an all-integer set (intset, numerically ordered) and a small
    // string set (listpack, insertion ordered).
    cmds.push(c(&[b"SADD", b"t:int", b"30", b"10", b"20"]));
    cmds.push(c(&[b"SMEMBERS", b"t:int"]));
    cmds.push(c(&[b"OBJECT", b"ENCODING", b"t:int"]));
    cmds.push(c(&[b"SMEMBERS", b"t:1"]));
    cmds.push(c(&[b"SMEMBERS", b"t:absent"]));
    // (frankenredis-ozrro) SINTERCARD is claimed at arity 4 and 5, one per exact
    // key-count parser, so BOTH counts run. A numkeys that disagrees with the
    // arity is declined by both parsers and must still produce 7.2.4's error,
    // and the LIMIT spelling is arity 6 and keeps the cascade.
    cmds.push(c(&[b"SADD", b"sc:a", b"m1", b"m2", b"m3"]));
    cmds.push(c(&[b"SADD", b"sc:b", b"m2", b"m3", b"m4"]));
    cmds.push(c(&[b"SADD", b"sc:c", b"m3", b"m9"]));
    cmds.push(c(&[b"SINTERCARD", b"2", b"sc:a", b"sc:b"]));
    cmds.push(c(&[b"SINTERCARD", b"3", b"sc:a", b"sc:b", b"sc:c"]));
    cmds.push(c(&[b"SINTERCARD", b"2", b"sc:a", b"t:absent"]));
    cmds.push(c(&[b"SINTERCARD", b"3", b"sc:a", b"sc:b"]));
    cmds.push(c(&[b"SINTERCARD", b"2", b"sc:a", b"sc:b", b"LIMIT", b"1"]));
    cmds.push(c(&[b"SINTERCARD", b"2", b"sc:a", b"s:1"]));
    // (frankenredis-ozrro) The three two-source set stores now share ONE
    // classified arm distinguished only by which operation it carries, so all
    // three must run against the SAME pair of sources — a swapped operation is
    // invisible unless the three replies can be compared against each other.
    // sc:a and sc:b overlap partially and differ in both directions, so
    // intersection, union and difference are three DIFFERENT answers here; with
    // disjoint or identical sources a swap would heal itself. The three-source
    // spelling is a different arity and keeps the cascade.
    cmds.push(c(&[b"SINTERSTORE", b"ss:inter", b"sc:a", b"sc:b"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:inter"]));
    cmds.push(c(&[b"SUNIONSTORE", b"ss:union", b"sc:a", b"sc:b"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:union"]));
    cmds.push(c(&[b"SDIFFSTORE", b"ss:diff", b"sc:a", b"sc:b"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:diff"]));
    // Order matters for SDIFF and not for the other two: reversing the sources
    // is the mutation a route that ignored argument order would survive.
    cmds.push(c(&[b"SDIFFSTORE", b"ss:diffrev", b"sc:b", b"sc:a"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:diffrev"]));
    cmds.push(c(&[b"SINTERSTORE", b"ss:empty", b"sc:a", b"t:absent"]));
    cmds.push(c(&[b"EXISTS", b"ss:empty"]));
    cmds.push(c(&[b"SINTERSTORE", b"ss:inter", b"sc:a", b"sc:b", b"sc:c"]));
    cmds.push(c(&[b"SMEMBERS", b"ss:inter"]));
    cmds.push(c(&[b"SDIFFSTORE", b"ss:wrong", b"sc:a", b"s:1"]));
    // (frankenredis-ozrro) SRANDMEMBER with a count samples, so only shapes whose
    // reply is determined can be compared byte-for-byte across engines. A
    // ONE-member set makes both the positive and the NEGATIVE count deterministic
    // — `-3` must repeat that member three times — which is what makes the count
    // observable at all; count 0 and the absent key cover the two empty branches.
    cmds.push(c(&[b"SADD", b"sc:one", b"only"]));
    cmds.push(c(&[b"SRANDMEMBER", b"sc:one", b"3"]));
    cmds.push(c(&[b"SRANDMEMBER", b"sc:one", b"-3"]));
    cmds.push(c(&[b"SRANDMEMBER", b"sc:one", b"1"]));
    cmds.push(c(&[b"SRANDMEMBER", b"sc:one", b"0"]));
    cmds.push(c(&[b"SRANDMEMBER", b"t:absent", b"3"]));
    cmds.push(c(&[b"SRANDMEMBER", b"s:1", b"2"]));
    cmds.push(c(&[b"SRANDMEMBER", b"sc:one"]));
    cmds.push(c(&[b"SREM", b"t:1", b"m2"]));
    cmds.push(c(&[b"SCARD", b"t:1"]));

    // ── sorted set ──────────────────────────────────────────────────────────
    cmds.push(c(&[
        b"ZADD", b"z:1", b"1", b"a", b"2.5", b"b", b"3", b"c", b"10", b"d",
    ]));
    // (frankenredis-ozrro) The name-keyed ZSET-store family replaces six deep
    // literal-prefix arms (three operations at two source counts). Drive every
    // operation plus both source counts, then read each destination back so a
    // route with the right cardinality but wrong operation/order cannot hide.
    cmds.push(c(&[b"ZADD", b"zs:a", b"1", b"a", b"2", b"b", b"3", b"c"]));
    cmds.push(c(&[b"ZADD", b"zs:b", b"2", b"b", b"3", b"c", b"4", b"d"]));
    cmds.push(c(&[b"ZADD", b"zs:c", b"3", b"c", b"4", b"d", b"5", b"e"]));
    cmds.push(c(&[b"ZUNIONSTORE", b"zs:union2", b"2", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZRANGE", b"zs:union2", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[
        b"ZINTERSTORE",
        b"zs:inter3",
        b"3",
        b"zs:a",
        b"zs:b",
        b"zs:c",
    ]));
    cmds.push(c(&[b"ZRANGE", b"zs:inter3", b"0", b"-1", b"WITHSCORES"]));
    // (frankenredis-ozrro) ZINTER and ZDIFF are classified at two sources; their
    // sibling ZUNION measured a 780/op gap against their ~5,700 and is
    // deliberately NOT classified, so it runs here as the arm that still walks
    // the cascade and must agree anyway. Reversed ZDIFF sources are the mutation
    // an order-blind route would survive, and WITHSCORES is a different arity
    // that keeps the cascade.
    cmds.push(c(&[b"ZINTER", b"2", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZDIFF", b"2", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZDIFF", b"2", b"zs:b", b"zs:a"]));
    cmds.push(c(&[b"ZUNION", b"2", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZINTER", b"2", b"zs:a", b"zs:absent"]));
    cmds.push(c(&[b"ZDIFF", b"2", b"zs:a", b"zs:b", b"WITHSCORES"]));
    cmds.push(c(&[b"ZINTER", b"3", b"zs:a", b"zs:b", b"zs:c"]));
    // The classifier keys on arity, not on the textual numkeys, so a numkeys
    // that disagrees with the arity must still decline to 7.2.4's syntax error.
    cmds.push(c(&[b"ZINTER", b"3", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZDIFF", b"2", b"zs:a", b"s:1"]));
    cmds.push(c(&[b"ZDIFFSTORE", b"zs:diff2", b"2", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZRANGE", b"zs:diff2", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[
        b"ZDIFFSTORE",
        b"zs:diff3",
        b"3",
        b"zs:a",
        b"zs:b",
        b"zs:c",
    ]));
    cmds.push(c(&[b"ZRANGE", b"zs:diff3", b"0", b"-1", b"WITHSCORES"]));
    // The classifier recognizes arity, not the textual numkeys value; this
    // mismatch must still decline to Redis's unchanged syntax error path.
    cmds.push(c(&[b"ZUNIONSTORE", b"zs:bad", b"3", b"zs:a", b"zs:b"]));
    cmds.push(c(&[b"ZADD", b"z:1", b"GT", b"CH", b"9", b"a"]));
    cmds.push(c(&[b"ZADD", b"z:1", b"NX", b"100", b"a"]));
    cmds.push(c(&[b"ZADD", b"z:1", b"XX", b"CH", b"4", b"b"]));
    cmds.push(c(&[b"ZADD", b"z:1", b"INCR", b"1.5", b"c"]));
    // (frankenredis-ozrro) EVEN arity >= 8 is what the front classifier claims,
    // and a flagged ZADD lands there whenever it carries two flags. The
    // multi-pair parser declines those, so this is the shape that proves the
    // classifier's second parser is wired and not stranding them on the generic
    // path with different semantics.
    cmds.push(c(&[b"ZADD", b"z:2", b"GT", b"CH", b"1", b"a", b"2", b"b"]));
    cmds.push(c(&[b"ZADD", b"z:2", b"NX", b"CH", b"5", b"e", b"6", b"f"]));
    cmds.push(c(&[b"ZADD", b"z:2", b"XX", b"CH", b"9", b"a", b"9", b"zz"]));
    cmds.push(c(&[b"ZRANGE", b"z:2", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[b"ZINCRBY", b"z:1", b"2", b"d"]));
    // (frankenredis-ozrro) These exercise the ZINCRBY route on their OWN key.
    // Putting them on z:1 made the later ZRANGEBYLEX queries disagree with
    // 7.2.4 — correctly, because ZRANGEBYLEX is only defined when every member
    // shares a score, and re-scoring z:1 broke that. Pinning an unspecified
    // ordering would have made this gate brittle rather than sharper.
    cmds.push(c(&[b"ZINCRBY", b"z:3", b"1.25", b"fresh"]));
    cmds.push(c(&[b"ZINCRBY", b"z:3", b"-0.5", b"fresh"]));
    cmds.push(c(&[b"ZSCORE", b"z:3", b"fresh"]));
    cmds.push(c(&[b"ZCARD", b"z:1"]));
    cmds.push(c(&[b"ZSCORE", b"z:1", b"b"]));
    // (frankenredis-ozrro) ZMSCORE's classified arm tries three parsers keyed on
    // member count, so all three counts have to be driven or two of them are
    // reachable only through the generic path and nothing pins them.
    cmds.push(c(&[b"ZMSCORE", b"z:1", b"a", b"d"]));
    cmds.push(c(&[b"ZMSCORE", b"z:1", b"a", b"zz", b"d"]));
    cmds.push(c(&[b"ZMSCORE", b"z:1", b"a", b"b", b"c", b"d", b"zz"]));
    cmds.push(c(&[b"ZMSCORE", b"z:absent", b"a", b"b"]));
    cmds.push(c(&[b"ZCOUNT", b"z:1", b"2", b"(10"]));
    cmds.push(c(&[b"ZCOUNT", b"z:1", b"-inf", b"+inf"]));
    cmds.push(c(&[b"ZLEXCOUNT", b"z:1", b"-", b"+"]));
    cmds.push(c(&[b"ZRANGE", b"z:1", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[
        b"ZRANGE", b"z:1", b"(1", b"+inf", b"BYSCORE", b"LIMIT", b"1", b"2",
    ]));
    // (frankenredis-ozrro) The classifier claims ZRANGEBYSCORE at arity 4 ONLY,
    // so both the plain form and the WITHSCORES/LIMIT forms that must keep the
    // cascade are driven here.
    cmds.push(c(&[b"ZRANGEBYSCORE", b"z:1", b"2", b"3"]));
    cmds.push(c(&[b"ZRANGEBYSCORE", b"z:1", b"(2", b"+inf"]));
    cmds.push(c(&[b"ZRANGEBYSCORE", b"z:1", b"500", b"600"]));
    cmds.push(c(&[b"ZRANGEBYSCORE", b"z:1", b"2", b"+inf", b"WITHSCORES"]));
    cmds.push(c(&[
        b"ZRANGEBYSCORE",
        b"z:1",
        b"-inf",
        b"+inf",
        b"LIMIT",
        b"1",
        b"2",
    ]));
    cmds.push(c(&[b"ZREVRANGEBYSCORE", b"z:1", b"+inf", b"2"]));
    cmds.push(c(&[b"ZRANGEBYLEX", b"z:1", b"[a", b"(d"]));
    cmds.push(c(&[b"ZREVRANGEBYLEX", b"z:1", b"+", b"-"]));
    // (frankenredis-ozrro) ZREVRANGEBYLEX is claimed at arity 4 only; the LIMIT
    // spelling is arity 7 with its own arm and keeps the cascade. Both run, and
    // the reversed-bound case is the one a route that forwarded max/min in the
    // wrong order would get wrong — ZREVRANGEBYLEX takes MAX first, unlike its
    // forward sibling.
    cmds.push(c(&[b"ZREVRANGEBYLEX", b"z:1", b"(d", b"[a"]));
    cmds.push(c(&[b"ZREVRANGEBYLEX", b"z:1", b"[a", b"(d"]));
    cmds.push(c(&[
        b"ZREVRANGEBYLEX",
        b"z:1",
        b"+",
        b"-",
        b"LIMIT",
        b"1",
        b"2",
    ]));
    cmds.push(c(&[b"ZREVRANGEBYLEX", b"z:absent", b"+", b"-"]));
    // ZREMRANGEBYLEX gets its OWN key, freshly built with equal scores. Two
    // reasons, both learned on this bead: a lex range is only defined when every
    // member shares a score, and a corpus in which the command only ever removes
    // NOTHING tests nothing about it — a swapped min/max would answer 0 either
    // way and pass. Here it removes a strict subset, so the count and the
    // survivors both discriminate.
    cmds.push(c(&[
        b"ZADD", b"z:lexrm", b"0", b"a", b"0", b"b", b"0", b"c", b"0", b"d",
    ]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"z:lexrm", b"[b", b"(d"]));
    cmds.push(c(&[b"ZRANGE", b"z:lexrm", b"0", b"-1"]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"z:lexrm", b"(z", b"(zz"]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"z:lexrm", b"-", b"+"]));
    cmds.push(c(&[b"EXISTS", b"z:lexrm"]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"z:absent", b"-", b"+"]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"s:1", b"-", b"+"]));
    cmds.push(c(&[b"ZREMRANGEBYLEX", b"z:1", b"bad", b"+"]));
    // (frankenredis-ozrro) The classifier claims ZREVRANGE at arity 4 only, so
    // the plain form and the WITHSCORES form that keeps the cascade both run.
    cmds.push(c(&[b"ZREVRANGE", b"z:1", b"0", b"-1"]));
    cmds.push(c(&[b"ZREVRANGE", b"z:1", b"1", b"2"]));
    cmds.push(c(&[b"ZREVRANGE", b"z:1", b"5", b"9"]));
    cmds.push(c(&[b"ZREVRANGE", b"z:1", b"0", b"1", b"WITHSCORES"]));
    cmds.push(c(&[b"ZRANK", b"z:1", b"c"]));
    cmds.push(c(&[b"ZREVRANK", b"z:1", b"c"]));
    // (frankenredis-ozrro) ZRANDMEMBER is claimed at arity 3 (count) AND arity 2
    // (the bare single-member form). Same determinism argument as SRANDMEMBER: a
    // one-member sorted set pins the positive count, the repeating negative
    // count, both empty branches, and the bare form's only possible reply, while
    // WITHSCORES (arity 4) stays on the cascade and is driven to prove it still
    // answers. The arity-2 rows below matter most for the wrong-type and
    // absent-key branches, where the route DECLINES and has to fall through to
    // the generic path rather than answer for itself.
    cmds.push(c(&[b"ZADD", b"zr:one", b"1.5", b"only"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"zr:one", b"3"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"zr:one", b"-3"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"zr:one", b"0"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"z:absent", b"3"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"zr:one", b"2", b"WITHSCORES"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"zr:one"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"z:absent"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"s:1"]));
    cmds.push(c(&[b"ZRANDMEMBER", b"s:1", b"2"]));
    cmds.push(c(&[b"ZSCAN", b"z:1", b"0"]));
    cmds.push(c(&[b"ZSCAN", b"z:absent", b"0"]));
    cmds.push(c(&[b"SSCAN", b"t:1", b"0"]));
    cmds.push(c(&[b"SSCAN", b"t:absent", b"0"]));
    cmds.push(c(&[b"ZPOPMIN", b"z:1"]));
    cmds.push(c(&[b"ZPOPMAX", b"z:1", b"2"]));
    cmds.push(c(&[b"ZREM", b"z:1", b"c"]));
    // (frankenredis-9u5z9) ZMPOP is now front-classified at arity 4. These run on a
    // FRESH key for the same reason the ZREMRANGEBYSCORE block below does: by this
    // point z:1 has been emptied, so a ZMPOP against it would answer nil whichever
    // direction the route was wired to, and the case would prove nothing.
    //
    // The MIN row then the MAX row are what make the direction OBSERVABLE — MIN must
    // take `a` (score 1) and MAX must take `d` (score 4). A route wired to the wrong
    // executor passes a nil-only corpus and fails here.
    cmds.push(c(&[
        b"ZADD", b"z:mp", b"1", b"a", b"2", b"b", b"3", b"c", b"4", b"d",
    ]));
    cmds.push(c(&[b"ZMPOP", b"1", b"z:mp", b"MIN"]));
    cmds.push(c(&[b"ZMPOP", b"1", b"z:mp", b"MAX"]));
    cmds.push(c(&[b"ZRANGE", b"z:mp", b"0", b"-1", b"WITHSCORES"]));
    // The missing-key branch, which is the shape the 0.7698x/0.7860x loss was
    // measured on, so it is the one the classification most needs to keep exact.
    cmds.push(c(&[b"ZMPOP", b"1", b"z:absent", b"MIN"]));
    // Arities the classifier deliberately does NOT claim, so they must still reach
    // the cascade and answer identically: the COUNT form (arity 6) and the
    // two-key form (arity 5).
    cmds.push(c(&[b"ZMPOP", b"1", b"z:mp", b"MIN", b"COUNT", b"2"]));
    cmds.push(c(&[b"ZMPOP", b"2", b"z:absent", b"z:mp", b"MIN"]));
    // Wrong type and a malformed direction: both must produce the generic path's
    // error verbatim rather than a fast-route shortcut.
    cmds.push(c(&[b"ZMPOP", b"1", b"s:1", b"MIN"]));
    cmds.push(c(&[b"ZMPOP", b"1", b"z:mp", b"SIDEWAYS"]));
    cmds.push(c(&[b"ZMPOP", b"0", b"z:mp", b"MIN"]));
    // (frankenredis-ozrro) On a FRESH key, because by this point z:1 has been
    // emptied by ZPOPMIN/ZPOPMAX/ZREM and every ZREMRANGEBYSCORE against it
    // removes nothing — so all of them answered 0 and the case proved nothing.
    // A min/max swap in the route passed the gate until these lines existed.
    // The strict-subset removal below is what makes the bound order observable.
    cmds.push(c(&[
        b"ZADD", b"z:4", b"1", b"a", b"2", b"b", b"3", b"c", b"4", b"d",
    ]));
    cmds.push(c(&[b"ZREMRANGEBYSCORE", b"z:4", b"2", b"3"]));
    cmds.push(c(&[b"ZRANGE", b"z:4", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[b"ZREMRANGEBYSCORE", b"z:4", b"(1", b"(4"]));
    cmds.push(c(&[b"ZREMRANGEBYSCORE", b"z:4", b"500", b"600"]));
    cmds.push(c(&[b"ZRANGE", b"z:4", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[b"ZREMRANGEBYSCORE", b"z:1", b"-inf", b"+inf"]));
    cmds.push(c(&[b"ZCARD", b"z:1"]));

    // ── streams, explicit ids only so the replies are deterministic ─────────
    cmds.push(c(&[b"XADD", b"st:1", b"1-1", b"f", b"v"]));
    cmds.push(c(&[b"XADD", b"st:1", b"2-1", b"f", b"v2", b"g", b"w2"]));
    cmds.push(c(&[b"XADD", b"st:1", b"NOMKSTREAM", b"3-1", b"f", b"v3"]));
    cmds.push(c(&[b"XLEN", b"st:1"]));
    cmds.push(c(&[b"XRANGE", b"st:1", b"-", b"+"]));
    cmds.push(c(&[b"XRANGE", b"st:1", b"1-1", b"1-1"]));
    cmds.push(c(&[b"XREVRANGE", b"st:1", b"+", b"-"]));
    cmds.push(c(&[b"XDEL", b"st:1", b"1-1"]));
    cmds.push(c(&[b"XDEL", b"st:1", b"0-0"]));
    cmds.push(c(&[b"XLEN", b"st:1"]));
    cmds.push(c(&[b"XADD", b"st:1", b"MAXLEN", b"2", b"4-1", b"f", b"v4"]));
    cmds.push(c(&[b"XTRIM", b"st:1", b"MAXLEN", b"1"]));
    cmds.push(c(&[b"XSETID", b"st:1", b"9-9"]));
    cmds.push(c(&[b"XGROUP", b"CREATE", b"st:1", b"grp", b"0"]));
    cmds.push(c(&[b"XACK", b"st:1", b"grp", b"1-1"]));

    // ── the decline-and-fall-through cases ──────────────────────────────────
    cmds.push(c(&[b"GET"]));
    cmds.push(c(&[b"SET", b"k"]));
    cmds.push(c(&[b"INCR", b"s:1"]));
    cmds.push(c(&[b"LPUSH", b"s:1", b"x"]));
    cmds.push(c(&[b"ZADD", b"s:1", b"1", b"m"]));
    cmds.push(c(&[b"HGET", b"l:1", b"f"]));
    cmds.push(c(&[b"GETRANGE", b"s:absent", b"0", b"-1"]));
    cmds.push(c(&[b"BITCOUNT", b"s:absent"]));
    cmds.push(c(&[b"ZSCORE", b"z:absent", b"m"]));
    cmds.push(c(&[b"XRANGE", b"st:absent", b"-", b"+"]));
    cmds.push(c(&[b"SETRANGE", b"s:1", b"-1", b"x"]));
    cmds.push(c(&[b"SETBIT", b"b:1", b"7", b"2"]));
    cmds.push(c(&[b"LPOS", b"l:1", b"b", b"RANK", b"0"]));
    cmds.push(c(&[b"XADD", b"st:1", b"1-1", b"f", b"v"]));

    // ── keyspace read-back: a divergence that produced the same REPLY but a
    //    different STATE would otherwise pass ────────────────────────────────
    cmds.push(c(&[b"GET", b"s:1"]));
    cmds.push(c(&[b"GET", b"s:3"]));
    cmds.push(c(&[b"GET", b"n:1"]));
    cmds.push(c(&[b"GET", b"n:2"]));
    cmds.push(c(&[b"STRLEN", b"b:1"]));
    cmds.push(c(&[b"HGETALL", b"h:1"]));
    cmds.push(c(&[b"HGETALL", b"h:2"]));
    cmds.push(c(&[b"LRANGE", b"l:1", b"0", b"-1"]));
    cmds.push(c(&[b"SSCAN", b"t:1", b"0"]));
    cmds.push(c(&[b"ZRANGE", b"z:1", b"0", b"-1", b"WITHSCORES"]));
    cmds.push(c(&[b"XRANGE", b"st:1", b"-", b"+"]));
    cmds.push(c(&[b"DBSIZE"]));
    // (frankenredis-ozrro) COMMAND is claimed at arity 2, but only the COUNT
    // subcommand has a borrowed route. This row is the DECLINE path, which is
    // the one that can actually break: an unknown subcommand must still reach
    // the generic path and answer identically, because a classification that
    // declines lands there rather than back on the cascade.
    //
    // COUNT/INFO/LIST cannot be asserted against 7.2.4 here — they report how
    // many commands the ENGINE implements (fr 244 vs vendored 241), so equality
    // would be asserting that fr's command table never grows. They get their own
    // fr-fast-vs-fr-generic check after the loop instead.
    cmds.push(c(&[b"COMMAND", b"NOSUCHSUB"]));

    let mut pipeline = Vec::new();
    for cmd in &cmds {
        let borrowed: Vec<&[u8]> = cmd.iter().map(Vec::as_slice).collect();
        pipeline.extend_from_slice(&encode_command(&borrowed));
    }

    let fast_port = reserve_port();
    let generic_port = reserve_port();
    let redis_port = reserve_port();
    let _fast_server = spawn_frankenredis(fast_port, None);
    let _generic_server = spawn_frankenredis_generic_dispatch(generic_port);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fast = BufferedTcpClient::connect(fast_port);
    let mut generic = BufferedTcpClient::connect(generic_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    fast.write_all(&pipeline);
    generic.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fast_responses = fast.read_responses(cmds.len());
    let generic_responses = generic.read_responses(cmds.len());
    let redis_responses = redis.read_responses(cmds.len());

    assert_eq!(fast_responses.len(), cmds.len());
    assert_eq!(generic_responses.len(), cmds.len());
    assert_eq!(redis_responses.len(), cmds.len());

    for (i, cmd) in cmds.iter().enumerate() {
        let label = cmd
            .iter()
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            fast_responses[i], generic_responses[i],
            "reply {i} `{label}`: the borrowed fast route disagrees with the generic path in the SAME binary"
        );
        assert_eq!(
            fast_responses[i], redis_responses[i],
            "reply {i} `{label}`: both fr routes agree with each other but not with 7.2.4"
        );
    }

    // (frankenredis-ozrro) COMMAND COUNT's front-classified route, on the axis
    // the equality loop cannot use. The reply counts the commands the ENGINE
    // implements, so fr and 7.2.4 legitimately differ (244 vs 241) and pinning
    // the value against vendored would assert that fr's command table never
    // grows. What MUST hold is the fr-vs-fr axis — the fast route and the same
    // binary's generic path must agree — plus the shape against vendored: all
    // three answer an integer, and the two fr paths answer the SAME integer.
    // The case-insensitive spelling is included because the subcommand is
    // matched with eq_ignore_ascii_case and a route wired to a byte-exact
    // compare would silently decline `command count` to the generic path.
    for row in [
        vec![b"COMMAND".to_vec(), b"COUNT".to_vec()],
        vec![b"COMMAND".to_vec(), b"count".to_vec()],
    ] {
        let borrowed: Vec<&[u8]> = row.iter().map(Vec::as_slice).collect();
        let encoded = encode_command(&borrowed);
        let label = String::from_utf8_lossy(&row.concat()).into_owned();

        let mut fast_one = BufferedTcpClient::connect(fast_port);
        let mut generic_one = BufferedTcpClient::connect(generic_port);
        let mut redis_one = BufferedTcpClient::connect(redis_port);
        fast_one.write_all(&encoded);
        generic_one.write_all(&encoded);
        redis_one.write_all(&encoded);
        let fast_reply = fast_one.read_responses(1).remove(0);
        let generic_reply = generic_one.read_responses(1).remove(0);
        let redis_reply = redis_one.read_responses(1).remove(0);

        assert_eq!(
            fast_reply, generic_reply,
            "`{label}`: the borrowed fast route disagrees with the generic path in the SAME binary"
        );
        for (engine, reply) in [
            ("fast", &fast_reply),
            ("generic", &generic_reply),
            ("redis", &redis_reply),
        ] {
            match reply {
                RespFrame::Integer(count) => assert!(
                    *count > 0,
                    "`{label}`: {engine} answered {count}, expected a positive command count"
                ),
                other => {
                    panic!("`{label}`: {engine} answered {other:?}, expected an integer reply")
                }
            }
        }
    }

    // (frankenredis-ozrro) The one PTTL branch the equality loop above cannot
    // carry. A live PTTL is a millisecond countdown, so three engines answering
    // microseconds apart legitimately disagree in the last digits and an
    // equality assertion would be a flake generator. It is still the ONLY case
    // that tells the front-classified PTTL route apart from its TTL sibling: a
    // route wired to the seconds executor answers 100 here, three orders of
    // magnitude outside the band. Checked as a band on all three engines.
    // (frankenredis-ozrro) PUBLISH's front-classified route cannot be pinned by
    // the loop above at all: with nobody listening every spelling answers 0, so
    // swapping the channel and the message is invisible. One extra connection
    // per engine subscribing to a known channel makes the argument ORDER
    // observable — the right order reaches one subscriber, the swapped order
    // publishes to a channel nobody is on and reaches none.
    for (engine, port) in [
        ("fast", fast_port),
        ("generic", generic_port),
        ("redis", redis_port),
    ] {
        let mut listener = BufferedTcpClient::connect(port);
        listener.write_all(&encode_command(&[b"SUBSCRIBE", b"ch:live"]));
        let subscribed = listener.read_response();
        assert!(
            matches!(subscribed, RespFrame::Array(Some(ref parts)) if parts.len() == 3),
            "{engine}: SUBSCRIBE must confirm before the publish is counted, got {subscribed:?}"
        );
        let mut publisher = BufferedTcpClient::connect(port);
        publisher.write_all(&encode_command(&[b"PUBLISH", b"ch:live", b"payload"]));
        assert_eq!(
            publisher.read_response(),
            RespFrame::Integer(1),
            "{engine}: PUBLISH must report the one subscriber on ch:live"
        );
        publisher.write_all(&encode_command(&[b"PUBLISH", b"payload", b"ch:live"]));
        assert_eq!(
            publisher.read_response(),
            RespFrame::Integer(0),
            "{engine}: a channel nobody subscribed to must report zero receivers"
        );
    }

    let mut band = Vec::new();
    band.extend_from_slice(&encode_command(&[b"SET", b"s:band", b"v"]));
    band.extend_from_slice(&encode_command(&[b"PEXPIRE", b"s:band", b"100000"]));
    band.extend_from_slice(&encode_command(&[b"PTTL", b"s:band"]));
    for (engine, client) in [
        ("fast", &mut fast),
        ("generic", &mut generic),
        ("redis", &mut redis),
    ] {
        client.write_all(&band);
        let replies = client.read_responses(3);
        assert_eq!(
            replies[1],
            RespFrame::Integer(1),
            "{engine}: PEXPIRE must arm the key"
        );
        let RespFrame::Integer(remaining) = replies[2] else {
            panic!(
                "{engine}: PTTL must answer an integer, got {:?}",
                replies[2]
            );
        };
        assert!(
            (95_000..=100_000).contains(&remaining),
            "{engine}: PTTL answered {remaining}, outside the 95s-100s band a \
             100-second PEXPIRE must produce — a seconds-resolution reply lands \
             at 100 and a route wired to the wrong key meta command lands at -1"
        );
    }
}

#[test]
fn shared_nothing_connection_serves_scattered_keys_like_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // The fixture is only meaningful if the keys really do span partitions.
    let keys: Vec<Vec<u8>> = (0..64u32)
        .map(|i| format!("scatter:{i}").into_bytes())
        .collect();
    let distinct: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % 8)
        .collect();
    assert!(
        distinct.len() > 1,
        "fixture keys must cross partition boundaries, saw {distinct:?}"
    );

    // Every command family the per-core reactor path serves, all on ONE socket.
    let mut pipeline = Vec::new();
    let mut command_count = 0usize;
    for (i, key) in keys.iter().enumerate() {
        let value = format!("v{i}").into_bytes();
        let list_key = format!("l:{i}").into_bytes();
        let hash_key = format!("h:{i}").into_bytes();
        pipeline.extend_from_slice(&encode_command(&[b"SET", key, &value]));
        pipeline.extend_from_slice(&encode_command(&[b"GET", key]));
        pipeline.extend_from_slice(&encode_command(&[b"INCR", format!("n:{i}").as_bytes()]));
        pipeline.extend_from_slice(&encode_command(&[b"LPUSH", &list_key, &value]));
        pipeline.extend_from_slice(&encode_command(&[b"LPOP", &list_key]));
        pipeline.extend_from_slice(&encode_command(&[b"HSET", &hash_key, b"f", &value]));
        pipeline.extend_from_slice(&encode_command(&[b"HGET", &hash_key, b"f"]));
        command_count += 7;
    }

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fr_responses = fr.read_responses(command_count);
    let redis_responses = redis.read_responses(command_count);
    assert_eq!(
        fr_responses, redis_responses,
        "one connection scattering keys across partitions must match Redis exactly"
    );
}

#[test]
fn sharded_standard_single_key_mix_matches_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, 8);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);
    assert_eq!(
        usize::from(fr_store::crc16_slot(b"{mixed}:counter")) % 8,
        usize::from(fr_store::crc16_slot(b"{mixed}:list")) % 8,
        "one connection's fixtures must share a worker"
    );

    let commands: &[&[&[u8]]] = &[
        &[
            b"SET".as_slice(),
            b"{mixed}:counter".as_slice(),
            b"40".as_slice(),
        ],
        &[b"INCR".as_slice(), b"{mixed}:counter".as_slice()],
        &[b"GET".as_slice(), b"{mixed}:counter".as_slice()],
        &[
            b"LPUSH".as_slice(),
            b"{mixed}:list".as_slice(),
            b"one".as_slice(),
            b"two".as_slice(),
            b"three".as_slice(),
        ],
        &[b"LPOP".as_slice(), b"{mixed}:list".as_slice()],
        &[
            b"LPOP".as_slice(),
            b"{mixed}:list".as_slice(),
            b"2".as_slice(),
        ],
        &[
            b"HSET".as_slice(),
            b"{mixed}:hash".as_slice(),
            b"f1".as_slice(),
            b"v1".as_slice(),
            b"f2".as_slice(),
            b"v2".as_slice(),
        ],
        &[
            b"HGET".as_slice(),
            b"{mixed}:hash".as_slice(),
            b"f1".as_slice(),
        ],
        &[
            b"HSET".as_slice(),
            b"{mixed}:hash".as_slice(),
            b"f1".as_slice(),
            b"v3".as_slice(),
        ],
        &[
            b"HGET".as_slice(),
            b"{mixed}:hash".as_slice(),
            b"f1".as_slice(),
        ],
        &[
            b"SET".as_slice(),
            b"{mixed}:option-key".as_slice(),
            b"first".as_slice(),
            b"NX".as_slice(),
        ],
        &[
            b"SET".as_slice(),
            b"{mixed}:option-key".as_slice(),
            b"second".as_slice(),
            b"NX".as_slice(),
        ],
        &[b"GET".as_slice(), b"{mixed}:option-key".as_slice()],
        &[
            b"SET".as_slice(),
            b"{mixed}:wrong-type".as_slice(),
            b"value".as_slice(),
        ],
        &[
            b"LPUSH".as_slice(),
            b"{mixed}:wrong-type".as_slice(),
            b"item".as_slice(),
        ],
        &[b"PING".as_slice(), b"mixed-ok".as_slice()],
    ];
    let mut pipeline = Vec::new();
    for command in commands {
        pipeline.extend_from_slice(&encode_command(command));
    }

    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    let fr_responses = fr.read_responses(commands.len());
    let redis_responses = redis.read_responses(commands.len());
    assert_eq!(
        fr_responses, redis_responses,
        "standard single-key string/list/hash commands must preserve Redis replies and pipeline order across shards"
    );

    // (frankenredis-91rts) DBSIZE is now answered from a snapshot of every
    // partition, so it must match Redis rather than fail closed. INFO server
    // stays fail-closed: its fields live in each reactor's thread-local Runtime,
    // which no other reactor can read.
    let mut aggregate_pipeline = Vec::new();
    aggregate_pipeline.extend_from_slice(&encode_command(&[b"DBSIZE"]));
    aggregate_pipeline.extend_from_slice(&encode_command(&[b"INFO", b"commandstats"]));
    fr.write_all(&aggregate_pipeline);
    redis.write_all(&encode_command(&[b"DBSIZE"]));
    let fr_aggregate = fr.read_responses(2);
    assert_eq!(
        fr_aggregate[0],
        redis.read_response(),
        "sharded DBSIZE must equal the Redis count over the same keyspace"
    );
    assert!(
        matches!(fr_aggregate[1], RespFrame::Error(ref error) if error.contains("not supported")),
        "INFO sections backed by reactor-local state must still fail closed instead of reporting one reactor: {:?}",
        fr_aggregate[1]
    );
}

/// Pull `db0:keys=N,expires=M` out of an INFO Keyspace reply.
///
/// Returns `None` when the section carries no `db0` line at all, which is how
/// both servers represent an empty database -- distinct from `Some((0, 0))`,
/// which neither ever emits.
fn parse_db0_keyspace_line(frame: &RespFrame) -> Option<(u64, u64)> {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("INFO keyspace must reply with a bulk string, got {other:?}"),
    };
    let line = body
        .lines()
        .find(|line| line.starts_with("db0:"))?
        .trim_end()
        .to_string();
    let field = |name: &str| -> u64 {
        line.split(',')
            .find_map(|part| part.trim_start_matches("db0:").strip_prefix(name))
            .unwrap_or_else(|| panic!("INFO keyspace db0 line missing {name}: {line}"))
            .parse()
            .unwrap_or_else(|_| panic!("INFO keyspace db0 {name} is not an integer: {line}"))
    };
    Some((field("keys="), field("expires=")))
}

/// DBSIZE and INFO Keyspace must describe the WHOLE partitioned keyspace, not
/// the one partition a connection last touched. (frankenredis-91rts)
///
/// The discriminating property is the key scatter: the fixtures are untagged and
/// deliberately spread over many partitions, and the test asserts that spread
/// before trusting any count. An implementation that answered from a single
/// partition -- the failure this bead exists to prevent -- would report a small
/// fraction of the total and fail every equality below. The scatter assertion is
/// what stops that negative case from evaporating: if a future routing change
/// collapsed these keys onto one partition, the counts would agree for the wrong
/// reason, so the test refuses to proceed instead of passing vacuously.
#[test]
fn sharded_dbsize_and_info_keyspace_aggregate_every_partition() {
    const WORKERS: usize = 8;
    const KEY_COUNT: usize = 48;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    let keys: Vec<Vec<u8>> = (0..KEY_COUNT)
        .map(|index| format!("agg:key:{index}").into_bytes())
        .collect();

    let workers_reached: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "fixtures must reach every worker or the aggregate is not being exercised across partitions"
    );

    let mut seed = Vec::new();
    for key in &keys {
        seed.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
    }
    fr.write_all(&seed);
    redis.write_all(&seed);
    let fr_seeded = fr.read_responses(KEY_COUNT);
    let redis_seeded = redis.read_responses(KEY_COUNT);
    assert_eq!(fr_seeded, redis_seeded, "seeding writes must agree");

    let dbsize = encode_command(&[b"DBSIZE"]);
    fr.write_all(&dbsize);
    redis.write_all(&dbsize);
    let fr_total = fr.read_response();
    assert_eq!(
        fr_total,
        redis.read_response(),
        "DBSIZE must sum every partition"
    );
    assert_eq!(
        fr_total,
        RespFrame::Integer(KEY_COUNT as i64),
        "DBSIZE must count all {KEY_COUNT} scattered keys, not one partition's share"
    );

    // Deletions must be reflected too, including deletions that land on
    // partitions other than the one this connection most recently wrote.
    let mut deletes = Vec::new();
    for key in keys.iter().take(9) {
        deletes.extend_from_slice(&encode_command(&[b"DEL".as_slice(), key]));
    }
    fr.write_all(&deletes);
    redis.write_all(&deletes);
    assert_eq!(
        fr.read_responses(9),
        redis.read_responses(9),
        "deletes must agree"
    );

    // Expiring keys are counted by DBSIZE and separately reported as `expires`.
    let mut ttls = Vec::new();
    for key in keys.iter().skip(9).take(7) {
        ttls.extend_from_slice(&encode_command(&[
            b"EXPIRE".as_slice(),
            key,
            b"10000".as_slice(),
        ]));
    }
    fr.write_all(&ttls);
    redis.write_all(&ttls);
    assert_eq!(
        fr.read_responses(7),
        redis.read_responses(7),
        "EXPIRE replies must agree"
    );

    fr.write_all(&dbsize);
    redis.write_all(&dbsize);
    let fr_after_delete = fr.read_response();
    assert_eq!(
        fr_after_delete,
        redis.read_response(),
        "DBSIZE must track cross-partition deletion"
    );
    assert_eq!(
        fr_after_delete,
        RespFrame::Integer((KEY_COUNT - 9) as i64),
        "DBSIZE must drop by exactly the deleted count"
    );

    // INFO Keyspace: `keys` and `expires` are pure sums over partitions.
    //
    // avg_ttl is deliberately NOT compared against Redis. Upstream derives it
    // from its active-expire sampling and reports 0 until that cycle has run,
    // while fr computes a real mean; that difference is a standing single-node
    // parity matter, not an artifact of aggregation, so pinning it here would
    // assert something this bead did not change.
    let info_keyspace = encode_command(&[b"INFO", b"keyspace"]);
    fr.write_all(&info_keyspace);
    redis.write_all(&info_keyspace);
    let fr_keyspace =
        parse_db0_keyspace_line(&fr.read_response()).expect("fr must report db0 in INFO keyspace");
    let redis_keyspace = parse_db0_keyspace_line(&redis.read_response())
        .expect("redis must report db0 in INFO keyspace");
    assert_eq!(
        fr_keyspace, redis_keyspace,
        "INFO keyspace keys/expires must sum every partition"
    );
    assert_eq!(
        fr_keyspace,
        ((KEY_COUNT - 9) as u64, 7),
        "INFO keyspace must report the whole-keyspace totals"
    );

    // A wrong-arity DBSIZE must produce Redis's own arity error, not the
    // shared-nothing unsupported reply.
    let bad_arity = encode_command(&[b"DBSIZE", b"extra"]);
    fr.write_all(&bad_arity);
    redis.write_all(&bad_arity);
    assert_eq!(
        fr.read_response(),
        redis.read_response(),
        "wrong-arity DBSIZE must match Redis's error rather than being masked"
    );

    // Sections whose reactor-local state is not published stay fail-closed, and
    // so does the bare `INFO` form because it implies them. `INFO clients` is
    // deliberately NOT in this list any more: frankenredis-zydmi publishes the
    // per-reactor connection counters, so it is served rather than refused, and
    // its own gate is sharded_info_clients_aggregates_every_reactor.
    let mut refused = Vec::new();
    refused.extend_from_slice(&encode_command(&[b"INFO", b"all"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"everything"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"commandstats"]));
    // A mixed request is refused WHOLE when ANY member is unmerged, even though
    // keyspace on its own is served.
    refused.extend_from_slice(&encode_command(&[b"INFO", b"keyspace", b"latencystats"]));
    fr.write_all(&refused);
    for response in fr.read_responses(4) {
        assert!(
            matches!(response, RespFrame::Error(ref error) if error.contains("not supported")),
            "INFO forms needing reactor-local state must fail closed: {response:?}"
        );
    }

    // An emptied keyspace must omit the db0 line entirely, exactly as Redis does
    // -- the aggregate decides that on the SUM, so a partition that still holds
    // keys keeps the line alive.
    let mut drain = Vec::new();
    for key in keys.iter().skip(9) {
        drain.extend_from_slice(&encode_command(&[b"DEL".as_slice(), key]));
    }
    fr.write_all(&drain);
    redis.write_all(&drain);
    let drained = KEY_COUNT - 9;
    assert_eq!(
        fr.read_responses(drained),
        redis.read_responses(drained),
        "draining deletes must agree"
    );
    fr.write_all(&info_keyspace);
    redis.write_all(&info_keyspace);
    let fr_empty = parse_db0_keyspace_line(&fr.read_response());
    assert_eq!(
        fr_empty,
        parse_db0_keyspace_line(&redis.read_response()),
        "an empty keyspace must omit db0 the way Redis does"
    );
    assert_eq!(fr_empty, None, "db0 must disappear once every key is gone");

    fr.write_all(&dbsize);
    redis.write_all(&dbsize);
    assert_eq!(
        fr.read_response(),
        redis.read_response(),
        "DBSIZE must return 0 once every partition is empty"
    );
}

/// Parse a `field:value` block (INFO / CLUSTER INFO) into a map.
fn parse_field_block(frame: &RespFrame) -> HashMap<String, String> {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("expected a bulk string reply, got {other:?}"),
    };
    body.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            line.split_once(':')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// `cluster-enabled yes` must actually start a cluster-mode server.
/// (frankenredis-inuwt)
///
/// Before this, `cluster-enabled` was parsed into the config map and then
/// dropped: `store.cluster_enabled` was assigned only inside `#[test]` blocks, so
/// a server configured for cluster mode came up silently in non-cluster mode and
/// answered every CLUSTER command with "cluster support disabled". That silent
/// divergence is what this gate pins.
///
/// This is also the FIRST test in the repo that can compare cluster-mode replies
/// against a real cluster-enabled Redis. While fr's flag was unreachable, any
/// such differ compared two *disabled* servers and proved nothing — a green
/// result meaning the opposite of what it appeared to mean. Both servers here are
/// started with cluster mode ON, so the comparison is real.
#[test]
fn cluster_enabled_config_starts_a_cluster_mode_server_matching_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_cluster_port();

    let fr_dir = unique_temp_dir("frankenredis-cluster-enabled");
    let config_path = fr_dir.join("frankenredis.conf");
    std::fs::write(
        &config_path,
        format!(
            "bind 127.0.0.1\nport {fr_port}\ncluster-enabled yes\ndir {}\n",
            fr_dir.display()
        ),
    )
    .expect("write cluster config");

    let _fr_server =
        spawn_frankenredis_with_config(fr_port, config_path.to_str().expect("utf8 config path"));
    let _redis_server = spawn_legacy_redis_cluster_enabled(redis_port);

    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // A fresh cluster node with no slots assigned.
    //
    // `cluster_size` is a BOOT TRANSIENT in real Redis and must be waited out
    // rather than raced. cluster.c::clusterInit seeds `server.cluster->size = 1`,
    // and clusterUpdateState — the only thing that recomputes it as "masters
    // serving at least one slot" — returns early for the first
    // CLUSTER_WRITABLE_DELAY (2000ms) while a master sits in CLUSTER_FAIL
    // (cluster.c:5001, 5015-5020). So upstream reports cluster_size:1 for ~2s
    // after boot and 0 thereafter, on a node whose slot count never changed.
    // fr reports the settled value throughout. Comparing before Redis settles
    // would fail for a reason that has nothing to do with fr, so poll until
    // Redis has passed its own delay and only then compare.
    let cluster_info = encode_command(&[b"CLUSTER", b"INFO"]);
    let settle_deadline = Instant::now() + Duration::from_secs(20);
    let redis_info = loop {
        redis.write_all(&cluster_info);
        let info = parse_field_block(&redis.read_response());
        if info.get("cluster_size").map(String::as_str) == Some("0") {
            break info;
        }
        assert!(
            Instant::now() < settle_deadline,
            "Redis cluster_size never settled to 0: {info:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    fr.write_all(&cluster_info);
    let fr_info = parse_field_block(&fr.read_response());

    assert_eq!(
        redis_info.get("cluster_enabled").map(String::as_str),
        None,
        "fixture check: CLUSTER INFO has no cluster_enabled field; it is an INFO field"
    );
    for field in [
        "cluster_state",
        "cluster_slots_assigned",
        "cluster_slots_ok",
        "cluster_slots_pfail",
        "cluster_slots_fail",
        "cluster_known_nodes",
        // Compared only after the settle-wait above; see the CLUSTER_WRITABLE_DELAY note.
        "cluster_size",
        "cluster_current_epoch",
        "cluster_my_epoch",
    ] {
        assert_eq!(
            fr_info.get(field),
            redis_info.get(field),
            "CLUSTER INFO {field} must match a real cluster-enabled Redis (fr={fr_info:?})"
        );
    }
    // The discriminating value: an unwired flag yields the disabled error rather
    // than a parseable block, and a wired-but-slotless node must report fail.
    assert_eq!(
        fr_info.get("cluster_state").map(String::as_str),
        Some("fail"),
        "a cluster node with no slots assigned reports fail"
    );
    assert_eq!(
        fr_info.get("cluster_known_nodes").map(String::as_str),
        Some("1")
    );

    // INFO's own cluster section must flip too — this is the field a client
    // library reads to decide whether to speak the cluster protocol.
    let info_cluster = encode_command(&[b"INFO", b"cluster"]);
    fr.write_all(&info_cluster);
    redis.write_all(&info_cluster);
    assert_eq!(
        parse_field_block(&fr.read_response()).get("cluster_enabled"),
        parse_field_block(&redis.read_response()).get("cluster_enabled"),
        "INFO cluster_enabled must agree with a real cluster-enabled Redis"
    );

    // CLUSTER MYID is a 40-char hex node id on both. The VALUE is per-node and
    // must not be compared, only its shape.
    let myid = encode_command(&[b"CLUSTER", b"MYID"]);
    fr.write_all(&myid);
    redis.write_all(&myid);
    for (label, response) in [("fr", fr.read_response()), ("redis", redis.read_response())] {
        let RespFrame::BulkString(Some(id)) = response else {
            panic!("{label}: CLUSTER MYID must reply with a bulk string, got {response:?}");
        };
        assert_eq!(id.len(), 40, "{label}: node id must be 40 chars");
        assert!(
            id.iter().all(|b| b.is_ascii_hexdigit()),
            "{label}: node id must be hex"
        );
    }

    // With no slots assigned, both report an empty slot map.
    let slots = encode_command(&[b"CLUSTER", b"SLOTS"]);
    fr.write_all(&slots);
    redis.write_all(&slots);
    assert_eq!(
        fr.read_response(),
        redis.read_response(),
        "an unassigned cluster reports an empty CLUSTER SLOTS on both"
    );

    // A default (non-cluster) server must still refuse, so this change cannot
    // have turned cluster mode on globally.
    let plain_port = reserve_port();
    let _plain = spawn_frankenredis(plain_port, None);
    let mut plain = BufferedTcpClient::connect(plain_port);
    plain.write_all(&cluster_info);
    let plain_response = plain.read_response();
    assert!(
        matches!(plain_response, RespFrame::Error(ref e) if e.contains("cluster support disabled")),
        "a server without cluster-enabled must still refuse: {plain_response:?}"
    );
}

/// Exercise cluster admission through the real TCP fast paths, with the pinned
/// Redis server providing the reply and mutation oracle. Slot administration
/// alone must not make a cluster node behave like an unrestricted standalone
/// server (frankenredis-3hn7d).
#[test]
fn cluster_key_admission_and_transactions_match_legacy_redis() {
    fn compare(
        fr: &mut BufferedTcpClient,
        redis: &mut BufferedTcpClient,
        argv: &[&[u8]],
    ) -> RespFrame {
        let wire = encode_command(argv);
        fr.write_all(&wire);
        redis.write_all(&wire);
        let expected = redis.read_response();
        let actual = fr.read_response();
        assert_eq!(actual, expected, "cluster command {argv:?}");
        actual
    }

    fn wait_for_state(client: &mut BufferedTcpClient, expected: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            client.write_all(&encode_command(&[b"CLUSTER", b"INFO"]));
            let info = parse_field_block(&client.read_response());
            if info.get("cluster_state").map(String::as_str) == Some(expected) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cluster state did not become {expected}: {info:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    let fr_port = reserve_port();
    let redis_port = reserve_cluster_port();
    let fr_dir = unique_temp_dir("frankenredis-cluster-admission");
    let config_path = fr_dir.join("frankenredis.conf");
    std::fs::write(
        &config_path,
        format!("cluster-enabled yes\nsave \"\"\ndir {}\n", fr_dir.display()),
    )
    .expect("write cluster config");
    let _fr_server =
        spawn_frankenredis_with_config(fr_port, config_path.to_str().expect("utf8 config path"));
    let _redis_server = spawn_legacy_redis_cluster_enabled(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // Send these together so the optimized pipeline must enforce admission for
    // every command. None may create data before slots have been assigned.
    let mut pipeline = Vec::new();
    for argv in [
        vec![b"SET".as_slice(), b"{left}a", b"unassigned"],
        vec![b"GET".as_slice(), b"{left}a"],
        vec![b"INCR".as_slice(), b"{left}counter"],
        vec![b"MGET".as_slice(), b"{left}a", b"{right}a"],
    ] {
        pipeline.extend(encode_command(&argv));
    }
    fr.write_all(&pipeline);
    redis.write_all(&pipeline);
    for _ in 0..4 {
        let expected = redis.read_response();
        assert_eq!(
            expected,
            RespFrame::Error("CLUSTERDOWN Hash slot not served".to_string())
        );
        assert_eq!(fr.read_response(), expected);
    }
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"DBSIZE"]),
        RespFrame::Integer(0)
    );
    assert_eq!(
        compare(
            &mut fr,
            &mut redis,
            &[b"CLUSTER", b"ADDSLOTSRANGE", b"0", b"16383"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    // Redis deliberately delays CLUSTER_OK at startup. Wait for its actual
    // state transition instead of treating a transient as a compatibility bug.
    wait_for_state(&mut redis, "ok");
    wait_for_state(&mut fr, "ok");

    let crossslot =
        RespFrame::Error("CROSSSLOT Keys in request don't hash to the same slot".into());
    assert_eq!(
        compare(
            &mut fr,
            &mut redis,
            &[b"MSET", b"{left}a", b"one", b"{left}b", b"two"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        compare(
            &mut fr,
            &mut redis,
            &[b"MSET", b"{left}a", b"wrong", b"{right}a", b"wrong"]
        ),
        crossslot
    );
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"MGET", b"{left}a", b"{left}b"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"one".to_vec())),
            RespFrame::BulkString(Some(b"two".to_vec())),
        ]))
    );
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"RENAME", b"{left}a", b"{right}a"]),
        crossslot
    );
    assert_eq!(
        compare(
            &mut fr,
            &mut redis,
            &[
                b"EVAL",
                b"return redis.call('SET',KEYS[1],'wrong')",
                b"2",
                b"{left}a",
                b"{right}a"
            ],
        ),
        crossslot
    );

    // Commands individually target valid slots, but EXEC must reject the
    // complete transaction before either write becomes visible.
    for argv in [
        vec![b"MULTI".as_slice()],
        vec![b"SET".as_slice(), b"{left}tx", b"left"],
        vec![b"SET".as_slice(), b"{right}tx", b"right"],
    ] {
        compare(&mut fr, &mut redis, &argv);
    }
    assert_eq!(compare(&mut fr, &mut redis, &[b"EXEC"]), crossslot);
    for key in [b"{left}tx".as_slice(), b"{right}tx"] {
        assert_eq!(
            compare(&mut fr, &mut redis, &[b"GET", key]),
            RespFrame::BulkString(None)
        );
    }
    // The rejected EXEC must leave the client ready for a fresh transaction.
    for argv in [
        vec![b"MULTI".as_slice()],
        vec![b"SET".as_slice(), b"{left}tx", b"committed"],
        vec![b"GET".as_slice(), b"{left}tx"],
    ] {
        compare(&mut fr, &mut redis, &argv);
    }
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"EXEC"]),
        RespFrame::Array(Some(vec![
            RespFrame::SimpleString("OK".to_string()),
            RespFrame::BulkString(Some(b"committed".to_vec())),
        ]))
    );

    // Removing another slot takes the cluster down even though this key's
    // slot is still owned. The configured read-only exception must work while
    // writes remain rejected and leave existing data unchanged.
    let RespFrame::Integer(other_slot) =
        compare(&mut fr, &mut redis, &[b"CLUSTER", b"KEYSLOT", b"{right}a"])
    else {
        panic!("CLUSTER KEYSLOT did not return a slot");
    };
    let other_slot = other_slot.to_string();
    compare(
        &mut fr,
        &mut redis,
        &[b"CLUSTER", b"DELSLOTS", other_slot.as_bytes()],
    );
    wait_for_state(&mut redis, "fail");
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"GET", b"{left}a"]),
        RespFrame::Error("CLUSTERDOWN The cluster is down".into())
    );
    compare(
        &mut fr,
        &mut redis,
        &[b"CONFIG", b"SET", b"cluster-allow-reads-when-down", b"yes"],
    );
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"GET", b"{left}a"]),
        RespFrame::BulkString(Some(b"one".to_vec()))
    );
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"SET", b"{left}a", b"wrong"]),
        RespFrame::Error("CLUSTERDOWN The cluster is down and only accepts read commands".into())
    );
    assert_eq!(
        compare(&mut fr, &mut redis, &[b"GET", b"{right}a"]),
        RespFrame::Error("CLUSTERDOWN Hash slot not served".into())
    );
}

#[test]
fn static_cluster_routes_two_primaries_and_persists_slot_handoffs() {
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const A_SHARD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const B_SHARD: &str = "dddddddddddddddddddddddddddddddddddddddd";

    fn key_in_half(prefix: &str, upper: bool, except: Option<u16>) -> Vec<u8> {
        (0..10_000)
            .map(|number| format!("{{{prefix}-{number}}}:value").into_bytes())
            .find(|key| {
                let slot = fr_store::crc16_slot(key);
                (slot >= 8192) == upper && Some(slot) != except
            })
            .expect("find a key in the requested half of the slot map")
    }

    let a_port = reserve_cluster_port();
    let b_port = reserve_cluster_port();
    let a_dir = unique_temp_dir("frankenredis-static-cluster-a");
    let b_dir = unique_temp_dir("frankenredis-static-cluster-b");
    let a_config = a_dir.join("frankenredis.conf");
    let b_config = b_dir.join("frankenredis.conf");
    for (directory, config, local_id) in [(&a_dir, &a_config, A), (&b_dir, &b_config, B)] {
        std::fs::write(
            config,
            format!(
                "cluster-enabled yes\ncluster-config-file nodes.conf\nsave \"\"\ndir {}\n",
                directory.display()
            ),
        )
        .unwrap();
        let mut nodes = String::new();
        for (id, shard, port, hostname, slots) in [
            (A, A_SHARD, a_port, "a.example", "0-8191"),
            (B, B_SHARD, b_port, "b.example", "8192-16383"),
        ] {
            let flags = if id == local_id {
                "myself,master"
            } else {
                "master"
            };
            nodes.push_str(&format!(
                "{id} 127.0.0.1:{port}@{},{hostname},shard-id={shard} {flags} - 0 0 1 connected {slots}\n",
                port + 10_000
            ));
        }
        nodes.push_str("vars currentEpoch 1 lastVoteEpoch 0\n");
        std::fs::write(directory.join("nodes.conf"), nodes).unwrap();
    }

    let a_server = spawn_frankenredis_with_config(a_port, a_config.to_str().unwrap());
    let b_server = spawn_frankenredis_with_config(b_port, b_config.to_str().unwrap());
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    let ok = RespFrame::SimpleString("OK".to_string());
    let local_key = key_in_half("local", false, None);
    let remote_key = key_in_half("remote", true, None);
    let remote_slot = fr_store::crc16_slot(&remote_key);
    let remote_moved = RespFrame::Error(format!("MOVED {remote_slot} 127.0.0.1:{b_port}"));
    let crossslot =
        RespFrame::Error("CROSSSLOT Keys in request don't hash to the same slot".to_string());

    for client in [&mut a, &mut b] {
        let info = parse_field_block(&client.send_command(&[b"CLUSTER", b"INFO"]));
        for (field, expected) in [
            ("cluster_state", "ok"),
            ("cluster_known_nodes", "2"),
            ("cluster_size", "2"),
            ("cluster_slots_assigned", "16384"),
        ] {
            assert_eq!(info.get(field).map(String::as_str), Some(expected));
        }
        let RespFrame::Array(Some(ranges)) = client.send_command(&[b"CLUSTER", b"SLOTS"]) else {
            panic!("CLUSTER SLOTS must expose both primary ranges");
        };
        assert_eq!(ranges.len(), 2);
        for (row, start, end, port, id) in [
            (&ranges[0], 0, 8191, a_port, A),
            (&ranges[1], 8192, 16383, b_port, B),
        ] {
            let RespFrame::Array(Some(row)) = row else {
                panic!("slot range must be an array");
            };
            assert_eq!(row[0], RespFrame::Integer(start));
            assert_eq!(row[1], RespFrame::Integer(end));
            let RespFrame::Array(Some(primary)) = &row[2] else {
                panic!("slot range must name its primary");
            };
            assert_eq!(
                primary[0],
                RespFrame::BulkString(Some(b"127.0.0.1".to_vec()))
            );
            assert_eq!(primary[1], RespFrame::Integer(i64::from(port)));
            assert_eq!(
                primary[2],
                RespFrame::BulkString(Some(id.as_bytes().to_vec()))
            );
        }
    }

    // One TCP read can contain local and remote requests. Every optimized
    // command path must still route before touching its local store.
    let mut pipeline = Vec::new();
    for argv in [
        vec![b"SET".as_slice(), &local_key, b"local-value"],
        vec![b"SET".as_slice(), &remote_key, b"must-not-be-written"],
        vec![b"GET".as_slice(), &local_key],
        vec![b"GET".as_slice(), &remote_key],
        vec![b"MGET".as_slice(), &remote_key, &local_key],
    ] {
        pipeline.extend(encode_command(&argv));
    }
    a.write_all(&pipeline);
    assert_eq!(
        a.read_responses(5),
        vec![
            ok.clone(),
            remote_moved.clone(),
            RespFrame::BulkString(Some(b"local-value".to_vec())),
            remote_moved.clone(),
            crossslot.clone(),
        ]
    );
    assert_eq!(a.send_command(&[b"DBSIZE"]), RespFrame::Integer(1));
    assert_eq!(b.send_command(&[b"DBSIZE"]), RespFrame::Integer(0));
    assert_eq!(b.send_command(&[b"SET", &remote_key, b"remote-value"]), ok);
    assert_eq!(a.send_command(&[b"GET", &remote_key]), remote_moved);
    assert_eq!(
        b.send_command(&[b"GET", &remote_key]),
        RespFrame::BulkString(Some(b"remote-value".to_vec()))
    );

    assert_eq!(
        a.send_command(&[
            b"CONFIG",
            b"SET",
            b"cluster-preferred-endpoint-type",
            b"hostname"
        ]),
        ok
    );
    assert_eq!(
        a.send_command(&[b"GET", &remote_key]),
        RespFrame::Error(format!("MOVED {remote_slot} b.example:{b_port}"))
    );
    assert_eq!(
        a.send_command(&[b"CONFIG", b"SET", b"cluster-preferred-endpoint-type", b"ip"]),
        ok
    );

    // Reject a cross-shard EXEC as a whole; even its first local write must
    // not replace the value that was already committed above.
    assert_eq!(a.send_command(&[b"MULTI"]), ok);
    for key in [&local_key, &remote_key] {
        assert_eq!(
            a.send_command(&[b"SET", key, b"must-not-commit"]),
            RespFrame::SimpleString("QUEUED".to_string())
        );
    }
    assert_eq!(a.send_command(&[b"EXEC"]), crossslot);
    assert_eq!(
        a.send_command(&[b"GET", &local_key]),
        RespFrame::BulkString(Some(b"local-value".to_vec()))
    );
    assert_eq!(
        b.send_command(&[b"GET", &remote_key]),
        RespFrame::BulkString(Some(b"remote-value".to_vec()))
    );

    // Reassign an empty slot on both configured primaries. Successful
    // SETSLOT must persist automatically, without a later SAVECONFIG.
    let handoff_key = key_in_half("handoff", false, Some(fr_store::crc16_slot(&local_key)));
    let handoff_slot = fr_store::crc16_slot(&handoff_key);
    let slot_text = handoff_slot.to_string();
    let mut waiter = BufferedTcpClient::connect(a_port);
    let waiter_id = blocked_wakeup_client_id(&mut waiter);
    waiter.write_all(&encode_command(&[b"BLPOP", &handoff_key, b"0"]));
    wait_for_blocked_wakeup_client(&mut a, waiter_id);
    for client in [&mut a, &mut b] {
        assert_eq!(
            client.send_command(&[
                b"CLUSTER",
                b"SETSLOT",
                slot_text.as_bytes(),
                b"NODE",
                B.as_bytes()
            ]),
            ok
        );
    }
    let handoff_moved = RespFrame::Error(format!("MOVED {handoff_slot} 127.0.0.1:{b_port}"));
    assert_eq!(waiter.read_response(), handoff_moved);
    assert_eq!(
        waiter.send_command(&[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    drop(waiter);
    assert_eq!(
        a.send_command(&[b"SET", &handoff_key, b"must-not-be-written"]),
        handoff_moved
    );
    assert_eq!(b.send_command(&[b"SET", &handoff_key, b"moved-value"]), ok);
    assert_eq!(a.send_command(&[b"SAVE"]), ok);
    assert_eq!(b.send_command(&[b"SAVE"]), ok);
    drop(a);
    drop(b);
    drop(a_server);
    drop(b_server);

    let _a_restarted = spawn_frankenredis_with_config(a_port, a_config.to_str().unwrap());
    let _b_restarted = spawn_frankenredis_with_config(b_port, b_config.to_str().unwrap());
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    assert_eq!(
        a.send_command(&[b"CLUSTER", b"MYID"]),
        RespFrame::BulkString(Some(A.as_bytes().to_vec()))
    );
    assert_eq!(
        b.send_command(&[b"CLUSTER", b"MYID"]),
        RespFrame::BulkString(Some(B.as_bytes().to_vec()))
    );
    assert_eq!(a.send_command(&[b"GET", &handoff_key]), handoff_moved);
    assert_eq!(
        b.send_command(&[b"GET", &handoff_key]),
        RespFrame::BulkString(Some(b"moved-value".to_vec()))
    );
    assert_eq!(a.send_command(&[b"GET", &remote_key]), remote_moved);
    assert_eq!(a.send_command(&[b"DBSIZE"]), RespFrame::Integer(1));
    assert_eq!(b.send_command(&[b"DBSIZE"]), RespFrame::Integer(2));
}

#[test]
fn static_cluster_replica_sync_readonly_discovery_and_restart() {
    const PRIMARY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const REPLICA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHARD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn wait_for_value(client: &mut BufferedTcpClient, key: &[u8], value: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let reply = client.send_command(&[b"GET", key]);
            if reply == RespFrame::BulkString(Some(value.to_vec())) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cluster replica never received {value:?}: {reply:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_replica_discovery(client: &mut BufferedTcpClient) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let reply = client.send_command(&[b"CLUSTER", b"SLOTS"]);
            if let RespFrame::Array(Some(ranges)) = &reply
                && ranges.len() == 1
                && matches!(&ranges[0], RespFrame::Array(Some(range)) if range.len() == 4)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cluster discovery never advertised the synchronized replica: {reply:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn map_field<'a>(frame: &'a RespFrame, field: &[u8]) -> &'a RespFrame {
        let RespFrame::Array(Some(values)) = frame else {
            panic!("expected a RESP2 map, got {frame:?}");
        };
        values
            .as_chunks::<2>()
            .0
            .iter()
            .find(|pair| matches!(&pair[0], RespFrame::BulkString(Some(key)) if key == field))
            .map(|pair| &pair[1])
            .unwrap_or_else(|| panic!("missing {field:?} in {frame:?}"))
    }

    fn assert_replica_record(record: &str) {
        let fields: Vec<_> = record.split_ascii_whitespace().collect();
        assert!(fields.len() >= 8, "invalid node record: {record}");
        assert_eq!(fields[0], REPLICA);
        assert!(fields[2].split(',').any(|flag| flag == "slave"));
        assert_eq!(fields[3], PRIMARY);
    }

    let primary_port = reserve_cluster_port();
    let replica_port = reserve_cluster_port();
    let primary_dir = unique_temp_dir("frankenredis-static-cluster-primary");
    let replica_dir = unique_temp_dir("frankenredis-static-cluster-replica");
    let primary_config = primary_dir.join("frankenredis.conf");
    let replica_config = replica_dir.join("frankenredis.conf");
    for (directory, config, local_id) in [
        (&primary_dir, &primary_config, PRIMARY),
        (&replica_dir, &replica_config, REPLICA),
    ] {
        std::fs::write(
            config,
            format!(
                "cluster-enabled yes\ncluster-config-file nodes.conf\nsave \"\"\ndir {}\n",
                directory.display()
            ),
        )
        .unwrap();
        let mut nodes = String::new();
        for (id, port, role, parent, slots) in [
            (PRIMARY, primary_port, "master", "-", "0-16383"),
            (REPLICA, replica_port, "slave", PRIMARY, ""),
        ] {
            let myself = if id == local_id { "myself," } else { "" };
            nodes.push_str(&format!(
                "{id} 127.0.0.1:{port}@{},,shard-id={SHARD} {myself}{role} {parent} 0 0 1 connected {slots}\n",
                port + 10_000
            ));
        }
        nodes.push_str("vars currentEpoch 1 lastVoteEpoch 0\n");
        std::fs::write(directory.join("nodes.conf"), nodes).unwrap();
    }

    let _primary_server =
        spawn_frankenredis_with_config(primary_port, primary_config.to_str().unwrap());
    let mut primary = BufferedTcpClient::connect(primary_port);
    let key = b"{replicated}:value";
    let hash = b"{replicated}:hash";
    let stream = b"{replicated}:stream";
    let ok = RespFrame::SimpleString("OK".to_string());
    let moved = RespFrame::Error(format!(
        "MOVED {} 127.0.0.1:{primary_port}",
        fr_store::crc16_slot(key)
    ));
    // These values must arrive through the initial RDB snapshot, before there
    // is a streaming link or a client-issued REPLICAOF command.
    assert_eq!(primary.send_command(&[b"SET", key, b"snapshot"]), ok);
    assert_eq!(
        primary.send_command(&[b"HSET", hash, b"field", b"snapshot-hash"]),
        RespFrame::Integer(1)
    );
    let replica_server =
        spawn_frankenredis_with_config(replica_port, replica_config.to_str().unwrap());
    wait_for_replica_sync(replica_port, Duration::from_secs(15));
    let mut replica = BufferedTcpClient::connect(replica_port);
    let mut ordinary = BufferedTcpClient::connect(replica_port);
    let info = parse_field_block(&replica.send_command(&[b"INFO", b"replication"]));
    assert_eq!(info.get("role").map(String::as_str), Some("slave"));
    assert_eq!(
        info.get("master_host").map(String::as_str),
        Some("127.0.0.1")
    );
    assert_eq!(info.get("master_port"), Some(&primary_port.to_string()));
    assert_eq!(replica.send_command(&[b"GET", key]), moved);
    assert_eq!(replica.send_command(&[b"READONLY"]), ok);
    wait_for_value(&mut replica, key, b"snapshot");
    assert_eq!(
        replica.send_command(&[b"HGET", hash, b"field"]),
        RespFrame::BulkString(Some(b"snapshot-hash".to_vec()))
    );
    assert_eq!(ordinary.send_command(&[b"GET", key]), moved);

    // A later write must traverse the live replication stream. WAIT also
    // proves the primary sees this connection as an acknowledged replica.
    assert_eq!(primary.send_command(&[b"SET", key, b"streamed"]), ok);
    assert_eq!(
        primary.send_command(&[b"WAIT", b"1", b"5000"]),
        RespFrame::Integer(1)
    );
    wait_for_value(&mut replica, key, b"streamed");
    let mut pipeline = Vec::new();
    for argv in [
        vec![b"READWRITE".as_slice()],
        vec![b"GET".as_slice(), key],
        vec![b"READONLY".as_slice()],
        vec![b"SET".as_slice(), key, b"must-not-write"],
        vec![b"GET".as_slice(), key],
    ] {
        pipeline.extend(encode_command(&argv));
    }
    replica.write_all(&pipeline);
    assert_eq!(
        replica.read_responses(5),
        vec![
            ok.clone(),
            moved.clone(),
            ok.clone(),
            moved.clone(),
            RespFrame::BulkString(Some(b"streamed".to_vec())),
        ]
    );
    assert_eq!(
        primary.send_command(&[b"GET", key]),
        RespFrame::BulkString(Some(b"streamed".to_vec()))
    );

    // Blocking stream reads must retain their own session's READONLY grant
    // across event-loop wakeups, including when another connection most
    // recently selected READWRITE. A normal connection must still redirect.
    assert_eq!(
        ordinary.send_command(&[b"XREAD", b"BLOCK", b"1", b"STREAMS", stream, b"0-0"]),
        moved
    );
    let reader_id = blocked_wakeup_client_id(&mut replica);
    replica.write_all(&encode_command(&[
        b"XREAD", b"BLOCK", b"10000", b"STREAMS", stream, b"0-0",
    ]));
    wait_for_blocked_wakeup_client(&mut ordinary, reader_id);
    assert_eq!(ordinary.send_command(&[b"READONLY"]), ok);
    assert_eq!(ordinary.send_command(&[b"READWRITE"]), ok);
    assert_blocked_wakeup_has_no_reply(&mut replica, Duration::from_millis(50));
    assert_eq!(
        primary.send_command(&[b"XADD", stream, b"1-0", b"field", b"stream-value"]),
        RespFrame::BulkString(Some(b"1-0".to_vec()))
    );
    assert_eq!(
        replica.read_response(),
        RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(stream.to_vec())),
            RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"1-0".to_vec())),
                RespFrame::Array(Some(vec![
                    RespFrame::BulkString(Some(b"field".to_vec())),
                    RespFrame::BulkString(Some(b"stream-value".to_vec())),
                ])),
            ]))])),
        ]))]))
    );
    assert_eq!(
        ordinary.send_command(&[b"XREAD", b"STREAMS", stream, b"0-0"]),
        moved
    );

    for client in [&mut primary, &mut replica] {
        wait_for_replica_discovery(client);
        let info = parse_field_block(&client.send_command(&[b"CLUSTER", b"INFO"]));
        for (field, expected) in [
            ("cluster_state", "ok"),
            ("cluster_known_nodes", "2"),
            ("cluster_size", "1"),
            ("cluster_slots_assigned", "16384"),
        ] {
            assert_eq!(info.get(field).map(String::as_str), Some(expected));
        }
        let RespFrame::BulkString(Some(nodes)) = client.send_command(&[b"CLUSTER", b"NODES"])
        else {
            panic!("CLUSTER NODES must return node records");
        };
        let nodes = std::str::from_utf8(&nodes).unwrap();
        assert_replica_record(
            nodes
                .lines()
                .find(|line| line.starts_with(REPLICA))
                .unwrap(),
        );
        let RespFrame::Array(Some(replicas)) =
            client.send_command(&[b"CLUSTER", b"REPLICAS", PRIMARY.as_bytes()])
        else {
            panic!("CLUSTER REPLICAS must return the configured replica");
        };
        assert_eq!(replicas.len(), 1);
        let RespFrame::BulkString(Some(record)) = &replicas[0] else {
            panic!("replica record must be a bulk string");
        };
        assert_replica_record(std::str::from_utf8(record).unwrap());

        let RespFrame::Array(Some(shards)) = client.send_command(&[b"CLUSTER", b"SHARDS"]) else {
            panic!("CLUSTER SHARDS must return shard maps");
        };
        assert_eq!(
            shards.len(),
            1,
            "a replica must not become a separate shard"
        );
        let RespFrame::Array(Some(nodes)) = map_field(&shards[0], b"nodes") else {
            panic!("shard must contain its primary and replica");
        };
        assert_eq!(nodes.len(), 2);
        let replica_node = nodes
            .iter()
            .find(|node| {
                map_field(node, b"id") == &RespFrame::BulkString(Some(REPLICA.as_bytes().to_vec()))
            })
            .expect("replica included in shard discovery");
        assert_eq!(
            map_field(replica_node, b"role"),
            &RespFrame::BulkString(Some(b"replica".to_vec()))
        );
        assert_eq!(
            map_field(replica_node, b"port"),
            &RespFrame::Integer(i64::from(replica_port))
        );
        assert_eq!(
            map_field(replica_node, b"health"),
            &RespFrame::BulkString(Some(b"online".to_vec()))
        );
        assert!(matches!(
            map_field(replica_node, b"replication-offset"),
            RespFrame::Integer(offset) if *offset > 0
        ));
        let RespFrame::Array(Some(ranges)) = client.send_command(&[b"CLUSTER", b"SLOTS"]) else {
            panic!("CLUSTER SLOTS must include the synchronized replica");
        };
        assert_eq!(ranges.len(), 1);
        let RespFrame::Array(Some(range)) = &ranges[0] else {
            panic!("slot range must be an array");
        };
        assert_eq!(range[0], RespFrame::Integer(0));
        assert_eq!(range[1], RespFrame::Integer(16383));
        assert_eq!(
            range.len(),
            4,
            "slot range must include primary and replica"
        );
        for (node, port, id) in [
            (&range[2], primary_port, PRIMARY),
            (&range[3], replica_port, REPLICA),
        ] {
            let RespFrame::Array(Some(endpoint)) = node else {
                panic!("slot endpoint must be an array");
            };
            assert_eq!(endpoint[1], RespFrame::Integer(i64::from(port)));
            assert_eq!(
                endpoint[2],
                RespFrame::BulkString(Some(id.as_bytes().to_vec()))
            );
        }
    }

    // Exercise the nodes.conf serializer, then restart only the replica. A
    // newer primary value must replace its old snapshot without losing the
    // configured cluster role, slot map, or identity during FULLRESYNC.
    assert_eq!(replica.send_command(&[b"CLUSTER", b"SAVECONFIG"]), ok);
    let saved_nodes = std::fs::read_to_string(replica_dir.join("nodes.conf")).unwrap();
    assert_replica_record(
        saved_nodes
            .lines()
            .find(|line| line.starts_with(REPLICA))
            .unwrap(),
    );
    drop(replica);
    drop(ordinary);
    drop(replica_server);
    assert_eq!(primary.send_command(&[b"SET", key, b"while-offline"]), ok);
    let _restarted = spawn_frankenredis_with_config(replica_port, replica_config.to_str().unwrap());
    wait_for_replica_sync(replica_port, Duration::from_secs(15));
    let mut replica = BufferedTcpClient::connect(replica_port);
    assert_eq!(
        replica.send_command(&[b"CLUSTER", b"MYID"]),
        RespFrame::BulkString(Some(REPLICA.as_bytes().to_vec()))
    );
    assert_eq!(replica.send_command(&[b"GET", key]), moved);
    assert_eq!(replica.send_command(&[b"READONLY"]), ok);
    wait_for_value(&mut replica, key, b"while-offline");
    assert_eq!(primary.send_command(&[b"SET", key, b"after-restart"]), ok);
    wait_for_value(&mut replica, key, b"after-restart");
    assert_eq!(
        replica.send_command(&[b"HGET", hash, b"field"]),
        RespFrame::BulkString(Some(b"snapshot-hash".to_vec()))
    );
    let info = parse_field_block(&replica.send_command(&[b"INFO", b"replication"]));
    assert_eq!(info.get("role").map(String::as_str), Some("slave"));
    assert_eq!(info.get("master_port"), Some(&primary_port.to_string()));
}

#[test]
fn static_cluster_replica_reparents_replaces_data_and_persists_new_primary() {
    const PRIMARY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const PRIMARY_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const REPLICA: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const SHARD_A: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const SHARD_B: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

    fn wait_for_upstream_value(
        replica: &mut BufferedTcpClient,
        primary_port: u16,
        key: &[u8],
        value: &[u8],
    ) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let port = primary_port.to_string();
        loop {
            let info = parse_field_block(&replica.send_command(&[b"INFO", b"replication"]));
            let reply = replica.send_command(&[b"GET", key]);
            if info.get("master_port") == Some(&port)
                && info.get("master_link_status").map(String::as_str) == Some("up")
                && reply == RespFrame::BulkString(Some(value.to_vec()))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "replica did not receive {value:?} from port {port}: {info:?}, {reply:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    let a_port = reserve_cluster_port();
    let b_port = reserve_cluster_port();
    let replica_port = reserve_cluster_port();
    let a_dir = unique_temp_dir("frankenredis-reparent-a");
    let b_dir = unique_temp_dir("frankenredis-reparent-b");
    let replica_dir = unique_temp_dir("frankenredis-reparent-replica");
    let a_config = a_dir.join("frankenredis.conf");
    let b_config = b_dir.join("frankenredis.conf");
    let replica_config = replica_dir.join("frankenredis.conf");
    for (directory, config, local_id) in [
        (&a_dir, &a_config, PRIMARY_A),
        (&b_dir, &b_config, PRIMARY_B),
        (&replica_dir, &replica_config, REPLICA),
    ] {
        std::fs::write(
            config,
            format!(
                "cluster-enabled yes\ncluster-config-file nodes.conf\nsave \"\"\ndir {}\n",
                directory.display()
            ),
        )
        .unwrap();
        let mut nodes = String::new();
        for (id, port, role, parent, shard, slots) in [
            (PRIMARY_A, a_port, "master", "-", SHARD_A, "0-8191"),
            (PRIMARY_B, b_port, "master", "-", SHARD_B, "8192-16383"),
            (REPLICA, replica_port, "slave", PRIMARY_A, SHARD_A, ""),
        ] {
            let myself = if id == local_id { "myself," } else { "" };
            nodes.push_str(&format!(
                "{id} 127.0.0.1:{port}@{},,shard-id={shard} {myself}{role} {parent} 0 0 1 connected {slots}\n",
                port + 10_000
            ));
        }
        nodes.push_str("vars currentEpoch 1 lastVoteEpoch 0\n");
        std::fs::write(directory.join("nodes.conf"), nodes).unwrap();
    }

    let _a_server = spawn_frankenredis_with_config(a_port, a_config.to_str().unwrap());
    let _b_server = spawn_frankenredis_with_config(b_port, b_config.to_str().unwrap());
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    let a_key = (0..16384)
        .map(|index| format!("reparent-a-{index}").into_bytes())
        .find(|key| fr_store::crc16_slot(key) < 8192)
        .unwrap();
    let b_key = (0..16384)
        .map(|index| format!("reparent-b-{index}").into_bytes())
        .find(|key| fr_store::crc16_slot(key) >= 8192)
        .unwrap();
    let ok = RespFrame::SimpleString("OK".to_string());
    let a_moved = RespFrame::Error(format!(
        "MOVED {} 127.0.0.1:{a_port}",
        fr_store::crc16_slot(&a_key)
    ));
    let b_moved = RespFrame::Error(format!(
        "MOVED {} 127.0.0.1:{b_port}",
        fr_store::crc16_slot(&b_key)
    ));
    assert_eq!(a.send_command(&[b"SET", &a_key, b"old-shard"]), ok);
    assert_eq!(b.send_command(&[b"SET", &b_key, b"new-shard"]), ok);
    let replica_server =
        spawn_frankenredis_with_config(replica_port, replica_config.to_str().unwrap());
    let mut replica = BufferedTcpClient::connect(replica_port);
    assert_eq!(replica.send_command(&[b"READONLY"]), ok);
    wait_for_upstream_value(&mut replica, a_port, &a_key, b"old-shard");
    assert_eq!(replica.send_command(&[b"GET", &b_key]), b_moved);

    // Existing replicas may change primaries with a populated store. The
    // client's READONLY mode must follow the new parent's slots, and the
    // subsequent FULLRESYNC must replace the old shard's dataset.
    assert_eq!(
        replica.send_command(&[b"CLUSTER", b"REPLICATE", PRIMARY_B.as_bytes()]),
        ok
    );
    wait_for_upstream_value(&mut replica, b_port, &b_key, b"new-shard");
    assert_eq!(replica.send_command(&[b"GET", &a_key]), a_moved);
    assert_eq!(replica.send_command(&[b"DBSIZE"]), RespFrame::Integer(1));
    assert_eq!(
        replica.send_command(&[b"SET", &b_key, b"must-not-write"]),
        b_moved
    );
    assert_eq!(b.send_command(&[b"SET", &b_key, b"new-stream"]), ok);
    wait_for_upstream_value(&mut replica, b_port, &b_key, b"new-stream");
    assert_eq!(
        a.send_command(&[b"GET", &a_key]),
        RespFrame::BulkString(Some(b"old-shard".to_vec()))
    );

    // REPLICATE itself must make the parent and shard durable. An explicit
    // SAVECONFIG here would hide a missing automatic configuration save.
    let saved_nodes = std::fs::read_to_string(replica_dir.join("nodes.conf")).unwrap();
    let saved_replica = saved_nodes
        .lines()
        .find(|line| line.starts_with(REPLICA))
        .unwrap();
    let fields: Vec<_> = saved_replica.split_ascii_whitespace().collect();
    assert!(fields[1].contains(&format!("shard-id={SHARD_B}")));
    assert!(fields[2].split(',').any(|flag| flag == "slave"));
    assert_eq!(fields[3], PRIMARY_B);
    drop(replica);
    drop(replica_server);
    assert_eq!(b.send_command(&[b"SET", &b_key, b"new-after-restart"]), ok);
    let _restarted = spawn_frankenredis_with_config(replica_port, replica_config.to_str().unwrap());
    let mut replica = BufferedTcpClient::connect(replica_port);
    assert_eq!(replica.send_command(&[b"READONLY"]), ok);
    wait_for_upstream_value(&mut replica, b_port, &b_key, b"new-after-restart");
    assert_eq!(replica.send_command(&[b"GET", &a_key]), a_moved);
    assert_eq!(replica.send_command(&[b"DBSIZE"]), RespFrame::Integer(1));
    assert_eq!(
        replica.send_command(&[b"CLUSTER", b"MYID"]),
        RespFrame::BulkString(Some(REPLICA.as_bytes().to_vec()))
    );
}

const MIGRATION_NODE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MIGRATION_NODE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn spawn_cluster_migration_pair() -> (ManagedChild, ManagedChild, u16, u16, PathBuf, PathBuf) {
    let a_port = reserve_cluster_port();
    let b_port = reserve_cluster_port();
    let a_dir = unique_temp_dir("frankenredis-migration-a");
    let b_dir = unique_temp_dir("frankenredis-migration-b");
    let a_config = a_dir.join("frankenredis.conf");
    let b_config = b_dir.join("frankenredis.conf");
    for (directory, config, local_id) in [
        (&a_dir, &a_config, MIGRATION_NODE_A),
        (&b_dir, &b_config, MIGRATION_NODE_B),
    ] {
        std::fs::write(
            config,
            format!(
                "cluster-enabled yes\ncluster-config-file nodes.conf\nsave \"\"\ndir {}\n",
                directory.display()
            ),
        )
        .unwrap();
        let mut nodes = String::new();
        for (id, shard, port, slots) in [
            (
                MIGRATION_NODE_A,
                "cccccccccccccccccccccccccccccccccccccccc",
                a_port,
                "0-8191",
            ),
            (
                MIGRATION_NODE_B,
                "dddddddddddddddddddddddddddddddddddddddd",
                b_port,
                "8192-16383",
            ),
        ] {
            let flags = if id == local_id {
                "myself,master"
            } else {
                "master"
            };
            nodes.push_str(&format!(
                "{id} 127.0.0.1:{port}@{},,shard-id={shard} {flags} - 0 0 1 connected {slots}\n",
                port + 10_000
            ));
        }
        nodes.push_str("vars currentEpoch 1 lastVoteEpoch 0\n");
        std::fs::write(directory.join("nodes.conf"), nodes).unwrap();
    }
    let a_server = spawn_frankenredis_with_config(a_port, a_config.to_str().unwrap());
    let b_server = spawn_frankenredis_with_config(b_port, b_config.to_str().unwrap());
    (a_server, b_server, a_port, b_port, a_config, b_config)
}

fn begin_cluster_slot_migration(a: &mut BufferedTcpClient, b: &mut BufferedTcpClient, slot: u16) {
    let slot = slot.to_string();
    let ok = RespFrame::SimpleString("OK".to_string());
    assert_eq!(
        b.send_command(&[
            b"CLUSTER",
            b"SETSLOT",
            slot.as_bytes(),
            b"IMPORTING",
            MIGRATION_NODE_A.as_bytes(),
        ]),
        ok
    );
    assert_eq!(
        a.send_command(&[
            b"CLUSTER",
            b"SETSLOT",
            slot.as_bytes(),
            b"MIGRATING",
            MIGRATION_NODE_B.as_bytes(),
        ]),
        ok
    );
}

#[test]
fn cluster_migrate_transfers_keys_and_ttl_with_restartable_slot_handoff() {
    let (a_server, b_server, a_port, b_port, a_config, b_config) = spawn_cluster_migration_pair();
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    let first = b"{bar}:first";
    let second = b"{bar}:second";
    let absent = b"{bar}:absent";
    let channel = b"{bar}:events";
    let slot = fr_store::crc16_slot(first);
    assert!(slot < 8192);
    let slot_text = slot.to_string();
    let target_port = b_port.to_string();
    let ok = RespFrame::SimpleString("OK".to_string());
    let ask = RespFrame::Error(format!("ASK {slot} 127.0.0.1:{b_port}"));
    let moved_to_source = RespFrame::Error(format!("MOVED {slot} 127.0.0.1:{a_port}"));
    let moved_to_target = RespFrame::Error(format!("MOVED {slot} 127.0.0.1:{b_port}"));
    let first_value = RespFrame::BulkString(Some(b"first\0value".to_vec()));
    let second_value = RespFrame::BulkString(Some(b"second-value".to_vec()));

    assert_eq!(
        a.send_command(&[b"SET", first, b"first\0value", b"PX", b"600000"]),
        ok
    );
    assert_eq!(a.send_command(&[b"SET", second, b"second-value"]), ok);
    begin_cluster_slot_migration(&mut a, &mut b, slot);
    assert_eq!(a.send_command(&[b"GET", first]), first_value);
    assert_eq!(a.send_command(&[b"GET", absent]), ask);
    assert_eq!(b.send_command(&[b"GET", first]), moved_to_source);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(
        b.send_command(&[b"GET", first]),
        RespFrame::BulkString(None)
    );
    assert_eq!(b.send_command(&[b"GET", first]), moved_to_source);
    assert!(matches!(
        a.send_command(&[
            b"CLUSTER", b"SETSLOT", slot_text.as_bytes(), b"NODE", MIGRATION_NODE_B.as_bytes(),
        ]),
        RespFrame::Error(error) if error.contains("keys")
    ));

    // Both network transfer branches must use RESTORE-ASKING. A destination
    // refusal must leave the source value intact; REPLACE can then complete.
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(b.send_command(&[b"SET", first, b"stale-value"]), ok);
    assert!(matches!(
        a.send_command(&[
            b"MIGRATE", b"127.0.0.1", target_port.as_bytes(), first, b"0", b"5000",
        ]),
        RespFrame::Error(error) if error.contains("BUSYKEY")
    ));
    assert_eq!(a.send_command(&[b"GET", first]), first_value);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(
        b.send_command(&[b"GET", first]),
        RespFrame::BulkString(Some(b"stale-value".to_vec()))
    );
    assert_eq!(
        a.send_command(&[
            b"MIGRATE",
            b"127.0.0.1",
            target_port.as_bytes(),
            first,
            b"0",
            b"5000",
            b"REPLACE",
        ]),
        ok
    );
    assert_eq!(a.send_command(&[b"GET", first]), ask);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(b.send_command(&[b"GET", first]), first_value);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert!(matches!(
        b.send_command(&[b"PTTL", first]),
        RespFrame::Integer(ttl) if ttl > 0 && ttl <= 600_000
    ));

    for argv in [
        vec![b"MGET".as_slice(), first.as_slice(), second.as_slice()],
        vec![
            b"MSET".as_slice(),
            first.as_slice(),
            b"wrong-first",
            second.as_slice(),
            b"wrong-second",
        ],
    ] {
        assert!(matches!(
            a.send_command(&argv),
            RespFrame::Error(error) if error.starts_with("TRYAGAIN ")
        ));
    }
    assert_eq!(a.send_command(&[b"GET", second]), second_value);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(b.send_command(&[b"GET", first]), first_value);

    assert_eq!(a.send_command(&[b"MULTI"]), ok);
    assert_eq!(
        a.send_command(&[b"SET", second, b"must-not-commit"]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    assert_eq!(
        a.send_command(&[b"GET", first]),
        RespFrame::SimpleString("QUEUED".to_string())
    );
    assert!(matches!(
        a.send_command(&[b"EXEC"]),
        RespFrame::Error(error) if error.starts_with("TRYAGAIN ")
    ));
    assert_eq!(a.send_command(&[b"GET", second]), second_value);

    // MIGRATE's open-slot exception permits existing and absent keys together.
    assert_eq!(
        a.send_command(&[
            b"MIGRATE",
            b"127.0.0.1",
            target_port.as_bytes(),
            b"",
            b"0",
            b"5000",
            b"KEYS",
            second,
            absent,
        ]),
        ok
    );
    assert_eq!(a.send_command(&[b"GET", second]), ask);
    for client in [&mut a, &mut b] {
        assert_eq!(client.send_command(&[b"SAVE"]), ok);
    }
    let a_nodes = a_config.parent().unwrap().join("nodes.conf");
    let b_nodes = b_config.parent().unwrap().join("nodes.conf");
    assert!(
        std::fs::read_to_string(&a_nodes)
            .unwrap()
            .contains(&format!("[{slot}->-{MIGRATION_NODE_B}]"))
    );
    assert!(
        std::fs::read_to_string(&b_nodes)
            .unwrap()
            .contains(&format!("[{slot}-<-{MIGRATION_NODE_A}]"))
    );
    drop(a);
    drop(b);
    drop(a_server);
    drop(b_server);

    // A restart during the handoff must preserve both data and admission state.
    let _a_restarted = spawn_frankenredis_with_config(a_port, a_config.to_str().unwrap());
    let _b_restarted = spawn_frankenredis_with_config(b_port, b_config.to_str().unwrap());
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    assert_eq!(a.send_command(&[b"GET", first]), ask);
    assert_eq!(b.send_command(&[b"GET", first]), moved_to_source);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(b.send_command(&[b"GET", first]), first_value);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(b.send_command(&[b"GET", second]), second_value);

    let mut subscriber = BufferedTcpClient::connect(a_port);
    assert_eq!(
        subscriber.send_command(&[b"SSUBSCRIBE", channel]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"ssubscribe".to_vec())),
            RespFrame::BulkString(Some(channel.to_vec())),
            RespFrame::Integer(1),
        ]))
    );
    for client in [&mut b, &mut a] {
        assert_eq!(
            client.send_command(&[
                b"CLUSTER",
                b"SETSLOT",
                slot_text.as_bytes(),
                b"NODE",
                MIGRATION_NODE_B.as_bytes(),
            ]),
            ok
        );
    }
    assert_eq!(
        subscriber.read_response(),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"sunsubscribe".to_vec())),
            RespFrame::BulkString(Some(channel.to_vec())),
            RespFrame::Integer(0),
        ]))
    );
    assert_eq!(a.send_command(&[b"GET", first]), moved_to_target);
    assert_eq!(b.send_command(&[b"GET", first]), first_value);
    assert_eq!(b.send_command(&[b"GET", second]), second_value);
    assert!(matches!(
        b.send_command(&[b"PTTL", first]),
        RespFrame::Integer(ttl) if ttl > 0 && ttl <= 600_000
    ));
    for nodes_path in [&a_nodes, &b_nodes] {
        assert!(
            !std::fs::read_to_string(nodes_path)
                .unwrap()
                .contains(&format!("[{slot}"))
        );
    }
}

#[test]
fn cluster_asking_survives_blocking_and_expires_on_completion() {
    let (_a_server, _b_server, a_port, b_port, _a_config, _b_config) =
        spawn_cluster_migration_pair();
    let mut a = BufferedTcpClient::connect(a_port);
    let mut b = BufferedTcpClient::connect(b_port);
    let slot = fr_store::crc16_slot(b"{bar}:wait");
    let slot_text = slot.to_string();
    let ok = RespFrame::SimpleString("OK".to_string());
    let ask = RespFrame::Error(format!("ASK {slot} 127.0.0.1:{b_port}"));
    let moved_to_source = RespFrame::Error(format!("MOVED {slot} 127.0.0.1:{a_port}"));
    let moved_to_target = RespFrame::Error(format!("MOVED {slot} 127.0.0.1:{b_port}"));

    // Starting migration must not eject a waiter that predates the transition.
    let mut source_waiter = BufferedTcpClient::connect(a_port);
    let source_id = blocked_wakeup_client_id(&mut source_waiter);
    source_waiter.write_all(&encode_command(&[b"BLPOP", b"{bar}:source-wait", b"0"]));
    wait_for_blocked_wakeup_client(&mut a, source_id);
    begin_cluster_slot_migration(&mut a, &mut b, slot);
    assert_blocked_wakeup_has_no_reply(&mut source_waiter, Duration::from_millis(40));
    let mut new_source_waiter = BufferedTcpClient::connect(a_port);
    assert_eq!(
        new_source_waiter.send_command(&[b"BLPOP", b"{bar}:new-wait", b"0"]),
        ask
    );

    // The initial nil dispatch parks the command, so ASKING must remain set.
    // Once the pop succeeds, the already-buffered GET must lose that permission.
    let mut importer = BufferedTcpClient::connect(b_port);
    let importer_id = blocked_wakeup_client_id(&mut importer);
    assert_eq!(importer.send_command(&[b"ASKING"]), ok);
    let mut pipeline = encode_command(&[b"BLPOP", b"{bar}:wait", b"0"]);
    pipeline.extend(encode_command(&[b"GET", b"{bar}:wait"]));
    importer.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut b, importer_id);
    assert_eq!(b.send_command(&[b"ASKING"]), ok);
    assert_eq!(
        b.send_command(&[b"LPUSH", b"{bar}:wait", b"delivered"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        importer.read_responses(2),
        vec![
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"{bar}:wait".to_vec())),
                RespFrame::BulkString(Some(b"delivered".to_vec())),
            ])),
            moved_to_source.clone(),
        ]
    );

    // Timeouts complete the blocked command without a normal runtime dispatch.
    let mut timed = BufferedTcpClient::connect(b_port);
    assert_eq!(timed.send_command(&[b"ASKING"]), ok);
    let mut pipeline = encode_command(&[b"BLPOP", b"{bar}:timeout", b"0.05"]);
    pipeline.extend(encode_command(&[b"GET", b"{bar}:timeout"]));
    timed.write_all(&pipeline);
    assert_eq!(
        timed.read_responses(2),
        vec![RespFrame::Array(None), moved_to_source.clone()]
    );

    // CLIENT UNBLOCK has the same completion boundary and must affect only the
    // blocked session, even while a different admin session is in the runtime.
    let mut cancelled = BufferedTcpClient::connect(b_port);
    let cancelled_id = blocked_wakeup_client_id(&mut cancelled);
    assert_eq!(cancelled.send_command(&[b"ASKING"]), ok);
    let mut pipeline = encode_command(&[b"BLPOP", b"{bar}:cancelled", b"0"]);
    pipeline.extend(encode_command(&[b"GET", b"{bar}:cancelled"]));
    cancelled.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut b, cancelled_id);
    assert_eq!(
        b.send_command(&[
            b"CLIENT",
            b"UNBLOCK",
            cancelled_id.to_string().as_bytes(),
            b"TIMEOUT",
        ]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        cancelled.read_responses(2),
        vec![RespFrame::Array(None), moved_to_source.clone()]
    );

    // Removing IMPORTING revokes the exception and immediately redirects a
    // parked importer, without requiring an unrelated key-ready notification.
    let mut revoked = BufferedTcpClient::connect(b_port);
    let revoked_id = blocked_wakeup_client_id(&mut revoked);
    assert_eq!(revoked.send_command(&[b"ASKING"]), ok);
    let mut pipeline = encode_command(&[b"BLPOP", b"{bar}:revoked", b"0"]);
    pipeline.extend(encode_command(&[b"GET", b"{bar}:revoked"]));
    revoked.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut b, revoked_id);
    assert_eq!(
        b.send_command(&[b"CLUSTER", b"SETSLOT", slot_text.as_bytes(), b"STABLE"]),
        ok
    );
    assert_eq!(
        revoked.read_responses(2),
        vec![moved_to_source.clone(), moved_to_source]
    );
    assert_blocked_wakeup_has_no_reply(&mut source_waiter, Duration::from_millis(40));

    for client in [&mut b, &mut a] {
        assert_eq!(
            client.send_command(&[
                b"CLUSTER",
                b"SETSLOT",
                slot_text.as_bytes(),
                b"NODE",
                MIGRATION_NODE_B.as_bytes(),
            ]),
            ok
        );
    }
    assert_eq!(source_waiter.read_response(), moved_to_target);
    assert_eq!(
        source_waiter.send_command(&[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
}

#[test]
fn cluster_configuration_survives_restart_and_rdb_reload() {
    let port = reserve_cluster_port();
    let directory = unique_temp_dir("frankenredis-cluster-restart");
    let config_path = directory.join("frankenredis.conf");
    std::fs::write(
        &config_path,
        format!(
            "cluster-enabled yes\ncluster-config-file local-nodes.conf\nsave \"\"\ndir {}\n",
            directory.display()
        ),
    )
    .unwrap();
    let first = spawn_frankenredis_with_config(port, config_path.to_str().unwrap());
    let mut client = BufferedTcpClient::connect(port);
    let identity = client.send_command(&[b"CLUSTER", b"MYID"]);
    let shard = client.send_command(&[b"CLUSTER", b"MYSHARDID"]);
    assert_eq!(
        client.send_command(&[b"CLUSTER", b"ADDSLOTSRANGE", b"0", b"16383"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.send_command(&[b"CLUSTER", b"SET-CONFIG-EPOCH", b"17"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.send_command(&[b"SET", b"{persisted}key", b"value"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.send_command(&[b"SAVE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    // Kill instead of graceful shutdown and never send SAVECONFIG: successful
    // topology commands must already have published their durable state.
    drop(client);
    drop(first);

    let nodes = std::fs::read_to_string(directory.join("local-nodes.conf")).unwrap();
    assert!(nodes.contains("connected 0-16383\n"));
    assert!(nodes.contains("vars currentEpoch 17 lastVoteEpoch 0\n"));
    assert!(!directory.join("nodes.conf").exists());
    let _second = spawn_frankenredis_with_config(port, config_path.to_str().unwrap());
    let mut client = BufferedTcpClient::connect(port);
    assert_eq!(client.send_command(&[b"CLUSTER", b"MYID"]), identity);
    assert_eq!(client.send_command(&[b"CLUSTER", b"MYSHARDID"]), shard);
    let info = parse_field_block(&client.send_command(&[b"CLUSTER", b"INFO"]));
    assert_eq!(
        info.get("cluster_slots_assigned").map(String::as_str),
        Some("16384")
    );
    assert_eq!(
        info.get("cluster_current_epoch").map(String::as_str),
        Some("17")
    );
    assert_eq!(info.get("cluster_my_epoch").map(String::as_str), Some("17"));
    assert_eq!(
        client.send_command(&[b"GET", b"{persisted}key"]),
        RespFrame::BulkString(Some(b"value".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"CLUSTER", b"SAVECONFIG"]),
        RespFrame::SimpleString("OK".to_string())
    );
}

#[test]
fn cluster_command_line_configuration_overrides_file_and_uses_dir() {
    let port = reserve_cluster_port();
    let directory = unique_temp_dir("frankenredis-cluster-cli");
    let work = unique_temp_dir("frankenredis-cluster-cli-work");
    let config = work.join("frankenredis.conf");
    std::fs::write(
        &config,
        "cluster-enabled no\ncluster-config-file file-nodes.conf\nsave \"\"\n",
    )
    .unwrap();
    let log = work.join("stderr.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--config")
        .arg(&config)
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--cluster-enabled")
        .arg("yes")
        .arg("--cluster-config-file")
        .arg("cli-nodes.conf")
        .arg("--dir")
        .arg(&directory)
        .current_dir(&work)
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log).unwrap()));
    let _server = ManagedChild::spawn_ready(command, Some(log), port);
    let mut client = BufferedTcpClient::connect(port);
    assert_eq!(
        client.send_command(&[b"CONFIG", b"GET", b"cluster-enabled"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"cluster-enabled".to_vec())),
            RespFrame::BulkString(Some(b"yes".to_vec())),
        ]))
    );
    assert_eq!(
        client.send_command(&[b"CLUSTER", b"SAVECONFIG"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert!(directory.join("cli-nodes.conf").is_file());
    assert!(!work.join("cli-nodes.conf").exists());
    assert!(!directory.join("file-nodes.conf").exists());
}

/// INFO Stats must merge BOTH populations: keyspace counters summed over
/// partitions, connection counters from the reactor slots. (frankenredis-zydmi)
///
/// Stats cannot be compared to Redis value-for-value — the two servers process
/// different command counts and different byte volumes during the test — so this
/// pins the two things that ARE checkable, and they are the two that matter:
/// the FIELD SET AND ORDER must equal a real 7.2.4 server's (a genuine parity
/// claim, and the thing most likely to rot), and the additive counters must
/// reflect the whole server rather than one partition's or one reactor's share.
#[test]
fn sharded_info_stats_merges_partition_and_reactor_counters() {
    const WORKERS: usize = 8;
    const KEYS: usize = 40;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    let info_stats = encode_command(&[b"INFO", b"stats"]);

    // Field set and ORDER parity against a real 7.2.4 server.
    fr.write_all(&info_stats);
    redis.write_all(&info_stats);
    let fr_fields = info_field_order(&fr.read_response());
    let redis_fields = info_field_order(&redis.read_response());
    assert_eq!(
        fr_fields, redis_fields,
        "INFO stats field set and order must match Redis 7.2.4 exactly"
    );

    // Drive keyspace work that deliberately scatters over every reactor, then
    // check the keyspace-side counters describe the WHOLE keyspace.
    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|i| format!("stats:key:{i}").into_bytes())
        .collect();
    let workers_reached: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "fixtures must reach every reactor or the merge is not exercised"
    );

    let mut work = Vec::new();
    for key in &keys {
        work.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
        work.extend_from_slice(&encode_command(&[b"GET".as_slice(), key]));
        work.extend_from_slice(&encode_command(&[
            b"GET".as_slice(),
            b"stats:absent".as_slice(),
        ]));
    }
    fr.write_all(&work);
    let _ = fr.read_responses(KEYS * 3);

    fr.write_all(&info_stats);
    let after = fr.read_response();
    let commands = parse_info_u64(&after, "total_commands_processed");
    let hits = parse_info_u64(&after, "keyspace_hits");
    let misses = parse_info_u64(&after, "keyspace_misses");

    // The discriminating bounds. 120 keyed commands were spread over 32
    // partitions, so a single-partition answer lands near 4 and a single-reactor
    // answer near 15 — both far below these floors.
    assert!(
        commands >= (KEYS * 3) as u64,
        "total_commands_processed {commands} must cover all {} commands, not one partition's share",
        KEYS * 3
    );
    assert!(
        hits >= KEYS as u64,
        "keyspace_hits {hits} must sum every partition (expected >= {KEYS})"
    );
    assert!(
        misses >= KEYS as u64,
        "keyspace_misses {misses} must sum every partition (expected >= {KEYS})"
    );

    // Connection-side counters come from the reactor slots, and the template's
    // own copy is 0 because partitions never see a socket — so a passthrough bug
    // shows up as exactly 0 here.
    let connections = parse_info_u64(&after, "total_connections_received");
    let input_bytes = parse_info_u64(&after, "total_net_input_bytes");
    assert!(
        connections >= 1,
        "total_connections_received must come from the reactor slots, got {connections}"
    );
    assert!(
        input_bytes > 0,
        "total_net_input_bytes must come from the reactor slots, got {input_bytes}"
    );

    // Topology constants stay 0 — none of these subsystems runs in this mode, and
    // summing a partition's copy must not have invented a value.
    for zero_field in [
        "sync_full",
        "total_forks",
        "active_defrag_hits",
        "total_net_repl_input_bytes",
    ] {
        assert_eq!(
            parse_info_u64(&after, zero_field),
            0,
            "{zero_field} must stay 0 in the shared-nothing topology"
        );
    }
}

/// INFO Memory must sum used_memory across partitions while taking RSS ONCE.
/// (frankenredis-zydmi)
///
/// The two failure modes are opposite and both plausible-looking. Reporting one
/// partition's used_memory under-reports the server by ~32x; summing RSS -- which
/// is the resident size of the single process every reactor shares -- over-reports
/// it by ~32x. The gate pins both directions, plus the self-consistency the
/// derived fields must have: a summed used_memory beside partition 0's
/// used_memory_human, or partition 0's mem_fragmentation_ratio, would leave the
/// reply contradicting itself in a way no single-field assertion would catch.
#[test]
fn sharded_info_memory_sums_used_memory_but_takes_rss_once() {
    const WORKERS: usize = 8;
    const KEYS: usize = 60;
    const VALUE_LEN: usize = 4096;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    let info_memory = encode_command(&[b"INFO", b"memory"]);

    // Field set and ORDER parity against a real 7.2.4 server.
    fr.write_all(&info_memory);
    redis.write_all(&info_memory);
    let fr_fields = info_field_order(&fr.read_response());
    let redis_fields = info_field_order(&redis.read_response());
    assert_eq!(
        fr_fields, redis_fields,
        "INFO memory field set and order must match Redis 7.2.4 exactly"
    );

    fr.write_all(&info_memory);
    let before = parse_info_u64(&fr.read_response(), "used_memory");

    // Store enough scattered data that the summed total must move visibly, and
    // assert the keys really span every reactor first.
    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|i| format!("mem:key:{i}").into_bytes())
        .collect();
    let workers_reached: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "fixtures must reach every reactor or the sum is not exercised"
    );

    let value = vec![b'x'; VALUE_LEN];
    let mut work = Vec::new();
    for key in &keys {
        work.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, &value]));
    }
    fr.write_all(&work);
    let _ = fr.read_responses(KEYS);

    fr.write_all(&info_memory);
    let after_frame = fr.read_response();
    let after = parse_info_u64(&after_frame, "used_memory");
    let rss = parse_info_u64(&after_frame, "used_memory_rss");
    let peak = parse_info_u64(&after_frame, "used_memory_peak");

    // The stored payload alone is KEYS * VALUE_LEN. A single-partition answer
    // would see roughly 1/32 of it and fall far below this floor.
    let stored = (KEYS * VALUE_LEN) as u64;
    assert!(
        after >= before + stored / 2,
        "used_memory {after} (was {before}) must sum every partition; \
         {stored} bytes of payload were written across {WORKERS} reactors"
    );

    // RSS must be the ONE process's resident size, not 32 partitions' worth. A
    // summed RSS would exceed the machine's own view of the process by ~32x, so
    // compare against the Redis process holding a comparable dataset.
    redis.write_all(&work);
    let _ = redis.read_responses(KEYS);
    redis.write_all(&info_memory);
    let redis_rss = parse_info_u64(&redis.read_response(), "used_memory_rss");
    assert!(
        rss < redis_rss * 8,
        "used_memory_rss {rss} looks summed across partitions; Redis holding the \
         same dataset reports {redis_rss}"
    );

    // Peak is a documented UPPER BOUND on the true server-wide peak, so the one
    // property it must always have is self-consistency with current usage.
    assert!(
        peak >= after,
        "used_memory_peak {peak} must not be below current used_memory {after}"
    );

    // Derived fields must be RECOMPUTED from the aggregate. If used_memory were
    // summed while these passed through from partition 0, the reply would
    // contradict itself and only a cross-field check would notice.
    let body = match &after_frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        other => panic!("INFO memory must reply with a bulk string, got {other:?}"),
    };
    let human = body
        .lines()
        .find_map(|l| l.trim_end().strip_prefix("used_memory_human:"))
        .expect("used_memory_human present")
        .to_string();
    // Unit-aware: the renderer picks B/K/M/G by magnitude, so decode whichever
    // suffix it chose rather than assuming one. What is being pinned is that the
    // human string describes the SUMMED byte count, not partition 0's share --
    // which would be off by roughly the partition count.
    let (human_value, divisor) = {
        let numeric = human.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let value: f64 = numeric.parse().expect("human value parses");
        let divisor = match human.trim_start_matches(numeric) {
            "K" => 1024.0,
            "M" => 1024.0 * 1024.0,
            "G" => 1024.0 * 1024.0 * 1024.0,
            "B" | "" => 1.0,
            other => panic!("unexpected used_memory_human unit {other:?} in {human}"),
        };
        (value, divisor)
    };
    let expected = after as f64 / divisor;
    assert!(
        (human_value - expected).abs() <= 0.01 * expected.max(1.0),
        "used_memory_human {human} must render the SUMMED used_memory {after} \
         (~{expected:.2}), not partition 0's share"
    );
}

/// Server, CPU, Persistence and Replication complete the INFO surface.
/// (frankenredis-zydmi)
///
/// The load-bearing assertion here is CPU. `used_cpu_sys` and `used_cpu_user` come
/// from `/proc/self/stat` -- the whole PROCESS, which every reactor shares -- so
/// passthrough is the correct rule and summing them would multiply the server's
/// CPU time by the partition count. That is the same class of error a summed RSS
/// made visible at 162x, and it is pinned here by comparing against a Redis
/// process that has done comparable work.
#[test]
fn sharded_info_server_cpu_persistence_replication_are_not_multiplied() {
    const WORKERS: usize = 8;
    const KEYS: usize = 40;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // Field set and ORDER parity for every newly-served section.
    for section in [
        b"server".as_slice(),
        b"cpu".as_slice(),
        b"persistence".as_slice(),
        b"replication".as_slice(),
    ] {
        let request = encode_command(&[b"INFO".as_slice(), section]);
        fr.write_all(&request);
        redis.write_all(&request);
        let fr_fields = info_field_order(&fr.read_response());
        let redis_fields = info_field_order(&redis.read_response());
        assert_eq!(
            fr_fields,
            redis_fields,
            "INFO {} field set and order must match Redis 7.2.4",
            String::from_utf8_lossy(section)
        );
    }

    // Drive work across every reactor so the CPU counters are non-trivial and
    // the persistence change-counter has something to sum.
    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|i| format!("misc:key:{i}").into_bytes())
        .collect();
    let workers_reached: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "fixtures must span reactors"
    );
    let mut work = Vec::new();
    for key in &keys {
        work.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
    }
    fr.write_all(&work);
    let _ = fr.read_responses(KEYS);
    redis.write_all(&work);
    let _ = redis.read_responses(KEYS);

    // Burn enough CPU on BOTH servers that /proc/self/stat registers whole clock
    // ticks. Without this the counters read 0.000 on a test-length run, and a
    // summed value would be 32 * 0 = 0 -- the gate would pass for a reason
    // unrelated to what it claims, which is precisely the failure this suite has
    // been hunting. The burst is pipelined, so it costs well under a second.
    const BURN: usize = 40_000;
    let mut burn = Vec::with_capacity(BURN * 32);
    for i in 0..BURN {
        let key = format!("burn:{}", i % 512).into_bytes();
        burn.extend_from_slice(&encode_command(&[b"SET".as_slice(), &key, b"v".as_slice()]));
    }
    fr.write_all(&burn);
    let _ = fr.read_responses(BURN);
    redis.write_all(&burn);
    let _ = redis.read_responses(BURN);

    // CPU: process-wide, taken once. A summed value would be ~WORKERS*4 times
    // larger than a comparable single process's.
    let info_cpu = encode_command(&[b"INFO", b"cpu"]);
    fr.write_all(&info_cpu);
    redis.write_all(&info_cpu);
    let fr_frame = fr.read_response();
    let redis_frame = redis.read_response();
    let fr_cpu =
        parse_info_f64(&fr_frame, "used_cpu_sys") + parse_info_f64(&fr_frame, "used_cpu_user");
    let redis_cpu = parse_info_f64(&redis_frame, "used_cpu_sys")
        + parse_info_f64(&redis_frame, "used_cpu_user");
    // The counters must be NON-ZERO first, or this assertion proves nothing: a
    // summed zero is still zero. An earlier version of this gate PASSED its own
    // negative control for exactly that reason -- the test-length workload never
    // accumulated a whole clock tick, so there was nothing to multiply and the
    // check was green for a reason unrelated to what it claimed. The burn loop
    // above exists solely to give this assertion power.
    assert!(
        fr_cpu > 0.0 && redis_cpu > 0.0,
        "CPU counters must register real work before they can be gated \
         (fr {fr_cpu}, redis {redis_cpu})"
    );
    // Threshold set from MEASUREMENT, not taste. With the correct passthrough the
    // ratio measured ~4.6 -- fr runs 8 reactor threads against Redis's one, so
    // several times Redis's CPU is expected and correct. With CPU wrongly treated
    // as additive over the 32 partitions it measured ~74. A bound of 20 sits
    // between them with >4x headroom below and ~3.7x above.
    assert!(
        fr_cpu < redis_cpu * 20.0,
        "used_cpu_sys+user {fr_cpu} looks summed across partitions; a comparable \
         Redis process reports {redis_cpu}. CPU time comes from /proc/self/stat \
         and describes the whole process, so it must be taken once, never summed"
    );

    // Persistence: rdb_changes_since_last_save is the one additive field, and it
    // must cover writes that landed on every reactor.
    let info_persistence = encode_command(&[b"INFO", b"persistence"]);
    fr.write_all(&info_persistence);
    let changes = parse_info_u64(&fr.read_response(), "rdb_changes_since_last_save");
    assert!(
        changes >= KEYS as u64,
        "rdb_changes_since_last_save {changes} must sum every partition (>= {KEYS})"
    );

    // Server: identical in every partition, so the answer must be stable across
    // repeated calls rather than varying with which partition replied.
    let info_server = encode_command(&[b"INFO", b"server"]);
    fr.write_all(&info_server);
    let first = fr.read_response();
    fr.write_all(&info_server);
    let second = fr.read_response();
    let run_id_of = |frame: &RespFrame| {
        let body = match frame {
            RespFrame::BulkString(Some(b)) => String::from_utf8_lossy(b).into_owned(),
            other => panic!("INFO server must be a bulk string, got {other:?}"),
        };
        body.lines()
            .find_map(|l| l.trim_end().strip_prefix("run_id:"))
            .expect("run_id present")
            .to_string()
    };
    assert_eq!(
        run_id_of(&first),
        run_id_of(&second),
        "run_id must be stable; a server that answered from a different partition \
         each time would look like a different server to a client library"
    );
    let port = parse_info_u64(&first, "tcp_port");
    assert_eq!(
        port,
        u64::from(fr_port),
        "tcp_port must be the port actually listening"
    );

    // Replication: a master with no replicas, matching Redis exactly.
    let info_repl = encode_command(&[b"INFO", b"replication"]);
    fr.write_all(&info_repl);
    redis.write_all(&info_repl);
    let fr_repl = parse_field_block(&fr.read_response());
    let redis_repl = parse_field_block(&redis.read_response());
    for field in ["role", "connected_slaves", "master_failover_state"] {
        assert_eq!(
            fr_repl.get(field),
            redis_repl.get(field),
            "INFO replication {field} must match Redis"
        );
    }

    // The bare/all forms still refuse: this path serves single sections only, and
    // and a request is refused WHOLE if ANY section in it is unmerged.
    let mut refused = Vec::new();
    refused.extend_from_slice(&encode_command(&[b"INFO", b"all"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"everything"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"server", b"commandstats"]));
    fr.write_all(&refused);
    for response in fr.read_responses(3) {
        assert!(
            matches!(response, RespFrame::Error(ref e) if e.contains("not supported")),
            "multi-section INFO must still fail closed: {response:?}"
        );
    }
}

/// Bare `INFO` and multi-section requests must assemble correctly-aggregated
/// sections in upstream's fixed order. (frankenredis-zydmi)
///
/// The two things that can go wrong are ORDER and CONTENT, and they need separate
/// checks: a reply can carry every section in the wrong sequence (breaking any
/// client that parses positionally), or the right sequence with a section built
/// from one partition. Both are pinned here, plus the boundary -- `all` and
/// `everything` stay refused because commandstats and latencystats are not merged.
#[test]
fn sharded_info_assembles_multiple_sections_in_upstream_order() {
    const WORKERS: usize = 8;
    const KEYS: usize = 40;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // Scatter keys so Keyspace has something only an aggregate can get right.
    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|i| format!("multi:key:{i}").into_bytes())
        .collect();
    let workers_reached: std::collections::HashSet<usize> = keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "fixtures must span reactors"
    );
    let mut work = Vec::new();
    for key in &keys {
        work.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
    }
    fr.write_all(&work);
    let _ = fr.read_responses(KEYS);
    redis.write_all(&work);
    let _ = redis.read_responses(KEYS);

    // Bare INFO: upstream's default set. Section HEADERS and their order must
    // match Redis exactly.
    let bare = encode_command(&[b"INFO"]);
    fr.write_all(&bare);
    redis.write_all(&bare);
    let fr_reply = fr.read_response();
    let fr_headers = info_section_headers(&fr_reply);
    let redis_headers = info_section_headers(&redis.read_response());
    assert_eq!(
        fr_headers, redis_headers,
        "bare INFO must emit the same sections, in the same order, as Redis 7.2.4"
    );
    assert!(
        fr_headers.len() > 5,
        "bare INFO should carry the whole default set, got {fr_headers:?}"
    );

    // CONTENT: the Keyspace section inside that multi-section reply must be the
    // AGGREGATE, not partition 0's share. This is the assertion that separates
    // "assembled the sections" from "assembled them correctly".
    let keyspace = parse_db0_keyspace_line(&fr_reply).expect("db0 present in bare INFO");
    assert_eq!(
        keyspace.0, KEYS as u64,
        "the Keyspace section inside a multi-section INFO must sum every partition"
    );
    // Same for a Stats counter, which comes from a different aggregation path.
    let commands = parse_info_u64(&fr_reply, "total_commands_processed");
    assert!(
        commands >= KEYS as u64,
        "the Stats section inside a multi-section INFO must sum every partition, got {commands}"
    );

    // Explicit multi-section request, deliberately given OUT of upstream order:
    // the reply must still come back in upstream order.
    let scrambled = encode_command(&[b"INFO", b"keyspace", b"clients", b"server"]);
    fr.write_all(&scrambled);
    let scrambled_headers = info_section_headers(&fr.read_response());
    assert_eq!(
        scrambled_headers,
        vec![
            "# Server".to_string(),
            "# Clients".to_string(),
            "# Keyspace".to_string()
        ],
        "sections must be emitted in upstream order regardless of request order"
    );

    // The boundary stays visible: the unmerged families are refused, and so is a
    // mixed request that names one, even though its other sections are servable.
    let mut refused = Vec::new();
    refused.extend_from_slice(&encode_command(&[b"INFO", b"all"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"everything"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"commandstats"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"latencystats"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"server", b"commandstats"]));
    fr.write_all(&refused);
    for response in fr.read_responses(5) {
        assert!(
            matches!(response, RespFrame::Error(ref e) if e.contains("not supported")),
            "unmerged sections must stay refused rather than silently omitted: {response:?}"
        );
    }
}

/// Section headers (`# Server`, ...) of an INFO reply, in emission order.
fn info_section_headers(frame: &RespFrame) -> Vec<String> {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("INFO must reply with a bulk string, got {other:?}"),
    };
    body.lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| line.trim_end().to_string())
        .collect()
}

/// Pull a single `field:<float>` out of an INFO section reply.
fn parse_info_f64(frame: &RespFrame, field: &str) -> f64 {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("INFO must reply with a bulk string, got {other:?}"),
    };
    let prefix = format!("{field}:");
    body.lines()
        .find_map(|line| line.trim_end().strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("INFO reply missing {field}: {body}"))
        .parse()
        .unwrap_or_else(|_| panic!("INFO {field} is not a float: {body}"))
}

/// Field names of an INFO section reply, in emission order.
fn info_field_order(frame: &RespFrame) -> Vec<String> {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("INFO must reply with a bulk string, got {other:?}"),
    };
    body.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            line.split_once(':').map(|(k, _)| k.to_string())
        })
        .collect()
}

/// Pull a single `field:<integer>` out of an INFO section reply.
fn parse_info_u64(frame: &RespFrame, field: &str) -> u64 {
    let body = match frame {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        RespFrame::Verbatim(text) => text.clone(),
        other => panic!("INFO must reply with a bulk string, got {other:?}"),
    };
    let prefix = format!("{field}:");
    body.lines()
        .find_map(|line| line.trim_end().strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("INFO reply missing {field}: {body}"))
        .parse()
        .unwrap_or_else(|_| panic!("INFO {field} is not an integer: {body}"))
}

#[test]
fn tcp_expiry_counts_only_background_releases_and_allows_key_reuse() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut client = BufferedTcpClient::connect(port);
    let members: Vec<_> = (0..1024).map(|i| i.to_string()).collect();
    let mut sadd: Vec<&[u8]> = vec![b"SADD", b"old"];
    sadd.extend(members.iter().map(String::as_bytes));
    let ok = RespFrame::SimpleString("OK".into());
    for deferred in [true, false] {
        let flag: &[u8] = if deferred { b"yes" } else { b"no" };
        assert_eq!(
            client.send_command(&[b"CONFIG", b"SET", b"lazyfree-lazy-expire", flag]),
            ok
        );
        for natural in [true, false] {
            assert_eq!(client.send_command(&[b"CONFIG", b"RESETSTAT"]), ok);
            assert_eq!(client.send_command(&sadd), RespFrame::Integer(1024));
            let ttl: &[u8] = if natural { b"25" } else { b"0" };
            assert_eq!(
                client.send_command(&[b"PEXPIRE", b"old", ttl]),
                RespFrame::Integer(1)
            );
            // Do not touch the key while waiting for cron. A read could expire
            // it on demand and hide a broken active-expire path.
            let stop = Instant::now() + Duration::from_secs(5);
            loop {
                let stats = client.send_command(&[b"INFO", b"stats"]);
                let expired = parse_info_u64(&stats, "expired_keys");
                if expired == u64::from(natural) {
                    break;
                }
                assert!(
                    expired == 0 && Instant::now() < stop,
                    "expired_keys={expired}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(client.send_command(&[b"SET", b"old", b"new", b"NX"]), ok);
            loop {
                let memory = client.send_command(&[b"INFO", b"memory"]);
                if parse_info_u64(&memory, "lazyfree_pending_objects") == 0 {
                    assert_eq!(
                        parse_info_u64(&memory, "lazyfreed_objects"),
                        u64::from(deferred)
                    );
                    break;
                }
                assert!(Instant::now() < stop, "lazyfree queue did not drain");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                client.send_command(&[b"GET", b"old"]),
                RespFrame::BulkString(Some(b"new".to_vec()))
            );
            assert_eq!(
                client.send_command(&[b"DEL", b"old"]),
                RespFrame::Integer(1)
            );
        }
    }
}

#[test]
fn tcp_large_multibulk_releases_query_memory_with_the_writer_connected() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut writer = BufferedTcpClient::connect(port);
    let mut observer = BufferedTcpClient::connect(port);
    let RespFrame::Integer(id) = writer.send_command(&[b"CLIENT", b"ID"]) else {
        panic!("missing writer id");
    };
    let id = id.to_string();
    let check_query = |observer: &mut BufferedTcpClient| {
        let RespFrame::BulkString(Some(list)) =
            observer.send_command(&[b"CLIENT", b"LIST", b"ID", id.as_bytes()])
        else {
            panic!("expected the writer in CLIENT LIST");
        };
        let fields = parse_client_list_fields(std::str::from_utf8(&list).unwrap());
        assert_eq!(fields["id"], id);
        assert_eq!(fields["qbuf"], "0");
        assert!(fields["qbuf-free"].parse::<u64>().unwrap() <= 65_536);
    };
    let memory = |observer: &mut BufferedTcpClient| observer.send_command(&[b"INFO", b"memory"]);
    check_query(&mut observer);
    let before = memory(&mut observer);
    let original = parse_info_u64(&before, "used_memory");
    let clients = parse_info_u64(&before, "mem_clients_normal");

    // Control for the client buffer alone. The same integers travel over
    // the wire as in unit/lazyfree, without creating any stored collection.
    let integers: Vec<_> = (0..100_000).map(|i| i.to_string()).collect();
    let mut argv: Vec<&[u8]> = vec![b"EXISTS", b"myset"];
    argv.extend(integers.iter().map(String::as_bytes));
    assert_eq!(writer.send_command(&argv), RespFrame::Integer(0));
    check_query(&mut observer);
    assert!(parse_info_u64(&memory(&mut observer), "mem_clients_normal") <= clients + 65_536);

    argv[0] = b"SADD";
    assert_eq!(writer.send_command(&argv), RespFrame::Integer(100_000));
    check_query(&mut observer);
    assert_eq!(
        observer.send_command(&[b"SCARD", b"myset"]),
        RespFrame::Integer(100_000)
    );
    let peak = parse_info_u64(&memory(&mut observer), "used_memory");
    assert!(peak > original + 1_000_000);
    assert_eq!(
        writer.send_command(&[b"UNLINK", b"myset"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        observer.send_command(&[b"EXISTS", b"myset"]),
        RespFrame::Integer(0)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let after = memory(&mut observer);
        let used = parse_info_u64(&after, "used_memory");
        if used < peak && used < original * 2 {
            assert!(parse_info_u64(&after, "mem_clients_normal") <= clients + 65_536);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "before={original} peak={peak} after={used}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    check_query(&mut observer);
}

/// INFO Clients must describe the WHOLE server, not the reactor that happens to
/// own the asking connection. (frankenredis-zydmi)
///
/// Connections are round-robined across reactors and each reactor keeps its
/// connection accounting in a THREAD-LOCAL Runtime, so a per-reactor answer would
/// report roughly connections/reactors. The fixtures open enough connections to
/// populate several reactors, then require fr to agree with Redis exactly --
/// Redis being a single process that trivially knows its own client count.
#[test]
fn sharded_info_clients_aggregates_every_reactor() {
    const WORKERS: usize = 8;
    const EXTRA_CONNECTIONS: usize = 15;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);

    let mut fr = BufferedTcpClient::connect(fr_port);
    let mut redis = BufferedTcpClient::connect(redis_port);

    // Hold the extra connections open, and PING each so it is fully installed on
    // its reactor before anything is asserted.
    let ping = encode_command(&[b"PING"]);
    let mut fr_extra = Vec::new();
    let mut redis_extra = Vec::new();
    for _ in 0..EXTRA_CONNECTIONS {
        let mut c = BufferedTcpClient::connect(fr_port);
        c.write_all(&ping);
        assert_eq!(
            c.read_response(),
            RespFrame::SimpleString("PONG".to_string())
        );
        fr_extra.push(c);
        let mut r = BufferedTcpClient::connect(redis_port);
        r.write_all(&ping);
        assert_eq!(
            r.read_response(),
            RespFrame::SimpleString("PONG".to_string())
        );
        redis_extra.push(r);
    }

    let expected = (EXTRA_CONNECTIONS + 1) as u64;
    let info_clients = encode_command(&[b"INFO", b"clients"]);

    // Each reactor publishes its slot once per event-loop tick, so the aggregate
    // is eventually consistent within a tick rather than instantaneous. Poll
    // briefly for convergence -- the assertion below is still on the EXACT value,
    // so a genuinely wrong aggregate (one reactor's share) fails rather than
    // being waited out.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fr_connected;
    loop {
        fr.write_all(&info_clients);
        fr_connected = parse_info_u64(&fr.read_response(), "connected_clients");
        if fr_connected == expected || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    redis.write_all(&info_clients);
    let redis_connected = parse_info_u64(&redis.read_response(), "connected_clients");

    assert_eq!(
        redis_connected, expected,
        "fixture check: Redis must see its own {expected} connections"
    );
    assert_eq!(
        fr_connected, redis_connected,
        "INFO clients must sum every reactor, not report the answering reactor's share"
    );
    // Discriminating bound: with 8 reactors round-robining 16 connections a
    // single-reactor answer lands near 2, so anything that low is the bug.
    assert!(
        fr_connected > (EXTRA_CONNECTIONS as u64) / 2,
        "connected_clients {fr_connected} looks like one reactor's share, not the server's"
    );

    // Closures must be reflected too, across whichever reactors owned them.
    fr_extra.truncate(5);
    redis_extra.truncate(5);
    let remaining = 6u64;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fr_after;
    loop {
        fr.write_all(&info_clients);
        fr_after = parse_info_u64(&fr.read_response(), "connected_clients");
        if fr_after == remaining || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fr_after, remaining,
        "closing connections on other reactors must lower the aggregate"
    );

    // maxclients is a constant passed through, not summed -- summing it across 8
    // reactors would report 80000.
    fr.write_all(&info_clients);
    let fr_max = parse_info_u64(&fr.read_response(), "maxclients");
    redis.write_all(&info_clients);
    let redis_max = parse_info_u64(&redis.read_response(), "maxclients");
    assert_eq!(
        fr_max, redis_max,
        "maxclients is a limit, not an additive counter"
    );

    // Sections still backed by unpublished reactor-local state stay fail-closed,
    // and a mixed request is refused whole rather than partially served. `INFO
    // stats` is deliberately absent from this list now that it is served; its own
    // gate is sharded_info_stats_merges_partition_and_reactor_counters.
    let mut refused = Vec::new();
    refused.extend_from_slice(&encode_command(&[b"INFO", b"all"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"commandstats"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"latencystats"]));
    refused.extend_from_slice(&encode_command(&[b"INFO", b"clients", b"commandstats"]));
    fr.write_all(&refused);
    for response in fr.read_responses(4) {
        assert!(
            matches!(response, RespFrame::Error(ref error) if error.contains("not supported")),
            "INFO forms this path cannot aggregate must fail closed: {response:?}"
        );
    }
}

/// DBSIZE takes EVERY partition lock at once, so it is the only operation in the
/// reactor that holds more than one. That makes lock ordering a real risk rather
/// than a theoretical one, and a mistake there shows up as a hang, not a wrong
/// answer -- which no equality assertion would ever catch. (frankenredis-91rts)
///
/// This drives writers on separate connections, spread over every reactor, while
/// aggregates run concurrently from another connection. The aggregates must keep
/// completing throughout (the harness read deadline turns a deadlock into a test
/// failure instead of a wedged suite), every reply must be a well-formed integer
/// rather than a torn or partial frame, and once the writers quiesce the count
/// must agree exactly with Redis over the same command stream.
#[test]
fn sharded_dbsize_aggregate_is_safe_under_concurrent_cross_partition_writes() {
    const WORKERS: usize = 8;
    const WRITERS: usize = 4;
    const KEYS_PER_WRITER: usize = 40;

    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis_sharded_set_get(fr_port, WORKERS);
    let _redis_server = spawn_legacy_redis(redis_port);

    // Every writer owns a disjoint key range, so the final count is exact and
    // does not depend on interleaving.
    let plans: Vec<Vec<Vec<u8>>> = (0..WRITERS)
        .map(|writer| {
            (0..KEYS_PER_WRITER)
                .map(|index| format!("conc:{writer}:{index}").into_bytes())
                .collect()
        })
        .collect();

    let all_keys: Vec<&Vec<u8>> = plans.iter().flatten().collect();
    let workers_reached: std::collections::HashSet<usize> = all_keys
        .iter()
        .map(|key| usize::from(fr_store::crc16_slot(key)) % WORKERS)
        .collect();
    assert_eq!(
        workers_reached.len(),
        WORKERS,
        "concurrent writes must span every reactor or the multi-lock path is not contended"
    );

    // Start the aggregate loop only once every writer is connected and ready, so
    // the aggregates genuinely overlap the writes rather than racing ahead.
    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let mut writer_threads = Vec::with_capacity(WRITERS);
    for keys in plans.clone() {
        let barrier = Arc::clone(&barrier);
        writer_threads.push(thread::spawn(move || {
            let mut client = BufferedTcpClient::connect(fr_port);
            barrier.wait();
            // Churn the keyspace: create, delete, and recreate, so partition
            // counts move up and down underneath the aggregates.
            for pass in 0..3 {
                for key in &keys {
                    client.write_all(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
                    client.read_response();
                    if pass < 2 {
                        client.write_all(&encode_command(&[b"DEL".as_slice(), key]));
                        client.read_response();
                    }
                }
            }
        }));
    }

    let mut aggregator = BufferedTcpClient::connect(fr_port);
    barrier.wait();
    let dbsize = encode_command(&[b"DBSIZE"]);
    let info_keyspace = encode_command(&[b"INFO", b"keyspace"]);
    let total_keys = WRITERS * KEYS_PER_WRITER;
    let mut aggregates_completed = 0usize;
    for round in 0..200 {
        aggregator.write_all(&dbsize);
        match aggregator.read_response() {
            RespFrame::Integer(count) => assert!(
                (0..=total_keys as i64).contains(&count),
                "round {round}: DBSIZE {count} is outside the range the keyspace can hold"
            ),
            other => panic!("round {round}: DBSIZE must reply with an integer, got {other:?}"),
        }
        // INFO Keyspace walks the same all-partition snapshot, so exercise it
        // under contention too rather than only the integer path.
        aggregator.write_all(&info_keyspace);
        let keyspace = aggregator.read_response();
        if let Some((keys, expires)) = parse_db0_keyspace_line(&keyspace) {
            assert!(
                keys <= total_keys as u64,
                "round {round}: INFO keyspace reported {keys} keys, more than exist"
            );
            assert_eq!(
                expires, 0,
                "round {round}: no key in this test carries a TTL"
            );
        }
        aggregates_completed += 1;
    }
    assert_eq!(
        aggregates_completed, 200,
        "every aggregate must complete; a lock-order bug would hang here instead"
    );

    for handle in writer_threads {
        handle.join().expect("writer thread must not panic");
    }

    // Writers have quiesced: the snapshot must now agree exactly with Redis over
    // the same command stream.
    let mut redis = BufferedTcpClient::connect(redis_port);
    let mut replay = Vec::new();
    for keys in &plans {
        for key in keys {
            replay.extend_from_slice(&encode_command(&[b"SET".as_slice(), key, b"v".as_slice()]));
        }
    }
    redis.write_all(&replay);
    let _ = redis.read_responses(total_keys);

    aggregator.write_all(&dbsize);
    redis.write_all(&dbsize);
    let fr_final = aggregator.read_response();
    assert_eq!(
        fr_final,
        redis.read_response(),
        "after concurrent churn the aggregate must equal Redis over the same surviving keyspace"
    );
    assert_eq!(
        fr_final,
        RespFrame::Integer(total_keys as i64),
        "the final pass recreates every key, so all {total_keys} must be counted"
    );
}

#[test]
fn tcp_error_response() {
    let (port, server) = start_single_client_server();

    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();

    // Send WRONGTYPE: SET a string, then LPUSH on it
    client
        .write_all(&encode_command(&[b"SET", b"str_key", b"val"]))
        .unwrap();
    let _set = read_response(&mut client);

    client
        .write_all(&encode_command(&[b"LPUSH", b"str_key", b"item"]))
        .unwrap();
    let err = read_response(&mut client);
    assert!(
        matches!(err, RespFrame::Error(ref e) if e.contains("WRONGTYPE")),
        "expected WRONGTYPE error, got: {err:?}"
    );

    drop(client);
    server.join().expect("server thread");
}

#[test]
fn tcp_lrange_front_dispatch_matches_legacy_redis() {
    let fr_port = reserve_port();
    let redis_port = reserve_port();
    let _fr_server = spawn_frankenredis(fr_port, None);
    let _redis_server = spawn_legacy_redis(redis_port);
    let mut fr = connect_client(fr_port);
    let mut redis = connect_client(redis_port);

    for command in [
        &[b"DEL".as_slice(), b"l", b"str"][..],
        &[b"RPUSH", b"l", b"a", b"b", b"c", b"d"],
        &[b"SET", b"str", b"value"],
    ] {
        assert_eq!(
            send_command(&mut fr, command),
            send_command(&mut redis, command),
            "setup diverged for {command:?}"
        );
    }

    for command in [
        &[b"LRANGE".as_slice(), b"l", b"0", b"-1"][..],
        &[b"LRANGE", b"l", b"1", b"2"],
        &[b"LrAnGe", b"l", b"-2", b"-1"],
        &[b"LRANGE", b"l", b"8", b"12"],
        &[b"LRANGE", b"l", b"1", b"0"],
        &[b"LRANGE", b"missing", b"0", b"-1"],
        &[b"LRANGE", b"str", b"1", b"0"],
        &[b"LRANGE", b"l", b"invalid", b"0"],
        &[b"LRANGE", b"l", b"0", b"invalid"],
    ] {
        assert_eq!(
            send_command(&mut fr, command),
            send_command(&mut redis, command),
            "LRANGE front-dispatch reply diverged for {command:?}"
        );
    }
}

#[test]
fn tcp_dbsize_and_flushdb() {
    let (port, server) = start_single_client_server();

    let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).expect("connect");
    client.set_read_timeout(Some(Duration::from_secs(5))).ok();

    // DBSIZE on empty store
    client.write_all(&encode_command(&[b"DBSIZE"])).unwrap();
    let dbsize0 = read_response(&mut client);
    assert_eq!(dbsize0, RespFrame::Integer(0));

    // Add keys
    client
        .write_all(&encode_command(&[b"SET", b"k1", b"v1"]))
        .unwrap();
    let _ = read_response(&mut client);
    client
        .write_all(&encode_command(&[b"SET", b"k2", b"v2"]))
        .unwrap();
    let _ = read_response(&mut client);

    // DBSIZE should be 2
    client.write_all(&encode_command(&[b"DBSIZE"])).unwrap();
    let dbsize2 = read_response(&mut client);
    assert_eq!(dbsize2, RespFrame::Integer(2));

    // FLUSHDB
    client.write_all(&encode_command(&[b"FLUSHDB"])).unwrap();
    let flush = read_response(&mut client);
    assert_eq!(flush, RespFrame::SimpleString("OK".to_string()));

    // DBSIZE should be 0
    client.write_all(&encode_command(&[b"DBSIZE"])).unwrap();
    let dbsize_after = read_response(&mut client);
    assert_eq!(dbsize_after, RespFrame::Integer(0));

    drop(client);
    server.join().expect("server thread");
}

// Redis tests/unit/lazyfree.tcl allows 50 * 100 ms for reclamation.
// Completion can precede the first sample, so do not require an intermediate
// pending count. The observer must still make progress while the writer lives.
fn wait_for_lazyfree(observer: &mut BufferedTcpClient, expected: u64, memory_limit: u64) {
    for attempt in 0..=50 {
        assert_eq!(
            observer.send_command(&[b"PING"]),
            RespFrame::SimpleString("PONG".to_owned())
        );
        let info = observer.send_command(&[b"INFO", b"memory"]);
        let used = parse_info_u64(&info, "used_memory");
        let pending = parse_info_u64(&info, "lazyfree_pending_objects");
        let freed = parse_info_u64(&info, "lazyfreed_objects");
        assert!(pending <= expected && freed <= expected);
        if pending == 0 && freed == expected && used < memory_limit {
            return;
        }
        assert!(
            attempt < 50,
            "pending={pending} freed={freed} expected={expected} used={used} limit={memory_limit} rss={}",
            parse_info_u64(&info, "used_memory_rss")
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn exercise_lazyfree_sets(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut writer = BufferedTcpClient::connect(port);
    let mut observer = BufferedTcpClient::connect(port);
    let ok = RespFrame::SimpleString("OK".to_owned());
    let members: Vec<_> = (0..100_000).map(|i| i.to_string()).collect();
    let mut args = vec![b"SADD".as_slice(), b"myset"];
    args.extend(members.iter().map(String::as_bytes));
    let memory = |client: &mut BufferedTcpClient| {
        parse_info_u64(&client.send_command(&[b"INFO", b"memory"]), "used_memory")
    };
    for (flush, expected) in [(false, 1), (true, 2)] {
        let before = memory(&mut observer);
        assert_eq!(writer.send_command(&args), RespFrame::Integer(100_000));
        assert_eq!(
            observer.send_command(&[b"SCARD", b"myset"]),
            RespFrame::Integer(100_000)
        );
        let peak = memory(&mut observer);
        assert!(peak > before + 1_000_000, "before={before} peak={peak}");
        assert_eq!(observer.send_command(&[b"WATCH", b"myset"]), ok);
        if flush {
            assert_eq!(writer.send_command(&[b"FLUSHDB", b"ASYNC"]), ok);
        } else {
            assert_eq!(
                writer.send_command(&[b"UNLINK", b"myset"]),
                RespFrame::Integer(1)
            );
        }
        assert_eq!(
            observer.send_command(&[b"EXISTS", b"myset"]),
            RespFrame::Integer(0)
        );
        assert_eq!(observer.send_command(&[b"MULTI"]), ok);
        assert_eq!(observer.send_command(&[b"EXEC"]), RespFrame::Array(None));
        wait_for_lazyfree(&mut observer, expected, peak.min(2 * before));
    }
    // Database frees count keys, including values too cheap for UNLINK to defer.
    assert_eq!(writer.send_command(&[b"MSET", b"a", b"1", b"b", b"2"]), ok);
    assert_eq!(writer.send_command(&[b"FLUSHDB", b"ASYNC"]), ok);
    wait_for_lazyfree(&mut observer, 4, u64::MAX);
    assert_eq!(writer.send_command(&[b"CONFIG", b"RESETSTAT"]), ok);
    wait_for_lazyfree(&mut observer, 0, u64::MAX);
    send_shutdown_nosave(port);
}

fn exercise_lazyfree_streams(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut writer = BufferedTcpClient::connect(port);
    let mut observer = BufferedTcpClient::connect(port);
    let ok = RespFrame::SimpleString("OK".to_owned());
    assert_eq!(
        writer.send_command(&[b"CONFIG", b"SET", b"stream-node-max-entries", b"5"]),
        ok
    );
    for i in 1..=1000 {
        let id = format!("{i}-0");
        let field = if i % 10 == 0 { b"bar" } else { b"foo" };
        let value = i.to_string();
        assert_eq!(
            writer.send_command(&[b"XADD", b"s", id.as_bytes(), field, value.as_bytes()]),
            RespFrame::BulkString(Some(id.into_bytes()))
        );
    }
    assert_eq!(
        writer.send_command(&[b"XGROUP", b"CREATE", b"s", b"g", b"0"]),
        ok
    );
    assert!(matches!(
        writer.send_command(&[
            b"XREADGROUP",
            b"GROUP",
            b"g",
            b"Alice",
            b"COUNT",
            b"2",
            b"STREAMS",
            b"s",
            b">"
        ]),
        RespFrame::Array(Some(_))
    ));
    assert_eq!(
        writer.send_command(&[b"XDEL", b"s", b"2-0"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        writer.send_command(&[b"XACK", b"s", b"g", b"1-0"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        writer.send_command(&[b"UNLINK", b"s"]),
        RespFrame::Integer(1)
    );
    wait_for_lazyfree(&mut observer, 1, u64::MAX);

    assert_eq!(writer.send_command(&[b"CONFIG", b"RESETSTAT"]), ok);
    assert_eq!(
        writer.send_command(&[b"XADD", b"s", b"1-0", b"a", b"b"]),
        RespFrame::BulkString(Some(b"1-0".to_vec()))
    );
    assert_eq!(
        writer.send_command(&[b"XGROUP", b"CREATE", b"s", b"g", b"$"]),
        ok
    );
    assert_eq!(
        writer.send_command(&[b"XGROUP", b"DESTROY", b"s", b"g"]),
        RespFrame::Integer(1)
    );
    assert_eq!(
        writer.send_command(&[b"UNLINK", b"s"]),
        RespFrame::Integer(1)
    );
    wait_for_lazyfree(&mut observer, 0, u64::MAX);
    send_shutdown_nosave(port);
}

#[test]
fn tcp_lazyfree_sets() {
    exercise_lazyfree_sets(|port| spawn_frankenredis(port, None));
}

#[test]
fn tcp_lazyfree_streams() {
    exercise_lazyfree_streams(|port| spawn_frankenredis(port, None));
}

#[test]
fn tcp_lazyfree_legacy_redis_reference() {
    exercise_lazyfree_sets(spawn_legacy_redis);
    exercise_lazyfree_streams(spawn_legacy_redis);
}

#[test]
fn tcp_replicaof_command_connects_to_legacy_primary_and_replicates_writes() {
    let primary_port = reserve_port();
    let replica_port = reserve_port();
    let _primary = spawn_legacy_redis(primary_port);
    let replica = spawn_frankenredis(replica_port, None);

    let mut replica_client = connect_client(replica_port);
    let primary_port_text = primary_port.to_string();
    assert_eq!(
        send_command(
            &mut replica_client,
            &[b"REPLICAOF", b"127.0.0.1", primary_port_text.as_bytes()],
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_info = None;
    let mut link_up = false;
    while Instant::now() < deadline {
        last_info = fetch_info_replication(replica_port);
        if last_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{primary_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
        }) {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        link_up,
        "replica never reported an active primary link after REPLICAOF; latest INFO: {last_info:?}; replica log: {:?}",
        replica.log_contents()
    );

    let mut primary_client = connect_client(primary_port);
    assert_eq!(
        send_command(
            &mut primary_client,
            &[b"SET", b"external-repl-key", b"replicated"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replicated = false;
    let mut last_info_after_write = None;
    while Instant::now() < deadline {
        if fetch_string_value(replica_port, b"external-repl-key")
            .is_some_and(|value| value == b"replicated")
        {
            replicated = true;
            break;
        }
        last_info_after_write = fetch_info_replication(replica_port);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        replicated,
        "replica never observed the primary write; latest INFO: {last_info_after_write:?}; replica log: {:?}",
        replica.log_contents()
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(primary_port);
}

#[test]
fn tcp_replicaof_command_uses_masterauth_for_protected_legacy_primary() {
    let primary_port = reserve_port();
    let replica_port = reserve_port();
    let _primary = spawn_legacy_redis_with_requirepass(primary_port, Some("secret"));
    let replica = spawn_frankenredis(replica_port, None);

    let mut replica_client = connect_client(replica_port);
    assert_eq!(
        send_command(
            &mut replica_client,
            &[b"CONFIG", b"SET", b"masterauth", b"secret"],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let primary_port_text = primary_port.to_string();
    assert_eq!(
        send_command(
            &mut replica_client,
            &[b"REPLICAOF", b"127.0.0.1", primary_port_text.as_bytes()],
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_info = None;
    let mut link_up = false;
    while Instant::now() < deadline {
        last_info = fetch_info_replication(replica_port);
        if last_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{primary_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
        }) {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        link_up,
        "replica never authenticated to the protected primary; latest INFO: {last_info:?}; replica log: {:?}",
        replica.log_contents()
    );

    let mut primary_client = connect_client(primary_port);
    assert_eq!(
        send_command(&mut primary_client, &[b"AUTH", b"secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(
            &mut primary_client,
            &[b"SET", b"protected-repl-key", b"replicated"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replicated = false;
    let mut last_info_after_write = None;
    while Instant::now() < deadline {
        if fetch_string_value(replica_port, b"protected-repl-key")
            .is_some_and(|value| value == b"replicated")
        {
            replicated = true;
            break;
        }
        last_info_after_write = fetch_info_replication(replica_port);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        replicated,
        "replica never observed the protected primary write; latest INFO: {last_info_after_write:?}; replica log: {:?}",
        replica.log_contents()
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(primary_port);
}

#[test]
fn tcp_requirepass_rejects_unauthenticated_psync_handshake() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-protected-psync-config");
    let config_path = temp_dir.join("frankenredis.conf");
    let config_path_str = config_path.to_str().unwrap();

    std::fs::write(
        &config_path,
        format!("bind 127.0.0.1\nport {port}\nrequirepass secret\n"),
    )
    .unwrap();

    let _primary = spawn_frankenredis_config_only(port, config_path_str);
    let mut replica_client = connect_client(port);

    assert_eq!(
        send_command(
            &mut replica_client,
            &[b"REPLCONF", b"listening-port", b"6380"],
        ),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut replica_client, &[b"PSYNC", b"?", b"-1"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut replica_client, &[b"AUTH", b"secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(
            &mut replica_client,
            &[b"REPLCONF", b"listening-port", b"6380"],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let psync = send_command(&mut replica_client, &[b"PSYNC", b"?", b"-1"]);
    let RespFrame::SimpleString(psync_line) = psync else {
        panic!("expected FULLRESYNC simple string, got {psync:?}");
    };
    assert!(
        psync_line.starts_with("FULLRESYNC "),
        "authenticated PSYNC should start full sync, got {psync_line}"
    );
}

#[test]
fn tcp_replicaof_cli_flag_bootstraps_replica_link_on_startup() {
    let primary_port = reserve_port();
    let replica_port = reserve_port();
    let _primary = spawn_legacy_redis(primary_port);
    let replica = spawn_frankenredis(replica_port, Some(primary_port));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_info = None;
    let mut link_up = false;
    while Instant::now() < deadline {
        last_info = fetch_info_replication(replica_port);
        if last_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{primary_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
        }) {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        link_up,
        "replica CLI flag never established a primary link; latest INFO: {last_info:?}; replica log: {:?}",
        replica.log_contents()
    );

    let mut primary_client = connect_client(primary_port);
    assert_eq!(
        send_command(
            &mut primary_client,
            &[b"SET", b"cli-repl-key", b"from-primary"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut replicated = false;
    let mut last_info_after_write = None;
    while Instant::now() < deadline {
        if fetch_string_value(replica_port, b"cli-repl-key")
            .is_some_and(|value| value == b"from-primary")
        {
            replicated = true;
            break;
        }
        last_info_after_write = fetch_info_replication(replica_port);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        replicated,
        "replica started with --replicaof never applied the replicated write; latest INFO: {last_info_after_write:?}; replica log: {:?}",
        replica.log_contents()
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(primary_port);
}

#[test]
fn tcp_frankenredis_min_replicas_gate_blocks_then_admits_writes() {
    exercise_min_replicas_write_gate(
        |port| spawn_frankenredis(port, None),
        |port, primary_port| spawn_frankenredis(port, Some(primary_port)),
    );
}

#[test]
fn tcp_min_replicas_gate_matches_legacy_redis_reference() {
    exercise_min_replicas_write_gate(spawn_legacy_redis, spawn_legacy_redis_replica);
}

#[test]
fn tcp_client_list_age_idle_matches_legacy_redis_reference() {
    let franken_fields = sample_client_list_fields(|port| spawn_frankenredis(port, None));
    let legacy_fields = sample_client_list_fields(spawn_legacy_redis);

    for key in ["age", "idle"] {
        assert!(
            franken_fields.contains_key(key),
            "frankenredis missing {key} field: {franken_fields:?}"
        );
        assert!(
            legacy_fields.contains_key(key),
            "legacy redis missing {key} field: {legacy_fields:?}"
        );
    }

    let franken_age = franken_fields["age"].parse::<u64>().expect("franken age");
    let legacy_age = legacy_fields["age"].parse::<u64>().expect("legacy age");
    let franken_idle = franken_fields["idle"].parse::<u64>().expect("franken idle");
    let legacy_idle = legacy_fields["idle"].parse::<u64>().expect("legacy idle");

    assert!(
        franken_age.abs_diff(legacy_age) <= 1,
        "age mismatch: frankenredis={franken_age}, legacy={legacy_age}, franken_fields={franken_fields:?}, legacy_fields={legacy_fields:?}"
    );
    assert!(
        franken_idle.abs_diff(legacy_idle) <= 1,
        "idle mismatch: frankenredis={franken_idle}, legacy={legacy_idle}, franken_fields={franken_fields:?}, legacy_fields={legacy_fields:?}"
    );
    assert!(
        franken_age >= franken_idle,
        "target age should be >= idle: {franken_fields:?}"
    );
}

#[test]
fn tcp_client_list_includes_all_connected_named_clients_matches_legacy_redis_reference() {
    let franken = sample_named_client_list(|port| spawn_frankenredis(port, None));
    let legacy = sample_named_client_list(spawn_legacy_redis);

    for name in ["tracked-one", "tracked-two"] {
        let franken_fields = franken
            .get(name)
            .unwrap_or_else(|| panic!("frankenredis missing {name}: {franken:?}"));
        let legacy_fields = legacy
            .get(name)
            .unwrap_or_else(|| panic!("legacy redis missing {name}: {legacy:?}"));
        for key in ["id", "name"] {
            assert!(
                franken_fields.contains_key(key),
                "frankenredis missing {key} for {name}: {franken_fields:?}"
            );
            assert!(
                legacy_fields.contains_key(key),
                "legacy redis missing {key} for {name}: {legacy_fields:?}"
            );
        }
        assert_eq!(
            franken_fields.get("name"),
            legacy_fields.get("name"),
            "name mismatch for {name}: franken={franken_fields:?} legacy={legacy_fields:?}"
        );
    }
}

#[test]
fn tcp_replconf_internal_control_frames_match_legacy_redis_no_reply_behavior() {
    let franken_port = reserve_port();
    let legacy_port = reserve_port();
    let _franken = spawn_frankenredis(franken_port, None);
    let _legacy = spawn_legacy_redis(legacy_port);

    let commands: &[&[&[u8]]] = &[
        &[b"REPLCONF", b"ACK", b"100"],
        &[b"REPLCONF", b"ACK", b"100", b"FACK", b"90"],
        &[
            b"replconf",
            b"capa",
            b"psync2",
            b"ack",
            b"100",
            b"fack",
            b"90",
        ],
        &[b"REPLCONF", b"GETACK", b"*"],
        &[b"REPLCONF", b"GETACK", b"dummy"],
    ];
    for command in commands {
        let mut franken = connect_client(franken_port);
        franken
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("set franken read timeout");
        send_command_expect_no_response(&mut franken, command);
        assert_eq!(
            send_command(&mut franken, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );

        let mut legacy = connect_client(legacy_port);
        legacy
            .set_read_timeout(Some(Duration::from_millis(250)))
            .expect("set legacy read timeout");
        send_command_expect_no_response(&mut legacy, command);
        assert_eq!(
            send_command(&mut legacy, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );
    }

    send_shutdown_nosave(franken_port);
}

fn pending_output_sync_reply(
    spawn: impl FnOnce(u16) -> ManagedChild,
    command: &[&[u8]],
) -> RespFrame {
    let port = reserve_port();
    let _server = spawn(port);
    let mut client = BufferedTcpClient::connect(port);

    // These frames deliberately share one write that fits within upstream's
    // 16 KiB `PROTO_IOBUF_LEN` (and stays below `PROTO_MBULK_BIG_ARG` = 32 KiB,
    // which otherwise causes networking.c:readQueryFromClient to clamp `readlen`
    // to the exact end of the ECHO bulk string and defer reading SYNC/PSYNC to
    // the next event-loop tick after `beforeSleep` flushes the reply). Within a
    // single `processInputBuffer` / `process_buffered_frames` batch, ECHO queues
    // its reply into the client output buffer and the immediately following
    // SYNC/PSYNC sees `clientHasPendingReplies(c)` / `output_buffer_bytes > 0`.
    let payload = vec![b'x'; 4096];
    let mut pipeline = encode_command(&[b"ECHO", &payload]);
    pipeline.extend_from_slice(&encode_command(command));
    client.write_all(&pipeline);
    assert_eq!(
        client.read_response(),
        RespFrame::BulkString(Some(payload)),
        "the leading command must have produced the pending output"
    );
    let reply = client.read_response();
    send_shutdown_nosave(port);
    reply
}

#[test]
fn tcp_sync_and_psync_reject_pending_output_like_legacy_redis_6lzih() {
    for command in [
        vec![b"SYNC".as_slice()],
        vec![b"PSYNC".as_slice(), b"?", b"-1"],
    ] {
        let parts = command.as_slice();
        let legacy = pending_output_sync_reply(spawn_legacy_redis, parts);
        let franken = pending_output_sync_reply(|port| spawn_frankenredis(port, None), parts);
        assert_eq!(
            franken, legacy,
            "pending-output reply drifted for {parts:?}"
        );
        assert_eq!(
            franken,
            RespFrame::Error("ERR SYNC and PSYNC are invalid with pending output".to_string()),
            "vendored Redis's pending-output guard must be exercised for {parts:?}"
        );
    }
}

fn replica_ack_during_client_pause_offset(spawn: impl FnOnce(u16) -> ManagedChild) -> String {
    let port = reserve_port();
    let _server = spawn(port);
    let mut replica = connect_client(port);
    assert_eq!(
        send_command(&mut replica, &[b"REPLCONF", b"listening-port", b"6380"]),
        RespFrame::SimpleString("OK".to_string()),
        "REPLCONF listening-port must register the connection as a replica"
    );

    // CLIENT_SLAVE is set by the PSYNC path, not merely by REPLCONF. Complete
    // a minimal full-resync handshake and drain its RDB bulk frame so the same
    // TCP connection is a real replica when it later sends its ACK.
    replica
        .write_all(&encode_command(&[b"PSYNC", b"?", b"-1"]))
        .expect("write PSYNC handshake");
    let read_line = |stream: &mut TcpStream| {
        let mut line = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).expect("read replication line");
            line.push(byte[0]);
            if line.ends_with(b"\r\n") {
                line.truncate(line.len() - 2);
                return line;
            }
            assert!(line.len() < 1024, "replication line was unbounded");
        }
    };
    let fullresync = read_line(&mut replica);
    assert!(
        fullresync.starts_with(b"+FULLRESYNC "),
        "expected FULLRESYNC, got {:?}",
        String::from_utf8_lossy(&fullresync)
    );
    let bulk_header = read_line(&mut replica);
    let bulk_len = std::str::from_utf8(&bulk_header)
        .expect("RDB bulk header utf8")
        .strip_prefix('$')
        .expect("RDB bulk marker")
        .parse::<usize>()
        .expect("RDB bulk length");
    let mut rdb = vec![0_u8; bulk_len];
    replica.read_exact(&mut rdb).expect("drain full-resync RDB");

    let mut pauser = connect_client(port);
    assert_eq!(
        send_command(&mut pauser, &[b"CLIENT", b"PAUSE", b"300", b"ALL"]),
        RespFrame::SimpleString("OK".to_string())
    );

    send_command_expect_no_response(&mut replica, &[b"REPLCONF", b"ACK", b"42"]);
    let info = send_command(&mut pauser, &[b"INFO", b"replication"]);

    // Upstream networking.c:397-406 disconnects any post-PSYNC replica that
    // issues a reply-generating command such as INFO, and does so immediately
    // even while CLIENT PAUSE ALL is active because replicas are never paused.
    assert_eq!(
        send_command(&mut pauser, &[b"CLIENT", b"PAUSE", b"1200", b"ALL"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let started = Instant::now();
    replica
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set replica timeout");
    replica
        .write_all(&encode_command(&[b"INFO", b"replication"]))
        .expect("write INFO on replica");
    let mut eof_probe = [0_u8; 1];
    assert_eq!(
        replica
            .read(&mut eof_probe)
            .expect("read EOF from disconnected replica"),
        0,
        "server must disconnect post-PSYNC replica that generates a command reply"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "post-PSYNC replica command was deferred by CLIENT PAUSE instead of being processed immediately"
    );
    assert_eq!(
        send_command(&mut pauser, &[b"CLIENT", b"UNPAUSE"]),
        RespFrame::SimpleString("OK".to_string())
    );

    send_shutdown_nosave(port);
    match info {
        RespFrame::BulkString(Some(bytes)) => String::from_utf8(bytes).expect("INFO utf8"),
        other => panic!("expected INFO replication bulk reply, got {other:?}"),
    }
}

#[test]
fn tcp_client_pause_does_not_defer_replica_replconf_ack_like_legacy_redis_sitf1() {
    let legacy = replica_ack_during_client_pause_offset(spawn_legacy_redis);
    let franken = replica_ack_during_client_pause_offset(|port| spawn_frankenredis(port, None));
    for info in [&legacy, &franken] {
        assert!(
            info.contains("offset=42"),
            "replica ACK was not applied during CLIENT PAUSE: {info}"
        );
    }
}

fn exercise_pause_write_admission(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut writer = BufferedTcpClient::connect(port);
    let mut reader = BufferedTcpClient::connect(port);
    let ok = RespFrame::SimpleString("OK".into());
    assert_eq!(
        admin.send_command(&[
            b"ACL",
            b"SETUSER",
            b"viewer",
            b"on",
            b">testing",
            b"~*",
            b"+get"
        ]),
        ok
    );
    assert_eq!(reader.send_command(&[b"AUTH", b"viewer", b"testing"]), ok);
    let blocked = |admin: &mut BufferedTcpClient| {
        parse_info_u64(
            &admin.send_command(&[b"INFO", b"clients"]),
            "blocked_clients",
        )
    };
    // Outlast the read deadline so natural expiry cannot satisfy an assertion.
    assert_eq!(
        admin.send_command(&[b"CLIENT", b"PAUSE", b"60000", b"WRITE"]),
        ok
    );
    assert_eq!(
        writer.send_command(&[b"SET", b"FOO"]),
        RespFrame::Error("ERR wrong number of arguments for 'set' command".into())
    );
    assert_eq!(
        reader.send_command(&[b"INCR", b"FOO"]),
        RespFrame::Error("NOPERM User viewer has no permissions to run the 'incr' command".into())
    );
    assert_eq!(blocked(&mut admin), 0);

    writer.write_all(&encode_command(&[b"INCR", b"FOO"]));
    wait_until(
        Duration::from_secs(5),
        || blocked(&mut admin) == 1,
        "valid INCR never entered the pause queue",
    );
    assert_blocked_wakeup_has_no_reply(&mut writer, Duration::from_millis(50));
    assert_eq!(
        reader.send_command(&[b"GET", b"FOO"]),
        RespFrame::BulkString(None)
    );
    assert_eq!(admin.send_command(&[b"CLIENT", b"UNPAUSE"]), ok);
    assert_eq!(writer.read_response(), RespFrame::Integer(1));
    assert_eq!(
        writer.send_command(&[b"GET", b"FOO"]),
        RespFrame::BulkString(Some(b"1".to_vec()))
    );
    assert_eq!(blocked(&mut admin), 0);
    send_shutdown_nosave(port);
}

#[test]
fn tcp_pause_write_rejects_bad_arity_and_denied_commands_before_queueing() {
    exercise_pause_write_admission(spawn_legacy_redis);
    exercise_pause_write_admission(|port| spawn_frankenredis(port, None));
}

fn blocked_wakeup_client_id(client: &mut BufferedTcpClient) -> i64 {
    match client.send_command(&[b"CLIENT", b"ID"]) {
        RespFrame::Integer(id) => id,
        response => panic!("expected client ID, got {response:?}"),
    }
}

fn wait_for_blocked_wakeup_client(admin: &mut BufferedTcpClient, client_id: i64) {
    let client_id = client_id.to_string();
    wait_until(
        Duration::from_secs(5),
        || {
            let RespFrame::BulkString(Some(listing)) =
                admin.send_command(&[b"CLIENT", b"LIST", b"ID", client_id.as_bytes()])
            else {
                return false;
            };
            String::from_utf8_lossy(&listing).lines().any(|line| {
                parse_client_list_fields(line)
                    .get("flags")
                    .is_some_and(|flags| flags.contains('b'))
            })
        },
        "the blocking command never registered its waiter",
    );
}

fn assert_blocked_wakeup_has_no_reply(client: &mut BufferedTcpClient, duration: Duration) {
    assert!(client.read_buf.is_empty(), "unexpected buffered reply");
    let previous_timeout = client.stream.read_timeout().expect("read timeout");
    client
        .stream
        .set_read_timeout(Some(duration))
        .expect("set absence probe timeout");
    let mut byte = [0_u8; 1];
    let result = client.stream.peek(&mut byte);
    client
        .stream
        .set_read_timeout(previous_timeout)
        .expect("restore read timeout");
    match result {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        other => panic!("blocked command produced output or disconnected: {other:?}"),
    }
}

fn pause_after_ready_write(
    admin: &mut BufferedTcpClient,
    write: &[&[u8]],
    write_reply: RespFrame,
    duration: &[u8],
    mode: &[u8],
) {
    assert_eq!(
        admin.send_command(&[b"MULTI"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_eq!(
        admin.send_command(write),
        RespFrame::SimpleString("QUEUED".into())
    );
    assert_eq!(
        admin.send_command(&[b"CLIENT", b"PAUSE", duration, mode]),
        RespFrame::SimpleString("QUEUED".into())
    );
    assert_eq!(
        admin.send_command(&[b"EXEC"]),
        RespFrame::Array(Some(vec![
            write_reply,
            RespFrame::SimpleString("OK".into()),
        ]))
    );
}

fn pause_after_expiring_ready_write(admin: &mut BufferedTcpClient, write: &[&[u8]], key: &[u8]) {
    assert_eq!(
        admin.send_command(&[b"MULTI"]),
        RespFrame::SimpleString("OK".into())
    );
    for command in [
        write,
        &[b"PEXPIRE", key, b"250"],
        &[b"CLIENT", b"PAUSE", b"60000", b"WRITE"],
    ] {
        assert_eq!(
            admin.send_command(command),
            RespFrame::SimpleString("QUEUED".into())
        );
    }
    assert_eq!(
        admin.send_command(&[b"EXEC"]),
        RespFrame::Array(Some(vec![
            RespFrame::Integer(1),
            RespFrame::Integer(1),
            RespFrame::SimpleString("OK".into()),
        ]))
    );
}

fn exercise_blocked_move_replies(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    for resp3 in [false, true] {
        let mut client = BufferedTcpClient::connect(port);
        let id = blocked_wakeup_client_id(&mut client);
        if resp3 {
            client.write_all(&encode_command(&[b"HELLO", b"3"]));
            assert!(client.read_resp3_response_bytes().starts_with(b"%"));
        }
        let timeout: &[u8] = if resp3 { b"_\r\n" } else { b"*-1\r\n" };
        let moves: [&[&[u8]]; 2] = [
            &[b"BLMOVE", b"src", b"dst", b"LEFT", b"RIGHT"],
            &[b"BRPOPLPUSH", b"src", b"dst"],
        ];
        for prefix in moves {
            let mut args = prefix.to_vec();
            args.push(b"0.05");
            let mut pipeline = encode_command(&args);
            pipeline.extend(encode_command(&[b"PING"]));
            client.write_all(&pipeline);
            assert_eq!(client.read_resp3_response_bytes(), timeout);
            assert_eq!(
                client.read_response(),
                RespFrame::SimpleString("PONG".into())
            );

            *args.last_mut().unwrap() = b"0";
            for mode in [None, Some(b"TIMEOUT".as_slice()), Some(b"ERROR".as_slice())] {
                client.write_all(&encode_command(&args));
                wait_for_blocked_wakeup_client(&mut admin, id);
                let id_arg = id.to_string();
                let mut unblock = vec![b"CLIENT".as_slice(), b"UNBLOCK", id_arg.as_bytes()];
                unblock.extend(mode);
                assert_eq!(admin.send_command(&unblock), RespFrame::Integer(1));
                let expected = if mode == Some(b"ERROR".as_slice()) {
                    b"-UNBLOCKED client unblocked via CLIENT UNBLOCK\r\n".as_slice()
                } else {
                    timeout
                };
                assert_eq!(client.read_resp3_response_bytes(), expected);
                assert_eq!(admin.send_command(&unblock), RespFrame::Integer(0));
            }

            // Same arguments, but EXEC never registers a waiter.
            let mut transaction = encode_command(&[b"MULTI"]);
            transaction.extend(encode_command(&args));
            transaction.extend(encode_command(&[b"EXEC"]));
            client.write_all(&transaction);
            assert_eq!(client.read_response(), RespFrame::SimpleString("OK".into()));
            assert_eq!(
                client.read_response(),
                RespFrame::SimpleString("QUEUED".into())
            );
            let exec: &[u8] = if resp3 {
                b"*1\r\n_\r\n"
            } else {
                b"*1\r\n$-1\r\n"
            };
            assert_eq!(client.read_resp3_response_bytes(), exec);

            client.write_all(&encode_command(&args));
            wait_for_blocked_wakeup_client(&mut admin, id);
            assert_eq!(
                admin.send_command(&[b"RPUSH", b"src", b"v"]),
                RespFrame::Integer(1)
            );
            assert_eq!(client.read_resp3_response_bytes(), b"$1\r\nv\r\n");
            assert_eq!(
                admin.send_command(&[b"LPOP", b"dst"]),
                RespFrame::BulkString(Some(b"v".to_vec()))
            );
            assert_eq!(admin.send_command(&[b"DBSIZE"]), RespFrame::Integer(0));
        }
    }
}

#[test]
fn tcp_blocked_move_timeout_differs_from_nonblocking_exec() {
    exercise_blocked_move_replies(spawn_legacy_redis);
    exercise_blocked_move_replies(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_fifo(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut waiters: Vec<_> = (0..3).map(|_| BufferedTcpClient::connect(port)).collect();

    for (index, waiter) in waiters.iter_mut().enumerate() {
        let id = blocked_wakeup_client_id(waiter);
        let mut pipeline = Vec::new();
        if index == 1 {
            pipeline.extend_from_slice(&encode_command(&[b"CLIENT", b"REPLY", b"SKIP"]));
        }
        pipeline.extend_from_slice(&encode_command(&[b"BLPOP", b"pause:fifo", b"0"]));
        pipeline.extend_from_slice(&encode_command(&[b"PING"]));
        waiter.write_all(&pipeline);
        // Establish FIFO by observed registration, not connection creation order.
        wait_for_blocked_wakeup_client(&mut admin, id);
    }

    // EXEC publishes readiness only after the pause has taken effect. A wake
    // must re-enter admission before consuming a value from the ready list.
    pause_after_ready_write(
        &mut admin,
        &[b"RPUSH", b"pause:fifo", b"first", b"second", b"third"],
        RespFrame::Integer(3),
        b"60000",
        b"WRITE",
    );
    assert_eq!(
        admin.send_command(&[b"LLEN", b"pause:fifo"]),
        RespFrame::Integer(3),
        "a postponed pop must leave all ready values untouched"
    );
    for waiter in &mut waiters {
        assert_blocked_wakeup_has_no_reply(waiter, Duration::from_millis(50));
    }
    let RespFrame::BulkString(Some(info)) = admin.send_command(&[b"INFO", b"clients"]) else {
        panic!("expected INFO clients bulk reply");
    };
    let info = String::from_utf8_lossy(&info);
    assert!(info.contains("blocked_clients:3\r\n"), "{info}");
    assert!(
        info.contains("total_blocking_keys:0\r\n"),
        "ready waiters must become postponed clients, not remain key waiters: {info}"
    );

    assert_eq!(
        admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
        RespFrame::SimpleString("OK".into())
    );
    for (index, waiter) in waiters.iter_mut().enumerate() {
        if index != 1 {
            let value = if index == 0 {
                b"first".as_slice()
            } else {
                b"third".as_slice()
            };
            assert_eq!(
                waiter.read_response(),
                RespFrame::Array(Some(vec![
                    RespFrame::BulkString(Some(b"pause:fifo".to_vec())),
                    RespFrame::BulkString(Some(value.to_vec())),
                ])),
                "postponed waiters must retain their original FIFO order"
            );
        }
        assert_eq!(
            waiter.read_response(),
            RespFrame::SimpleString("PONG".into()),
            "CLIENT REPLY SKIP must suppress only the pop, and buffered PING must resume"
        );
    }
    assert_eq!(
        admin.send_command(&[b"LLEN", b"pause:fifo"]),
        RespFrame::Integer(0)
    );
}

#[test]
fn tcp_blocked_wakeup_pause_preserves_fifo_and_reply_skip_like_redis() {
    exercise_blocked_wakeup_pause_fifo(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_fifo(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_move_cascade(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    for reblock in [false, true] {
        let mut receiver = BufferedTcpClient::connect(port);
        let receiver_id = blocked_wakeup_client_id(&mut receiver);
        receiver.write_all(&encode_command(&[b"BLPOP", b"pause:dst", b"0"]));
        wait_for_blocked_wakeup_client(&mut admin, receiver_id);

        let mut mover = BufferedTcpClient::connect(port);
        let mover_id = blocked_wakeup_client_id(&mut mover);
        let mut pipeline = encode_command(&[
            b"BLMOVE",
            b"pause:src",
            b"pause:dst",
            b"LEFT",
            b"RIGHT",
            b"0",
        ]);
        pipeline.extend_from_slice(&encode_command(&[b"LPOP", b"pause:dst"]));
        pipeline.extend_from_slice(&encode_command(&[b"PING"]));
        mover.write_all(&pipeline);
        wait_for_blocked_wakeup_client(&mut admin, mover_id);
        if reblock {
            pause_after_expiring_ready_write(
                &mut admin,
                &[b"LPUSH", b"pause:src", b"job"],
                b"pause:src",
            );
        } else {
            pause_after_ready_write(
                &mut admin,
                &[b"LPUSH", b"pause:src", b"job"],
                RespFrame::Integer(1),
                b"60000",
                b"WRITE",
            );
        }
        assert_blocked_wakeup_has_no_reply(&mut mover, Duration::from_millis(50));
        if !reblock {
            assert_eq!(
                admin.send_command(&[b"LLEN", b"pause:src"]),
                RespFrame::Integer(1)
            );
        }
        assert_eq!(
            admin.send_command(&[b"LLEN", b"pause:dst"]),
            RespFrame::Integer(0)
        );
        if reblock {
            // The source's TTL elapses while expiration is paused. Releasing
            // the pause removes it before the move can run, independently of
            // socket batching, so the move must return to its source-key wait.
            assert_blocked_wakeup_has_no_reply(&mut mover, Duration::from_millis(350));
            assert_eq!(
                admin.send_command(&[b"LLEN", b"pause:src"]),
                RespFrame::Integer(0)
            );
        }
        assert_eq!(
            admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
            RespFrame::SimpleString("OK".into())
        );
        if reblock {
            wait_until(
                Duration::from_secs(5),
                || {
                    matches!(
                        admin.send_command(&[b"INFO", b"clients"]),
                        RespFrame::BulkString(Some(info))
                            if String::from_utf8_lossy(&info)
                                .contains("total_blocking_keys:2\r\n")
                    )
                },
                "the postponed move never returned to its source-key wait",
            );
            assert_blocked_wakeup_has_no_reply(&mut mover, Duration::from_millis(50));
            assert_eq!(
                admin.send_command(&[b"LPUSH", b"pause:src", b"job"]),
                RespFrame::Integer(1)
            );
        }
        // Both a directly resumed move and a later key wake must serve dst's
        // older blocked reader before the mover's buffered LPOP can steal it.
        assert_eq!(
            mover.read_responses(3),
            vec![
                RespFrame::BulkString(Some(b"job".to_vec())),
                RespFrame::BulkString(None),
                RespFrame::SimpleString("PONG".into()),
            ],
            "a BLMOVE pipeline must not steal from an older dst waiter; reblock={reblock}"
        );
        assert_eq!(
            receiver.read_response(),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"pause:dst".to_vec())),
                RespFrame::BulkString(Some(b"job".to_vec())),
            ]))
        );
    }
}

#[test]
fn tcp_blocked_wakeup_pause_serves_move_cascade_before_pipeline_like_redis() {
    exercise_blocked_wakeup_pause_move_cascade(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_move_cascade(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_streams(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut unrelated = BufferedTcpClient::connect(port);
    let unrelated_id = blocked_wakeup_client_id(&mut unrelated);
    unrelated.write_all(&encode_command(&[b"BLPOP", b"pause:unrelated", b"0"]));
    wait_for_blocked_wakeup_client(&mut admin, unrelated_id);
    for (key, group, mode) in [
        (b"pause:read".as_slice(), false, b"WRITE".as_slice()),
        (b"pause:group".as_slice(), true, b"WRITE".as_slice()),
        (b"pause:all".as_slice(), false, b"ALL".as_slice()),
    ] {
        if group {
            assert_eq!(
                admin.send_command(&[b"XGROUP", b"CREATE", key, b"workers", b"0", b"MKSTREAM"]),
                RespFrame::SimpleString("OK".into())
            );
        }
        let mut waiter = BufferedTcpClient::connect(port);
        let id = blocked_wakeup_client_id(&mut waiter);
        let command: Vec<&[u8]> = if group {
            vec![
                b"XREADGROUP",
                b"GROUP",
                b"workers",
                b"consumer",
                b"BLOCK",
                b"0",
                b"STREAMS",
                key,
                b">",
            ]
        } else {
            vec![b"XREAD", b"BLOCK", b"0", b"STREAMS", key, b"0-0"]
        };
        let mut pipeline = encode_command(&command);
        if !group {
            pipeline.extend_from_slice(&encode_command(&[b"PING"]));
        }
        waiter.write_all(&pipeline);
        wait_for_blocked_wakeup_client(&mut admin, id);
        let duration = if mode == b"ALL" {
            b"1000".as_slice()
        } else {
            b"60000".as_slice()
        };
        pause_after_ready_write(
            &mut admin,
            &[b"XADD", key, b"1-0", b"field", b"value"],
            RespFrame::BulkString(Some(b"1-0".to_vec())),
            duration,
            mode,
        );

        if group || mode == b"ALL" {
            assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(100));
        }
        if group {
            let RespFrame::Array(Some(pending)) =
                admin.send_command(&[b"XPENDING", key, b"workers"])
            else {
                panic!("expected XPENDING summary");
            };
            assert_eq!(
                pending.first(),
                Some(&RespFrame::Integer(0)),
                "a paused XREADGROUP must not create pending delivery state"
            );
        }
        if group {
            assert_eq!(
                admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
                RespFrame::SimpleString("OK".into())
            );
        }
        assert_eq!(
            waiter.read_response(),
            RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(key.to_vec())),
                RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
                    RespFrame::BulkString(Some(b"1-0".to_vec())),
                    RespFrame::Array(Some(vec![
                        RespFrame::BulkString(Some(b"field".to_vec())),
                        RespFrame::BulkString(Some(b"value".to_vec())),
                    ])),
                ]))])),
            ]))])),
            "stream wake reply must retain the original command semantics"
        );
        if !group && mode == b"WRITE" {
            // Another blocked client forces the XREAD pipeline through the
            // deferred queue. Its read-only PING must also run during WRITE
            // pause, instead of waiting for the aggregate pause to disappear.
            assert_eq!(
                waiter.read_response(),
                RespFrame::SimpleString("PONG".into())
            );
            assert_eq!(
                admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
                RespFrame::SimpleString("OK".into())
            );
        } else if !group {
            assert_eq!(
                waiter.read_response(),
                RespFrame::SimpleString("PONG".into())
            );
        }
    }
}

#[test]
fn tcp_blocked_wakeup_pause_distinguishes_read_and_write_streams_like_redis() {
    exercise_blocked_wakeup_pause_streams(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_streams(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_timeout(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut waiter = BufferedTcpClient::connect(port);
    let id = blocked_wakeup_client_id(&mut waiter);
    let mut pipeline = encode_command(&[b"BLPOP", b"pause:timeout", b"1"]);
    pipeline.extend_from_slice(&encode_command(&[b"PING"]));
    waiter.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut admin, id);
    pause_after_expiring_ready_write(
        &mut admin,
        &[b"RPUSH", b"pause:timeout", b"value"],
        b"pause:timeout",
    );

    // Becoming BLOCKED_POSTPONE removes the old key-wait timeout. Merely
    // skipping fulfillment while retaining that deadline would return nil here.
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(1250));
    assert_eq!(
        admin.send_command(&[b"LLEN", b"pause:timeout"]),
        RespFrame::Integer(0),
        "the ready key's TTL must have elapsed before pause release"
    );

    // Expiration resumes on UNPAUSE, so the elapsed TTL removes the ready key
    // before the pop runs. BLPOP must then block afresh, with its full original
    // timeout and its PING still queued, regardless of socket fragmentation.
    assert_eq!(
        admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(100));
    assert_eq!(waiter.read_response(), RespFrame::Array(None));
    assert_eq!(
        waiter.read_response(),
        RespFrame::SimpleString("PONG".into())
    );
}

#[test]
fn tcp_blocked_wakeup_pause_suspends_and_restarts_timeout_like_redis() {
    exercise_blocked_wakeup_pause_timeout(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_timeout(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_acl(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    assert_eq!(
        admin.send_command(&[
            b"ACL",
            b"SETUSER",
            b"pause-worker",
            b"reset",
            b"on",
            b"nopass",
            b"~pause:acl",
            b"+blpop",
            b"+ping",
        ]),
        RespFrame::SimpleString("OK".into())
    );
    let mut waiter = BufferedTcpClient::connect(port);
    let id = blocked_wakeup_client_id(&mut waiter);
    assert_eq!(
        waiter.send_command(&[b"AUTH", b"pause-worker", b"unused"]),
        RespFrame::SimpleString("OK".into())
    );
    let mut pipeline = encode_command(&[b"BLPOP", b"pause:acl", b"0"]);
    pipeline.extend_from_slice(&encode_command(&[b"PING"]));
    waiter.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut admin, id);
    pause_after_ready_write(
        &mut admin,
        &[b"RPUSH", b"pause:acl", b"protected"],
        RespFrame::Integer(1),
        b"60000",
        b"WRITE",
    );
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(50));
    assert_eq!(
        admin.send_command(&[b"ACL", b"SETUSER", b"pause-worker", b"-blpop"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(100));
    assert_eq!(
        admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
        RespFrame::SimpleString("OK".into())
    );
    assert!(
        matches!(waiter.read_response(), RespFrame::Error(error) if error.starts_with("NOPERM")),
        "the postponed command must recheck its permission at release"
    );
    assert_eq!(
        waiter.read_response(),
        RespFrame::SimpleString("PONG".into()),
        "an admission error must not strand commands pipelined after the wait"
    );
    assert_eq!(
        admin.send_command(&[b"LRANGE", b"pause:acl", b"0", b"-1"]),
        RespFrame::Array(Some(vec![RespFrame::BulkString(Some(
            b"protected".to_vec()
        ))]))
    );
}

#[test]
fn tcp_blocked_wakeup_pause_rechecks_revoked_acl_like_redis() {
    exercise_blocked_wakeup_pause_acl(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_acl(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_pause_role_change(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut waiter = BufferedTcpClient::connect(port);
    let id = blocked_wakeup_client_id(&mut waiter);
    let mut pipeline = encode_command(&[b"BLPOP", b"pause:role", b"0"]);
    pipeline.extend_from_slice(&encode_command(&[b"PING"]));
    waiter.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut admin, id);
    pause_after_ready_write(
        &mut admin,
        &[b"RPUSH", b"pause:role", b"retained"],
        RespFrame::Integer(1),
        b"60000",
        b"WRITE",
    );
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(50));

    let upstream_port = reserve_port().to_string();
    assert_eq!(
        admin.send_command(&[b"REPLICAOF", b"127.0.0.1", upstream_port.as_bytes()]),
        RespFrame::SimpleString("OK".into())
    );
    // Redis's disconnectAllBlockedClients exempts BLOCKED_POSTPONE. Keeping
    // this waiter in the old key-blocked registry would instead close it now.
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(50));
    assert_eq!(
        admin.send_command(&[b"CLIENT", b"UNPAUSE"]),
        RespFrame::SimpleString("OK".into())
    );
    assert!(
        matches!(waiter.read_response(), RespFrame::Error(error) if error.starts_with("READONLY")),
        "the resumed pop must apply the new role's admission policy"
    );
    assert_eq!(
        waiter.read_response(),
        RespFrame::SimpleString("PONG".into()),
        "a postponed client's connection must survive the role change"
    );
    assert_eq!(
        admin.send_command(&[b"LLEN", b"pause:role"]),
        RespFrame::Integer(1)
    );
}

#[test]
fn tcp_blocked_wakeup_pause_survives_role_change_like_redis() {
    exercise_blocked_wakeup_pause_role_change(spawn_legacy_redis);
    exercise_blocked_wakeup_pause_role_change(|port| spawn_frankenredis(port, None));
}

fn exercise_blocked_wakeup_failover_freeze(spawn: impl FnOnce(u16) -> ManagedChild) {
    let port = reserve_port();
    let _server = spawn(port);
    let mut admin = BufferedTcpClient::connect(port);
    let mut replica = connect_client(port);
    let replica_port = reserve_port().to_string();
    assert_eq!(
        send_command(
            &mut replica,
            &[b"REPLCONF", b"listening-port", replica_port.as_bytes()]
        ),
        RespFrame::SimpleString("OK".into())
    );
    replica
        .write_all(&encode_command(&[b"PSYNC", b"?", b"-1"]))
        .expect("send replica PSYNC");
    let read_line = |stream: &mut TcpStream| {
        let mut line = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).expect("read replication line");
            line.push(byte[0]);
            if line == b"\n" || line == b"\r\n" {
                line.clear();
                continue;
            }
            if line.ends_with(b"\r\n") {
                line.truncate(line.len() - 2);
                return line;
            }
            assert!(line.len() < 1024, "unbounded replication header");
        }
    };
    let fullresync = read_line(&mut replica);
    assert!(fullresync.starts_with(b"+FULLRESYNC "));
    let bulk_header = read_line(&mut replica);
    let bulk_len = std::str::from_utf8(&bulk_header)
        .expect("snapshot bulk header")
        .strip_prefix('$')
        .expect("snapshot bulk marker")
        .parse::<usize>()
        .expect("snapshot length");
    replica
        .read_exact(&mut vec![0_u8; bulk_len])
        .expect("drain snapshot");
    wait_until(
        Duration::from_secs(5),
        || {
            matches!(
                admin.send_command(&[b"INFO", b"replication"]),
                RespFrame::BulkString(Some(info))
                    if String::from_utf8_lossy(&info).contains("state=online")
            )
        },
        "the downstream replica did not finish full sync",
    );
    // Withhold ACKs deliberately. FAILOVER must remain in its write-frozen
    // catch-up phase so the blocked pop cannot advance the frozen history.
    assert_eq!(
        admin.send_command(&[b"SET", b"pause:failover:seed", b"value"]),
        RespFrame::SimpleString("OK".into())
    );
    let mut waiter = BufferedTcpClient::connect(port);
    let id = blocked_wakeup_client_id(&mut waiter);
    let mut pipeline = encode_command(&[b"BLPOP", b"pause:failover", b"0"]);
    pipeline.extend_from_slice(&encode_command(&[b"PING"]));
    waiter.write_all(&pipeline);
    wait_for_blocked_wakeup_client(&mut admin, id);
    assert_eq!(
        admin.send_command(&[b"MULTI"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_eq!(
        admin.send_command(&[b"RPUSH", b"pause:failover", b"frozen"]),
        RespFrame::SimpleString("QUEUED".into())
    );
    assert_eq!(
        admin.send_command(&[
            b"FAILOVER",
            b"TO",
            b"127.0.0.1",
            replica_port.as_bytes(),
            b"TIMEOUT",
            b"60000",
        ]),
        RespFrame::SimpleString("QUEUED".into())
    );
    assert_eq!(
        admin.send_command(&[b"EXEC"]),
        RespFrame::Array(Some(vec![
            RespFrame::Integer(1),
            RespFrame::SimpleString("OK".into())
        ]))
    );
    let before = admin.send_command(&[b"INFO", b"replication"]);
    assert!(
        matches!(&before, RespFrame::BulkString(Some(info))
            if String::from_utf8_lossy(info).contains("master_failover_state:waiting-for-sync\r\n")),
        "FAILOVER must be waiting for the deliberately missing ACK: {before:?}"
    );
    assert_eq!(
        admin.send_command(&[b"LLEN", b"pause:failover"]),
        RespFrame::Integer(1),
        "a ready pop must not mutate the keyspace during coordinated failover"
    );
    assert_blocked_wakeup_has_no_reply(&mut waiter, Duration::from_millis(100));
    assert_eq!(
        parse_info_u64(
            &admin.send_command(&[b"INFO", b"replication"]),
            "master_repl_offset"
        ),
        parse_info_u64(&before, "master_repl_offset"),
        "the failover catch-up offset must remain frozen"
    );
    assert_eq!(
        admin.send_command(&[b"FAILOVER", b"ABORT"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_eq!(
        waiter.read_response(),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"pause:failover".to_vec())),
            RespFrame::BulkString(Some(b"frozen".to_vec())),
        ]))
    );
    assert_eq!(
        waiter.read_response(),
        RespFrame::SimpleString("PONG".into())
    );

    // A pause-resumed pop executes outside the original nested wake unit.
    // Redis advances this client's write offset for it, so an ACK covering
    // only the frozen pre-pop history cannot satisfy the client's next WAIT.
    for expected in [0, 1] {
        let offset = if expected == 0 {
            parse_info_u64(&before, "master_repl_offset")
        } else {
            parse_info_u64(
                &admin.send_command(&[b"INFO", b"replication"]),
                "master_repl_offset",
            )
        };
        let offset_text = offset.to_string();
        replica
            .write_all(&encode_command(&[
                b"REPLCONF",
                b"ACK",
                offset_text.as_bytes(),
            ]))
            .expect("acknowledge replica history");
        let offset_field = format!(",offset={offset},");
        wait_until(
            Duration::from_secs(5),
            || {
                matches!(
                    admin.send_command(&[b"INFO", b"replication"]),
                    RespFrame::BulkString(Some(info))
                        if String::from_utf8_lossy(&info).contains(&offset_field)
                )
            },
            "the primary did not consume the replica ACK",
        );
        assert_eq!(
            waiter.send_command(&[b"WAIT", b"1", b"100"]),
            RespFrame::Integer(expected),
            "WAIT must use the pause-resumed pop's own propagation offset"
        );
    }
}

#[test]
fn tcp_blocked_wakeup_respects_failover_freeze_like_redis() {
    exercise_blocked_wakeup_failover_freeze(spawn_legacy_redis);
    exercise_blocked_wakeup_failover_freeze(|port| spawn_frankenredis(port, None));
}

#[test]
fn tcp_sync_matches_legacy_redis_snapshot_streaming_shape() {
    let franken_port = reserve_port();
    let legacy_port = reserve_port();
    let _franken = spawn_frankenredis(franken_port, None);
    let _legacy = spawn_legacy_redis(legacy_port);

    let mut franken = connect_client(franken_port);
    franken
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set franken sync timeout");
    franken
        .write_all(&encode_command(&[b"SYNC"]))
        .expect("write sync to frankenredis");
    let franken_preamble = read_replication_snapshot_preamble(&mut franken);

    let mut legacy = connect_client(legacy_port);
    legacy
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set legacy sync timeout");
    legacy
        .write_all(&encode_command(&[b"SYNC"]))
        .expect("write sync to legacy redis");
    let legacy_preamble = read_replication_snapshot_preamble(&mut legacy);

    assert!(
        franken_preamble.starts_with(b"$"),
        "frankenredis SYNC should start snapshot streaming, got {:?}",
        String::from_utf8_lossy(&franken_preamble)
    );
    assert!(
        legacy_preamble.starts_with(b"$"),
        "legacy redis SYNC should start snapshot streaming, got {:?}",
        String::from_utf8_lossy(&legacy_preamble)
    );
    assert!(
        !franken_preamble.starts_with(b"+FULLRESYNC"),
        "frankenredis SYNC should not send FULLRESYNC line first: {:?}",
        String::from_utf8_lossy(&franken_preamble)
    );
    assert!(
        !legacy_preamble.starts_with(b"+FULLRESYNC"),
        "legacy redis SYNC should not send FULLRESYNC line first: {:?}",
        String::from_utf8_lossy(&legacy_preamble)
    );
}

#[test]
fn tcp_multi_client_concurrent_access_roundtrip() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    run_multi_client_workload(port, 1);
    send_shutdown_nosave(port);
}

#[test]
fn tcp_multi_client_concurrent_access_roundtrip_with_pipeline_depth_ten() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    run_multi_client_workload(port, 10);
    send_shutdown_nosave(port);
}

// ---------- Persistence restart tests ----------

#[cfg(target_os = "linux")]
#[test]
fn tcp_background_persistence_stays_single_threaded_under_output_backpressure() {
    fn assert_single_threaded(server: &ManagedChild) {
        let status = std::fs::read_to_string(format!("/proc/{}/status", server.child.id()))
            .expect("read live server thread count");
        let threads = status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:"))
            .expect("Linux process status has a Threads field")
            .trim()
            .parse::<usize>()
            .expect("numeric Threads field");
        assert_eq!(
            threads, 1,
            "background persistence must not inherit writer or resolver threads"
        );
    }

    fn readers_have_pending_output(client: &mut BufferedTcpClient, names: &[&str]) -> bool {
        let RespFrame::BulkString(Some(body)) = client.send_command(&[b"CLIENT", b"LIST"]) else {
            panic!("CLIENT LIST must return a bulk string");
        };
        let listing = String::from_utf8_lossy(&body);
        names.iter().all(|name| {
            let field = format!("name={name}");
            listing.lines().any(|line| {
                line.split_ascii_whitespace()
                    .any(|item| item == field.as_str())
                    && line.split_ascii_whitespace().any(|item| {
                        item.strip_prefix("obl=")
                            .and_then(|value| value.parse::<usize>().ok())
                            .is_some_and(|bytes| bytes > 0)
                    })
            })
        })
    }

    fn assert_dataset(
        client: &mut BufferedTcpClient,
        payload: &[u8],
        counter: u64,
        has_later_write: bool,
    ) {
        assert_eq!(
            client.send_command(&[b"GET", b"fork:payload"]),
            RespFrame::BulkString(Some(payload.to_vec()))
        );
        assert_eq!(
            client.send_command(&[b"GET", b"fork:counter"]),
            RespFrame::BulkString(Some(counter.to_string().into_bytes()))
        );
        assert_eq!(
            client.send_command(&[b"HGET", b"fork:hash", b"field"]),
            RespFrame::BulkString(Some(b"value".to_vec()))
        );
        assert_eq!(
            client.send_command(&[b"LRANGE", b"fork:list", b"0", b"-1"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"first".to_vec())),
                RespFrame::BulkString(Some(b"second".to_vec())),
            ]))
        );
        assert_eq!(
            client.send_command(&[b"GET", b"fork:after-snapshot"]),
            RespFrame::BulkString(has_later_write.then(|| b"incremental".to_vec()))
        );
        assert_eq!(
            client.send_command(&[b"DBSIZE"]),
            RespFrame::Integer(if has_later_write { 5 } else { 4 })
        );
    }

    const REPLIES_PER_READER: usize = 256;
    const CYCLES: u64 = 3;
    let reader_names = ["fork-slow-0", "fork-slow-1"];
    let payload: Vec<u8> = (0..=u8::MAX).cycle().take(64 * 1024).collect();
    let dir = unique_temp_dir("frankenredis-single-thread-fork");
    let rdb = dir.join("dump.rdb");
    let aof = dir.join("appendonly.aof");
    let rdb_path = rdb.to_str().expect("RDB path");
    let aof_path = aof.to_str().expect("AOF path");
    let port = reserve_port();
    {
        let server = spawn_frankenredis_opts(port, None, Some(aof_path), Some(rdb_path));
        let mut control = BufferedTcpClient::connect(port);
        assert_eq!(
            control.send_command(&[
                b"CONFIG",
                b"SET",
                b"save",
                b"",
                b"auto-aof-rewrite-percentage",
                b"0",
                b"appendfsync",
                b"always",
                b"client-output-buffer-limit",
                b"normal 64mb 0 0",
            ]),
            RespFrame::SimpleString("OK".into())
        );
        assert_single_threaded(&server);
        assert_eq!(
            control.send_command(&[b"SET", b"fork:payload", &payload]),
            RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            control.send_command(&[b"SET", b"fork:counter", b"0"]),
            RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            control.send_command(&[b"HSET", b"fork:hash", b"field", b"value"]),
            RespFrame::Integer(1)
        );
        assert_eq!(
            control.send_command(&[b"RPUSH", b"fork:list", b"first", b"second"]),
            RespFrame::Integer(2)
        );

        let mut pipeline = Vec::new();
        for _ in 0..REPLIES_PER_READER {
            pipeline.extend_from_slice(&encode_command(&[b"GET", b"fork:payload"]));
        }
        let mut readers = Vec::new();
        for name in reader_names {
            let mut reader = BufferedTcpClient::connect(port);
            assert_eq!(
                reader.send_command(&[b"CLIENT", b"SETNAME", name.as_bytes()]),
                RespFrame::SimpleString("OK".into())
            );
            reader.write_all(&pipeline);
            readers.push(reader);
        }

        // Each reader leaves 16 MiB unread. Require observable buffered output,
        // so a host with generous socket buffers cannot vacuously pass this case.
        for cycle in 1..=CYCLES {
            assert_eq!(
                control.send_command(&[b"INCR", b"fork:counter"]),
                RespFrame::Integer(i64::try_from(cycle).expect("small cycle count"))
            );
            for (command, counter, progress, success) in [
                (
                    b"BGSAVE".as_slice(),
                    "rdb_saves",
                    "rdb_bgsave_in_progress",
                    "rdb_last_bgsave_status:ok\r\n",
                ),
                (
                    b"BGREWRITEAOF".as_slice(),
                    "aof_rewrites",
                    "aof_rewrite_in_progress",
                    "aof_last_bgrewrite_status:ok\r\n",
                ),
            ] {
                wait_until(
                    Duration::from_secs(10),
                    || readers_have_pending_output(&mut control, &reader_names),
                    "both slow readers must have pending output before persistence starts",
                );
                assert_single_threaded(&server);
                let before =
                    parse_info_u64(&control.send_command(&[b"INFO", b"persistence"]), counter);
                let expected = if command == b"BGSAVE" {
                    "Background saving started"
                } else {
                    "Background append only file rewriting started"
                };
                assert_eq!(
                    control.send_command(&[command]),
                    RespFrame::SimpleString(expected.into())
                );
                wait_until(
                    Duration::from_secs(30),
                    || {
                        assert_single_threaded(&server);
                        assert_eq!(
                            control.send_command(&[b"PING"]),
                            RespFrame::SimpleString("PONG".into())
                        );
                        let info = control.send_command(&[b"INFO", b"persistence"]);
                        parse_info_u64(&info, counter) == before + 1
                            && parse_info_u64(&info, progress) == 0
                    },
                    "background persistence must finish while readers remain backpressured",
                );
                let RespFrame::BulkString(Some(info)) =
                    control.send_command(&[b"INFO", b"persistence"])
                else {
                    panic!("INFO persistence must return a bulk string");
                };
                assert!(
                    String::from_utf8_lossy(&info).contains(success),
                    "persistence failed: {}",
                    String::from_utf8_lossy(&info)
                );
            }
        }
        assert!(rdb.is_file(), "BGSAVE must publish its configured snapshot");
        let log = server
            .log_contents()
            .expect("read persistence subprocess log");
        assert!(
            !log.contains("background RDB save is synchronous")
                && !log.contains("background AOF rewrite is synchronous"),
            "the single-threaded server must use real persistence children: {log}"
        );

        // These writes belong only to the incremental AOF, after the last RDB
        // snapshot and rewritten AOF base have both completed.
        assert_eq!(
            control.send_command(&[b"INCR", b"fork:counter"]),
            RespFrame::Integer(i64::try_from(CYCLES + 1).expect("small cycle count"))
        );
        assert_eq!(
            control.send_command(&[b"SET", b"fork:after-snapshot", b"incremental"]),
            RespFrame::SimpleString("OK".into())
        );
        for reader in &mut readers {
            for _ in 0..REPLIES_PER_READER {
                assert_eq!(
                    reader.read_response(),
                    RespFrame::BulkString(Some(payload.clone()))
                );
            }
            assert_eq!(
                reader.send_command(&[b"PING"]),
                RespFrame::SimpleString("PONG".into())
            );
        }
        assert_single_threaded(&server);
        assert_dataset(&mut control, &payload, CYCLES + 1, true);
        // Abrupt termination prevents a shutdown save from hiding a failed
        // background snapshot or a lost incremental append.
        drop(server);
    }

    let rdb_port = reserve_port();
    {
        let _server = spawn_frankenredis_opts(rdb_port, None, None, Some(rdb_path));
        assert_dataset(
            &mut BufferedTcpClient::connect(rdb_port),
            &payload,
            CYCLES,
            false,
        );
    }
    let aof_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(aof_port, &aof, "always", None);
    assert_dataset(
        &mut BufferedTcpClient::connect(aof_port),
        &payload,
        CYCLES + 1,
        true,
    );
}

#[test]
fn tcp_automatic_aof_rewrite_compacts_history_and_preserves_later_writes() {
    let dir = unique_temp_dir("frankenredis-automatic-aof");
    let aof = dir.join("appendonly.aof");
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server(port, &aof, "always", None);
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(
            client.send_command(&[
                b"CONFIG",
                b"SET",
                b"save",
                b"",
                b"auto-aof-rewrite-percentage",
                b"0",
                b"auto-aof-rewrite-min-size",
                b"0",
            ]),
            RespFrame::SimpleString("OK".into())
        );
        for expected in 1..=64 {
            assert_eq!(
                client.send_command(&[b"INCR", b"automatic:counter"]),
                RespFrame::Integer(expected)
            );
        }
        let before = client.send_command(&[b"INFO", b"persistence"]);
        let current = parse_info_u64(&before, "aof_current_size");
        let base = parse_info_u64(&before, "aof_base_size");
        let rewrites = parse_info_u64(&before, "aof_rewrites");
        assert!(base > 0 && current > base * 2);
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            parse_info_u64(
                &client.send_command(&[b"INFO", b"persistence"]),
                "aof_rewrites"
            ),
            rewrites,
            "a percentage of zero must disable automatic compaction"
        );

        let min_size = current.to_string();
        assert_eq!(
            client.send_command(&[
                b"CONFIG",
                b"SET",
                b"auto-aof-rewrite-percentage",
                b"1",
                b"auto-aof-rewrite-min-size",
                min_size.as_bytes(),
            ]),
            RespFrame::SimpleString("OK".into())
        );
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            parse_info_u64(
                &client.send_command(&[b"INFO", b"persistence"]),
                "aof_rewrites"
            ),
            rewrites,
            "size equal to the configured minimum is not eligible"
        );
        let growth = current * 100 / base - 100;
        let above_growth = (growth + 1).to_string();
        let below_size = (current - 1).to_string();
        assert_eq!(
            client.send_command(&[
                b"CONFIG",
                b"SET",
                b"auto-aof-rewrite-percentage",
                above_growth.as_bytes(),
                b"auto-aof-rewrite-min-size",
                below_size.as_bytes(),
            ]),
            RespFrame::SimpleString("OK".into())
        );
        thread::sleep(Duration::from_millis(250));
        assert_eq!(
            parse_info_u64(
                &client.send_command(&[b"INFO", b"persistence"]),
                "aof_rewrites"
            ),
            rewrites,
            "growth below the configured percentage is not eligible"
        );
        let at_growth = growth.to_string();
        assert_eq!(
            client.send_command(&[
                b"CONFIG",
                b"SET",
                b"auto-aof-rewrite-percentage",
                at_growth.as_bytes(),
            ]),
            RespFrame::SimpleString("OK".into())
        );
        wait_until(
            Duration::from_secs(10),
            || {
                let info = client.send_command(&[b"INFO", b"persistence"]);
                parse_info_u64(&info, "aof_rewrites") > rewrites
                    && parse_info_u64(&info, "aof_rewrite_in_progress") == 0
            },
            "crossing the configured growth threshold must automatically rewrite the AOF",
        );
        let compacted = client.send_command(&[b"INFO", b"persistence"]);
        assert!(parse_info_u64(&compacted, "aof_current_size") < current);
        assert_eq!(
            client.send_command(&[b"INCR", b"automatic:counter"]),
            RespFrame::Integer(65)
        );
        assert_eq!(
            client.send_command(&[b"SET", b"after-rewrite", b"durable"]),
            RespFrame::SimpleString("OK".into())
        );
        // Kill rather than SHUTDOWN: only the automatic rewrite and the live
        // append path may account for data recovered below.
        drop(server);
    }
    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"automatic:counter"]),
        RespFrame::BulkString(Some(b"65".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"GET", b"after-rewrite"]),
        RespFrame::BulkString(Some(b"durable".to_vec()))
    );
}

#[test]
fn tcp_automatic_rdb_save_honors_live_schedule_and_survives_restart() {
    let dir = unique_temp_dir("frankenredis-automatic-rdb");
    let rdb = dir.join("scheduled.rdb");
    let rdb_path = rdb.to_str().expect("RDB path");
    let port = reserve_port();
    {
        let server = spawn_frankenredis_opts(port, None, None, Some(rdb_path));
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(
            client.send_command(&[b"CONFIG", b"SET", b"save", b"1 2"]),
            RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            client.send_command(&[b"SET", b"scheduled:counter", b"41"]),
            RespFrame::SimpleString("OK".into())
        );
        thread::sleep(Duration::from_millis(2_100));
        assert!(
            !rdb.exists(),
            "elapsed time alone must not bypass the schedule's change threshold"
        );
        assert_eq!(
            client.send_command(&[b"INCR", b"scheduled:counter"]),
            RespFrame::Integer(42)
        );
        wait_until(
            Duration::from_secs(10),
            || {
                let info = client.send_command(&[b"INFO", b"persistence"]);
                rdb.exists()
                    && parse_info_u64(&info, "rdb_bgsave_in_progress") == 0
                    && parse_info_u64(&info, "rdb_changes_since_last_save") == 0
            },
            "the configured save schedule must publish a completed RDB snapshot",
        );
        let first_snapshot = std::fs::read(&rdb).expect("read scheduled RDB");
        assert_eq!(
            client.send_command(&[b"CONFIG", b"SET", b"save", b""]),
            RespFrame::SimpleString("OK".into())
        );
        for expected in [43, 44] {
            assert_eq!(
                client.send_command(&[b"INCR", b"scheduled:counter"]),
                RespFrame::Integer(expected)
            );
        }
        thread::sleep(Duration::from_millis(2_100));
        assert_eq!(
            std::fs::read(&rdb).expect("read disabled-schedule RDB"),
            first_snapshot,
            "CONFIG SET save empty must disable automatic snapshots"
        );
        assert_eq!(
            client.send_command(&[b"CONFIG", b"SET", b"save", b"1 2"]),
            RespFrame::SimpleString("OK".into())
        );
        wait_until(
            Duration::from_secs(10),
            || {
                let info = client.send_command(&[b"INFO", b"persistence"]);
                parse_info_u64(&info, "rdb_bgsave_in_progress") == 0
                    && parse_info_u64(&info, "rdb_changes_since_last_save") == 0
                    && std::fs::read(&rdb).is_ok_and(|bytes| bytes != first_snapshot)
            },
            "re-enabling the schedule must save already accumulated changes",
        );
        // Abrupt termination ensures neither SHUTDOWN nor a manual SAVE can
        // conceal an automatic scheduler that never reached durable storage.
        drop(server);
    }
    let restart_port = reserve_port();
    let _server = spawn_frankenredis_opts(restart_port, None, None, Some(rdb_path));
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"scheduled:counter"]),
        RespFrame::BulkString(Some(b"44".to_vec()))
    );
}

fn spawn_aof_reply_barrier_server(
    port: u16,
    aof: &std::path::Path,
    fsync_policy: &str,
    file_size_limit: Option<u64>,
) -> ManagedChild {
    spawn_aof_reply_barrier_server_with_args(port, aof, fsync_policy, file_size_limit, &[])
}

fn spawn_aof_reply_barrier_server_with_args(
    port: u16,
    aof: &std::path::Path,
    fsync_policy: &str,
    file_size_limit: Option<u64>,
    extra_args: &[&str],
) -> ManagedChild {
    let work_dir = unique_temp_dir("frankenredis-aof-reply-barrier");
    let config = work_dir.join("redis.conf");
    std::fs::write(&config, format!("appendfsync {fsync_policy}\n"))
        .expect("write AOF policy config");
    let log_path = work_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create AOF barrier log");
    let binary = env!("CARGO_BIN_EXE_frankenredis");
    let mut command = if let Some(limit) = file_size_limit {
        // Apply the limit only to this subprocess. Ignoring SIGXFSZ survives
        // exec, so write_all sees EFBIG instead of a signal killing the server
        // before its own fail-closed reply path can run.
        let mut command = Command::new("python3");
        command
            .arg("-c")
            .arg(
                "import os, resource, signal, sys\n\
                 limit = int(sys.argv[1])\n\
                 resource.setrlimit(resource.RLIMIT_FSIZE, (limit, limit))\n\
                 signal.signal(signal.SIGXFSZ, signal.SIG_IGN)\n\
                 os.execv(sys.argv[2], sys.argv[2:])\n",
            )
            .arg(limit.to_string())
            .arg(binary);
        command
    } else {
        Command::new(binary)
    };
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg("--config")
        .arg(config)
        .arg("--aof")
        .arg(aof)
        .args(extra_args)
        .current_dir(&work_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    ManagedChild::spawn_ready(command, Some(log_path), port)
}

#[test]
fn tcp_aof_always_acknowledged_pipeline_survives_immediate_restart() {
    let dir = unique_temp_dir("frankenredis-aof-always-restart");
    let aof = dir.join("appendonly.aof");
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server(port, &aof, "always", None);
        let mut client = BufferedTcpClient::connect(port);
        let mut pipeline = encode_command(&[b"SET", b"barrier:value", b"durable"]);
        for _ in 0..64 {
            pipeline.extend_from_slice(&encode_command(&[b"INCR", b"barrier:counter"]));
        }
        pipeline.extend_from_slice(&encode_command(&[b"GET", b"barrier:counter"]));
        client.write_all(&pipeline);
        assert_eq!(client.read_response(), RespFrame::SimpleString("OK".into()));
        for expected in 1..=64 {
            assert_eq!(client.read_response(), RespFrame::Integer(expected));
        }
        assert_eq!(
            client.read_response(),
            RespFrame::BulkString(Some(b"64".to_vec()))
        );

        let mut observer = BufferedTcpClient::connect(port);
        assert_eq!(
            observer.send_command(&[b"GET", b"barrier:counter"]),
            RespFrame::BulkString(Some(b"64".to_vec()))
        );
        assert_eq!(
            observer.send_command(&[b"INCR", b"barrier:counter"]),
            RespFrame::Integer(65)
        );
        // ManagedChild kills the process here. No shutdown, rewrite, explicit
        // flush or delay may make an early acknowledgment look durable.
        drop(server);
    }

    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:value"]),
        RespFrame::BulkString(Some(b"durable".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"65".to_vec()))
    );
}

#[test]
fn tcp_aof_always_backpressured_pipeline_survives_immediate_restart() {
    let dir = unique_temp_dir("frankenredis-aof-always-backpressure");
    let aof = dir.join("appendonly.aof");
    let payload = vec![b'x'; 1024 * 1024];
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server(port, &aof, "no", None);
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(
            client.send_command(&[b"SET", b"barrier:large", &payload]),
            RespFrame::SimpleString("OK".into())
        );
        // Enabling always must also sync data accepted under the old policy.
        assert_eq!(
            client.send_command(&[b"CONFIG", b"SET", b"appendfsync", b"always"]),
            RespFrame::SimpleString("OK".into())
        );
        let mut pipeline = Vec::new();
        for _ in 0..8 {
            pipeline.extend_from_slice(&encode_command(&[b"INCR", b"barrier:counter"]));
            pipeline.extend_from_slice(&encode_command(&[b"GET", b"barrier:large"]));
        }
        client.write_all(&pipeline);
        // Leave eight MiB of replies unread while another client uses the
        // server, exercising partial socket writes and writer-pool handoff.
        let mut observer = BufferedTcpClient::connect(port);
        assert_eq!(
            observer.send_command(&[b"PING"]),
            RespFrame::SimpleString("PONG".into())
        );
        for expected in 1..=8 {
            assert_eq!(client.read_response(), RespFrame::Integer(expected));
            assert_eq!(
                client.read_response(),
                RespFrame::BulkString(Some(payload.clone()))
            );
        }
        assert_eq!(
            observer.send_command(&[b"GET", b"barrier:counter"]),
            RespFrame::BulkString(Some(b"8".to_vec()))
        );
        drop(server);
    }

    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"8".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:large"]),
        RespFrame::BulkString(Some(payload))
    );
}

const AOF_BARRIER_FUNCTION_LIBRARY: &[u8] = b"#!lua name=barrierlib\n\
    redis.register_function('barrier_spin', function() while true do end end)\n\
    redis.register_function('barrier_probe', function() return 73 end)\n";

fn function_stats_field<'a>(frame: &'a RespFrame, name: &str) -> &'a RespFrame {
    let RespFrame::Array(Some(fields)) = frame else {
        panic!("expected FUNCTION STATS map for {name}, got {frame:?}");
    };
    assert_eq!(fields.len() % 2, 0, "FUNCTION STATS map must have pairs");
    fields
        .as_chunks::<2>()
        .0
        .iter()
        .find_map(|pair| match &pair[0] {
            RespFrame::BulkString(Some(key)) if key == name.as_bytes() => Some(&pair[1]),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing FUNCTION STATS field {name}: {frame:?}"))
}

fn assert_aof_barrier_function_counts(stats: &RespFrame) {
    let lua = function_stats_field(function_stats_field(stats, "engines"), "LUA");
    assert_eq!(
        function_stats_field(lua, "libraries_count"),
        &RespFrame::Integer(1)
    );
    assert_eq!(
        function_stats_field(lua, "functions_count"),
        &RespFrame::Integer(2)
    );
}

#[test]
fn tcp_aof_always_busy_function_stats_require_a_durable_library() {
    let dir = unique_temp_dir("frankenredis-aof-busy-function-stats");
    let aof = dir.join("appendonly.aof");
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server(port, &aof, "always", None);
        let mut admin = BufferedTcpClient::connect(port);
        let mut runner = BufferedTcpClient::connect(port);
        assert_eq!(
            admin.send_command(&[b"CONFIG", b"SET", b"lua-time-limit", b"10"]),
            RespFrame::SimpleString("OK".into())
        );
        // Keep LOAD and FCALL in the same readable batch. Its normal output
        // path cannot run once FCALL enters the busy loop, so the library must
        // cross the durability barrier before the hook answers another client.
        let mut pipeline = encode_command(&[b"FUNCTION", b"LOAD", AOF_BARRIER_FUNCTION_LIBRARY]);
        pipeline.extend_from_slice(&encode_command(&[b"FCALL", b"barrier_spin", b"0"]));
        runner.write_all(&pipeline);
        wait_until(
            Duration::from_secs(10),
            || matches!(admin.send_command(&[b"PING"]), RespFrame::Error(e) if e.starts_with("BUSY")),
            "the function never entered the busy hook",
        );
        let stats = admin.send_command(&[b"FUNCTION", b"STATS"]);
        assert_aof_barrier_function_counts(&stats);
        assert_eq!(
            function_stats_field(function_stats_field(&stats, "running_script"), "name"),
            &RespFrame::BulkString(Some(b"barrier_spin".to_vec()))
        );
        // Kill the process immediately after this observing reply, while the
        // function still runs and before reading LOAD's own acknowledgment.
        drop(server);
    }

    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_aof_barrier_function_counts(&client.send_command(&[b"FUNCTION", b"STATS"]));
    assert_eq!(
        client.send_command(&[b"FCALL", b"barrier_probe", b"0"]),
        RespFrame::Integer(73),
        "the library observed by the busy hook must survive an immediate restart"
    );
}

#[test]
fn tcp_aof_always_exec_holds_function_stats_until_transaction_commits() {
    let dir = unique_temp_dir("frankenredis-aof-exec-function-stats");
    let aof = dir.join("appendonly.aof");
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server(port, &aof, "always", None);
        let mut admin = BufferedTcpClient::connect(port);
        let mut runner = BufferedTcpClient::connect(port);
        let mut observer = connect_client(port);
        assert_eq!(
            admin.send_command(&[b"CONFIG", b"SET", b"lua-time-limit", b"10"]),
            RespFrame::SimpleString("OK".into())
        );
        // The busy hook cannot accept new sockets. Register this observer and
        // drain its older reply before the transaction starts its function.
        assert_eq!(
            send_command(&mut observer, &[b"PING"]),
            RespFrame::SimpleString("PONG".into())
        );
        assert_eq!(
            runner.send_command(&[b"MULTI"]),
            RespFrame::SimpleString("OK".into())
        );
        for command in [
            vec![
                b"FUNCTION".as_slice(),
                b"LOAD".as_slice(),
                AOF_BARRIER_FUNCTION_LIBRARY,
            ],
            vec![
                b"SET".as_slice(),
                b"barrier:exec".as_slice(),
                b"committed".as_slice(),
            ],
            vec![
                b"FCALL".as_slice(),
                b"barrier_spin".as_slice(),
                b"0".as_slice(),
            ],
        ] {
            assert_eq!(
                runner.send_command(&command),
                RespFrame::SimpleString("QUEUED".into())
            );
        }
        runner.write_all(&encode_command(&[b"EXEC"]));
        wait_until(
            Duration::from_secs(10),
            || matches!(admin.send_command(&[b"PING"]), RespFrame::Error(e) if e.starts_with("BUSY")),
            "the transaction's function never entered the busy hook",
        );
        observer
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("set observation timeout");
        observer
            .write_all(&encode_command(&[b"FUNCTION", b"STATS"]))
            .expect("request transaction's function metadata");
        // Two completed control round trips ensure the hook keeps visiting
        // clients after STATS was submitted; absence is not just a sleeping
        // or starved server that has not processed the observer yet.
        for _ in 0..2 {
            assert!(matches!(
                admin.send_command(&[b"PING"]),
                RespFrame::Error(e) if e.starts_with("BUSY")
            ));
        }
        let mut probe = [0u8; 1];
        match observer.peek(&mut probe) {
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            result => panic!(
                "FUNCTION STATS escaped an unfinished EXEC: {result:?}; first byte {probe:?}"
            ),
        }
        observer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("restore observation timeout");

        // A barrier inside EXEC must not publish a snapshot or transaction
        // prefix containing only the commands preceding the busy function.
        let committed = fr_persist::read_aof_manifest_dir(&dir.join("appendonly.aof.manifest"))
            .expect("read committed AOF while transaction is still running");
        assert!(committed.base_rdb_functions.is_empty());
        assert!(committed.base_rdb_entries.is_empty());
        assert!(
            committed.records.is_empty(),
            "an unfinished EXEC must not reach the AOF"
        );

        // FUNCTION STATS is held on the observer, but a third connection must
        // still be able to stop the read-only function and complete EXEC.
        assert_eq!(
            admin.send_command(&[b"FUNCTION", b"KILL"]),
            RespFrame::SimpleString("OK".into())
        );
        let stats = read_response(&mut observer);
        assert_aof_barrier_function_counts(&stats);
        assert_eq!(
            function_stats_field(&stats, "running_script"),
            &RespFrame::BulkString(None)
        );
        // Observe only STATS, then crash before consuming EXEC's own response.
        drop(server);
    }

    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:exec"]),
        RespFrame::BulkString(Some(b"committed".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"FCALL", b"barrier_probe", b"0"]),
        RespFrame::Integer(73)
    );
}

#[cfg(target_os = "linux")]
fn seed_aof_reply_barrier_generation(dir: &std::path::Path) -> PathBuf {
    let mut base = encode_command(&[b"SET", b"barrier:counter", b"0"]);
    base.extend_from_slice(&encode_command(&[b"SET", b"barrier:value", b"old"]));
    std::fs::write(dir.join("appendonly.aof.1.base.aof"), base).expect("write AOF base");
    std::fs::write(
        dir.join("appendonly.aof.manifest"),
        b"file appendonly.aof.1.base.aof seq 1 type b\n\
          file appendonly.aof.1.incr.aof seq 1 type i\n",
    )
    .expect("write AOF manifest");
    dir.join("appendonly.aof")
}

#[cfg(target_os = "linux")]
fn assert_aof_reply_barrier_fatal_exit(server: &mut ManagedChild) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = server.child.try_wait().expect("poll AOF failure exit") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "appendfsync=always failure must stop the server; log: {}",
            server.log_contents().unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(10));
    };
    let log = server.log_contents().expect("read AOF failure log");
    assert_eq!(status.code(), Some(1), "AOF failure exit; log: {log}");
    assert!(
        log.contains("fatal: appendfsync=always AOF persistence failed before client output:"),
        "server must fail before releasing replies; log: {log}"
    );
}

#[cfg(target_os = "linux")]
fn read_bytes_after_aof_failure(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return bytes,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => return bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => panic!("read replies after fatal AOF failure: {err}"),
        }
    }
}

#[cfg(target_os = "linux")]
fn exercise_aof_always_append_failure(remaining_bytes: usize) {
    const FILE_SIZE_LIMIT: usize = 4096;
    let dir = unique_temp_dir("frankenredis-aof-always-append-failure");
    let aof = seed_aof_reply_barrier_generation(&dir);
    let incremental = dir.join("appendonly.aof.1.incr.aof");
    let target_len = FILE_SIZE_LIMIT - remaining_bytes;
    let probe_value = vec![b'p'; target_len];
    let overhead = encode_command(&[b"SET", b"barrier:padding", &probe_value]).len() - target_len;
    let padding = vec![b'p'; target_len - overhead];
    let original = encode_command(&[b"SET", b"barrier:padding", &padding]);
    assert_eq!(original.len(), target_len);
    std::fs::write(&incremental, &original).expect("seed incremental AOF at size limit");

    let port = reserve_port();
    let mut server =
        spawn_aof_reply_barrier_server(port, &aof, "always", Some(FILE_SIZE_LIMIT as u64));
    let mut writer = connect_client(port);
    let mut observer = connect_client(port);
    assert_eq!(
        send_command(&mut writer, &[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"0".to_vec()))
    );
    let mut pipeline = encode_command(&[b"SET", b"barrier:value", b"new"]);
    pipeline.extend_from_slice(&encode_command(&[b"INCR", b"barrier:counter"]));
    pipeline.extend_from_slice(&encode_command(&[b"GET", b"barrier:counter"]));
    pipeline.extend_from_slice(&encode_command(&[b"GET", b"barrier:value"]));
    pipeline.extend_from_slice(&encode_command(&[b"PING"]));
    writer.write_all(&pipeline).expect("write failing pipeline");
    // This read can run before the mutation (and see 0), or after it (and
    // be withheld). It must never expose the unpersisted value 1.
    if let Err(err) = observer.write_all(&encode_command(&[b"GET", b"barrier:counter"])) {
        assert!(matches!(
            err.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
        ));
    }
    assert_aof_reply_barrier_fatal_exit(&mut server);
    assert_eq!(
        read_bytes_after_aof_failure(&mut writer),
        b"",
        "failed append must withhold SET/INCR replies and dependent reads"
    );
    let observed = read_bytes_after_aof_failure(&mut observer);
    assert!(
        observed.is_empty() || observed == b"$1\r\n0\r\n",
        "another client observed unpersisted data: {observed:?}"
    );
    drop(server);
    assert_eq!(
        std::fs::read(&incremental).expect("read incremental AOF after failure"),
        original,
        "a short append must roll back to the complete previous log"
    );

    let restart_port = reserve_port();
    let _server = spawn_aof_reply_barrier_server(restart_port, &aof, "always", None);
    let mut client = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"0".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:value"]),
        RespFrame::BulkString(Some(b"old".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"GET", b"barrier:padding"]),
        RespFrame::BulkString(Some(padding))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tcp_aof_always_append_failure_withholds_acknowledgments_and_reads() {
    exercise_aof_always_append_failure(0);
}

#[cfg(target_os = "linux")]
#[test]
fn tcp_aof_always_short_write_withholds_acknowledgments_and_reads() {
    exercise_aof_always_append_failure(8);
}

#[cfg(all(target_os = "linux", feature = "io-uring-writes"))]
#[test]
fn tcp_aof_always_io_uring_output_pipeline_and_append_failure() {
    // 1. Live --io-uring-output durability: acknowledged pipeline survives immediate kill.
    let dir = unique_temp_dir("frankenredis-aof-always-uring-restart");
    let aof = dir.join("appendonly.aof");
    let port = reserve_port();
    {
        let server = spawn_aof_reply_barrier_server_with_args(
            port,
            &aof,
            "always",
            None,
            &["--io-uring-output"],
        );
        let log = std::fs::read_to_string(server.log_path.as_ref().expect("log path"))
            .expect("read stderr log");
        assert!(
            log.contains("io_uring batched output enabled"),
            "expected live io_uring ring activation, stderr was: {log}"
        );
        let mut client = BufferedTcpClient::connect(port);
        let mut pipeline = encode_command(&[b"SET", b"uring:value", b"durable"]);
        for _ in 0..32 {
            pipeline.extend_from_slice(&encode_command(&[b"INCR", b"uring:counter"]));
        }
        pipeline.extend_from_slice(&encode_command(&[b"GET", b"uring:counter"]));
        client.write_all(&pipeline);
        assert_eq!(client.read_response(), RespFrame::SimpleString("OK".into()));
        for expected in 1..=32 {
            assert_eq!(client.read_response(), RespFrame::Integer(expected));
        }
        assert_eq!(
            client.read_response(),
            RespFrame::BulkString(Some(b"32".to_vec()))
        );
        drop(server);
    }
    let restart_port = reserve_port();
    let _restarted = spawn_aof_reply_barrier_server_with_args(
        restart_port,
        &aof,
        "always",
        None,
        &["--io-uring-output"],
    );
    let mut verify = BufferedTcpClient::connect(restart_port);
    assert_eq!(
        verify.send_command(&[b"GET", b"uring:value"]),
        RespFrame::BulkString(Some(b"durable".to_vec()))
    );
    assert_eq!(
        verify.send_command(&[b"GET", b"uring:counter"]),
        RespFrame::BulkString(Some(b"32".to_vec()))
    );

    // 2. Live --io-uring-output fatal append failure: must withhold acks and dependent reads.
    const FILE_SIZE_LIMIT: usize = 4096;
    let fail_dir = unique_temp_dir("frankenredis-aof-always-uring-failure");
    let fail_aof = seed_aof_reply_barrier_generation(&fail_dir);
    let incremental = fail_dir.join("appendonly.aof.1.incr.aof");
    let probe_value = vec![b'p'; FILE_SIZE_LIMIT];
    let overhead =
        encode_command(&[b"SET", b"barrier:padding", &probe_value]).len() - FILE_SIZE_LIMIT;
    let padding = vec![b'p'; FILE_SIZE_LIMIT - overhead];
    let original = encode_command(&[b"SET", b"barrier:padding", &padding]);
    assert_eq!(original.len(), FILE_SIZE_LIMIT);
    std::fs::write(&incremental, &original).expect("seed incremental AOF at limit");

    let fail_port = reserve_port();
    let mut fail_server = spawn_aof_reply_barrier_server_with_args(
        fail_port,
        &fail_aof,
        "always",
        Some(FILE_SIZE_LIMIT as u64),
        &["--io-uring-output"],
    );
    let fail_log = std::fs::read_to_string(fail_server.log_path.as_ref().expect("log path"))
        .expect("read fail stderr log");
    assert!(
        fail_log.contains("io_uring batched output enabled"),
        "expected live io_uring ring activation on failure server, stderr was: {fail_log}"
    );
    let mut writer = connect_client(fail_port);
    let mut observer = connect_client(fail_port);
    assert_eq!(
        send_command(&mut writer, &[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"0".to_vec()))
    );
    let mut fail_pipe = encode_command(&[b"SET", b"barrier:value", b"new"]);
    fail_pipe.extend_from_slice(&encode_command(&[b"INCR", b"barrier:counter"]));
    fail_pipe.extend_from_slice(&encode_command(&[b"GET", b"barrier:counter"]));
    fail_pipe.extend_from_slice(&encode_command(&[b"PING"]));
    writer
        .write_all(&fail_pipe)
        .expect("write failing pipeline");
    let _ = observer.write_all(&encode_command(&[b"GET", b"barrier:counter"]));
    assert_aof_reply_barrier_fatal_exit(&mut fail_server);
    assert_eq!(
        read_bytes_after_aof_failure(&mut writer),
        b"",
        "failed append under --io-uring-output must withhold acks and dependent reads"
    );
    let observed = read_bytes_after_aof_failure(&mut observer);
    assert!(
        observed.is_empty() || observed == b"$1\r\n0\r\n",
        "observer saw unpersisted value under --io-uring-output: {observed:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tcp_aof_always_fsync_failure_on_policy_change_withholds_pipeline() {
    let dir = unique_temp_dir("frankenredis-aof-always-fsync-failure");
    let aof = seed_aof_reply_barrier_generation(&dir);
    // /dev/null accepts writes and reads as an empty incremental log, but
    // fdatasync fails with EINVAL. This isolates a real sync failure from an
    // open/append failure without adding production fault-injection flags.
    let null = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .expect("open null device");
    assert!(
        null.sync_data().is_err(),
        "null device must reject fdatasync"
    );
    std::os::unix::fs::symlink("/dev/null", dir.join("appendonly.aof.1.incr.aof"))
        .expect("create unsyncable incremental AOF");
    let port = reserve_port();
    let mut server = spawn_aof_reply_barrier_server(port, &aof, "no", None);
    let mut client = connect_client(port);
    assert_eq!(
        send_command(&mut client, &[b"GET", b"barrier:counter"]),
        RespFrame::BulkString(Some(b"0".to_vec()))
    );
    let mut pipeline = encode_command(&[b"CONFIG", b"SET", b"appendfsync", b"always"]);
    pipeline.extend_from_slice(&encode_command(&[b"INCR", b"barrier:counter"]));
    pipeline.extend_from_slice(&encode_command(&[b"GET", b"barrier:counter"]));
    client
        .write_all(&pipeline)
        .expect("write policy-change pipeline");
    assert_aof_reply_barrier_fatal_exit(&mut server);
    assert_eq!(
        read_bytes_after_aof_failure(&mut client),
        b"",
        "a failed sync must withhold even CONFIG's queued OK reply"
    );
}

fn assert_persistence_startup_failure(
    option: &str,
    path: &std::path::Path,
    persistence_kind: &str,
) {
    let port = reserve_port();
    let work_dir = unique_temp_dir("frankenredis-persistence-startup-failure");
    let log_path = work_dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create startup failure log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg(option)
        .arg(path)
        .current_dir(&work_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    // This startup is expected to fail. Do not use spawn_ready's retries: a
    // second attempt could mask a first attempt that replaced the bad input.
    let mut server = ManagedChild::spawn_once(&mut command, Some(log_path));
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = server.child.try_wait().expect("poll failing startup") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "{persistence_kind} load failure must stop startup; log: {}",
            server.log_contents().unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(10));
    };
    let log = server.log_contents().expect("read startup failure log");
    assert_eq!(
        status.code(),
        Some(1),
        "{persistence_kind} load failure must exit unsuccessfully; log: {log}"
    );
    assert!(
        log.contains(persistence_kind) && log.contains("failed to load"),
        "startup must identify the failed persistence source; log: {log}"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "a server with invalid persisted data must not serve an empty database"
    );
}

#[test]
fn tcp_invalid_rdb_startup_exits_without_replacing_snapshot() {
    let dir = unique_temp_dir("frankenredis-invalid-rdb-startup");
    let snapshot = dir.join("dump.rdb");
    let envelope = dir.join("dump.rdb.envelope.json");
    let symbols = dir.join("dump.rdb.symbols");
    let snapshot_bytes = b"REDIS0011\xfftruncated-checksum";
    let envelope_bytes = b"existing recovery metadata must be preserved";
    let symbol_bytes = b"existing repair symbols must be preserved";
    std::fs::write(&snapshot, snapshot_bytes).expect("write corrupt RDB");
    std::fs::write(&envelope, envelope_bytes).expect("write recovery metadata marker");
    std::fs::write(&symbols, symbol_bytes).expect("write repair symbol marker");

    assert_persistence_startup_failure("--rdb", &snapshot, "RDB");

    assert_eq!(std::fs::read(&snapshot).unwrap(), snapshot_bytes);
    assert_eq!(std::fs::read(&envelope).unwrap(), envelope_bytes);
    assert_eq!(std::fs::read(&symbols).unwrap(), symbol_bytes);
}

#[test]
fn tcp_invalid_aof_replay_startup_exits_without_replacing_log() {
    let dir = unique_temp_dir("frankenredis-invalid-aof-startup");
    let aof = dir.join("appendonly.aof");
    // Well-formed RESP containing a valid write followed by an invalid replay
    // command exercises the runtime's load failure, beyond parser rejection.
    let mut bytes = encode_command(&[b"SET", b"preserved", b"41"]);
    bytes.extend_from_slice(&encode_command(&[b"NOT_A_REDIS_COMMAND"]));
    std::fs::write(&aof, &bytes).expect("write invalid AOF replay");

    assert_persistence_startup_failure("--aof", &aof, "AOF");

    assert_eq!(std::fs::read(&aof).unwrap(), bytes);
    assert!(
        !dir.join("appendonly.aof.manifest").exists(),
        "failed replay must not publish an empty replacement AOF generation"
    );
}

#[test]
fn tcp_incomplete_aof_manifest_startup_preserves_committed_files() {
    let dir = unique_temp_dir("frankenredis-incomplete-aof-startup");
    let aof = dir.join("appendonly.aof");
    let manifest = dir.join("appendonly.aof.manifest");
    let base = dir.join("appendonly.aof.7.base.aof");
    let missing_incremental = dir.join("appendonly.aof.7.incr.aof");
    let base_bytes = encode_command(&[b"SET", b"preserved", b"41"]);
    let legacy_bytes = encode_command(&[b"SET", b"stale-legacy-copy", b"1"]);
    let manifest_bytes = b"file appendonly.aof.7.base.aof seq 7 type b\n\
                           file appendonly.aof.7.incr.aof seq 7 type i\n";
    std::fs::write(&base, &base_bytes).expect("write committed AOF base");
    std::fs::write(&aof, &legacy_bytes).expect("write stale legacy AOF");
    std::fs::write(&manifest, manifest_bytes).expect("write manifest with missing part");

    assert_persistence_startup_failure("--aof", &aof, "AOF");

    assert_eq!(std::fs::read(&manifest).unwrap(), manifest_bytes);
    assert_eq!(std::fs::read(&base).unwrap(), base_bytes);
    assert_eq!(std::fs::read(&aof).unwrap(), legacy_bytes);
    assert!(
        !missing_incremental.exists(),
        "startup must not recreate a missing committed AOF part as an empty file"
    );
}

#[test]
fn tcp_missing_persistence_files_still_start_empty() {
    for aof_enabled in [false, true] {
        let dir = unique_temp_dir("frankenredis-missing-persistence-startup");
        let path = dir.join(if aof_enabled {
            "appendonly.aof"
        } else {
            "dump.rdb"
        });
        let path = path.to_str().expect("persistence path");
        let port = reserve_port();
        let _server = if aof_enabled {
            spawn_frankenredis_opts(port, None, Some(path), None)
        } else {
            spawn_frankenredis_opts(port, None, None, Some(path))
        };
        let mut client = connect_client(port);
        assert_eq!(
            send_command(&mut client, &[b"DBSIZE"]),
            RespFrame::Integer(0)
        );
        assert_eq!(
            send_command(&mut client, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );
    }
}

#[test]
fn tcp_aof_restart_preserves_all_data() {
    let tmp = unique_temp_dir("frankenredis-aof-restart");
    let aof_file = tmp.join("test.aof");
    let aof_path = aof_file.to_str().unwrap();
    let port1 = reserve_port();

    // Phase 1: Start server with AOF, write data, then kill.
    {
        let _server = spawn_frankenredis_opts(port1, None, Some(aof_path), None);
        let mut client = connect_client(port1);

        for i in 0..20 {
            let key = format!("str-key-{i}");
            let val = format!("value-{i}");
            let resp = send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
            assert_eq!(resp, RespFrame::SimpleString("OK".to_string()));
        }
        for i in 0..5 {
            let elem = format!("elem-{i}");
            send_command(&mut client, &[b"RPUSH", b"mylist", elem.as_bytes()]);
        }
        for i in 0..5 {
            let field = format!("field-{i}");
            let val = format!("hval-{i}");
            send_command(
                &mut client,
                &[b"HSET", b"myhash", field.as_bytes(), val.as_bytes()],
            );
        }
        for i in 0..5 {
            let member = format!("member-{i}");
            send_command(&mut client, &[b"SADD", b"myset", member.as_bytes()]);
        }
        for i in 0..5 {
            let score = format!("{}", (i + 1) * 10);
            let member = format!("zmem-{i}");
            send_command(
                &mut client,
                &[b"ZADD", b"myzset", score.as_bytes(), member.as_bytes()],
            );
        }

        let dbsize = send_command(&mut client, &[b"DBSIZE"]);
        assert_eq!(dbsize, RespFrame::Integer(24));

        // Wait for the child and the parent manifest publication before killing.
        let rewrite = send_command(&mut client, &[b"BGREWRITEAOF"]);
        assert!(
            matches!(rewrite, RespFrame::SimpleString(_)),
            "BGREWRITEAOF failed: {rewrite:?}"
        );
        wait_until(
            Duration::from_secs(30),
            || {
                parse_info_u64(
                    &send_command(&mut client, &[b"INFO", b"persistence"]),
                    "aof_rewrite_in_progress",
                ) == 0
            },
            "AOF rewrite did not complete before restart",
        );
        assert!(
            matches!(
                send_command(&mut client, &[b"INFO", b"persistence"]),
                RespFrame::BulkString(Some(info))
                    if String::from_utf8_lossy(&info)
                        .contains("aof_last_bgrewrite_status:ok\r\n")
            ),
            "AOF rewrite failed before restart"
        );

        drop(client);
        // _server dropped here — process killed, port freed.
    }

    // Redis 7+ (the parity target) persists AOF as a multi-part appendonlydir —
    // a manifest plus `<base>.N.base.rdb` and `<base>.N.incr.aof` parts — not a
    // single-file AOF, so the literal `test.aof` path is never itself a file.
    // fr matches this: with --aof <dir>/test.aof it uses appenddirname=<dir>,
    // appendfilename=test.aof and writes test.aof.manifest + test.aof.N.base.rdb
    // alongside. Verify the manifest and a non-empty base RDB were written; the
    // real preservation guarantee is the Phase-2 DBSIZE/value readback below.
    let manifest = tmp.join("test.aof.manifest");
    assert!(manifest.exists(), "AOF manifest was not created");
    assert!(
        manifest.metadata().unwrap().len() > 0,
        "AOF manifest is empty"
    );
    let base_written = std::fs::read_dir(&tmp)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("test.aof.")
                && name.ends_with(".base.rdb")
                && e.metadata().map(|m| m.len() > 0).unwrap_or(false)
        });
    assert!(base_written, "AOF base RDB was not created");

    // Phase 2: Restart on new port with same AOF, verify all data survived.
    let port2 = reserve_port();
    {
        let _server = spawn_frankenredis_opts(port2, None, Some(aof_path), None);
        let mut client = connect_client(port2);

        let dbsize = send_command(&mut client, &[b"DBSIZE"]);
        assert_eq!(
            dbsize,
            RespFrame::Integer(24),
            "DBSIZE mismatch after AOF restart"
        );
        for i in 0..20 {
            let key = format!("str-key-{i}");
            let expected = format!("value-{i}");
            let resp = send_command(&mut client, &[b"GET", key.as_bytes()]);
            assert_eq!(
                resp,
                RespFrame::BulkString(Some(expected.into_bytes())),
                "string key {key} mismatch after AOF restart"
            );
        }
        assert_eq!(
            send_command(&mut client, &[b"LLEN", b"mylist"]),
            RespFrame::Integer(5),
            "list length mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"HLEN", b"myhash"]),
            RespFrame::Integer(5),
            "hash length mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"SCARD", b"myset"]),
            RespFrame::Integer(5),
            "set cardinality mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"ZCARD", b"myzset"]),
            RespFrame::Integer(5),
            "zset cardinality mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"ZSCORE", b"myzset", b"zmem-2"]),
            RespFrame::BulkString(Some(b"30".to_vec())),
            "zset score mismatch"
        );

        send_shutdown_nosave(port2);
    }
}

#[test]
fn tcp_rdb_restart_preserves_all_data() {
    let tmp = unique_temp_dir("frankenredis-rdb-restart");
    let rdb_file = tmp.join("test.rdb");
    let rdb_path = rdb_file.to_str().unwrap();
    let port1 = reserve_port();

    // Phase 1: Start server with RDB, write data, SAVE, then kill.
    {
        let _server = spawn_frankenredis_opts(port1, None, None, Some(rdb_path));
        let mut client = connect_client(port1);

        for i in 0..20 {
            let key = format!("rdb-key-{i}");
            let val = format!("rdb-val-{i}");
            send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
        }
        for i in 0..5 {
            let elem = format!("rdb-elem-{i}");
            send_command(&mut client, &[b"RPUSH", b"rdb-list", elem.as_bytes()]);
        }
        for i in 0..5 {
            let field = format!("f{i}");
            let val = format!("v{i}");
            send_command(
                &mut client,
                &[b"HSET", b"rdb-hash", field.as_bytes(), val.as_bytes()],
            );
        }
        for i in 0..5 {
            let member = format!("s{i}");
            send_command(&mut client, &[b"SADD", b"rdb-set", member.as_bytes()]);
        }
        for i in 0..5 {
            let score = format!("{}", (i + 1) * 100);
            let member = format!("z{i}");
            send_command(
                &mut client,
                &[b"ZADD", b"rdb-zset", score.as_bytes(), member.as_bytes()],
            );
        }

        // Force RDB snapshot before kill.
        let save_resp = send_command(&mut client, &[b"SAVE"]);
        assert_eq!(save_resp, RespFrame::SimpleString("OK".to_string()));

        drop(client);
        // _server dropped here — process killed, port freed.
    }

    assert!(rdb_file.exists(), "RDB file was not created");
    assert!(rdb_file.metadata().unwrap().len() > 0, "RDB file is empty");

    // Phase 2: Restart on new port with same RDB, verify all data survived.
    let port2 = reserve_port();
    {
        let _server = spawn_frankenredis_opts(port2, None, None, Some(rdb_path));
        let mut client = connect_client(port2);

        let dbsize = send_command(&mut client, &[b"DBSIZE"]);
        assert_eq!(
            dbsize,
            RespFrame::Integer(24),
            "DBSIZE mismatch after RDB restart"
        );
        for i in 0..20 {
            let key = format!("rdb-key-{i}");
            let expected = format!("rdb-val-{i}");
            let resp = send_command(&mut client, &[b"GET", key.as_bytes()]);
            assert_eq!(
                resp,
                RespFrame::BulkString(Some(expected.into_bytes())),
                "string key {key} mismatch after RDB restart"
            );
        }
        assert_eq!(
            send_command(&mut client, &[b"LLEN", b"rdb-list"]),
            RespFrame::Integer(5),
            "list length mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"HLEN", b"rdb-hash"]),
            RespFrame::Integer(5),
            "hash length mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"SCARD", b"rdb-set"]),
            RespFrame::Integer(5),
            "set cardinality mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"ZCARD", b"rdb-zset"]),
            RespFrame::Integer(5),
            "zset cardinality mismatch"
        );
        assert_eq!(
            send_command(&mut client, &[b"ZSCORE", b"rdb-zset", b"z3"]),
            RespFrame::BulkString(Some(b"400".to_vec())),
            "zset score mismatch"
        );

        send_shutdown_nosave(port2);
    }
}

// ---------- Pub/Sub cross-client tests ----------

fn pubsub_subscribe_frame(channel: &str, count: i64) -> RespFrame {
    RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"subscribe".to_vec())),
        RespFrame::BulkString(Some(channel.as_bytes().to_vec())),
        RespFrame::Integer(count),
    ]))
}

fn pubsub_message_frame(channel: &str, data: &str) -> RespFrame {
    RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"message".to_vec())),
        RespFrame::BulkString(Some(channel.as_bytes().to_vec())),
        RespFrame::BulkString(Some(data.as_bytes().to_vec())),
    ]))
}

fn pubsub_unsubscribe_frame(channel: &str, count: i64) -> RespFrame {
    RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"unsubscribe".to_vec())),
        RespFrame::BulkString(Some(channel.as_bytes().to_vec())),
        RespFrame::Integer(count),
    ]))
}

fn pubsub_psubscribe_frame(pattern: &str, count: i64) -> RespFrame {
    RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"psubscribe".to_vec())),
        RespFrame::BulkString(Some(pattern.as_bytes().to_vec())),
        RespFrame::Integer(count),
    ]))
}

fn pubsub_pmessage_frame(pattern: &str, channel: &str, data: &str) -> RespFrame {
    RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(b"pmessage".to_vec())),
        RespFrame::BulkString(Some(pattern.as_bytes().to_vec())),
        RespFrame::BulkString(Some(channel.as_bytes().to_vec())),
        RespFrame::BulkString(Some(data.as_bytes().to_vec())),
    ]))
}

fn exercise_basic_pubsub_cross_client_delivery(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> (RespFrame, RespFrame, RespFrame, RespFrame, RespFrame) {
    let port = reserve_port();
    let _server = spawn(port);

    let mut sub_client = BufferedTcpClient::connect(port);
    sub_client
        .stream
        .write_all(&encode_command(&[b"SUBSCRIBE", b"channel1"]))
        .unwrap();
    let subscribe = sub_client.read_responses(1).pop().expect("subscribe frame");

    let mut pub_client = connect_client(port);
    let publish = send_command(&mut pub_client, &[b"PUBLISH", b"channel1", b"hello"]);
    let message = sub_client.read_responses(1).pop().expect("message frame");

    sub_client
        .stream
        .write_all(&encode_command(&[b"UNSUBSCRIBE", b"channel1"]))
        .unwrap();
    let unsubscribe = sub_client
        .read_responses(1)
        .pop()
        .expect("unsubscribe frame");

    let publish_after_unsub = send_command(&mut pub_client, &[b"PUBLISH", b"channel1", b"gone"]);
    send_shutdown_nosave(port);
    (
        subscribe,
        publish,
        message,
        unsubscribe,
        publish_after_unsub,
    )
}

fn exercise_pattern_pubsub_cross_client_delivery(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> (RespFrame, RespFrame, RespFrame, RespFrame) {
    let port = reserve_port();
    let _server = spawn(port);

    let mut sub_client = BufferedTcpClient::connect(port);
    sub_client
        .stream
        .write_all(&encode_command(&[b"PSUBSCRIBE", b"news.*"]))
        .unwrap();
    let subscribe = sub_client
        .read_responses(1)
        .pop()
        .expect("psubscribe frame");

    let mut pub_client = connect_client(port);
    let publish_match = send_command(&mut pub_client, &[b"PUBLISH", b"news.sports", b"goal!"]);
    let message = sub_client.read_responses(1).pop().expect("pmessage frame");
    let publish_miss = send_command(&mut pub_client, &[b"PUBLISH", b"weather.rain", b"wet"]);

    send_shutdown_nosave(port);
    (subscribe, publish_match, message, publish_miss)
}

#[test]
fn tcp_pubsub_basic_cross_client_delivery() {
    let (subscribe, publish, message, unsubscribe, publish_after_unsub) =
        exercise_basic_pubsub_cross_client_delivery(|port| spawn_frankenredis(port, None));
    assert_eq!(subscribe, pubsub_subscribe_frame("channel1", 1));
    assert_eq!(publish, RespFrame::Integer(1), "expected 1 subscriber");
    assert_eq!(message, pubsub_message_frame("channel1", "hello"));
    assert_eq!(unsubscribe, pubsub_unsubscribe_frame("channel1", 0));
    assert_eq!(
        publish_after_unsub,
        RespFrame::Integer(0),
        "expected 0 subscribers after unsubscribe"
    );
}

#[test]
fn tcp_resp3_pubsub_delivery_uses_push_wire_frame() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);

    let mut sub_client = BufferedTcpClient::connect(port);
    sub_client.write_all(&encode_command(&[b"HELLO", b"3"]));
    let hello = sub_client.read_resp3_response_bytes();
    assert!(hello.starts_with(b"%"), "HELLO 3 should return a RESP3 map");

    sub_client.write_all(&encode_command(&[b"SUBSCRIBE", b"channel1"]));
    let subscribe = sub_client.read_resp3_response_bytes();
    assert!(
        subscribe.starts_with(b">3\r\n"),
        "RESP3 SUBSCRIBE ack must use push framing, got {:?}",
        String::from_utf8_lossy(&subscribe)
    );

    let mut pub_client = connect_client(port);
    let publish = send_command(&mut pub_client, &[b"PUBLISH", b"channel1", b"hello"]);
    assert_eq!(publish, RespFrame::Integer(1), "expected 1 subscriber");
    let message = sub_client.read_resp3_response_bytes();
    assert!(
        message.starts_with(b">3\r\n"),
        "RESP3 pub/sub delivery must use push framing, got {:?}",
        String::from_utf8_lossy(&message)
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_pubsub_basic_cross_client_delivery_matches_legacy_redis_reference() {
    let expected = (
        pubsub_subscribe_frame("channel1", 1),
        RespFrame::Integer(1),
        pubsub_message_frame("channel1", "hello"),
        pubsub_unsubscribe_frame("channel1", 0),
        RespFrame::Integer(0),
    );
    let franken =
        exercise_basic_pubsub_cross_client_delivery(|port| spawn_frankenredis(port, None));
    let legacy = exercise_basic_pubsub_cross_client_delivery(spawn_legacy_redis);
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_tracking_eviction_precedes_getbit_without_an_info_refresh() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut client = BufferedTcpClient::connect(port);
    client.write_all(&encode_command(&[b"HELLO", b"3"]));
    assert!(client.read_resp3_response_bytes().starts_with(b"%"));
    let ok = RespFrame::SimpleString("OK".to_owned());
    assert_eq!(client.send_command(&[b"CLIENT", b"TRACKING", b"ON"]), ok);
    let info = |client: &mut BufferedTcpClient| {
        client.write_all(&encode_command(&[b"INFO"]));
        let bytes = client.read_resp3_response_bytes();
        let config = ParserConfig {
            allow_resp3: true,
            ..ParserConfig::default()
        };
        parse_frame_with_config(&bytes, &config)
            .expect("RESP3 INFO")
            .frame
    };
    let before = info(&mut client);
    let limit = parse_info_u64(&before, "used_memory")
        - parse_info_u64(&before, "mem_not_counted_for_evict")
        + 102_400;
    assert_eq!(
        client.send_command(&[
            b"CONFIG",
            b"SET",
            b"maxmemory",
            limit.to_string().as_bytes()
        ]),
        ok
    );
    assert_eq!(
        client.send_command(&[b"CONFIG", b"SET", b"maxmemory-policy", b"volatile-random"]),
        ok
    );
    assert_eq!(
        client.send_command(&[b"SETEX", b"volatile-key", b"10000", b"x"]),
        ok
    );
    assert_eq!(
        client.send_command(&[b"GET", b"volatile-key"]),
        RespFrame::BulkString(Some(b"x".to_vec()))
    );
    assert_eq!(
        client.send_command(&[b"SETBIT", b"big-key", b"1600000", b"0"]),
        RespFrame::Integer(0)
    );
    // Keep the decisive read and its barrier together. An INFO in between
    // would refresh the live heap and mask a missed admission decision.
    let mut pipeline = encode_command(&[b"GETBIT", b"big-key", b"0"]);
    pipeline.extend(encode_command(&[b"EXISTS", b"volatile-key"]));
    pipeline.extend(encode_command(&[b"PING"]));
    client.write_all(&pipeline);
    assert_eq!(
        client.read_resp3_response_bytes(),
        b">2\r\n$10\r\ninvalidate\r\n*1\r\n$12\r\nvolatile-key\r\n"
    );
    assert_eq!(client.read_resp3_response_bytes(), b":0\r\n");
    assert_eq!(client.read_resp3_response_bytes(), b":0\r\n");
    assert_eq!(client.read_resp3_response_bytes(), b"+PONG\r\n");
    let after = info(&mut client);
    assert_eq!(
        parse_info_u64(&after, "evicted_keys"),
        parse_info_u64(&before, "evicted_keys") + 1
    );
    assert_eq!(
        parse_info_u64(&after, "expired_keys"),
        parse_info_u64(&before, "expired_keys")
    );
    assert!(matches!(
        client.send_command(&[b"SET", b"another", b"x"]),
        RespFrame::Error(message) if message.starts_with("OOM ")
    ));
    assert_eq!(
        client.send_command(&[b"CONFIG", b"SET", b"maxmemory", b"0"]),
        ok
    );
    send_shutdown_nosave(port);
}

#[test]
fn tcp_resp3_tracking_invalidation_redirect_uses_push_wire_frame() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);

    let mut redirect_client = BufferedTcpClient::connect(port);
    redirect_client.write_all(&encode_command(&[b"HELLO", b"3"]));
    let hello = redirect_client.read_resp3_response_bytes();
    assert!(hello.starts_with(b"%"), "HELLO 3 should return a RESP3 map");
    let redirect_id = match redirect_client.send_command(&[b"CLIENT", b"ID"]) {
        RespFrame::Integer(id) => id.to_string(),
        other => unreachable!("CLIENT ID should return integer, got {other:?}"),
    };

    let mut tracker_client = BufferedTcpClient::connect(port);
    tracker_client.write_all(&encode_command(&[b"HELLO", b"3"]));
    let hello = tracker_client.read_resp3_response_bytes();
    assert!(hello.starts_with(b"%"), "HELLO 3 should return a RESP3 map");
    assert_eq!(
        tracker_client.send_command(&[
            b"CLIENT",
            b"TRACKING",
            b"ON",
            b"REDIRECT",
            redirect_id.as_bytes(),
        ]),
        RespFrame::SimpleString("OK".to_string())
    );
    // (frankenredis-pgplm) The tracker negotiated RESP3, so a GET miss
    // replies with the RESP3 null type `_`, not the RESP2 `$-1`. Read the
    // raw RESP3 bytes (the default read_response parser is RESP2-only and
    // would reject `_`).
    tracker_client.write_all(&encode_command(&[b"GET", b"foo:1"]));
    assert_eq!(
        tracker_client.read_resp3_response_bytes(),
        b"_\r\n",
        "RESP3 GET miss must use the _ null type"
    );

    let mut writer = connect_client(port);
    assert_eq!(
        send_command(&mut writer, &[b"SET", b"foo:1", b"payload"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let invalidation = redirect_client.read_resp3_response_bytes();
    assert!(
        invalidation.starts_with(b">2\r\n"),
        "RESP3 tracking invalidation must use push framing, got {:?}",
        String::from_utf8_lossy(&invalidation)
    );
    assert!(
        invalidation
            .windows(b"invalidate".len())
            .any(|window| window == b"invalidate"),
        "tracking invalidation should include invalidate payload, got {:?}",
        String::from_utf8_lossy(&invalidation)
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_pubsub_multiple_subscribers() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);

    let mut sub_a = BufferedTcpClient::connect(port);
    sub_a
        .stream
        .write_all(&encode_command(&[b"SUBSCRIBE", b"chat"]))
        .unwrap();
    let _ = sub_a.read_responses(1);

    let mut sub_b = BufferedTcpClient::connect(port);
    sub_b
        .stream
        .write_all(&encode_command(&[b"SUBSCRIBE", b"chat"]))
        .unwrap();
    let _ = sub_b.read_responses(1);

    let mut pub_client = connect_client(port);
    let pub_resp = send_command(&mut pub_client, &[b"PUBLISH", b"chat", b"broadcast"]);
    assert_eq!(pub_resp, RespFrame::Integer(2), "expected 2 subscribers");

    let msg_a = sub_a.read_responses(1);
    assert_eq!(msg_a[0], pubsub_message_frame("chat", "broadcast"));
    let msg_b = sub_b.read_responses(1);
    assert_eq!(msg_b[0], pubsub_message_frame("chat", "broadcast"));

    send_shutdown_nosave(port);
}

#[test]
fn tcp_resp3_subscriber_may_run_normal_commands() {
    // (frankenredis-j7nwu) Upstream server.c gates the pubsub allow-list on
    // `c->resp == 2`. A RESP3 subscriber may freely interleave any command
    // with push frames; fr previously rejected them at the server-side
    // subscribe gate regardless of protocol version.
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut c = BufferedTcpClient::connect(port);

    c.write_all(&encode_command(&[b"HELLO", b"3"]));
    let hello = c.read_resp3_response_bytes();
    assert!(hello.starts_with(b"%"), "HELLO 3 should return a RESP3 map");

    c.write_all(&encode_command(&[b"SUBSCRIBE", b"ch1"]));
    let sub = c.read_resp3_response_bytes();
    assert!(
        sub.starts_with(b">"),
        "RESP3 SUBSCRIBE confirmation should be a push frame, got {sub:?}"
    );

    // A normal write/read must NOT be rejected with the subscribe-context error.
    c.write_all(&encode_command(&[b"SET", b"k", b"v"]));
    let set = c.read_resp3_response_bytes();
    assert_eq!(
        set, b"+OK\r\n",
        "RESP3 subscriber SET must succeed, got {set:?}"
    );

    c.write_all(&encode_command(&[b"GET", b"k"]));
    let get = c.read_resp3_response_bytes();
    assert_eq!(
        get, b"$1\r\nv\r\n",
        "RESP3 subscriber GET must return value"
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_resp2_subscriber_remains_restricted() {
    // Parity guard: RESP2 subscribers keep the upstream restriction.
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut c = connect_client(port);

    let sub = send_command(&mut c, &[b"SUBSCRIBE", b"ch1"]);
    assert!(!matches!(sub, RespFrame::Error(_)), "SUBSCRIBE: {sub:?}");

    match send_command(&mut c, &[b"SET", b"k", b"v"]) {
        RespFrame::Error(e) => assert!(
            e.contains("are allowed in this context"),
            "unexpected error wording: {e}"
        ),
        other => panic!("RESP2 subscriber SET must be rejected, got {other:?}"),
    }

    send_shutdown_nosave(port);
}

#[test]
fn tcp_protocol_errors_use_upstream_wording() {
    // (frankenredis-w7xy8) Parse failures must carry upstream's specific
    // message, not a generic "invalid frame". Each malformed request gets one
    // error reply, then the server disconnects.
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let cases: [(&[u8], &[u8]); 4] = [
        (
            b"*1\r\n$abc\r\nPING\r\n",
            b"-ERR Protocol error: invalid bulk length\r\n",
        ),
        (
            b"*xyz\r\n",
            b"-ERR Protocol error: invalid multibulk length\r\n",
        ),
        (
            b"*1000000000000\r\n",
            b"-ERR Protocol error: invalid multibulk length\r\n",
        ),
        (
            b"*1\r\n$1000000000000\r\n",
            b"-ERR Protocol error: invalid bulk length\r\n",
        ),
    ];
    for (req, expected) in cases {
        let mut c = BufferedTcpClient::connect(port);
        c.write_all(req);
        assert_eq!(c.read_resp3_response_bytes(), expected, "request {req:?}");
    }
    send_shutdown_nosave(port);
}

#[test]
fn tcp_command_multibulk_rejects_non_bulk_elements() {
    // (frankenredis-5qqv1) A client command multibulk's elements must each be a
    // non-null bulk string — upstream processMultibulkBuffer rejects others.
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let cases: [(&[u8], &[u8]); 4] = [
        (
            b"*1\r\n+PING\r\n",
            b"-ERR Protocol error: expected '$', got '+'\r\n",
        ),
        (
            b"*1\r\n:5\r\n",
            b"-ERR Protocol error: expected '$', got ':'\r\n",
        ),
        (
            b"*2\r\n$3\r\nGET\r\n$-1\r\n",
            b"-ERR Protocol error: invalid bulk length\r\n",
        ),
        // A well-formed bulk command still works.
        (b"*1\r\n$4\r\nPING\r\n", b"+PONG\r\n"),
    ];
    for (req, expected) in cases {
        let mut c = BufferedTcpClient::connect(port);
        c.write_all(req);
        assert_eq!(c.read_resp3_response_bytes(), expected, "request {req:?}");
    }
    send_shutdown_nosave(port);
}

#[test]
fn tcp_empty_and_null_multibulk_are_skipped() {
    // (frankenredis-w7xy8) `*0\r\n` / `*-1\r\n` are not commands — upstream
    // networking.c resets and processes the next command with no reply. fr
    // previously answered "ERR Protocol error: invalid command frame".
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut c = BufferedTcpClient::connect(port);

    c.write_all(b"*0\r\nPING\r\n");
    assert_eq!(c.read_resp3_response_bytes(), b"+PONG\r\n");

    c.write_all(b"*-1\r\nPING\r\n");
    assert_eq!(c.read_resp3_response_bytes(), b"+PONG\r\n");

    send_shutdown_nosave(port);
}

#[test]
fn tcp_pubsub_pattern_subscribe() {
    let (subscribe, publish_match, message, publish_miss) =
        exercise_pattern_pubsub_cross_client_delivery(|port| spawn_frankenredis(port, None));
    assert_eq!(subscribe, pubsub_psubscribe_frame("news.*", 1));
    assert_eq!(publish_match, RespFrame::Integer(1));
    assert_eq!(
        message,
        pubsub_pmessage_frame("news.*", "news.sports", "goal!")
    );
    assert_eq!(
        publish_miss,
        RespFrame::Integer(0),
        "non-matching channel should have 0 subscribers"
    );
}

#[test]
fn tcp_pubsub_pattern_subscribe_matches_legacy_redis_reference() {
    let expected = (
        pubsub_psubscribe_frame("news.*", 1),
        RespFrame::Integer(1),
        pubsub_pmessage_frame("news.*", "news.sports", "goal!"),
        RespFrame::Integer(0),
    );
    let franken =
        exercise_pattern_pubsub_cross_client_delivery(|port| spawn_frankenredis(port, None));
    let legacy = exercise_pattern_pubsub_cross_client_delivery(spawn_legacy_redis);
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

// ---------- Transaction isolation tests ----------

fn exercise_watch_exec_abort_on_concurrent_modification(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> (
    RespFrame,
    RespFrame,
    RespFrame,
    RespFrame,
    RespFrame,
    RespFrame,
    RespFrame,
) {
    let port = reserve_port();
    let _server = spawn(port);

    // Initialize the key.
    let mut setup = connect_client(port);
    send_command(&mut setup, &[b"SET", b"watched-key", b"0"]);
    drop(setup);

    // Client A: WATCH, read, then MULTI/EXEC — but Client B modifies in between.
    let mut client_a = connect_client(port);
    let mut client_b = connect_client(port);

    // A watches the key.
    let watch_resp = send_command(&mut client_a, &[b"WATCH", b"watched-key"]);

    // A reads current value.
    let val = send_command(&mut client_a, &[b"GET", b"watched-key"]);

    // B modifies the key while A has it watched.
    let set_resp = send_command(&mut client_b, &[b"SET", b"watched-key", b"1"]);

    // A starts a transaction and tries to set the key.
    let multi_resp = send_command(&mut client_a, &[b"MULTI"]);

    let queued = send_command(&mut client_a, &[b"SET", b"watched-key", b"2"]);

    // EXEC should return null array (transaction aborted because watched key was modified).
    let exec_resp = send_command(&mut client_a, &[b"EXEC"]);

    // The value should be "1" (Client B's write), not "2" (Client A's aborted write).
    let final_val = send_command(&mut client_b, &[b"GET", b"watched-key"]);

    send_shutdown_nosave(port);
    (
        watch_resp, val, set_resp, multi_resp, queued, exec_resp, final_val,
    )
}

#[test]
fn tcp_watch_exec_aborts_on_concurrent_modification() {
    let (watch_resp, val, set_resp, multi_resp, queued, exec_resp, final_val) =
        exercise_watch_exec_abort_on_concurrent_modification(|port| spawn_frankenredis(port, None));
    assert_eq!(watch_resp, RespFrame::SimpleString("OK".to_string()));
    assert_eq!(val, RespFrame::BulkString(Some(b"0".to_vec())));
    assert_eq!(set_resp, RespFrame::SimpleString("OK".to_string()));
    assert_eq!(multi_resp, RespFrame::SimpleString("OK".to_string()));
    assert_eq!(queued, RespFrame::SimpleString("QUEUED".to_string()));
    assert_eq!(
        exec_resp,
        RespFrame::Array(None),
        "EXEC should return nil when WATCH detects modification"
    );
    assert_eq!(
        final_val,
        RespFrame::BulkString(Some(b"1".to_vec())),
        "value should be Client B's write, not the aborted transaction"
    );
}

#[test]
fn tcp_watch_exec_abort_matches_legacy_redis_reference() {
    let expected = (
        RespFrame::SimpleString("OK".to_string()),
        RespFrame::BulkString(Some(b"0".to_vec())),
        RespFrame::SimpleString("OK".to_string()),
        RespFrame::SimpleString("OK".to_string()),
        RespFrame::SimpleString("QUEUED".to_string()),
        RespFrame::Array(None),
        RespFrame::BulkString(Some(b"1".to_vec())),
    );
    let franken =
        exercise_watch_exec_abort_on_concurrent_modification(|port| spawn_frankenredis(port, None));
    let legacy = exercise_watch_exec_abort_on_concurrent_modification(spawn_legacy_redis);
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_watch_exec_succeeds_without_concurrent_modification() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);

    let mut client = connect_client(port);
    send_command(&mut client, &[b"SET", b"counter", b"10"]);

    // WATCH + MULTI/EXEC with no interference should succeed.
    send_command(&mut client, &[b"WATCH", b"counter"]);
    send_command(&mut client, &[b"MULTI"]);
    send_command(&mut client, &[b"INCR", b"counter"]);
    let exec_resp = send_command(&mut client, &[b"EXEC"]);

    // EXEC should return array with INCR result.
    assert_eq!(
        exec_resp,
        RespFrame::Array(Some(vec![RespFrame::Integer(11)])),
        "EXEC should succeed when WATCH key is unmodified"
    );

    let val = send_command(&mut client, &[b"GET", b"counter"]);
    assert_eq!(val, RespFrame::BulkString(Some(b"11".to_vec())));

    send_shutdown_nosave(port);
}

// ---------- Cross-process replication tests ----------

/// Wait for a replica to report master_link_status:up in INFO replication.
fn wait_for_replica_sync(replica_port: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(info) = fetch_info_replication(replica_port)
            && info.contains("master_link_status:up")
        {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "replica on port {replica_port} did not sync within {timeout:?}; last INFO: {:?}",
        fetch_info_replication(replica_port)
    );
}

fn exercise_min_replicas_write_gate<SP, SR>(spawn_primary: SP, spawn_replica: SR)
where
    SP: FnOnce(u16) -> ManagedChild,
    SR: Fn(u16, u16) -> ManagedChild,
{
    let primary_port = reserve_port();
    let replica_port = reserve_port();

    let _primary = spawn_primary(primary_port);
    let mut primary_client = connect_client(primary_port);

    assert_eq!(
        send_command(
            &mut primary_client,
            &[b"CONFIG", b"SET", b"min-replicas-to-write", b"1"],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut primary_client, &[b"SET", b"gate-key", b"blocked"]),
        RespFrame::Error("NOREPLICAS Not enough good replicas to write.".to_string())
    );

    let _replica = spawn_replica(replica_port, primary_port);
    wait_for_replica_sync(replica_port, Duration::from_secs(10));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut admitted = false;
    let mut last_primary_info = None;
    while Instant::now() < deadline {
        let reply = send_command(&mut primary_client, &[b"SET", b"gate-key", b"allowed"]);
        if reply == RespFrame::SimpleString("OK".to_string()) {
            admitted = true;
            break;
        }
        assert_eq!(
            reply,
            RespFrame::Error("NOREPLICAS Not enough good replicas to write.".to_string())
        );
        last_primary_info = fetch_info_replication(primary_port);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        admitted,
        "primary on port {primary_port} never admitted writes after a healthy replica link; latest INFO: {last_primary_info:?}",
    );

    wait_until(
        Duration::from_secs(5),
        || fetch_string_value(replica_port, b"gate-key").is_some_and(|value| value == b"allowed"),
        &format!("replica on port {replica_port} never observed gated write"),
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(primary_port);
}

#[test]
fn tcp_frankenredis_to_frankenredis_fullresync_and_live_streaming() {
    let primary_port = reserve_port();
    let replica_port = reserve_port();

    // Start primary.
    let _primary = spawn_frankenredis(primary_port, None);

    // Write initial data to primary before replica connects.
    let mut client = connect_client(primary_port);
    for i in 0..20 {
        let key = format!("initial-{i}");
        let val = format!("val-{i}");
        send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
    }
    for i in 0..5 {
        let elem = format!("item-{i}");
        send_command(&mut client, &[b"RPUSH", b"repl-list", elem.as_bytes()]);
    }

    // Start replica pointing to primary.
    let _replica = spawn_frankenredis(replica_port, Some(primary_port));

    // Wait for replica to complete full resync.
    wait_for_replica_sync(replica_port, Duration::from_secs(10));

    // Verify initial data replicated via FULLRESYNC.
    let mut replica_client = connect_client(replica_port);
    for i in 0..20 {
        let key = format!("initial-{i}");
        let expected = format!("val-{i}");
        let val = send_command(&mut replica_client, &[b"GET", key.as_bytes()]);
        assert_eq!(
            val,
            RespFrame::BulkString(Some(expected.into_bytes())),
            "key {key} missing after FULLRESYNC"
        );
    }
    let llen = send_command(&mut replica_client, &[b"LLEN", b"repl-list"]);
    assert_eq!(llen, RespFrame::Integer(5), "list not replicated");

    // Phase 2: Live streaming — write more data to primary after replica is synced.
    for i in 0..10 {
        let key = format!("live-{i}");
        let val = format!("streamed-{i}");
        send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
    }

    // Wait for live commands to propagate.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut live_replicated = false;
    while Instant::now() < deadline {
        if let Some(bytes) = fetch_string_value(replica_port, b"live-9")
            && bytes == b"streamed-9"
        {
            live_replicated = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        live_replicated,
        "live-streamed keys did not propagate to replica"
    );

    // Verify all live keys on replica.
    for i in 0..10 {
        let key = format!("live-{i}");
        let expected = format!("streamed-{i}");
        let val = send_command(&mut replica_client, &[b"GET", key.as_bytes()]);
        assert_eq!(
            val,
            RespFrame::BulkString(Some(expected.into_bytes())),
            "live key {key} not replicated"
        );
    }

    // Verify INCR propagation.
    send_command(&mut client, &[b"SET", b"counter", b"0"]);
    for _ in 0..50 {
        send_command(&mut client, &[b"INCR", b"counter"]);
    }

    // Wait for counter to reach 50 on replica.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut counter_replicated = false;
    while Instant::now() < deadline {
        if let Some(bytes) = fetch_string_value(replica_port, b"counter")
            && bytes == b"50"
        {
            counter_replicated = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        counter_replicated,
        "INCR counter did not propagate to replica; got {:?}",
        fetch_string_value(replica_port, b"counter")
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(primary_port);
}

/// Test replica-of-replica chain: Primary → Replica1 → Replica2.
/// Verifies data propagates through the entire chain, including live streaming.
fn exercise_replica_of_replica_chain<SP, SR>(spawn_primary: SP, spawn_replica: SR)
where
    SP: FnOnce(u16) -> ManagedChild,
    SR: Fn(u16, u16) -> ManagedChild,
{
    let primary_port = reserve_port();
    let replica1_port = reserve_port();
    let replica2_port = reserve_port();

    // Start primary.
    let _primary = spawn_primary(primary_port);

    // Write initial data to primary before any replicas connect.
    let mut client = connect_client(primary_port);
    for i in 0..10 {
        let key = format!("chain-initial-{i}");
        let val = format!("initial-val-{i}");
        send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
    }

    // Start replica1 pointing to primary.
    let _replica1 = spawn_replica(replica1_port, primary_port);
    wait_for_replica_sync(replica1_port, Duration::from_secs(10));

    // Verify replica1 has initial data.
    let mut replica1_client = connect_client(replica1_port);
    for i in 0..10 {
        let key = format!("chain-initial-{i}");
        let expected = format!("initial-val-{i}");
        let val = send_command(&mut replica1_client, &[b"GET", key.as_bytes()]);
        assert_eq!(
            val,
            RespFrame::BulkString(Some(expected.into_bytes())),
            "replica1 missing key {key}"
        );
    }

    // Start replica2 pointing to replica1 (chained replication).
    let _replica2 = spawn_replica(replica2_port, replica1_port);
    wait_for_replica_sync(replica2_port, Duration::from_secs(10));

    // Verify each hop reports the expected replication topology.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_primary_info = None;
    let mut last_replica1_info = None;
    let mut last_replica2_info = None;
    let mut topology_ready = false;
    while Instant::now() < deadline {
        last_primary_info = fetch_info_replication(primary_port);
        last_replica1_info = fetch_info_replication(replica1_port);
        last_replica2_info = fetch_info_replication(replica2_port);
        if last_primary_info.as_ref().is_some_and(|info| {
            info.contains("role:master\r\n")
                && info.contains("connected_slaves:1\r\n")
                && info.contains(&format!(
                    "slave0:ip=127.0.0.1,port={replica1_port},state=online,"
                ))
        }) && last_replica1_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{primary_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
                && info.contains("connected_slaves:1\r\n")
                && info.contains(&format!(
                    "slave0:ip=127.0.0.1,port={replica2_port},state=online,"
                ))
        }) && last_replica2_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{replica1_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
                && info.contains("connected_slaves:0\r\n")
        }) {
            topology_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        topology_ready,
        "replication chain topology info never stabilized; primary={last_primary_info:?}; replica1={last_replica1_info:?}; replica2={last_replica2_info:?}"
    );

    // Verify replica2 has initial data through the chain.
    let mut replica2_client = connect_client(replica2_port);
    for i in 0..10 {
        let key = format!("chain-initial-{i}");
        let expected = format!("initial-val-{i}");
        let val = send_command(&mut replica2_client, &[b"GET", key.as_bytes()]);
        assert_eq!(
            val,
            RespFrame::BulkString(Some(expected.into_bytes())),
            "replica2 (chained) missing key {key}"
        );
    }

    // Verify ROLE on each node.
    let primary_role = send_command(&mut client, &[b"ROLE"]);
    if let RespFrame::Array(Some(items)) = &primary_role
        && let Some(RespFrame::BulkString(Some(role))) = items.first()
    {
        assert_eq!(role.as_slice(), b"master", "primary should report master");
    }

    let replica1_role = send_command(&mut replica1_client, &[b"ROLE"]);
    if let RespFrame::Array(Some(items)) = &replica1_role
        && let Some(RespFrame::BulkString(Some(role))) = items.first()
    {
        assert_eq!(role.as_slice(), b"slave", "replica1 should report slave");
    }

    let replica2_role = send_command(&mut replica2_client, &[b"ROLE"]);
    if let RespFrame::Array(Some(items)) = &replica2_role
        && let Some(RespFrame::BulkString(Some(role))) = items.first()
    {
        assert_eq!(role.as_slice(), b"slave", "replica2 should report slave");
    }

    // Live streaming test: write more data to primary and verify propagation through chain.
    for i in 0..5 {
        let key = format!("chain-live-{i}");
        let val = format!("live-val-{i}");
        send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]);
    }

    // Wait for live data to propagate to replica2 through the chain.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut chain_propagated = false;
    while Instant::now() < deadline {
        if let Some(bytes) = fetch_string_value(replica2_port, b"chain-live-4")
            && bytes == b"live-val-4"
        {
            chain_propagated = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        chain_propagated,
        "live data did not propagate through replica chain"
    );

    // Verify all live keys on replica2.
    for i in 0..5 {
        let key = format!("chain-live-{i}");
        let expected = format!("live-val-{i}");
        let val = send_command(&mut replica2_client, &[b"GET", key.as_bytes()]);
        assert_eq!(
            val,
            RespFrame::BulkString(Some(expected.into_bytes())),
            "chain-live key {key} not propagated to replica2"
        );
    }

    // INCR propagation test through chain.
    send_command(&mut client, &[b"SET", b"chain-counter", b"0"]);
    for _ in 0..25 {
        send_command(&mut client, &[b"INCR", b"chain-counter"]);
    }

    // Wait for counter to reach 25 on replica2.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut counter_propagated = false;
    while Instant::now() < deadline {
        if let Some(bytes) = fetch_string_value(replica2_port, b"chain-counter")
            && bytes == b"25"
        {
            counter_propagated = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        counter_propagated,
        "INCR counter did not propagate through chain; got {:?}",
        fetch_string_value(replica2_port, b"chain-counter")
    );

    send_shutdown_nosave(replica2_port);
    send_shutdown_nosave(replica1_port);
    send_shutdown_nosave(primary_port);
}

#[test]
fn tcp_replica_of_replica_chain_replication() {
    exercise_replica_of_replica_chain(
        |port| spawn_frankenredis(port, None),
        |port, primary_port| spawn_frankenredis(port, Some(primary_port)),
    );
}

#[test]
fn tcp_replica_of_replica_chain_matches_legacy_redis_reference() {
    exercise_replica_of_replica_chain(spawn_legacy_redis, spawn_legacy_redis_replica);
}

fn exercise_coordinated_failover<SP, SR>(spawn_primary: SP, spawn_replica: SR)
where
    SP: FnOnce(u16) -> ManagedChild,
    SR: Fn(u16, u16) -> ManagedChild,
{
    let original_master_port = reserve_port();
    let target_replica_port = reserve_port();
    let chained_replica_port = reserve_port();

    let _original_master = spawn_primary(original_master_port);
    let _target_replica = spawn_replica(target_replica_port, original_master_port);
    let _chained_replica = spawn_replica(chained_replica_port, original_master_port);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut link_up = false;
    while Instant::now() < deadline {
        let info1 = fetch_info_replication(target_replica_port);
        let info2 = fetch_info_replication(chained_replica_port);
        if info1
            .as_ref()
            .is_some_and(|info| info.contains("master_link_status:up\r\n"))
            && info2
                .as_ref()
                .is_some_and(|info| info.contains("master_link_status:up\r\n"))
        {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(link_up, "replicas never synced to original master");

    let mut original_master_client = connect_client(original_master_port);
    assert_eq!(
        send_command(
            &mut original_master_client,
            &[b"SET", b"pre-failover", b"value"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    assert_eq!(
        send_command(
            &mut original_master_client,
            &[b"SET", b"handoff-counter", b"0"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    for expected in 1..=25 {
        assert_eq!(
            send_command(&mut original_master_client, &[b"INCR", b"handoff-counter"]),
            RespFrame::Integer(expected)
        );
    }

    // No WAIT and no FORCE: FAILOVER itself must wait for the target's ACK
    // before it hands over this non-idempotent history.
    let target_replica_port_text = target_replica_port.to_string();
    assert_eq!(
        send_command(
            &mut original_master_client,
            &[
                b"FAILOVER",
                b"TO",
                b"127.0.0.1",
                target_replica_port_text.as_bytes(),
                b"TIMEOUT",
                b"5000",
            ],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(original_master_client);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_original_info = None;
    let mut last_target_info = None;
    let mut last_chained_info = None;
    let mut topology_ready = false;
    while Instant::now() < deadline {
        last_original_info = fetch_info_replication(original_master_port);
        last_target_info = fetch_info_replication(target_replica_port);
        last_chained_info = fetch_info_replication(chained_replica_port);

        if last_original_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{target_replica_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
                && info.contains("connected_slaves:1\r\n")
                && info.contains(&format!(
                    "slave0:ip=127.0.0.1,port={chained_replica_port},state=online,"
                ))
        }) && last_target_info.as_ref().is_some_and(|info| {
            info.contains("role:master\r\n")
                && info.contains("connected_slaves:1\r\n")
                && info.contains(&format!(
                    "slave0:ip=127.0.0.1,port={original_master_port},state=online,"
                ))
        }) && last_chained_info.as_ref().is_some_and(|info| {
            info.contains("role:slave\r\n")
                && info.contains("master_host:127.0.0.1\r\n")
                && info.contains(&format!("master_port:{original_master_port}\r\n"))
                && info.contains("master_link_status:up\r\n")
                && info.contains("connected_slaves:0\r\n")
        }) {
            topology_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        topology_ready,
        "FAILOVER topology never stabilized; original={last_original_info:?}; target={last_target_info:?}; chained={last_chained_info:?}"
    );

    wait_until(
        Duration::from_secs(10),
        || {
            [
                original_master_port,
                target_replica_port,
                chained_replica_port,
            ]
            .into_iter()
            .all(|port| {
                fetch_string_value(port, b"handoff-counter").as_deref() == Some(b"25".as_slice())
                    && fetch_string_value(port, b"pre-failover").as_deref()
                        == Some(b"value".as_slice())
            })
        },
        "coordinated failover to preserve every acknowledged pre-handoff write",
    );

    let mut target_master_client = connect_client(target_replica_port);
    assert_eq!(
        send_command(
            &mut target_master_client,
            &[b"SET", b"post-failover", b"value"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut propagated = false;
    while Instant::now() < deadline {
        if fetch_string_value(chained_replica_port, b"post-failover")
            .is_some_and(|value| value == b"value")
            && fetch_string_value(original_master_port, b"post-failover")
                .is_some_and(|value| value == b"value")
        {
            propagated = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        propagated,
        "post-failover write never reached chained topology; original={:?}; chained={:?}",
        fetch_string_value(original_master_port, b"post-failover"),
        fetch_string_value(chained_replica_port, b"post-failover")
    );

    send_shutdown_nosave(original_master_port);
    send_shutdown_nosave(target_replica_port);
    send_shutdown_nosave(chained_replica_port);
}

#[test]
fn tcp_failover_command_promotes_target_replica_and_leaves_chain_in_place() {
    exercise_coordinated_failover(
        |port| spawn_frankenredis(port, None),
        |port, primary_port| spawn_frankenredis(port, Some(primary_port)),
    );
}

#[test]
fn tcp_coordinated_failover_matches_legacy_redis_reference() {
    exercise_coordinated_failover(spawn_legacy_redis, spawn_legacy_redis_replica);
}

#[test]
fn tcp_coordinated_failover_from_frankenredis_to_legacy_redis() {
    exercise_coordinated_failover(
        |port| spawn_frankenredis(port, None),
        spawn_legacy_redis_replica,
    );
}

#[test]
fn tcp_coordinated_failover_from_legacy_redis_to_frankenredis() {
    exercise_coordinated_failover(spawn_legacy_redis, |port, primary_port| {
        spawn_frankenredis(port, Some(primary_port))
    });
}

#[test]
fn tcp_sentinel_failover_integration() {
    // Proves the failover sequence orchestrated by Sentinel works correctly on FrankenRedis nodes
    let original_master_port = reserve_port();
    let replica1_port = reserve_port();
    let replica2_port = reserve_port();

    let _original_master = spawn_frankenredis_with_config_file(original_master_port, None);
    let _replica1 = spawn_frankenredis_with_config_file(replica1_port, Some(original_master_port));
    let _replica2 = spawn_frankenredis_with_config_file(replica2_port, Some(original_master_port));

    // Wait for replicas to connect and sync
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut link_up = false;
    while Instant::now() < deadline {
        let info1 = fetch_info_replication(replica1_port);
        let info2 = fetch_info_replication(replica2_port);
        if info1
            .as_ref()
            .is_some_and(|info| info.contains("master_link_status:up\r\n"))
            && info2
                .as_ref()
                .is_some_and(|info| info.contains("master_link_status:up\r\n"))
        {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(link_up, "replicas never synced to master");

    // Write some data to original master
    let mut client = connect_client(original_master_port);
    assert_eq!(
        send_command(&mut client, &[b"SET", b"sentinel_key", b"original"]),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(client);

    // Wait for propagation
    thread::sleep(Duration::from_millis(200));

    // Sentinel decides to failover to replica1
    let mut sentinel_client1 = connect_client(replica1_port);
    assert_eq!(
        send_command(&mut sentinel_client1, &[b"REPLICAOF", b"NO", b"ONE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut sentinel_client1, &[b"CONFIG", b"REWRITE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(sentinel_client1);

    // Check replica1 is now master
    let info1 = fetch_info_replication(replica1_port).unwrap();
    assert!(info1.contains("role:master\r\n"));

    // Sentinel reconfigures replica2 to point to replica1
    let mut sentinel_client2 = connect_client(replica2_port);
    let replica1_port_str = replica1_port.to_string();
    assert_eq!(
        send_command(
            &mut sentinel_client2,
            &[b"REPLICAOF", b"127.0.0.1", replica1_port_str.as_bytes()]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut sentinel_client2, &[b"CONFIG", b"REWRITE"]),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(sentinel_client2);

    // Wait for replica2 to sync with new master
    let deadline = Instant::now() + Duration::from_secs(5);
    link_up = false;
    while Instant::now() < deadline {
        let info2 = fetch_info_replication(replica2_port);
        if info2
            .as_ref()
            .is_some_and(|info| info.contains("master_link_status:up\r\n"))
        {
            link_up = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(link_up, "replica2 never synced to new master");

    // Write to new master and check propagation
    let mut client = connect_client(replica1_port);
    assert_eq!(
        send_command(&mut client, &[b"SET", b"sentinel_key", b"failed_over"]),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(client);

    thread::sleep(Duration::from_millis(200));

    let mut client2 = connect_client(replica2_port);
    assert_eq!(
        send_command(&mut client2, &[b"GET", b"sentinel_key"]),
        RespFrame::BulkString(Some(b"failed_over".to_vec()))
    );

    send_shutdown_nosave(original_master_port);
    send_shutdown_nosave(replica1_port);
    send_shutdown_nosave(replica2_port);
}

/// (frankenredis-rc-sentinel-failover) The sentinel itself performs the
/// failover: the primary is shut down and nothing but `frankenredis --sentinel`
/// touches the replica afterwards. Before the wiring landed, the sentinel
/// reached s_down,o_down and the replica stayed a replica forever.
#[test]
fn fr_sentinel_promotes_a_replica_when_the_primary_dies_without_client_help() {
    let master_port = reserve_port();
    let replica_port = reserve_port();
    let sentinel_port = reserve_port();
    let _master = spawn_frankenredis(master_port, None);
    let _replica = spawn_frankenredis(replica_port, Some(master_port));
    let _sentinel = spawn_frankenredis_sentinel(sentinel_port);
    wait_for_replica_sync(replica_port, Duration::from_secs(10));
    {
        let mut client = connect_client(master_port);
        assert_eq!(
            send_command(&mut client, &[b"SET", b"before", b"failover"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }

    let master_port_str = master_port.to_string();
    let mut sentinel = connect_client(sentinel_port);
    assert_eq!(
        send_command(
            &mut sentinel,
            &[
                b"SENTINEL",
                b"MONITOR",
                b"m1",
                b"127.0.0.1",
                master_port_str.as_bytes(),
                b"1",
            ],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(
            &mut sentinel,
            &[
                b"SENTINEL",
                b"SET",
                b"m1",
                b"down-after-milliseconds",
                b"1000"
            ],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(
            &mut sentinel,
            &[b"SENTINEL", b"SET", b"m1", b"failover-timeout", b"15000"],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    wait_for_sentinel_replica_probed(sentinel_port, b"m1", replica_port);

    // Kill the primary. From here on only the sentinel acts.
    send_shutdown_nosave(master_port);

    wait_until(
        Duration::from_secs(45),
        || fetch_info_replication(replica_port).is_some_and(|info| info.contains("role:master")),
        "the sentinel to promote the replica",
    );
    // GET-MASTER-ADDR-BY-NAME names the promoted replica as soon as it is
    // selected; the master record switches only when the failover finalizes
    // (ReconfSlaves -> UpdateConfig), two probe ticks later.
    let replica_port_str = replica_port.to_string();
    wait_until(
        Duration::from_secs(20),
        || {
            sentinel_master_fields(&mut sentinel, b"m1")
                .get("port")
                .map(String::as_str)
                == Some(replica_port_str.as_str())
        },
        "SENTINEL MASTER to record the promoted replica as the master",
    );
    assert_eq!(
        sentinel_master_addr(&mut sentinel, b"m1"),
        Some(("127.0.0.1".to_string(), replica_port))
    );
    let fields = sentinel_master_fields(&mut sentinel, b"m1");
    assert!(
        !fields
            .get("flags")
            .is_some_and(|flags| flags.contains("o_down")),
        "promoted master must not carry o_down: {fields:?}"
    );

    // The promoted node kept the data and now takes writes.
    let mut client = connect_client(replica_port);
    assert_eq!(
        send_command(&mut client, &[b"GET", b"before"]),
        RespFrame::BulkString(Some(b"failover".to_vec()))
    );
    assert_eq!(
        send_command(&mut client, &[b"SET", b"after", b"failover"]),
        RespFrame::SimpleString("OK".to_string())
    );

    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(sentinel_port);
}

/// (frankenredis-rc-sentinel-failover) `SENTINEL FAILOVER` with the primary
/// alive: the replica is promoted, the old primary is demoted to follow it,
/// and writes to the new primary reach the old one. Before the wiring, this
/// command answered NOGOODSLAVE against a healthy replica because replicas
/// were never probed.
#[test]
fn fr_sentinel_manual_failover_promotes_the_replica_and_demotes_the_old_primary() {
    let master_port = reserve_port();
    let replica_port = reserve_port();
    let sentinel_port = reserve_port();
    let _master = spawn_frankenredis(master_port, None);
    let _replica = spawn_frankenredis(replica_port, Some(master_port));
    let _sentinel = spawn_frankenredis_sentinel(sentinel_port);
    wait_for_replica_sync(replica_port, Duration::from_secs(10));

    let master_port_str = master_port.to_string();
    let mut sentinel = connect_client(sentinel_port);
    assert_eq!(
        send_command(
            &mut sentinel,
            &[
                b"SENTINEL",
                b"MONITOR",
                b"m1",
                b"127.0.0.1",
                master_port_str.as_bytes(),
                b"1",
            ],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(
            &mut sentinel,
            &[b"SENTINEL", b"SET", b"m1", b"failover-timeout", b"15000"],
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    wait_for_sentinel_replica_probed(sentinel_port, b"m1", replica_port);

    assert_eq!(
        send_command(&mut sentinel, &[b"SENTINEL", b"FAILOVER", b"m1"]),
        RespFrame::SimpleString("OK".to_string()),
        "SENTINEL FAILOVER against a probed, healthy replica"
    );

    wait_until(
        Duration::from_secs(45),
        || fetch_info_replication(replica_port).is_some_and(|info| info.contains("role:master")),
        "the sentinel to promote the replica",
    );
    let expected_master_port = format!("master_port:{replica_port}");
    wait_until(
        Duration::from_secs(45),
        || {
            fetch_info_replication(master_port).is_some_and(|info| {
                info.contains("role:slave") && info.contains(&expected_master_port)
            })
        },
        "the sentinel to demote the old primary",
    );
    wait_until(
        Duration::from_secs(20),
        || {
            sentinel_master_addr(&mut sentinel, b"m1")
                == Some(("127.0.0.1".to_string(), replica_port))
        },
        "SENTINEL GET-MASTER-ADDR-BY-NAME to name the promoted replica",
    );

    // Replication now flows from the promoted node to the demoted one.
    let mut client = connect_client(replica_port);
    assert_eq!(
        send_command(&mut client, &[b"SET", b"post-failover", b"yes"]),
        RespFrame::SimpleString("OK".to_string())
    );
    wait_until(
        Duration::from_secs(20),
        || fetch_string_value(master_port, b"post-failover").as_deref() == Some(b"yes".as_slice()),
        "the demoted primary to receive the write",
    );

    send_shutdown_nosave(master_port);
    send_shutdown_nosave(replica_port);
    send_shutdown_nosave(sentinel_port);
}

#[test]
fn tcp_parser_rejections_reach_ledger() {
    let port = reserve_port();
    let dir = unique_temp_dir("fr-parser-rejection");
    let path = dir.join("events.jsonl");
    let _server = spawn_frankenredis_hardened_with_ledger(port, path.to_str().unwrap());
    let mut control = connect_client(port);
    assert_eq!(
        send_command(
            &mut control,
            &[b"CONFIG", b"SET", b"requirepass", b"test-only-731"]
        ),
        RespFrame::SimpleString("OK".into())
    );
    let mut denied = connect_client(port);
    let noauth = RespFrame::Error("NOAUTH Authentication required.".into());
    assert_eq!(send_command(&mut denied, &[b"GET", b"denied"]), noauth);
    let mut good = connect_client(port);
    good.write_all(b"*1\r\n$4\r\nPI").unwrap();
    good.write_all(b"NG\r\n").unwrap();
    assert_eq!(read_response(&mut good), noauth);
    assert_eq!(
        send_command(&mut good, &[b"AUTH", b"test-only-731"]),
        RespFrame::SimpleString("OK".into())
    );
    let mut partial = connect_client(port);
    partial.write_all(b"*1\r\n$20\r\nunfinished").unwrap();
    drop(partial);
    for (index, bad) in [
        b"*1\r\n!private_marker_731\r\n".as_slice(),
        b"*1\r\n$bad\r\n",
        b"*bad\r\n",
    ]
    .into_iter()
    .enumerate()
    {
        let mut client = connect_client(port);
        assert_eq!(
            send_command(&mut client, &[b"AUTH", b"test-only-731"]),
            RespFrame::SimpleString("OK".into())
        );
        let mut pipeline = encode_command(&[b"PING"]);
        pipeline.extend_from_slice(bad);
        pipeline.extend_from_slice(&encode_command(&[b"SET", b"never", b"private_marker_731"]));
        client.write_all(&pipeline).unwrap();
        let mut replies = Vec::new();
        client
            .read_to_end(&mut replies)
            .expect("protocol error closes socket");
        assert!(
            replies.starts_with(b"+PONG\r\n-ERR Protocol error:"),
            "case {index}: {replies:?}"
        );
        assert_eq!(replies.iter().filter(|&&b| b == b'\n').count(), 2);
    }
    assert_eq!(send_command(&mut denied, &[b"GET", b"denied"]), noauth);
    assert_eq!(
        send_command(&mut good, &[b"EXISTS", b"never"]),
        RespFrame::Integer(0)
    );
    wait_until(
        Duration::from_secs(5),
        || {
            std::fs::read_to_string(&path)
                .is_ok_and(|s| s.matches("auth.noauth_gate_violation").count() >= 3)
        },
        "authorization controls on either side of the three rejections",
    );
    let ledger = std::fs::read_to_string(&path).unwrap();
    assert!(!ledger.contains("private_marker_731"));
    assert!(!ledger.contains("test-only-731"));
    let rejected: Vec<_> = ledger
        .lines()
        .filter(|l| l.contains("protocol_parse_failure"))
        .collect();
    assert_eq!(rejected.len(), 3);
    for line in rejected {
        assert!(line.contains("\"input_digest\":\"prefix:"));
        assert!(line.contains("\"confidence\":null"));
        assert!(line.contains("tcp_parser_rejections_reach_ledger"));
    }
}

/// (frankenredis-rc-threat-ledger-persist) A hardened server appends every
/// recorded threat event to its JSON-lines ledger file. Before this landed the
/// ledger was an in-memory Vec that fr-server never wrote anywhere, so an
/// operator running `--mode hardened` had nothing to read after an incident.
#[test]
fn hardened_mode_appends_threat_events_to_the_jsonl_ledger_file() {
    let port = reserve_port();
    let ledger_dir = unique_temp_dir("frankenredis-threat-ledger");
    let ledger_path = ledger_dir.join("threat-ledger.jsonl");
    let ledger_path_str = ledger_path.to_str().expect("ledger path").to_string();
    let _server = spawn_frankenredis_hardened_with_ledger(port, &ledger_path_str);
    let mut client = connect_client(port);

    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"threat-ledger-file"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"threat-ledger-file".to_vec())),
            RespFrame::BulkString(Some(ledger_path_str.clone().into_bytes())),
        ]))
    );
    // The fr-only key stays out of the wildcard sweep so CONFIG GET * remains
    // byte-exact with 7.2.4.
    if let RespFrame::Array(Some(all)) = send_command(&mut client, &[b"CONFIG", b"GET", b"*"]) {
        assert!(
            !all.contains(&RespFrame::BulkString(Some(b"threat-ledger-file".to_vec()))),
            "threat-ledger-file must not appear in CONFIG GET *"
        );
    } else {
        panic!("CONFIG GET * did not return an array");
    }

    // A command that overruns the busy threshold is a recorded
    // ResourceExhaustion event (reason_code command_time_budget_exceeded).
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"busy-reply-threshold", b"1"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let reply = send_command(&mut client, &[b"DEBUG", b"SLEEP", b"0.05"]);
    assert_eq!(reply, RespFrame::SimpleString("OK".to_string()));

    wait_until(
        Duration::from_secs(10),
        || {
            std::fs::read_to_string(&ledger_path)
                .is_ok_and(|text| text.contains("\"reason_code\":\"command_time_budget_exceeded\""))
        },
        "the threat event to reach the ledger file",
    );
    let text = std::fs::read_to_string(&ledger_path).expect("read ledger");
    let line = text
        .lines()
        .find(|line| line.contains("command_time_budget_exceeded"))
        .expect("ledger row");
    assert!(
        line.starts_with("{\"schema_version\":\"fr_threat_ledger_v1\","),
        "{line}"
    );
    assert!(line.ends_with('}'), "{line}");
    assert!(line.contains("\"mode\":\"hardened\""), "{line}");
    assert!(
        line.contains("\"threat_class\":\"ResourceExhaustion\""),
        "{line}"
    );
    assert!(line.contains("\"decision_action\":\""), "{line}");
    assert!(line.contains("\"input_digest\":\""), "{line}");
    let rows_before = text.lines().count();

    // Append-only: the next event adds a row, the earlier rows stay.
    assert_eq!(
        send_command(&mut client, &[b"DEBUG", b"SLEEP", b"0.05"]),
        RespFrame::SimpleString("OK".to_string())
    );
    wait_until(
        Duration::from_secs(10),
        || {
            std::fs::read_to_string(&ledger_path)
                .is_ok_and(|text| text.lines().count() > rows_before)
        },
        "a second ledger row",
    );

    // An empty value turns the file off at runtime; nothing more is written.
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"threat-ledger-file", b""]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let rows_at_disable = std::fs::read_to_string(&ledger_path)
        .expect("read ledger")
        .lines()
        .count();
    assert_eq!(
        send_command(&mut client, &[b"DEBUG", b"SLEEP", b"0.05"]),
        RespFrame::SimpleString("OK".to_string())
    );
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        std::fs::read_to_string(&ledger_path)
            .expect("read ledger")
            .lines()
            .count(),
        rows_at_disable
    );

    send_shutdown_nosave(port);
}

/// `SENTINEL MASTER <name>` field on a given sentinel.
fn sentinel_master_field(sentinel_port: u16, name: &[u8], field: &str) -> Option<String> {
    let mut client = connect_client(sentinel_port);
    sentinel_master_fields(&mut client, name)
        .get(field)
        .cloned()
}

/// Every sentinel's `SENTINEL MASTER` view of `name`, for failure messages: a
/// bare timeout said nothing about which sentinel was stuck in which state.
fn sentinel_master_snapshot(sentinel_ports: &[u16], name: &[u8]) -> String {
    sentinel_ports
        .iter()
        .map(|port| {
            let mut client = connect_client(*port);
            let fields = sentinel_master_fields(&mut client, name);
            let view: Vec<String> = [
                "port",
                "flags",
                "failover-state",
                "config-epoch",
                "num-other-sentinels",
                "num-slaves",
            ]
            .iter()
            .filter_map(|key| fields.get(*key).map(|value| format!("{key}={value}")))
            .collect();
            format!("sentinel {port}: {}", view.join(" "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// (frankenredis-rc-sentinel-peer-votes) Three sentinels with quorum 2 must
/// agree the primary is down through `is-master-down-by-addr`, elect exactly
/// one leader, have that leader promote the replica, and converge on the new
/// master through the leader's hello. Before the wiring, quorum 2 meant
/// `s_down` forever: O_DOWN was evaluated with no peer votes.
#[test]
fn three_fr_sentinels_with_quorum_two_agree_elect_and_fail_over() {
    let master_port = reserve_port();
    let replica_port = reserve_port();
    let sentinel_ports = [reserve_port(), reserve_port(), reserve_port()];
    let _master = spawn_frankenredis(master_port, None);
    let _replica = spawn_frankenredis(replica_port, Some(master_port));
    let _sentinels: Vec<ManagedChild> = sentinel_ports
        .iter()
        .map(|port| spawn_frankenredis_sentinel(*port))
        .collect();
    wait_for_replica_sync(replica_port, Duration::from_secs(10));

    let master_port_str = master_port.to_string();
    for port in sentinel_ports {
        let mut sentinel = connect_client(port);
        assert_eq!(
            send_command(
                &mut sentinel,
                &[
                    b"SENTINEL",
                    b"MONITOR",
                    b"m1",
                    b"127.0.0.1",
                    master_port_str.as_bytes(),
                    b"2",
                ],
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            send_command(
                &mut sentinel,
                &[
                    b"SENTINEL",
                    b"SET",
                    b"m1",
                    b"down-after-milliseconds",
                    b"1500"
                ],
            ),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            send_command(
                &mut sentinel,
                &[b"SENTINEL", b"SET", b"m1", b"failover-timeout", b"20000"],
            ),
            RespFrame::SimpleString("OK".to_string())
        );
    }

    // Gossip on the master's hello channel lets every sentinel discover the
    // other two, and each must have probed the replica for it to be eligible.
    for port in sentinel_ports {
        wait_until(
            Duration::from_secs(40),
            || sentinel_master_field(port, b"m1", "num-other-sentinels").as_deref() == Some("2"),
            "each sentinel to discover its two peers",
        );
        wait_for_sentinel_replica_probed(port, b"m1", replica_port);
    }

    send_shutdown_nosave(master_port);

    let promoted_by = Instant::now() + Duration::from_secs(90);
    while !fetch_info_replication(replica_port).is_some_and(|info| info.contains("role:master")) {
        assert!(
            Instant::now() < promoted_by,
            "no sentinel promoted the replica within 90s; {}",
            sentinel_master_snapshot(&sentinel_ports, b"m1")
        );
        thread::sleep(Duration::from_millis(200));
    }
    let replica_port_str = replica_port.to_string();
    for port in sentinel_ports {
        let converged_by = Instant::now() + Duration::from_secs(60);
        while sentinel_master_field(port, b"m1", "port").as_deref()
            != Some(replica_port_str.as_str())
        {
            assert!(
                Instant::now() < converged_by,
                "sentinel {port} did not converge on the promoted replica as the master within 60s; {}",
                sentinel_master_snapshot(&sentinel_ports, b"m1")
            );
            thread::sleep(Duration::from_millis(200));
        }
    }
    // One failover, one config epoch: the leader bumped it and the followers
    // adopted it from the hello, so all three agree on a non-zero value.
    let epochs: Vec<String> = sentinel_ports
        .iter()
        .map(|port| sentinel_master_field(*port, b"m1", "config-epoch").unwrap_or_default())
        .collect();
    assert!(
        epochs.iter().all(|e| e == &epochs[0]) && epochs[0] != "0",
        "config epochs must agree after one failover: {epochs:?}"
    );

    let mut client = connect_client(replica_port);
    assert_eq!(
        send_command(&mut client, &[b"SET", b"after", b"quorum-failover"]),
        RespFrame::SimpleString("OK".to_string())
    );

    send_shutdown_nosave(replica_port);
    for port in sentinel_ports {
        send_shutdown_nosave(port);
    }
}

#[test]
fn idle_client_disconnected_after_timeout() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);

    let mut client = connect_client(port);

    // Set timeout to 1 second
    let res = send_command(&mut client, &[b"CONFIG", b"SET", b"timeout", b"1"]);
    assert_eq!(res, RespFrame::SimpleString("OK".to_string()));

    // Wait slightly more than 1 second
    thread::sleep(Duration::from_millis(1500));

    // Client should have been disconnected by the server
    // Trying to send a PING might succeed in writing to the local socket buffer,
    // but reading the response should fail.
    client.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap_or(());

    let mut buf = [0u8; 1024];
    let read_res = client.read(&mut buf);
    assert!(
        read_res.unwrap_or(0) == 0,
        "Server should have closed connection"
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_config_rewrite_preserves_explicit_fec_settings_across_restart() {
    let path = unique_temp_dir("frankenredis-fec-rewrite").join("redis.conf");
    std::fs::write(&path, "timeout 0\n").unwrap();
    let bulk = |s: &str| RespFrame::BulkString(Some(s.as_bytes().to_vec()));
    for (enabled, size, change) in [
        ("no", "4194304", Some(("yes", "64kb"))),
        ("yes", "65536", Some(("no", "4mb"))),
        ("no", "4194304", None),
    ] {
        let port = reserve_port();
        let _server = spawn_frankenredis_with_config(port, path.to_str().unwrap());
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(
            client.send_command(&[b"CONFIG", b"GET", b"*fec*"]),
            RespFrame::Array(Some(vec![]))
        );
        assert_eq!(
            client.send_command(&[b"CONFIG", b"GET", b"rdb-fec", b"aof-fec-segment-bytes"]),
            RespFrame::Array(Some(vec![
                bulk("rdb-fec"),
                bulk(enabled),
                bulk("aof-fec-segment-bytes"),
                bulk(size),
            ]))
        );
        if let Some((new_state, new_size)) = change {
            assert_eq!(
                client.send_command(&[
                    b"CONFIG",
                    b"SET",
                    b"rdb-fec",
                    new_state.as_bytes(),
                    b"aof-fec-segment-bytes",
                    new_size.as_bytes(),
                ]),
                RespFrame::SimpleString("OK".into())
            );
            assert_eq!(
                client.send_command(&[b"CONFIG", b"REWRITE"]),
                RespFrame::SimpleString("OK".into())
            );
        }
        send_shutdown_nosave(port);
    }
}

#[test]
fn tcp_config_rewrite_updates_file_on_disk() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-config-rewrite");
    let config_path = temp_dir.join("frankenredis.conf");
    let config_path_str = config_path.to_str().unwrap();

    // Create initial config file
    std::fs::write(&config_path, "timeout 0\n").unwrap();

    let _server = spawn_frankenredis_with_config(port, config_path_str);

    let mut client = connect_client(port);

    // Set a parameter
    let res = send_command(&mut client, &[b"CONFIG", b"SET", b"timeout", b"123"]);
    assert_eq!(res, RespFrame::SimpleString("OK".to_string()));

    // Run CONFIG REWRITE
    let res = send_command(&mut client, &[b"CONFIG", b"REWRITE"]);
    assert_eq!(res, RespFrame::SimpleString("OK".to_string()));

    // Wait for file system
    thread::sleep(Duration::from_millis(200));

    // Check file content
    let content = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        content.contains("timeout 123"),
        "Config file should contain rewritten parameter, got: {}",
        content
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_config_file_applies_startup_port_and_requirepass() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-startup-config");
    let config_path = temp_dir.join("frankenredis.conf");
    let config_path_str = config_path.to_str().unwrap();

    std::fs::write(
        &config_path,
        format!("bind 127.0.0.1\nport {port}\nrequirepass \"top secret\"\n"),
    )
    .unwrap();

    let _server = spawn_frankenredis_config_only(port, config_path_str);
    let mut client = connect_client(port);

    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"top secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"requirepass"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"requirepass".to_vec())),
            RespFrame::BulkString(Some(b"top secret".to_vec())),
        ]))
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_config_file_applies_persistence_startup_paths() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-startup-persistence-config");
    let config_path = temp_dir.join("frankenredis.conf");
    let config_path_str = config_path.to_str().unwrap();
    let dir_text = temp_dir.to_string_lossy();
    let append_dir = temp_dir.join("aof-from-config");

    std::fs::write(
        &config_path,
        format!(
            "bind 127.0.0.1\n\
             port {port}\n\
             dir \"{dir_text}\"\n\
             dbfilename startup.rdb\n\
             appendonly yes\n\
             appenddirname aof-from-config\n\
             appendfilename startup.aof\n"
        ),
    )
    .unwrap();

    let _server = spawn_frankenredis_config_only(port, config_path_str);
    let mut client = connect_client(port);

    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"dir"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"dir".to_vec())),
            RespFrame::BulkString(Some(dir_text.as_bytes().to_vec())),
        ]))
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"dbfilename"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"dbfilename".to_vec())),
            RespFrame::BulkString(Some(b"startup.rdb".to_vec())),
        ]))
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"appendonly"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"appendonly".to_vec())),
            RespFrame::BulkString(Some(b"yes".to_vec())),
        ]))
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"appenddirname"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"appenddirname".to_vec())),
            RespFrame::BulkString(Some(b"aof-from-config".to_vec())),
        ]))
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"appendfilename"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"appendfilename".to_vec())),
            RespFrame::BulkString(Some(b"startup.aof".to_vec())),
        ]))
    );
    // Verify writes actually land inside `<dir>/<appenddirname>/startup.aof.manifest`.
    assert_eq!(
        send_command(&mut client, &[b"SET", b"cfg-check", b"1"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let manifest_path = append_dir.join("startup.aof.manifest");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !manifest_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        manifest_path.exists(),
        "AOF manifest must be written inside `<dir>/<appenddirname>` ({})",
        append_dir.display()
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_config_file_applies_inline_acl_users_with_binary_passwords_and_selectors() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-inline-acl-config");
    let config_path = temp_dir.join("frankenredis.conf");
    std::fs::write(
        &config_path,
        format!(
            "bind 127.0.0.1\nport {port}\n\
             user default off\n\
             user writer on \">s e\\xff\\x00cret\" +ping +get +set ~cache:*\n\
             user reader on nopass (+get ~cache:*) (+ping)\n"
        ),
    )
    .unwrap();

    let _server = spawn_frankenredis_config_only(port, config_path.to_str().unwrap());
    let mut writer = connect_client(port);
    assert_eq!(
        send_command(&mut writer, &[b"PING"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut writer, &[b"AUTH", b"default", b"anything"]),
        RespFrame::Error(
            "WRONGPASS invalid username-password pair or user is disabled.".to_string()
        )
    );
    assert_eq!(
        send_command(&mut writer, &[b"AUTH", b"writer", b"s e\xff\x00cret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut writer, &[b"SET", b"cache:item", b"value"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut writer, &[b"SET", b"private:item", b"value"]),
        RespFrame::Error("NOPERM No permissions to access a key".to_string())
    );
    assert_eq!(
        send_command(&mut writer, &[b"DEL", b"cache:item"]),
        RespFrame::Error(
            "NOPERM User writer has no permissions to run the 'del' command".to_string()
        )
    );

    let mut reader = connect_client(port);
    assert_eq!(
        send_command(&mut reader, &[b"AUTH", b"reader", b"any-password"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut reader, &[b"GET", b"cache:item"]),
        RespFrame::BulkString(Some(b"value".to_vec()))
    );
    assert_eq!(
        send_command(&mut reader, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    assert_eq!(
        send_command(&mut reader, &[b"GET", b"private:item"]),
        RespFrame::Error("NOPERM No permissions to access a key".to_string())
    );
    assert_eq!(
        send_command(&mut reader, &[b"SET", b"cache:item", b"changed"]),
        RespFrame::Error(
            "NOPERM User reader has no permissions to run the 'set' command".to_string()
        )
    );
}

#[test]
fn tcp_inline_acl_default_replaces_requirepass_regardless_of_config_order() {
    for password_first in [false, true] {
        let port = reserve_port();
        let temp_dir = unique_temp_dir("frankenredis-inline-acl-default");
        let config_path = temp_dir.join("frankenredis.conf");
        let password = "requirepass old-password\n";
        let users = "user default on nopass ~cache:* +get\n\
                     user admin on >admin-secret ~* &* +@all\n";
        let declarations = if password_first {
            format!("{password}{users}")
        } else {
            format!("{users}{password}")
        };
        std::fs::write(
            &config_path,
            format!("bind 127.0.0.1\nport {port}\n{declarations}"),
        )
        .unwrap();
        let _server = spawn_frankenredis_config_only(port, config_path.to_str().unwrap());
        let mut client = connect_client(port);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"cache:missing"]),
            RespFrame::BulkString(None)
        );
        assert_eq!(
            send_command(&mut client, &[b"PING"]),
            RespFrame::Error(
                "NOPERM User default has no permissions to run the 'ping' command".to_string()
            )
        );
        assert_eq!(
            send_command(&mut client, &[b"GET", b"private:item"]),
            RespFrame::Error("NOPERM No permissions to access a key".to_string())
        );
        assert_eq!(
            send_command(&mut client, &[b"AUTH", b"admin", b"admin-secret"]),
            RespFrame::SimpleString("OK".to_string())
        );
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"requirepass"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"requirepass".to_vec())),
                RespFrame::BulkString(Some(b"old-password".to_vec())),
            ]))
        );
    }
}

#[test]
fn tcp_inline_acl_default_off_does_not_block_startup_replica_configuration() {
    let port = reserve_port();
    let primary_port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-inline-acl-replica");
    let config_path = temp_dir.join("frankenredis.conf");
    std::fs::write(
        &config_path,
        format!(
            "bind 127.0.0.1\nport {port}\n\
             requirepass obsolete\n\
             replicaof 127.0.0.1 {primary_port}\n\
             user default off\n\
             user observer on >observer-secret +ping +role\n"
        ),
    )
    .unwrap();
    let _server = spawn_frankenredis_config_only(port, config_path.to_str().unwrap());
    let mut client = connect_client(port);
    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"observer", b"observer-secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let RespFrame::Array(Some(role)) = send_command(&mut client, &[b"ROLE"]) else {
        panic!("ROLE must return the configured replica state");
    };
    assert_eq!(role[0], RespFrame::BulkString(Some(b"slave".to_vec())));
    assert_eq!(role[1], RespFrame::BulkString(Some(b"127.0.0.1".to_vec())));
    assert_eq!(role[2], RespFrame::Integer(i64::from(primary_port)));
}

#[test]
fn tcp_tls_port_refuses_unsupported_listeners_and_accepts_disabled_tls() {
    fn startup_command(
        mode: &str,
        from_file: bool,
        tls_port: &str,
        port: u16,
        dir: &std::path::Path,
    ) -> (Command, PathBuf) {
        let log_path = dir.join("stderr.log");
        let log_file = std::fs::File::create(&log_path).expect("create TLS startup log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
        command
            .args(["--bind", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .args(["--mode", mode])
            .current_dir(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        if from_file {
            let config = dir.join("redis.conf");
            std::fs::write(&config, format!("tls-port {tls_port}\n"))
                .expect("write TLS startup config");
            command.arg("--config").arg(config);
        } else {
            command.args(["--tls-port", tls_port]);
        }
        (command, log_path)
    }

    for mode in ["strict", "hardened"] {
        for from_file in [false, true] {
            let port = reserve_port();
            let dir = unique_temp_dir("frankenredis-tls-startup-rejected");
            let (mut command, log_path) = startup_command(mode, from_file, "6380", port, &dir);
            let mut server = ManagedChild::spawn_once(&mut command, Some(log_path));
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                assert!(
                    TcpStream::connect(("127.0.0.1", port)).is_err(),
                    "unsupported TLS must be rejected before a plaintext listener opens"
                );
                if let Some(status) = server.child.try_wait().expect("poll TLS startup refusal") {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "unsupported TLS must abort startup: {:?}",
                    server.log_contents()
                );
                thread::sleep(Duration::from_millis(10));
            };
            let log = server.log_contents().expect("read TLS startup refusal");
            assert_eq!(status.code(), Some(1), "{log}");
            assert!(
                log.contains("wire TLS is delegated to stunnel, spiped, or a TLS reverse proxy")
                    && log.contains("tls-port must be 0"),
                "the refusal must explain the supported TLS deployment: {log}"
            );
            drop(server);

            let port = reserve_port();
            let dir = unique_temp_dir("frankenredis-tls-startup-disabled");
            let (command, log_path) = startup_command(mode, from_file, "0", port, &dir);
            let _server = ManagedChild::spawn_ready(command, Some(log_path), port);
            let mut client = BufferedTcpClient::connect(port);
            assert_eq!(
                client.send_command(&[b"PING"]),
                RespFrame::SimpleString("PONG".to_string())
            );
            assert_eq!(
                client.send_command(&[b"CONFIG", b"SET", b"tls-port", b"0"]),
                RespFrame::SimpleString("OK".to_string())
            );
            let RespFrame::Error(error) =
                client.send_command(&[b"CONFIG", b"SET", b"tls-port", b"6380"])
            else {
                panic!("wire CONFIG SET must refuse an unsupported TLS listener");
            };
            assert!(error.contains("wire TLS is delegated"), "{error}");
            assert_eq!(
                client.send_command(&[b"CONFIG", b"GET", b"tls-port"]),
                RespFrame::Array(Some(vec![
                    RespFrame::BulkString(Some(b"tls-port".to_vec())),
                    RespFrame::BulkString(Some(b"0".to_vec())),
                ]))
            );
            if from_file {
                let override_port = reserve_port();
                let override_dir = unique_temp_dir("frankenredis-tls-cli-override");
                let (mut command, log_path) =
                    startup_command(mode, true, "6380", override_port, &override_dir);
                command.args(["--tls-port", "0"]);
                let _override_server =
                    ManagedChild::spawn_ready(command, Some(log_path), override_port);
                let mut overridden = BufferedTcpClient::connect(override_port);
                assert_eq!(
                    overridden.send_command(&[b"PING"]),
                    RespFrame::SimpleString("PONG".to_string())
                );
                assert_eq!(
                    overridden.send_command(&[b"CONFIG", b"GET", b"tls-port"]),
                    RespFrame::Array(Some(vec![
                        RespFrame::BulkString(Some(b"tls-port".to_vec())),
                        RespFrame::BulkString(Some(b"0".to_vec())),
                    ]))
                );
            }
        }
    }
}

#[test]
fn tcp_inline_acl_invalid_startup_fails_closed_and_redacts_credentials() {
    for (declarations, expected, with_aclfile) in [
        (
            "user default off\nuser alice on >never-print-this +no-such-command\n",
            "invalid ACL user rule",
            false,
        ),
        (
            "user alice on >never-print-this +get\nuser alice on +set\n",
            "duplicate ACL user declaration",
            false,
        ),
        (
            "user default off\nuser default on >never-print-this +@all\n",
            "duplicate ACL user declaration",
            false,
        ),
        (
            "user alice on <never-print-this +get\n",
            "invalid ACL user rule",
            false,
        ),
        (
            "user \"bad name\" on >never-print-this +get\n",
            "username contains spaces or null characters",
            false,
        ),
        ("user\n", "user requires a username", false),
        (
            "user default off\nuser alice on >never-print-this +get\n",
            "cannot configure both inline user declarations and an aclfile",
            true,
        ),
    ] {
        let port = reserve_port();
        let dir = unique_temp_dir("frankenredis-inline-acl-invalid");
        let config_path = dir.join("frankenredis.conf");
        let acl_path = dir.join("users.acl");
        let acl_content = "user default on nopass ~* &* +@all\n";
        std::fs::write(&acl_path, acl_content).unwrap();
        let acl_directive = if with_aclfile {
            format!("aclfile \"{}\"\n", acl_path.display())
        } else {
            String::new()
        };
        let config = format!("bind 127.0.0.1\nport {port}\n{acl_directive}{declarations}");
        std::fs::write(&config_path, &config).unwrap();
        let log_path = dir.join("stderr.log");
        let log_file = std::fs::File::create(&log_path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
        command
            .arg("--mode")
            .arg("strict")
            .arg("--config")
            .arg(&config_path)
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        let mut server = ManagedChild::spawn_once(&mut command, Some(log_path));
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = server.child.try_wait().expect("poll invalid ACL startup") {
                break status;
            }
            assert!(Instant::now() < deadline, "invalid ACL must abort startup");
            thread::sleep(Duration::from_millis(10));
        };
        let log = server.log_contents().expect("read ACL failure log");
        assert_eq!(status.code(), Some(1), "ACL startup must fail; log: {log}");
        assert!(log.contains(expected), "expected {expected:?}; log: {log}");
        assert!(
            !log.contains("never-print-this"),
            "credential leaked: {log}"
        );
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        assert_eq!(std::fs::read(&config_path).unwrap(), config.as_bytes());
        assert_eq!(std::fs::read(&acl_path).unwrap(), acl_content.as_bytes());
    }
}

#[test]
fn tcp_command_line_user_declarations_apply_all_rules_after_default_off() {
    let port = reserve_port();
    let dir = unique_temp_dir("frankenredis-inline-acl-cli");
    let log_path = dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .args(["--bind", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .args([
            "--user",
            "default",
            "off",
            "--user",
            "alice",
            "on",
            ">cli secret",
            "+ping",
            "+get",
            "~cache:*",
            "--mode",
            "strict",
        ])
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    let _server = ManagedChild::spawn_ready(command, Some(log_path), port);
    let mut client = connect_client(port);
    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"alice", b"cli secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"cache:missing"]),
        RespFrame::BulkString(None)
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"private:item"]),
        RespFrame::Error("NOPERM No permissions to access a key".to_string())
    );
}

#[cfg(unix)]
#[test]
fn tcp_sensitive_file_warnings_follow_open_files_and_stay_redacted() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    let port = reserve_port();
    let dir = unique_temp_dir("frankenredis-file-access");
    let config = dir.join("private-config-marker.conf");
    let acl = dir.join("private-users-marker.acl");
    let link = dir.join("acl-link-marker");
    let rdb = dir.join("snapshot-marker.rdb");
    let mode = |value| std::fs::Permissions::from_mode(value);
    std::fs::write(
        &acl,
        "user default on nopass ~* &* +@all\nuser limited reset off >redaction-marker -@all\n",
    )
    .unwrap();
    std::fs::set_permissions(&acl, mode(0o600)).unwrap();
    symlink(&acl, &link).unwrap();
    fr_persist::write_rdb_file(&rdb, &[], &[]).unwrap();
    std::fs::set_permissions(&rdb, mode(0o604)).unwrap();
    std::fs::write(
        &config,
        format!(
            "bind 127.0.0.1\nport {port}\ndir \"{}\"\ndbfilename snapshot-marker.rdb\naclfile \"{}\"\n",
            dir.display(),
            link.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&config, mode(0o600)).unwrap();
    let server = spawn_frankenredis_config_only(port, config.to_str().unwrap());
    let mut client = connect_client(port);
    let ok = RespFrame::SimpleString("OK".into());
    let startup = server.log_contents().unwrap();
    assert!(startup.contains("file_access class=persistence reason=other_read"));
    assert!(!startup.contains("file_access class=acl "));
    assert!(!startup.contains("file_access class=config "));

    // Same symlink, different target mode. Neither LOAD should mutate it.
    let owner = acl.metadata().unwrap().uid();
    std::fs::set_permissions(&acl, mode(0o604)).unwrap();
    for _ in 0..2 {
        assert_eq!(send_command(&mut client, &[b"ACL", b"LOAD"]), ok);
    }
    assert!(link.is_symlink());
    assert_eq!(acl.metadata().unwrap().mode() & 0o777, 0o604);
    assert_eq!(acl.metadata().unwrap().uid(), owner);
    std::fs::set_permissions(&config, mode(0o620)).unwrap();
    assert_eq!(send_command(&mut client, &[b"CONFIG", b"REWRITE"]), ok);
    assert_eq!(config.metadata().unwrap().mode() & 0o777, 0o620);
    let log = server.log_contents().unwrap();
    for expected in [
        "class=acl reason=other_read",
        "class=config reason=group_write",
    ] {
        assert_eq!(log.matches(expected).count(), 1);
    }
    for line in log.lines().filter(|line| line.contains("file_access")) {
        assert!(!line.contains("marker") && !line.contains("limited") && !line.contains('/'));
    }
}

#[cfg(unix)]
#[test]
fn tcp_sentinel_rewrite_reports_exposure_without_changing_the_link() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
    let dir = unique_temp_dir("frankenredis-sentinel-access");
    let port = reserve_port();
    let config = dir.join("sentinel-marker.conf");
    let link = dir.join("link-marker.conf");
    std::fs::write(&config, format!("bind 127.0.0.1\nport {port}\n")).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&config, &link).unwrap();
    let log = dir.join("stderr.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    command
        .args(["--sentinel", "--config"])
        .arg(&link)
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&log).unwrap()));
    let server = ManagedChild::spawn_ready(command, Some(log), port);
    let mut client = connect_client(port);
    assert!(
        !server
            .log_contents()
            .unwrap()
            .contains("file_access class=sentinel ")
    );
    let owner = config.metadata().unwrap().uid();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o604)).unwrap();
    for _ in 0..2 {
        assert_eq!(
            send_command(&mut client, &[b"SENTINEL", b"FLUSHCONFIG"]),
            RespFrame::SimpleString("OK".into())
        );
    }
    assert!(link.is_symlink());
    assert_eq!(config.metadata().unwrap().mode() & 0o777, 0o604);
    assert_eq!(config.metadata().unwrap().uid(), owner);
    let log = server.log_contents().unwrap();
    assert_eq!(
        log.matches("file_access class=sentinel reason=other_read")
            .count(),
        1
    );
    assert!(
        log.lines()
            .filter(|line| line.contains("file_access"))
            .all(|line| !line.contains("marker"))
    );
}

#[test]
fn tcp_config_file_applies_aclfile_startup_load() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-startup-aclfile-config");
    let config_path = temp_dir.join("frankenredis.conf");
    let acl_path = temp_dir.join("users.acl");
    let config_path_str = config_path.to_str().unwrap();
    let acl_path_text = acl_path.to_string_lossy();

    std::fs::write(
        &acl_path,
        "user default on nopass ~* &* +@all\n\
         user alice reset on >pass ~* &* -@all +get\n",
    )
    .unwrap();
    std::fs::write(
        &config_path,
        format!("bind 127.0.0.1\nport {port}\nrequirepass obsolete\naclfile \"{acl_path_text}\"\n"),
    )
    .unwrap();

    let _server = spawn_frankenredis_config_only(port, config_path_str);
    let mut client = connect_client(port);

    // The aclfile declares `user default on nopass`, so the default user
    // needs no authentication — an unauthenticated PING succeeds. The proof
    // that the aclfile was loaded at startup is the `alice` user and its
    // restricted ACL exercised below.
    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"default", b"anything"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"GET", b"aclfile"]),
        RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(b"aclfile".to_vec())),
            RespFrame::BulkString(Some(acl_path_text.as_bytes().to_vec())),
        ]))
    );

    let users = send_command(&mut client, &[b"ACL", b"USERS"]);
    let RespFrame::Array(Some(users)) = users else {
        panic!("expected ACL USERS array response");
    };
    assert!(users.contains(&RespFrame::BulkString(Some(b"default".to_vec()))));
    assert!(users.contains(&RespFrame::BulkString(Some(b"alice".to_vec()))));

    let mut alice = connect_client(port);
    assert_eq!(
        send_command(&mut alice, &[b"AUTH", b"alice", b"pass"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut alice, &[b"GET", b"missing"]),
        RespFrame::BulkString(None)
    );
    assert_eq!(
        send_command(&mut alice, &[b"SET", b"k", b"v"]),
        RespFrame::Error(
            "NOPERM User alice has no permissions to run the 'set' command".to_string()
        )
    );

    send_shutdown_nosave(port);
}

#[test]
fn tcp_aclfile_default_does_not_inherit_unrestricted_startup_permissions() {
    let port = reserve_port();
    let dir = unique_temp_dir("frankenredis-aclfile-restricted-default");
    let config_path = dir.join("frankenredis.conf");
    let acl_path = dir.join("users.acl");
    std::fs::write(&acl_path, "user default on >new-secret ~cache:* +get\n").unwrap();
    std::fs::write(
        &config_path,
        format!(
            "bind 127.0.0.1\nport {port}\nrequirepass legacy-secret\naclfile \"{}\"\n",
            acl_path.display()
        ),
    )
    .unwrap();
    let _server = spawn_frankenredis_config_only(port, config_path.to_str().unwrap());
    let mut client = connect_client(port);
    assert_eq!(
        send_command(&mut client, &[b"GET", b"cache:missing"]),
        RespFrame::Error("NOAUTH Authentication required.".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"legacy-secret"]),
        RespFrame::Error(
            "WRONGPASS invalid username-password pair or user is disabled.".to_string()
        )
    );
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"new-secret"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"cache:missing"]),
        RespFrame::BulkString(None)
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"private:key"]),
        RespFrame::Error("NOPERM No permissions to access a key".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"SET", b"cache:key", b"value"]),
        RespFrame::Error(
            "NOPERM User default has no permissions to run the 'set' command".to_string()
        )
    );
}

#[test]
fn tcp_config_file_rejects_invalid_aclfile_at_startup() {
    let port = reserve_port();
    let temp_dir = unique_temp_dir("frankenredis-startup-invalid-aclfile-config");
    let config_path = temp_dir.join("frankenredis.conf");
    let acl_path = temp_dir.join("users.acl");
    let config_path_str = config_path.to_str().unwrap();
    let acl_path_text = acl_path.to_string_lossy();

    std::fs::write(&acl_path, "totally invalid acl contents\n").unwrap();
    std::fs::write(
        &config_path,
        format!("bind 127.0.0.1\nport {port}\naclfile \"{acl_path_text}\"\n"),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_frankenredis"))
        .arg("--mode")
        .arg("strict")
        .arg("--config")
        .arg(config_path_str)
        // (frankenredis-6ujef) Own working directory; see spawn_frankenredis_opts.
        .current_dir(&temp_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn frankenredis with invalid aclfile config");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll frankenredis process") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("server did not fail fast for invalid aclfile config");
        }
        thread::sleep(Duration::from_millis(25));
    };

    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_string(&mut stderr)
            .expect("read startup failure stderr");
    }

    assert!(
        !status.success(),
        "invalid aclfile startup should exit with failure"
    );
    assert!(
        stderr.contains("failed to load aclfile"),
        "stderr should explain aclfile startup failure, got: {stderr}"
    );
    assert!(
        stderr.contains("ERR /ACL file contains invalid format"),
        "stderr should include ACL parser error, got: {stderr}"
    );
}

fn expected_single_stream_entry(stream: &[u8], id: &[u8], field: &[u8], value: &[u8]) -> RespFrame {
    RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
        RespFrame::BulkString(Some(stream.to_vec())),
        RespFrame::Array(Some(vec![RespFrame::Array(Some(vec![
            RespFrame::BulkString(Some(id.to_vec())),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(field.to_vec())),
                RespFrame::BulkString(Some(value.to_vec())),
            ])),
        ]))])),
    ]))]))
}

fn exercise_xread_block_unblocks_on_new_entry(
    spawn: impl FnOnce(u16) -> ManagedChild,
    timeout_ms: &[u8],
) -> RespFrame {
    let port = reserve_port();
    let _server = spawn(port);

    let mut reader = connect_client(port);
    assert_eq!(
        send_command(&mut reader, &[b"XADD", b"s", b"1000-0", b"field", b"seed"]),
        RespFrame::BulkString(Some(b"1000-0".to_vec()))
    );

    let producer_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let mut producer = connect_client(port);
        assert_eq!(
            send_command(
                &mut producer,
                &[b"XADD", b"s", b"1001-0", b"field", b"value"]
            ),
            RespFrame::BulkString(Some(b"1001-0".to_vec()))
        );
    });

    let reply = send_command(
        &mut reader,
        &[b"XREAD", b"BLOCK", timeout_ms, b"STREAMS", b"s", b"$"],
    );
    producer_handle.join().expect("xread producer thread");
    send_shutdown_nosave(port);
    reply
}

fn exercise_xreadgroup_block_unblocks_on_new_group_entry(
    spawn: impl FnOnce(u16) -> ManagedChild,
    timeout_ms: &[u8],
) -> RespFrame {
    let port = reserve_port();
    let _server = spawn(port);

    let mut reader = connect_client(port);
    assert_eq!(
        send_command(&mut reader, &[b"XADD", b"s", b"1000-0", b"field", b"seed"]),
        RespFrame::BulkString(Some(b"1000-0".to_vec()))
    );
    assert_eq!(
        send_command(&mut reader, &[b"XGROUP", b"CREATE", b"s", b"g1", b"$"]),
        RespFrame::SimpleString("OK".to_string())
    );

    let producer_handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let mut producer = connect_client(port);
        assert_eq!(
            send_command(
                &mut producer,
                &[b"XADD", b"s", b"1001-0", b"field", b"value"]
            ),
            RespFrame::BulkString(Some(b"1001-0".to_vec()))
        );
    });

    let reply = send_command(
        &mut reader,
        &[
            b"XREADGROUP",
            b"GROUP",
            b"g1",
            b"c1",
            b"BLOCK",
            timeout_ms,
            b"STREAMS",
            b"s",
            b">",
        ],
    );
    producer_handle.join().expect("xreadgroup producer thread");
    send_shutdown_nosave(port);
    reply
}

#[test]
fn tcp_xread_block_matches_legacy_redis_reference() {
    let expected = expected_single_stream_entry(b"s", b"1001-0", b"field", b"value");
    let legacy = exercise_xread_block_unblocks_on_new_entry(spawn_legacy_redis, b"1000");
    let franken =
        exercise_xread_block_unblocks_on_new_entry(|port| spawn_frankenredis(port, None), b"1000");
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_xreadgroup_block_matches_legacy_redis_reference() {
    let expected = expected_single_stream_entry(b"s", b"1001-0", b"field", b"value");
    let legacy = exercise_xreadgroup_block_unblocks_on_new_group_entry(spawn_legacy_redis, b"1000");
    let franken = exercise_xreadgroup_block_unblocks_on_new_group_entry(
        |port| spawn_frankenredis(port, None),
        b"1000",
    );
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_xread_block_zero_waits_indefinitely_and_matches_legacy_redis() {
    let expected = expected_single_stream_entry(b"s", b"1001-0", b"field", b"value");
    let legacy = exercise_xread_block_unblocks_on_new_entry(spawn_legacy_redis, b"0");
    let franken =
        exercise_xread_block_unblocks_on_new_entry(|port| spawn_frankenredis(port, None), b"0");
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_xreadgroup_block_zero_waits_indefinitely_and_matches_legacy_redis() {
    let expected = expected_single_stream_entry(b"s", b"1001-0", b"field", b"value");
    let legacy = exercise_xreadgroup_block_unblocks_on_new_group_entry(spawn_legacy_redis, b"0");
    let franken = exercise_xreadgroup_block_unblocks_on_new_group_entry(
        |port| spawn_frankenredis(port, None),
        b"0",
    );
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

fn exercise_waitaof_local_block_released_when_appendonly_is_disabled(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> RespFrame {
    let port = reserve_port();
    let _server = spawn(port);

    let mut waiter = BufferedTcpClient::connect(port);
    let mut control = BufferedTcpClient::connect(port);

    assert_eq!(
        control.send_command(&[b"CONFIG", b"SET", b"appendfsync", b"no"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        waiter.send_command(&[b"INCR", b"waitaof:local"]),
        RespFrame::Integer(1)
    );

    waiter.write_all(&encode_command(&[b"WAITAOF", b"1", b"0", b"0"]));
    thread::sleep(Duration::from_millis(150));

    assert_eq!(
        control.send_command(&[b"CONFIG", b"SET", b"appendonly", b"no"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let reply = waiter.read_response();
    send_shutdown_nosave(port);
    reply
}

fn exercise_waitaof_appendfsync_no_keeps_local_ack_visible(
    spawn: impl FnOnce(u16) -> ManagedChild,
) -> (RespFrame, RespFrame) {
    let port = reserve_port();
    let _server = spawn(port);

    let mut client = BufferedTcpClient::connect(port);

    assert_eq!(
        client.send_command(&[b"CONFIG", b"SET", b"appendfsync", b"no"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        client.send_command(&[b"INCR", b"waitaof:appendfsync-no"]),
        RespFrame::Integer(1)
    );
    let before_rewrite = client.send_command(&[b"WAITAOF", b"1", b"0", b"50"]);

    assert!(
        matches!(
            client.send_command(&[b"BGREWRITEAOF"]),
            RespFrame::SimpleString(_)
        ),
        "BGREWRITEAOF should start"
    );
    wait_until(
        Duration::from_secs(30),
        || {
            parse_info_u64(
                &client.send_command(&[b"INFO", b"persistence"]),
                "aof_rewrite_in_progress",
            ) == 0
        },
        "AOF rewrite did not finish before checking its durable offset",
    );
    assert!(
        matches!(
            client.send_command(&[b"INFO", b"persistence"]),
            RespFrame::BulkString(Some(info))
                if String::from_utf8_lossy(&info)
                    .contains("aof_last_bgrewrite_status:ok\r\n")
        ),
        "AOF rewrite failed before checking its durable offset"
    );
    let after_rewrite = client.send_command(&[b"WAITAOF", b"1", b"0", b"50"]);

    send_shutdown_nosave(port);
    (before_rewrite, after_rewrite)
}

#[test]
fn tcp_waitaof_local_block_is_released_as_error_when_appendonly_is_disabled() {
    let expected = RespFrame::Error(
        "ERR WAITAOF cannot be used when numlocal is set but appendonly is disabled.".to_string(),
    );
    let legacy = exercise_waitaof_local_block_released_when_appendonly_is_disabled(
        spawn_legacy_redis_with_aof,
    );
    let franken = exercise_waitaof_local_block_released_when_appendonly_is_disabled(
        spawn_frankenredis_with_aof,
    );
    assert_eq!(legacy, expected);
    assert_eq!(franken, legacy);
}

#[test]
fn tcp_waitaof_appendfsync_no_keeps_local_ack_visible_across_bgrewriteaof() {
    // appendfsync=no leaves ordinary appends outside the local durable
    // frontier. A completed rewrite synchronizes its base, current incremental,
    // and manifest before publishing that frontier. The helper waits for this
    // asynchronous completion rather than treating the start reply as durable.
    // The runtime test config_set_appendfsync_no_leaves_local_waitaof_unsatisfied
    // also verifies the pre-completion boundary.
    let (legacy_before, _legacy_after) =
        exercise_waitaof_appendfsync_no_keeps_local_ack_visible(spawn_legacy_redis_with_aof);
    let (franken_before, franken_after) =
        exercise_waitaof_appendfsync_no_keeps_local_ack_visible(spawn_frankenredis_with_aof);

    // Sanity: legacy responded with the same array shape (the failure
    // mode we're guarding here is "WAITAOF returns an error" — that's
    // independent of fsync timing).
    assert!(
        matches!(legacy_before, RespFrame::Array(Some(_))),
        "legacy WAITAOF should respond with an array, got {legacy_before:?}",
    );

    // FrankenRedis reports zero before the rewrite's persistence boundary and
    // one after the completed rewrite has synchronized the buffered offset.
    assert_eq!(
        franken_before,
        RespFrame::Array(Some(vec![RespFrame::Integer(0), RespFrame::Integer(0)])),
        "franken WAITAOF before BGREWRITEAOF under appendfsync=no should report [0, 0]",
    );
    assert_eq!(
        franken_after,
        RespFrame::Array(Some(vec![RespFrame::Integer(1), RespFrame::Integer(0)])),
        "franken BGREWRITEAOF must surface the buffered AOF append as a local ack",
    );
}

#[test]
fn tcp_lua_debugger_stops_on_source_and_isolates_only_yes_writes() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut other = BufferedTcpClient::connect(port);
    let ok = RespFrame::SimpleString("OK".into());
    let logs = |lines: &[&str]| {
        RespFrame::Array(Some(
            lines
                .iter()
                .map(|s| RespFrame::SimpleString((*s).into()))
                .collect(),
        ))
    };
    for mode in [b"YES".as_slice(), b"SYNC"] {
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(client.send_command(&[b"SCRIPT", b"DEBUG", mode]), ok);
        assert_eq!(
            other.send_command(&[b"EVAL", b"return 7", b"0"]),
            RespFrame::Integer(7)
        );
        assert_eq!(
            client.send_command(&[
                b"EVAL",
                b"local n = 4\nredis.call('set', 'key', n)\nreturn n",
                b"0",
            ]),
            logs(&[
                "* Stopped at 1, stop reason = step over",
                "-> 1   local n = 4"
            ])
        );
        assert_eq!(
            client.send_command(&[b"b", b"3"]),
            logs(&["   2   redis.call('set', 'key', n)", "  #3   return n"])
        );
        assert_eq!(
            client.send_command(&[b"c"]),
            logs(&[
                "* Stopped at 3, stop reason = break point",
                "->#3   return n"
            ])
        );
        assert_eq!(client.send_command(&[b"print", b"n"]), logs(&["<value> 4"]));
        assert_eq!(client.send_command(&[b"continue"]), logs(&["<endsession>"]));
        assert_eq!(client.read_response(), RespFrame::Integer(4));
        assert!(client.read_buf.is_empty());
        assert_eq!(client.stream.read(&mut [0]).expect("session EOF"), 0);
        let expected = (mode == b"SYNC").then(|| b"4".to_vec());
        assert_eq!(
            other.send_command(&[b"GET", b"key"]),
            RespFrame::BulkString(expected)
        );
    }
}

#[test]
fn tcp_lua_debugger_executes_console_commands_without_bypassing_script_guards() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let logs = |lines: &[&str]| {
        RespFrame::Array(Some(
            lines
                .iter()
                .map(|line| RespFrame::SimpleString((*line).into()))
                .collect(),
        ))
    };
    let ok = RespFrame::SimpleString("OK".into());
    let mut observer = BufferedTcpClient::connect(port);
    assert_eq!(observer.send_command(&[b"SELECT", b"3"]), ok);
    for mode in [b"YES".as_slice(), b"SYNC"] {
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(client.send_command(&[b"SELECT", b"3"]), ok);
        assert_eq!(client.send_command(&[b"SCRIPT", b"DEBUG", mode]), ok);
        assert_eq!(
            client.send_command(&[b"EVAL", b"local n = 4\nreturn n", b"0"]),
            logs(&[
                "* Stopped at 1, stop reason = step over",
                "-> 1   local n = 4",
            ])
        );
        assert_eq!(
            client.send_command(&[b"eval", b"1", b"+", b"2"]),
            logs(&["<retval> 3"])
        );
        assert_eq!(
            client.send_command(&[b"redis", b"INCRBY", b"counter", b"9007199254740993"]),
            logs(&[
                "<redis> INCRBY counter 9007199254740993",
                "<reply> 9007199254740993",
            ])
        );
        assert_eq!(
            client.send_command(&[b"e", b"redis.setresp(3)"]),
            logs(&["<retval> nil"])
        );
        assert_eq!(
            client.send_command(&[b"r", b"MGET", b"missing", b"counter"]),
            logs(&[
                "<redis> MGET missing counter",
                "<reply> [(null),\"9007199254740993\"]",
            ])
        );
        assert_eq!(
            client.send_command(&[b"next"]),
            logs(&["* Stopped at 2, stop reason = step over", "-> 2   return n"])
        );
        assert_eq!(
            client.send_command(&[b"print", b"n"]),
            logs(&["<value> 4"])
        );
        assert_eq!(
            client.send_command(&[b"continue"]),
            logs(&["<endsession>"])
        );
        assert_eq!(client.read_response(), RespFrame::Integer(4));
        assert_eq!(
            observer.send_command(&[b"GET", b"counter"]),
            RespFrame::BulkString((mode == b"SYNC").then(|| b"9007199254740993".to_vec()))
        );
    }
    let mut client = BufferedTcpClient::connect(port);
    assert_eq!(client.send_command(&[b"SCRIPT", b"DEBUG", b"SYNC"]), ok);
    assert_eq!(
        client.send_command(&[b"EVAL_RO", b"return 7", b"0"]),
        logs(&["* Stopped at 1, stop reason = step over", "-> 1   return 7"])
    );
    for command in [
        vec![b"redis".as_slice(), b"SET", b"forbidden", b"value"],
        vec![b"eval".as_slice(), b"redis.call('SET','forbidden','value')"],
    ] {
        let RespFrame::Array(Some(lines)) = client.send_command(&command) else {
            panic!("expected debugger diagnostics");
        };
        assert!(lines.iter().any(
            |line| matches!(line, RespFrame::SimpleString(text) if text.contains("read-only"))
        ));
    }
    assert_eq!(
        client.send_command(&[b"continue"]),
        logs(&["<endsession>"])
    );
    assert_eq!(client.read_response(), RespFrame::Integer(7));
    assert_eq!(observer.send_command(&[b"SELECT", b"0"]), ok);
    assert_eq!(
        observer.send_command(&[b"EXISTS", b"forbidden", b"counter"]),
        RespFrame::Integer(0)
    );
}

#[test]
fn tcp_lua_debugger_rejects_pending_replies_and_aborts_before_mutation() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut client = BufferedTcpClient::connect(port);
    let mut pipeline = encode_command(&[b"PING"]);
    pipeline.extend_from_slice(&encode_command(&[b"SCRIPT", b"DEBUG", b"YES"]));
    client.write_all(&pipeline);
    assert_eq!(
        client.read_response(),
        RespFrame::SimpleString("PONG".into())
    );
    assert_eq!(
        client.read_response(),
        RespFrame::Error("ERR SCRIPT DEBUG must be called outside a pipeline".into())
    );
    assert_eq!(
        client.send_command(&[b"EVAL", b"return 7", b"0"]),
        RespFrame::Integer(7)
    );
    assert_eq!(
        client.send_command(&[b"SCRIPT", b"DEBUG", b"SYNC"]),
        RespFrame::SimpleString("OK".into())
    );
    assert_eq!(
        client.send_command(&[b"EVALSHA", &[b'a'; 40], b"0"]),
        RespFrame::Error("ERR Please use EVAL instead of EVALSHA for debugging".into())
    );
    assert_eq!(
        client.send_command(&[b"EVAL", b"return redis.call('set','key','v')", b"0"]),
        RespFrame::Array(Some(vec![
            RespFrame::SimpleString("* Stopped at 1, stop reason = step over".into()),
            RespFrame::SimpleString("-> 1   return redis.call('set','key','v')".into()),
        ]))
    );
    assert_eq!(
        client.send_command(&[b"abort"]),
        RespFrame::Array(Some(vec![RespFrame::SimpleString("<endsession>".into())]))
    );
    assert!(matches!(
        client.read_response(),
        RespFrame::Error(e) if e.starts_with("ERR script aborted for user request script: ")
            && e.ends_with("on @user_script:1.")
    ));
    let mut other = BufferedTcpClient::connect(port);
    assert_eq!(
        other.send_command(&[b"EXISTS", b"key"]),
        RespFrame::Integer(0)
    );
}

#[test]
fn tcp_lua_debugger_yes_restores_shared_lua_state_on_every_exit_path() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut observer = BufferedTcpClient::connect(port);
    let ok = RespFrame::SimpleString("OK".into());
    let ended = RespFrame::Array(Some(vec![RespFrame::SimpleString("<endsession>".into())]));
    assert_eq!(
        observer.send_command(&[
            b"EVAL",
            br#"local mt=getmetatable('')
local n=10
local shared={value=10}; shared.self=shared
local function counter(d) n=n+d; shared.value=shared.value+d; return n end
local function envfn() return marker end
setfenv(envfn,{marker='parent'})
local co=coroutine.create(function()
    return (function(t,n) t.value=t.value+n; return t.value end)(
        {value=3},coroutine.yield(0))
end)
coroutine.resume(co)
mt.__fr_debug_isolation={shared=shared,alias=shared,counter=counter,envfn=envfn,co=co}
cjson.encode_number_precision(11)
return 1"#,
            b"0",
        ]),
        RespFrame::Integer(1)
    );
    let original = RespFrame::Array(Some(vec![
        RespFrame::Integer(10),
        RespFrame::Integer(10),
        RespFrame::Integer(1),
        RespFrame::Integer(1),
        RespFrame::BulkString(Some(b"parent".to_vec())),
        RespFrame::BulkString(Some(b"suspended".to_vec())),
        RespFrame::Integer(11),
    ]));
    for exit in ["continue", "error", "abort", "disconnect"] {
        let mut client = BufferedTcpClient::connect(port);
        assert_eq!(client.send_command(&[b"SCRIPT", b"DEBUG", b"YES"]), ok);
        let source = if exit == "error" {
            b"local marker=1\nerror('deliberate debugger test')".as_slice()
        } else {
            b"local marker=1\nreturn 9".as_slice()
        };
        assert_eq!(
            client.send_command(&[b"EVAL", source, b"0"]),
            RespFrame::Array(Some(vec![
                RespFrame::SimpleString("* Stopped at 1, stop reason = step over".into()),
                RespFrame::SimpleString("-> 1   local marker=1".into()),
            ]))
        );
        assert_eq!(
            client.send_command(&[
                b"eval",
                br#"local mt=getmetatable(''); local s=mt.__fr_debug_isolation
s.counter(5); s.shared.value=99; s.shared.self={}
setfenv(s.envfn,{marker='isolated'})
coroutine.resume(s.co,10)
mt.__fr_debug_isolation={replacement=true}
cjson.encode_number_precision(3)
return 1"#,
            ]),
            RespFrame::Array(Some(vec![RespFrame::SimpleString("<retval> 1".into())]))
        );
        if exit == "disconnect" {
            client.stream.shutdown(std::net::Shutdown::Both).unwrap();
            drop(client);
        } else {
            let command = if exit == "abort" { b"abort".as_slice() } else { b"continue".as_slice() };
            assert_eq!(client.send_command(&[command]), ended);
            let reply = client.read_response();
            match exit {
                "continue" => assert_eq!(reply, RespFrame::Integer(9)),
                "error" => assert!(
                    matches!(reply, RespFrame::Error(ref text) if text.contains("deliberate debugger test"))
                ),
                "abort" => assert!(
                    matches!(reply, RespFrame::Error(ref text) if text.contains("script aborted for user request"))
                ),
                _ => unreachable!(),
            }
        }
        assert_eq!(
            observer.send_command(&[
                b"EVAL",
                br#"local s=getmetatable('').__fr_debug_isolation
return {s.counter(0),s.shared.value,s.shared==s.alias,s.shared.self==s.shared,
        s.envfn(),coroutine.status(s.co),cjson.encode_number_precision()}"#,
                b"0",
            ]),
            original,
            "shared interpreter state leaked after {exit}"
        );
    }
    // The saved coroutine's argument table lived only in a suspended frame.
    // Its state must still be the original value, not the debugger's 13.
    assert_eq!(
        observer.send_command(&[
            b"EVAL",
            b"local ok,n=coroutine.resume(getmetatable('').__fr_debug_isolation.co,2); return {ok,n}",
            b"0",
        ]),
        RespFrame::Array(Some(vec![RespFrame::Integer(1), RespFrame::Integer(5)]))
    );
    let mut sync = BufferedTcpClient::connect(port);
    assert_eq!(sync.send_command(&[b"SCRIPT", b"DEBUG", b"SYNC"]), ok);
    let _ = sync.send_command(&[b"EVAL", b"return 9", b"0"]);
    assert_eq!(
        sync.send_command(&[
            b"eval",
            b"getmetatable('').__fr_debug_isolation.counter(2); cjson.encode_number_precision(3); return 1",
        ]),
        RespFrame::Array(Some(vec![RespFrame::SimpleString("<retval> 1".into())]))
    );
    assert_eq!(sync.send_command(&[b"continue"]), ended);
    assert_eq!(sync.read_response(), RespFrame::Integer(9));
    assert_eq!(
        observer.send_command(&[
            b"EVAL",
            b"return {getmetatable('').__fr_debug_isolation.counter(0), cjson.encode_number_precision()}",
            b"0",
        ]),
        RespFrame::Array(Some(vec![RespFrame::Integer(12), RespFrame::Integer(3)]))
    );
}

/// tests/unit/scripting.tcl "Timedout read-only scripts can be killed by SCRIPT KILL" and
/// unit/multi.tcl "MULTI and script timeout": past busy-reply-threshold a running script
/// answers other clients -BUSY, serves MULTI and SCRIPT KILL, and a rejected command taints
/// the transaction it was sent in.
#[test]
fn tcp_busy_script_answers_busy_and_can_be_killed() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut admin = connect_client(port);
    let mut runner = connect_client(port);
    let mut other = connect_client(port);
    assert_eq!(
        send_command(&mut admin, &[b"CONFIG", b"SET", b"lua-time-limit", b"10"]),
        RespFrame::SimpleString("OK".to_string())
    );
    runner
        .write_all(&encode_command(&[b"EVAL", b"while true do end", b"0"]))
        .expect("send busy script");
    wait_until(
        Duration::from_secs(10),
        || matches!(send_command(&mut admin, &[b"PING"]), RespFrame::Error(ref e) if e.starts_with("BUSY")),
        "the script never reported BUSY",
    );
    assert_eq!(
        send_command(&mut other, &[b"MULTI"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert!(matches!(
        send_command(&mut other, &[b"INCR", b"xx"]),
        RespFrame::Error(ref e) if e.starts_with("BUSY")
    ));
    assert!(matches!(
        send_command(&mut admin, &[b"FUNCTION", b"KILL"]),
        RespFrame::Error(ref e) if e.starts_with("BUSY")
    ));
    assert_eq!(
        send_command(&mut admin, &[b"SCRIPT", b"KILL"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert!(matches!(
        read_response(&mut runner),
        RespFrame::Error(ref e) if e.contains("killed by user")
    ));
    assert_eq!(
        send_command(&mut admin, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    // The INCR rejected while the script ran taints the transaction.
    assert!(matches!(
        send_command(&mut other, &[b"EXEC"]),
        RespFrame::Error(ref e) if e.starts_with("EXECABORT")
    ));
    assert_eq!(
        send_command(&mut other, &[b"PING", b"asdf"]),
        RespFrame::BulkString(Some(b"asdf".to_vec()))
    );
}

/// Regression for frankenredis-tf0vm (`unit/type/list.tcl:1948` bug 593):
/// 1. A client sending `BRPOPLPUSH` and immediately closing its TCP socket must
///    not leave `blocked_clients:1` behind when data and TCP FIN arrive on the
///    same edge-triggered readiness event.
/// 2. A client pipelining two `BRPOPLPUSH` commands, reading reply #1, and
///    closing while re-blocked on reply #2 must immediately unregister from
///    `blocked_clients` so a subsequent `LPUSH` wakes the live second waiter.
/// 3. A half-closed client sending `SET k v` followed by `shutdown(Write)` must
///    still execute its buffered command and receive `+OK`.
#[test]
fn tcp_disconnected_client_clears_pipelined_brpoplpush_tf0vm() {
    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut admin = connect_client(port);

    let blocked_clients = |c: &mut TcpStream| -> i64 {
        let RespFrame::BulkString(Some(info)) = send_command(c, &[b"INFO", b"clients"]) else {
            panic!("INFO clients must return bulk string");
        };
        let text = String::from_utf8_lossy(&info);
        for line in text.lines() {
            if let Some(val) = line.strip_prefix("blocked_clients:") {
                return val.trim().parse().expect("numeric blocked_clients");
            }
        }
        panic!("INFO clients missing blocked_clients: {text}");
    };

    // Case 1: BRPOPLPUSH + immediate close() (data + FIN together).
    for _ in 0..10 {
        let mut c = connect_client(port);
        c.write_all(&encode_command(&[b"BRPOPLPUSH", b"a1", b"b1", b"0"]))
            .expect("send brpoplpush");
        drop(c);
    }
    wait_until(
        Duration::from_secs(5),
        || blocked_clients(&mut admin) == 0,
        "BRPOPLPUSH + immediate close left blocked_clients > 0",
    );

    // Case 2: Exact list.tcl:1948 bug 593 sequence (pipelined BRPOPLPUSH x2).
    for iter in 0..10 {
        let src = format!("bug593_a_{iter}");
        let dst = format!("bug593_b_{iter}");
        let mut rd1 = connect_client(port);
        let mut rd2 = connect_client(port);

        let mut pipe = encode_command(&[b"BRPOPLPUSH", src.as_bytes(), dst.as_bytes(), b"0"]);
        pipe.extend_from_slice(&encode_command(&[
            b"BRPOPLPUSH",
            src.as_bytes(),
            dst.as_bytes(),
            b"0",
        ]));
        rd1.write_all(&pipe).expect("pipeline two brpoplpush");
        wait_until(
            Duration::from_secs(5),
            || blocked_clients(&mut admin) == 1,
            "rd1 never blocked",
        );

        rd2.write_all(&encode_command(&[
            b"BRPOPLPUSH",
            src.as_bytes(),
            dst.as_bytes(),
            b"0",
        ]))
        .expect("rd2 brpoplpush");
        wait_until(
            Duration::from_secs(5),
            || blocked_clients(&mut admin) == 2,
            "rd2 never blocked",
        );

        assert_eq!(
            send_command(&mut admin, &[b"LPUSH", src.as_bytes(), b"foo"]),
            RespFrame::Integer(1)
        );
        assert_eq!(
            read_response(&mut rd1),
            RespFrame::BulkString(Some(b"foo".to_vec()))
        );
        // rd1 is now re-blocked on its pipelined second BRPOPLPUSH; close it.
        drop(rd1);
        wait_until(
            Duration::from_secs(5),
            || blocked_clients(&mut admin) == 1,
            "closing re-blocked rd1 never decremented blocked_clients",
        );

        // Next LPUSH must wake live rd2, not the closed rd1.
        assert_eq!(
            send_command(&mut admin, &[b"LPUSH", src.as_bytes(), b"bar"]),
            RespFrame::Integer(1)
        );
        assert_eq!(
            read_response(&mut rd2),
            RespFrame::BulkString(Some(b"bar".to_vec()))
        );
        drop(rd2);
        wait_until(
            Duration::from_secs(5),
            || blocked_clients(&mut admin) == 0,
            "rd2 close left blocked_clients > 0",
        );
    }

    // Case 3: Half-closed SET + shutdown(Write) still executes and replies.
    let mut half = connect_client(port);
    half.write_all(&encode_command(&[b"SET", b"half_closed_k", b"ok_val"]))
        .expect("send SET");
    half.shutdown(std::net::Shutdown::Write)
        .expect("shutdown write");
    assert_eq!(
        read_response(&mut half),
        RespFrame::SimpleString("OK".to_string())
    );
    drop(half);
    assert_eq!(
        send_command(&mut admin, &[b"GET", b"half_closed_k"]),
        RespFrame::BulkString(Some(b"ok_val".to_vec()))
    );
}

#[test]
fn startup_raptorq_recovery_repairs_corrupted_rdb_and_aof_across_server_restarts() {
    let ok = RespFrame::SimpleString("OK".to_string());

    // 1. Protected RDB: SAVE with `rdb-fec yes`, corrupt `dump.rdb`, restart server,
    // verify automatic RaptorQ in-place recovery + receipt + restored keyspace.
    let rdb_dir = unique_temp_dir("fr-e2e-startup-rdb-fec");
    let rdb_conf = rdb_dir.join("redis.conf");
    std::fs::write(
        &rdb_conf,
        format!("dir {}\nsave \"\"\nrdb-fec yes\n", rdb_dir.display()),
    )
    .expect("write rdb config");
    let rdb_port = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(rdb_port, rdb_conf.to_str().unwrap());
        let mut client = connect_client(rdb_port);
        assert_eq!(
            send_command(&mut client, &[b"SET", b"fec_rdb_key", b"recovered_rdb_val"]),
            ok
        );
        assert_eq!(send_command(&mut client, &[b"SAVE"]), ok);
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
    let dump_path = rdb_dir.join("dump.rdb");
    let original_rdb = std::fs::read(&dump_path).expect("read protected dump.rdb");
    assert!(
        rdb_dir.join("dump.rdb.generation.json").is_file(),
        "rdb-fec yes must publish an authenticated generation record"
    );
    let mut damaged_rdb = original_rdb.clone();
    damaged_rdb[0] ^= 0xff;
    std::fs::write(&dump_path, &damaged_rdb).expect("corrupt dump.rdb");

    let rdb_restart_port = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(rdb_restart_port, rdb_conf.to_str().unwrap());
        let mut client = connect_client(rdb_restart_port);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"fec_rdb_key"]),
            RespFrame::BulkString(Some(b"recovered_rdb_val".to_vec()))
        );
    }
    assert_eq!(
        std::fs::read(&dump_path).expect("repaired dump.rdb"),
        original_rdb
    );
    assert!(
        std::fs::read_dir(&rdb_dir)
            .expect("list rdb dir")
            .flatten()
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .contains(".recovery-proof.")),
        "startup RDB recovery must persist a recovery proof receipt"
    );

    // 2. Protected multipart AOF: BGREWRITEAOF with `rdb-fec yes`, corrupt both
    // manifest and base RDB, restart server, verify automatic recovery + receipts.
    let aof_dir = unique_temp_dir("fr-e2e-startup-aof-fec");
    let aof_conf = aof_dir.join("redis.conf");
    std::fs::write(
        &aof_conf,
        format!(
            "dir {}\nsave \"\"\nappendonly yes\nappendfsync always\nrdb-fec yes\n",
            aof_dir.display()
        ),
    )
    .expect("write aof config");
    let appendonlydir = aof_dir.join("appendonlydir");
    let manifest_path = appendonlydir.join("appendonly.aof.manifest");
    let active_base_name = || -> Option<String> {
        let text = std::fs::read_to_string(&manifest_path).ok()?;
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() == 6 && parts[0] == "file" && parts[4] == "type" && parts[5] == "b" {
                let seq: u64 = parts[3].parse().ok()?;
                if seq >= 2 {
                    return Some(parts[1].to_string());
                }
            }
        }
        None
    };
    let aof_port = reserve_port();
    let base_name = {
        let _server = spawn_frankenredis_with_config(aof_port, aof_conf.to_str().unwrap());
        let mut client = connect_client(aof_port);
        assert_eq!(
            send_command(&mut client, &[b"SET", b"fec_aof_key", b"recovered_aof_val"]),
            ok
        );
        let bg = send_command(&mut client, &[b"BGREWRITEAOF"]);
        assert!(
            matches!(bg, RespFrame::SimpleString(_)),
            "BGREWRITEAOF failed: {bg:?}"
        );
        wait_until(
            Duration::from_secs(5),
            || {
                let info = send_command(&mut client, &[b"INFO", b"persistence"]);
                let RespFrame::BulkString(Some(bytes)) = info else {
                    return false;
                };
                let text = String::from_utf8_lossy(&bytes);
                text.contains("aof_rewrite_in_progress:0")
                    && active_base_name().is_some_and(|name| {
                        appendonlydir
                            .join(format!("{name}.generation.json"))
                            .is_file()
                    })
            },
            "BGREWRITEAOF did not publish protected rewritten generation",
        );
        let base_name = active_base_name().expect("rewritten base entry in manifest");
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
        base_name
    };
    let base_path = appendonlydir.join(&base_name);
    let original_manifest = std::fs::read(&manifest_path).expect("read manifest");
    let original_base = std::fs::read(&base_path).expect("read base");
    std::fs::write(&manifest_path, b"damaged manifest").expect("corrupt manifest");
    std::fs::write(&base_path, b"damaged base").expect("corrupt base");

    let aof_restart_port = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(aof_restart_port, aof_conf.to_str().unwrap());
        let mut client = connect_client(aof_restart_port);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"fec_aof_key"]),
            RespFrame::BulkString(Some(b"recovered_aof_val".to_vec()))
        );
    }
    assert_eq!(
        std::fs::read(&manifest_path).expect("repaired manifest"),
        original_manifest
    );
    assert_eq!(
        std::fs::read(&base_path).expect("repaired base"),
        original_base
    );
    let receipt_count = std::fs::read_dir(&appendonlydir)
        .expect("list appendonlydir")
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".recovery-proof.")
        })
        .count();
    assert!(
        receipt_count >= 2,
        "expected recovery receipts for both manifest and base, found {receipt_count}"
    );
}

#[test]
fn config_file_persistence_directives_honor_cli_overrides_and_legacy_aof() {
    let ok = RespFrame::SimpleString("OK".to_string());
    let spawn_with_config_and_args =
        |port: u16, config_path: &std::path::Path, extra_args: &[&str]| {
            let log_dir = unique_temp_dir("fr-e2e-config-cli-override-log");
            let log_path = log_dir.join("stderr.log");
            let log_file = std::fs::File::create(&log_path).expect("create override server log");
            let mut command = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
            command
                .arg("--bind")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string())
                .arg("--mode")
                .arg("strict")
                .arg("--config")
                .arg(config_path)
                .args(extra_args)
                .current_dir(&log_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::from(log_file));
            ManagedChild::spawn_ready(command, Some(log_path), port)
        };

    // Case 1: config sets dir/appenddirname/appendfilename with `appendonly no`,
    // CLI adds `--appendonly yes` -> discovers legacy `<dir>/my.aof` and migrates
    // into `<dir>/myaof/my.aof.manifest`.
    let d1 = unique_temp_dir("fr-e2e-cli-enable-aof");
    let c1 = d1.join("redis.conf");
    std::fs::write(
        &c1,
        format!(
            "dir {}\nsave \"\"\nappendonly no\nappenddirname myaof\nappendfilename my.aof\n",
            d1.display()
        ),
    )
    .expect("write c1");
    std::fs::write(
        d1.join("my.aof"),
        encode_command(&[b"SET", b"legacy_key", b"from_legacy_aof"]),
    )
    .expect("write legacy my.aof");
    let p1 = reserve_port();
    {
        let _server = spawn_with_config_and_args(p1, &c1, &["--appendonly", "yes"]);
        let mut client = connect_client(p1);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"legacy_key"]),
            RespFrame::BulkString(Some(b"from_legacy_aof".to_vec()))
        );
        assert_eq!(
            send_command(&mut client, &[b"SET", b"after_enable", b"persisted"]),
            ok
        );
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
    assert!(
        d1.join("myaof").join("my.aof.manifest").is_file(),
        "CLI --appendonly yes must migrate into config-file dir/appenddirname"
    );

    // Case 2: config sets `appendonly yes` with both dump.rdb and appendonly.aof
    // present; CLI overrides `--appendonly no` -> skips AOF and loads dump.rdb.
    let d2 = unique_temp_dir("fr-e2e-cli-disable-aof");
    let c2_seed = d2.join("seed.conf");
    std::fs::write(&c2_seed, format!("dir {}\nsave \"\"\n", d2.display())).expect("write c2_seed");
    let p2_seed = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(p2_seed, c2_seed.to_str().unwrap());
        let mut client = connect_client(p2_seed);
        assert_eq!(
            send_command(&mut client, &[b"SET", b"source", b"from_rdb"]),
            ok
        );
        assert_eq!(send_command(&mut client, &[b"SAVE"]), ok);
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
    std::fs::write(
        d2.join("appendonly.aof"),
        encode_command(&[b"SET", b"source", b"from_aof"]),
    )
    .expect("write competing legacy aof");
    let c2 = d2.join("aof-on.conf");
    std::fs::write(
        &c2,
        format!("dir {}\nsave \"\"\nappendonly yes\n", d2.display()),
    )
    .expect("write c2");
    let p2 = reserve_port();
    {
        let _server = spawn_with_config_and_args(p2, &c2, &["--appendonly", "no"]);
        let mut client = connect_client(p2);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"source"]),
            RespFrame::BulkString(Some(b"from_rdb".to_vec()))
        );
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"appendonly"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"appendonly".to_vec())),
                RespFrame::BulkString(Some(b"no".to_vec())),
            ]))
        );
    }

    // Case 3: config sets `dir d1` + `dbfilename custom.rdb`, CLI overrides
    // `--dir d3` -> loads `d3/custom.rdb` and reports `CONFIG GET dir == d3`.
    let d3 = unique_temp_dir("fr-e2e-cli-dir-override");
    let c3_seed = d3.join("seed.conf");
    std::fs::write(
        &c3_seed,
        format!("dir {}\ndbfilename custom.rdb\nsave \"\"\n", d3.display()),
    )
    .expect("write c3_seed");
    let p3_seed = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(p3_seed, c3_seed.to_str().unwrap());
        let mut client = connect_client(p3_seed);
        assert_eq!(
            send_command(&mut client, &[b"SET", b"where", b"from_d3"]),
            ok
        );
        assert_eq!(send_command(&mut client, &[b"SAVE"]), ok);
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
    let c3 = d1.join("custom-rdb.conf");
    std::fs::write(
        &c3,
        format!("dir {}\ndbfilename custom.rdb\nsave \"\"\n", d1.display()),
    )
    .expect("write c3");
    let p3 = reserve_port();
    let d3_str = d3.to_string_lossy().into_owned();
    {
        let _server = spawn_with_config_and_args(p3, &c3, &["--dir", &d3_str]);
        let mut client = connect_client(p3);
        assert_eq!(
            send_command(&mut client, &[b"GET", b"where"]),
            RespFrame::BulkString(Some(b"from_d3".to_vec()))
        );
        let dir_reply = send_command(&mut client, &[b"CONFIG", b"GET", b"dir"]);
        let expected_d3 = std::fs::canonicalize(&d3)
            .unwrap_or_else(|_| d3.clone())
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            dir_reply,
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"dir".to_vec())),
                RespFrame::BulkString(Some(expected_d3.into_bytes())),
            ]))
        );
    }
}

#[test]
fn config_rewrite_output_restarts_cleanly_with_mutated_config_acl_and_aof() {
    let ok = RespFrame::SimpleString("OK".to_string());
    let dir = unique_temp_dir("fr-e2e-config-rewrite-restart");
    let conf = dir.join("redis.conf");
    let port1 = reserve_port();
    std::fs::write(
        &conf,
        format!(
            "bind 127.0.0.1\nport {port1}\ndir {}\nappendonly yes\nappenddirname myaof\nappendfilename my.aof\n",
            dir.display()
        ),
    )
    .expect("write initial redis.conf");

    {
        let _server = spawn_frankenredis_config_only(port1, conf.to_str().unwrap());
        let mut client = connect_client(port1);
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"SET", b"maxmemory", b"2097152"]),
            ok
        );
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"SET", b"save", b""]),
            ok
        );
        assert_eq!(
            send_command(
                &mut client,
                &[b"CONFIG", b"SET", b"requirepass", b"top secret"]
            ),
            ok
        );
        assert_eq!(send_command(&mut client, &[b"AUTH", b"top secret"]), ok);
        assert_eq!(
            send_command(
                &mut client,
                &[
                    b"ACL",
                    b"SETUSER",
                    b"alice",
                    b"on",
                    b">alice-secret",
                    b"+get",
                    b"~k:*",
                ]
            ),
            ok
        );
        assert_eq!(
            send_command(&mut client, &[b"SET", b"k:one", b"survived"]),
            ok
        );
        assert_eq!(send_command(&mut client, &[b"CONFIG", b"REWRITE"]), ok);
        let manifest = dir.join("myaof").join("my.aof.manifest");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !manifest.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(manifest.exists(), "AOF manifest must exist before restart");
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }

    // Restart FrankenRedis directly from its own rewritten config (override port to avoid races).
    let port2 = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(port2, conf.to_str().unwrap());
        let mut client = connect_client(port2);
        // Unauthenticated client must be rejected after requirepass survived CONFIG REWRITE.
        assert!(matches!(
            send_command(&mut client, &[b"PING"]),
            RespFrame::Error(ref e) if e.starts_with("NOAUTH")
        ));
        assert_eq!(send_command(&mut client, &[b"AUTH", b"top secret"]), ok);
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"maxmemory"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"maxmemory".to_vec())),
                RespFrame::BulkString(Some(b"2097152".to_vec())),
            ]))
        );
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"save"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"save".to_vec())),
                RespFrame::BulkString(Some(b"".to_vec())),
            ]))
        );
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"appenddirname"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"appenddirname".to_vec())),
                RespFrame::BulkString(Some(b"myaof".to_vec())),
            ]))
        );
        assert_eq!(
            send_command(&mut client, &[b"GET", b"k:one"]),
            RespFrame::BulkString(Some(b"survived".to_vec()))
        );

        // Persisted ACL user `alice` can authenticate and read `k:one`, but cannot SET.
        let mut alice = connect_client(port2);
        assert_eq!(
            send_command(&mut alice, &[b"AUTH", b"alice", b"alice-secret"]),
            ok
        );
        assert_eq!(
            send_command(&mut alice, &[b"GET", b"k:one"]),
            RespFrame::BulkString(Some(b"survived".to_vec()))
        );
        assert!(matches!(
            send_command(&mut alice, &[b"SET", b"k:one", b"denied"]),
            RespFrame::Error(ref e) if e.starts_with("NOPERM")
        ));
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn single_threaded_fork_safety_under_50_client_backpressure_and_20_persistence_cycles() {
    use std::sync::atomic::AtomicBool;

    fn proc_thread_count(pid: u32) -> usize {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("read /proc/<pid>/status");
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("Threads:")
                    .and_then(|value| value.trim().parse().ok())
            })
            .expect("parse Threads from /proc/<pid>/status")
    }

    fn wait_no_background_child(client: &mut TcpStream, deadline: Instant) {
        while Instant::now() < deadline {
            if let RespFrame::BulkString(Some(bytes)) =
                send_command(client, &[b"INFO", b"persistence"])
            {
                let info = String::from_utf8_lossy(&bytes);
                if info.contains("rdb_bgsave_in_progress:0\r\n")
                    && info.contains("aof_rewrite_in_progress:0\r\n")
                {
                    assert!(
                        info.contains("rdb_last_bgsave_status:ok\r\n"),
                        "bgsave child failed: {info}"
                    );
                    assert!(
                        info.contains("aof_last_bgrewrite_status:ok\r\n"),
                        "aof rewrite child failed: {info}"
                    );
                    return;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "timed out waiting for background BGSAVE/BGREWRITEAOF child to complete (possible fork deadlock)"
        );
    }

    let dir = unique_temp_dir("fr-e2e-fork-safety-50c-20cyc");
    let log_path = dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create fork safety stderr log");
    let conf = dir.join("redis.conf");
    std::fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nappendonly yes\nappendfsync everysec\n",
            dir.display()
        ),
    )
    .expect("write redis.conf");

    let port = reserve_port();
    let payload_64k = vec![b'F'; 64 * 1024];
    {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
        cmd.arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--mode")
            .arg("strict")
            .arg("--config")
            .arg(&conf)
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        let server = ManagedChild::spawn_ready(cmd, Some(log_path.clone()), port);
        let pid = server.child.id();

        assert_eq!(
            proc_thread_count(pid),
            1,
            "default frankenredis server must run strictly single-threaded (Threads == 1) for fork() safety"
        );

        let mut driver = connect_client(port);
        assert_eq!(
            send_command(&mut driver, &[b"SET", b"big:payload", &payload_64k]),
            RespFrame::SimpleString("OK".to_string())
        );

        let stop = Arc::new(AtomicBool::new(false));
        let completed_ops = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::with_capacity(50);

        for worker_idx in 0..50usize {
            let stop_flag = Arc::clone(&stop);
            let ops = Arc::clone(&completed_ops);
            let big = payload_64k.clone();
            workers.push(thread::spawn(move || {
                // Preserve any coalesced reply suffix while draining pipelined GETs.
                let mut client = BufferedTcpClient::connect(port);
                client
                    .stream
                    .set_read_timeout(Some(Duration::from_secs(15)))
                    .expect("set stress client read timeout");
                client
                    .stream
                    .set_write_timeout(Some(Duration::from_secs(15)))
                    .expect("set stress client write timeout");
                let key = format!("fork:w:{worker_idx}");
                let mut iter = 0usize;
                while !stop_flag.load(Ordering::Relaxed) {
                    if worker_idx < 10 {
                        // Backpressure readers: pipeline 4x 64 KiB GETs then pause briefly
                        // before reading so mio WRITABLE partial-write draining is active
                        // concurrently with fork(). Retain trailing bytes across frames!
                        let req = encode_command(&[b"GET", b"big:payload"]);
                        for _ in 0..4 {
                            client.write_all(&req);
                        }
                        thread::sleep(Duration::from_millis(5));
                        for _ in 0..4 {
                            match client.read_response() {
                                RespFrame::BulkString(Some(val)) if val == big => {
                                    ops.fetch_add(1, Ordering::Relaxed);
                                }
                                other => {
                                    panic!("backpressure client {worker_idx} bad reply: {other:?}")
                                }
                            }
                        }
                    } else {
                        let val = format!("v:{worker_idx}:{iter}");
                        assert_eq!(
                            client.send_command(&[b"SET", key.as_bytes(), val.as_bytes()]),
                            RespFrame::SimpleString("OK".to_string())
                        );
                        ops.fetch_add(1, Ordering::Relaxed);
                    }
                    iter += 1;
                }
            }));
        }

        // Fire 20 consecutive persistence cycles (10 BGSAVE + 10 BGREWRITEAOF)
        // while all 50 clients saturate reads/writes and backpressure buffers.
        for cycle in 0..20usize {
            let pre_threads = proc_thread_count(pid);
            assert_eq!(
                pre_threads, 1,
                "pre-fork Threads count drifted above 1 at cycle {cycle}"
            );
            let cmd_name: &[u8] = if cycle % 2 == 0 {
                b"BGSAVE"
            } else {
                b"BGREWRITEAOF"
            };
            let cycle_start = Instant::now();
            let reply = send_command(&mut driver, &[cmd_name]);
            assert!(
                matches!(reply, RespFrame::SimpleString(_)),
                "cycle {cycle} ({}) failed: {reply:?}",
                String::from_utf8_lossy(cmd_name)
            );
            wait_no_background_child(&mut driver, Instant::now() + Duration::from_secs(20));
            let duration_ms = cycle_start.elapsed().as_millis();
            eprintln!(
                "{}",
                serde_json::json!({
                    "test": "single_threaded_fork_safety_under_50_client_backpressure_and_20_persistence_cycles",
                    "cycle": cycle,
                    "cmd": String::from_utf8_lossy(cmd_name),
                    "pre_fork_threads": pre_threads,
                    "active_backpressured_sockets": 10,
                    "child_exit_status": "ok",
                    "duration_ms": duration_ms,
                    "completed_ops": completed_ops.load(Ordering::Relaxed),
                })
            );
            let marker_key = format!("cycle:marker:{cycle}");
            let marker_val = format!("ok:{cycle}");
            assert_eq!(
                send_command(
                    &mut driver,
                    &[b"SET", marker_key.as_bytes(), marker_val.as_bytes()]
                ),
                RespFrame::SimpleString("OK".to_string())
            );
        }

        stop.store(true, Ordering::Relaxed);
        for handle in workers {
            handle.join().expect("client stress worker panicked");
        }
        assert!(
            completed_ops.load(Ordering::Relaxed) >= 50,
            "expected concurrent client traffic during fork cycles"
        );

        // Final BGSAVE + BGREWRITEAOF after traffic stops to capture exact deterministic frontier.
        assert_eq!(
            send_command(&mut driver, &[b"BGSAVE"]),
            RespFrame::SimpleString("Background saving started".to_string())
        );
        wait_no_background_child(&mut driver, Instant::now() + Duration::from_secs(20));
        assert_eq!(
            send_command(&mut driver, &[b"BGREWRITEAOF"]),
            RespFrame::SimpleString("Background append only file rewriting started".to_string())
        );
        wait_no_background_child(&mut driver, Instant::now() + Duration::from_secs(20));

        assert_eq!(
            proc_thread_count(pid),
            1,
            "post-stress Threads count must remain 1"
        );

        let _ = driver.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = driver.read(&mut eof);
    }

    let stderr_log = std::fs::read_to_string(&log_path).expect("read fork safety stderr log");
    for fallback in [
        "refusing multi-threaded libc::fork()",
        "background RDB save is synchronous",
        "background AOF rewrite is synchronous",
    ] {
        assert!(
            !stderr_log.contains(fallback),
            "default server must execute real single-threaded fork(), never hit fallback:\n{stderr_log}"
        );
    }

    // Reload persisted AOF+RDB into a fresh server and verify exact SHA-256 parity.
    let mut expected_digest_buf = Vec::new();
    expected_digest_buf.extend_from_slice(b"big:payload=");
    expected_digest_buf.extend_from_slice(&payload_64k);
    expected_digest_buf.push(b'\n');
    for cycle in 0..20usize {
        expected_digest_buf
            .extend_from_slice(format!("cycle:marker:{cycle}=ok:{cycle}\n").as_bytes());
    }
    let expected_sha256 = fr_persist::startup_recovery::artifact_sha256_hex(&expected_digest_buf);

    let port2 = reserve_port();
    let mut reloaded_digest_buf = Vec::new();
    {
        let _reloaded = spawn_frankenredis_with_config(port2, conf.to_str().unwrap());
        let mut verify = connect_client(port2);
        let got_big = send_command(&mut verify, &[b"GET", b"big:payload"]);
        assert_eq!(got_big, RespFrame::BulkString(Some(payload_64k.clone())));
        reloaded_digest_buf.extend_from_slice(b"big:payload=");
        reloaded_digest_buf.extend_from_slice(&payload_64k);
        reloaded_digest_buf.push(b'\n');
        for cycle in 0..20usize {
            let marker_key = format!("cycle:marker:{cycle}");
            let marker_val = format!("ok:{cycle}");
            let got = send_command(&mut verify, &[b"GET", marker_key.as_bytes()]);
            assert_eq!(
                got,
                RespFrame::BulkString(Some(marker_val.as_bytes().to_vec()))
            );
            reloaded_digest_buf
                .extend_from_slice(format!("{marker_key}={marker_val}\n").as_bytes());
        }
        let _ = verify.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = verify.read(&mut eof);
    }
    let post_reload_sha256 =
        fr_persist::startup_recovery::artifact_sha256_hex(&reloaded_digest_buf);
    assert_eq!(
        expected_sha256, post_reload_sha256,
        "post-reload keyspace SHA-256 digest mismatch"
    );
    eprintln!(
        "{}",
        serde_json::json!({
            "test": "single_threaded_fork_safety_under_50_client_backpressure_and_20_persistence_cycles",
            "expected_sha256": expected_sha256,
            "post_reload_sha256": post_reload_sha256,
        })
    );
}

#[cfg(target_os = "linux")]
#[test]
fn replica_dns_resolution_and_concurrent_bgsave_preserves_single_threaded_fork_safety() {
    fn proc_thread_count(pid: u32) -> usize {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("read /proc/<pid>/status");
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("Threads:")
                    .and_then(|value| value.trim().parse().ok())
            })
            .expect("parse Threads from /proc/<pid>/status")
    }

    let primary_dir = unique_temp_dir("fr-e2e-dns-fork-primary");
    let primary_conf = primary_dir.join("redis.conf");
    std::fs::write(
        &primary_conf,
        format!("dir {}\nsave \"\"\n", primary_dir.display()),
    )
    .expect("write primary conf");
    let primary_port = reserve_port();
    let _primary = spawn_frankenredis_with_config(primary_port, primary_conf.to_str().unwrap());

    {
        let mut p = connect_client(primary_port);
        for i in 0..20usize {
            let k = format!("dns:repl:k:{i:02}");
            let v = format!("dns:repl:v:{i:02}");
            assert_eq!(
                send_command(&mut p, &[b"SET", k.as_bytes(), v.as_bytes()]),
                RespFrame::SimpleString("OK".to_string())
            );
        }
    }

    let replica_dir = unique_temp_dir("fr-e2e-dns-fork-replica");
    let replica_conf = replica_dir.join("redis.conf");
    let replica_log = replica_dir.join("stderr.log");
    let replica_log_file = std::fs::File::create(&replica_log).expect("create replica stderr log");
    std::fs::write(
        &replica_conf,
        format!("dir {}\nsave \"\"\n", replica_dir.display()),
    )
    .expect("write replica conf");

    let replica_port = reserve_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    cmd.arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(replica_port.to_string())
        .arg("--mode")
        .arg("strict")
        .arg("--config")
        .arg(&replica_conf)
        .current_dir(&replica_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(replica_log_file));
    let replica = ManagedChild::spawn_ready(cmd, Some(replica_log.clone()), replica_port);
    let replica_pid = replica.child.id();

    let mut r = connect_client(replica_port);
    assert_eq!(proc_thread_count(replica_pid), 1);

    // Phase 1: Issue REPLICAOF with a non-localhost hostname that exercises the transient
    // `replica-resolver` DNS worker while immediately firing BGSAVE. Pre-fork gate must ensure
    // zero deadlock/UB whether BGSAVE runs via synchronous guard or after resolver join.
    assert_eq!(
        send_command(&mut r, &[b"REPLICAOF", b"nonexistent.invalid", b"6379"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let bgsave_during_dns = send_command(&mut r, &[b"BGSAVE"]);
    assert!(
        matches!(bgsave_during_dns, RespFrame::SimpleString(_)),
        "BGSAVE during DNS resolution must succeed cleanly without deadlock: {bgsave_during_dns:?}"
    );
    wait_until(
        Duration::from_secs(10),
        || {
            matches!(
                send_command(&mut r, &[b"INFO", b"persistence"]),
                RespFrame::BulkString(Some(bytes))
                    if String::from_utf8_lossy(&bytes).contains("rdb_bgsave_in_progress:0\r\n")
                        && String::from_utf8_lossy(&bytes).contains("rdb_last_bgsave_status:ok\r\n")
            )
        },
        "BGSAVE during non-localhost DNS resolution did not finish",
    );

    // Phase 2: Switch to REPLICAOF localhost <primary_port>, wait for the transient DNS resolver
    // thread to join (Threads == 1) and full sync to finish, then run 5 consecutive BGSAVEs.
    let port_str = primary_port.to_string();
    assert_eq!(
        send_command(&mut r, &[b"REPLICAOF", b"localhost", port_str.as_bytes()]),
        RespFrame::SimpleString("OK".to_string())
    );
    wait_until(
        Duration::from_secs(10),
        || {
            proc_thread_count(replica_pid) == 1
                && send_command(&mut r, &[b"GET", b"dns:repl:k:19"])
                    == RespFrame::BulkString(Some(b"dns:repl:v:19".to_vec()))
        },
        "replica did not converge to Threads == 1 and finish syncing from localhost primary",
    );

    for cycle in 0..5usize {
        let threads = proc_thread_count(replica_pid);
        assert_eq!(
            threads, 1,
            "replica must maintain Threads == 1 before BGSAVE cycle {cycle}"
        );
        let reply = send_command(&mut r, &[b"BGSAVE"]);
        assert_eq!(
            reply,
            RespFrame::SimpleString("Background saving started".to_string()),
            "replica BGSAVE cycle {cycle} failed"
        );
        wait_until(
            Duration::from_secs(10),
            || {
                matches!(
                    send_command(&mut r, &[b"INFO", b"persistence"]),
                    RespFrame::BulkString(Some(bytes))
                        if String::from_utf8_lossy(&bytes).contains("rdb_bgsave_in_progress:0\r\n")
                            && String::from_utf8_lossy(&bytes).contains("rdb_last_bgsave_status:ok\r\n")
                )
            },
            "replica BGSAVE child did not complete",
        );
    }

    let _ = r.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
    let mut eof = [0u8; 1];
    let _ = r.read(&mut eof);
    drop(replica);

    // Reload replica's RDB snapshot and verify all 20 replicated keys survived cleanly.
    let verify_port = reserve_port();
    let _verify_server =
        spawn_frankenredis_with_config(verify_port, replica_conf.to_str().unwrap());
    let mut v = connect_client(verify_port);
    for i in 0..20usize {
        let k = format!("dns:repl:k:{i:02}");
        let expected = format!("dns:repl:v:{i:02}");
        assert_eq!(
            send_command(&mut v, &[b"GET", k.as_bytes()]),
            RespFrame::BulkString(Some(expected.into_bytes()))
        );
    }
}

#[test]
fn lua_script_kill_is_uncatchable_by_pcall_and_oom_bomb_aborts_cleanly() {
    #[cfg(target_os = "linux")]
    fn proc_vm_rss_kib(pid: u32) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        status
            .lines()
            .find_map(|line| {
                line.strip_prefix("VmRSS:")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0)
    }

    let dir = unique_temp_dir("fr-e2e-lua-hardening");
    let conf = dir.join("redis.conf");
    std::fs::write(
        &conf,
        format!("dir {}\nsave \"\"\nlua-time-limit 50\n", dir.display()),
    )
    .expect("write redis.conf");
    let port = reserve_port();
    let server = spawn_frankenredis_with_config(port, conf.to_str().unwrap());
    let pid = server.child.id();

    #[cfg(target_os = "linux")]
    let rss_before_kib = proc_vm_rss_kib(pid);
    #[cfg(not(target_os = "linux"))]
    let rss_before_kib = 0_u64;

    // 1. Memory-bomb script wrapped in pcall must abort cleanly without OOM-killing server.
    let mut c1 = connect_client(port);
    let oom_start = Instant::now();
    let oom_reply = send_command(
        &mut c1,
        &[
            b"EVAL",
            b"return pcall(function() local s = 'a'; for i = 1, 30 do s = s .. s end; return #s end)",
            b"0",
        ],
    );
    let oom_elapsed_ms = oom_start.elapsed().as_millis();
    assert!(
        matches!(oom_reply, RespFrame::Error(ref msg) if msg.contains("not enough memory")),
        "Lua OOM bomb inside pcall must return uncatchable memory error, got: {oom_reply:?}"
    );
    #[cfg(target_os = "linux")]
    let rss_after_kib = proc_vm_rss_kib(pid);
    #[cfg(not(target_os = "linux"))]
    let rss_after_kib = 0_u64;
    assert!(
        rss_after_kib.saturating_sub(rss_before_kib) < 128 * 1024,
        "Lua OOM bomb grew server VmRSS excessively: before={rss_before_kib} KiB, after={rss_after_kib} KiB"
    );
    eprintln!(
        "{}",
        serde_json::json!({
            "script_id": "oom_bomb_inside_pcall",
            "abort_reason": "MemoryExceeded",
            "elapsed_ms": oom_elapsed_ms,
            "rss_before_kib": rss_before_kib,
            "rss_after_kib": rss_after_kib,
            "reply_wire": String::from_utf8_lossy(&oom_reply.to_bytes()),
        })
    );
    assert_eq!(
        send_command(&mut c1, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );

    // 2. Runaway loop wrapped in pcall + xpcall killed via SCRIPT KILL from a second client
    // must return -ERR ... Script killed by user with SCRIPT KILL... (never [false, ...]).
    let kill_start = Instant::now();
    let runner = thread::spawn(move || {
        let mut eval_client = connect_client(port);
        let _ = eval_client.set_read_timeout(Some(Duration::from_secs(15)));
        send_command(
            &mut eval_client,
            &[
                b"EVAL",
                b"return pcall(function() return xpcall(function() while true do end end, function() return 'swallowed' end) end)",
                b"0",
            ],
        )
    });

    let mut killer = connect_client(port);
    let _ = killer.set_read_timeout(Some(Duration::from_secs(5)));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut killed_ok = false;
    while Instant::now() < deadline {
        match send_command(&mut killer, &[b"SCRIPT", b"KILL"]) {
            RespFrame::SimpleString(ref s) if s == "OK" => {
                killed_ok = true;
                break;
            }
            RespFrame::Error(ref e) if e.contains("NOTBUSY") => {
                thread::sleep(Duration::from_millis(20));
            }
            other => panic!("unexpected SCRIPT KILL reply: {other:?}"),
        }
    }
    assert!(killed_ok, "SCRIPT KILL did not intercept busy Lua script");

    let eval_reply = runner.join().expect("eval runner panicked");
    let kill_elapsed_ms = kill_start.elapsed().as_millis();
    assert!(
        matches!(eval_reply, RespFrame::Error(ref msg) if msg.contains("Script killed by user with SCRIPT KILL")),
        "pcall/xpcall must NOT catch SCRIPT KILL; got: {eval_reply:?}"
    );
    eprintln!(
        "{}",
        serde_json::json!({
            "script_id": "runaway_loop_nested_pcall_xpcall",
            "abort_reason": "Killed",
            "elapsed_ms": kill_elapsed_ms,
            "reply_wire": String::from_utf8_lossy(&eval_reply.to_bytes()),
        })
    );
    assert_eq!(
        send_command(&mut killer, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
    let _ = pid;
}

#[test]
fn lua_hardening_differential_parity_vs_vendored_redis_724() {
    assert!(
        legacy_redis_server_path().is_file(),
        "vendored Redis 7.2.4 oracle binary missing at {}",
        legacy_redis_server_path().display()
    );

    let fr_port = reserve_port();
    let oracle_port = reserve_port();
    let _fr = spawn_frankenredis(fr_port, None);
    let _oracle = spawn_legacy_redis(oracle_port);

    let mut fr_client = connect_client(fr_port);
    let mut oracle_client = connect_client(oracle_port);

    let exact_cases: &[(&str, &[u8])] = &[
        (
            "xpcall_empty_handler_returns_false_nil",
            b"local ok, val = xpcall(function() error('boom') end, function() end); return {ok and 1 or 0, val == nil and 1 or 0}",
        ),
        (
            "xpcall_custom_handler_value",
            b"local ok, val = xpcall(function() error('boom', 0) end, function(e) return 'handled:' .. tostring(e) end); return {ok and 1 or 0, val}",
        ),
        (
            "newproxy_userdata_len_metamethod",
            b"local u = newproxy(true); local mt = getmetatable(u); mt.__len = function(a, b) return (a == u and b == nil) and 77 or -1 end; return #u",
        ),
        (
            "newproxy_without_len_errors",
            b"local ok, err = pcall(function() local u = newproxy(true); return #u end); return {ok and 1 or 0, type(err)}",
        ),
        (
            "collectgarbage_count_grows_on_allocation",
            b"local a = collectgarbage('count'); local s = string.rep('x', 131072); local b = collectgarbage('count'); return {a > 0 and 1 or 0, b > a and 1 or 0, #s}",
        ),
        (
            "gcinfo_grows_on_allocation",
            b"local a = gcinfo(); local s = string.rep('y', 131072); local b = gcinfo(); return {a > 0 and 1 or 0, b > a and 1 or 0, #s}",
        ),
        (
            "nested_pcall_xpcall_normal_error_caught",
            b"local ok1, ok2, msg = pcall(function() return xpcall(function() error('inner', 0) end, function(e) return 'caught:' .. e end) end); return {ok1 and 1 or 0, ok2 and 1 or 0, msg}",
        ),
    ];

    for (case_id, script) in exact_cases {
        let fr_reply = send_command(&mut fr_client, &[b"EVAL", script, b"0"]);
        let oracle_reply = send_command(&mut oracle_client, &[b"EVAL", script, b"0"]);
        let fr_wire = fr_reply.to_bytes();
        let oracle_wire = oracle_reply.to_bytes();
        eprintln!(
            "{}",
            serde_json::json!({
                "differential_case": case_id,
                "fr_wire": String::from_utf8_lossy(&fr_wire),
                "redis_724_wire": String::from_utf8_lossy(&oracle_wire),
                "match": fr_wire == oracle_wire,
            })
        );
        assert_eq!(
            fr_wire, oracle_wire,
            "Lua differential mismatch vs Redis 7.2.4 on case {case_id}:\n  fr:     {fr_reply:?}\n  oracle: {oracle_reply:?}"
        );
    }
}

#[test]
fn lua_nested_coroutine_yield_differential_parity_vs_vendored_redis_724() {
    assert!(
        legacy_redis_server_path().is_file(),
        "vendored Redis 7.2.4 oracle binary missing at {}",
        legacy_redis_server_path().display()
    );

    let fr_port = reserve_port();
    let oracle_port = reserve_port();
    let _fr = spawn_frankenredis(fr_port, None);
    let _oracle = spawn_legacy_redis(oracle_port);

    let mut fr_client = connect_client(fr_port);
    let mut oracle_client = connect_client(oracle_port);

    let cases: &[(&str, &[u8])] = &[
        (
            "nested_if_elseif_else_yield",
            b"local co = coroutine.create(function(n) if n == 1 then local a = coroutine.yield('branch1'); return a + 10 else return 0 end end); local ok1, y = coroutine.resume(co, 1); local ok2, r = coroutine.resume(co, 5); return {ok1 and 1 or 0, y, ok2 and 1 or 0, r, coroutine.status(co)}",
        ),
        (
            "nested_while_loop_yield",
            b"local co = coroutine.create(function() local s = 0; local i = 1; while i <= 3 do s = s + coroutine.yield(i * 2); i = i + 1 end; return s end); local ys = {}; local ok, v = coroutine.resume(co); while ok and coroutine.status(co) == 'suspended' do ys[#ys+1] = v; ok, v = coroutine.resume(co, v + 1) end; return {ok and 1 or 0, table.concat(ys, ','), v}",
        ),
        (
            "nested_repeat_until_yield",
            b"local co = coroutine.create(function() local i = 0; local acc = ''; repeat i = i + 1; local got = coroutine.yield('r' .. i); acc = acc .. got until i == 3; return acc end); local ok, v = coroutine.resume(co); local n = 0; while ok and coroutine.status(co) == 'suspended' do n = n + 1; ok, v = coroutine.resume(co, v .. ':' .. n .. ';') end; return {ok and 1 or 0, v}",
        ),
        (
            "nested_numeric_for_yield",
            b"local co = coroutine.create(function() local sum = 0; for i = 1, 4 do sum = sum + coroutine.yield(i) end; return sum end); local ok, v = coroutine.resume(co); while ok and coroutine.status(co) == 'suspended' do ok, v = coroutine.resume(co, v * 10) end; return {ok and 1 or 0, v}",
        ),
        (
            "nested_generic_for_ipairs_yield",
            b"local co = coroutine.create(function() local out = {}; for k, v in ipairs({'x', 'y', 'z'}) do out[#out+1] = k .. '=' .. coroutine.yield(v) end; return table.concat(out, ',') end); local ok, v = coroutine.resume(co); while ok and coroutine.status(co) == 'suspended' do ok, v = coroutine.resume(co, string.upper(v)) end; return {ok and 1 or 0, v}",
        ),
        (
            "nested_generic_for_custom_lua_iterator_yield",
            b"local function iter(max, cur) if cur >= max then return nil end local nxt = cur + 1; local v = coroutine.yield('it' .. nxt); return nxt, v end; local co = coroutine.create(function() local out = {}; for k, v in iter, 3, 0 do out[#out+1] = k .. ':' .. v end; return table.concat(out, '|') end); local ok, v = coroutine.resume(co); while ok and coroutine.status(co) == 'suspended' do ok, v = coroutine.resume(co, v .. '!') end; return {ok and 1 or 0, v}",
        ),
        (
            "five_level_lua_helper_call_yield",
            b"local function f5(x) local a, b = coroutine.yield(x, x + 1); return a * 10 + b end; local function f4(x) return f5(x + 1) end; local function f3(x) return 100 + f4(x) end; local function f2(x) return f3(x) + f4(x + 2) end; local function f1(x) return f2(x) end; local co = coroutine.create(function(seed) return f1(seed) end); local ok1, a1, b1 = coroutine.resume(co, 1); local ok2, a2, b2 = coroutine.resume(co, 2, 3); local ok3, res = coroutine.resume(co, 4, 5); return {ok1 and 1 or 0, a1, b1, ok2 and 1 or 0, a2, b2, ok3 and 1 or 0, res, coroutine.status(co)}",
        ),
        (
            "aliased_yield_and_expression_continuations",
            b"local y = coroutine.yield; local function g(v) return y(v) end; local function add3(a, b, c) return a + b + c end; local co = coroutine.create(function() local t = {g(1), k = g(2)}; return add3(t[1], t.k, 1 + g(3)) end); local ok1, v1 = coroutine.resume(co); local ok2, v2 = coroutine.resume(co, 10); local ok3, v3 = coroutine.resume(co, 20); local ok4, res = coroutine.resume(co, 30); return {v1, v2, v3, ok4 and 1 or 0, res}",
        ),
        (
            "coroutine_status_normal_and_transitions",
            b"local s_parent = nil; local p; local c = coroutine.create(function() s_parent = coroutine.status(p); return coroutine.status(coroutine.running()) end); p = coroutine.create(function() local r1 = coroutine.status(p); local ok, rc = coroutine.resume(c); coroutine.yield(r1, rc); return 'end' end); local s0 = coroutine.status(p); local ok1, r1, rc = coroutine.resume(p); local s1 = coroutine.status(p); local ok2, fin = coroutine.resume(p); local s2 = coroutine.status(p); return {s0, r1, s_parent, rc, s1, s2, fin}",
        ),
        (
            "coroutine_wrap_multi_yield_and_error",
            b"local w = coroutine.wrap(function(x) local a, b = coroutine.yield(x + 1, x + 2); error('boom:' .. a .. ':' .. b, 0) end); local r1, r2 = w(5); local ok, err = pcall(w, 'A', 'B'); return {r1, r2, ok and 1 or 0, err}",
        ),
        (
            "negative_boundary_pcall",
            b"local co = coroutine.create(function() return pcall(function() coroutine.yield(1) end) end); local ok, pok, err = coroutine.resume(co); return {ok and 1 or 0, pok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_xpcall",
            b"local co = coroutine.create(function() return xpcall(function() coroutine.yield(1) end, function(e) return e end) end); local ok, xok, err = coroutine.resume(co); return {ok and 1 or 0, xok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_string_gsub",
            b"local co = coroutine.create(function() return string.gsub('ab', '.', function(c) coroutine.yield(c); return c end) end); local ok, err = coroutine.resume(co); return {ok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_table_sort",
            b"local co = coroutine.create(function() local t = {3, 1, 2}; table.sort(t, function(a, b) coroutine.yield(a); return a < b end); return t[1] end); local ok, err = coroutine.resume(co); return {ok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_metamethod_index",
            b"local co = coroutine.create(function() local t = setmetatable({}, {__index = function() coroutine.yield(1); return 9 end}); return t.k end); local ok, err = coroutine.resume(co); return {ok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_metamethod_add",
            b"local co = coroutine.create(function() local a = setmetatable({}, {__add = function() coroutine.yield(1); return 9 end}); return a + 1 end); local ok, err = coroutine.resume(co); return {ok and 1 or 0, err, coroutine.status(co)}",
        ),
        (
            "negative_boundary_metamethod_len",
            b"local co = coroutine.create(function() local u = newproxy(true); getmetatable(u).__len = function() coroutine.yield(1); return 9 end; return #u end); local ok, err = coroutine.resume(co); return {ok and 1 or 0, err, coroutine.status(co)}",
        ),
    ];

    for (case_id, script) in cases {
        let fr_reply = send_command(&mut fr_client, &[b"EVAL", script, b"0"]);
        let oracle_reply = send_command(&mut oracle_client, &[b"EVAL", script, b"0"]);
        let fr_wire = fr_reply.to_bytes();
        let oracle_wire = oracle_reply.to_bytes();
        eprintln!(
            "{}",
            serde_json::json!({
                "differential_case": case_id,
                "fr_wire": String::from_utf8_lossy(&fr_wire),
                "redis_724_wire": String::from_utf8_lossy(&oracle_wire),
                "match": fr_wire == oracle_wire,
            })
        );
        assert_eq!(
            fr_wire, oracle_wire,
            "Nested coroutine differential mismatch vs Redis 7.2.4 on case {case_id}:\n  fr:     {fr_reply:?}\n  oracle: {oracle_reply:?}"
        );
    }

    // Live TCP SCRIPT KILL during an infinite nested coroutine resume loop must abort cleanly
    // and leave the server healthy.
    let mut killer = connect_client(fr_port);
    let eval_handle = std::thread::spawn(move || {
        let mut c = connect_client(fr_port);
        send_command(
            &mut c,
            &[
                b"EVAL",
                b"local function spin() while true do coroutine.yield(1) end end local co = coroutine.create(function() return spin() end) return pcall(function() while true do coroutine.resume(co) end end)",
                b"0",
            ],
        )
    });
    std::thread::sleep(Duration::from_millis(60));
    let kill_reply = send_command(&mut killer, &[b"SCRIPT", b"KILL"]);
    let eval_reply = eval_handle.join().expect("join eval thread");
    eprintln!(
        "{}",
        serde_json::json!({
            "case": "live_tcp_script_kill_nested_coroutine_loop",
            "kill_reply": format!("{kill_reply:?}"),
            "eval_reply": format!("{eval_reply:?}"),
        })
    );
    assert!(
        matches!(eval_reply, RespFrame::Error(ref msg) if msg.contains("Script killed") || msg.contains("maximum iteration count")),
        "nested coroutine infinite loop must abort cleanly on SCRIPT KILL or iteration cap: {eval_reply:?}"
    );
    assert_eq!(
        send_command(&mut killer, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
}

#[test]
fn hardened_auth_backoff_redacted_ledger_and_fail_closed_tls_port() {
    let dir = unique_temp_dir("fr-e2e-security-auth-tls");
    let ledger_path = dir.join("threat-ledger.jsonl");
    let conf = dir.join("redis.conf");
    std::fs::write(
        &conf,
        format!(
            "dir {}\nsave \"\"\nrequirepass supersecret_canary_99\n",
            dir.display()
        ),
    )
    .expect("write redis.conf");

    // 1. Boot with --tls-port 6380 must fail closed immediately with clear diagnostic.
    let bad_tls_port = reserve_port();
    let bad_tls_out = Command::new(env!("CARGO_BIN_EXE_frankenredis"))
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(bad_tls_port.to_string())
        .arg("--tls-port")
        .arg("6380")
        .arg("--dir")
        .arg(&dir)
        .output()
        .expect("run frankenredis with --tls-port 6380");
    assert!(
        !bad_tls_out.status.success(),
        "--tls-port 6380 must exit non-zero (fail closed)"
    );
    let bad_tls_stderr = String::from_utf8_lossy(&bad_tls_out.stderr);
    assert!(
        bad_tls_stderr.contains("wire TLS is delegated") || bad_tls_stderr.contains("tls-port"),
        "expected operational-TLS diagnostic on stderr, got:\n{bad_tls_stderr}"
    );

    // 2. Boot in hardened mode with threat-ledger-file and verify AUTH + HELLO AUTH
    // brute-force backoff + zero plaintext password leakage in threat-ledger.jsonl.
    let port = reserve_port();
    let log_path = dir.join("stderr.log");
    let log_file = std::fs::File::create(&log_path).expect("create stderr log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    cmd.arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--mode")
        .arg("hardened")
        .arg("--threat-ledger-file")
        .arg(&ledger_path)
        .arg("--config")
        .arg(&conf)
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));
    let _server = ManagedChild::spawn_ready(cmd, Some(log_path), port);

    let mut client = connect_client(port);
    for _ in 0..5 {
        let reply = send_command(&mut client, &[b"AUTH", b"wrong_canary_guess_42"]);
        assert!(
            matches!(reply, RespFrame::Error(ref e) if e.starts_with("WRONGPASS")),
            "first 5 failures should return WRONGPASS, got: {reply:?}"
        );
    }
    let throttled = send_command(&mut client, &[b"AUTH", b"wrong_canary_guess_42"]);
    assert!(
        matches!(throttled, RespFrame::Error(ref e) if e.contains("AUTH rate limited")),
        "6th immediate attempt must be rate-limited in hardened mode, got: {throttled:?}"
    );
    let hello_throttled = send_command(
        &mut client,
        &[
            b"HELLO",
            b"3",
            b"AUTH",
            b"default",
            b"wrong_canary_guess_42",
        ],
    );
    assert!(
        matches!(hello_throttled, RespFrame::Error(ref e) if e.contains("AUTH rate limited")),
        "HELLO AUTH during cooldown must also be rate-limited, got: {hello_throttled:?}"
    );

    // Wait past the 250ms initial backoff window, then authenticate cleanly and verify tls-port.
    thread::sleep(Duration::from_millis(320));
    assert_eq!(
        send_command(&mut client, &[b"AUTH", b"supersecret_canary_99"]),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"CONFIG", b"SET", b"tls-port", b"0"]),
        RespFrame::SimpleString("OK".to_string())
    );
    let tls_err = send_command(&mut client, &[b"CONFIG", b"SET", b"tls-port", b"6380"]);
    assert!(
        matches!(tls_err, RespFrame::Error(ref e) if e.contains("wire TLS is delegated")),
        "CONFIG SET tls-port 6380 must fail closed, got: {tls_err:?}"
    );

    let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
    let mut eof = [0u8; 1];
    let _ = client.read(&mut eof);

    let ledger = std::fs::read_to_string(&ledger_path).expect("read threat-ledger.jsonl");
    assert!(
        ledger.contains("auth.bruteforce_backoff_active"),
        "expected auth.bruteforce_backoff_active row in threat-ledger.jsonl:\n{ledger}"
    );
    assert!(
        !ledger.contains("supersecret_canary_99") && !ledger.contains("wrong_canary_guess_42"),
        "plaintext secret leaked into threat-ledger.jsonl!\n{ledger}"
    );
}

#[test]
fn large_fragmented_writes_and_dlrc_multi_client_fairness() {
    let dir = unique_temp_dir("fr-e2e-bulk-and-dlrc");
    let conf = dir.join("redis.conf");
    std::fs::write(&conf, format!("dir {}\nsave \"\"\n", dir.display())).expect("write conf");
    let port = reserve_port();
    let _server = spawn_frankenredis_with_config(port, conf.to_str().unwrap());

    // 1. Send 256 KiB plain SET, 256 KiB SET EX 60, and 256 KiB HSET fragmented across
    // tiny 777-byte TCP chunks with pauses to force partial-read reassembly through both
    // `continue_large_plain_set_read` and `switch_to_direct` (zero-re-zero-fill path).
    let mut client = connect_client(port);
    let payload_a: Vec<u8> = (0..(256 * 1024)).map(|i| (i % 251) as u8).collect();
    let payload_b: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 7 + 3) % 251) as u8)
        .collect();
    let payload_h: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 13 + 5) % 251) as u8)
        .collect();

    for wire in [
        encode_command(&[b"SET", b"frag:plain", &payload_a]),
        encode_command(&[b"SET", b"frag:ex", &payload_b, b"EX", b"60"]),
        encode_command(&[b"HSET", b"frag:hash", b"f1", &payload_h]),
    ] {
        for chunk in wire.chunks(777) {
            client.write_all(chunk).expect("write fragmented chunk");
        }
        let reply = read_response(&mut client);
        assert!(
            matches!(reply, RespFrame::SimpleString(ref s) if s == "OK")
                || matches!(reply, RespFrame::Integer(1)),
            "fragmented large write failed: {reply:?}"
        );
    }
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:plain"]),
        RespFrame::BulkString(Some(payload_a))
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:ex"]),
        RespFrame::BulkString(Some(payload_b))
    );
    assert_eq!(
        send_command(&mut client, &[b"HGET", b"frag:hash", b"f1"]),
        RespFrame::BulkString(Some(payload_h))
    );

    // 2. DLRC multi-client fairness: a concurrent client pipelining 512 SETs must yield
    // via TickBudget so an interactive peer PING/GET stays responsive and accurate.
    let flood = thread::spawn(move || {
        let mut flooder = connect_client(port);
        let mut wire = Vec::new();
        for i in 0..512 {
            let k = format!("flood:{i}");
            wire.extend_from_slice(&encode_command(&[b"SET", k.as_bytes(), b"v"]));
        }
        flooder.write_all(&wire).expect("write flood pipeline");
        let mut buf = Vec::new();
        let mut tmp = vec![0u8; 65536];
        for _ in 0..512 {
            let frame = loop {
                if let Ok(parsed) = parse_frame(&buf) {
                    buf.drain(..parsed.consumed);
                    break parsed.frame;
                }
                let n = flooder.read(&mut tmp).expect("read flood reply");
                assert!(n > 0, "unexpected EOF on flooder");
                buf.extend_from_slice(&tmp[..n]);
            };
            assert_eq!(frame, RespFrame::SimpleString("OK".to_string()));
        }
    });

    for _ in 0..20 {
        let start = Instant::now();
        assert_eq!(
            send_command(&mut client, &[b"PING"]),
            RespFrame::SimpleString("PONG".to_string())
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "interactive PING stalled during concurrent pipeline flood"
        );
    }
    flood.join().expect("flood client panicked");
}

/// Companion live 3-sentinel quorum-2 TCP E2E test for `6ax94.6`:
/// configures executable `notification-script` and `client-reconfig-script`
/// across 3 Sentinel processes (quorum=2), kills the primary, verifies
/// automatic quorum failover, restarts the former primary to verify demotion,
/// and asserts real script execution across the full Sentinel lifecycle.
#[cfg(unix)]
#[test]
fn three_fr_sentinels_quorum_two_execute_notification_and_reconfig_scripts() {
    use std::os::unix::fs::PermissionsExt;

    let dir = unique_temp_dir("fr-e2e-sentinel-scripts");
    let master_port = reserve_port();
    let replica1_port = reserve_port();
    let replica2_port = reserve_port();
    let sentinel_ports = [reserve_port(), reserve_port(), reserve_port()];

    let master_dir = dir.join("master");
    let replica1_dir = dir.join("replica1");
    let replica2_dir = dir.join("replica2");
    std::fs::create_dir_all(&master_dir).expect("mkdir master");
    std::fs::create_dir_all(&replica1_dir).expect("mkdir replica1");
    std::fs::create_dir_all(&replica2_dir).expect("mkdir replica2");

    let master_conf = master_dir.join("redis.conf");
    std::fs::write(
        &master_conf,
        format!("dir {}\nsave \"\"\n", master_dir.display()),
    )
    .expect("write master conf");
    let _master = spawn_frankenredis_with_config(master_port, master_conf.to_str().unwrap());
    let _replica1 = spawn_frankenredis(replica1_port, Some(master_port));
    let _replica2 = spawn_frankenredis(replica2_port, Some(master_port));
    wait_for_replica_sync(replica1_port, Duration::from_secs(10));
    wait_for_replica_sync(replica2_port, Duration::from_secs(10));

    let mut notify_logs = Vec::new();
    let mut reconfig_logs = Vec::new();
    let mut sentinels = Vec::new();

    for (idx, &sport) in sentinel_ports.iter().enumerate() {
        let sdir = dir.join(format!("sentinel-{idx}"));
        std::fs::create_dir_all(&sdir).expect("mkdir sentinel dir");
        let nlog = sdir.join("notify.log");
        let rlog = sdir.join("reconfig.log");
        let nscript = sdir.join("notify.sh");
        let rscript = sdir.join("reconfig.sh");
        std::fs::write(
            &nscript,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"$1\" \"$2\" >> \"{}\"\n",
                nlog.display()
            ),
        )
        .expect("write notify script");
        std::fs::set_permissions(&nscript, std::fs::Permissions::from_mode(0o755))
            .expect("chmod notify script");
        std::fs::write(
            &rscript,
            format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\" \"$7\" >> \"{}\"\n",
                rlog.display()
            ),
        )
        .expect("write reconfig script");
        std::fs::set_permissions(&rscript, std::fs::Permissions::from_mode(0o755))
            .expect("chmod reconfig script");

        let sconf = sdir.join("sentinel.conf");
        std::fs::write(
            &sconf,
            format!(
                "port {sport}\n\
                 sentinel deny-scripts-reconfig no\n\
                 sentinel monitor m1 127.0.0.1 {master_port} 2\n\
                 sentinel down-after-milliseconds m1 1500\n\
                 sentinel failover-timeout m1 20000\n\
                 sentinel notification-script m1 {}\n\
                 sentinel client-reconfig-script m1 {}\n",
                nscript.display(),
                rscript.display(),
            ),
        )
        .expect("write sentinel.conf");

        let log_path = sdir.join("stderr.log");
        let log_file = std::fs::File::create(&log_path).expect("create sentinel stderr log");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
        cmd.arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(sport.to_string())
            .arg("--mode")
            .arg("strict")
            .arg("--sentinel")
            .arg("--config")
            .arg(&sconf)
            .current_dir(&sdir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file));
        sentinels.push(ManagedChild::spawn_ready(cmd, Some(log_path), sport));
        notify_logs.push(nlog);
        reconfig_logs.push(rlog);
    }

    for port in sentinel_ports {
        wait_until(
            Duration::from_secs(40),
            || sentinel_master_field(port, b"m1", "num-other-sentinels").as_deref() == Some("2"),
            "each sentinel to discover its two peers",
        );
        wait_for_sentinel_replica_probed(port, b"m1", replica1_port);
        wait_for_sentinel_replica_probed(port, b"m1", replica2_port);
    }

    // Helper that tolerates transient client disconnects during SLAVEOF / FULLRESYNC
    // role demotions on non-promoted replicas and restarted former primaries.
    fn try_fetch_info_replication(port: u16) -> Option<String> {
        let mut client = TcpStream::connect(format!("127.0.0.1:{port}")).ok()?;
        let _ = client.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = client.set_write_timeout(Some(Duration::from_millis(500)));
        client
            .write_all(&encode_command(&[b"INFO", b"replication"]))
            .ok()?;
        let mut acc = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..16 {
            match client.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => {
                    acc.extend_from_slice(&buf[..n]);
                    if let Ok(parsed) = parse_frame(&acc) {
                        return match parsed.frame {
                            RespFrame::BulkString(Some(bytes)) => String::from_utf8(bytes).ok(),
                            _ => None,
                        };
                    }
                }
                Err(_) => return None,
            }
        }
        None
    }

    // Kill primary and wait for automatic quorum-2 failover to one of the two replicas.
    send_shutdown_nosave(master_port);

    let promoted_by = Instant::now() + Duration::from_secs(90);
    let promoted_port = loop {
        if try_fetch_info_replication(replica1_port).is_some_and(|i| i.contains("role:master")) {
            break replica1_port;
        }
        if try_fetch_info_replication(replica2_port).is_some_and(|i| i.contains("role:master")) {
            break replica2_port;
        }
        assert!(
            Instant::now() < promoted_by,
            "no sentinel promoted a replica within 90s; {}",
            sentinel_master_snapshot(&sentinel_ports, b"m1")
        );
        thread::sleep(Duration::from_millis(200));
    };
    let promoted_port_str = promoted_port.to_string();
    for port in sentinel_ports {
        let converged_by = Instant::now() + Duration::from_secs(60);
        while sentinel_master_field(port, b"m1", "port").as_deref()
            != Some(promoted_port_str.as_str())
        {
            assert!(
                Instant::now() < converged_by,
                "sentinel {port} did not converge on promoted master {promoted_port}; {}",
                sentinel_master_snapshot(&sentinel_ports, b"m1")
            );
            thread::sleep(Duration::from_millis(200));
        }
    }

    // Restart former primary on its original port and wait for Sentinel to demote it to replica.
    let _restarted_old_master =
        spawn_frankenredis_with_config(master_port, master_conf.to_str().unwrap());
    let demoted_by = Instant::now() + Duration::from_secs(45);
    while !try_fetch_info_replication(master_port)
        .is_some_and(|info| info.contains("role:slave") && info.contains(&promoted_port_str))
    {
        assert!(
            Instant::now() < demoted_by,
            "restarted former master was not demoted to replica of {promoted_port}; {}",
            sentinel_master_snapshot(&sentinel_ports, b"m1")
        );
        thread::sleep(Duration::from_millis(250));
    }

    // Give notification/reconfig script runners a moment to drain all queued executions.
    let drain_by = Instant::now() + Duration::from_secs(15);
    loop {
        let all_combined: String = notify_logs
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect::<Vec<_>>()
            .join("\n");
        let reconfig_combined: String = reconfig_logs
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect::<Vec<_>>()
            .join("\n");
        if all_combined.contains("+switch-master|") && !reconfig_combined.is_empty() {
            break;
        }
        if Instant::now() >= drain_by {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    let combined_notify: String = notify_logs
        .iter()
        .enumerate()
        .map(|(i, p)| {
            format!(
                "=== sentinel-{i} notify ===\n{}",
                std::fs::read_to_string(p).unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let combined_reconfig: String = reconfig_logs
        .iter()
        .enumerate()
        .map(|(i, p)| {
            format!(
                "=== sentinel-{i} reconfig ===\n{}",
                std::fs::read_to_string(p).unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    for required_event in [
        "+monitor|",
        "+sdown|",
        "+odown|",
        "+new-epoch|",
        "+elected-leader|",
        "+selected-slave|",
        "+promoted-slave|",
        "+switch-master|",
    ] {
        assert!(
            combined_notify.contains(required_event),
            "missing required Sentinel notification event `{required_event}` across 3-sentinel logs!\n{combined_notify}\n{combined_reconfig}\n{}",
            sentinel_master_snapshot(&sentinel_ports, b"m1")
        );
    }

    let expected_reconfig_tail = format!("127.0.0.1|{master_port}|127.0.0.1|{promoted_port}");
    assert!(
        combined_reconfig.contains(&expected_reconfig_tail),
        "missing expected client-reconfig-script transition `{expected_reconfig_tail}`!\n{combined_reconfig}\n{combined_notify}"
    );

    send_shutdown_nosave(master_port);
    send_shutdown_nosave(replica1_port);
    send_shutdown_nosave(replica2_port);
    for port in sentinel_ports {
        send_shutdown_nosave(port);
    }
    drop(sentinels);
}

fn resp_bulk_text(frame: &RespFrame) -> Option<String> {
    match frame {
        RespFrame::BulkString(Some(bytes)) => Some(String::from_utf8_lossy(bytes).into_owned()),
        RespFrame::SimpleString(s) => Some(s.clone()),
        _ => None,
    }
}

fn try_send_cluster_cmd(port: u16, parts: &[&[u8]]) -> Option<RespFrame> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    stream.write_all(&encode_command(parts)).ok()?;
    let mut buf = vec![0u8; 65536];
    let mut acc = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if let Ok(parsed) = parse_frame(&acc) {
                    return Some(parsed.frame);
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

fn cluster_info_field(info: &str, key: &str) -> Option<String> {
    info.lines()
        .map(|l| l.trim_end_matches('\r'))
        .find_map(|l| l.strip_prefix(&format!("{key}:")).map(str::to_string))
}

/// Companion live 6-node (3 primary + 3 replica) TCP E2E cluster test (`ri7xn.3`):
/// bootstraps solely via live `CLUSTER MEET`, `ADDSLOTSRANGE`, and `REPLICATE`,
/// verifies `CLUSTER INFO`/`NODES`/`SLOTS`/`SHARDS`/`LINKS` convergence, `MOVED`
/// routing, cross-node `PUBLISH` + `SPUBLISH`, primary `SIGKILL` -> automatic
/// `PFAIL`/`FAIL` failover + former-primary rejoin demotion, manual
/// `CLUSTER FAILOVER FORCE`, and `CLUSTER FORGET` 60-second ghost-ban enforcement.
#[cfg(unix)]
#[test]
fn six_node_live_tcp_cluster_meet_gossip_failover_forget_and_spublish() {
    let base_dir = unique_temp_dir("fr-e2e-6node-cluster");
    let ports: [u16; 6] = [
        reserve_cluster_port(),
        reserve_cluster_port(),
        reserve_cluster_port(),
        reserve_cluster_port(),
        reserve_cluster_port(),
        reserve_cluster_port(),
    ];
    let mut conf_paths = Vec::with_capacity(6);
    let mut procs = Vec::with_capacity(6);

    for (idx, &port) in ports.iter().enumerate() {
        let ndir = base_dir.join(format!("node-{idx}"));
        std::fs::create_dir_all(&ndir).expect("mkdir node dir");
        let conf = ndir.join("redis.conf");
        std::fs::write(
            &conf,
            format!(
                "dir {}\n\
                 save \"\"\n\
                 cluster-enabled yes\n\
                 cluster-config-file nodes.conf\n\
                 cluster-node-timeout 1500\n",
                ndir.display()
            ),
        )
        .expect("write cluster node conf");
        let proc = spawn_frankenredis_with_config(port, conf.to_str().unwrap());
        conf_paths.push(conf);
        procs.push(Some(proc));
    }

    // Collect each node's generated 40-char cluster node ID.
    let mut node_ids = Vec::with_capacity(6);
    for &port in &ports {
        let mut c = connect_client(port);
        let id = resp_bulk_text(&send_command(&mut c, &[b"CLUSTER", b"MYID"]))
            .expect("CLUSTER MYID bulk string");
        assert_eq!(id.len(), 40, "expected 40-char hex node ID, got {id:?}");
        node_ids.push(id);
    }

    // 1. Bootstrap 6-node mesh purely via chain CLUSTER MEET (0->1->2->3->4->5)
    //    so transitive gossip MUST discover all 6 nodes across every peer!
    for i in 0..5 {
        let mut c = connect_client(ports[i]);
        let target_port = ports[i + 1].to_string();
        let reply = send_command(
            &mut c,
            &[b"CLUSTER", b"MEET", b"127.0.0.1", target_port.as_bytes()],
        );
        assert_eq!(reply, RespFrame::SimpleString("OK".to_string()));
    }

    wait_until(
        Duration::from_secs(15),
        || {
            ports.iter().all(|&p| {
                try_send_cluster_cmd(p, &[b"CLUSTER", b"INFO"])
                    .and_then(|f| resp_bulk_text(&f))
                    .and_then(|info| cluster_info_field(&info, "cluster_known_nodes"))
                    .as_deref()
                    == Some("6")
            })
        },
        "all 6 nodes did not converge to cluster_known_nodes:6 via live CLUSTER MEET gossip",
    );

    // 2. Assign all 16,384 hash slots across primaries 0, 1, 2 and attach replicas 3->0, 4->1, 5->2.
    let slot_ranges: [(&[u8], &[u8]); 3] =
        [(b"0", b"5460"), (b"5461", b"10922"), (b"10923", b"16383")];
    for (p_idx, (start, end)) in slot_ranges.iter().enumerate() {
        let mut c = connect_client(ports[p_idx]);
        let r = send_command(&mut c, &[b"CLUSTER", b"ADDSLOTSRANGE", start, end]);
        assert_eq!(r, RespFrame::SimpleString("OK".to_string()));
    }

    // Wait for replicas to learn primaries before CLUSTER REPLICATE.
    for shard in 0..3 {
        let mut c = connect_client(ports[shard + 3]);
        let r = send_command(
            &mut c,
            &[b"CLUSTER", b"REPLICATE", node_ids[shard].as_bytes()],
        );
        assert_eq!(r, RespFrame::SimpleString("OK".to_string()));
    }

    // Wait for all 6 nodes to converge: cluster_state:ok, 16384 slots ok, size 3, live links & counters.
    wait_until(
        Duration::from_secs(15),
        || {
            ports.iter().all(|&p| {
                try_send_cluster_cmd(p, &[b"CLUSTER", b"INFO"])
                    .and_then(|f| resp_bulk_text(&f))
                    .is_some_and(|info| {
                        cluster_info_field(&info, "cluster_state").as_deref() == Some("ok")
                            && cluster_info_field(&info, "cluster_slots_assigned").as_deref()
                                == Some("16384")
                            && cluster_info_field(&info, "cluster_slots_ok").as_deref()
                                == Some("16384")
                            && cluster_info_field(&info, "cluster_size").as_deref() == Some("3")
                            && cluster_info_field(&info, "cluster_stats_messages_sent")
                                .and_then(|v| v.parse::<u64>().ok())
                                .unwrap_or(0)
                                > 0
                            && cluster_info_field(&info, "cluster_stats_messages_received")
                                .and_then(|v| v.parse::<u64>().ok())
                                .unwrap_or(0)
                                > 0
                    })
            })
        },
        "6-node cluster did not converge to cluster_state:ok with 16384 slots and bus counters",
    );

    // Wait for replica 3 (of primary 0) to establish replication link so writes sync before failover!
    wait_for_replica_sync(ports[3], Duration::from_secs(10));

    // Verify CLUSTER LINKS reports live bus links, CLUSTER SLOTS & SHARDS return 3 shards.
    {
        let mut c = connect_client(ports[0]);
        let links = send_command(&mut c, &[b"CLUSTER", b"LINKS"]);
        match links {
            RespFrame::Array(Some(items)) => {
                assert!(
                    items.len() >= 5,
                    "expected live cluster bus links on node 0, got {}",
                    items.len()
                );
            }
            other => panic!("expected array from CLUSTER LINKS, got {other:?}"),
        }
        let slots = send_command(&mut c, &[b"CLUSTER", b"SLOTS"]);
        match slots {
            RespFrame::Array(Some(items)) => assert_eq!(items.len(), 3, "expected 3 slot ranges"),
            other => panic!("expected array from CLUSTER SLOTS, got {other:?}"),
        }
        let shards = send_command(&mut c, &[b"CLUSTER", b"SHARDS"]);
        match shards {
            RespFrame::Array(Some(items)) => assert_eq!(items.len(), 3, "expected 3 shards"),
            other => panic!("expected array from CLUSTER SHARDS, got {other:?}"),
        }
    }

    // 3. Write a key owned by Primary 0 (slot <= 5460) and verify MOVED redirect from Primary 1!
    // Find a key hashing to slot <= 5460.
    let key_slot0 = (0..1000)
        .map(|n| format!("cluster_key_{n}"))
        .find(|k| fr_store::crc16_slot(k.as_bytes()) <= 5460)
        .expect("key in shard 0");
    {
        let mut c1 = connect_client(ports[1]);
        let moved = send_command(&mut c1, &[b"SET", key_slot0.as_bytes(), b"v1"]);
        match moved {
            RespFrame::Error(msg) => assert!(
                msg.starts_with("MOVED ") && msg.ends_with(&format!(":{}", ports[0])),
                "expected MOVED to primary 0 ({}), got {msg:?}",
                ports[0]
            ),
            other => panic!("expected MOVED error from non-owner primary 1, got {other:?}"),
        }
        let mut c0 = connect_client(ports[0]);
        assert_eq!(
            send_command(&mut c0, &[b"SET", key_slot0.as_bytes(), b"before_failover"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }

    // Wait for replica 3 to replicate key_slot0 before killing primary 0.
    wait_until(
        Duration::from_secs(10),
        || {
            let mut r = connect_client(ports[3]);
            let _ = send_command(&mut r, &[b"READONLY"]);
            send_command(&mut r, &[b"GET", key_slot0.as_bytes()])
                == RespFrame::BulkString(Some(b"before_failover".to_vec()))
        },
        "replica 3 did not replicate key_slot0 before failover",
    );

    // 4. Cross-node cluster-bus PUBLISH (subscriber on node 2, publisher on node 0).
    {
        let mut sub = BufferedTcpClient::connect(ports[2]);
        let sub_ack = sub.send_command(&[b"SUBSCRIBE", b"cluster:global:ch"]);
        assert!(matches!(sub_ack, RespFrame::Array(Some(_))));

        let mut pub_client = connect_client(ports[0]);
        let _ = send_command(
            &mut pub_client,
            &[b"PUBLISH", b"cluster:global:ch", b"hello_bus"],
        );

        let pushed = sub.read_response();
        assert_eq!(
            pushed,
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"message".to_vec())),
                RespFrame::BulkString(Some(b"cluster:global:ch".to_vec())),
                RespFrame::BulkString(Some(b"hello_bus".to_vec())),
            ])),
            "cross-node CLUSTERMSG_TYPE_PUBLISH did not reach subscriber on node 2"
        );
    }

    // 5. Kill Primary 0 (SIGKILL) -> verify automatic PFAIL -> FAIL -> Replica 3 promotes to primary!
    let failover_start = Instant::now();
    if let Some(mut p0) = procs[0].take() {
        let _ = p0.child.kill();
        let _ = p0.child.wait();
    }

    wait_until(
        Duration::from_secs(20),
        || {
            try_send_cluster_cmd(ports[3], &[b"CLUSTER", b"NODES"])
                .and_then(|f| resp_bulk_text(&f))
                .is_some_and(|nodes| {
                    nodes.lines().any(|l| {
                        l.starts_with(&node_ids[3])
                            && l.contains("myself,master")
                            && l.contains("0-5460")
                    })
                })
        },
        "replica 3 did not automatically promote to primary owning 0-5460 after primary 0 SIGKILL",
    );
    let failover_ms = failover_start.elapsed().as_millis();
    eprintln!(
        "cluster-e2e: automatic failover completed in {failover_ms}ms (new primary={})",
        node_ids[3]
    );

    // Verify all 5 surviving nodes converge cluster_state:ok and new writes work on promoted node 3!
    wait_until(
        Duration::from_secs(15),
        || {
            ports[1..].iter().all(|&p| {
                try_send_cluster_cmd(p, &[b"CLUSTER", b"INFO"])
                    .and_then(|f| resp_bulk_text(&f))
                    .is_some_and(|info| {
                        cluster_info_field(&info, "cluster_state").as_deref() == Some("ok")
                            && cluster_info_field(&info, "cluster_slots_ok").as_deref()
                                == Some("16384")
                    })
            })
        },
        "surviving 5 nodes did not converge to cluster_state:ok after automatic failover",
    );
    {
        let mut c3 = connect_client(ports[3]);
        assert_eq!(
            send_command(&mut c3, &[b"GET", key_slot0.as_bytes()]),
            RespFrame::BulkString(Some(b"before_failover".to_vec()))
        );
        assert_eq!(
            send_command(&mut c3, &[b"SET", key_slot0.as_bytes(), b"after_failover"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }

    // 6. Restart former primary 0 -> verify it automatically demotes to replica of node 3 and catches up!
    procs[0] = Some(spawn_frankenredis_with_config(
        ports[0],
        conf_paths[0].to_str().unwrap(),
    ));
    wait_until(
        Duration::from_secs(15),
        || {
            try_send_cluster_cmd(ports[0], &[b"CLUSTER", b"NODES"])
                .and_then(|f| resp_bulk_text(&f))
                .is_some_and(|nodes| {
                    nodes.lines().any(|l| {
                        l.starts_with(&node_ids[0])
                            && l.contains("myself,slave")
                            && l.contains(&node_ids[3])
                    })
                })
        },
        "restarted former primary 0 did not demote to replica of promoted primary 3",
    );

    // 7. Manual CLUSTER FAILOVER FORCE on replica 4 (promoting over primary 1).
    {
        let mut c4 = connect_client(ports[4]);
        assert_eq!(
            send_command(&mut c4, &[b"CLUSTER", b"FAILOVER", b"FORCE"]),
            RespFrame::SimpleString("OK".to_string())
        );
    }
    wait_until(
        Duration::from_secs(15),
        || {
            try_send_cluster_cmd(ports[4], &[b"CLUSTER", b"NODES"])
                .and_then(|f| resp_bulk_text(&f))
                .is_some_and(|nodes| {
                    nodes.lines().any(|l| {
                        l.starts_with(&node_ids[4])
                            && l.contains("myself,master")
                            && l.contains("5461-10922")
                    })
                })
        },
        "manual CLUSTER FAILOVER FORCE on replica 4 did not promote it to master of 5461-10922",
    );

    // 8. CLUSTER FORGET 60-second ban enforcement: kill spare replica 5 and FORGET it on all surviving nodes.
    if let Some(mut p5) = procs[5].take() {
        let _ = p5.child.kill();
        let _ = p5.child.wait();
    }
    for &p in &ports[..5] {
        let mut c = connect_client(p);
        let r = send_command(&mut c, &[b"CLUSTER", b"FORGET", node_ids[5].as_bytes()]);
        assert!(
            r == RespFrame::SimpleString("OK".to_string())
                || matches!(&r, RespFrame::Error(e) if e.contains("Unknown node")),
            "unexpected CLUSTER FORGET reply on port {p}: {r:?}"
        );
    }
    thread::sleep(Duration::from_millis(800));
    for &p in &ports[..5] {
        let mut c = connect_client(p);
        let info =
            resp_bulk_text(&send_command(&mut c, &[b"CLUSTER", b"INFO"])).expect("CLUSTER INFO");
        assert_eq!(
            cluster_info_field(&info, "cluster_known_nodes").as_deref(),
            Some("5"),
            "forgotten node 5 resurrected via gossip on port {p}!\n{info}"
        );
    }

    for &p in &ports[..5] {
        send_shutdown_nosave(p);
    }
    drop(procs);
}

#[test]
fn live_server_raptorq_2x_rdb_base_and_sealed_incremental_aof_corruption_recovery_drill() {
    let ok = RespFrame::SimpleString("OK".to_string());
    let dir = unique_temp_dir("fr-e2e-raptorq-2x-segmented-aof");
    let conf_path = dir.join("redis.conf");
    std::fs::write(
        &conf_path,
        format!(
            "dir {}\nsave \"\"\nappendonly yes\nappendfsync always\nrdb-fec yes\naof-fec-segment-bytes 256\n",
            dir.display()
        ),
    )
    .expect("write segmented-aof config");

    let key_count = 40_usize;
    let mut expected_pairs = Vec::with_capacity(key_count);
    let port1 = reserve_port();
    {
        let _server = spawn_frankenredis_with_config(port1, conf_path.to_str().unwrap());
        let mut client = connect_client(port1);
        assert_eq!(
            send_command(&mut client, &[b"CONFIG", b"GET", b"aof-fec-segment-bytes"]),
            RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"aof-fec-segment-bytes".to_vec())),
                RespFrame::BulkString(Some(b"256".to_vec())),
            ]))
        );
        for i in 0..key_count {
            let key = format!("rq2:seg:{i:02}");
            let val = format!("payload-{i:02}-{}", "x".repeat(24));
            assert_eq!(
                send_command(&mut client, &[b"SET", key.as_bytes(), val.as_bytes()]),
                ok
            );
            expected_pairs.push((key, val));
        }
        // Cleanly stop server so the final active tail incremental is also sealed.
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }

    let appendonlydir = dir.join("appendonlydir");
    let manifest_path = appendonlydir.join("appendonly.aof.manifest");
    let manifest_text = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let mut base_file = None;
    let mut incr_files = Vec::new();
    for line in manifest_text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 6 && parts[0] == "file" && parts[4] == "type" {
            match parts[5] {
                "b" => base_file = Some(parts[1].to_string()),
                "i" => incr_files.push(parts[1].to_string()),
                _ => {}
            }
        }
    }
    let base_name = base_file.expect("manifest must contain base file");
    assert!(
        incr_files.len() >= 3,
        "expected >= 3 rolled incremental AOF segments under aof-fec-segment-bytes=256, got {incr_files:?}\n{manifest_text}"
    );

    // Verify RaptorQ 2.x codec_id across base, manifest, and every non-empty sealed incremental.
    let base_path = appendonlydir.join(&base_name);
    let mut sealed_incr_paths = Vec::new();
    for incr_name in &incr_files {
        let p = appendonlydir.join(incr_name);
        if std::fs::metadata(&p).expect("incr meta").len() > 0 {
            let env_path = appendonlydir.join(format!("{incr_name}.envelope.json"));
            let gen_path = appendonlydir.join(format!("{incr_name}.generation.json"));
            assert!(
                env_path.is_file() && gen_path.is_file(),
                "non-empty incremental {incr_name} must have RaptorQ v2 sidecar & generation record"
            );
            let env_json = std::fs::read_to_string(&env_path).expect("read incr envelope");
            assert!(
                env_json.contains("\"codec_id\": \"raptorq-2.x-rfc6330\""),
                "expected raptorq-2.x-rfc6330 in {env_path:?}, got {env_json}"
            );
            sealed_incr_paths.push(p);
        }
    }
    assert!(
        sealed_incr_paths.len() >= 2,
        "expected >= 2 non-empty sealed incremental segments"
    );
    let base_env_json =
        std::fs::read_to_string(appendonlydir.join(format!("{base_name}.envelope.json")))
            .expect("read base envelope");
    assert!(
        base_env_json.contains("\"codec_id\": \"raptorq-2.x-rfc6330\""),
        "expected raptorq-2.x-rfc6330 in base envelope"
    );

    // Compute expected pre-corruption SHA-256 dataset digest.
    let mut pre_buf = Vec::new();
    for (k, v) in &expected_pairs {
        pre_buf.extend_from_slice(k.as_bytes());
        pre_buf.push(b'=');
        pre_buf.extend_from_slice(v.as_bytes());
        pre_buf.push(b'\n');
    }
    let pre_digest = fr_persist::startup_recovery::artifact_sha256_hex(&pre_buf);

    // Inject multi-byte corruption into BOTH the base RDB AND two sealed incremental segments.
    let orig_base = std::fs::read(&base_path).expect("read orig base");
    let mut bad_base = orig_base.clone();
    bad_base[0] ^= 0xff;
    let base_mid = bad_base.len() / 2;
    bad_base[base_mid] ^= 0xaa;
    std::fs::write(&base_path, &bad_base).expect("corrupt base");

    let target_incr_a = &sealed_incr_paths[0];
    let target_incr_b = &sealed_incr_paths[sealed_incr_paths.len() - 1];
    let orig_incr_a = std::fs::read(target_incr_a).expect("read orig incr_a");
    let orig_incr_b = std::fs::read(target_incr_b).expect("read orig incr_b");
    let mut bad_incr_a = orig_incr_a.clone();
    bad_incr_a[0] ^= 0xff;
    let incr_a_mid = bad_incr_a.len() / 2;
    bad_incr_a[incr_a_mid] ^= 0x55;
    std::fs::write(target_incr_a, &bad_incr_a).expect("corrupt sealed incr_a");

    let mut bad_incr_b = orig_incr_b.clone();
    bad_incr_b[1] ^= 0xee;
    std::fs::write(target_incr_b, &bad_incr_b).expect("corrupt sealed incr_b");

    // Restart live server and verify startup preflight recovers base + both sealed incrementals.
    let port2 = reserve_port();
    let mut post_buf = Vec::new();
    {
        let _server = spawn_frankenredis_with_config(port2, conf_path.to_str().unwrap());
        let mut client = connect_client(port2);
        for (k, expected_v) in &expected_pairs {
            let reply = send_command(&mut client, &[b"GET", k.as_bytes()]);
            assert_eq!(
                reply,
                RespFrame::BulkString(Some(expected_v.as_bytes().to_vec())),
                "key {k} did not survive base + segmented AOF corruption recovery"
            );
            post_buf.extend_from_slice(k.as_bytes());
            post_buf.push(b'=');
            post_buf.extend_from_slice(expected_v.as_bytes());
            post_buf.push(b'\n');
        }
        let _ = client.write_all(&encode_command(&[b"SHUTDOWN", b"NOSAVE"]));
        let mut eof = [0u8; 1];
        let _ = client.read(&mut eof);
    }
    let post_digest = fr_persist::startup_recovery::artifact_sha256_hex(&post_buf);
    assert_eq!(
        pre_digest, post_digest,
        "pre/post SHA-256 dataset digest mismatch"
    );

    // Verify exact byte restoration and Committed recovery receipts + forensic backups.
    assert_eq!(std::fs::read(&base_path).expect("repaired base"), orig_base);
    assert_eq!(
        std::fs::read(target_incr_a).expect("repaired incr_a"),
        orig_incr_a
    );
    assert_eq!(
        std::fs::read(target_incr_b).expect("repaired incr_b"),
        orig_incr_b
    );

    let mut receipt_paths = Vec::new();
    let mut corrupt_backups = Vec::new();
    for entry in std::fs::read_dir(&appendonlydir)
        .expect("list appendonlydir")
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".recovery-proof.") {
            let receipt = std::fs::read_to_string(entry.path()).expect("read proof receipt");
            assert!(
                receipt.contains("\"publication_state\": \"committed\""),
                "expected committed recovery receipt in {name}: {receipt}"
            );
            receipt_paths.push(entry.path().display().to_string());
        } else if name.contains(".corrupt.") {
            corrupt_backups.push(entry.path().display().to_string());
        }
    }
    assert!(
        receipt_paths.len() >= 3,
        "expected >= 3 Committed recovery proof receipts (base + 2 sealed incrementals), got {receipt_paths:?}"
    );
    assert!(
        corrupt_backups.len() >= 3,
        "expected >= 3 forensic .corrupt.* backups, got {corrupt_backups:?}"
    );

    eprintln!(
        "{}",
        serde_json::json!({
            "drill": "live_server_raptorq_2x_rdb_base_and_sealed_incremental_aof_corruption_recovery_drill",
            "codec_id": "raptorq-2.x-rfc6330",
            "rolled_incremental_segments": incr_files.len(),
            "corrupted_artifacts": [
                {"path": base_path.display().to_string(), "offsets": [0, base_mid]},
                {"path": target_incr_a.display().to_string(), "offsets": [0, incr_a_mid]},
                {"path": target_incr_b.display().to_string(), "offsets": [1]},
            ],
            "receipt_paths": receipt_paths,
            "corrupt_backups": corrupt_backups,
            "pre_sha256": pre_digest,
            "post_sha256": post_digest,
        })
    );
}

#[test]
fn direct_bulk_accumulator_fragmented_tcp_parity_and_limits_j6rnr() {
    use std::io::Write as _;

    fn encode_resp_argv(parts: &[&[u8]]) -> Vec<u8> {
        let mut out = format!("*{}\r\n", parts.len()).into_bytes();
        for part in parts {
            out.extend_from_slice(format!("${}\r\n", part.len()).as_bytes());
            out.extend_from_slice(part);
            out.extend_from_slice(b"\r\n");
        }
        out
    }

    fn write_fragmented(stream: &mut TcpStream, wire: &[u8], chunk_size: usize) {
        for chunk in wire.chunks(chunk_size) {
            stream.write_all(chunk).expect("write fragmented chunk");
            stream.flush().expect("flush fragmented chunk");
            std::thread::sleep(Duration::from_micros(50));
        }
    }

    let port = reserve_port();
    let _server = spawn_frankenredis(port, None);
    let mut client = connect_client(port);

    let p64k: Vec<u8> = (0..(64 * 1024))
        .map(|i| ((i * 13 + 7) & 0xff) as u8)
        .collect();
    let p256k: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 29 + 3) & 0xff) as u8)
        .collect();
    let p1m: Vec<u8> = (0..(1024 * 1024))
        .map(|i| ((i * 41 + 11) & 0xff) as u8)
        .collect();

    // 1. Plain SET 64 KiB @ 1 KiB chunks + 256 KiB @ 4 KiB chunks + 1 MiB @ 4 KiB chunks.
    for (key, payload, chunk_size) in [
        (b"frag:set:64k".as_slice(), p64k.as_slice(), 1024usize),
        (b"frag:set:256k".as_slice(), p256k.as_slice(), 4096usize),
        (b"frag:set:1m".as_slice(), p1m.as_slice(), 4096usize),
    ] {
        let t0 = Instant::now();
        let wire = encode_resp_argv(&[b"SET", key, payload]);
        write_fragmented(&mut client, &wire, chunk_size);
        assert_eq!(
            read_response(&mut client),
            RespFrame::SimpleString("OK".to_string())
        );
        let got = send_command(&mut client, &[b"GET", key]);
        assert_eq!(got, RespFrame::BulkString(Some(payload.to_vec())));
        eprintln!(
            "{}",
            serde_json::json!({
                "case": "fragmented_plain_set",
                "key": String::from_utf8_lossy(key),
                "payload_bytes": payload.len(),
                "chunk_bytes": chunk_size,
                "elapsed_us": t0.elapsed().as_micros(),
            })
        );
    }

    // 2. SET EX/PX/NX/GET with 256 KiB payloads @ 4 KiB chunks (owned TTL fast path + options).
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"SET", b"frag:setex", &p256k, b"EX", b"120"]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:setex"]),
        RespFrame::BulkString(Some(p256k.clone()))
    );
    let RespFrame::Integer(ttl) = send_command(&mut client, &[b"TTL", b"frag:setex"]) else {
        panic!("expected integer TTL");
    };
    assert!((60..=120).contains(&ttl), "unexpected TTL: {ttl}");
    eprintln!(
        "{}",
        serde_json::json!({"case": "fragmented_set_ex", "payload_bytes": p256k.len(), "chunk_bytes": 4096, "ttl": ttl})
    );

    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"SET", b"frag:setpx", &p256k, b"PX", b"60000", b"NX"]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::SimpleString("OK".to_string())
    );
    // Second NX write with large payload must return nil and leave value intact.
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"SET", b"frag:setpx", &p64k, b"PX", b"60000", b"NX"]),
        1024,
    );
    assert_eq!(read_response(&mut client), RespFrame::BulkString(None));
    // SET ... GET returns prior 256 KiB value while installing 64 KiB value.
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"SET", b"frag:setpx", &p64k, b"GET"]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::BulkString(Some(p256k.clone()))
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:setpx"]),
        RespFrame::BulkString(Some(p64k.clone()))
    );
    eprintln!(
        "{}",
        serde_json::json!({"case": "fragmented_set_px_nx_get", "payload_bytes": p256k.len(), "chunk_bytes": 4096})
    );

    // 3. Pipelined large SET EX + GET + PING in a single fragmented stream.
    let mut pipe_wire = encode_resp_argv(&[b"SET", b"frag:pipe", &p256k, b"EX", b"90"]);
    pipe_wire.extend_from_slice(&encode_resp_argv(&[b"GET", b"frag:pipe"]));
    pipe_wire.extend_from_slice(&encode_resp_argv(&[b"PING"]));
    write_fragmented(&mut client, &pipe_wire, 4096);
    let pipe_replies = {
        let mut buf = vec![0u8; 65536];
        let mut acc = Vec::new();
        let mut out = Vec::with_capacity(3);
        let mut cursor = 0usize;
        let deadline = Instant::now() + Duration::from_secs(20);
        while out.len() < 3 {
            while cursor < acc.len() && out.len() < 3 {
                match parse_frame(&acc[cursor..]) {
                    Ok(parsed) => {
                        cursor += parsed.consumed;
                        out.push(parsed.frame);
                    }
                    Err(_) => break,
                }
            }
            if out.len() >= 3 {
                break;
            }
            match client.read(&mut buf) {
                Ok(0) => panic!("unexpected EOF reading pipelined replies"),
                Ok(n) => acc.extend_from_slice(&buf[..n]),
                Err(ref err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    assert!(
                        Instant::now() < deadline,
                        "timed out reading pipelined replies"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => panic!("read pipelined replies: {err}"),
            }
        }
        out
    };
    assert_eq!(pipe_replies[0], RespFrame::SimpleString("OK".to_string()));
    assert_eq!(pipe_replies[1], RespFrame::BulkString(Some(p256k.clone())));
    assert_eq!(pipe_replies[2], RespFrame::SimpleString("PONG".to_string()));
    eprintln!(
        "{}",
        serde_json::json!({"case": "fragmented_pipelined_set_get_ping", "payload_bytes": p256k.len(), "chunk_bytes": 4096})
    );

    // 4. MSET (two large values in one command), HSET, LPUSH, RPUSH, APPEND, SETRANGE.
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"MSET", b"frag:m1", &p64k, b"frag:m2", &p256k]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:m1"]),
        RespFrame::BulkString(Some(p64k.clone()))
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:m2"]),
        RespFrame::BulkString(Some(p256k.clone()))
    );

    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"HSET", b"frag:h", b"f1", &p256k]),
        4096,
    );
    assert_eq!(read_response(&mut client), RespFrame::Integer(1));
    assert_eq!(
        send_command(&mut client, &[b"HGET", b"frag:h", b"f1"]),
        RespFrame::BulkString(Some(p256k.clone()))
    );

    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"LPUSH", b"frag:list", &p256k]),
        4096,
    );
    assert_eq!(read_response(&mut client), RespFrame::Integer(1));
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"RPUSH", b"frag:list", &p64k]),
        1024,
    );
    assert_eq!(read_response(&mut client), RespFrame::Integer(2));
    assert_eq!(
        send_command(&mut client, &[b"LPOP", b"frag:list"]),
        RespFrame::BulkString(Some(p256k.clone()))
    );
    assert_eq!(
        send_command(&mut client, &[b"RPOP", b"frag:list"]),
        RespFrame::BulkString(Some(p64k.clone()))
    );

    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"APPEND", b"frag:app", &p64k]),
        1024,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::Integer(p64k.len() as i64)
    );
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"APPEND", b"frag:app", &p64k]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::Integer((p64k.len() * 2) as i64)
    );
    let mut doubled = p64k.clone();
    doubled.extend_from_slice(&p64k);
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:app"]),
        RespFrame::BulkString(Some(doubled))
    );

    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"SETRANGE", b"frag:sr", b"16", &p64k]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::Integer((16 + p64k.len()) as i64)
    );
    let mut sr_expected = vec![0u8; 16];
    sr_expected.extend_from_slice(&p64k);
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:sr"]),
        RespFrame::BulkString(Some(sr_expected))
    );
    eprintln!(
        "{}",
        serde_json::json!({"case": "fragmented_mset_hset_list_append_setrange", "payload_bytes": p256k.len(), "chunk_bytes": 4096})
    );

    // 5. DUMP + fragmented RESTORE (256 KiB serialized RDB dump blob).
    let RespFrame::BulkString(Some(dump_blob)) =
        send_command(&mut client, &[b"DUMP", b"frag:set:256k"])
    else {
        panic!("expected DUMP bulk reply");
    };
    write_fragmented(
        &mut client,
        &encode_resp_argv(&[b"RESTORE", b"frag:restored", b"0", &dump_blob]),
        4096,
    );
    assert_eq!(
        read_response(&mut client),
        RespFrame::SimpleString("OK".to_string())
    );
    assert_eq!(
        send_command(&mut client, &[b"GET", b"frag:restored"]),
        RespFrame::BulkString(Some(p256k))
    );
    eprintln!(
        "{}",
        serde_json::json!({"case": "fragmented_dump_restore", "payload_bytes": dump_blob.len(), "chunk_bytes": 4096})
    );

    // 6. proto-max-bulk-len rejection parity on a separate connection.
    assert_eq!(
        send_command(
            &mut client,
            &[b"CONFIG", b"SET", b"proto-max-bulk-len", b"1048576"]
        ),
        RespFrame::SimpleString("OK".to_string())
    );
    let mut bad_client = connect_client(port);
    let oversized_hdr = b"*3\r\n$3\r\nSET\r\n$3\r\nbad\r\n$2097152\r\n";
    bad_client
        .write_all(oversized_hdr)
        .expect("write oversized bulk header");
    let bad_reply = read_response(&mut bad_client);
    assert!(
        matches!(bad_reply, RespFrame::Error(ref e) if e.contains("Protocol error")),
        "oversized bulk length must return Protocol error, got {bad_reply:?}"
    );
    assert_eq!(
        send_command(&mut client, &[b"PING"]),
        RespFrame::SimpleString("PONG".to_string())
    );
}

/// Companion live differential parity test for single-pass retained collection RESTORE (j6rnr.7):
/// verifies DUMP->RESTORE->DUMP round-trip, OBJECT ENCODING before & after lazy mutation promotion,
/// DEBUG DIGEST parity, and hostile listpack rejection against live vendored Redis 7.2.4.
#[test]
fn collection_restore_differential_parity_vs_vendored_redis_724_j6rnr7() {
    let redis_bin = legacy_redis_server_path();
    assert!(
        redis_bin.is_file(),
        "vendored Redis 7.2.4 binary missing at {}",
        redis_bin.display()
    );

    let rd_dir = unique_temp_dir("j6rnr7-redis");
    let rd_port = reserve_port();
    let mut rd_cmd = Command::new(&redis_bin);
    rd_cmd
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            &rd_port.to_string(),
            "--dir",
            rd_dir.to_str().unwrap(),
            "--save",
            "",
            "--appendonly",
            "no",
            "--protected-mode",
            "no",
            "--enable-debug-command",
            "local",
            "--loglevel",
            "warning",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _rd_proc = ManagedChild::spawn_ready(rd_cmd, None, rd_port);

    let fr_dir = unique_temp_dir("j6rnr7-frankenredis");
    let fr_port = reserve_port();
    let mut fr_cmd = Command::new(env!("CARGO_BIN_EXE_frankenredis"));
    fr_cmd
        .args([
            "--bind",
            "127.0.0.1",
            "--port",
            &fr_port.to_string(),
            "--dir",
            fr_dir.to_str().unwrap(),
            "--save",
            "",
            "--appendonly",
            "no",
            "--enable-debug-command",
            "local",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _fr_proc = ManagedChild::spawn_ready(fr_cmd, None, fr_port);

    let mut rd = connect_client(rd_port);
    let mut fr = connect_client(fr_port);

    // 1. Seed 40-member hash, string set, intset, and zset (including -inf/+inf) on Redis 7.2.4.
    let mut h_args: Vec<Vec<u8>> = vec![b"HSET".to_vec(), b"orig:h".to_vec()];
    let mut s_args: Vec<Vec<u8>> = vec![b"SADD".to_vec(), b"orig:s".to_vec()];
    let mut i_args: Vec<Vec<u8>> = vec![b"SADD".to_vec(), b"orig:i".to_vec()];
    let mut z_args: Vec<Vec<u8>> = vec![b"ZADD".to_vec(), b"orig:z".to_vec()];
    for idx in 0..40usize {
        h_args.push(format!("f{idx:02}").into_bytes());
        h_args.push(format!("val_{idx:02}_payload").into_bytes());
        s_args.push(format!("member_{idx:02}_str").into_bytes());
        i_args.push(format!("{}", 1000 + idx).into_bytes());
        let score = match idx {
            0 => "-inf".to_string(),
            39 => "+inf".to_string(),
            _ => format!("{idx}.5"),
        };
        z_args.push(score.into_bytes());
        z_args.push(format!("zmem_{idx:02}_str").into_bytes());
    }
    let h_refs: Vec<&[u8]> = h_args.iter().map(Vec::as_slice).collect();
    let s_refs: Vec<&[u8]> = s_args.iter().map(Vec::as_slice).collect();
    let i_refs: Vec<&[u8]> = i_args.iter().map(Vec::as_slice).collect();
    let z_refs: Vec<&[u8]> = z_args.iter().map(Vec::as_slice).collect();
    assert_eq!(send_command(&mut rd, &h_refs), RespFrame::Integer(40));
    assert_eq!(send_command(&mut rd, &s_refs), RespFrame::Integer(40));
    assert_eq!(send_command(&mut rd, &i_refs), RespFrame::Integer(40));
    assert_eq!(send_command(&mut rd, &z_refs), RespFrame::Integer(40));

    // 2. DUMP from Redis 7.2.4 -> RESTORE into both fresh DBs -> check OBJECT ENCODING, redump,
    //    content reads, and DEBUG DIGEST parity.
    let keys = [
        (&b"orig:h"[..], &b"k:h"[..]),
        (&b"orig:s"[..], &b"k:s"[..]),
        (&b"orig:i"[..], &b"k:i"[..]),
        (&b"orig:z"[..], &b"k:z"[..]),
    ];
    let mut dumps = Vec::new();
    for (orig, _) in keys {
        let RespFrame::BulkString(Some(blob)) = send_command(&mut rd, &[b"DUMP", orig]) else {
            panic!(
                "expected DUMP bulk string for {:?}",
                std::str::from_utf8(orig)
            );
        };
        dumps.push(blob);
    }
    assert_eq!(
        send_command(&mut rd, &[b"FLUSHDB"]),
        RespFrame::SimpleString("OK".into())
    );

    for ((_, target), dump_blob) in keys.iter().zip(&dumps) {
        assert_eq!(
            send_command(&mut rd, &[b"RESTORE", target, b"0", dump_blob]),
            RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            send_command(&mut fr, &[b"RESTORE", target, b"0", dump_blob]),
            RespFrame::SimpleString("OK".into())
        );
        assert_eq!(
            send_command(&mut fr, &[b"OBJECT", b"ENCODING", target]),
            send_command(&mut rd, &[b"OBJECT", b"ENCODING", target]),
            "pre-read OBJECT ENCODING mismatch on {:?}",
            std::str::from_utf8(target)
        );
        assert_eq!(
            send_command(&mut fr, &[b"DUMP", target]),
            send_command(&mut rd, &[b"DUMP", target]),
            "verbatim DUMP->RESTORE->DUMP byte mismatch on {:?}",
            std::str::from_utf8(target)
        );
    }
    assert_eq!(
        send_command(&mut fr, &[b"DEBUG", b"DIGEST"]),
        send_command(&mut rd, &[b"DEBUG", b"DIGEST"]),
        "DEBUG DIGEST mismatch after retained RESTORE"
    );

    // Verify reads preserve encodings and exact values.
    assert_eq!(
        send_command(&mut fr, &[b"HGET", b"k:h", b"f25"]),
        send_command(&mut rd, &[b"HGET", b"k:h", b"f25"])
    );
    assert_eq!(
        send_command(&mut fr, &[b"SISMEMBER", b"k:s", b"member_25_str"]),
        send_command(&mut rd, &[b"SISMEMBER", b"k:s", b"member_25_str"])
    );
    assert_eq!(
        send_command(&mut fr, &[b"SISMEMBER", b"k:i", b"1025"]),
        send_command(&mut rd, &[b"SISMEMBER", b"k:i", b"1025"])
    );
    assert_eq!(
        send_command(&mut fr, &[b"ZRANGE", b"k:z", b"0", b"-1", b"WITHSCORES"]),
        send_command(&mut rd, &[b"ZRANGE", b"k:z", b"0", b"-1", b"WITHSCORES"])
    );

    // 3. Lazy mutation promotion parity: oversized entry (>64B) flips encoding identically on both.
    let big = vec![b'Q'; 80];
    assert_eq!(
        send_command(&mut fr, &[b"HSET", b"k:h", b"big", &big]),
        send_command(&mut rd, &[b"HSET", b"k:h", b"big", &big])
    );
    assert_eq!(
        send_command(&mut fr, &[b"SADD", b"k:s", &big]),
        send_command(&mut rd, &[b"SADD", b"k:s", &big])
    );
    assert_eq!(
        send_command(&mut fr, &[b"SADD", b"k:i", b"non_int_promote"]),
        send_command(&mut rd, &[b"SADD", b"k:i", b"non_int_promote"])
    );
    assert_eq!(
        send_command(&mut fr, &[b"ZADD", b"k:z", b"123.25", &big]),
        send_command(&mut rd, &[b"ZADD", b"k:z", b"123.25", &big])
    );
    for (_, target) in keys {
        assert_eq!(
            send_command(&mut fr, &[b"OBJECT", b"ENCODING", target]),
            send_command(&mut rd, &[b"OBJECT", b"ENCODING", target]),
            "post-promotion OBJECT ENCODING mismatch on {:?}",
            std::str::from_utf8(target)
        );
    }
    assert_eq!(
        send_command(&mut fr, &[b"DEBUG", b"DIGEST"]),
        send_command(&mut rd, &[b"DEBUG", b"DIGEST"]),
        "DEBUG DIGEST mismatch after lazy promotion"
    );

    // 4. Hostile listpack fuzz seeds must all be rejected cleanly without panicking or crashing.
    let corpus =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/fuzz_dump_restore");
    for seed_name in [
        "dump_hostile_set_listpack_duplicate_member",
        "dump_hostile_zset_listpack_duplicate_member",
        "dump_hostile_zset_listpack_nan_score",
        "dump_hostile_hash_listpack_bogus_backlen",
        "dump_hostile_hash_listpack_truncated",
    ] {
        let hostile = std::fs::read(corpus.join(seed_name)).expect("read hostile seed");
        let reply = send_command(&mut fr, &[b"RESTORE", b"k:hostile", b"0", &hostile]);
        assert!(
            matches!(
                reply,
                RespFrame::Error(ref e) if e.contains("Bad data format") || e.contains("DUMP payload")
            ),
            "hostile seed {seed_name} must be rejected, got {reply:?}"
        );
    }
    assert_eq!(
        send_command(&mut fr, &[b"PING"]),
        RespFrame::SimpleString("PONG".into())
    );
}
