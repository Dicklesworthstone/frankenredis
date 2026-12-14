//! Redis Lua debugger. Only the server owns the armed mode. The transport is
//! lent to a single dispatch and consumed by the ordinary EVAL handler after
//! ACL, arity, transaction, routing and memory admission.

use super::{Env, LuaAbortReason, LuaFunc, LuaGlobals, LuaState, LuaValue};
use fr_protocol::{ParserConfig, RespFrame, RespParseError, parse_frame_with_config};
use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::rc::Rc;
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 1 << 20;
const MAX_LOG_LINES: usize = 1024;
const MAX_SOURCE_LINES: usize = 65_536;
const MAX_INSPECTION_ITEMS: usize = 4096;
const DEFAULT_MAX_LEN: usize = 256;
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
    maxlen: usize,
    maxlen_hint_sent: bool,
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
        maxlen: DEFAULT_MAX_LEN,
        maxlen_hint_sent: false,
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
    let mut output = String::new();
    let mut remaining = MAX_INSPECTION_ITEMS;
    render_value(v, &mut output, 0, &mut remaining);
    output
}

fn render_string(bytes: &[u8], output: &mut String) {
    output.push('"');
    render_string_contents(bytes, output);
    output.push('"');
}

fn render_string_contents(bytes: &[u8], output: &mut String) {
    use std::fmt::Write as _;

    for &byte in bytes {
        if output.len() >= MAX_BYTES {
            break;
        }
        match byte {
            b'\\' => output.push_str("\\\\"),
            b'"' => output.push_str("\\\""),
            b'\n' => output.push_str("\\n"),
            b'\r' => output.push_str("\\r"),
            b'\t' => output.push_str("\\t"),
            7 => output.push_str("\\a"),
            8 => output.push_str("\\b"),
            32..=126 => output.push(char::from(byte)),
            _ => {
                let _ = write!(output, "\\x{byte:02x}");
            }
        }
    }
}

/// Debug inspection must not invoke metamethods, recurse indefinitely through
/// cycles, or materialize an unbounded copy of the paused script's heap.
fn render_value(v: &LuaValue, output: &mut String, depth: usize, remaining: &mut usize) {
    use std::fmt::Write as _;

    if output.len() >= MAX_BYTES || *remaining == 0 {
        return;
    }
    *remaining -= 1;
    if depth > 10 {
        output.push_str("<max recursion level reached!>");
        return;
    }
    match v {
        LuaValue::Str(bytes) => render_string(bytes, output),
        LuaValue::Nil | LuaValue::Bool(_) | LuaValue::Number(_) => {
            output.push_str(&text(&v.to_display_string()));
        }
        LuaValue::Table(t) => {
            let Ok(t) = t.inner.try_borrow() else {
                output.push_str("<table>");
                return;
            };
            let array_only = t.string_hash.is_empty()
                && t.other_hash.is_empty()
                && t.array
                    .iter()
                    .take(*remaining)
                    .all(|v| !matches!(v, LuaValue::Nil));
            output.push('{');
            let mut separator = "";
            for (index, item) in t.array.iter().enumerate() {
                if output.len() >= MAX_BYTES || *remaining == 0 {
                    break;
                }
                if matches!(item, LuaValue::Nil) {
                    *remaining -= 1;
                    continue;
                }
                output.push_str(separator);
                if !array_only {
                    let _ = write!(output, "[{}]=", index + 1);
                }
                render_value(item, output, depth + 1, remaining);
                separator = "; ";
            }
            for key in &t.string_keys_order {
                let Some(item) = t.string_hash.get(key) else {
                    continue;
                };
                if output.len() >= MAX_BYTES || *remaining == 0 {
                    break;
                }
                output.push_str(separator);
                output.push('[');
                render_string(key, output);
                output.push_str("]=");
                render_value(item, output, depth + 1, remaining);
                separator = "; ";
            }
            for (key, item) in &t.other_hash {
                if output.len() >= MAX_BYTES || *remaining == 0 {
                    break;
                }
                output.push_str(separator);
                output.push('[');
                render_value(key, output, depth + 1, remaining);
                output.push_str("]=");
                render_value(item, output, depth + 1, remaining);
                separator = "; ";
            }
            output.push('}');
        }
        LuaValue::Function(_) | LuaValue::RustFunction(_) => output.push_str("<function>"),
        _ => output.push_str("<userdata>"),
    }
}

fn reply_value(frame: &RespFrame, resp3: bool) -> String {
    let mut output = String::new();
    let mut remaining = MAX_INSPECTION_ITEMS;
    render_reply(frame, &mut output, 0, &mut remaining, resp3);
    output
}

pub(super) fn command_reply(result: &Result<RespFrame, String>, resp3: bool) -> String {
    match result {
        Ok(frame) => reply_value(frame, resp3),
        Err(error) => reply_value(&RespFrame::Error(error.clone()), resp3),
    }
}

fn render_reply(
    frame: &RespFrame,
    output: &mut String,
    depth: usize,
    remaining: &mut usize,
    resp3: bool,
) {
    if output.len() >= MAX_BYTES || *remaining == 0 {
        return;
    }
    *remaining -= 1;
    if depth > 10 {
        output.push_str("<max recursion level reached!>");
        return;
    }
    match frame {
        RespFrame::SimpleString(s) | RespFrame::Error(s) => {
            output.push('"');
            output.push(if matches!(frame, RespFrame::Error(_)) {
                '-'
            } else {
                '+'
            });
            render_string_contents(s.as_bytes(), output);
            output.push('"');
        }
        RespFrame::ErrorBytes(s) => {
            output.push_str("\"-");
            render_string_contents(s, output);
            output.push('"');
        }
        RespFrame::BulkString(Some(s)) => render_string(s, output),
        RespFrame::BulkString(None)
        | RespFrame::Array(None)
        | RespFrame::Map(None)
        | RespFrame::Set(None) => output.push_str(if resp3 { "(null)" } else { "NULL" }),
        RespFrame::Integer(n) => output.push_str(&n.to_string()),
        RespFrame::Double(n) => {
            output.push_str("(double) ");
            output.push_str(n);
        }
        RespFrame::BigNumber(n) => output.push_str(n),
        RespFrame::Bool(b) => output.push_str(if *b { "#true" } else { "#false" }),
        RespFrame::Verbatim(s) => render_string(s.as_bytes(), output),
        RespFrame::Array(Some(items))
        | RespFrame::Set(Some(items))
        | RespFrame::Push(items)
        | RespFrame::Sequence(items) => {
            let (start, end) = if matches!(frame, RespFrame::Set(_)) {
                ("~(", ')')
            } else {
                ("[", ']')
            };
            output.push_str(start);
            for (index, item) in items.iter().enumerate() {
                if output.len() >= MAX_BYTES || *remaining == 0 {
                    break;
                }
                if index != 0 {
                    output.push(',');
                }
                render_reply(item, output, depth + 1, remaining, resp3);
            }
            output.push(end);
        }
        RespFrame::Map(Some(items)) | RespFrame::Attribute(items) => {
            output.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if output.len() >= MAX_BYTES || *remaining == 0 {
                    break;
                }
                if index != 0 {
                    output.push(',');
                }
                render_reply(key, output, depth + 1, remaining, resp3);
                output.push_str(" => ");
                render_reply(item, output, depth + 1, remaining, resp3);
            }
            output.push('}');
        }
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

    fn log_value(&mut self, mut line: String) {
        let limit = if self.maxlen == 0 {
            MAX_BYTES - 1024
        } else {
            self.maxlen.min(MAX_BYTES - 1024)
        };
        let trimmed = line.len() > limit;
        if trimmed {
            line.truncate(line.floor_char_boundary(limit));
            line.push_str(" ...");
        }
        self.log(line);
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

    fn maxlen(&mut self, args: &[Vec<u8>]) {
        if let [arg] = args {
            // Redis's debugger uses atoi here, including a leading sign and
            // a numeric prefix. Keep overflow bounded before converting.
            let raw = String::from_utf8_lossy(arg);
            let raw = raw.trim_start();
            let negative = raw.starts_with('-');
            let digits = raw.trim_start_matches(['+', '-']);
            let number = digits
                .bytes()
                .take_while(u8::is_ascii_digit)
                .fold(0usize, |n, b| {
                    n.saturating_mul(10).saturating_add(usize::from(b - b'0'))
                });
            self.maxlen = if number == 0 {
                0
            } else if negative {
                60
            } else {
                number.max(60)
            };
            self.maxlen_hint_sent = true;
        }
        if self.maxlen == 0 {
            self.log("<value> replies are unlimited.".into());
        } else {
            self.log(format!(
                "<value> replies are truncated at {} bytes.",
                self.maxlen
            ));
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
            self.log_value(match local.as_deref().or(global) {
                Some(v) => format!("<value> {}", value(v)),
                None => "No such variable.".into(),
            });
        } else {
            let mut vars = 0usize;
            for scope in &env.scopes[env.local_floor..] {
                for local in &scope.locals {
                    if let Ok(v) = local.cell.try_borrow() {
                        self.log_value(format!("<value> {} = {}", local.name, value(&v)));
                        vars += 1;
                    }
                }
            }
            if vars == 0 {
                self.log("No local variables in the current context.".into());
            }
        }
    }

    pub(super) fn log_values(&mut self, line: u32, args: &[LuaValue]) {
        let mut output = format!("<debug> line {line}: ");
        let mut remaining = MAX_INSPECTION_ITEMS;
        for (index, arg) in args.iter().take(32).enumerate() {
            if output.len() >= MAX_BYTES || remaining == 0 {
                break;
            }
            if index != 0 {
                output.push_str(", ");
            }
            render_value(arg, &mut output, 0, &mut remaining);
        }
        self.log_value(output);
    }

    pub(super) fn log_call(
        &mut self,
        argv: &[Vec<u8>],
        result: &Result<RespFrame, String>,
        resp3: bool,
    ) {
        if !self.step || self.detached {
            return;
        }
        let args = argv.iter().take(32).map(|a| text(a)).collect::<Vec<_>>();
        self.log(format!("<redis> {}", args.join(" ")));
        let reply = command_reply(result, resp3);
        self.log_value(format!("<reply> {reply}"));
    }

    fn redis(&mut self, args: &[Vec<u8>], vm: &mut LuaState<'_>) -> Result<(), &'static str> {
        // Reuse the script dispatch boundary: debugger commands have the same
        // ACL, selected DB, read-only, OOM and propagation rules as redis.call.
        let previous_reply = vm.debug_console_reply.replace(String::new());
        let _ = vm.dispatch_script_argv(args, false);
        let reply =
            std::mem::replace(&mut vm.debug_console_reply, previous_reply).unwrap_or_default();
        let args = args
            .iter()
            .take(32)
            .map(|arg| text(arg))
            .collect::<Vec<_>>();
        self.log(format!("<redis> {}", args.join(" ")));
        self.log_value(format!("<reply> {reply}"));
        if vm.is_uncatchable_abort() {
            Err("script stopped")
        } else {
            Ok(())
        }
    }

    fn eval(&mut self, args: &[Vec<u8>], vm: &mut LuaState<'_>) -> Result<(), &'static str> {
        // These caches identify names by their AST allocation addresses. Each
        // console command owns a temporary chunk, so no cached name may cross
        // its lifetime and alias a different identifier in the next command.
        vm.global_cache = [None, None];
        vm.field_cache = [None, None];
        let source = args.join(&b' ');
        if vm.charge_lua_memory(source.len()).is_err() {
            return Err("script stopped");
        }
        let mut expression = b"return ".to_vec();
        expression.extend_from_slice(&source);
        let body = match super::parse_lua_chunk_located(&expression)
            .or_else(|_| super::parse_lua_chunk_located(&source))
        {
            Ok(body) => body,
            Err((line, error)) => {
                self.log_value(format!("<error> ldb_eval:{line}: {error}"));
                return Ok(());
            }
        };
        // Like Lua's loadbuffer, this is a fresh call frame. It sees KEYS,
        // ARGV and the sandbox's globals, never the stopped frame's locals.
        let function = LuaValue::function(LuaFunc {
            params: Vec::new(),
            body,
            is_variadic: true,
            captured_env: None,
            env_table: Rc::new(RefCell::new(None)),
            source_label: Some("ldb_eval".into()),
            identity: super::next_function_identity(),
        });
        let previous_line = vm.current_line;
        let previous_deadline = vm.debug_execution_deadline.replace(self.deadline);
        let previous_error = vm.pending_error_value.take();
        let previous_raw = std::mem::replace(&mut vm.pending_error_is_raw_body, false);
        vm.next_check_at = 0;
        // The debugger's protected call is a C-call boundary in Lua 5.1.
        // A console expression must never suspend the stopped coroutine or
        // leave continuation frames behind in the surrounding interpreter.
        let result = vm.with_non_yieldable(|vm| {
            vm.call_function(&function, &mut [], &mut Env::new(), &mut Vec::new())
        });
        // Clear before any return, including typed errors and authoritative
        // aborts, while the temporary function still owns its identifier text.
        vm.global_cache = [None, None];
        vm.field_cache = [None, None];
        let error_value = vm.pending_error_value.take();
        vm.pending_error_value = previous_error;
        vm.pending_error_is_raw_body = previous_raw;
        vm.current_line = previous_line;
        vm.debug_execution_deadline = previous_deadline;
        if vm.is_uncatchable_abort() {
            return Err("script stopped");
        }
        match result {
            Ok(values) => self.log_value(format!(
                "<retval> {}",
                value(values.first().unwrap_or(&LuaValue::Nil))
            )),
            Err(error) if error == super::LUA_TYPED_ERROR_SENTINEL => {
                self.log_value(format!(
                    "<error> {}",
                    value(error_value.as_ref().unwrap_or(&LuaValue::Nil))
                ));
            }
            Err(error) => self.log_value(format!("<error> {error}")),
        }
        Ok(())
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
                b"h" | b"help" => self.help(),
                b"s" | b"step" | b"n" | b"next" => {
                    self.step = true;
                    return Ok(());
                }
                b"c" | b"continue" => return Ok(()),
                b"a" | b"abort" => return Err("script aborted for user request"),
                b"p" | b"print" => self.print(args, env, &vm.globals),
                b"e" | b"eval" => self.eval(args, vm)?,
                b"r" | b"redis" if !args.is_empty() => self.redis(args, vm)?,
                b"m" | b"maxlen" => self.maxlen(args),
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
                b"t" | b"trace" => self.trace(&vm.lua_frame_kinds),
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
    use super::super::{LuaState, LuaTable, LuaValue};
    use super::{
        LDB_HELP_LINES, Request, Session, begin, dispatch, parse, pending_replies, reject_digest,
        reply_value, value,
    };
    use fr_protocol::RespFrame;
    use fr_store::Store;
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    fn console() -> (Box<Session>, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stream = listener.accept().unwrap().0;
        let mut session = None;
        dispatch(
            Request::Eval {
                isolated: false,
                stream: Some(stream),
            },
            || {
                session = begin(b"return 1").unwrap().map(|(session, _)| session);
                RespFrame::Integer(1)
            },
        );
        let mut session = session.unwrap();
        // These tests inspect queued console output without driving the REPL.
        // Disable only the end-of-session socket write during teardown.
        session.detached = true;
        (session, peer)
    }

    #[test]
    fn reply_value_covers_scalars_aggregates_and_depth_limit() {
        assert_eq!(
            reply_value(&RespFrame::SimpleString("OK".into()), false),
            "\"+OK\""
        );
        assert_eq!(
            reply_value(&RespFrame::Error("ERR boom".into()), false),
            "\"-ERR boom\""
        );
        assert_eq!(reply_value(&RespFrame::Integer(42), false), "42");
        assert_eq!(reply_value(&RespFrame::BulkString(None), false), "NULL");
        assert_eq!(reply_value(&RespFrame::Bool(true), true), "#true");
        assert_eq!(reply_value(&RespFrame::Bool(false), true), "#false");
        assert_eq!(
            reply_value(&RespFrame::Double("1.5".into()), true),
            "(double) 1.5"
        );
        assert_eq!(
            reply_value(
                &RespFrame::Array(Some(vec![
                    RespFrame::Integer(1),
                    RespFrame::BulkString(Some(b"hi".to_vec())),
                ])),
                false,
            ),
            "[1,\"hi\"]"
        );
        assert_eq!(
            reply_value(&RespFrame::Set(Some(vec![RespFrame::Integer(7)])), true),
            "~(7)"
        );
        assert_eq!(
            reply_value(
                &RespFrame::Map(Some(vec![(
                    RespFrame::BulkString(Some(b"k".to_vec())),
                    RespFrame::Integer(9),
                )])),
                true,
            ),
            "{\"k\" => 9}"
        );
        let mut deep = RespFrame::Integer(1);
        for _ in 0..16 {
            deep = RespFrame::Array(Some(vec![deep]));
        }
        assert!(reply_value(&deep, false).contains("<max recursion level reached!>"));
    }

    #[test]
    fn value_formats_arrays_hashes_and_guards_cycles() {
        let arr = LuaTable::new();
        arr.set(LuaValue::Number(1.0), LuaValue::Number(10.0));
        arr.set(LuaValue::Number(2.0), LuaValue::Str(b"ok".to_vec()));
        assert_eq!(value(&LuaValue::Table(arr)), "{10; \"ok\"}");

        let hash = LuaTable::new();
        hash.set(LuaValue::Str(b"k".to_vec()), LuaValue::Number(3.0));
        hash.set(LuaValue::Str(b"a".to_vec()), LuaValue::Number(1.0));
        hash.set(LuaValue::Str(b"b".to_vec()), LuaValue::Number(2.0));
        assert_eq!(
            value(&LuaValue::Table(hash)),
            "{[\"k\"]=3; [\"a\"]=1; [\"b\"]=2}"
        );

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
        let (mut s, _peer) = console();
        s.source = ["local function f()", "  return 1", "end", "return f()"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        s.current = 2;
        s.maxlen(&[]);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("<value> replies are truncated at 256 bytes.")
        );
        s.logs.clear();
        s.logged_bytes = 0;

        let long_entry = format!("<value> {}", "x".repeat(300));
        s.log_value(long_entry);
        assert_eq!(s.logs.len(), 2);
        assert!(s.logs[0].ends_with(" ..."));
        assert!(s.logs[1].contains("Use 'maxlen 0'"));
        s.logs.clear();
        s.logged_bytes = 0;

        // Hint is sent only once per session.
        s.log_value(format!("<value> {}", "y".repeat(300)));
        assert_eq!(s.logs.len(), 1);
        s.logs.clear();
        s.logged_bytes = 0;

        s.maxlen(&[b"20".to_vec()]);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("<value> replies are truncated at 60 bytes.")
        );
        s.maxlen(&[b"0".to_vec()]);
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
        // Printing all locals with no active locals must still report the empty
        // context message even when prior log lines are already queued.
        let empty_env = super::super::Env::new();
        let empty_globals = super::super::LuaGlobals::from_flat_map(Default::default());
        s.print(&[], &empty_env, &empty_globals);
        assert_eq!(
            s.logs.last().map(String::as_str),
            Some("No local variables in the current context.")
        );
    }

    #[test]
    fn debugger_eval_uses_a_fresh_callframe_and_preserves_script_state() {
        let (mut session, _peer) = console();
        let mut store = Store::new();
        let mut vm = LuaState::new(&mut store, 0);
        vm.execute(b"return 1").unwrap();
        vm.set_keys_argv(
            vec![LuaValue::Str(b"key".to_vec())],
            vec![LuaValue::Str(b"arg".to_vec())],
        );
        vm.current_line = 23;
        for (source, expected) in [
            ("1 + 2", "<retval> 3"),
            ("return KEYS[1] .. ARGV[1]", "<retval> \"keyarg\""),
            ("local n = 7", "<retval> nil"),
            ("{1, {2, 3}}", "<retval> {1; {2; 3}}"),
            (
                "redis.call('SET', KEYS[1], 'console')",
                "<retval> {[\"ok\"]=\"OK\"}",
            ),
        ] {
            session
                .eval(&[source.as_bytes().to_vec()], &mut vm)
                .unwrap();
            assert_eq!(session.logs.pop().as_deref(), Some(expected), "{source}");
            assert_eq!(vm.current_line, 23);
            assert!(vm.debug_execution_deadline.is_none());
        }
        session.eval(&[b"n".to_vec()], &mut vm).unwrap();
        assert!(
            session
                .logs
                .pop()
                .unwrap()
                .contains("nonexistent global variable 'n'")
        );
        session
            .eval(&[b"this is not Lua".to_vec()], &mut vm)
            .unwrap();
        assert!(
            session
                .logs
                .pop()
                .unwrap()
                .starts_with("<error> ldb_eval:1:")
        );
        session
            .eval(&[b"error({why=7})".to_vec()], &mut vm)
            .unwrap();
        assert!(session.logs.pop().unwrap().starts_with("<error>"));
        assert!(vm.pending_error_value.is_none());
        assert!(!vm.is_uncatchable_abort());
        assert_eq!(vm.store.get(b"key", 0).unwrap(), Some(b"console".to_vec()));
    }

    #[test]
    fn debugger_eval_drops_temporary_identifier_caches_between_commands() {
        let (mut session, _peer) = console();
        let mut store = Store::new();
        let mut vm = LuaState::new(&mut store, 0);
        assert!(matches!(
            vm.execute(b"return assert(math.abs(-7))").unwrap(),
            LuaValue::Number(7.0)
        ));
        // Real global and field reads populate both identity caches. Console
        // parsing must not inherit entries from an earlier temporary chunk.
        assert!(vm.global_cache.iter().any(Option::is_some));
        assert!(vm.field_cache.iter().any(Option::is_some));

        for (source, expected) in [
            (
                "rawget(math, 'pi') > 3 and math.log(1) == 0",
                "<retval> true",
            ),
            ("assert(math.abs(-11))", "<retval> 11"),
            ("error({n=math.abs(-13)})", "<error> {[\"n\"]=13}"),
            ("math.log(1)", "<retval> 0"),
        ] {
            session
                .eval(&[source.as_bytes().to_vec()], &mut vm)
                .unwrap();
            assert_eq!(session.logs.pop().as_deref(), Some(expected), "{source}");
            // assert/rawget and abs/log have equal-length names. Their AST
            // allocations may be reused, but a stale cache hit must never
            // substitute the old builtin. Check the lifetime invariant too,
            // so this regression does not depend on allocator reuse timing.
            assert!(vm.global_cache.iter().all(Option::is_none), "{source}");
            assert!(vm.field_cache.iter().all(Option::is_none), "{source}");
        }

        vm.execute(b"return assert(math.abs(-7))").unwrap();
        session.eval(&[b"return ?".to_vec()], &mut vm).unwrap();
        assert!(
            session
                .logs
                .pop()
                .unwrap()
                .starts_with("<error> ldb_eval:1:")
        );
        assert!(vm.global_cache.iter().all(Option::is_none));
        assert!(vm.field_cache.iter().all(Option::is_none));
    }

    #[test]
    fn debugger_commands_obey_read_only_and_uncatchable_deadline_guards() {
        let (mut session, _peer) = console();
        session.detached = false;
        let mut store = Store::new();
        store.script_read_only = true;
        let mut vm = LuaState::new(&mut store, 0);
        vm.execute(b"return 1").unwrap();
        session
            .redis(
                &[b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
                &mut vm,
            )
            .unwrap();
        assert!(
            session
                .logs
                .iter()
                .any(|s| s.contains("Write commands are not allowed from read-only scripts"))
        );
        assert!(!vm.store.exists_no_stat(b"key", 0));
        session
            .eval(&[b"redis.call('SET','key','value')".to_vec()], &mut vm)
            .unwrap();
        assert!(!vm.store.exists_no_stat(b"key", 0));
        session.deadline = Instant::now();
        assert!(
            session
                .eval(
                    &[b"pcall(function() while true do end end)".to_vec()],
                    &mut vm
                )
                .is_err()
        );
        assert!(vm.is_uncatchable_abort());
        assert!(vm.stop_error.contains("timeout during Lua debugging"));
        session.detached = true;
    }

    #[test]
    fn debugger_redis_preserves_native_integer_and_null_array_replies() {
        let (mut session, _peer) = console();
        let mut store = Store::new();
        store.dispatch_client_ctx.db_index = 3;
        let mut vm = LuaState::new(&mut store, 0);
        vm.execute(b"return 1").unwrap();
        session
            .redis(
                &[
                    b"INCRBY".to_vec(),
                    b"counter".to_vec(),
                    b"9007199254740993".to_vec(),
                ],
                &mut vm,
            )
            .unwrap();
        assert_eq!(session.logs.last().unwrap(), "<reply> 9007199254740993");
        assert!(!vm.store.exists_no_stat(b"counter", 0));
        assert_eq!(
            vm.store
                .get(&fr_store::encode_db_key(3, b"counter"), 0)
                .unwrap(),
            Some(b"9007199254740993".to_vec())
        );
        vm.resp_version = 3;
        session
            .redis(
                &[b"MGET".to_vec(), b"missing".to_vec(), b"counter".to_vec()],
                &mut vm,
            )
            .unwrap();
        assert_eq!(
            session.logs.last().unwrap(),
            "<reply> [(null),\"9007199254740993\"]"
        );
        assert!(vm.debug_console_reply.is_none());
    }

    #[test]
    fn debugger_eval_cannot_suspend_the_stopped_coroutine() {
        let (mut session, _peer) = console();
        let mut store = Store::new();
        let mut vm = LuaState::new(&mut store, 0);
        let LuaValue::Coroutine(coroutine) = vm
            .execute(b"return coroutine.create(function() return 7 end)")
            .unwrap()
        else {
            panic!("expected a coroutine");
        };
        vm.current_coroutine = Some(coroutine.clone());
        session
            .eval(&[b"coroutine.yield(42)".to_vec()], &mut vm)
            .unwrap();
        assert!(
            session
                .logs
                .last()
                .unwrap()
                .contains("attempt to yield across metamethod/C-call boundary")
        );
        assert!(vm.pending_yield.is_none());
        assert!(vm.unwinding_frames.is_empty());
        assert_eq!(vm.non_yieldable_depth, 0);
        vm.current_coroutine = None;
        assert!(matches!(
            vm.resume_coroutine(&coroutine, &[]).unwrap().as_slice(),
            [LuaValue::Bool(true), LuaValue::Number(7.0)]
        ));
    }

    #[test]
    fn debugger_inspection_is_binary_safe_and_bounded_for_cycles_and_long_values() {
        assert_eq!(
            value(&LuaValue::Str(vec![0, b'\n', 255, b'"', b'\\'])),
            "\"\\x00\\n\\xff\\\"\\\\\""
        );
        let table = LuaTable::new();
        table.set(
            LuaValue::Str(b"self".to_vec()),
            LuaValue::Table(table.clone()),
        );
        let cyclic = value(&LuaValue::Table(table.clone()));
        assert!(cyclic.contains("<max recursion level reached!>"));
        assert!(cyclic.len() < 512);
        table.set(LuaValue::Str(b"self".to_vec()), LuaValue::Nil);
        assert_eq!(
            reply_value(
                &RespFrame::Array(Some(vec![
                    RespFrame::Integer(3),
                    RespFrame::BulkString(Some(b"x".to_vec()))
                ])),
                false
            ),
            "[3,\"x\"]"
        );
        let (mut session, _peer) = console();
        session.maxlen(&[b"20".to_vec()]);
        assert_eq!(session.maxlen, 60);
        session.logs.clear();
        session.logged_bytes = 0;
        session.log_value(format!(
            "<value> {}",
            value(&LuaValue::Str(vec![b'x'; 300]))
        ));
        assert_eq!(session.logs[0].len(), 64);
        assert!(session.logs[0].ends_with(" ..."));
        session.maxlen(&[b"0".to_vec()]);
        session.log_value(format!(
            "<value> {}",
            value(&LuaValue::Str(vec![b'x'; 300]))
        ));
        assert_eq!(session.logs.last().unwrap().len(), 310);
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
