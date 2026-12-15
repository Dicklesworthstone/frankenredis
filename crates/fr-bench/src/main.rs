#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fr_protocol::{RespFrame, parse_frame};
use hdrhistogram::Histogram;
use mio::net::TcpStream as MioTcpStream;
use mio::{Events, Interest, Poll, Token};
use serde::Serialize;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 6379;
const DEFAULT_CLIENTS: usize = 50;
const DEFAULT_CLIENT_THREADS: usize = 0;
const DEFAULT_REQUESTS: usize = 100_000;
const DEFAULT_PIPELINE: usize = 1;
const DEFAULT_KEYSPACE: usize = 10_000;
const DEFAULT_DATASIZE: usize = 3;
const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_READ_PERCENT: u8 = 50;
const DEFAULT_TTL_MS: u64 = 500;
const DEFAULT_BURST_SIZE: usize = 500;
const DEFAULT_COMMAND_MIX: &str =
    "get:50,set:20,hget:10,hset:5,incr:5,lpush:3,lpop:3,zrange-withscores:2,smembers:2";
const SLO_TTL_MAX_REGRESSION_PCT: f64 = 8.0;
const SLO_AOF_MAX_REGRESSION_PCT: f64 = 12.0;
const SLO_REPL_LAG_MAX_P95_MS: f64 = 250.0;
const HISTOGRAM_MAX_US: u64 = 60_000_000;
const REPORT_SCHEMA_VERSION: &str = "fr_bench_report/v2";
const BOOTSTRAP_RESAMPLES: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Workload {
    Set,
    Get,
    Incr,
    Lpush,
    Lpop,
    Hset,
    Hget,
    // Bounded steady-state stream append. A single hot stream is maintained
    // around 1,000 entries with approximate MAXLEN trimming.
    XaddMaxlen,
    // (frankenredis-087qq) GET against integer-encoded string values prefilled by INCRBY.
    // This isolates Value::Integer / int-object materialization instead of ordinary
    // byte-string GET.
    IntegerGet,
    Mixed,
    // (frankenredis-n2u1g) ZRANGE key 0 -1 WITHSCORES against a prefilled zset —
    // exercises the per-score reply path (redis_score_to_string + bulk encode) so the
    // batch can quantify the zset-score allocation lever vs redis.
    ZrangeWithscores,
    // (frankenredis-n2u1g) LRANGE key 0 -1 against a prefilled list — exercises the
    // multi-element array-reply encode path (per-element bulk framing + decimal length
    // headers), a read-heavy reply baseline for the reply-encode levers.
    Lrange,
    // (frankenredis-n2u1g) HGETALL against a prefilled multi-field hash — exercises the
    // field+value interleaved (RESP2) / map (RESP3) reply encode path.
    Hgetall,
    // (frankenredis-n2u1g) SMEMBERS against a prefilled set — exercises the set
    // multi-element array-reply encode path + set iteration.
    Smembers,
    // (frankenredis-n2u1g) DUMP against a prefilled int-scored zset — exercises the
    // SERIALIZE path (listpack/quicklist int itoa encode + score render + LZF), a
    // baseline for the persist-side levers (itoa2 / quicklist2-direct-emit).
    Dump,
}

/// (frankenredis-n2u1g) Members ZADD'd into each benchmarked zset during prefill, so a
/// single ZRANGE WITHSCORES reply formats this many scores.
const ZSET_BENCH_MEMBERS: usize = 64;

/// (frankenredis-n2u1g) Elements LPUSH'd into each benchmarked list during prefill, so a
/// single LRANGE 0 -1 reply frames this many bulk elements (non-draining read).
const LIST_BENCH_ELEMENTS: usize = 64;

/// (frankenredis-n2u1g) Field/value pairs HSET into each benchmarked hash during prefill,
/// so a single HGETALL reply frames this many field+value bulks.
const HASH_BENCH_FIELDS: usize = 64;

/// (frankenredis-n2u1g) Members SADD'd into each benchmarked set during prefill, so a
/// single SMEMBERS reply frames this many bulk members.
const SET_BENCH_MEMBERS: usize = 64;

impl Workload {
    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("set") {
            return Some(Self::Set);
        }
        if value.eq_ignore_ascii_case("get") {
            return Some(Self::Get);
        }
        if value.eq_ignore_ascii_case("incr") {
            return Some(Self::Incr);
        }
        if value.eq_ignore_ascii_case("lpush") {
            return Some(Self::Lpush);
        }
        if value.eq_ignore_ascii_case("lpop") {
            return Some(Self::Lpop);
        }
        if value.eq_ignore_ascii_case("hset") {
            return Some(Self::Hset);
        }
        if value.eq_ignore_ascii_case("hget") {
            return Some(Self::Hget);
        }
        if value.eq_ignore_ascii_case("xadd-maxlen") || value.eq_ignore_ascii_case("xadd_maxlen") {
            return Some(Self::XaddMaxlen);
        }
        if value.eq_ignore_ascii_case("integer-get") || value.eq_ignore_ascii_case("int-get") {
            return Some(Self::IntegerGet);
        }
        if value.eq_ignore_ascii_case("mixed") {
            return Some(Self::Mixed);
        }
        if value.eq_ignore_ascii_case("zrange-withscores")
            || value.eq_ignore_ascii_case("zrangewithscores")
        {
            return Some(Self::ZrangeWithscores);
        }
        if value.eq_ignore_ascii_case("lrange") {
            return Some(Self::Lrange);
        }
        if value.eq_ignore_ascii_case("hgetall") {
            return Some(Self::Hgetall);
        }
        if value.eq_ignore_ascii_case("smembers") {
            return Some(Self::Smembers);
        }
        if value.eq_ignore_ascii_case("dump") {
            return Some(Self::Dump);
        }
        None
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Get => "get",
            Self::Incr => "incr",
            Self::Lpush => "lpush",
            Self::Lpop => "lpop",
            Self::Hset => "hset",
            Self::Hget => "hget",
            Self::XaddMaxlen => "xadd-maxlen",
            Self::IntegerGet => "integer-get",
            Self::Mixed => "mixed",
            Self::ZrangeWithscores => "zrange-withscores",
            Self::Lrange => "lrange",
            Self::Hgetall => "hgetall",
            Self::Smembers => "smembers",
            Self::Dump => "dump",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CommandKind {
    Set,
    Get,
    Incr,
    Lpush,
    Lpop,
    Hset,
    Hget,
    XaddMaxlen,
    IntegerGet,
    ZrangeWithscores,
    Lrange,
    Hgetall,
    Smembers,
    Dump,
}

impl CommandKind {
    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("set") {
            return Some(Self::Set);
        }
        if value.eq_ignore_ascii_case("get") {
            return Some(Self::Get);
        }
        if value.eq_ignore_ascii_case("incr") {
            return Some(Self::Incr);
        }
        if value.eq_ignore_ascii_case("lpush") {
            return Some(Self::Lpush);
        }
        if value.eq_ignore_ascii_case("lpop") {
            return Some(Self::Lpop);
        }
        if value.eq_ignore_ascii_case("hset") {
            return Some(Self::Hset);
        }
        if value.eq_ignore_ascii_case("hget") {
            return Some(Self::Hget);
        }
        if value.eq_ignore_ascii_case("xadd-maxlen") || value.eq_ignore_ascii_case("xadd_maxlen") {
            return Some(Self::XaddMaxlen);
        }
        if value.eq_ignore_ascii_case("integer-get") || value.eq_ignore_ascii_case("int-get") {
            return Some(Self::IntegerGet);
        }
        if value.eq_ignore_ascii_case("zrange-withscores")
            || value.eq_ignore_ascii_case("zrangewithscores")
        {
            return Some(Self::ZrangeWithscores);
        }
        if value.eq_ignore_ascii_case("lrange") {
            return Some(Self::Lrange);
        }
        if value.eq_ignore_ascii_case("hgetall") {
            return Some(Self::Hgetall);
        }
        if value.eq_ignore_ascii_case("smembers") {
            return Some(Self::Smembers);
        }
        if value.eq_ignore_ascii_case("dump") {
            return Some(Self::Dump);
        }
        None
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Get => "get",
            Self::Incr => "incr",
            Self::Lpush => "lpush",
            Self::Lpop => "lpop",
            Self::Hset => "hset",
            Self::Hget => "hget",
            Self::XaddMaxlen => "xadd-maxlen",
            Self::IntegerGet => "integer-get",
            Self::ZrangeWithscores => "zrange-withscores",
            Self::Lrange => "lrange",
            Self::Hgetall => "hgetall",
            Self::Smembers => "smembers",
            Self::Dump => "dump",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SloMode {
    CommandMix,
    TtlRegression,
    AofRegression,
    ReplLag,
}

impl SloMode {
    fn parse(value: &str) -> Option<Self> {
        if value.eq_ignore_ascii_case("command-mix") || value.eq_ignore_ascii_case("command_mix") {
            return Some(Self::CommandMix);
        }
        if value.eq_ignore_ascii_case("ttl-regression")
            || value.eq_ignore_ascii_case("ttl_regression")
            || value.eq_ignore_ascii_case("ttl")
        {
            return Some(Self::TtlRegression);
        }
        if value.eq_ignore_ascii_case("aof-regression")
            || value.eq_ignore_ascii_case("aof_regression")
            || value.eq_ignore_ascii_case("aof")
        {
            return Some(Self::AofRegression);
        }
        if value.eq_ignore_ascii_case("repl-lag")
            || value.eq_ignore_ascii_case("repl_lag")
            || value.eq_ignore_ascii_case("replication-lag")
        {
            return Some(Self::ReplLag);
        }
        None
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::CommandMix => "command-mix",
            Self::TtlRegression => "ttl-regression",
            Self::AofRegression => "aof-regression",
            Self::ReplLag => "repl-lag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandMixEntry {
    kind: CommandKind,
    weight: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandMixSpec {
    entries: Vec<CommandMixEntry>,
    total_weight: u64,
}

impl CommandMixSpec {
    fn parse(spec: &str) -> Result<Self, String> {
        let mut entries = Vec::new();
        let mut total_weight = 0u64;
        for part in spec.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (cmd_raw, weight_raw) = trimmed.split_once(':').ok_or_else(|| {
                format!("invalid `--command-mix` item `{trimmed}`: expected `<command>:<weight>`")
            })?;
            let kind = CommandKind::parse(cmd_raw.trim()).ok_or_else(|| {
                format!("unknown command in `--command-mix`: `{}`", cmd_raw.trim())
            })?;
            let weight = weight_raw.trim().parse::<u32>().map_err(|_| {
                format!(
                    "invalid weight for `{}`: `{}`",
                    cmd_raw.trim(),
                    weight_raw.trim()
                )
            })?;
            if weight == 0 {
                return Err(format!(
                    "weight for `{}` must be greater than zero",
                    cmd_raw.trim()
                ));
            }
            total_weight = total_weight.saturating_add(u64::from(weight));
            entries.push(CommandMixEntry { kind, weight });
        }
        if entries.is_empty() || total_weight == 0 {
            return Err("`--command-mix` must specify at least one weighted command".to_string());
        }
        Ok(Self {
            entries,
            total_weight,
        })
    }

    fn select(&self, rng: &mut Lcg) -> CommandKind {
        let mut pick = rng.next_u64() % self.total_weight;
        for entry in &self.entries {
            let w = u64::from(entry.weight);
            if pick < w {
                return entry.kind;
            }
            pick -= w;
        }
        self.entries[self.entries.len() - 1].kind
    }

    fn has_kind(&self, kind: CommandKind) -> bool {
        self.entries.iter().any(|entry| entry.kind == kind)
    }
}

#[derive(Debug, Clone)]
struct BenchmarkConfig {
    host: String,
    port: u16,
    clients: usize,
    client_threads: usize,
    requests: usize,
    pipeline: usize,
    keyspace: usize,
    datasize: usize,
    workload: Workload,
    read_percent: u8,
    db: usize,
    username: Option<String>,
    password: Option<String>,
    timeout_ms: u64,
    json_out: Option<PathBuf>,
    key_prefix: String,
    // Number of measured trials. CV is descriptive provenance only; the report's
    // bootstrap median CI is the uncertainty input consumed by comparison harnesses.
    trials: usize,
    slo_mode: Option<SloMode>,
    command_mix: CommandMixSpec,
    ttl_ms: u64,
    baseline_port: Option<u16>,
    replica_host: Option<String>,
    replica_port: Option<u16>,
    burst_size: usize,
}

impl Default for BenchmarkConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.to_string(),
            port: DEFAULT_PORT,
            clients: DEFAULT_CLIENTS,
            client_threads: DEFAULT_CLIENT_THREADS,
            requests: DEFAULT_REQUESTS,
            pipeline: DEFAULT_PIPELINE,
            keyspace: DEFAULT_KEYSPACE,
            datasize: DEFAULT_DATASIZE,
            workload: Workload::Set,
            read_percent: DEFAULT_READ_PERCENT,
            db: 0,
            username: None,
            password: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            json_out: None,
            key_prefix: default_key_prefix(),
            trials: 1,
            slo_mode: None,
            command_mix: CommandMixSpec::parse(DEFAULT_COMMAND_MIX)
                .expect("default command mix parses"),
            ttl_ms: DEFAULT_TTL_MS,
            baseline_port: None,
            replica_host: None,
            replica_port: None,
            burst_size: DEFAULT_BURST_SIZE,
        }
    }
}

fn resolve_client_threads(clients: usize, configured: usize) -> usize {
    let target = if configured == 0 {
        thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(4)
            .max(1)
    } else {
        configured
    };
    target.min(clients.max(1)).max(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadShard {
    thread_index: usize,
    first_client_index: usize,
    client_count: usize,
    requests_per_client: Vec<usize>,
}

fn distribute_clients_to_threads(
    clients: usize,
    requests: usize,
    client_threads: usize,
) -> Vec<ThreadShard> {
    let thread_count = resolve_client_threads(clients, client_threads);
    let base_clients = clients / thread_count;
    let extra_clients = clients % thread_count;
    let base_req = requests / clients;
    let extra_req = requests % clients;

    let mut shards = Vec::with_capacity(thread_count);
    let mut cursor = 0usize;
    for thread_index in 0..thread_count {
        let count = base_clients + usize::from(thread_index < extra_clients);
        let mut reqs = Vec::with_capacity(count);
        for offset in 0..count {
            let global_client = cursor + offset;
            reqs.push(base_req + usize::from(global_client < extra_req));
        }
        shards.push(ThreadShard {
            thread_index,
            first_client_index: cursor,
            client_count: count,
            requests_per_client: reqs,
        });
        cursor += count;
    }
    shards
}

impl BenchmarkConfig {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut index = 1usize;
        while index < args.len() {
            let flag = args[index].as_str();
            match flag {
                "--host" => {
                    cfg.host = next_arg(args, &mut index, flag)?;
                }
                "--port" => {
                    cfg.port = parse_u16(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--clients" => {
                    cfg.clients = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--client-threads" => {
                    cfg.client_threads = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--requests" => {
                    cfg.requests = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--pipeline" => {
                    cfg.pipeline = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--keyspace" => {
                    cfg.keyspace = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--datasize" => {
                    cfg.datasize = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--workload" => {
                    let value = next_arg(args, &mut index, flag)?;
                    cfg.workload = Workload::parse(&value)
                        .ok_or_else(|| format!("unsupported workload: {value}"))?;
                }
                "--read-percent" => {
                    cfg.read_percent = parse_u8(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--db" => {
                    cfg.db = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--username" => {
                    cfg.username = Some(next_arg(args, &mut index, flag)?);
                }
                "--password" => {
                    cfg.password = Some(next_arg(args, &mut index, flag)?);
                }
                "--timeout-ms" => {
                    cfg.timeout_ms = parse_u64(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--json-out" => {
                    cfg.json_out = Some(PathBuf::from(next_arg(args, &mut index, flag)?));
                }
                "--trials" => {
                    cfg.trials = parse_usize(&next_arg(args, &mut index, flag)?, flag)?.max(1);
                }
                "--key-prefix" => {
                    cfg.key_prefix = next_arg(args, &mut index, flag)?;
                }
                "--slo-mode" => {
                    let value = next_arg(args, &mut index, flag)?;
                    cfg.slo_mode = Some(
                        SloMode::parse(&value)
                            .ok_or_else(|| format!("unsupported `--slo-mode`: {value}"))?,
                    );
                }
                "--command-mix" => {
                    let value = next_arg(args, &mut index, flag)?;
                    cfg.command_mix = CommandMixSpec::parse(&value)?;
                }
                "--ttl-ms" => {
                    cfg.ttl_ms = parse_u64(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--baseline-port" => {
                    cfg.baseline_port = Some(parse_u16(&next_arg(args, &mut index, flag)?, flag)?);
                }
                "--replica-host" => {
                    cfg.replica_host = Some(next_arg(args, &mut index, flag)?);
                }
                "--replica-port" => {
                    cfg.replica_port = Some(parse_u16(&next_arg(args, &mut index, flag)?, flag)?);
                }
                "--burst-size" => {
                    cfg.burst_size = parse_usize(&next_arg(args, &mut index, flag)?, flag)?;
                }
                "--help" | "-h" => {
                    return Err(help_text());
                }
                other => {
                    return Err(format!("unknown flag: {other}\n\n{}", help_text()));
                }
            }
            index += 1;
        }

        if cfg.clients == 0 {
            return Err("`--clients` must be greater than zero".to_string());
        }
        if cfg.requests == 0 {
            return Err("`--requests` must be greater than zero".to_string());
        }
        if cfg.pipeline == 0 {
            return Err("`--pipeline` must be greater than zero".to_string());
        }
        if cfg.keyspace == 0 {
            return Err("`--keyspace` must be greater than zero".to_string());
        }
        if cfg.read_percent > 100 {
            return Err("`--read-percent` must be between 0 and 100".to_string());
        }
        if cfg.username.is_some() && cfg.password.is_none() {
            return Err("`--username` requires `--password`".to_string());
        }
        if cfg.ttl_ms == 0 {
            return Err("`--ttl-ms` must be greater than zero".to_string());
        }
        if cfg.burst_size == 0 {
            return Err("`--burst-size` must be greater than zero".to_string());
        }
        if cfg.slo_mode == Some(SloMode::ReplLag) && cfg.replica_port.is_none() {
            return Err("`--slo-mode repl-lag` requires `--replica-port <PORT>`".to_string());
        }

        Ok(cfg)
    }
}

#[derive(Debug, Clone, Serialize)]
struct AaNullRatio {
    sample_count: usize,
    ratio_median: f64,
    ci95_low: f64,
    ci95_high: f64,
    within_2pct_band: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CommandFamilyAttribution {
    command: String,
    count: u64,
    share_pct: f64,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
    mean_us: f64,
    total_latency_us: u64,
    cost_times_frequency_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
struct SloReport {
    slo_mode: String,
    spec_slo_id: String,
    threshold_desc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_p95_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    treatment_p95_us: Option<u64>,
    observed_metric: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    threshold_limit: Option<f64>,
    passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline_aa_null: Option<AaNullRatio>,
    #[serde(skip_serializing_if = "Option::is_none")]
    treatment_aa_null: Option<AaNullRatio>,
}

#[derive(Debug, Clone, Serialize)]
struct BenchmarkReport {
    schema_version: &'static str,
    harness_elf_sha256: String,
    generated_at_ms: u64,
    host: String,
    port: u16,
    workload: String,
    clients: usize,
    client_threads: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_cpu_pct: Option<f64>,
    requests: usize,
    pipeline: usize,
    keyspace: usize,
    datasize: usize,
    read_percent: u8,
    db: usize,
    key_prefix: String,
    total_time_ms: u64,
    ops_per_sec: f64,
    // Median ops/sec is reported above. CV remains provenance only: accept/reject
    // decisions require a same-invocation A/A null and the bootstrap median CI.
    trials: usize,
    cv_pct: f64,
    cv_used_as_provenance_only: bool,
    bootstrap_resamples: usize,
    ops_per_sec_ci95_low: f64,
    ops_per_sec_ci95_high: f64,
    ops_per_sec_samples: Vec<f64>,
    dual_aa_null: AaNullRatio,
    bytes_sent: u64,
    bytes_received: u64,
    latency_us: LatencySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    command_mix_attribution: Option<Vec<CommandFamilyAttribution>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slo_report: Option<SloReport>,
}

#[derive(Debug, Clone, Serialize)]
struct LatencySummary {
    min: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    p999: u64,
    max: u64,
    mean: f64,
    samples: u64,
}

#[derive(Debug)]
struct CommandStatAccumulator {
    count: u64,
    total_latency_us: u64,
    histogram: Histogram<u64>,
}

impl CommandStatAccumulator {
    fn new() -> Result<Self, String> {
        Ok(Self {
            count: 0,
            total_latency_us: 0,
            histogram: Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3)
                .map_err(|err| format!("failed to allocate command histogram: {err}"))?,
        })
    }

    fn record(&mut self, latency_us: u64) -> Result<(), String> {
        self.count = self.count.saturating_add(1);
        self.total_latency_us = self.total_latency_us.saturating_add(latency_us);
        self.histogram
            .record(latency_us)
            .map_err(|err| format!("failed to record command latency {latency_us}us: {err}"))
    }

    fn merge(&mut self, other: &Self) -> Result<(), String> {
        self.count = self.count.saturating_add(other.count);
        self.total_latency_us = self.total_latency_us.saturating_add(other.total_latency_us);
        self.histogram
            .add(&other.histogram)
            .map_err(|err| format!("failed to merge command histogram: {err}"))
    }
}

#[derive(Debug)]
struct WorkerResult {
    histogram: Histogram<u64>,
    bytes_sent: u64,
    bytes_received: u64,
    per_command: HashMap<CommandKind, CommandStatAccumulator>,
}

#[derive(Debug, Clone, Copy)]
struct ResponseExpectation {
    kind: ExpectationKind,
}

#[derive(Debug, Clone, Copy)]
enum ExpectationKind {
    SimpleOk,
    Integer,
    NonError,
}

impl ResponseExpectation {
    const OK: Self = Self {
        kind: ExpectationKind::SimpleOk,
    };
    const INTEGER: Self = Self {
        kind: ExpectationKind::Integer,
    };
    const NON_ERROR: Self = Self {
        kind: ExpectationKind::NonError,
    };

    fn validate(self, frame: &RespFrame) -> Result<(), String> {
        match self.kind {
            ExpectationKind::SimpleOk => match frame {
                RespFrame::SimpleString(value) if value.eq_ignore_ascii_case("OK") => Ok(()),
                RespFrame::Error(value) => Err(format!("server returned error: {value}")),
                other => Err(format!("expected +OK response, got {other:?}")),
            },
            ExpectationKind::Integer => match frame {
                RespFrame::Integer(_) => Ok(()),
                RespFrame::Error(value) => Err(format!("server returned error: {value}")),
                other => Err(format!("expected integer response, got {other:?}")),
            },
            ExpectationKind::NonError => match frame {
                RespFrame::Error(value) => Err(format!("server returned error: {value}")),
                _ => Ok(()),
            },
        }
    }
}

#[derive(Debug)]
struct PreparedCommand {
    frame: RespFrame,
    expectation: ResponseExpectation,
}

#[derive(Debug)]
struct PendingCommand {
    sent_at: Instant,
    expectation: ResponseExpectation,
    kind: Option<CommandKind>,
}

#[derive(Debug)]
struct BenchmarkClient {
    stream: TcpStream,
    read_buf: ReadBuffer,
    bytes_sent: u64,
    bytes_received: u64,
}

impl BenchmarkClient {
    fn connect(config: &BenchmarkConfig) -> Result<Self, String> {
        Self::connect_endpoint(&config.host, config.port, config)
    }

    fn connect_endpoint(host: &str, port: u16, config: &BenchmarkConfig) -> Result<Self, String> {
        let address = format!("{host}:{port}");
        let stream = TcpStream::connect(&address)
            .map_err(|err| format!("failed to connect to {address}: {err}"))?;
        stream
            .set_nodelay(true)
            .map_err(|err| format!("failed to enable TCP_NODELAY: {err}"))?;
        stream
            .set_read_timeout(Some(Duration::from_millis(config.timeout_ms)))
            .map_err(|err| format!("failed to set read timeout: {err}"))?;
        stream
            .set_write_timeout(Some(Duration::from_millis(config.timeout_ms)))
            .map_err(|err| format!("failed to set write timeout: {err}"))?;
        let mut client = Self {
            stream,
            read_buf: ReadBuffer::new(),
            bytes_sent: 0,
            bytes_received: 0,
        };

        if let Some(password) = &config.password {
            let mut auth_argv = vec![b"AUTH".to_vec()];
            if let Some(username) = &config.username {
                auth_argv.push(username.as_bytes().to_vec());
            }
            auth_argv.push(password.as_bytes().to_vec());
            let auth = PreparedCommand {
                frame: argv_frame(auth_argv),
                expectation: ResponseExpectation::OK,
            };
            client.run_batch(std::iter::once(&auth), None)?;
        }

        if config.db != 0 {
            let select = PreparedCommand {
                frame: argv_frame(vec![b"SELECT".to_vec(), config.db.to_string().into_bytes()]),
                expectation: ResponseExpectation::OK,
            };
            client.run_batch(std::iter::once(&select), None)?;
        }

        client.bytes_sent = 0;
        client.bytes_received = 0;

        Ok(client)
    }

    fn into_mio_stream(self) -> Result<(MioTcpStream, ReadBuffer), String> {
        self.stream
            .set_nonblocking(true)
            .map_err(|err| format!("failed to enable nonblocking mode: {err}"))?;
        Ok((MioTcpStream::from_std(self.stream), self.read_buf))
    }

    fn send_command_frame(&mut self, argv: Vec<Vec<u8>>) -> Result<RespFrame, String> {
        let encoded = argv_frame(argv).to_bytes();
        self.stream
            .write_all(&encoded)
            .map_err(|err| format!("failed to write command frame: {err}"))?;
        self.bytes_sent = self
            .bytes_sent
            .saturating_add(u64::try_from(encoded.len()).unwrap_or(u64::MAX));
        self.read_frame()
    }

    fn run_batch<'a, I>(
        &mut self,
        commands: I,
        mut histogram: Option<&mut Histogram<u64>>,
    ) -> Result<(), String>
    where
        I: IntoIterator<Item = &'a PreparedCommand>,
    {
        let commands: Vec<&PreparedCommand> = commands.into_iter().collect();
        if commands.is_empty() {
            return Ok(());
        }

        let mut encoded = Vec::new();
        let mut pending = VecDeque::with_capacity(commands.len());
        for command in commands {
            pending.push_back(PendingCommand {
                sent_at: Instant::now(),
                expectation: command.expectation,
                kind: None,
            });
            encoded.extend_from_slice(&command.frame.to_bytes());
        }
        self.stream
            .write_all(&encoded)
            .map_err(|err| format!("failed to write request batch: {err}"))?;
        self.bytes_sent = self
            .bytes_sent
            .saturating_add(u64::try_from(encoded.len()).unwrap_or(u64::MAX));

        while let Some(pending_command) = pending.pop_front() {
            let frame = self.read_frame()?;
            pending_command.expectation.validate(&frame)?;
            if let Some(inner) = histogram.as_deref_mut() {
                let latency_us =
                    u64::try_from(pending_command.sent_at.elapsed().as_micros().max(1))
                        .unwrap_or(HISTOGRAM_MAX_US)
                        .min(HISTOGRAM_MAX_US);
                inner
                    .record(latency_us)
                    .map_err(|err| format!("failed to record latency {latency_us}us: {err}"))?;
            }
        }

        Ok(())
    }

    fn read_frame(&mut self) -> Result<RespFrame, String> {
        loop {
            if let Some(frame) = self.read_buf.try_parse_frame()? {
                return Ok(frame);
            }

            let mut chunk = [0u8; 8192];
            let read = self
                .stream
                .read(&mut chunk)
                .map_err(|err| format!("failed to read response bytes: {err}"))?;
            if read == 0 {
                return Err("connection closed while waiting for server response".to_string());
            }
            self.bytes_received = self
                .bytes_received
                .saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
            self.read_buf.push(&chunk[..read]);
        }
    }
}

#[derive(Debug, Default)]
struct ReadBuffer {
    data: Vec<u8>,
    start: usize,
}

impl ReadBuffer {
    fn new() -> Self {
        Self {
            data: Vec::with_capacity(8192),
            start: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }

    fn try_parse_frame(&mut self) -> Result<Option<RespFrame>, String> {
        if self.start >= self.data.len() {
            self.data.clear();
            self.start = 0;
            return Ok(None);
        }

        match parse_frame(&self.data[self.start..]) {
            Ok(parsed) => {
                self.start += parsed.consumed;
                let frame = parsed.frame;
                if self.start == self.data.len() {
                    self.data.clear();
                    self.start = 0;
                } else if self.start > 64 * 1024 {
                    self.data.drain(..self.start);
                    self.start = 0;
                }
                Ok(Some(frame))
            }
            Err(fr_protocol::RespParseError::Incomplete) => Ok(None),
            Err(err) => Err(format!("failed to parse server response: {err}")),
        }
    }
}

#[derive(Debug, Clone)]
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self { state: seed | 1 }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state
    }

    fn pick_index(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        let upper_u64 = u64::try_from(upper).unwrap_or(u64::MAX);
        usize::try_from(self.next_u64() % upper_u64).unwrap_or(0)
    }

    fn pick_percent(&mut self) -> u8 {
        u8::try_from(self.next_u64() % 100).unwrap_or(0)
    }
}

fn main() -> ExitCode {
    let harness_elf_sha256 = match harness_elf_sha256() {
        Ok(sha256) => sha256,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    println!("BENCH_ELF_SHA256 arms=single-target sha256={harness_elf_sha256}");

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{}", help_text());
        return ExitCode::SUCCESS;
    }

    let config = match BenchmarkConfig::parse(&args) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };

    match run(&config, harness_elf_sha256) {
        Ok(report) => {
            print_summary(&report);
            if let Some(path) = &config.json_out
                && let Err(err) = write_report(path, &report)
            {
                eprintln!("{err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

struct TrialResult {
    ops_per_sec: f64,
    aggregate: Histogram<u64>,
    bytes_sent: u64,
    bytes_received: u64,
    total_time_ms: u64,
    client_cpu_pct: Option<f64>,
    per_command: HashMap<CommandKind, CommandStatAccumulator>,
}

#[derive(Debug, Clone)]
enum TrialMode {
    Standard,
    CommandMix(CommandMixSpec),
    TtlSweep { ttl_ms: u64 },
}

fn read_self_cpu_seconds() -> Option<f64> {
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // After ')': index 0 is state (field 3), utime is field 14 (index 11), stime is field 15 (index 12).
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    // Linux USER_HZ is 100 ticks/sec on standard x86_64/arm64 kernels.
    Some((utime.saturating_add(stime)) as f64 / 100.0)
}

fn compute_aa_null_ratio_ci(samples: &[f64]) -> AaNullRatio {
    if samples.len() < 3 {
        return AaNullRatio {
            sample_count: samples.len(),
            ratio_median: 1.0,
            ci95_low: 1.0,
            ci95_high: 1.0,
            within_2pct_band: false,
        };
    }
    let mut even = Vec::with_capacity(samples.len().div_ceil(2));
    let mut odd = Vec::with_capacity(samples.len() / 2);
    for (idx, &val) in samples.iter().enumerate() {
        if idx % 2 == 0 {
            even.push(val);
        } else {
            odd.push(val);
        }
    }
    let mut even_sorted = even.clone();
    let mut odd_sorted = odd.clone();
    let even_med = median(&mut even_sorted);
    let odd_med = median(&mut odd_sorted);
    let ratio_median = if even_med > 0.0 {
        odd_med / even_med
    } else {
        1.0
    };

    let mut state = 0xa076_1d64_78bd_642f_u64;
    for &sample in samples {
        state ^= sample.to_bits().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        state = state.rotate_left(13);
    }
    let mut scratch_even = vec![0.0; even.len()];
    let mut scratch_odd = vec![0.0; odd.len()];
    let mut ratios = Vec::with_capacity(BOOTSTRAP_RESAMPLES);
    for _ in 0..BOOTSTRAP_RESAMPLES {
        for slot in &mut scratch_even {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let draw = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
            *slot = even[(draw as usize) % even.len()];
        }
        for slot in &mut scratch_odd {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let draw = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
            *slot = odd[(draw as usize) % odd.len()];
        }
        let em = median(&mut scratch_even);
        let om = median(&mut scratch_odd);
        ratios.push(if em > 0.0 { om / em } else { 1.0 });
    }
    ratios.sort_by(f64::total_cmp);
    let ci95_low = percentile(&ratios, 0.025);
    let ci95_high = percentile(&ratios, 0.975);
    AaNullRatio {
        sample_count: samples.len(),
        ratio_median,
        ci95_low,
        ci95_high,
        within_2pct_band: (0.98..=1.02).contains(&ratio_median)
            && (0.96..=1.04).contains(&ci95_low)
            && (0.96..=1.04).contains(&ci95_high),
    }
}

fn build_command_mix_attribution(
    per_command: &HashMap<CommandKind, CommandStatAccumulator>,
) -> Vec<CommandFamilyAttribution> {
    let total_count: u64 = per_command.values().map(|s| s.count).sum();
    let total_latency: u64 = per_command.values().map(|s| s.total_latency_us).sum();
    let mut out: Vec<CommandFamilyAttribution> = per_command
        .iter()
        .filter(|(_, acc)| acc.count > 0)
        .map(|(kind, acc)| {
            let share_pct = if total_count > 0 {
                (acc.count as f64 / total_count as f64) * 100.0
            } else {
                0.0
            };
            let cost_times_frequency_pct = if total_latency > 0 {
                (acc.total_latency_us as f64 / total_latency as f64) * 100.0
            } else {
                0.0
            };
            CommandFamilyAttribution {
                command: kind.as_str().to_string(),
                count: acc.count,
                share_pct,
                p50_us: acc.histogram.value_at_quantile(0.50),
                p95_us: acc.histogram.value_at_quantile(0.95),
                p99_us: acc.histogram.value_at_quantile(0.99),
                mean_us: acc.histogram.mean(),
                total_latency_us: acc.total_latency_us,
                cost_times_frequency_pct,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.cost_times_frequency_pct
            .total_cmp(&a.cost_times_frequency_pct)
            .then_with(|| a.command.cmp(&b.command))
    });
    out
}

fn merge_per_command_stats(
    dest: &mut HashMap<CommandKind, CommandStatAccumulator>,
    src: &HashMap<CommandKind, CommandStatAccumulator>,
) -> Result<(), String> {
    for (&kind, acc) in src {
        if let Some(existing) = dest.get_mut(&kind) {
            existing.merge(acc)?;
        } else {
            let mut fresh = CommandStatAccumulator::new()?;
            fresh.merge(acc)?;
            dest.insert(kind, fresh);
        }
    }
    Ok(())
}

fn latency_summary_from_histogram(aggregate: &Histogram<u64>) -> LatencySummary {
    LatencySummary {
        min: aggregate.min(),
        p50: aggregate.value_at_quantile(0.50),
        p95: aggregate.value_at_quantile(0.95),
        p99: aggregate.value_at_quantile(0.99),
        p999: aggregate.value_at_quantile(0.999),
        max: aggregate.max(),
        mean: aggregate.mean(),
        samples: aggregate.len(),
    }
}

fn regression_pct(baseline_p95_us: u64, treatment_p95_us: u64) -> f64 {
    if baseline_p95_us == 0 {
        return 0.0;
    }
    ((treatment_p95_us as f64 - baseline_p95_us as f64) / baseline_p95_us as f64) * 100.0
}

fn repl_lag_within_slo(p95_ms: f64) -> bool {
    p95_ms <= SLO_REPL_LAG_MAX_P95_MS
}

/// Run-to-run coefficient of variation as a percentage of the mean (sample stddev /
/// mean * 100). This is reported as provenance and is never a verdict threshold.
fn coefficient_of_variation_pct(samples: &[f64]) -> f64 {
    if samples.len() < 2 {
        return 0.0;
    }
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    if mean == 0.0 {
        return 0.0;
    }
    let variance = samples
        .iter()
        .map(|x| {
            let d = x - mean;
            d * d
        })
        .sum::<f64>()
        / (samples.len() as f64 - 1.0);
    variance.sqrt() / mean * 100.0
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    let middle = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        (samples[middle - 1] + samples[middle]) / 2.0
    } else {
        samples[middle]
    }
}

fn percentile(sorted: &[f64], percentile: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * percentile).round() as usize]
}

/// Deterministic percentile-bootstrap CI for the sample median. A comparison
/// harness must combine this with its same-invocation A/A null before deciding.
fn bootstrap_median_ci(samples: &[f64]) -> (f64, f64) {
    debug_assert!(!samples.is_empty());
    if samples.len() == 1 {
        return (samples[0], samples[0]);
    }

    let mut state = 0x5eed_f00d_cafe_babe_u64;
    for sample in samples {
        state ^= sample.to_bits().wrapping_mul(0x9e37_79b9_7f4a_7c15);
        state = state.rotate_left(17);
    }
    let mut scratch = vec![0.0; samples.len()];
    let mut medians = Vec::with_capacity(BOOTSTRAP_RESAMPLES);
    for _ in 0..BOOTSTRAP_RESAMPLES {
        for value in &mut scratch {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let draw = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
            *value = samples[(draw as usize) % samples.len()];
        }
        medians.push(median(&mut scratch));
    }
    medians.sort_by(f64::total_cmp);
    (percentile(&medians, 0.025), percentile(&medians, 0.975))
}

fn harness_elf_sha256() -> Result<String, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("resolve harness ELF: {error}"))?;
    let output = Command::new("sha256sum")
        .arg(&executable)
        .output()
        .map_err(|error| format!("hash harness ELF {}: {error}", executable.display()))?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum failed for {}: {}",
            executable.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "sha256sum emitted no harness ELF digest".to_string())
}

/// One measured trial: spawn `client_threads` mio-multiplexed worker threads, merge their
/// latency histograms + command-family attribution, and compute ops/sec + client CPU%.
fn run_one_trial_with_mode(
    config: &BenchmarkConfig,
    target_host: &str,
    target_port: u16,
    mode: &TrialMode,
    trial_seed_salt: u64,
) -> Result<TrialResult, String> {
    let shards =
        distribute_clients_to_threads(config.clients, config.requests, config.client_threads);
    let template = make_value(config.datasize);
    let cpu_before = read_self_cpu_seconds();
    let start = Instant::now();
    let mut handles = Vec::with_capacity(shards.len());

    for shard in shards {
        let cfg = config.clone();
        let host = target_host.to_string();
        let value_template = template.clone();
        let worker_mode = mode.clone();
        handles.push(thread::spawn(move || {
            run_mio_worker_thread(
                &cfg,
                &host,
                target_port,
                &shard,
                value_template,
                &worker_mode,
                trial_seed_salt,
            )
        }));
    }

    let mut aggregate = Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3)
        .map_err(|err| format!("failed to allocate latency histogram: {err}"))?;
    let mut bytes_sent = 0u64;
    let mut bytes_received = 0u64;
    let mut per_command: HashMap<CommandKind, CommandStatAccumulator> = HashMap::new();

    for handle in handles {
        let worker = handle
            .join()
            .map_err(|_| "benchmark worker thread panicked".to_string())??;
        aggregate
            .add(&worker.histogram)
            .map_err(|err| format!("failed to merge histogram: {err}"))?;
        bytes_sent = bytes_sent.saturating_add(worker.bytes_sent);
        bytes_received = bytes_received.saturating_add(worker.bytes_received);
        merge_per_command_stats(&mut per_command, &worker.per_command)?;
    }

    let total_time = start.elapsed();
    let cpu_after = read_self_cpu_seconds();
    let client_cpu_pct = match (cpu_before, cpu_after) {
        (Some(before), Some(after)) if total_time.as_secs_f64() > 0.0 => {
            Some(((after - before).max(0.0) / total_time.as_secs_f64()) * 100.0)
        }
        _ => None,
    };
    let total_time_ms = u64::try_from(total_time.as_millis()).unwrap_or(u64::MAX);
    let ops_per_sec = if total_time.as_secs_f64() == 0.0 {
        config.requests as f64
    } else {
        config.requests as f64 / total_time.as_secs_f64()
    };

    Ok(TrialResult {
        ops_per_sec,
        aggregate,
        bytes_sent,
        bytes_received,
        total_time_ms,
        client_cpu_pct,
        per_command,
    })
}

fn select_median_trial(results: &[TrialResult]) -> &TrialResult {
    let mut order: Vec<usize> = (0..results.len()).collect();
    order.sort_by(|&a, &b| {
        results[a]
            .ops_per_sec
            .partial_cmp(&results[b].ops_per_sec)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    &results[order[order.len() / 2]]
}

fn run(config: &BenchmarkConfig, harness_elf_sha256: String) -> Result<BenchmarkReport, String> {
    if let Some(mode) = config.slo_mode {
        return match mode {
            SloMode::CommandMix => run_slo_command_mix(config, harness_elf_sha256),
            SloMode::TtlRegression => run_slo_ttl_regression(config, harness_elf_sha256),
            SloMode::AofRegression => run_slo_aof_regression(config, harness_elf_sha256),
            SloMode::ReplLag => run_slo_repl_lag(config, harness_elf_sha256),
        };
    }

    prepare_workload(config)?;

    let trials = config.trials.max(1);
    let mut results: Vec<TrialResult> = Vec::with_capacity(trials);
    for trial_idx in 0..trials {
        results.push(run_one_trial_with_mode(
            config,
            &config.host,
            config.port,
            &TrialMode::Standard,
            trial_idx as u64,
        )?);
    }

    let ops_per_sec_samples: Vec<f64> = results.iter().map(|r| r.ops_per_sec).collect();
    let cv_pct = coefficient_of_variation_pct(&ops_per_sec_samples);
    let (ops_per_sec_ci95_low, ops_per_sec_ci95_high) = bootstrap_median_ci(&ops_per_sec_samples);
    let dual_aa_null = compute_aa_null_ratio_ci(&ops_per_sec_samples);
    let median = select_median_trial(&results);
    let attribution = build_command_mix_attribution(&median.per_command);

    Ok(BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        harness_elf_sha256,
        generated_at_ms: unix_time_ms(),
        host: config.host.clone(),
        port: config.port,
        workload: config.workload.as_str().to_string(),
        clients: config.clients,
        client_threads: resolve_client_threads(config.clients, config.client_threads),
        client_cpu_pct: median.client_cpu_pct,
        requests: config.requests,
        pipeline: config.pipeline,
        keyspace: config.keyspace,
        datasize: config.datasize,
        read_percent: config.read_percent,
        db: config.db,
        key_prefix: config.key_prefix.clone(),
        total_time_ms: median.total_time_ms,
        ops_per_sec: median.ops_per_sec,
        trials,
        cv_pct,
        cv_used_as_provenance_only: true,
        bootstrap_resamples: BOOTSTRAP_RESAMPLES,
        ops_per_sec_ci95_low,
        ops_per_sec_ci95_high,
        ops_per_sec_samples,
        dual_aa_null,
        bytes_sent: median.bytes_sent,
        bytes_received: median.bytes_received,
        latency_us: latency_summary_from_histogram(&median.aggregate),
        command_mix_attribution: (!attribution.is_empty()).then_some(attribution),
        slo_report: None,
    })
}

fn prepare_command_mix_workload(config: &BenchmarkConfig) -> Result<(), String> {
    let mut client = BenchmarkClient::connect(config)?;
    let value = make_value(config.datasize);
    let mut batch = Vec::with_capacity(config.pipeline.min(256));

    if config.command_mix.has_kind(CommandKind::Get) {
        for key_index in 0..config.keyspace {
            batch.push(build_command(
                config,
                CommandKind::Set,
                key_index,
                &value,
                None,
            ));
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::Hget) {
        for key_index in 0..config.keyspace {
            batch.push(build_command(
                config,
                CommandKind::Hset,
                key_index,
                &value,
                None,
            ));
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::Hgetall) {
        for key_index in 0..config.keyspace {
            let key = benchmark_key(&config.key_prefix, CommandKind::Hgetall, key_index);
            let mut argv = Vec::with_capacity(2 + HASH_BENCH_FIELDS * 2);
            argv.push(b"HSET".to_vec());
            argv.push(key);
            for fld in 0..HASH_BENCH_FIELDS {
                argv.push(format!("f{fld}").into_bytes());
                argv.push(value_for_list_item(&value, fld));
            }
            batch.push(PreparedCommand {
                frame: argv_frame(argv),
                expectation: ResponseExpectation::INTEGER,
            });
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::IntegerGet) {
        for key_index in 0..config.keyspace {
            let key = benchmark_key(&config.key_prefix, CommandKind::IntegerGet, key_index);
            let v = i64::try_from(key_index)
                .map_or(i64::MAX, |i| i.saturating_add(1))
                .to_string()
                .into_bytes();
            batch.push(PreparedCommand {
                frame: argv_frame(vec![b"INCRBY".to_vec(), key, v]),
                expectation: ResponseExpectation::INTEGER,
            });
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::Lpop)
        || config.command_mix.has_kind(CommandKind::Lrange)
    {
        let per_key = if config.command_mix.has_kind(CommandKind::Lpop) {
            list_prefill_per_key(config.requests, config.keyspace, config.pipeline)
                .max(LIST_BENCH_ELEMENTS)
        } else {
            LIST_BENCH_ELEMENTS
        };
        for key_index in 0..config.keyspace {
            for item_index in 0..per_key {
                let list_value = value_for_list_item(&value, item_index);
                batch.push(build_command(
                    config,
                    CommandKind::Lpush,
                    key_index,
                    &list_value,
                    None,
                ));
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
    }
    if config.command_mix.has_kind(CommandKind::ZrangeWithscores) {
        for key_index in 0..config.keyspace {
            let key = benchmark_key(&config.key_prefix, CommandKind::ZrangeWithscores, key_index);
            let mut argv = Vec::with_capacity(2 + ZSET_BENCH_MEMBERS * 2);
            argv.push(b"ZADD".to_vec());
            argv.push(key);
            for m in 0..ZSET_BENCH_MEMBERS {
                argv.push(m.to_string().into_bytes());
                argv.push(format!("m{m}").into_bytes());
            }
            batch.push(PreparedCommand {
                frame: argv_frame(argv),
                expectation: ResponseExpectation::INTEGER,
            });
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::Smembers) {
        for key_index in 0..config.keyspace {
            let key = benchmark_key(&config.key_prefix, CommandKind::Smembers, key_index);
            let mut argv = Vec::with_capacity(2 + SET_BENCH_MEMBERS);
            argv.push(b"SADD".to_vec());
            argv.push(key);
            for m in 0..SET_BENCH_MEMBERS {
                argv.push(format!("m{m}").into_bytes());
            }
            batch.push(PreparedCommand {
                frame: argv_frame(argv),
                expectation: ResponseExpectation::INTEGER,
            });
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if config.command_mix.has_kind(CommandKind::Dump) {
        for key_index in 0..config.keyspace {
            let key = benchmark_key(&config.key_prefix, CommandKind::Dump, key_index);
            let mut argv = Vec::with_capacity(2 + ZSET_BENCH_MEMBERS * 2);
            argv.push(b"ZADD".to_vec());
            argv.push(key);
            for m in 0..ZSET_BENCH_MEMBERS {
                argv.push(m.to_string().into_bytes());
                argv.push(format!("m{m}").into_bytes());
            }
            batch.push(PreparedCommand {
                frame: argv_frame(argv),
                expectation: ResponseExpectation::INTEGER,
            });
            flush_prepare_batch(&mut client, &mut batch)?;
        }
    }
    if !batch.is_empty() {
        client.run_batch(batch.iter(), None)?;
    }
    Ok(())
}

fn run_slo_command_mix(
    config: &BenchmarkConfig,
    harness_elf_sha256: String,
) -> Result<BenchmarkReport, String> {
    prepare_command_mix_workload(config)?;
    let trials = config.trials.max(2);
    let mode = TrialMode::CommandMix(config.command_mix.clone());
    let mut results = Vec::with_capacity(trials);
    for trial_idx in 0..trials {
        results.push(run_one_trial_with_mode(
            config,
            &config.host,
            config.port,
            &mode,
            trial_idx as u64,
        )?);
    }
    let ops_per_sec_samples: Vec<f64> = results.iter().map(|r| r.ops_per_sec).collect();
    let cv_pct = coefficient_of_variation_pct(&ops_per_sec_samples);
    let (ops_per_sec_ci95_low, ops_per_sec_ci95_high) = bootstrap_median_ci(&ops_per_sec_samples);
    let dual_aa_null = compute_aa_null_ratio_ci(&ops_per_sec_samples);
    let median = select_median_trial(&results);
    let attribution = build_command_mix_attribution(&median.per_command);
    let slo_report = SloReport {
        slo_mode: SloMode::CommandMix.as_str().to_string(),
        spec_slo_id: "SLO-3/g3z6n".to_string(),
        threshold_desc: "weighted mixed-command throughput & cost-times-frequency attribution"
            .to_string(),
        baseline_p95_us: None,
        treatment_p95_us: Some(median.aggregate.value_at_quantile(0.95)),
        observed_metric: median.ops_per_sec,
        threshold_limit: None,
        passed: !attribution.is_empty() && median.ops_per_sec > 0.0,
        baseline_aa_null: Some(dual_aa_null.clone()),
        treatment_aa_null: None,
    };

    Ok(BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        harness_elf_sha256,
        generated_at_ms: unix_time_ms(),
        host: config.host.clone(),
        port: config.port,
        workload: "slo:command-mix".to_string(),
        clients: config.clients,
        client_threads: resolve_client_threads(config.clients, config.client_threads),
        client_cpu_pct: median.client_cpu_pct,
        requests: config.requests,
        pipeline: config.pipeline,
        keyspace: config.keyspace,
        datasize: config.datasize,
        read_percent: config.read_percent,
        db: config.db,
        key_prefix: config.key_prefix.clone(),
        total_time_ms: median.total_time_ms,
        ops_per_sec: median.ops_per_sec,
        trials,
        cv_pct,
        cv_used_as_provenance_only: true,
        bootstrap_resamples: BOOTSTRAP_RESAMPLES,
        ops_per_sec_ci95_low,
        ops_per_sec_ci95_high,
        ops_per_sec_samples,
        dual_aa_null,
        bytes_sent: median.bytes_sent,
        bytes_received: median.bytes_received,
        latency_us: latency_summary_from_histogram(&median.aggregate),
        command_mix_attribution: Some(attribution),
        slo_report: Some(slo_report),
    })
}

fn prepare_ttl_arm_keys(
    config: &BenchmarkConfig,
    prefix: &str,
    ttl_ms: Option<u64>,
) -> Result<(), String> {
    let mut client = BenchmarkClient::connect(config)?;
    let value = make_value(config.datasize);
    let mut batch = Vec::with_capacity(config.pipeline.min(256));
    for key_index in 0..config.keyspace {
        let key = format!("{prefix}:string:{key_index}").into_bytes();
        let mut argv = vec![b"SET".to_vec(), key, value.clone()];
        if let Some(base_ttl) = ttl_ms {
            let staggered = base_ttl.saturating_add((key_index as u64) % base_ttl.max(1));
            argv.push(b"PX".to_vec());
            argv.push(staggered.to_string().into_bytes());
        }
        batch.push(PreparedCommand {
            frame: argv_frame(argv),
            expectation: ResponseExpectation::OK,
        });
        flush_prepare_batch(&mut client, &mut batch)?;
    }
    if !batch.is_empty() {
        client.run_batch(batch.iter(), None)?;
    }
    Ok(())
}

fn run_slo_ttl_regression(
    config: &BenchmarkConfig,
    harness_elf_sha256: String,
) -> Result<BenchmarkReport, String> {
    let trials = config.trials.max(2);
    let mut baseline_cfg = config.clone();
    baseline_cfg.workload = Workload::Mixed;
    baseline_cfg.key_prefix = format!("{}:nottl", config.key_prefix);
    let mut ttl_cfg = config.clone();
    ttl_cfg.workload = Workload::Mixed;
    ttl_cfg.key_prefix = format!("{}:ttl", config.key_prefix);

    prepare_ttl_arm_keys(&baseline_cfg, &baseline_cfg.key_prefix, None)?;

    let mut baseline_results = Vec::with_capacity(trials);
    let mut ttl_results = Vec::with_capacity(trials);
    for trial_idx in 0..trials {
        // Interleave control and TTL-bearing arms to cancel host drift.
        baseline_results.push(run_one_trial_with_mode(
            &baseline_cfg,
            &baseline_cfg.host,
            baseline_cfg.port,
            &TrialMode::Standard,
            trial_idx as u64,
        )?);
        prepare_ttl_arm_keys(&ttl_cfg, &ttl_cfg.key_prefix, Some(config.ttl_ms))?;
        ttl_results.push(run_one_trial_with_mode(
            &ttl_cfg,
            &ttl_cfg.host,
            ttl_cfg.port,
            &TrialMode::TtlSweep {
                ttl_ms: config.ttl_ms,
            },
            trial_idx as u64 + 10_000,
        )?);
    }

    let baseline_ops: Vec<f64> = baseline_results.iter().map(|r| r.ops_per_sec).collect();
    let ttl_ops: Vec<f64> = ttl_results.iter().map(|r| r.ops_per_sec).collect();
    let baseline_aa_null = compute_aa_null_ratio_ci(&baseline_ops);
    let treatment_aa_null = compute_aa_null_ratio_ci(&ttl_ops);
    let baseline_med = select_median_trial(&baseline_results);
    let ttl_med = select_median_trial(&ttl_results);
    let baseline_p95_us = baseline_med.aggregate.value_at_quantile(0.95);
    let treatment_p95_us = ttl_med.aggregate.value_at_quantile(0.95);
    let reg_pct = regression_pct(baseline_p95_us, treatment_p95_us);
    let passed = reg_pct <= SLO_TTL_MAX_REGRESSION_PCT;

    let cv_pct = coefficient_of_variation_pct(&ttl_ops);
    let (ops_per_sec_ci95_low, ops_per_sec_ci95_high) = bootstrap_median_ci(&ttl_ops);
    let attribution = build_command_mix_attribution(&ttl_med.per_command);

    Ok(BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        harness_elf_sha256,
        generated_at_ms: unix_time_ms(),
        host: config.host.clone(),
        port: config.port,
        workload: "slo:ttl-regression".to_string(),
        clients: config.clients,
        client_threads: resolve_client_threads(config.clients, config.client_threads),
        client_cpu_pct: ttl_med.client_cpu_pct,
        requests: config.requests,
        pipeline: config.pipeline,
        keyspace: config.keyspace,
        datasize: config.datasize,
        read_percent: config.read_percent,
        db: config.db,
        key_prefix: config.key_prefix.clone(),
        total_time_ms: ttl_med.total_time_ms,
        ops_per_sec: ttl_med.ops_per_sec,
        trials,
        cv_pct,
        cv_used_as_provenance_only: true,
        bootstrap_resamples: BOOTSTRAP_RESAMPLES,
        ops_per_sec_ci95_low,
        ops_per_sec_ci95_high,
        ops_per_sec_samples: ttl_ops,
        dual_aa_null: treatment_aa_null.clone(),
        bytes_sent: ttl_med.bytes_sent,
        bytes_received: ttl_med.bytes_received,
        latency_us: latency_summary_from_histogram(&ttl_med.aggregate),
        command_mix_attribution: (!attribution.is_empty()).then_some(attribution),
        slo_report: Some(SloReport {
            slo_mode: SloMode::TtlRegression.as_str().to_string(),
            spec_slo_id: "SLO-4".to_string(),
            threshold_desc: format!(
                "TTL-bearing vs non-TTL p95 regression <= +{SLO_TTL_MAX_REGRESSION_PCT:.1}%"
            ),
            baseline_p95_us: Some(baseline_p95_us),
            treatment_p95_us: Some(treatment_p95_us),
            observed_metric: reg_pct,
            threshold_limit: Some(SLO_TTL_MAX_REGRESSION_PCT),
            passed,
            baseline_aa_null: Some(baseline_aa_null),
            treatment_aa_null: Some(treatment_aa_null),
        }),
    })
}

fn config_get_single(client: &mut BenchmarkClient, param: &str) -> Result<Option<String>, String> {
    let reply = client.send_command_frame(vec![
        b"CONFIG".to_vec(),
        b"GET".to_vec(),
        param.as_bytes().to_vec(),
    ])?;
    match reply {
        RespFrame::Array(Some(items)) if items.len() >= 2 => match &items[1] {
            RespFrame::BulkString(Some(v)) => Ok(Some(String::from_utf8_lossy(v).into_owned())),
            RespFrame::SimpleString(v) => Ok(Some(v.clone())),
            _ => Ok(None),
        },
        RespFrame::Error(msg) => Err(format!("CONFIG GET {param} failed: {msg}")),
        _ => Ok(None),
    }
}

fn config_set_pair(client: &mut BenchmarkClient, param: &str, value: &str) -> Result<(), String> {
    let reply = client.send_command_frame(vec![
        b"CONFIG".to_vec(),
        b"SET".to_vec(),
        param.as_bytes().to_vec(),
        value.as_bytes().to_vec(),
    ])?;
    ResponseExpectation::OK.validate(&reply)
}

fn run_slo_aof_regression(
    config: &BenchmarkConfig,
    harness_elf_sha256: String,
) -> Result<BenchmarkReport, String> {
    let trials = config.trials.max(2);
    let mut work_cfg = config.clone();
    work_cfg.workload = Workload::Set;

    let mut baseline_results = Vec::with_capacity(trials);
    let mut aof_results = Vec::with_capacity(trials);

    if let Some(baseline_port) = config.baseline_port {
        // Two-server comparison: `--baseline-port` runs with AOF disabled, `--port` with AOF enabled.
        for trial_idx in 0..trials {
            baseline_results.push(run_one_trial_with_mode(
                &work_cfg,
                &work_cfg.host,
                baseline_port,
                &TrialMode::Standard,
                trial_idx as u64,
            )?);
            aof_results.push(run_one_trial_with_mode(
                &work_cfg,
                &work_cfg.host,
                work_cfg.port,
                &TrialMode::Standard,
                trial_idx as u64 + 20_000,
            )?);
        }
    } else {
        // Single-server comparison: dynamically toggle `appendonly no` vs `appendonly yes`
        // (`appendfsync everysec`) and restore the original setting afterward.
        let mut ctrl = BenchmarkClient::connect(config)?;
        let prior_aof =
            config_get_single(&mut ctrl, "appendonly")?.unwrap_or_else(|| "no".to_string());
        let prior_fsync =
            config_get_single(&mut ctrl, "appendfsync")?.unwrap_or_else(|| "everysec".to_string());

        let run_result: Result<(), String> = (|| {
            for trial_idx in 0..trials {
                config_set_pair(&mut ctrl, "appendonly", "no")?;
                baseline_results.push(run_one_trial_with_mode(
                    &work_cfg,
                    &work_cfg.host,
                    work_cfg.port,
                    &TrialMode::Standard,
                    trial_idx as u64,
                )?);
                config_set_pair(&mut ctrl, "appendfsync", "everysec")?;
                config_set_pair(&mut ctrl, "appendonly", "yes")?;
                aof_results.push(run_one_trial_with_mode(
                    &work_cfg,
                    &work_cfg.host,
                    work_cfg.port,
                    &TrialMode::Standard,
                    trial_idx as u64 + 20_000,
                )?);
            }
            Ok(())
        })();
        let _ = config_set_pair(&mut ctrl, "appendfsync", &prior_fsync);
        let _ = config_set_pair(&mut ctrl, "appendonly", &prior_aof);
        run_result?;
    }

    let baseline_ops: Vec<f64> = baseline_results.iter().map(|r| r.ops_per_sec).collect();
    let aof_ops: Vec<f64> = aof_results.iter().map(|r| r.ops_per_sec).collect();
    let baseline_aa_null = compute_aa_null_ratio_ci(&baseline_ops);
    let treatment_aa_null = compute_aa_null_ratio_ci(&aof_ops);
    let baseline_med = select_median_trial(&baseline_results);
    let aof_med = select_median_trial(&aof_results);
    let baseline_p95_us = baseline_med.aggregate.value_at_quantile(0.95);
    let treatment_p95_us = aof_med.aggregate.value_at_quantile(0.95);
    let reg_pct = regression_pct(baseline_p95_us, treatment_p95_us);
    let passed = reg_pct <= SLO_AOF_MAX_REGRESSION_PCT;

    let cv_pct = coefficient_of_variation_pct(&aof_ops);
    let (ops_per_sec_ci95_low, ops_per_sec_ci95_high) = bootstrap_median_ci(&aof_ops);
    let attribution = build_command_mix_attribution(&aof_med.per_command);

    Ok(BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        harness_elf_sha256,
        generated_at_ms: unix_time_ms(),
        host: config.host.clone(),
        port: config.port,
        workload: "slo:aof-regression".to_string(),
        clients: config.clients,
        client_threads: resolve_client_threads(config.clients, config.client_threads),
        client_cpu_pct: aof_med.client_cpu_pct,
        requests: config.requests,
        pipeline: config.pipeline,
        keyspace: config.keyspace,
        datasize: config.datasize,
        read_percent: config.read_percent,
        db: config.db,
        key_prefix: config.key_prefix.clone(),
        total_time_ms: aof_med.total_time_ms,
        ops_per_sec: aof_med.ops_per_sec,
        trials,
        cv_pct,
        cv_used_as_provenance_only: true,
        bootstrap_resamples: BOOTSTRAP_RESAMPLES,
        ops_per_sec_ci95_low,
        ops_per_sec_ci95_high,
        ops_per_sec_samples: aof_ops,
        dual_aa_null: treatment_aa_null.clone(),
        bytes_sent: aof_med.bytes_sent,
        bytes_received: aof_med.bytes_received,
        latency_us: latency_summary_from_histogram(&aof_med.aggregate),
        command_mix_attribution: (!attribution.is_empty()).then_some(attribution),
        slo_report: Some(SloReport {
            slo_mode: SloMode::AofRegression.as_str().to_string(),
            spec_slo_id: "SLO-5".to_string(),
            threshold_desc: format!(
                "AOF-enabled (everysec) vs no-AOF p95 regression <= +{SLO_AOF_MAX_REGRESSION_PCT:.1}%"
            ),
            baseline_p95_us: Some(baseline_p95_us),
            treatment_p95_us: Some(treatment_p95_us),
            observed_metric: reg_pct,
            threshold_limit: Some(SLO_AOF_MAX_REGRESSION_PCT),
            passed,
            baseline_aa_null: Some(baseline_aa_null),
            treatment_aa_null: Some(treatment_aa_null),
        }),
    })
}

fn run_slo_repl_lag(
    config: &BenchmarkConfig,
    harness_elf_sha256: String,
) -> Result<BenchmarkReport, String> {
    let replica_port = config
        .replica_port
        .ok_or_else(|| "`--slo-mode repl-lag` requires `--replica-port <PORT>`".to_string())?;
    let replica_host = config.replica_host.as_deref().unwrap_or(&config.host);
    let burst_count = config.requests.div_ceil(config.burst_size).max(2);
    let value = make_value(config.datasize);

    let mut primary = BenchmarkClient::connect_endpoint(&config.host, config.port, config)?;
    let mut replica = BenchmarkClient::connect_endpoint(replica_host, replica_port, config)?;
    let mut lag_histogram = Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3)
        .map_err(|err| format!("failed to allocate repl-lag histogram: {err}"))?;
    let mut lag_ms_samples = Vec::with_capacity(burst_count);
    let deadline_timeout = Duration::from_millis(config.timeout_ms);
    let cpu_before = read_self_cpu_seconds();
    let start = Instant::now();
    let mut total_writes = 0usize;

    for burst_idx in 0..burst_count {
        let mut batch = Vec::with_capacity(config.burst_size + 1);
        for item_idx in 0..config.burst_size {
            let key = format!("{}:repl:b{burst_idx}:k{item_idx}", config.key_prefix).into_bytes();
            let val = value_for_request(&value, burst_idx * config.burst_size + item_idx);
            batch.push(PreparedCommand {
                frame: argv_frame(vec![b"SET".to_vec(), key, val]),
                expectation: ResponseExpectation::OK,
            });
        }
        let sentinel_key = format!("{}:repl:sentinel:{burst_idx}", config.key_prefix).into_bytes();
        let sentinel_val = format!("burst-done-{burst_idx}").into_bytes();
        batch.push(PreparedCommand {
            frame: argv_frame(vec![
                b"SET".to_vec(),
                sentinel_key.clone(),
                sentinel_val.clone(),
            ]),
            expectation: ResponseExpectation::OK,
        });
        total_writes = total_writes.saturating_add(batch.len());
        primary.run_batch(batch.iter(), None)?;

        let burst_done = Instant::now();
        loop {
            let reply = replica.send_command_frame(vec![b"GET".to_vec(), sentinel_key.clone()])?;
            if matches!(reply, RespFrame::BulkString(Some(ref bytes)) if bytes == &sentinel_val) {
                let lag_us = u64::try_from(burst_done.elapsed().as_micros().max(1))
                    .unwrap_or(HISTOGRAM_MAX_US)
                    .min(HISTOGRAM_MAX_US);
                lag_histogram
                    .record(lag_us)
                    .map_err(|err| format!("failed to record repl lag {lag_us}us: {err}"))?;
                lag_ms_samples.push(lag_us as f64 / 1_000.0);
                break;
            }
            if burst_done.elapsed() > deadline_timeout {
                return Err(format!(
                    "replica {replica_host}:{replica_port} did not catch up sentinel for burst {burst_idx} within {}ms",
                    config.timeout_ms
                ));
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    let total_time = start.elapsed();
    let cpu_after = read_self_cpu_seconds();
    let client_cpu_pct = match (cpu_before, cpu_after) {
        (Some(before), Some(after)) if total_time.as_secs_f64() > 0.0 => {
            Some(((after - before).max(0.0) / total_time.as_secs_f64()) * 100.0)
        }
        _ => None,
    };
    let total_time_ms = u64::try_from(total_time.as_millis()).unwrap_or(u64::MAX);
    let ops_per_sec = if total_time.as_secs_f64() == 0.0 {
        total_writes as f64
    } else {
        total_writes as f64 / total_time.as_secs_f64()
    };
    let p95_us = lag_histogram.value_at_quantile(0.95);
    let p95_ms = p95_us as f64 / 1_000.0;
    let passed = repl_lag_within_slo(p95_ms);
    let dual_aa_null = compute_aa_null_ratio_ci(&lag_ms_samples);
    let cv_pct = coefficient_of_variation_pct(&lag_ms_samples);
    let (ci95_low, ci95_high) = bootstrap_median_ci(&lag_ms_samples);

    Ok(BenchmarkReport {
        schema_version: REPORT_SCHEMA_VERSION,
        harness_elf_sha256,
        generated_at_ms: unix_time_ms(),
        host: config.host.clone(),
        port: config.port,
        workload: "slo:repl-lag".to_string(),
        clients: 1,
        client_threads: 1,
        client_cpu_pct,
        requests: total_writes,
        pipeline: config.burst_size + 1,
        keyspace: config.keyspace,
        datasize: config.datasize,
        read_percent: 0,
        db: config.db,
        key_prefix: config.key_prefix.clone(),
        total_time_ms,
        ops_per_sec,
        trials: burst_count,
        cv_pct,
        cv_used_as_provenance_only: true,
        bootstrap_resamples: BOOTSTRAP_RESAMPLES,
        ops_per_sec_ci95_low: ci95_low,
        ops_per_sec_ci95_high: ci95_high,
        ops_per_sec_samples: lag_ms_samples,
        dual_aa_null: dual_aa_null.clone(),
        bytes_sent: primary.bytes_sent.saturating_add(replica.bytes_sent),
        bytes_received: primary
            .bytes_received
            .saturating_add(replica.bytes_received),
        latency_us: latency_summary_from_histogram(&lag_histogram),
        command_mix_attribution: None,
        slo_report: Some(SloReport {
            slo_mode: SloMode::ReplLag.as_str().to_string(),
            spec_slo_id: "SLO-6".to_string(),
            threshold_desc: format!(
                "primary -> replica catch-up lag p95 <= {SLO_REPL_LAG_MAX_P95_MS:.1}ms"
            ),
            baseline_p95_us: None,
            treatment_p95_us: Some(p95_us),
            observed_metric: p95_ms,
            threshold_limit: Some(SLO_REPL_LAG_MAX_P95_MS),
            passed,
            baseline_aa_null: Some(dual_aa_null),
            treatment_aa_null: None,
        }),
    })
}

fn prepare_workload(config: &BenchmarkConfig) -> Result<(), String> {
    let prep_count = match config.workload {
        Workload::Get
        | Workload::Mixed
        | Workload::Hget
        | Workload::IntegerGet
        | Workload::ZrangeWithscores => config.keyspace,
        Workload::Lpop => list_prefill_per_key(config.requests, config.keyspace, config.pipeline)
            .saturating_mul(config.keyspace),
        Workload::Lrange => LIST_BENCH_ELEMENTS.saturating_mul(config.keyspace),
        Workload::Hgetall => HASH_BENCH_FIELDS.saturating_mul(config.keyspace),
        Workload::Smembers => SET_BENCH_MEMBERS.saturating_mul(config.keyspace),
        Workload::Dump => config.keyspace,
        Workload::Set
        | Workload::Incr
        | Workload::Lpush
        | Workload::Hset
        | Workload::XaddMaxlen => 0,
    };

    if prep_count == 0 {
        return Ok(());
    }

    let mut client = BenchmarkClient::connect(config)?;
    let value = make_value(config.datasize);
    let mut batch = Vec::with_capacity(config.pipeline.min(256));

    match config.workload {
        Workload::Get | Workload::Mixed => {
            for key_index in 0..config.keyspace {
                batch.push(build_command(
                    config,
                    CommandKind::Set,
                    key_index,
                    &value,
                    None,
                ));
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Hget => {
            for key_index in 0..config.keyspace {
                batch.push(build_command(
                    config,
                    CommandKind::Hset,
                    key_index,
                    &value,
                    None,
                ));
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::IntegerGet => {
            for key_index in 0..config.keyspace {
                let key = benchmark_key(&config.key_prefix, CommandKind::IntegerGet, key_index);
                let value = match i64::try_from(key_index) {
                    Ok(index) => index.saturating_add(1),
                    Err(_) => i64::MAX,
                }
                .to_string()
                .into_bytes();
                batch.push(PreparedCommand {
                    frame: argv_frame(vec![b"INCRBY".to_vec(), key, value]),
                    expectation: ResponseExpectation::INTEGER,
                });
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Lpop => {
            let per_key = list_prefill_per_key(config.requests, config.keyspace, config.pipeline);
            for key_index in 0..config.keyspace {
                for item_index in 0..per_key {
                    let list_value = value_for_list_item(&value, item_index);
                    batch.push(build_command(
                        config,
                        CommandKind::Lpush,
                        key_index,
                        &list_value,
                        None,
                    ));
                    flush_prepare_batch(&mut client, &mut batch)?;
                }
            }
        }
        Workload::Lrange => {
            // (frankenredis-n2u1g) LPUSH a fixed LIST_BENCH_ELEMENTS items per key so each
            // LRANGE 0 -1 returns a multi-element array (non-draining read).
            for key_index in 0..config.keyspace {
                for item_index in 0..LIST_BENCH_ELEMENTS {
                    let list_value = value_for_list_item(&value, item_index);
                    batch.push(build_command(
                        config,
                        CommandKind::Lpush,
                        key_index,
                        &list_value,
                        None,
                    ));
                    flush_prepare_batch(&mut client, &mut batch)?;
                }
            }
        }
        Workload::ZrangeWithscores => {
            // (frankenredis-n2u1g) ZADD ZSET_BENCH_MEMBERS integer-scored members per key
            // so each later ZRANGE ... WITHSCORES reply formats that many scores.
            for key_index in 0..config.keyspace {
                let key =
                    benchmark_key(&config.key_prefix, CommandKind::ZrangeWithscores, key_index);
                let mut argv = Vec::with_capacity(2 + ZSET_BENCH_MEMBERS * 2);
                argv.push(b"ZADD".to_vec());
                argv.push(key);
                for m in 0..ZSET_BENCH_MEMBERS {
                    argv.push(m.to_string().into_bytes());
                    argv.push(format!("m{m}").into_bytes());
                }
                batch.push(PreparedCommand {
                    frame: argv_frame(argv),
                    expectation: ResponseExpectation::INTEGER,
                });
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Hgetall => {
            // (frankenredis-n2u1g) HSET HASH_BENCH_FIELDS field/value pairs per key so each
            // later HGETALL reply frames that many field+value bulks.
            for key_index in 0..config.keyspace {
                let key = benchmark_key(&config.key_prefix, CommandKind::Hgetall, key_index);
                let mut argv = Vec::with_capacity(2 + HASH_BENCH_FIELDS * 2);
                argv.push(b"HSET".to_vec());
                argv.push(key);
                for fld in 0..HASH_BENCH_FIELDS {
                    argv.push(format!("f{fld}").into_bytes());
                    argv.push(value_for_list_item(&value, fld));
                }
                batch.push(PreparedCommand {
                    frame: argv_frame(argv),
                    expectation: ResponseExpectation::INTEGER,
                });
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Smembers => {
            // (frankenredis-n2u1g) SADD SET_BENCH_MEMBERS members per key so each later
            // SMEMBERS reply frames that many bulk members.
            for key_index in 0..config.keyspace {
                let key = benchmark_key(&config.key_prefix, CommandKind::Smembers, key_index);
                let mut argv = Vec::with_capacity(2 + SET_BENCH_MEMBERS);
                argv.push(b"SADD".to_vec());
                argv.push(key);
                for m in 0..SET_BENCH_MEMBERS {
                    argv.push(format!("m{m}").into_bytes());
                }
                batch.push(PreparedCommand {
                    frame: argv_frame(argv),
                    expectation: ResponseExpectation::INTEGER,
                });
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Dump => {
            // (frankenredis-n2u1g) ZADD an int-scored zset per key so DUMP serializes a
            // listpack/skiplist with ZSET_BENCH_MEMBERS integer members+scores (itoa
            // encode path). Same shape as the zrange-withscores prefill, distinct key
            // family so the two workloads don't share state.
            for key_index in 0..config.keyspace {
                let key = benchmark_key(&config.key_prefix, CommandKind::Dump, key_index);
                let mut argv = Vec::with_capacity(2 + ZSET_BENCH_MEMBERS * 2);
                argv.push(b"ZADD".to_vec());
                argv.push(key);
                for m in 0..ZSET_BENCH_MEMBERS {
                    argv.push(m.to_string().into_bytes());
                    argv.push(format!("m{m}").into_bytes());
                }
                batch.push(PreparedCommand {
                    frame: argv_frame(argv),
                    expectation: ResponseExpectation::INTEGER,
                });
                flush_prepare_batch(&mut client, &mut batch)?;
            }
        }
        Workload::Set
        | Workload::Incr
        | Workload::Lpush
        | Workload::Hset
        | Workload::XaddMaxlen => {}
    }

    if !batch.is_empty() {
        client.run_batch(batch.iter(), None)?;
    }

    Ok(())
}

fn flush_prepare_batch(
    client: &mut BenchmarkClient,
    batch: &mut Vec<PreparedCommand>,
) -> Result<(), String> {
    if batch.len() < 256 {
        return Ok(());
    }
    client.run_batch(batch.iter(), None)?;
    batch.clear();
    Ok(())
}

struct MultiplexedConn {
    stream: MioTcpStream,
    read_buf: ReadBuffer,
    write_buf: Vec<u8>,
    write_offset: usize,
    pending: VecDeque<PendingCommand>,
    sent_requests: usize,
    completed_requests: usize,
    target_requests: usize,
    rng: Lcg,
    bytes_sent: u64,
    bytes_received: u64,
}

impl MultiplexedConn {
    fn refill_batch(&mut self, config: &BenchmarkConfig, value_template: &[u8], mode: &TrialMode) {
        if !self.pending.is_empty() || self.sent_requests >= self.target_requests {
            return;
        }
        let batch_len = config
            .pipeline
            .min(self.target_requests - self.sent_requests);
        let now = Instant::now();
        for _ in 0..batch_len {
            let request_index = self.sent_requests;
            self.sent_requests += 1;
            let kind = match mode {
                TrialMode::Standard | TrialMode::TtlSweep { .. } => {
                    select_command_kind(config.workload, config.read_percent, &mut self.rng)
                }
                TrialMode::CommandMix(spec) => spec.select(&mut self.rng),
            };
            let key_index = self.rng.pick_index(config.keyspace);
            let prepared = match mode {
                TrialMode::TtlSweep { ttl_ms } if kind == CommandKind::Set => {
                    let key = benchmark_key(&config.key_prefix, CommandKind::Set, key_index);
                    let val = value_for_request(value_template, request_index);
                    let staggered =
                        ttl_ms.saturating_add((request_index as u64) % (*ttl_ms).max(1));
                    PreparedCommand {
                        frame: argv_frame(vec![
                            b"SET".to_vec(),
                            key,
                            val,
                            b"PX".to_vec(),
                            staggered.to_string().into_bytes(),
                        ]),
                        expectation: ResponseExpectation::OK,
                    }
                }
                _ => build_command(config, kind, key_index, value_template, Some(request_index)),
            };
            self.pending.push_back(PendingCommand {
                sent_at: now,
                expectation: prepared.expectation,
                kind: Some(kind),
            });
            self.write_buf.extend_from_slice(&prepared.frame.to_bytes());
        }
    }

    fn flush_writes(&mut self) -> Result<bool, String> {
        let mut progressed = false;
        while self.write_offset < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_offset..]) {
                Ok(0) => {
                    return Err("connection closed while writing benchmark request".to_string());
                }
                Ok(written) => {
                    self.write_offset += written;
                    self.bytes_sent = self
                        .bytes_sent
                        .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
                    progressed = true;
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("failed to write request batch: {err}")),
            }
        }
        if self.write_offset >= self.write_buf.len() {
            self.write_buf.clear();
            self.write_offset = 0;
        }
        Ok(progressed)
    }

    fn drain_reads(
        &mut self,
        histogram: &mut Histogram<u64>,
        per_command: &mut HashMap<CommandKind, CommandStatAccumulator>,
    ) -> Result<bool, String> {
        let mut progressed = false;
        let mut chunk = [0u8; 8192];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if self.completed_requests < self.target_requests {
                        return Err(
                            "connection closed while waiting for server response".to_string()
                        );
                    }
                    break;
                }
                Ok(read) => {
                    self.bytes_received = self
                        .bytes_received
                        .saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
                    self.read_buf.push(&chunk[..read]);
                    progressed = true;
                    while let Some(frame) = self.read_buf.try_parse_frame()? {
                        let pending_command = self.pending.pop_front().ok_or_else(|| {
                            format!("received unexpected extra response frame: {frame:?}")
                        })?;
                        pending_command.expectation.validate(&frame)?;
                        let latency_us =
                            u64::try_from(pending_command.sent_at.elapsed().as_micros().max(1))
                                .unwrap_or(HISTOGRAM_MAX_US)
                                .min(HISTOGRAM_MAX_US);
                        histogram.record(latency_us).map_err(|err| {
                            format!("failed to record latency {latency_us}us: {err}")
                        })?;
                        if let Some(kind) = pending_command.kind {
                            if let Some(acc) = per_command.get_mut(&kind) {
                                acc.record(latency_us)?;
                            } else {
                                let mut acc = CommandStatAccumulator::new()?;
                                acc.record(latency_us)?;
                                per_command.insert(kind, acc);
                            }
                        }
                        self.completed_requests += 1;
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("failed to read response bytes: {err}")),
            }
        }
        Ok(progressed)
    }
}

fn run_mio_worker_thread(
    config: &BenchmarkConfig,
    target_host: &str,
    target_port: u16,
    shard: &ThreadShard,
    value_template: Vec<u8>,
    mode: &TrialMode,
    trial_seed_salt: u64,
) -> Result<WorkerResult, String> {
    let mut poll = Poll::new().map_err(|err| format!("failed to initialize mio poll: {err}"))?;
    let mut events = Events::with_capacity(shard.client_count.max(1) * 2);
    let mut conns = Vec::with_capacity(shard.client_count);
    let mut remaining_conns = 0usize;

    for (local_idx, &assigned_requests) in shard.requests_per_client.iter().enumerate() {
        if assigned_requests == 0 {
            continue;
        }
        let client = BenchmarkClient::connect_endpoint(target_host, target_port, config)?;
        let (mut stream, read_buf) = client.into_mio_stream()?;
        let token = Token(conns.len());
        poll.registry()
            .register(&mut stream, token, Interest::READABLE | Interest::WRITABLE)
            .map_err(|err| format!("failed to register benchmark socket with mio: {err}"))?;
        let global_client = shard.first_client_index + local_idx;
        let seed = unix_time_ms()
            ^ trial_seed_salt.wrapping_mul(0x517c_c1b7_2722_0a95)
            ^ (global_client as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut conn = MultiplexedConn {
            stream,
            read_buf,
            write_buf: Vec::with_capacity(config.pipeline * 64),
            write_offset: 0,
            pending: VecDeque::with_capacity(config.pipeline),
            sent_requests: 0,
            completed_requests: 0,
            target_requests: assigned_requests,
            rng: Lcg::new(seed),
            bytes_sent: 0,
            bytes_received: 0,
        };
        conn.refill_batch(config, &value_template, mode);
        conn.flush_writes()?;
        conns.push(conn);
        remaining_conns += 1;
    }

    let mut histogram = Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3)
        .map_err(|err| format!("failed to allocate worker histogram: {err}"))?;
    let mut per_command: HashMap<CommandKind, CommandStatAccumulator> = HashMap::new();
    let timeout = Duration::from_millis(config.timeout_ms);
    let mut last_progress = Instant::now();

    while remaining_conns > 0 {
        poll.poll(&mut events, Some(Duration::from_millis(50)))
            .map_err(|err| format!("mio poll error: {err}"))?;
        let mut any_progress = false;
        for event in &events {
            let idx = event.token().0;
            let Some(conn) = conns.get_mut(idx) else {
                continue;
            };
            if conn.completed_requests >= conn.target_requests {
                continue;
            }
            if event.is_writable() && conn.write_offset < conn.write_buf.len() {
                any_progress |= conn.flush_writes()?;
            }
            if event.is_readable() {
                let before = conn.completed_requests;
                any_progress |= conn.drain_reads(&mut histogram, &mut per_command)?;
                if conn.completed_requests >= conn.target_requests && before < conn.target_requests
                {
                    remaining_conns = remaining_conns.saturating_sub(1);
                } else if conn.pending.is_empty() && conn.sent_requests < conn.target_requests {
                    conn.refill_batch(config, &value_template, mode);
                    any_progress |= conn.flush_writes()?;
                }
            }
        }
        if any_progress {
            last_progress = Instant::now();
        } else if last_progress.elapsed() > timeout {
            return Err(format!(
                "benchmark thread {} timed out after {}ms with {remaining_conns} active connection(s)",
                shard.thread_index, config.timeout_ms
            ));
        }
    }

    let mut bytes_sent = 0u64;
    let mut bytes_received = 0u64;
    for conn in &conns {
        bytes_sent = bytes_sent.saturating_add(conn.bytes_sent);
        bytes_received = bytes_received.saturating_add(conn.bytes_received);
    }

    Ok(WorkerResult {
        histogram,
        bytes_sent,
        bytes_received,
        per_command,
    })
}

fn select_command_kind(workload: Workload, read_percent: u8, rng: &mut Lcg) -> CommandKind {
    match workload {
        Workload::Set => CommandKind::Set,
        Workload::Get => CommandKind::Get,
        Workload::Incr => CommandKind::Incr,
        Workload::Lpush => CommandKind::Lpush,
        Workload::Lpop => CommandKind::Lpop,
        Workload::Hset => CommandKind::Hset,
        Workload::Hget => CommandKind::Hget,
        Workload::XaddMaxlen => CommandKind::XaddMaxlen,
        Workload::IntegerGet => CommandKind::IntegerGet,
        Workload::ZrangeWithscores => CommandKind::ZrangeWithscores,
        Workload::Lrange => CommandKind::Lrange,
        Workload::Hgetall => CommandKind::Hgetall,
        Workload::Smembers => CommandKind::Smembers,
        Workload::Dump => CommandKind::Dump,
        Workload::Mixed => {
            if rng.pick_percent() < read_percent {
                CommandKind::Get
            } else {
                CommandKind::Set
            }
        }
    }
}

fn build_command(
    config: &BenchmarkConfig,
    kind: CommandKind,
    key_index: usize,
    value_template: &[u8],
    request_index: Option<usize>,
) -> PreparedCommand {
    let expectation = match kind {
        CommandKind::Set => ResponseExpectation::OK,
        CommandKind::Get => ResponseExpectation::NON_ERROR,
        CommandKind::Incr => ResponseExpectation::INTEGER,
        CommandKind::Lpush => ResponseExpectation::INTEGER,
        CommandKind::Lpop => ResponseExpectation::NON_ERROR,
        CommandKind::Hset => ResponseExpectation::INTEGER,
        CommandKind::Hget => ResponseExpectation::NON_ERROR,
        CommandKind::XaddMaxlen => ResponseExpectation::NON_ERROR,
        CommandKind::IntegerGet => ResponseExpectation::NON_ERROR,
        CommandKind::ZrangeWithscores => ResponseExpectation::NON_ERROR,
        CommandKind::Lrange => ResponseExpectation::NON_ERROR,
        CommandKind::Hgetall => ResponseExpectation::NON_ERROR,
        CommandKind::Smembers => ResponseExpectation::NON_ERROR,
        CommandKind::Dump => ResponseExpectation::NON_ERROR,
    };

    let key = benchmark_key(&config.key_prefix, kind, key_index);
    let argv = match kind {
        CommandKind::Set => vec![
            b"SET".to_vec(),
            key,
            request_index
                .map(|idx| value_for_request(value_template, idx))
                .unwrap_or_else(|| value_template.to_vec()),
        ],
        CommandKind::Get => vec![b"GET".to_vec(), key],
        CommandKind::Incr => vec![b"INCR".to_vec(), key],
        CommandKind::Lpush => vec![
            b"LPUSH".to_vec(),
            key,
            request_index
                .map(|idx| value_for_request(value_template, idx))
                .unwrap_or_else(|| value_template.to_vec()),
        ],
        CommandKind::Lpop => vec![b"LPOP".to_vec(), key],
        CommandKind::Hset => vec![
            b"HSET".to_vec(),
            key,
            b"field".to_vec(),
            request_index
                .map(|idx| value_for_request(value_template, idx))
                .unwrap_or_else(|| value_template.to_vec()),
        ],
        CommandKind::Hget => vec![b"HGET".to_vec(), key, b"field".to_vec()],
        CommandKind::XaddMaxlen => vec![
            b"XADD".to_vec(),
            key,
            b"MAXLEN".to_vec(),
            b"~".to_vec(),
            b"1000".to_vec(),
            b"*".to_vec(),
            b"field".to_vec(),
            request_index
                .map(|idx| value_for_request(value_template, idx))
                .unwrap_or_else(|| value_template.to_vec()),
        ],
        CommandKind::IntegerGet => vec![b"GET".to_vec(), key],
        // (frankenredis-n2u1g) full-range WITHSCORES read; the prefill ZADDs
        // ZSET_BENCH_MEMBERS integer-scored members per key.
        CommandKind::ZrangeWithscores => vec![
            b"ZRANGE".to_vec(),
            key,
            b"0".to_vec(),
            b"-1".to_vec(),
            b"WITHSCORES".to_vec(),
        ],
        // (frankenredis-n2u1g) full-range list read; prefill LPUSHes the list like Lpop.
        CommandKind::Lrange => vec![b"LRANGE".to_vec(), key, b"0".to_vec(), b"-1".to_vec()],
        // (frankenredis-n2u1g) hash/set multi-element reads; prefill seeds the collection.
        CommandKind::Hgetall => vec![b"HGETALL".to_vec(), key],
        CommandKind::Smembers => vec![b"SMEMBERS".to_vec(), key],
        // (frankenredis-n2u1g) serialize a prefilled int zset; prefill ZADDs it.
        CommandKind::Dump => vec![b"DUMP".to_vec(), key],
    };

    PreparedCommand {
        frame: argv_frame(argv),
        expectation,
    }
}

fn argv_frame(argv: Vec<Vec<u8>>) -> RespFrame {
    RespFrame::Array(Some(
        argv.into_iter()
            .map(|arg| RespFrame::BulkString(Some(arg)))
            .collect(),
    ))
}

fn benchmark_key(prefix: &str, kind: CommandKind, key_index: usize) -> Vec<u8> {
    // A bounded stream benchmark must reach its steady-state trim threshold.
    // Keep one shared hot stream instead of spreading requests over keyspace.
    let key_index = if kind == CommandKind::XaddMaxlen {
        0
    } else {
        key_index
    };
    let family = match kind {
        CommandKind::Set | CommandKind::Get => "string",
        CommandKind::Incr => "counter",
        CommandKind::IntegerGet => "intstring",
        CommandKind::Lpush | CommandKind::Lpop | CommandKind::Lrange => "list",
        CommandKind::Hset | CommandKind::Hget | CommandKind::Hgetall => "hash",
        CommandKind::XaddMaxlen => "xadd-maxlen",
        CommandKind::ZrangeWithscores => "zset",
        CommandKind::Smembers => "set",
        CommandKind::Dump => "dumpzset",
    };
    format!("{prefix}:{family}:{key_index}").into_bytes()
}

fn make_value(datasize: usize) -> Vec<u8> {
    if datasize == 0 {
        return Vec::new();
    }
    vec![b'x'; datasize]
}

fn value_for_request(template: &[u8], request_index: usize) -> Vec<u8> {
    let suffix = request_index.to_string().into_bytes();
    if template.is_empty() || suffix.len() >= template.len() {
        return suffix;
    }
    let mut value = template.to_vec();
    for (slot, byte) in suffix.iter().rev().enumerate() {
        let index = value.len().saturating_sub(slot + 1);
        value[index] = *byte;
    }
    value
}

fn value_for_list_item(template: &[u8], item_index: usize) -> Vec<u8> {
    value_for_request(template, item_index)
}

fn list_prefill_per_key(requests: usize, keyspace: usize, pipeline: usize) -> usize {
    requests.div_ceil(keyspace).saturating_add(pipeline).max(1)
}

fn write_report(path: &Path, report: &BenchmarkReport) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "failed to create report directory {}: {err}",
                parent.display()
            )
        })?;
    }
    let json = serde_json::to_string_pretty(report)
        .map_err(|err| format!("failed to serialize benchmark report: {err}"))?;
    fs::write(path, json.as_bytes())
        .map_err(|err| format!("failed to write benchmark report {}: {err}", path.display()))?;
    Ok(())
}

fn print_summary(report: &BenchmarkReport) {
    println!("fr-bench summary");
    println!("target: {}:{}", report.host, report.port);
    println!("workload: {}", report.workload);
    println!(
        "clients: {}  client_threads: {}  requests: {}  pipeline: {}  keyspace: {}  datasize: {}",
        report.clients,
        report.client_threads,
        report.requests,
        report.pipeline,
        report.keyspace,
        report.datasize
    );
    if let Some(cpu_pct) = report.client_cpu_pct {
        println!("client_cpu_pct: {cpu_pct:.1}%");
    }
    println!(
        "elapsed: {} ms  throughput: {:.2} ops/sec (median of {} trial(s), bootstrap 95% CI [{:.2}, {:.2}], cv={:.2}% provenance-only)",
        report.total_time_ms,
        report.ops_per_sec,
        report.trials,
        report.ops_per_sec_ci95_low,
        report.ops_per_sec_ci95_high,
        report.cv_pct
    );
    println!(
        "dual_aa_null: ratio={:.4} ci95=[{:.4}, {:.4}] within_2pct={}",
        report.dual_aa_null.ratio_median,
        report.dual_aa_null.ci95_low,
        report.dual_aa_null.ci95_high,
        report.dual_aa_null.within_2pct_band
    );
    println!(
        "latency(us): min={} p50={} p95={} p99={} p999={} max={} mean={:.2}",
        report.latency_us.min,
        report.latency_us.p50,
        report.latency_us.p95,
        report.latency_us.p99,
        report.latency_us.p999,
        report.latency_us.max,
        report.latency_us.mean
    );
    println!(
        "bytes: sent={} received={} key_prefix={}",
        report.bytes_sent, report.bytes_received, report.key_prefix
    );
    if let Some(slo) = &report.slo_report {
        println!(
            "slo [{}]: mode={} observed={:.2} passed={} ({})",
            slo.spec_slo_id, slo.slo_mode, slo.observed_metric, slo.passed, slo.threshold_desc
        );
    }
    if let Some(attrs) = &report.command_mix_attribution {
        println!("command_mix_attribution (sorted by cost*freq):");
        for item in attrs {
            println!(
                "  {:<18} count={:<7} share={:>5.1}% cost*freq={:>5.1}% p50={}us p95={}us p99={}us",
                item.command,
                item.count,
                item.share_pct,
                item.cost_times_frequency_pct,
                item.p50_us,
                item.p95_us,
                item.p99_us
            );
        }
    }
}

fn help_text() -> String {
    format!(
        "fr-bench - FrankenRedis TCP benchmark harness\n\n\
USAGE:\n\
  fr-bench [OPTIONS]\n\n\
OPTIONS:\n\
  --host <HOST>            Target host (default: {DEFAULT_HOST})\n\
  --port <PORT>            Target port (default: {DEFAULT_PORT})\n\
  --clients <N>            Concurrent TCP clients (default: {DEFAULT_CLIENTS})\n\
  --client-threads <N>     Client worker OS threads multiplexing clients via mio (0=auto, default: {DEFAULT_CLIENT_THREADS})\n\
  --requests <N>           Total requests across all clients (default: {DEFAULT_REQUESTS})\n\
  --pipeline <N>           Pipeline depth per client (default: {DEFAULT_PIPELINE})\n\
  --keyspace <N>           Number of benchmark keys (default: {DEFAULT_KEYSPACE})\n\
  --datasize <BYTES>       Value size for write workloads (default: {DEFAULT_DATASIZE})\n\
  --workload <KIND>        set|get|integer-get|incr|lpush|lpop|hset|hget|xadd-maxlen|mixed|zrange-withscores|lrange|hgetall|smembers|dump (default: set)\n\
  --read-percent <N>       Read ratio for mixed workload, 0-100 (default: {DEFAULT_READ_PERCENT})\n\
  --db <N>                 Database number to select (default: 0)\n\
  --username <USER>        Optional ACL username for AUTH\n\
  --password <PASS>        Optional password for AUTH\n\
  --timeout-ms <MS>        Socket read/write timeout (default: {DEFAULT_TIMEOUT_MS})\n\
  --json-out <PATH>        Write the JSON report to this path\n\
  --trials <N>             Measured trials; reports bootstrap median CI plus provenance-only cv_pct (default: 1)\n\
  --key-prefix <PREFIX>    Prefix used for benchmark keys (default: auto-generated)\n\
  --slo-mode <MODE>        Run Spec §17 SLO harness: command-mix|ttl-regression|aof-regression|repl-lag\n\
  --command-mix <SPEC>     Weighted command mix for `--slo-mode command-mix` (default: {DEFAULT_COMMAND_MIX})\n\
  --ttl-ms <MS>            Base TTL in ms for `--slo-mode ttl-regression` (default: {DEFAULT_TTL_MS})\n\
  --baseline-port <PORT>   Optional no-AOF baseline port for `--slo-mode aof-regression`\n\
  --replica-host <HOST>    Replica host for `--slo-mode repl-lag` (default: same as --host)\n\
  --replica-port <PORT>    Replica port for `--slo-mode repl-lag`\n\
  --burst-size <N>         Write burst size for `--slo-mode repl-lag` (default: {DEFAULT_BURST_SIZE})\n\
  --help, -h               Show this help\n"
    )
}

fn next_arg(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_usize(value: &str, flag: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|_| format!("invalid value for {flag}: {value}"))
}

fn parse_u16(value: &str, flag: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("invalid value for {flag}: {value}"))
}

fn parse_u64(value: &str, flag: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .map_err(|_| format!("invalid value for {flag}: {value}"))
}

fn parse_u8(value: &str, flag: &str) -> Result<u8, String> {
    value
        .parse::<u8>()
        .map_err(|_| format!("invalid value for {flag}: {value}"))
}

fn default_key_prefix() -> String {
    format!("fr:bench:{}", unix_time_ms())
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::{
        BenchmarkConfig, CommandKind, CommandMixSpec, CommandStatAccumulator, ExpectationKind,
        HISTOGRAM_MAX_US, Lcg, REPORT_SCHEMA_VERSION, ResponseExpectation,
        SLO_AOF_MAX_REGRESSION_PCT, SLO_TTL_MAX_REGRESSION_PCT, SloMode, Workload, argv_frame,
        benchmark_key, bootstrap_median_ci, build_command_mix_attribution,
        coefficient_of_variation_pct, compute_aa_null_ratio_ci, distribute_clients_to_threads,
        list_prefill_per_key, regression_pct, repl_lag_within_slo, resolve_client_threads, run,
        value_for_request,
    };
    use fr_protocol::{RespFrame, parse_frame};
    use hdrhistogram::Histogram;

    fn spawn_mock_resp_server(
        shared_kv: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>,
    ) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("local addr").port();
        listener.set_nonblocking(true).expect("nonblocking accept");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut worker_handles = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let kv = Arc::clone(&shared_kv);
                        let stop_conn = Arc::clone(&stop_flag);
                        worker_handles.push(thread::spawn(move || {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                            let mut buf = Vec::with_capacity(8192);
                            let mut tmp = [0u8; 4096];
                            let mut cursor = 0usize;
                            while !stop_conn.load(Ordering::Relaxed) {
                                match stream.read(&mut tmp) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&tmp[..n]);
                                        let mut out = Vec::new();
                                        loop {
                                            if cursor >= buf.len() {
                                                buf.clear();
                                                cursor = 0;
                                                break;
                                            }
                                            match parse_frame(&buf[cursor..]) {
                                                Ok(parsed) => {
                                                    cursor += parsed.consumed;
                                                    let reply = mock_dispatch(&parsed.frame, &kv);
                                                    out.extend_from_slice(&reply.to_bytes());
                                                }
                                                Err(fr_protocol::RespParseError::Incomplete) => {
                                                    break;
                                                }
                                                Err(_) => return,
                                            }
                                        }
                                        if !out.is_empty() && stream.write_all(&out).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e)
                                        if e.kind() == std::io::ErrorKind::WouldBlock
                                            || e.kind() == std::io::ErrorKind::TimedOut =>
                                    {
                                        continue;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for h in worker_handles {
                let _ = h.join();
            }
        });
        (port, stop, handle)
    }

    fn mock_dispatch(frame: &RespFrame, kv: &Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>) -> RespFrame {
        let RespFrame::Array(Some(items)) = frame else {
            return RespFrame::SimpleString("OK".to_string());
        };
        let cmd = match items.first() {
            Some(RespFrame::BulkString(Some(b))) => String::from_utf8_lossy(b).to_ascii_uppercase(),
            _ => return RespFrame::SimpleString("OK".to_string()),
        };
        match cmd.as_str() {
            "SET" => {
                if let (
                    Some(RespFrame::BulkString(Some(k))),
                    Some(RespFrame::BulkString(Some(v))),
                ) = (items.get(1), items.get(2))
                {
                    kv.lock().expect("kv lock").insert(k.clone(), v.clone());
                }
                RespFrame::SimpleString("OK".to_string())
            }
            "GET" => {
                let val = match items.get(1) {
                    Some(RespFrame::BulkString(Some(k))) => {
                        kv.lock().expect("kv lock").get(k).cloned()
                    }
                    _ => None,
                };
                RespFrame::BulkString(val)
            }
            "INCR" | "INCRBY" | "HSET" | "LPUSH" | "ZADD" | "SADD" => RespFrame::Integer(1),
            "HGET" | "LPOP" => RespFrame::BulkString(Some(b"val".to_vec())),
            "ZRANGE" | "SMEMBERS" | "LRANGE" | "HGETALL" => RespFrame::Array(Some(vec![
                RespFrame::BulkString(Some(b"m0".to_vec())),
                RespFrame::BulkString(Some(b"0".to_vec())),
            ])),
            "CONFIG" => {
                let sub = match items.get(1) {
                    Some(RespFrame::BulkString(Some(b))) => {
                        String::from_utf8_lossy(b).to_ascii_uppercase()
                    }
                    _ => String::new(),
                };
                if sub == "GET" {
                    let param = match items.get(2) {
                        Some(RespFrame::BulkString(Some(b))) => b.clone(),
                        _ => b"appendonly".to_vec(),
                    };
                    RespFrame::Array(Some(vec![
                        RespFrame::BulkString(Some(param)),
                        RespFrame::BulkString(Some(b"no".to_vec())),
                    ]))
                } else {
                    RespFrame::SimpleString("OK".to_string())
                }
            }
            _ => RespFrame::SimpleString("OK".to_string()),
        }
    }

    #[test]
    fn workload_parser_accepts_expected_values() {
        assert_eq!(Workload::parse("set"), Some(Workload::Set));
        assert_eq!(Workload::parse("GET"), Some(Workload::Get));
        assert_eq!(Workload::parse("int-get"), Some(Workload::IntegerGet));
        assert_eq!(Workload::parse("INTEGER-GET"), Some(Workload::IntegerGet));
        assert_eq!(Workload::parse("XADD-MAXLEN"), Some(Workload::XaddMaxlen));
        assert_eq!(Workload::parse("mixed"), Some(Workload::Mixed));
        assert_eq!(Workload::parse("nope"), None);
    }

    #[test]
    fn config_parser_accepts_core_and_slo_flags() {
        let args = vec![
            "fr-bench".to_string(),
            "--host".to_string(),
            "cache.local".to_string(),
            "--port".to_string(),
            "6380".to_string(),
            "--workload".to_string(),
            "mixed".to_string(),
            "--requests".to_string(),
            "2000".to_string(),
            "--clients".to_string(),
            "8".to_string(),
            "--client-threads".to_string(),
            "4".to_string(),
            "--pipeline".to_string(),
            "4".to_string(),
            "--read-percent".to_string(),
            "75".to_string(),
            "--password".to_string(),
            "secret".to_string(),
            "--slo-mode".to_string(),
            "command-mix".to_string(),
            "--command-mix".to_string(),
            "get:70,set:20,hget:10".to_string(),
            "--ttl-ms".to_string(),
            "250".to_string(),
            "--baseline-port".to_string(),
            "6381".to_string(),
            "--burst-size".to_string(),
            "128".to_string(),
        ];
        let parsed = BenchmarkConfig::parse(&args).expect("config parses");
        assert_eq!(parsed.host, "cache.local");
        assert_eq!(parsed.port, 6380);
        assert_eq!(parsed.workload, Workload::Mixed);
        assert_eq!(parsed.requests, 2000);
        assert_eq!(parsed.clients, 8);
        assert_eq!(parsed.client_threads, 4);
        assert_eq!(parsed.pipeline, 4);
        assert_eq!(parsed.read_percent, 75);
        assert_eq!(parsed.password.as_deref(), Some("secret"));
        assert_eq!(parsed.slo_mode, Some(SloMode::CommandMix));
        assert_eq!(parsed.command_mix.total_weight, 100);
        assert_eq!(parsed.ttl_ms, 250);
        assert_eq!(parsed.baseline_port, Some(6381));
        assert_eq!(parsed.burst_size, 128);

        // repl-lag requires --replica-port
        let missing_repl = vec![
            "fr-bench".to_string(),
            "--slo-mode".to_string(),
            "repl-lag".to_string(),
        ];
        assert!(BenchmarkConfig::parse(&missing_repl).is_err());
    }

    #[test]
    fn multithread_client_sharding_conserves_clients_and_requests() {
        for (clients, requests, threads) in [
            (50, 100_000, 4),
            (50, 10_003, 7),
            (3, 100, 8),
            (1, 17, 1),
            (16, 16, 4),
        ] {
            let shards = distribute_clients_to_threads(clients, requests, threads);
            assert_eq!(shards.len(), resolve_client_threads(clients, threads));
            let total_clients: usize = shards.iter().map(|s| s.client_count).sum();
            let total_requests: usize = shards
                .iter()
                .flat_map(|s| s.requests_per_client.iter())
                .sum();
            assert_eq!(total_clients, clients);
            assert_eq!(total_requests, requests);
        }
    }

    #[test]
    fn hdrhistogram_merge_matches_single_ground_truth_histogram() {
        let mut truth = Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3).unwrap();
        let mut shards: Vec<Histogram<u64>> = (0..4)
            .map(|_| Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3).unwrap())
            .collect();
        let shard_count = shards.len();
        for i in 1..=2000u64 {
            let sample = (i * 37) % 5_000 + 10;
            truth.record(sample).unwrap();
            shards[(i as usize) % shard_count].record(sample).unwrap();
        }
        let mut merged = Histogram::<u64>::new_with_bounds(1, HISTOGRAM_MAX_US, 3).unwrap();
        for shard in &shards {
            merged.add(shard).unwrap();
        }
        assert_eq!(merged.len(), truth.len());
        assert_eq!(merged.min(), truth.min());
        assert_eq!(merged.max(), truth.max());
        assert_eq!(
            merged.value_at_quantile(0.50),
            truth.value_at_quantile(0.50)
        );
        assert_eq!(
            merged.value_at_quantile(0.95),
            truth.value_at_quantile(0.95)
        );
        assert_eq!(
            merged.value_at_quantile(0.99),
            truth.value_at_quantile(0.99)
        );
    }

    #[test]
    fn command_mix_spec_and_cost_times_frequency_attribution_rank_accurately() {
        let spec = CommandMixSpec::parse("get:75,set:20,zrange-withscores:5").expect("parse");
        let mut rng = Lcg::new(12345);
        let mut counts = HashMap::new();
        for _ in 0..10_000 {
            *counts.entry(spec.select(&mut rng)).or_insert(0usize) += 1;
        }
        assert!(counts[&CommandKind::Get] > 7_000);
        assert!(counts[&CommandKind::Set] > 1_600);
        assert!(counts[&CommandKind::ZrangeWithscores] > 300);

        let mut stats = HashMap::new();
        let mut get_acc = CommandStatAccumulator::new().unwrap();
        for _ in 0..100 {
            get_acc.record(10).unwrap();
        }
        let mut zrange_acc = CommandStatAccumulator::new().unwrap();
        for _ in 0..10 {
            zrange_acc.record(500).unwrap();
        }
        stats.insert(CommandKind::Get, get_acc);
        stats.insert(CommandKind::ZrangeWithscores, zrange_acc);
        let attr = build_command_mix_attribution(&stats);
        assert_eq!(attr.len(), 2);
        // zrange-withscores has 10 * 500 = 5000us (83.33%) > get's 100 * 10 = 1000us (16.67%)
        assert_eq!(attr[0].command, "zrange-withscores");
        assert_eq!(attr[1].command, "get");
        let pct_sum: f64 = attr.iter().map(|a| a.cost_times_frequency_pct).sum();
        assert!((pct_sum - 100.0).abs() < 1e-6, "sum={pct_sum}");
    }

    #[test]
    fn aa_null_ratio_and_slo_thresholds_evaluate_cleanly() {
        let stable = [
            100_000.0, 100_200.0, 99_900.0, 100_100.0, 99_950.0, 100_050.0,
        ];
        let aa = compute_aa_null_ratio_ci(&stable);
        assert!(aa.within_2pct_band);
        assert!((0.98..=1.02).contains(&aa.ratio_median));
        assert!(aa.ci95_low <= aa.ratio_median && aa.ratio_median <= aa.ci95_high);

        // Fewer than 3 samples cannot establish an A/A null control.
        assert!(!compute_aa_null_ratio_ci(&[]).within_2pct_band);
        assert!(!compute_aa_null_ratio_ci(&[100_000.0]).within_2pct_band);
        assert!(!compute_aa_null_ratio_ci(&[100_000.0, 100_000.0]).within_2pct_band);

        // Exact Dec 12 5e99e0e8 noisy sample distribution: median ~0.989 inside [0.98, 1.02],
        // but 95% CI [0.8819, 1.0306] is 15 percentage points wide -> MUST fail closed.
        let noisy_dec12 = [
            81_803.207_9,
            74_308.980_5,
            72_100.294_2,
            72_144.595_9,
            74_031.142_9,
        ];
        let noisy_aa = compute_aa_null_ratio_ci(&noisy_dec12);
        assert!((0.98..=1.02).contains(&noisy_aa.ratio_median));
        assert!(noisy_aa.ci95_low < 0.96);
        assert!(
            !noisy_aa.within_2pct_band,
            "wide CI [{}, {}] must not pass within_2pct_band",
            noisy_aa.ci95_low,
            noisy_aa.ci95_high
        );

        assert!(regression_pct(1000, 1079) <= SLO_TTL_MAX_REGRESSION_PCT);
        assert!(regression_pct(1000, 1081) > SLO_TTL_MAX_REGRESSION_PCT);
        assert!(regression_pct(1000, 1119) <= SLO_AOF_MAX_REGRESSION_PCT);
        assert!(regression_pct(1000, 1121) > SLO_AOF_MAX_REGRESSION_PCT);
        assert!(repl_lag_within_slo(249.0));
        assert!(!repl_lag_within_slo(251.0));
    }

    #[test]
    fn loopback_mio_client_threads_and_all_four_slo_harnesses_emit_v2_json() {
        let shared_kv = Arc::new(Mutex::new(HashMap::new()));
        let (port_a, stop_a, handle_a) = spawn_mock_resp_server(Arc::clone(&shared_kv));
        let (port_b, stop_b, handle_b) = spawn_mock_resp_server(Arc::clone(&shared_kv));

        // 1. Standard mio --client-threads 2 run
        let mut cfg = BenchmarkConfig {
            host: "127.0.0.1".to_string(),
            port: port_a,
            clients: 6,
            client_threads: 2,
            requests: 120,
            pipeline: 2,
            keyspace: 16,
            datasize: 8,
            workload: Workload::Mixed,
            trials: 2,
            ..BenchmarkConfig::default()
        };
        let std_report = run(&cfg, "deadbeef".to_string()).expect("standard mio bench");
        assert_eq!(std_report.schema_version, "fr_bench_report/v2");
        assert_eq!(std_report.harness_elf_sha256, "deadbeef");
        assert_eq!(std_report.client_threads, 2);
        assert_eq!(std_report.latency_us.samples, 120);
        let json = serde_json::to_value(&std_report).expect("serialize v2 json");
        assert_eq!(json["schema_version"], "fr_bench_report/v2");
        assert_eq!(json["client_threads"], 2);
        assert!(json["dual_aa_null"]["ratio_median"].is_f64());

        // 2. SLO-3 / g3z6n: command-mix
        cfg.slo_mode = Some(SloMode::CommandMix);
        cfg.command_mix = CommandMixSpec::parse("get:50,set:30,hget:10,incr:10").unwrap();
        let mix_report = run(&cfg, "deadbeef".to_string()).expect("slo command-mix");
        assert_eq!(mix_report.workload, "slo:command-mix");
        assert!(mix_report.slo_report.as_ref().expect("slo").passed);
        let attrs = mix_report
            .command_mix_attribution
            .as_ref()
            .expect("attribution");
        assert!(!attrs.is_empty());
        let sum_pct: f64 = attrs.iter().map(|a| a.cost_times_frequency_pct).sum();
        assert!((sum_pct - 100.0).abs() < 1e-4);

        // 3. SLO-4: ttl-regression
        cfg.slo_mode = Some(SloMode::TtlRegression);
        cfg.ttl_ms = 200;
        let ttl_report = run(&cfg, "deadbeef".to_string()).expect("slo ttl-regression");
        let ttl_slo = ttl_report.slo_report.as_ref().expect("ttl slo");
        assert_eq!(ttl_slo.spec_slo_id, "SLO-4");
        assert!(ttl_slo.baseline_p95_us.is_some());
        assert!(ttl_slo.treatment_p95_us.is_some());
        assert!(ttl_slo.baseline_aa_null.is_some());
        assert!(ttl_slo.treatment_aa_null.is_some());

        // 4. SLO-5: aof-regression (using port_b as baseline)
        cfg.slo_mode = Some(SloMode::AofRegression);
        cfg.baseline_port = Some(port_b);
        let aof_report = run(&cfg, "deadbeef".to_string()).expect("slo aof-regression");
        let aof_slo = aof_report.slo_report.as_ref().expect("aof slo");
        assert_eq!(aof_slo.spec_slo_id, "SLO-5");
        assert!(aof_slo.baseline_aa_null.is_some());
        assert!(aof_slo.treatment_aa_null.is_some());

        // 5. SLO-6: repl-lag (primary port_a + replica port_b sharing KV store)
        cfg.slo_mode = Some(SloMode::ReplLag);
        cfg.replica_port = Some(port_b);
        cfg.burst_size = 20;
        cfg.requests = 60;
        let repl_report = run(&cfg, "deadbeef".to_string()).expect("slo repl-lag");
        let repl_slo = repl_report.slo_report.as_ref().expect("repl slo");
        assert_eq!(repl_slo.spec_slo_id, "SLO-6");
        assert!(
            repl_slo.passed,
            "mock replica catch-up must pass <=250ms: {repl_slo:?}"
        );

        stop_a.store(true, Ordering::Relaxed);
        stop_b.store(true, Ordering::Relaxed);
        let _ = handle_a.join();
        let _ = handle_b.join();
    }

    #[test]
    fn report_contract_keeps_cv_as_provenance_and_emits_median_ci() {
        let samples = [80.0, 100.0, 120.0, 145.0, 175.0, 220.0];
        assert!(coefficient_of_variation_pct(&samples) > 5.0);
        let (low, high) = bootstrap_median_ci(&samples);
        assert!(low <= 132.5 && 132.5 <= high);
        assert_eq!(REPORT_SCHEMA_VERSION, "fr_bench_report/v2");
    }

    #[test]
    fn list_prefill_keeps_batches_from_running_empty() {
        assert_eq!(list_prefill_per_key(100, 10, 1), 11);
        assert_eq!(list_prefill_per_key(1, 10, 16), 17);
    }

    #[test]
    fn request_suffix_rewrites_tail_bytes() {
        assert_eq!(value_for_request(b"xxxxx", 42), b"xxx42".to_vec());
        assert_eq!(value_for_request(b"", 42), b"42".to_vec());
    }

    #[test]
    fn benchmark_key_tracks_command_family() {
        assert_eq!(
            benchmark_key("fr:bench", CommandKind::Get, 9),
            b"fr:bench:string:9".to_vec()
        );
        assert_eq!(
            benchmark_key("fr:bench", CommandKind::Hset, 3),
            b"fr:bench:hash:3".to_vec()
        );
        assert_eq!(
            benchmark_key("fr:bench", CommandKind::IntegerGet, 7),
            b"fr:bench:intstring:7".to_vec()
        );
        assert_eq!(
            benchmark_key("fr:bench", CommandKind::XaddMaxlen, 99),
            b"fr:bench:xadd-maxlen:0".to_vec()
        );
    }

    #[test]
    fn argv_frame_serializes_bulk_array() {
        assert_eq!(
            argv_frame(vec![b"PING".to_vec()]),
            RespFrame::Array(Some(vec![RespFrame::BulkString(Some(b"PING".to_vec()))]))
        );
    }

    #[test]
    fn response_expectations_reject_errors() {
        let error = RespFrame::Error("ERR nope".to_string());
        let ok = RespFrame::SimpleString("OK".to_string());
        let integer = RespFrame::Integer(1);

        assert!(ResponseExpectation::NON_ERROR.validate(&error).is_err());
        assert!(ResponseExpectation::OK.validate(&ok).is_ok());
        assert!(ResponseExpectation::INTEGER.validate(&integer).is_ok());
        assert!(matches!(
            ResponseExpectation::OK.kind,
            ExpectationKind::SimpleOk
        ));
    }
}
