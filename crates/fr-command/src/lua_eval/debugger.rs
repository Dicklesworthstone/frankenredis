//! Redis Lua debugger. Only the server owns the armed mode. The transport is
//! lent to a single dispatch and consumed by the ordinary EVAL handler after
//! ACL, arity, transaction, routing and memory admission.

use super::{ControlFlow, Env, LuaAbortReason, LuaGlobals, LuaState, LuaValue};
use fr_protocol::{ParserConfig, RespFrame, RespParseError, parse_frame_with_config};
use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 1 << 20;
const MAX_LOG_LINES: usize = 1024;
const MAX_SOURCE_LINES: usize = 65_536;
const DEFAULT_MAX_LEN: usize = 256;
const MAX_FORMAT_DEPTH: usize = 10;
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
    maxlen: usize,
    maxlen_hint_sent: bool,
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
        maxlen: DEFAULT_MAX_LEN,
        maxlen_hint_sent: false,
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
    String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).into_owned()
}

fn value(v: &LuaValue) -> String {
    value_rec(v, 0)
}

fn value_rec(v: &LuaValue, depth: usize) -> String {
    if depth >= MAX_FORMAT_DEPTH {
        return "<max recursion level reached! Nested table?>".into();
    }
    match v {
        LuaValue::Str(bytes) => format!("{:?}", text(bytes)),
        LuaValue::Nil | LuaValue::Bool(_) | LuaValue::Number(_) => text(&v.to_display_string()),
        LuaValue::Table(t) => {
            // Never recurse into cycles or run user metamethods while paused.
            let Ok(t) = t.inner.try_borrow() else {
                return "<max recursion level reached! Nested table?>".into();
            };
            const MAX_ENTRIES: usize = 64;
            if t.string_hash.is_empty() && t.other_hash.is_empty() {
                let mut fields = Vec::with_capacity(t.array.len().min(MAX_ENTRIES));
                for item in t.array.iter().take(MAX_ENTRIES) {
                    fields.push(value_rec(item, depth + 1));
                }
                if t.array.len() > MAX_ENTRIES {
                    fields.push("...".into());
                }
                format!("{{{}}}", fields.join("; "))
            } else {
                let mut fields = Vec::new();
                for (idx, item) in t.array.iter().enumerate() {
                    if fields.len() >= MAX_ENTRIES {
                        fields.push("...".into());
                        return format!("{{{}}}", fields.join("; "));
                    }
                    if !matches!(item, LuaValue::Nil) {
                        fields.push(format!("[{}]={}", idx + 1, value_rec(item, depth + 1)));
                    }
                }
                for key in &t.string_keys_order {
                    if fields.len() >= MAX_ENTRIES {
                        fields.push("...".into());
                        return format!("{{{}}}", fields.join("; "));
                    }
                    if let Some(val) = t.string_hash.get(key) {
                        fields.push(format!("[{:?}]={}", text(key), value_rec(val, depth + 1)));
                    }
                }
                for (key, val) in &t.other_hash {
                    if fields.len() >= MAX_ENTRIES {
                        fields.push("...".into());
                        return format!("{{{}}}", fields.join("; "));
                    }
                    fields.push(format!(
                        "[{}]={}",
                        value_rec(key, depth + 1),
                        value_rec(val, depth + 1)
                    ));
                }
                format!("{{{}}}", fields.join("; "))
            }
        }
        LuaValue::Function(_) | LuaValue::RustFunction(_) => "<function>".into(),
        _ => "<userdata>".into(),
    }
}

fn format_resp_human(frame: &RespFrame) -> String {
    let mut out = String::new();
    format_resp_human_rec(frame, 0, &mut out, MAX_BYTES);
    out
}

fn format_resp_human_rec(frame: &RespFrame, depth: usize, out: &mut String, max_bytes: usize) {
    if out.len() >= max_bytes {
        return;
    }
    if depth >= MAX_FORMAT_DEPTH {
        out.push_str("<max depth>");
        return;
    }
    match frame {
        RespFrame::SimpleString(s) => {
            out.push_str(&format!("{:?}", format!("+{}", text(s.as_bytes()))))
        }
        RespFrame::Error(e) => out.push_str(&format!("{:?}", format!("-{}", text(e.as_bytes())))),
        RespFrame::ErrorBytes(b) => out.push_str(&format!("{:?}", format!("-{}", text(b)))),
        RespFrame::Integer(n) => out.push_str(&n.to_string()),
        RespFrame::BulkString(None)
        | RespFrame::Array(None)
        | RespFrame::Set(None)
        | RespFrame::Map(None) => {
            out.push_str("NULL");
        }
        RespFrame::BulkString(Some(s)) => out.push_str(&format!("{:?}", text(s))),
        RespFrame::Array(Some(items)) | RespFrame::Push(items) | RespFrame::Sequence(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if out.len() >= max_bytes {
                    out.push_str("...");
                    break;
                }
                format_resp_human_rec(item, depth + 1, out, max_bytes);
            }
            out.push(']');
        }
        RespFrame::Set(Some(items)) => {
            out.push_str("~(");
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if out.len() >= max_bytes {
                    out.push_str("...");
                    break;
                }
                format_resp_human_rec(item, depth + 1, out, max_bytes);
            }
            out.push(')');
        }
        RespFrame::Map(Some(pairs)) | RespFrame::Attribute(pairs) => {
            out.push('{');
            for (idx, (k, v)) in pairs.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if out.len() >= max_bytes {
                    out.push_str("...");
                    break;
                }
                format_resp_human_rec(k, depth + 1, out, max_bytes);
                out.push_str(" => ");
                format_resp_human_rec(v, depth + 1, out, max_bytes);
            }
            out.push('}');
        }
        RespFrame::Double(d) => {
            out.push_str("(double) ");
            out.push_str(&text(d.as_bytes()));
        }
        RespFrame::Bool(true) => out.push_str("#true"),
        RespFrame::Bool(false) => out.push_str("#false"),
        RespFrame::Verbatim(v) => out.push_str(&format!("{:?}", text(v.as_bytes()))),
        RespFrame::BigNumber(n) => out.push_str(&text(n.as_bytes())),
    }
}

const LDB_HELP_LINES: [&str; 30] = [
    "Redis Lua debugger help:",
    "[h]elp               Show this help.",
    "[s]tep               Run current line and stop again.",
    "[n]ext               Alias for step.",
    "[c]ontinue           Run till next breakpoint.",
    "[l]ist               List source code around current line.",
    "[l]ist [line]        List source code around [line].",
    "                     line = 0 means: current position.",
    "[l]ist [line] [ctx]  In this form [ctx] specifies how many lines",
    "                     to show before/after [line].",
    "[w]hole              List all source code. Alias for 'list 1 1000000'.",
    "[p]rint              Show all the local variables.",
    "[p]rint <var>        Show the value of the specified variable.",
    "                     Can also show global vars KEYS and ARGV.",
    "[b]reak              Show all breakpoints.",
    "[b]reak <line>       Add a breakpoint to the specified line.",
    "[b]reak -<line>      Remove breakpoint from the specified line.",
    "[b]reak 0            Remove all breakpoints.",
    "[t]race              Show a backtrace.",
    "[e]val <code>        Execute some Lua code (in a different callframe).",
    "[r]edis <cmd>        Execute a Redis command.",
    "[m]axlen [len]       Trim logged Redis replies and Lua var dumps to len.",
    "                     Specifying zero as <len> means unlimited.",
    "[a]bort              Stop the execution of the script. In sync",
    "                     mode dataset changes will be retained.",
    "",
    "Debugger functions you can call from Lua scripts:",
    "redis.debug()        Produce logs in the debugger console.",
    "redis.breakpoint()   Stop execution like if there was a breakpoint in the",
    "                     next line of code.",
];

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

    fn log_with_maxlen(&mut self, mut entry: String) {
        let mut trimmed = false;
        if self.maxlen > 0 && entry.len() > self.maxlen {
            let cut = entry.floor_char_boundary(self.maxlen);
            entry.truncate(cut);
            entry.push_str(" ...");
            trimmed = true;
        }
        self.log(entry);
        if trimmed && !self.maxlen_hint_sent {
            self.maxlen_hint_sent = true;
            self.log(
                "<hint> The above reply was trimmed. Use 'maxlen 0' to disable trimming.".into(),
            );
        }
    }

    fn help(&mut self) {
        for line in LDB_HELP_LINES {
            self.log(line.to_string());
        }
    }

    fn maxlen_cmd(&mut self, args: &[Vec<u8>]) {
        if let [raw] = args {
            let parsed = std::str::from_utf8(raw)
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let mut newval = if parsed <= 0 {
                0
            } else {
                usize::try_from(parsed).unwrap_or(MAX_BYTES).min(MAX_BYTES)
            };
            self.maxlen_hint_sent = true;
            if newval != 0 && newval <= 60 {
                newval = 60;
            }
            self.maxlen = newval;
        }
        if self.maxlen > 0 {
            self.log(format!(
                "<value> replies are truncated at {} bytes.",
                self.maxlen
            ));
        } else {
            self.log("<value> replies are unlimited.".into());
        }
    }

    fn trace(&mut self, frame_kinds: &[(bool, u32)]) {
        if frame_kinds.len() <= 1 {
            self.log("In top level:".into());
            self.source_line(self.current);
            return;
        }
        self.log("In lua:".into());
        self.source_line(self.current);
        for (idx, &(is_lua, call_line)) in frame_kinds.iter().enumerate().skip(1).rev() {
            if is_lua && call_line > 0 {
                let label = if idx == 1 {
                    "From top level:"
                } else {
                    "From lua:"
                };
                self.log(label.into());
                self.source_line(call_line);
            }
        }
    }

    fn eval_cmd(&mut self, args: &[Vec<u8>], vm: &mut LuaState<'_>) -> Result<(), &'static str> {
        let mut code = Vec::new();
        for (idx, arg) in args.iter().enumerate() {
            if idx > 0 {
                code.push(b' ');
            }
            code.extend_from_slice(arg);
        }
        let mut expr = Vec::with_capacity(7 + code.len());
        expr.extend_from_slice(b"return ");
        expr.extend_from_slice(&code);
        let block = match super::parse_lua_chunk(&expr) {
            Ok(b) => b,
            Err(_) => match super::parse_lua_chunk(&code) {
                Ok(b) => b,
                Err(err) => {
                    self.log(format!("<error> {err}"));
                    return Ok(());
                }
            },
        };
        let saved_line = vm.current_line;
        let mut eval_env = Env::new();
        let mut varargs = Vec::new();
        let outcome = vm.exec_block(&block, &mut eval_env, &mut varargs);
        vm.current_line = saved_line;
        match outcome {
            Ok(ControlFlow::Return(vals)) => {
                let first = vals.first().unwrap_or(&LuaValue::Nil);
                self.log_with_maxlen(format!("<retval> {}", value(first)));
            }
            Ok(_) => {
                self.log_with_maxlen("<retval> nil".into());
            }
            Err(err) => {
                if vm.is_uncatchable_abort() {
                    return Err("script stopped");
                }
                self.log(format!("<error> {err}"));
            }
        }
        Ok(())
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
            match local.as_deref().or(global) {
                Some(v) => self.log_with_maxlen(format!("<value> {}", value(v))),
                None => self.log("No such variable.".into()),
            }
        } else {
            let before = self.logs.len();
            for scope in &env.scopes[env.local_floor..] {
                for local in &scope.locals {
                    if let Ok(v) = local.cell.try_borrow() {
                        self.log_with_maxlen(format!("<value> {} = {}", local.name, value(&v)));
                    }
                }
            }
            if self.logs.len() == before {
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
            Ok(frame) => format_resp_human(frame),
            Err(e) => format!("{:?}", format!("-{}", text(e.as_bytes()))),
        };
        self.log_with_maxlen(format!("<reply> {reply}"));
    }
}

fn run_repl(
    dbg_slot: &mut Option<Box<Session>>,
    vm: &mut LuaState<'_>,
    env: &Env,
) -> Result<(), &'static str> {
    let mut buf = [0; 4096];
    loop {
        let Some(dbg) = dbg_slot.as_mut() else {
            return Ok(());
        };
        if dbg.expired() {
            return Err("timeout during Lua debugging");
        }
        if vm.script_must_stop() {
            return Err("script stopped");
        }
        let Some((argv, used)) = parse(&dbg.input)? else {
            match dbg.stream.read(&mut buf) {
                Ok(0) => dbg.detached = true,
                Ok(n) => {
                    if dbg.input.len() + n > MAX_BYTES {
                        return Err("max client buffer reached");
                    }
                    dbg.input.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => dbg.detached = true,
            }
            if dbg.detached {
                return Ok(());
            }
            continue;
        };
        dbg.input.drain(..used);
        let (name, args) = argv.split_first().ok_or("protocol error")?;
        if name.len() > 128 {
            return Err("protocol error");
        }
        match name.to_ascii_lowercase().as_slice() {
            b"h" | b"help" => dbg.help(),
            b"s" | b"step" | b"n" | b"next" => {
                dbg.step = true;
                return Ok(());
            }
            b"c" | b"continue" => return Ok(()),
            b"a" | b"abort" => return Err("script aborted for user request"),
            b"m" | b"maxlen" => dbg.maxlen_cmd(args),
            b"p" | b"print" => dbg.print(args, env, &vm.globals),
            b"w" | b"whole" => dbg.list(1, MAX_SOURCE_LINES as u32),
            b"l" | b"list" => {
                let number = |i: usize| {
                    args.get(i)
                        .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u32>().ok())
                };
                dbg.list(
                    number(0).filter(|n| *n != 0).unwrap_or(dbg.current),
                    number(1).unwrap_or(5),
                );
            }
            b"b" | b"break" => dbg.breaks(args),
            b"t" | b"trace" => dbg.trace(&vm.lua_frame_kinds),
            b"e" | b"eval" => dbg.eval_cmd(args, vm)?,
            b"r" | b"redis" if !args.is_empty() => {
                let prev_step = dbg.step;
                dbg.step = true;
                vm.debugger = dbg_slot.take();
                let _ = vm.dispatch_script_argv(args, true);
                *dbg_slot = vm.debugger.take();
                if let Some(d) = dbg_slot.as_mut() {
                    d.step = prev_step;
                }
            }
            _ => dbg.log(
                "<error> Unknown Redis Lua debugger command or wrong number of arguments.".into(),
            ),
        }
        if let Some(d) = dbg_slot.as_mut()
            && !d.flush()
        {
            return Ok(());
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
        let Some(dbg) = self.debugger.take() else {
            return Ok(());
        };
        let line = self.current_line;
        let breakpoint = dbg.breakpoints.contains(&line);
        let mut result = Ok(());
        let mut dbg_slot = Some(dbg);
        if let Some(d) = dbg_slot.as_mut()
            && !d.detached
            && (d.step || breakpoint || d.break_next)
        {
            let reason = if d.break_next {
                "redis.breakpoint() called"
            } else if breakpoint {
                "break point"
            } else {
                "step over"
            };
            d.step = false;
            d.break_next = false;
            d.current = line;
            // Leave room for both stop records even if a loop filled the
            // buffer with redis.debug calls before reaching the breakpoint.
            while d.logs.len() > MAX_LOG_LINES - 2 || d.logged_bytes > MAX_BYTES - 4352 {
                let Some(last) = d.logs.pop() else {
                    break;
                };
                d.logged_bytes -= last.len();
            }
            d.log(format!("* Stopped at {line}, stop reason = {reason}"));
            d.source_line(line);
            if !d.flush() {
                d.detached = true;
            } else if let Err(error) = run_repl(&mut dbg_slot, self, env) {
                result = if self.is_uncatchable_abort() {
                    Err(self.stop_error.clone())
                } else {
                    Err(self.abort_with_reason(LuaAbortReason::Debugger, error))
                };
            }
        }
        self.debugger = dbg_slot;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_MAX_LEN, LDB_HELP_LINES, Request, Session, dispatch, format_resp_human, parse,
        pending_replies, reject_digest, value,
    };
    use crate::lua_eval::{LuaTable, LuaValue};
    use fr_protocol::RespFrame;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    fn test_session(source: &[&str]) -> Session {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = TcpStream::connect(addr).unwrap();
        let _accepted = listener.accept().unwrap();
        Session {
            stream,
            deadline: Instant::now() + Duration::from_secs(60),
            source: source.iter().map(|s| (*s).to_string()).collect(),
            current: 2,
            breakpoints: Vec::new(),
            step: true,
            break_next: false,
            maxlen: DEFAULT_MAX_LEN,
            maxlen_hint_sent: false,
            input: Vec::new(),
            logs: Vec::new(),
            logged_bytes: 0,
            detached: true,
        }
    }

    #[test]
    fn format_resp_human_covers_scalars_aggregates_and_depth_limit() {
        assert_eq!(
            format_resp_human(&RespFrame::SimpleString("OK".into())),
            "\"+OK\""
        );
        assert_eq!(
            format_resp_human(&RespFrame::Error("ERR boom".into())),
            "\"-ERR boom\""
        );
        assert_eq!(format_resp_human(&RespFrame::Integer(42)), "42");
        assert_eq!(format_resp_human(&RespFrame::BulkString(None)), "NULL");
        assert_eq!(format_resp_human(&RespFrame::Bool(true)), "#true");
        assert_eq!(format_resp_human(&RespFrame::Bool(false)), "#false");
        assert_eq!(
            format_resp_human(&RespFrame::Double("1.5".into())),
            "(double) 1.5"
        );
        assert_eq!(
            format_resp_human(&RespFrame::Array(Some(vec![
                RespFrame::Integer(1),
                RespFrame::BulkString(Some(b"hi".to_vec())),
            ]))),
            "[1,\"hi\"]"
        );
        assert_eq!(
            format_resp_human(&RespFrame::Set(Some(vec![RespFrame::Integer(7)]))),
            "~(7)"
        );
        assert_eq!(
            format_resp_human(&RespFrame::Map(Some(vec![(
                RespFrame::BulkString(Some(b"k".to_vec())),
                RespFrame::Integer(9),
            )]))),
            "{\"k\" => 9}"
        );
        let mut deep = RespFrame::Integer(1);
        for _ in 0..16 {
            deep = RespFrame::Array(Some(vec![deep]));
        }
        assert!(format_resp_human(&deep).contains("<max depth>"));
    }

    #[test]
    fn value_formats_arrays_hashes_and_guards_cycles() {
        let arr = LuaTable::new();
        arr.set(LuaValue::Number(1.0), LuaValue::Number(10.0));
        arr.set(LuaValue::Number(2.0), LuaValue::Str(b"ok".to_vec()));
        assert_eq!(value(&LuaValue::Table(arr)), "{10; \"ok\"}");

        let hash = LuaTable::new();
        hash.set(LuaValue::Str(b"k".to_vec()), LuaValue::Number(3.0));
        assert_eq!(value(&LuaValue::Table(hash)), "{[\"k\"]=3}");

        let cyclic = LuaTable::new();
        cyclic.set(
            LuaValue::Str(b"self".to_vec()),
            LuaValue::Table(cyclic.clone()),
        );
        let rendered = value(&LuaValue::Table(cyclic.clone()));
        assert!(
            rendered.contains("max recursion level reached"),
            "{rendered}"
        );
        cyclic.set(LuaValue::Str(b"self".to_vec()), LuaValue::Nil);
    }

    #[test]
    fn maxlen_help_and_nested_trace_match_upstream_behavior() {
        let mut s = test_session(&["local function f()", "  return 1", "end", "return f()"]);
        s.maxlen_cmd(&[]);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("<value> replies are truncated at 256 bytes.")
        );
        s.logs.clear();
        s.logged_bytes = 0;

        let long_entry = format!("<value> {}", "x".repeat(300));
        s.log_with_maxlen(long_entry);
        assert_eq!(s.logs.len(), 2);
        assert!(s.logs[0].ends_with(" ..."));
        assert!(s.logs[1].contains("Use 'maxlen 0'"));
        s.logs.clear();
        s.logged_bytes = 0;

        // Hint is sent only once per session.
        s.log_with_maxlen(format!("<value> {}", "y".repeat(300)));
        assert_eq!(s.logs.len(), 1);
        s.logs.clear();
        s.logged_bytes = 0;

        s.maxlen_cmd(&[b"20".to_vec()]);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("<value> replies are truncated at 60 bytes.")
        );
        s.maxlen_cmd(&[b"0".to_vec()]);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("<value> replies are unlimited.")
        );
        s.logs.clear();
        s.logged_bytes = 0;

        s.help();
        assert_eq!(s.logs.len(), LDB_HELP_LINES.len());
        assert_eq!(s.logs[0], "Redis Lua debugger help:");
        s.logs.clear();
        s.logged_bytes = 0;

        s.trace(&[(true, 0), (true, 4)]);
        assert_eq!(
            s.logs,
            vec![
                "In lua:",
                "-> 2     return 1",
                "From top level:",
                "   4   return f()",
            ]
        );
    }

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
