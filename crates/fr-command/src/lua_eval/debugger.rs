//! Redis Lua debugger. Only the server owns the armed mode. The transport is
//! lent to a single dispatch and consumed by the ordinary EVAL handler after
//! ACL, arity, transaction, routing and memory admission.

use super::{Env, LuaAbortReason, LuaGlobals, LuaState, LuaValue};
use fr_protocol::{ParserConfig, RespFrame, RespParseError, parse_frame_with_config};
use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 1 << 20;
const MAX_LOG_LINES: usize = 1024;
const MAX_SOURCE_LINES: usize = 65_536;
const SESSION_LIMIT: Duration = Duration::from_secs(60);

pub enum Request {
    PendingReplies,
    Digest,
    Transaction,
    Eval {
        isolated: bool,
        stream: Option<TcpStream>,
    },
}

thread_local! {
    static REQUEST: RefCell<Option<Request>> = const { RefCell::new(None) };
}

/// Keep the socket out of Store snapshots and script caches. A rejected
/// command cannot leave it installed for the next client, even during unwind.
pub fn dispatch(request: Request, invoke: impl FnOnce() -> RespFrame) -> (RespFrame, bool) {
    struct Restore(Option<Request>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST.set(self.0.take());
        }
    }
    let _restore = Restore(REQUEST.replace(Some(request)));
    let response = invoke();
    let consumed = REQUEST.with_borrow(Option::is_none);
    (response, consumed)
}

pub(crate) fn pending_replies() -> bool {
    REQUEST.with_borrow(|r| matches!(r, Some(Request::PendingReplies)))
}

pub(crate) fn reject_digest() -> bool {
    REQUEST.with_borrow(|r| matches!(r, Some(Request::Digest | Request::Transaction)))
}

pub(crate) struct Session {
    stream: TcpStream,
    deadline: Instant,
    source: Vec<String>,
    current: u32,
    breakpoints: Vec<u32>,
    step: bool,
    pub(super) break_next: bool,
    input: Vec<u8>,
    logs: Vec<String>,
    logged_bytes: usize,
    detached: bool,
}

pub(crate) fn begin(source: &[u8]) -> Result<Option<(Box<Session>, bool)>, &'static str> {
    if REQUEST.with_borrow(|r| matches!(r, Some(Request::Transaction))) {
        return Err("ERR Script debugging is unavailable inside MULTI");
    }
    let Some(Request::Eval { isolated, stream }) = REQUEST.take() else {
        return Ok(None);
    };
    let stream = stream.ok_or("ERR No exclusive socket available for script debugging")?;
    stream
        .set_nonblocking(true)
        .map_err(|_| "ERR Cannot prepare debugger connection")?;
    let mut session = Box::new(Session {
        stream,
        deadline: Instant::now() + SESSION_LIMIT,
        source: Vec::new(),
        current: 0,
        breakpoints: Vec::new(),
        step: true,
        break_next: false,
        input: Vec::new(),
        logs: Vec::new(),
        logged_bytes: 0,
        detached: false,
    });
    if source.len() > MAX_BYTES
        || source.iter().filter(|&&b| b == b'\n').count() >= MAX_SOURCE_LINES
    {
        return Err("ERR Script exceeds interactive debugger source limit");
    }
    session.source = String::from_utf8_lossy(source)
        .trim_end_matches(['\r', '\n'])
        .split('\n')
        .map(str::to_owned)
        .collect();
    Ok(Some((session, isolated)))
}

/// The JSON library's settings live on the executor thread. Restore them
/// when an isolated run finishes, including on an error or abort.
pub(crate) struct JsonScope(super::CjsonConfig);

impl JsonScope {
    pub(crate) fn enter() -> Self {
        Self(super::cjson_config())
    }
}

impl Drop for JsonScope {
    fn drop(&mut self) {
        super::CJSON_CONFIG.set(self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).into_owned()
}

fn value(v: &LuaValue) -> String {
    match v {
        LuaValue::Str(bytes) => format!("{:?}", text(bytes)),
        LuaValue::Nil | LuaValue::Bool(_) | LuaValue::Number(_) => text(&v.to_display_string()),
        LuaValue::Table(t) => {
            // Never recurse into cycles or run user metamethods while paused.
            let Ok(t) = t.inner.try_borrow() else {
                return "<table>".into();
            };
            if !t.string_hash.is_empty() || !t.other_hash.is_empty() || t.array.len() > 32 {
                return "<table>".into();
            }
            let fields: Vec<_> = t
                .array
                .iter()
                .map(|item| match item {
                    LuaValue::Table(_) => "<table>".into(),
                    _ => value(item),
                })
                .collect();
            format!("{{{}}}", fields.join("; "))
        }
        LuaValue::Function(_) | LuaValue::RustFunction(_) => "<function>".into(),
        _ => "<userdata>".into(),
    }
}

type ParsedDebugCommand = (Vec<Vec<u8>>, usize);

fn parse(input: &[u8]) -> Result<Option<ParsedDebugCommand>, &'static str> {
    let config = ParserConfig {
        max_bulk_len: MAX_BYTES,
        max_array_len: 128,
        max_recursion_depth: 2,
        ..ParserConfig::default()
    };
    let parsed = match parse_frame_with_config(input, &config) {
        Ok(frame) => frame,
        Err(RespParseError::Incomplete) => return Ok(None),
        Err(_) => return Err("protocol error"),
    };
    let RespFrame::Array(Some(items)) = parsed.frame else {
        return Err("protocol error");
    };
    if items.is_empty() {
        return Err("protocol error");
    }
    let mut args = Vec::with_capacity(items.len());
    for item in items {
        let RespFrame::BulkString(Some(bytes)) = item else {
            return Err("protocol error");
        };
        args.push(bytes);
    }
    Ok(Some((args, parsed.consumed)))
}

impl Session {
    pub(super) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    fn log(&mut self, line: String) {
        if self.logs.len() >= MAX_LOG_LINES || self.logged_bytes + line.len() > MAX_BYTES {
            return;
        }
        self.logged_bytes += line.len();
        self.logs.push(line.replace(['\r', '\n'], " "));
    }

    fn flush(&mut self) -> bool {
        let mut bytes = format!("*{}\r\n", self.logs.len()).into_bytes();
        for line in self.logs.drain(..) {
            bytes.push(b'+');
            bytes.extend_from_slice(line.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        }
        self.logged_bytes = 0;
        // A timeout still terminates the protocol with an end marker.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut pos = 0;
        while pos < bytes.len() && Instant::now() < deadline {
            match self.stream.write(&bytes[pos..]) {
                Ok(0) => break,
                Ok(n) => pos += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        self.detached = pos != bytes.len();
        !self.detached
    }

    fn source_line(&mut self, line: u32) {
        if let Some(src) = self.source.get(line.saturating_sub(1) as usize) {
            let arrow = if self.current == line { "->" } else { "  " };
            let bp = if self.breakpoints.contains(&line) {
                '#'
            } else {
                ' '
            };
            let src = &src[..src.floor_char_boundary(4096)];
            self.log(format!("{arrow}{bp}{line:<3} {src}"));
        }
    }

    fn list(&mut self, line: u32, context: u32) {
        let end = line.saturating_add(context).min(self.source.len() as u32);
        for n in line.saturating_sub(context).max(1)..=end {
            if self.logs.len() == MAX_LOG_LINES {
                break;
            }
            self.source_line(n);
        }
    }

    fn breaks(&mut self, args: &[Vec<u8>]) {
        if args.is_empty() {
            if self.breakpoints.is_empty() {
                self.log("No breakpoints set. Use 'b <line>' to add one.".into());
            } else {
                self.log(format!("{} breakpoints set:", self.breakpoints.len()));
                for n in self.breakpoints.clone() {
                    self.source_line(n);
                }
            }
        }
        for arg in args {
            let n = std::str::from_utf8(arg)
                .ok()
                .and_then(|s| s.parse::<i64>().ok());
            match n.filter(|n| n.to_string().as_bytes() == arg.as_slice()) {
                None => self.log(format!("Invalid argument:'{}'", text(arg))),
                Some(0) => {
                    self.breakpoints.clear();
                    self.log("All breakpoints removed.".into());
                }
                Some(n) if n < 0 => {
                    let old = self.breakpoints.len();
                    self.breakpoints
                        .retain(|&b| u64::from(b) != n.unsigned_abs());
                    self.log(if old == self.breakpoints.len() {
                        "No breakpoint in the specified line.".into()
                    } else {
                        "Breakpoint removed.".into()
                    });
                }
                Some(_) if self.breakpoints.len() == 64 => {
                    self.log("Too many breakpoints set.".into())
                }
                Some(n)
                    if n as u64 > self.source.len() as u64
                        || self.breakpoints.contains(&(n as u32)) =>
                {
                    self.log("Wrong line number.".into());
                }
                Some(n) => {
                    self.breakpoints.push(n as u32);
                    self.list(n as u32, 1);
                }
            }
        }
    }

    fn print(&mut self, args: &[Vec<u8>], env: &Env, globals: &LuaGlobals) {
        if let [name] = args {
            let name = std::str::from_utf8(name).unwrap_or_default();
            let local = env.get_local_cell(name).and_then(|v| v.try_borrow().ok());
            let global = match name {
                "KEYS" | "ARGV" => globals.get(name),
                _ => None,
            };
            self.log(match local.as_deref().or(global) {
                Some(v) => format!("<value> {}", value(v)),
                None => "No such variable.".into(),
            });
        } else {
            for scope in &env.scopes[env.local_floor..] {
                for local in &scope.locals {
                    if let Ok(v) = local.cell.try_borrow() {
                        self.log(format!("<value> {} = {}", local.name, value(&v)));
                    }
                }
            }
            if self.logs.is_empty() {
                self.log("No local variables in the current context.".into());
            }
        }
    }

    pub(super) fn log_values(&mut self, line: u32, args: &[LuaValue]) {
        let values = args
            .iter()
            .take(32)
            .map(value)
            .collect::<Vec<_>>()
            .join(", ");
        self.log(format!("<debug> line {line}: {values}"));
    }

    pub(super) fn log_call(&mut self, argv: &[Vec<u8>], result: &Result<RespFrame, String>) {
        if !self.step || self.detached {
            return;
        }
        let args = argv.iter().take(32).map(|a| text(a)).collect::<Vec<_>>();
        self.log(format!("<redis> {}", args.join(" ")));
        let reply = match result {
            Ok(RespFrame::SimpleString(s)) => format!("\"+{}\"", text(s.as_bytes())),
            Ok(RespFrame::Integer(n)) => n.to_string(),
            Ok(RespFrame::BulkString(Some(s))) => format!("{:?}", text(s)),
            Ok(RespFrame::BulkString(None) | RespFrame::Array(None)) => "NULL".into(),
            Ok(RespFrame::Error(e)) | Err(e) => format!("\"-{}\"", text(e.as_bytes())),
            _ => "<aggregate>".into(),
        };
        self.log(format!("<reply> {reply}"));
    }

    fn wait(&mut self, vm: &mut LuaState<'_>, env: &Env) -> Result<(), &'static str> {
        let mut buf = [0; 4096];
        loop {
            if self.expired() {
                return Err("timeout during Lua debugging");
            }
            if vm.script_must_stop() {
                return Err("script stopped");
            }
            let Some((argv, used)) = parse(&self.input)? else {
                match self.stream.read(&mut buf) {
                    Ok(0) => self.detached = true,
                    Ok(n) => {
                        if self.input.len() + n > MAX_BYTES {
                            return Err("max client buffer reached");
                        }
                        self.input.extend_from_slice(&buf[..n]);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => self.detached = true,
                }
                if self.detached {
                    return Ok(());
                }
                continue;
            };
            self.input.drain(..used);
            let (name, args) = argv.split_first().ok_or("protocol error")?;
            if name.len() > 128 {
                return Err("protocol error");
            }
            match name.to_ascii_lowercase().as_slice() {
                b"s" | b"step" | b"n" | b"next" => {
                    self.step = true;
                    return Ok(());
                }
                b"c" | b"continue" => return Ok(()),
                b"a" | b"abort" => return Err("script aborted for user request"),
                b"p" | b"print" => self.print(args, env, &vm.globals),
                b"w" | b"whole" => self.list(1, MAX_SOURCE_LINES as u32),
                b"l" | b"list" => {
                    let number = |i: usize| {
                        args.get(i)
                            .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u32>().ok())
                    };
                    self.list(
                        number(0).filter(|n| *n != 0).unwrap_or(self.current),
                        number(1).unwrap_or(5),
                    );
                }
                b"b" | b"break" => self.breaks(args),
                b"t" | b"trace" if vm.lua_frame_kinds.len() == 1 => {
                    self.log("In top level:".into());
                    self.source_line(self.current);
                }
                b"t" | b"trace" => self.log("<error> Nested trace unavailable.".into()),
                _ => self.log(
                    "<error> Unknown Redis Lua debugger command or wrong number of arguments."
                        .into(),
                ),
            }
            if !self.flush() {
                return Ok(());
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.detached && !std::thread::panicking() {
            self.logs.push("<endsession>".into());
            self.flush();
        }
    }
}

impl LuaState<'_> {
    #[inline(never)]
    pub(super) fn debug_statement(&mut self, env: &Env) -> Result<(), String> {
        let Some(mut dbg) = self.debugger.take() else {
            return Ok(());
        };
        let line = self.current_line;
        let breakpoint = dbg.breakpoints.contains(&line);
        let mut result = Ok(());
        if !dbg.detached && (dbg.step || breakpoint || dbg.break_next) {
            let reason = if dbg.break_next {
                "redis.breakpoint() called"
            } else if breakpoint {
                "break point"
            } else {
                "step over"
            };
            dbg.step = false;
            dbg.break_next = false;
            dbg.current = line;
            // Leave room for both stop records even if a loop filled the
            // buffer with redis.debug calls before reaching the breakpoint.
            while dbg.logs.len() > MAX_LOG_LINES - 2 || dbg.logged_bytes > MAX_BYTES - 4352 {
                let Some(last) = dbg.logs.pop() else {
                    break;
                };
                dbg.logged_bytes -= last.len();
            }
            dbg.log(format!("* Stopped at {line}, stop reason = {reason}"));
            dbg.source_line(line);
            if !dbg.flush() {
                dbg.detached = true;
            } else if let Err(error) = dbg.wait(self, env) {
                result = if self.is_uncatchable_abort() {
                    Err(self.stop_error.clone())
                } else {
                    Err(self.abort_with_reason(LuaAbortReason::Debugger, error))
                };
            }
        }
        self.debugger = Some(dbg);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{Request, dispatch, parse, pending_replies, reject_digest};
    use fr_protocol::RespFrame;

    #[test]
    fn debugger_accepts_fragmented_bulk_commands_and_preserves_the_next_one() {
        let first = b"*2\r\n$5\r\nbreak\r\n$1\r\n3\r\n";
        for split in 0..first.len() {
            assert_eq!(parse(&first[..split]), Ok(None));
        }
        let mut both = first.to_vec();
        both.extend_from_slice(b"*1\r\n$1\r\nc\r\n");
        let (args, used) = parse(&both).unwrap().unwrap();
        assert_eq!(used, first.len());
        assert_eq!(args, [b"break".to_vec(), b"3".to_vec()]);
        assert_eq!(parse(&both[used..]).unwrap().unwrap().0, [b"c".to_vec()]);
        for bad in [
            b"*0\r\n".as_slice(),
            b"*1\r\n:3\r\n",
            b"*1\r\n$-1\r\n",
            b"*1\r\n$1048577\r\n",
            b"*129\r\n",
            b"+continue\r\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn failed_dispatch_restores_outer_request_and_never_arms_another_client() {
        let (_, consumed) = dispatch(Request::Digest, || {
            assert!(reject_digest());
            let (_, inner) = dispatch(Request::PendingReplies, || {
                assert!(pending_replies());
                assert!(!reject_digest());
                RespFrame::Error("NOPERM".into())
            });
            assert!(!inner);
            assert!(reject_digest());
            RespFrame::Error("NOPERM".into())
        });
        assert!(!consumed);
        assert!(!pending_replies());
        assert!(!reject_digest());
    }
}
