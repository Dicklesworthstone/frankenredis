use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::log_contract::{LogMode, LogOutcome};

pub const PHASE2C_SCHEMA_VERSION: &str = "fr_phase2c_packet_v1";
pub const READY_FOR_IMPL: &str = "READY_FOR_IMPL";
pub const NOT_READY: &str = "NOT READY";
pub const READY_FOR_OPTIMIZATION: &str = "READY_FOR_OPTIMIZATION";

pub const REQUIRED_PACKET_FILES: [&str; 8] = [
    "legacy_anchor_map.md",
    "contract_table.md",
    "fixture_manifest.json",
    "parity_gate.yaml",
    "risk_note.md",
    "parity_report.json",
    "parity_report.raptorq.json",
    "parity_report.decode_proof.json",
];

pub const REQUIRED_MANIFEST_FIELDS: [&str; 15] = [
    "packet_id",
    "legacy_paths",
    "legacy_symbols",
    "state_machine_contract",
    "protocol_contract",
    "command_acl_contract",
    "persistence_replication_contract",
    "error_contract",
    "strict_mode_policy",
    "hardened_mode_policy",
    "excluded_scope",
    "oracle_tests",
    "performance_sentinels",
    "compatibility_risks",
    "raptorq_artifacts",
];

pub const REQUIRED_OPTIMIZATION_ROOT_FILES: [&str; 4] = [
    "run_gate_bench.sh",
    "bench_packets",
    "baseline_hyperfine_multi.json",
    "after_hyperfine_multi.json",
];

pub const REQUIRED_OPTIMIZATION_ROUND_FILES: [&str; 14] = [
    "manifest.json",
    "env.json",
    "repro.lock",
    "optimization_report.md",
    "alien_recommendation_card.md",
    "isomorphism_check.txt",
    "baseline_hyperfine.json",
    "after_hyperfine.json",
    "baseline_output.txt",
    "after_output.txt",
    "baseline_output.sha256",
    "after_output.sha256",
    "baseline_strace.txt",
    "after_strace.txt",
];

const FILE_BIT_LEGACY_ANCHOR_MAP: u16 = 1 << 0;
const FILE_BIT_CONTRACT_TABLE: u16 = 1 << 1;
const FILE_BIT_FIXTURE_MANIFEST: u16 = 1 << 2;
const FILE_BIT_PARITY_GATE: u16 = 1 << 3;
const FILE_BIT_RISK_NOTE: u16 = 1 << 4;
const FILE_BIT_PARITY_REPORT: u16 = 1 << 5;
const FILE_BIT_RAPTORQ_SIDECAR: u16 = 1 << 6;
const FILE_BIT_DECODE_PROOF: u16 = 1 << 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketReadiness {
    ReadyForImpl,
    NotReady,
}

impl PacketReadiness {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadyForImpl => READY_FOR_IMPL,
            Self::NotReady => NOT_READY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    ProceedImpl,
    BlockImpl,
}

impl GateAction {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProceedImpl => "PROCEED_IMPL",
            Self::BlockImpl => "BLOCK_IMPL",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EvidenceTerm {
    pub signal: &'static str,
    pub count: usize,
    pub log_odds_shift: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GateDecisionLedger {
    pub posterior_contract_violation: f64,
    pub expected_loss_proceed: f64,
    pub expected_loss_block: f64,
    pub recommended_action: GateAction,
    pub evidence_terms: Vec<EvidenceTerm>,
}

impl GateDecisionLedger {
    #[must_use]
    pub fn default_prior() -> Self {
        let posterior_contract_violation = 0.01_f64;
        let expected_loss_proceed = posterior_contract_violation * 100.0_f64;
        let expected_loss_block = (posterior_contract_violation * 1.0_f64)
            + ((1.0_f64 - posterior_contract_violation) * 8.0_f64);
        Self {
            posterior_contract_violation,
            expected_loss_proceed,
            expected_loss_block,
            recommended_action: GateAction::ProceedImpl,
            evidence_terms: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PacketValidationReport {
    pub packet_id: String,
    pub schema_version: Option<String>,
    pub readiness: PacketReadiness,
    pub missing_files: Vec<String>,
    pub missing_fields: Vec<String>,
    pub errors: Vec<String>,
    pub decision_ledger: GateDecisionLedger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptimizationGateStatus {
    Ready,
    NotReady,
}

impl OptimizationGateStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => READY_FOR_OPTIMIZATION,
            Self::NotReady => NOT_READY,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OptimizationRoundReport {
    pub round_id: String,
    pub claim_id: Option<String>,
    pub evidence_id: Option<String>,
    pub baseline_mean_seconds: Option<f64>,
    pub after_mean_seconds: Option<f64>,
    pub delta_percent: Option<f64>,
    pub missing_files: Vec<String>,
    pub errors: Vec<String>,
}

impl OptimizationRoundReport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.missing_files.is_empty() && self.errors.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OptimizationGateReport {
    pub root: PathBuf,
    pub status: OptimizationGateStatus,
    pub baseline_mean_seconds: Option<f64>,
    pub after_mean_seconds: Option<f64>,
    pub missing_files: Vec<String>,
    pub errors: Vec<String>,
    pub rounds: Vec<OptimizationRoundReport>,
}

impl PacketValidationReport {
    #[must_use]
    pub fn is_ready_for_impl(&self) -> bool {
        self.readiness == PacketReadiness::ReadyForImpl
    }
}

pub fn discover_phase2c_packets(root: &Path) -> Result<Vec<PathBuf>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    if !root.is_dir() {
        return Err(format!(
            "phase2c root is not a directory: {}",
            root.display()
        ));
    }

    let mut packets = fs::read_dir(root)
        .map_err(|err| format!("failed to read phase2c root {}: {err}", root.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            if name.starts_with("FR-P2C-") {
                Some(path)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    packets.sort();
    Ok(packets)
}

pub fn validate_phase2c_tree(root: &Path) -> Result<Vec<PacketValidationReport>, String> {
    let packet_dirs = discover_phase2c_packets(root)?;
    validate_phase2c_packets(&packet_dirs)
}

pub fn validate_phase2c_packets(
    packet_dirs: &[PathBuf],
) -> Result<Vec<PacketValidationReport>, String> {
    if packet_dirs.is_empty() {
        return Ok(Vec::new());
    }

    let workers = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .min(packet_dirs.len());

    if workers <= 1 || packet_dirs.len() < 4 {
        let mut reports = validate_phase2c_packets_serial(packet_dirs)?;
        reports.sort_by(|a, b| a.packet_id.cmp(&b.packet_id));
        return Ok(reports);
    }

    let chunk_size = packet_dirs.len().div_ceil(workers);
    let handles = packet_dirs
        .chunks(chunk_size)
        .map(|chunk| {
            let chunk_dirs = chunk.to_vec();
            thread::spawn(move || validate_phase2c_packets_serial(&chunk_dirs))
        })
        .collect::<Vec<_>>();

    let mut reports = Vec::with_capacity(packet_dirs.len());
    for handle in handles {
        let chunk_reports = handle
            .join()
            .map_err(|_| "phase2c validation worker panicked".to_string())??;
        reports.extend(chunk_reports);
    }
    reports.sort_by(|a, b| a.packet_id.cmp(&b.packet_id));
    Ok(reports)
}

#[derive(Debug, Clone)]
struct HyperfineSummary {
    command: String,
    mean_seconds: f64,
    sample_count: usize,
}

pub fn validate_phase2c_optimization_gate(root: &Path) -> Result<OptimizationGateReport, String> {
    let mut report = OptimizationGateReport {
        root: root.to_path_buf(),
        status: OptimizationGateStatus::NotReady,
        baseline_mean_seconds: None,
        after_mean_seconds: None,
        missing_files: Vec::new(),
        errors: Vec::new(),
        rounds: Vec::new(),
    };

    if root.exists() && !root.is_dir() {
        return Err(format!(
            "optimization gate root is not a directory: {}",
            root.display()
        ));
    }

    for required in REQUIRED_OPTIMIZATION_ROOT_FILES {
        let path = root.join(required);
        if required == "bench_packets" {
            if !path.is_dir() {
                report.missing_files.push(required.to_string());
            }
        } else if !path.is_file() {
            report.missing_files.push(required.to_string());
        }
    }

    let run_gate_bench_path = root.join("run_gate_bench.sh");
    if run_gate_bench_path.is_file() {
        match fs::read_to_string(&run_gate_bench_path) {
            Ok(script) => {
                if !script.contains("phase2c_schema_gate") {
                    report.errors.push(format!(
                        "{} does not invoke phase2c_schema_gate",
                        run_gate_bench_path.display()
                    ));
                }
                if !script.contains("bench_packets") {
                    report.errors.push(format!(
                        "{} does not include bench_packets corpus",
                        run_gate_bench_path.display()
                    ));
                }
            }
            Err(err) => report.errors.push(format!(
                "failed to read {}: {err}",
                run_gate_bench_path.display()
            )),
        }
    }

    if let Some(summary) = parse_hyperfine_summary_if_present(
        &root.join("baseline_hyperfine_multi.json"),
        &mut report.errors,
    ) {
        if !summary.command.contains("run_gate_bench.sh") {
            report.errors.push(format!(
                "baseline_hyperfine_multi.json command should invoke run_gate_bench.sh, got '{}'",
                summary.command
            ));
        }
        if summary.sample_count < 10 {
            report.errors.push(format!(
                "baseline_hyperfine_multi.json expected >=10 samples, got {}",
                summary.sample_count
            ));
        }
        report.baseline_mean_seconds = Some(summary.mean_seconds);
    }

    if let Some(summary) = parse_hyperfine_summary_if_present(
        &root.join("after_hyperfine_multi.json"),
        &mut report.errors,
    ) {
        if !summary.command.contains("run_gate_bench.sh") {
            report.errors.push(format!(
                "after_hyperfine_multi.json command should invoke run_gate_bench.sh, got '{}'",
                summary.command
            ));
        }
        if summary.sample_count < 10 {
            report.errors.push(format!(
                "after_hyperfine_multi.json expected >=10 samples, got {}",
                summary.sample_count
            ));
        }
        report.after_mean_seconds = Some(summary.mean_seconds);
    }

    let bench_packets_root = root.join("bench_packets");
    if bench_packets_root.is_dir() {
        let mut valid_count = 0_usize;
        let mut invalid_count = 0_usize;
        let mut entries = fs::read_dir(&bench_packets_root).map_err(|err| {
            format!(
                "failed to read bench packet corpus {}: {err}",
                bench_packets_root.display()
            )
        })?;
        entries.try_for_each(|entry| -> Result<(), String> {
            let entry = entry.map_err(|err| {
                format!(
                    "failed to read bench packet entry {}: {err}",
                    bench_packets_root.display()
                )
            })?;
            let path = entry.path();
            if !path.is_dir() {
                return Ok(());
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.contains("VALID") {
                valid_count += 1;
            }
            if name.contains("INVALID") {
                invalid_count += 1;
            }
            Ok(())
        })?;
        if valid_count == 0 || invalid_count == 0 {
            report.errors.push(format!(
                "bench_packets corpus must include both VALID and INVALID suites (valid={valid_count}, invalid={invalid_count})"
            ));
        }
    }

    let round_dirs = discover_canonical_optimization_rounds(root)?;
    if round_dirs.is_empty() {
        report.errors.push(format!(
            "no canonical optimization rounds found under {} (expected round_*/manifest.json)",
            root.display()
        ));
    }

    for round_dir in round_dirs {
        let round_report = validate_optimization_round(&round_dir)?;
        if !round_report.is_ready() {
            report.errors.push(format!(
                "optimization round {} is incomplete",
                round_report.round_id
            ));
        }
        report.rounds.push(round_report);
    }

    if report.missing_files.is_empty() && report.errors.is_empty() {
        report.status = OptimizationGateStatus::Ready;
    }

    Ok(report)
}

fn discover_canonical_optimization_rounds(root: &Path) -> Result<Vec<PathBuf>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut round_dirs = fs::read_dir(root)
        .map_err(|err| format!("failed to read optimization root {}: {err}", root.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            if !name.starts_with("round_") {
                return None;
            }
            if path.join("manifest.json").is_file() {
                Some(path)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    round_dirs.sort();
    Ok(round_dirs)
}

fn validate_optimization_round(round_dir: &Path) -> Result<OptimizationRoundReport, String> {
    if !round_dir.exists() {
        return Err(format!(
            "optimization round directory does not exist: {}",
            round_dir.display()
        ));
    }
    if !round_dir.is_dir() {
        return Err(format!(
            "optimization round path is not a directory: {}",
            round_dir.display()
        ));
    }

    let round_id = round_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            format!(
                "invalid optimization round directory: {}",
                round_dir.display()
            )
        })?
        .to_string();

    let mut report = OptimizationRoundReport {
        round_id,
        claim_id: None,
        evidence_id: None,
        baseline_mean_seconds: None,
        after_mean_seconds: None,
        delta_percent: None,
        missing_files: Vec::new(),
        errors: Vec::new(),
    };

    for required in REQUIRED_OPTIMIZATION_ROUND_FILES {
        let path = round_dir.join(required);
        if !path.is_file() {
            report.missing_files.push(required.to_string());
        }
    }

    let manifest_path = round_dir.join("manifest.json");
    if manifest_path.is_file() {
        match parse_json_file(&manifest_path) {
            Ok(value) => validate_optimization_round_manifest(round_dir, &value, &mut report),
            Err(err) => report.errors.push(err),
        }
    }

    if let Some(summary) = parse_hyperfine_summary_if_present(
        &round_dir.join("baseline_hyperfine.json"),
        &mut report.errors,
    ) {
        report.baseline_mean_seconds = Some(summary.mean_seconds);
    }

    if let Some(summary) = parse_hyperfine_summary_if_present(
        &round_dir.join("after_hyperfine.json"),
        &mut report.errors,
    ) {
        report.after_mean_seconds = Some(summary.mean_seconds);
    }

    let isomorphism_path = round_dir.join("isomorphism_check.txt");
    if isomorphism_path.is_file() {
        match fs::read_to_string(&isomorphism_path) {
            Ok(raw) => {
                if !raw.contains("isomorphism_output_match=1") {
                    report.errors.push(format!(
                        "{} must include 'isomorphism_output_match=1'",
                        isomorphism_path.display()
                    ));
                }
            }
            Err(err) => report.errors.push(format!(
                "failed to read {}: {err}",
                isomorphism_path.display()
            )),
        }
    }

    let card_path = round_dir.join("alien_recommendation_card.md");
    if card_path.is_file() {
        match fs::read_to_string(&card_path) {
            Ok(raw) => {
                if let Some(claim_id) = report.claim_id.as_deref()
                    && !raw.contains(claim_id)
                {
                    report.errors.push(format!(
                        "{} must reference claim_id '{claim_id}'",
                        card_path.display()
                    ));
                }
                if let Some(evidence_id) = report.evidence_id.as_deref()
                    && !raw.contains(evidence_id)
                {
                    report.errors.push(format!(
                        "{} must reference evidence_id '{evidence_id}'",
                        card_path.display()
                    ));
                }
            }
            Err(err) => report
                .errors
                .push(format!("failed to read {}: {err}", card_path.display())),
        }
    }

    let report_path = round_dir.join("optimization_report.md");
    if report_path.is_file() {
        match fs::read_to_string(&report_path) {
            Ok(raw) => {
                if !raw.contains("Delta:") {
                    report.errors.push(format!(
                        "{} missing performance delta line",
                        report_path.display()
                    ));
                }
                if !raw.contains("Isomorphism:") {
                    report.errors.push(format!(
                        "{} missing isomorphism line",
                        report_path.display()
                    ));
                }
            }
            Err(err) => report
                .errors
                .push(format!("failed to read {}: {err}", report_path.display())),
        }
    }

    Ok(report)
}

fn validate_optimization_round_manifest(
    round_dir: &Path,
    manifest: &Value,
    report: &mut OptimizationRoundReport,
) {
    let Some(object) = manifest.as_object() else {
        report
            .errors
            .push("optimization manifest must be a JSON object".to_string());
        return;
    };

    match object.get("claim_id").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => report.claim_id = Some(value.to_string()),
        _ => report
            .errors
            .push("manifest.claim_id must be a non-empty string".to_string()),
    }
    match object.get("evidence_id").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => report.evidence_id = Some(value.to_string()),
        _ => report
            .errors
            .push("manifest.evidence_id must be a non-empty string".to_string()),
    }
    match object.get("delta_percent").and_then(Value::as_f64) {
        Some(value) if value.is_finite() => report.delta_percent = Some(value),
        _ => report
            .errors
            .push("manifest.delta_percent must be a finite number".to_string()),
    }

    validate_optimization_manifest_section(round_dir, object, report, "baseline");
    validate_optimization_manifest_section(round_dir, object, report, "after");

    let isomorphism_ref = object.get("isomorphism").and_then(Value::as_str);
    match isomorphism_ref {
        Some(value) if !value.trim().is_empty() => {
            if !round_dir.join(value).is_file() {
                report.errors.push(format!(
                    "manifest.isomorphism references missing file '{}'",
                    value
                ));
            }
        }
        _ => report
            .errors
            .push("manifest.isomorphism must be a non-empty string".to_string()),
    }

    match object.get("source_files").and_then(Value::as_array) {
        Some(files) if !files.is_empty() => {}
        _ => report
            .errors
            .push("manifest.source_files must contain at least one entry".to_string()),
    }
}

fn validate_optimization_manifest_section(
    round_dir: &Path,
    manifest: &serde_json::Map<String, Value>,
    report: &mut OptimizationRoundReport,
    section_name: &'static str,
) {
    let Some(section) = manifest.get(section_name).and_then(Value::as_object) else {
        report
            .errors
            .push(format!("manifest.{section_name} must be an object"));
        return;
    };

    match section.get("hyperfine").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => {
            if !round_dir.join(value).is_file() {
                report.errors.push(format!(
                    "manifest.{section_name}.hyperfine references missing file '{}'",
                    value
                ));
            }
        }
        _ => report.errors.push(format!(
            "manifest.{section_name}.hyperfine must be a non-empty string"
        )),
    }
    match section.get("strace").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => {
            if !round_dir.join(value).is_file() {
                report.errors.push(format!(
                    "manifest.{section_name}.strace references missing file '{}'",
                    value
                ));
            }
        }
        _ => report.errors.push(format!(
            "manifest.{section_name}.strace must be a non-empty string"
        )),
    }
    match section.get("stdout_sha256").and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => {}
        _ => report.errors.push(format!(
            "manifest.{section_name}.stdout_sha256 must be a non-empty string"
        )),
    }
    match section.get("mean_seconds").and_then(Value::as_f64) {
        Some(value) if value.is_finite() && value > 0.0_f64 => {}
        _ => report.errors.push(format!(
            "manifest.{section_name}.mean_seconds must be a positive number"
        )),
    }
}

fn parse_hyperfine_summary_if_present(
    path: &Path,
    errors: &mut Vec<String>,
) -> Option<HyperfineSummary> {
    if !path.is_file() {
        return None;
    }
    match parse_hyperfine_summary(path) {
        Ok(summary) => Some(summary),
        Err(err) => {
            errors.push(err);
            None
        }
    }
}

fn parse_hyperfine_summary(path: &Path) -> Result<HyperfineSummary, String> {
    let value = parse_json_file(path)?;
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!(
                "invalid hyperfine JSON {}: missing results[]",
                path.display()
            )
        })?;
    let first = results
        .first()
        .ok_or_else(|| format!("invalid hyperfine JSON {}: empty results[]", path.display()))?;
    let command = first
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("invalid hyperfine JSON {}: missing command", path.display()))?
        .to_string();
    let mean_seconds = first
        .get("mean")
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("invalid hyperfine JSON {}: missing mean", path.display()))?;
    if !mean_seconds.is_finite() || mean_seconds <= 0.0_f64 {
        return Err(format!(
            "invalid hyperfine mean in {}: expected positive finite number, got {mean_seconds}",
            path.display()
        ));
    }
    let sample_count = first
        .get("times")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    Ok(HyperfineSummary {
        command,
        mean_seconds,
        sample_count,
    })
}

pub fn validate_phase2c_packet(packet_dir: &Path) -> Result<PacketValidationReport, String> {
    if !packet_dir.exists() {
        return Err(format!(
            "packet directory does not exist: {}",
            packet_dir.display()
        ));
    }
    if !packet_dir.is_dir() {
        return Err(format!(
            "packet path is not a directory: {}",
            packet_dir.display()
        ));
    }

    let packet_id = packet_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid packet directory name: {}", packet_dir.display()))?
        .to_string();

    let mut report = PacketValidationReport {
        packet_id: packet_id.clone(),
        schema_version: None,
        readiness: PacketReadiness::NotReady,
        missing_files: Vec::new(),
        missing_fields: Vec::new(),
        errors: Vec::new(),
        decision_ledger: GateDecisionLedger::default_prior(),
    };

    let file_mask = collect_packet_file_mask(packet_dir)?;

    for required in REQUIRED_PACKET_FILES {
        let required_bit =
            file_presence_bit(required).expect("required phase2c file should have a mapped bit");
        if file_mask & required_bit == 0 {
            report.missing_files.push(required.to_string());
        }
    }

    let mut parity_report_readiness = None::<String>;

    let fixture_manifest_path = packet_dir.join("fixture_manifest.json");
    if file_mask & FILE_BIT_FIXTURE_MANIFEST != 0 {
        match parse_json_file(&fixture_manifest_path) {
            Ok(value) => validate_fixture_manifest(&packet_id, &value, &mut report),
            Err(err) => report.errors.push(err),
        }
    }

    let parity_report_path = packet_dir.join("parity_report.json");
    if file_mask & FILE_BIT_PARITY_REPORT != 0 {
        match parse_json_file(&parity_report_path) {
            Ok(value) => {
                parity_report_readiness = validate_parity_report(&packet_id, &value, &mut report);
            }
            Err(err) => report.errors.push(err),
        }
    }

    let raptorq_path = packet_dir.join("parity_report.raptorq.json");
    if file_mask & FILE_BIT_RAPTORQ_SIDECAR != 0 {
        match parse_json_file(&raptorq_path) {
            Ok(value) => validate_raptorq_sidecar(&value, &mut report),
            Err(err) => report.errors.push(err),
        }
    }

    let decode_proof_path = packet_dir.join("parity_report.decode_proof.json");
    if file_mask & FILE_BIT_DECODE_PROOF != 0 {
        match parse_json_file(&decode_proof_path) {
            Ok(value) => validate_decode_proof(&packet_id, &value, &mut report),
            Err(err) => report.errors.push(err),
        }
    }

    if report.missing_files.is_empty()
        && report.missing_fields.is_empty()
        && report.errors.is_empty()
    {
        report.readiness = PacketReadiness::ReadyForImpl;
    }

    match (report.readiness, parity_report_readiness.as_deref()) {
        (PacketReadiness::ReadyForImpl, Some(READY_FOR_IMPL)) => {}
        (PacketReadiness::ReadyForImpl, Some(other)) => {
            report.errors.push(format!(
                "parity_report.json.readiness expected '{READY_FOR_IMPL}', got '{other}'"
            ));
            report.readiness = PacketReadiness::NotReady;
        }
        (PacketReadiness::ReadyForImpl, None) => {
            report
                .errors
                .push("parity_report.json.readiness missing".to_string());
            report.readiness = PacketReadiness::NotReady;
        }
        (PacketReadiness::NotReady, Some(NOT_READY)) => {}
        (PacketReadiness::NotReady, Some(other)) => {
            report.errors.push(format!(
                "parity_report.json.readiness expected '{NOT_READY}' when mandatory contract data is missing; got '{other}'"
            ));
        }
        (PacketReadiness::NotReady, None) => {}
    }

    report.decision_ledger = build_gate_decision_ledger(&report);

    Ok(report)
}

fn validate_phase2c_packets_serial(
    packet_dirs: &[PathBuf],
) -> Result<Vec<PacketValidationReport>, String> {
    packet_dirs
        .iter()
        .map(|dir| validate_phase2c_packet(dir))
        .collect()
}

fn build_gate_decision_ledger(report: &PacketValidationReport) -> GateDecisionLedger {
    // Prior assumes contract violations are rare if a packet is maintained, but expensive.
    let mut log_odds = (0.01_f64 / 0.99_f64).ln();
    let mut evidence_terms = Vec::new();

    if !report.missing_files.is_empty() {
        let shift = 1.25_f64 * report.missing_files.len() as f64;
        log_odds += shift;
        evidence_terms.push(EvidenceTerm {
            signal: "missing_files",
            count: report.missing_files.len(),
            log_odds_shift: shift,
        });
    }
    if !report.missing_fields.is_empty() {
        let shift = 1.05_f64 * report.missing_fields.len() as f64;
        log_odds += shift;
        evidence_terms.push(EvidenceTerm {
            signal: "missing_fields",
            count: report.missing_fields.len(),
            log_odds_shift: shift,
        });
    }
    if !report.errors.is_empty() {
        let shift = 1.55_f64 * report.errors.len() as f64;
        log_odds += shift;
        evidence_terms.push(EvidenceTerm {
            signal: "validation_errors",
            count: report.errors.len(),
            log_odds_shift: shift,
        });
    }

    let posterior_contract_violation = 1.0_f64 / (1.0_f64 + (-log_odds).exp());
    let expected_loss_proceed = posterior_contract_violation * 100.0_f64;
    let expected_loss_block = (posterior_contract_violation * 1.0_f64)
        + ((1.0_f64 - posterior_contract_violation) * 8.0_f64);
    let recommended_action = if report.readiness == PacketReadiness::NotReady {
        // Fail-closed gate: strict contract violations always block implementation entry.
        GateAction::BlockImpl
    } else if expected_loss_proceed <= expected_loss_block {
        GateAction::ProceedImpl
    } else {
        GateAction::BlockImpl
    };

    GateDecisionLedger {
        posterior_contract_violation,
        expected_loss_proceed,
        expected_loss_block,
        recommended_action,
        evidence_terms,
    }
}

fn validate_fixture_manifest(
    packet_id: &str,
    manifest: &Value,
    report: &mut PacketValidationReport,
) {
    let Some(object) = manifest.as_object() else {
        report
            .errors
            .push("fixture_manifest.json must be a JSON object".to_string());
        return;
    };

    let schema_version = object.get("schema_version").and_then(Value::as_str);
    match schema_version {
        Some(version) => {
            report.schema_version = Some(version.to_string());
            if version != PHASE2C_SCHEMA_VERSION {
                report.errors.push(format!(
                    "fixture_manifest.json.schema_version expected '{PHASE2C_SCHEMA_VERSION}', got '{version}'"
                ));
            }
        }
        None => report
            .missing_fields
            .push("fixture_manifest.schema_version".to_string()),
    }

    for field in REQUIRED_MANIFEST_FIELDS {
        match object.get(field) {
            Some(value) if is_present(value) => {}
            _ => report
                .missing_fields
                .push(format!("fixture_manifest.{field}")),
        }
    }

    if let Some(value) = object.get("packet_id").and_then(Value::as_str)
        && value != packet_id
    {
        report.errors.push(format!(
            "fixture_manifest.packet_id expected '{packet_id}', got '{value}'"
        ));
    }
}

fn validate_parity_report(
    packet_id: &str,
    parity_report: &Value,
    report: &mut PacketValidationReport,
) -> Option<String> {
    let Some(object) = parity_report.as_object() else {
        report
            .errors
            .push("parity_report.json must be a JSON object".to_string());
        return None;
    };

    match object.get("schema_version").and_then(Value::as_str) {
        Some(version) if version == PHASE2C_SCHEMA_VERSION => {}
        Some(version) => report.errors.push(format!(
            "parity_report.json.schema_version expected '{PHASE2C_SCHEMA_VERSION}', got '{version}'"
        )),
        None => report
            .missing_fields
            .push("parity_report.schema_version".to_string()),
    }

    match object.get("packet_id").and_then(Value::as_str) {
        Some(value) if value == packet_id => {}
        Some(value) => report.errors.push(format!(
            "parity_report.json.packet_id expected '{packet_id}', got '{value}'"
        )),
        None => report
            .missing_fields
            .push("parity_report.packet_id".to_string()),
    }

    match object.get("missing_mandatory_fields") {
        Some(Value::Array(_)) => {}
        Some(_) => report
            .errors
            .push("parity_report.json.missing_mandatory_fields must be an array".to_string()),
        None => report
            .missing_fields
            .push("parity_report.missing_mandatory_fields".to_string()),
    }

    match object.get("readiness").and_then(Value::as_str) {
        Some(value) => Some(value.to_string()),
        None => {
            report
                .missing_fields
                .push("parity_report.readiness".to_string());
            None
        }
    }
}

fn validate_raptorq_sidecar(sidecar: &Value, report: &mut PacketValidationReport) {
    let Some(object) = sidecar.as_object() else {
        report
            .errors
            .push("parity_report.raptorq.json must be a JSON object".to_string());
        return;
    };

    for key in [
        "artifact_id",
        "artifact_type",
        "source_hash",
        "raptorq",
        "scrub",
    ] {
        match object.get(key) {
            Some(value) if is_present(value) => {}
            _ => report
                .missing_fields
                .push(format!("parity_report.raptorq.{key}")),
        }
    }

    match object.get("decode_proofs") {
        Some(Value::Array(_)) => {}
        Some(_) => report
            .errors
            .push("parity_report.raptorq.json.decode_proofs must be an array".to_string()),
        None => report
            .missing_fields
            .push("parity_report.raptorq.decode_proofs".to_string()),
    }

    if let Some(raptorq) = object.get("raptorq") {
        let Some(raptorq_obj) = raptorq.as_object() else {
            report
                .errors
                .push("parity_report.raptorq.json.raptorq must be a JSON object".to_string());
            return;
        };
        for key in ["k", "repair_symbols", "overhead_ratio", "symbol_hashes"] {
            match raptorq_obj.get(key) {
                Some(value) if is_present(value) => {}
                _ => report
                    .missing_fields
                    .push(format!("parity_report.raptorq.raptorq.{key}")),
            }
        }
    }

    if let Some(scrub) = object.get("scrub") {
        let Some(scrub_obj) = scrub.as_object() else {
            report
                .errors
                .push("parity_report.raptorq.json.scrub must be a JSON object".to_string());
            return;
        };
        for key in ["last_ok_unix_ms", "status"] {
            match scrub_obj.get(key) {
                Some(value) if is_present(value) => {}
                _ => report
                    .missing_fields
                    .push(format!("parity_report.raptorq.scrub.{key}")),
            }
        }
    }
}

fn validate_decode_proof(
    packet_id: &str,
    decode_proof: &Value,
    report: &mut PacketValidationReport,
) {
    let Some(object) = decode_proof.as_object() else {
        report
            .errors
            .push("parity_report.decode_proof.json must be a JSON object".to_string());
        return;
    };

    match object.get("schema_version").and_then(Value::as_str) {
        Some(version) if version == PHASE2C_SCHEMA_VERSION => {}
        Some(version) => report.errors.push(format!(
            "parity_report.decode_proof.json.schema_version expected '{PHASE2C_SCHEMA_VERSION}', got '{version}'"
        )),
        None => report
            .missing_fields
            .push("parity_report.decode_proof.schema_version".to_string()),
    }

    match object.get("packet_id").and_then(Value::as_str) {
        Some(value) if value == packet_id => {}
        Some(value) => report.errors.push(format!(
            "parity_report.decode_proof.json.packet_id expected '{packet_id}', got '{value}'"
        )),
        None => report
            .missing_fields
            .push("parity_report.decode_proof.packet_id".to_string()),
    }

    match object.get("decode_proofs") {
        Some(Value::Array(_)) => {}
        Some(_) => report
            .errors
            .push("parity_report.decode_proof.json.decode_proofs must be an array".to_string()),
        None => report
            .missing_fields
            .push("parity_report.decode_proof.decode_proofs".to_string()),
    }
}

fn parse_json_file(path: &Path) -> Result<Value, String> {
    let raw = fs::read(path).map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    serde_json::from_slice::<Value>(&raw)
        .map_err(|err| format!("invalid JSON {}: {err}", path.display()))
}

fn file_presence_bit(file_name: &str) -> Option<u16> {
    match file_name {
        "legacy_anchor_map.md" => Some(FILE_BIT_LEGACY_ANCHOR_MAP),
        "contract_table.md" => Some(FILE_BIT_CONTRACT_TABLE),
        "fixture_manifest.json" => Some(FILE_BIT_FIXTURE_MANIFEST),
        "parity_gate.yaml" => Some(FILE_BIT_PARITY_GATE),
        "risk_note.md" => Some(FILE_BIT_RISK_NOTE),
        "parity_report.json" => Some(FILE_BIT_PARITY_REPORT),
        "parity_report.raptorq.json" => Some(FILE_BIT_RAPTORQ_SIDECAR),
        "parity_report.decode_proof.json" => Some(FILE_BIT_DECODE_PROOF),
        _ => None,
    }
}

fn collect_packet_file_mask(packet_dir: &Path) -> Result<u16, String> {
    let entries = fs::read_dir(packet_dir).map_err(|err| {
        format!(
            "failed to scan packet directory {}: {err}",
            packet_dir.display()
        )
    })?;
    let mut file_mask = 0_u16;

    for entry in entries {
        let entry = entry.map_err(|err| {
            format!(
                "failed to read packet entry {}: {err}",
                packet_dir.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|err| {
            format!(
                "failed to inspect packet entry type in {}: {err}",
                packet_dir.display()
            )
        })?;
        let is_file = if file_type.is_file() {
            true
        } else if file_type.is_symlink() {
            // Preserve Path::is_file semantics for symlinked artifacts.
            entry.path().is_file()
        } else {
            false
        };
        if !is_file {
            continue;
        }

        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if let Some(bit) = file_presence_bit(file_name) {
            file_mask |= bit;
        }
    }

    Ok(file_mask)
}

fn is_present(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
        _ => true,
    }
}

pub const PHASE2C_EVIDENCE_SCHEMA_VERSION: &str = "fr_phase2c_evidence_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceClass {
    LiveOracle,
    Model,
    Fixture,
    Restart,
    Topology,
    Optimization,
}

impl EvidenceClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LiveOracle => "live_oracle",
            Self::Model => "model",
            Self::Fixture => "fixture",
            Self::Restart => "restart",
            Self::Topology => "topology",
            Self::Optimization => "optimization",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum V1Gate {
    G2,
    G3,
    G4,
    G6,
}

impl V1Gate {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::G2 => "G2",
            Self::G3 => "G3",
            Self::G4 => "G4",
            Self::G6 => "G6",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceRowKind {
    ContractRow,
    ThreatRow,
    UnitScenario,
    E2eScenario,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParityEvidenceStatus {
    Proven,
    Blocked,
}

impl ParityEvidenceStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proven => "PROVEN",
            Self::Blocked => "BLOCKED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceRowRequirement {
    pub row_id: String,
    pub packet_id: String,
    pub kind: TraceRowKind,
    pub related_contract_rows: Vec<String>,
    pub related_threat_rows: Vec<String>,
    pub required_modes: Vec<LogMode>,
    pub required_classes: Vec<EvidenceClass>,
    pub required_gates: Vec<V1Gate>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticEvidenceRef {
    pub category: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketTraceInventory {
    pub packet_id: String,
    pub parity_report_readiness: Option<String>,
    pub parity_report_strict_status: Option<String>,
    pub parity_report_hardened_status: Option<String>,
    pub parity_report_sha256: Option<String>,
    pub sidecar_declared_source_hash: Option<String>,
    pub sidecar_source_hash_matches: bool,
    pub expected_fixtures: Vec<String>,
    pub static_evidence_refs: Vec<StaticEvidenceRef>,
    pub contract_rows: Vec<TraceRowRequirement>,
    pub threat_rows: Vec<TraceRowRequirement>,
    pub unit_scenarios: Vec<TraceRowRequirement>,
    pub e2e_scenarios: Vec<TraceRowRequirement>,
}

impl PacketTraceInventory {
    #[must_use]
    pub fn all_rows(&self) -> Vec<&TraceRowRequirement> {
        let mut out = Vec::with_capacity(
            self.contract_rows.len()
                + self.threat_rows.len()
                + self.unit_scenarios.len()
                + self.e2e_scenarios.len(),
        );
        out.extend(self.contract_rows.iter());
        out.extend(self.threat_rows.iter());
        out.extend(self.unit_scenarios.iter());
        out.extend(self.e2e_scenarios.iter());
        out
    }

    #[must_use]
    pub fn total_scenario_ids(&self) -> usize {
        self.unit_scenarios.len() + self.e2e_scenarios.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RowPolicyOverride {
    KnownMismatch {
        tracking_ref: String,
        reason: String,
    },
    SupersededGoal {
        decision_ref: String,
        reason: String,
    },
    Unmapped {
        reason: String,
    },
    ModelScoped {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowAssertion {
    pub row_id: String,
    pub actual_case: String,
    pub observed_effect: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutedEvidenceRecord {
    pub schema_version: String,
    pub record_id: String,
    pub packet_id: String,
    pub candidate_sha256: String,
    pub source_revision: String,
    pub test_binary: String,
    pub selector: String,
    pub actual_cases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture_digest: Option<String>,
    pub mode: LogMode,
    pub seed: u64,
    pub observed_event: String,
    pub expected_digest: String,
    pub actual_digest: String,
    pub outcome: LogOutcome,
    pub evidence_class: EvidenceClass,
    pub gates: Vec<V1Gate>,
    pub raw_receipt_path: String,
    pub asserted_rows: Vec<RowAssertion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketEvidenceManifest {
    pub schema_version: String,
    pub candidate_sha256: String,
    pub source_revision: String,
    pub records: Vec<ExecutedEvidenceRecord>,
    #[serde(default)]
    pub policy_overrides: BTreeMap<String, RowPolicyOverride>,
}

impl PacketEvidenceManifest {
    #[must_use]
    pub fn empty(candidate_sha256: impl Into<String>, source_revision: impl Into<String>) -> Self {
        Self {
            schema_version: PHASE2C_EVIDENCE_SCHEMA_VERSION.to_string(),
            candidate_sha256: candidate_sha256.into(),
            source_revision: source_revision.into(),
            records: Vec::new(),
            policy_overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticEvidenceLabelKind {
    RealTestFn,
    IgnoredTestFn,
    OptimizationLabel,
    LogFixtureLabel,
    UnknownSymbol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityReportEvidenceAudit {
    pub category: String,
    pub label: String,
    pub status: StaticEvidenceLabelKind,
    pub source_locations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestSymbolEntry {
    pub source_file: String,
    pub is_ignored: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TestSymbolCatalog {
    pub test_fns: BTreeMap<String, Vec<TestSymbolEntry>>,
    pub log_fixture_labels: BTreeMap<String, Vec<String>>,
    pub script_paths: BTreeSet<String>,
}

impl TestSymbolCatalog {
    pub fn scan_workspace(repo_root: &Path) -> Result<Self, String> {
        let mut catalog = Self::default();
        let crates_dir = repo_root.join("crates");
        if crates_dir.is_dir() {
            scan_rust_sources_recursive(repo_root, &crates_dir, &mut catalog)?;
        }
        let scripts_dir = repo_root.join("scripts");
        if scripts_dir.is_dir() {
            scan_scripts_recursive(repo_root, &scripts_dir, &mut catalog)?;
        }
        Ok(catalog)
    }

    pub fn register_test_fn(
        &mut self,
        name: impl Into<String>,
        source_file: impl Into<String>,
        is_ignored: bool,
    ) {
        self.test_fns
            .entry(name.into())
            .or_default()
            .push(TestSymbolEntry {
                source_file: source_file.into(),
                is_ignored,
            });
    }

    pub fn register_log_fixture_label(
        &mut self,
        label: impl Into<String>,
        source_file: impl Into<String>,
    ) {
        self.log_fixture_labels
            .entry(label.into())
            .or_default()
            .push(source_file.into());
    }

    pub fn register_script_path(&mut self, rel_path: impl Into<String>) {
        self.script_paths.insert(rel_path.into());
    }

    #[must_use]
    pub fn classify_static_label(&self, category: &str, label: &str) -> ParityReportEvidenceAudit {
        if let Some(entries) = self.test_fns.get(label) {
            let any_active = entries.iter().any(|entry| !entry.is_ignored);
            let locations = entries
                .iter()
                .map(|entry| entry.source_file.clone())
                .collect::<Vec<_>>();
            return ParityReportEvidenceAudit {
                category: category.to_string(),
                label: label.to_string(),
                status: if any_active {
                    StaticEvidenceLabelKind::RealTestFn
                } else {
                    StaticEvidenceLabelKind::IgnoredTestFn
                },
                source_locations: locations,
            };
        }

        if let Some(locations) = self.log_fixture_labels.get(label) {
            return ParityReportEvidenceAudit {
                category: category.to_string(),
                label: label.to_string(),
                status: StaticEvidenceLabelKind::LogFixtureLabel,
                source_locations: locations.clone(),
            };
        }

        if category == "optimization"
            || label.starts_with("LEV-")
            || label.ends_with("_isomorphism_check")
            || label.ends_with("_isomorphism_report")
        {
            return ParityReportEvidenceAudit {
                category: category.to_string(),
                label: label.to_string(),
                status: StaticEvidenceLabelKind::OptimizationLabel,
                source_locations: Vec::new(),
            };
        }

        ParityReportEvidenceAudit {
            category: category.to_string(),
            label: label.to_string(),
            status: StaticEvidenceLabelKind::UnknownSymbol,
            source_locations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RowDisposition {
    Proven {
        supporting_records: Vec<String>,
        observed_classes: Vec<EvidenceClass>,
        observed_modes: Vec<LogMode>,
        observed_gates: Vec<V1Gate>,
    },
    MissingProof {
        missing_modes: Vec<LogMode>,
        missing_classes: Vec<EvidenceClass>,
        missing_gates: Vec<V1Gate>,
        rejection_reasons: Vec<String>,
    },
    KnownMismatch {
        tracking_ref: String,
        reason: String,
    },
    SupersededGoal {
        decision_ref: String,
        reason: String,
    },
    Unmapped {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowTraceAudit {
    pub row_id: String,
    pub kind: TraceRowKind,
    pub required_modes: Vec<LogMode>,
    pub required_classes: Vec<EvidenceClass>,
    pub required_gates: Vec<V1Gate>,
    pub disposition: RowDisposition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRejection {
    pub record_id: String,
    pub selector: String,
    pub reason_code: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketTraceabilityReport {
    pub packet_id: String,
    pub structural_readiness: String,
    pub parity_report_strict_claim: Option<String>,
    pub parity_report_hardened_claim: Option<String>,
    pub parity_evidence_status: ParityEvidenceStatus,
    pub parity_report_sha256: Option<String>,
    pub sidecar_source_hash_matches: bool,
    pub expected_fixtures: Vec<String>,
    pub contract_row_count: usize,
    pub threat_row_count: usize,
    pub unit_id_count: usize,
    pub e2e_id_count: usize,
    pub proven_count: usize,
    pub missing_proof_count: usize,
    pub known_mismatch_count: usize,
    pub superseded_goal_count: usize,
    pub unmapped_count: usize,
    pub static_evidence_audit: Vec<ParityReportEvidenceAudit>,
    pub rejected_records: Vec<RecordRejection>,
    pub rows: Vec<RowTraceAudit>,
    pub blocking_reasons: Vec<String>,
}

impl PacketTraceabilityReport {
    #[must_use]
    pub fn unresolved_row_ids(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|row| {
                matches!(
                    row.disposition,
                    RowDisposition::MissingProof { .. } | RowDisposition::Unmapped { .. }
                )
            })
            .map(|row| row.row_id.clone())
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct EvidenceValidationOptions {
    pub expected_candidate_sha256: Option<String>,
    pub expected_source_revision: Option<String>,
    pub required_modes: Vec<LogMode>,
    pub verify_receipt_files: bool,
    pub verify_fixture_files: bool,
    pub require_fresh_sidecar: bool,
    pub repo_root: Option<PathBuf>,
    pub fixture_root: Option<PathBuf>,
}

impl Default for EvidenceValidationOptions {
    fn default() -> Self {
        Self {
            expected_candidate_sha256: None,
            expected_source_revision: None,
            required_modes: vec![LogMode::Strict, LogMode::Hardened],
            verify_receipt_files: true,
            verify_fixture_files: true,
            require_fresh_sidecar: false,
            repo_root: None,
            fixture_root: None,
        }
    }
}

#[must_use]
pub fn expected_packet_fixtures(packet_id: &str) -> &'static [&'static str] {
    match packet_id {
        "FR-P2C-001" => &["fr_p2c_001_eventloop_journey.json"],
        "FR-P2C-002" => &["protocol_negative.json"],
        "FR-P2C-003" => &["fr_p2c_003_dispatch_journey.json"],
        "FR-P2C-004" => &["fr_p2c_004_acl_journey.json"],
        "FR-P2C-005" => &["persist_replay.json"],
        "FR-P2C-006" => &[
            "fr_p2c_006_replication_journey.json",
            "fr_p2c_006_replication_handshake.json",
        ],
        "FR-P2C-007" => &["fr_p2c_007_cluster_journey.json"],
        "FR-P2C-008" => &["fr_p2c_008_expire_evict_journey.json"],
        "FR-P2C-009" => &["fr_p2c_009_tls_config_journey.json"],
        _ => &[],
    }
}

#[must_use]
pub fn default_phase2c_policy_overrides() -> BTreeMap<String, RowPolicyOverride> {
    let mut overrides = BTreeMap::new();
    let xzdbc_reason = "Native wire-level TLS termination/handshake/cert-auth retired under bead xzdbc (WONTFIX 2026-05-25); delegate TLS termination to external proxy/stunnel/spiped while keeping nonzero tls-port fail-closed rejection and config rollback active.";
    for row_id in [
        "FR-P2C-009-C05",
        "FR-P2C-009-C06",
        "FR-P2C-009-C07",
        "FR-P2C-009-C08",
        "FR-P2C-009-T05",
        "FR-P2C-009-T06",
        "FR-P2C-009-T07",
        "FR-P2C-009-U005",
        "FR-P2C-009-U006",
        "FR-P2C-009-U007",
        "FR-P2C-009-E005",
        "FR-P2C-009-E006",
        "FR-P2C-009-E007",
    ] {
        overrides.insert(
            row_id.to_string(),
            RowPolicyOverride::SupersededGoal {
                decision_ref: "xzdbc".to_string(),
                reason: xzdbc_reason.to_string(),
            },
        );
    }
    overrides
}

#[must_use]
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn parse_packet_trace_inventory(packet_dir: &Path) -> Result<PacketTraceInventory, String> {
    if !packet_dir.is_dir() {
        return Err(format!(
            "packet directory does not exist or is not a directory: {}",
            packet_dir.display()
        ));
    }

    let packet_id = packet_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid packet directory name: {}", packet_dir.display()))?
        .to_string();

    let contract_table_path = packet_dir.join("contract_table.md");
    let risk_note_path = packet_dir.join("risk_note.md");
    let implementation_plan_path = packet_dir.join("implementation_plan.md");
    let parity_report_path = packet_dir.join("parity_report.json");
    let raptorq_path = packet_dir.join("parity_report.raptorq.json");

    let contract_md = fs::read_to_string(&contract_table_path)
        .map_err(|err| format!("failed to read {}: {err}", contract_table_path.display()))?;
    let risk_md = fs::read_to_string(&risk_note_path)
        .map_err(|err| format!("failed to read {}: {err}", risk_note_path.display()))?;
    let plan_md = fs::read_to_string(&implementation_plan_path).map_err(|err| {
        format!(
            "failed to read {}: {err}",
            implementation_plan_path.display()
        )
    })?;

    let mut parity_report_readiness = None;
    let mut parity_report_strict_status = None;
    let mut parity_report_hardened_status = None;
    let mut parity_report_sha256 = None;
    let mut static_evidence_refs = Vec::new();

    if parity_report_path.is_file() {
        let raw = fs::read(&parity_report_path)
            .map_err(|err| format!("failed to read {}: {err}", parity_report_path.display()))?;
        parity_report_sha256 = Some(sha256_hex_bytes(&raw));
        let value = serde_json::from_slice::<Value>(&raw)
            .map_err(|err| format!("invalid JSON {}: {err}", parity_report_path.display()))?;
        if let Some(obj) = value.as_object() {
            parity_report_readiness = obj
                .get("readiness")
                .and_then(Value::as_str)
                .map(std::string::ToString::to_string);
            parity_report_strict_status = obj
                .get("strict_mode")
                .and_then(Value::as_object)
                .and_then(|section| section.get("status"))
                .and_then(Value::as_str)
                .map(std::string::ToString::to_string);
            parity_report_hardened_status = obj
                .get("hardened_mode")
                .and_then(Value::as_object)
                .and_then(|section| section.get("status"))
                .and_then(Value::as_str)
                .map(std::string::ToString::to_string);
            if let Some(evidence) = obj.get("evidence").and_then(Value::as_object) {
                for (category, items) in evidence {
                    if let Some(list) = items.as_array() {
                        for item in list {
                            if let Some(label) = item.as_str() {
                                static_evidence_refs.push(StaticEvidenceRef {
                                    category: category.clone(),
                                    label: label.to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let mut sidecar_declared_source_hash = None;
    let mut sidecar_source_hash_matches = false;
    if raptorq_path.is_file()
        && let Ok(sidecar) = parse_json_file(&raptorq_path)
        && let Some(declared) = sidecar.get("source_hash").and_then(Value::as_str)
    {
        sidecar_declared_source_hash = Some(declared.to_string());
        if let Some(actual) = parity_report_sha256.as_deref() {
            let normalized = declared.strip_prefix("sha256:").unwrap_or(declared);
            sidecar_source_hash_matches = normalized.eq_ignore_ascii_case(actual);
        }
    }

    let contract_rows = parse_contract_rows(&packet_id, &contract_md);
    let threat_rows = parse_threat_rows(&packet_id, &risk_md);
    let (unit_scenarios, e2e_scenarios) = parse_plan_scenario_rows(&packet_id, &plan_md);

    Ok(PacketTraceInventory {
        expected_fixtures: expected_packet_fixtures(&packet_id)
            .iter()
            .map(|name| (*name).to_string())
            .collect(),
        packet_id,
        parity_report_readiness,
        parity_report_strict_status,
        parity_report_hardened_status,
        parity_report_sha256,
        sidecar_declared_source_hash,
        sidecar_source_hash_matches,
        static_evidence_refs,
        contract_rows,
        threat_rows,
        unit_scenarios,
        e2e_scenarios,
    })
}

pub fn validate_phase2c_packet_evidence(
    packet_dir: &Path,
    manifest: Option<&PacketEvidenceManifest>,
    catalog: &TestSymbolCatalog,
    options: &EvidenceValidationOptions,
) -> Result<PacketTraceabilityReport, String> {
    let structural = validate_phase2c_packet(packet_dir)?;
    let inventory = parse_packet_trace_inventory(packet_dir)?;

    let static_evidence_audit = inventory
        .static_evidence_refs
        .iter()
        .map(|entry| catalog.classify_static_label(&entry.category, &entry.label))
        .collect::<Vec<_>>();

    let mut effective_overrides = default_phase2c_policy_overrides();
    if let Some(manifest) = manifest {
        for (row_id, policy) in &manifest.policy_overrides {
            effective_overrides.insert(row_id.clone(), policy.clone());
        }
    }

    let all_requirements = inventory.all_rows();
    let known_row_ids = all_requirements
        .iter()
        .map(|row| row.row_id.as_str())
        .collect::<BTreeSet<_>>();

    let mut rejected_records = Vec::new();
    let mut row_rejections: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut valid_records: Vec<&ExecutedEvidenceRecord> = Vec::new();
    let mut blocking_reasons = Vec::new();

    if let Some(manifest) = manifest {
        if manifest.schema_version != PHASE2C_EVIDENCE_SCHEMA_VERSION {
            blocking_reasons.push(format!(
                "manifest_schema_version_mismatch: expected '{}', got '{}'",
                PHASE2C_EVIDENCE_SCHEMA_VERSION, manifest.schema_version
            ));
        }
        if let Some(expected_candidate) = options.expected_candidate_sha256.as_deref()
            && !manifest
                .candidate_sha256
                .eq_ignore_ascii_case(expected_candidate)
        {
            blocking_reasons.push(format!(
                "manifest_candidate_mismatch: expected '{expected_candidate}', got '{}'",
                manifest.candidate_sha256
            ));
        }
        if let Some(expected_rev) = options.expected_source_revision.as_deref()
            && !manifest.source_revision.eq_ignore_ascii_case(expected_rev)
        {
            blocking_reasons.push(format!(
                "manifest_revision_mismatch: expected '{expected_rev}', got '{}'",
                manifest.source_revision
            ));
        }

        let mut seen_record_ids = BTreeSet::new();
        for record in &manifest.records {
            if record.packet_id != inventory.packet_id {
                continue;
            }
            let reasons = validate_executed_record(
                record,
                &inventory.packet_id,
                &known_row_ids,
                &mut seen_record_ids,
                catalog,
                options,
            );
            if reasons.is_empty() {
                valid_records.push(record);
            } else {
                for (reason_code, detail) in reasons {
                    for assertion in &record.asserted_rows {
                        row_rejections
                            .entry(assertion.row_id.clone())
                            .or_default()
                            .push(format!("{reason_code}: {detail}"));
                    }
                    rejected_records.push(RecordRejection {
                        record_id: record.record_id.clone(),
                        selector: record.selector.clone(),
                        reason_code,
                        detail,
                    });
                }
            }
        }
    }

    if options.require_fresh_sidecar && !inventory.sidecar_source_hash_matches {
        blocking_reasons.push(format!(
            "stale_raptorq_sidecar: parity_report.raptorq.json source_hash ({}) does not match parity_report.json sha256 ({})",
            inventory
                .sidecar_declared_source_hash
                .as_deref()
                .unwrap_or("<missing>"),
            inventory
                .parity_report_sha256
                .as_deref()
                .unwrap_or("<missing>")
        ));
    }

    let mut rows = Vec::with_capacity(all_requirements.len());
    let mut proven_count = 0_usize;
    let mut missing_proof_count = 0_usize;
    let mut known_mismatch_count = 0_usize;
    let mut superseded_goal_count = 0_usize;
    let mut unmapped_count = 0_usize;

    for req in all_requirements {
        let mut required_classes = req.required_classes.clone();
        let mut required_gates = req.required_gates.clone();
        let required_modes = if options.required_modes.is_empty() {
            req.required_modes.clone()
        } else {
            options.required_modes.clone()
        };

        if let Some(policy) = effective_overrides.get(&req.row_id) {
            match policy {
                RowPolicyOverride::KnownMismatch {
                    tracking_ref,
                    reason,
                } => {
                    known_mismatch_count += 1;
                    rows.push(RowTraceAudit {
                        row_id: req.row_id.clone(),
                        kind: req.kind,
                        required_modes,
                        required_classes,
                        required_gates,
                        disposition: RowDisposition::KnownMismatch {
                            tracking_ref: tracking_ref.clone(),
                            reason: reason.clone(),
                        },
                    });
                    continue;
                }
                RowPolicyOverride::SupersededGoal {
                    decision_ref,
                    reason,
                } => {
                    superseded_goal_count += 1;
                    rows.push(RowTraceAudit {
                        row_id: req.row_id.clone(),
                        kind: req.kind,
                        required_modes,
                        required_classes,
                        required_gates,
                        disposition: RowDisposition::SupersededGoal {
                            decision_ref: decision_ref.clone(),
                            reason: reason.clone(),
                        },
                    });
                    continue;
                }
                RowPolicyOverride::Unmapped { reason } => {
                    unmapped_count += 1;
                    rows.push(RowTraceAudit {
                        row_id: req.row_id.clone(),
                        kind: req.kind,
                        required_modes,
                        required_classes,
                        required_gates,
                        disposition: RowDisposition::Unmapped {
                            reason: reason.clone(),
                        },
                    });
                    continue;
                }
                RowPolicyOverride::ModelScoped { .. } => {
                    required_classes = vec![
                        EvidenceClass::Model,
                        EvidenceClass::Fixture,
                        EvidenceClass::LiveOracle,
                        EvidenceClass::Restart,
                        EvidenceClass::Topology,
                    ];
                    required_gates = if req.kind == TraceRowKind::ThreatRow {
                        vec![V1Gate::G4]
                    } else {
                        vec![V1Gate::G2]
                    };
                }
            }
        }

        let mut supporting_records = Vec::new();
        let mut observed_classes = BTreeSet::new();
        let mut observed_modes: Vec<LogMode> = Vec::new();
        let mut observed_gates = BTreeSet::new();
        let mut local_rejections = row_rejections.get(&req.row_id).cloned().unwrap_or_default();

        for record in &valid_records {
            if !record
                .asserted_rows
                .iter()
                .any(|assertion| assertion.row_id == req.row_id)
            {
                continue;
            }
            if !required_classes.contains(&record.evidence_class) {
                local_rejections.push(format!(
                    "insufficient_evidence_class: record '{}' has class '{}' but row '{}' requires one of [{}]",
                    record.record_id,
                    record.evidence_class.as_str(),
                    req.row_id,
                    required_classes
                        .iter()
                        .map(|class| class.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ));
                continue;
            }

            supporting_records.push(record.record_id.clone());
            observed_classes.insert(record.evidence_class);
            if !observed_modes.contains(&record.mode) {
                observed_modes.push(record.mode);
            }
            for gate in &record.gates {
                observed_gates.insert(*gate);
            }
        }

        let missing_modes = required_modes
            .iter()
            .copied()
            .filter(|mode| !observed_modes.contains(mode))
            .collect::<Vec<_>>();
        let missing_classes = if observed_classes.is_empty() {
            required_classes.clone()
        } else {
            Vec::new()
        };
        let missing_gates = required_gates
            .iter()
            .copied()
            .filter(|gate| !observed_gates.contains(gate))
            .collect::<Vec<_>>();

        if !supporting_records.is_empty()
            && missing_modes.is_empty()
            && missing_classes.is_empty()
            && missing_gates.is_empty()
        {
            proven_count += 1;
            observed_modes.sort_by_key(|mode| mode.as_env_value());
            rows.push(RowTraceAudit {
                row_id: req.row_id.clone(),
                kind: req.kind,
                required_modes,
                required_classes,
                required_gates,
                disposition: RowDisposition::Proven {
                    supporting_records,
                    observed_classes: observed_classes.into_iter().collect(),
                    observed_modes,
                    observed_gates: observed_gates.into_iter().collect(),
                },
            });
        } else {
            missing_proof_count += 1;
            rows.push(RowTraceAudit {
                row_id: req.row_id.clone(),
                kind: req.kind,
                required_modes,
                required_classes,
                required_gates,
                disposition: RowDisposition::MissingProof {
                    missing_modes,
                    missing_classes,
                    missing_gates,
                    rejection_reasons: local_rejections,
                },
            });
        }
    }

    if structural.readiness != PacketReadiness::ReadyForImpl {
        blocking_reasons.push(format!(
            "structural_readiness_not_ready: {}",
            structural.readiness.as_str()
        ));
    }
    if missing_proof_count > 0 {
        blocking_reasons.push(format!(
            "missing_proof_rows: {missing_proof_count} active row(s) lack verified executed evidence"
        ));
    }
    if unmapped_count > 0 {
        blocking_reasons.push(format!(
            "unmapped_rows: {unmapped_count} row(s) explicitly unmapped"
        ));
    }
    if !rejected_records.is_empty() {
        blocking_reasons.push(format!(
            "rejected_evidence_records: {} record(s) failed validation",
            rejected_records.len()
        ));
    }

    let parity_evidence_status = if blocking_reasons.is_empty() {
        ParityEvidenceStatus::Proven
    } else {
        ParityEvidenceStatus::Blocked
    };

    Ok(PacketTraceabilityReport {
        packet_id: inventory.packet_id,
        structural_readiness: structural.readiness.as_str().to_string(),
        parity_report_strict_claim: inventory.parity_report_strict_status,
        parity_report_hardened_claim: inventory.parity_report_hardened_status,
        parity_evidence_status,
        parity_report_sha256: inventory.parity_report_sha256,
        sidecar_source_hash_matches: inventory.sidecar_source_hash_matches,
        expected_fixtures: inventory.expected_fixtures,
        contract_row_count: inventory.contract_rows.len(),
        threat_row_count: inventory.threat_rows.len(),
        unit_id_count: inventory.unit_scenarios.len(),
        e2e_id_count: inventory.e2e_scenarios.len(),
        proven_count,
        missing_proof_count,
        known_mismatch_count,
        superseded_goal_count,
        unmapped_count,
        static_evidence_audit,
        rejected_records,
        rows,
        blocking_reasons,
    })
}

fn validate_executed_record(
    record: &ExecutedEvidenceRecord,
    expected_packet_id: &str,
    known_row_ids: &BTreeSet<&str>,
    seen_record_ids: &mut BTreeSet<String>,
    catalog: &TestSymbolCatalog,
    options: &EvidenceValidationOptions,
) -> Vec<(String, String)> {
    let mut errors = Vec::new();

    if record.schema_version != PHASE2C_EVIDENCE_SCHEMA_VERSION {
        errors.push((
            "schema_version_mismatch".to_string(),
            format!(
                "expected '{}', got '{}'",
                PHASE2C_EVIDENCE_SCHEMA_VERSION, record.schema_version
            ),
        ));
    }
    if record.record_id.trim().is_empty() {
        errors.push((
            "missing_record_id".to_string(),
            "record_id must be non-empty".to_string(),
        ));
    } else if !seen_record_ids.insert(record.record_id.clone()) {
        errors.push((
            "duplicate_record_id".to_string(),
            format!("duplicate record_id '{}'", record.record_id),
        ));
    }
    if record.packet_id != expected_packet_id {
        errors.push((
            "packet_id_mismatch".to_string(),
            format!(
                "expected '{}', got '{}'",
                expected_packet_id, record.packet_id
            ),
        ));
    }
    if record.candidate_sha256.trim().is_empty() {
        errors.push((
            "missing_candidate_sha256".to_string(),
            "candidate_sha256 must be non-empty".to_string(),
        ));
    } else if let Some(expected_candidate) = options.expected_candidate_sha256.as_deref()
        && !record
            .candidate_sha256
            .eq_ignore_ascii_case(expected_candidate)
    {
        errors.push((
            "stale_or_mismatched_candidate".to_string(),
            format!(
                "expected candidate '{expected_candidate}', got '{}'",
                record.candidate_sha256
            ),
        ));
    }
    if record.source_revision.trim().is_empty() {
        errors.push((
            "missing_source_revision".to_string(),
            "source_revision must be non-empty".to_string(),
        ));
    } else if let Some(expected_rev) = options.expected_source_revision.as_deref()
        && !record.source_revision.eq_ignore_ascii_case(expected_rev)
    {
        errors.push((
            "stale_or_mismatched_revision".to_string(),
            format!(
                "expected revision '{expected_rev}', got '{}'",
                record.source_revision
            ),
        ));
    }
    if record.test_binary.trim().is_empty() {
        errors.push((
            "missing_test_binary".to_string(),
            "test_binary must be non-empty".to_string(),
        ));
    }
    if record.observed_event.trim().is_empty() {
        errors.push((
            "missing_observed_event".to_string(),
            "observed_event must describe the concrete observed event or side effect".to_string(),
        ));
    }
    if record.expected_digest.trim().is_empty() || record.actual_digest.trim().is_empty() {
        errors.push((
            "missing_digest".to_string(),
            "expected_digest and actual_digest must be non-empty".to_string(),
        ));
    } else if record.outcome == LogOutcome::Pass && record.expected_digest != record.actual_digest {
        errors.push((
            "digest_mismatch".to_string(),
            format!(
                "passing record has expected_digest '{}' != actual_digest '{}'",
                record.expected_digest, record.actual_digest
            ),
        ));
    }
    if record.outcome != LogOutcome::Pass {
        errors.push((
            "outcome_failed".to_string(),
            format!("record '{}' did not pass", record.record_id),
        ));
    }
    if record.gates.is_empty() {
        errors.push((
            "empty_gates".to_string(),
            "record must bind at least one V1 gate (G2, G3, G4, or G6)".to_string(),
        ));
    }

    // Selector verification against real Rust #[test] symbols or real executable scripts.
    validate_record_selector(record, catalog, &mut errors);

    // Non-empty unique executed cases (rejects empty fixture, zero-match filter, duplicated padding).
    if record.actual_cases.is_empty() {
        errors.push((
            "empty_executed_cases".to_string(),
            "actual_cases must contain at least one executed case".to_string(),
        ));
    } else {
        let mut seen_cases = BTreeSet::new();
        for case_name in &record.actual_cases {
            if case_name.trim().is_empty() {
                errors.push((
                    "empty_case_name".to_string(),
                    "actual_cases contains an empty case name".to_string(),
                ));
            } else if !seen_cases.insert(case_name.as_str()) {
                errors.push((
                    "duplicate_case_entry".to_string(),
                    format!("duplicate actual case '{case_name}'"),
                ));
            }
        }
    }

    // Optional fixture file & digest verification.
    if options.verify_fixture_files
        && let Some(fixture_name) = record.fixture_name.as_deref()
    {
        validate_record_fixture(record, fixture_name, options, &mut errors);
    }

    // Raw receipt verification.
    if record.raw_receipt_path.trim().is_empty() {
        errors.push((
            "missing_raw_receipt".to_string(),
            "raw_receipt_path must be non-empty".to_string(),
        ));
    } else if options.verify_receipt_files {
        let receipt_path =
            resolve_optional_root(options.repo_root.as_deref(), &record.raw_receipt_path);
        match fs::metadata(&receipt_path) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            Ok(_) => errors.push((
                "empty_raw_receipt".to_string(),
                format!("raw receipt file is empty: {}", receipt_path.display()),
            )),
            Err(err) => errors.push((
                "missing_raw_receipt".to_string(),
                format!(
                    "raw receipt file unavailable ({}): {err}",
                    receipt_path.display()
                ),
            )),
        }
    }

    // Row assertions (many-to-many join, each assertion must name a real row, real executed case,
    // and non-empty observed effect).
    if record.asserted_rows.is_empty() {
        errors.push((
            "empty_asserted_rows".to_string(),
            "record must assert at least one contract, threat, unit, or e2e row".to_string(),
        ));
    } else {
        let actual_case_set = record
            .actual_cases
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        let mut seen_row_pairs = BTreeSet::new();
        for assertion in &record.asserted_rows {
            if !known_row_ids.contains(assertion.row_id.as_str()) {
                errors.push((
                    "unknown_row_id".to_string(),
                    format!(
                        "asserted row '{}' does not exist in packet '{expected_packet_id}'",
                        assertion.row_id
                    ),
                ));
            }
            if !actual_case_set.contains(assertion.actual_case.as_str()) {
                errors.push((
                    "unexecuted_asserted_case".to_string(),
                    format!(
                        "assertion for '{}' references case '{}' which is absent from actual_cases",
                        assertion.row_id, assertion.actual_case
                    ),
                ));
            }
            if assertion.observed_effect.trim().is_empty() {
                errors.push((
                    "empty_observed_effect".to_string(),
                    format!(
                        "assertion for '{}' must include a non-empty observed_effect",
                        assertion.row_id
                    ),
                ));
            }
            if !seen_row_pairs.insert((assertion.row_id.as_str(), assertion.actual_case.as_str())) {
                errors.push((
                    "duplicate_row_assertion".to_string(),
                    format!(
                        "duplicate assertion for row '{}' / case '{}'",
                        assertion.row_id, assertion.actual_case
                    ),
                ));
            }
        }
    }

    errors
}

fn validate_record_selector(
    record: &ExecutedEvidenceRecord,
    catalog: &TestSymbolCatalog,
    errors: &mut Vec<(String, String)>,
) {
    let selector = record.selector.trim();
    if selector.is_empty() {
        errors.push((
            "selector_not_found".to_string(),
            "selector must be non-empty".to_string(),
        ));
        return;
    }

    // Check script-backed live oracle / restart / topology / optimization gates.
    let binary_norm = record.test_binary.trim().replace('\\', "/");
    let looks_like_script = binary_norm.starts_with("scripts/")
        || binary_norm.starts_with("./scripts/")
        || binary_norm.ends_with(".py")
        || binary_norm.ends_with(".sh");
    let is_script_binary = catalog.script_paths.contains(&binary_norm)
        || binary_norm
            .strip_prefix("./")
            .is_some_and(|stripped| catalog.script_paths.contains(stripped));
    if looks_like_script {
        if !is_script_binary {
            errors.push((
                "test_binary_not_found".to_string(),
                format!(
                    "script test_binary '{}' was not found in repository",
                    record.test_binary
                ),
            ));
            return;
        }
        // Even for script runners, reject log-fixture labels masquerading as executable selectors.
        if catalog.log_fixture_labels.contains_key(selector)
            && !catalog.test_fns.contains_key(selector)
        {
            errors.push((
                "log_label_not_executable_test".to_string(),
                format!(
                    "selector '{selector}' is only a log-fixture case label, not an executable test"
                ),
            ));
        }
        return;
    }

    // Rust test selector lookup (support module-qualified paths by matching trailing fn name too).
    let leaf_selector = selector.rsplit("::").next().unwrap_or(selector);
    if let Some(entries) = catalog
        .test_fns
        .get(selector)
        .or_else(|| catalog.test_fns.get(leaf_selector))
    {
        if entries.iter().all(|entry| entry.is_ignored) {
            errors.push((
                "ignored_selector_not_executed".to_string(),
                format!(
                    "selector '{selector}' is marked #[ignore] and cannot establish non-ignored execution"
                ),
            ));
        }
        return;
    }

    if catalog.log_fixture_labels.contains_key(selector)
        || catalog.log_fixture_labels.contains_key(leaf_selector)
    {
        errors.push((
            "log_label_not_executable_test".to_string(),
            format!(
                "selector '{selector}' is a log-serialization case label, not an executable #[test] function"
            ),
        ));
        return;
    }

    errors.push((
        "selector_not_found".to_string(),
        format!(
            "selector '{selector}' not found as a Rust #[test] function or registered gate script ('{}')",
            record.test_binary
        ),
    ));
}

fn validate_record_fixture(
    record: &ExecutedEvidenceRecord,
    fixture_name: &str,
    options: &EvidenceValidationOptions,
    errors: &mut Vec<(String, String)>,
) {
    let Some(fixture_root) = options.fixture_root.as_deref() else {
        return;
    };
    let path = fixture_root.join(fixture_name);
    let raw = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            errors.push((
                "missing_fixture_file".to_string(),
                format!("failed to read fixture {}: {err}", path.display()),
            ));
            return;
        }
    };

    if let Some(declared_digest) = record.fixture_digest.as_deref() {
        let actual_digest = sha256_hex_bytes(&raw);
        let normalized = declared_digest
            .strip_prefix("sha256:")
            .unwrap_or(declared_digest);
        if !normalized.eq_ignore_ascii_case(&actual_digest) {
            errors.push((
                "fixture_digest_mismatch".to_string(),
                format!(
                    "fixture '{fixture_name}' digest mismatch: declared '{declared_digest}', actual '{actual_digest}'"
                ),
            ));
        }
    }

    let parsed = match serde_json::from_slice::<Value>(&raw) {
        Ok(value) => value,
        Err(err) => {
            errors.push((
                "invalid_fixture_json".to_string(),
                format!("fixture '{}' is not valid JSON: {err}", path.display()),
            ));
            return;
        }
    };
    let cases = parsed.get("cases").and_then(Value::as_array);
    let Some(cases) = cases else {
        errors.push((
            "empty_fixture_file".to_string(),
            format!("fixture '{fixture_name}' has no cases[] array"),
        ));
        return;
    };
    if cases.is_empty() {
        errors.push((
            "empty_fixture_file".to_string(),
            format!("fixture '{fixture_name}' has 0 cases"),
        ));
        return;
    }

    let fixture_case_names = cases
        .iter()
        .filter_map(|case| case.get("name").and_then(Value::as_str))
        .collect::<BTreeSet<_>>();
    if !fixture_case_names.is_empty() {
        for actual_case in &record.actual_cases {
            if !fixture_case_names.contains(actual_case.as_str()) {
                errors.push((
                    "fixture_case_not_found".to_string(),
                    format!(
                        "actual case '{actual_case}' is not present in fixture '{fixture_name}'"
                    ),
                ));
            }
        }
    }
}

fn resolve_optional_root(root: Option<&Path>, path_str: &str) -> PathBuf {
    let candidate = PathBuf::from(path_str);
    if candidate.is_absolute() {
        candidate
    } else if let Some(root) = root {
        root.join(candidate)
    } else {
        candidate
    }
}

fn parse_contract_rows(packet_id: &str, markdown: &str) -> Vec<TraceRowRequirement> {
    let prefix = format!("{packet_id}-C");
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for line in markdown.lines() {
        let cells = parse_markdown_table_cells(line);
        if cells.len() < 4 {
            continue;
        }
        let row_id = strip_code_ticks(cells[0]);
        if !is_prefixed_digits(row_id, &prefix) || !seen.insert(row_id.to_string()) {
            continue;
        }
        let summary = cells[1].trim().to_string();
        let required_classes = default_live_classes_for_packet(packet_id);
        let mut required_gates = vec![V1Gate::G3];
        if packet_id == "FR-P2C-005" && is_durability_row_num(row_id, 11) {
            required_gates.push(V1Gate::G6);
        }
        rows.push(TraceRowRequirement {
            row_id: row_id.to_string(),
            packet_id: packet_id.to_string(),
            kind: TraceRowKind::ContractRow,
            related_contract_rows: vec![row_id.to_string()],
            related_threat_rows: Vec::new(),
            required_modes: vec![LogMode::Strict, LogMode::Hardened],
            required_classes,
            required_gates,
            summary,
        });
    }
    rows
}

fn parse_threat_rows(packet_id: &str, markdown: &str) -> Vec<TraceRowRequirement> {
    let prefix = format!("{packet_id}-T");
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for line in markdown.lines() {
        let cells = parse_markdown_table_cells(line);
        if cells.len() < 5 {
            continue;
        }
        let row_id = strip_code_ticks(cells[0]);
        if !is_prefixed_digits(row_id, &prefix) || !seen.insert(row_id.to_string()) {
            continue;
        }
        let summary = cells[1].trim().to_string();
        let related_contract_rows = extract_short_refs(cells[3], 'C', packet_id);
        let required_classes = default_live_classes_for_packet(packet_id);
        let mut required_gates = vec![V1Gate::G4];
        if packet_id == "FR-P2C-005" && is_durability_row_num(row_id, 9) {
            required_gates.push(V1Gate::G6);
        }
        rows.push(TraceRowRequirement {
            row_id: row_id.to_string(),
            packet_id: packet_id.to_string(),
            kind: TraceRowKind::ThreatRow,
            related_contract_rows,
            related_threat_rows: vec![row_id.to_string()],
            required_modes: vec![LogMode::Strict, LogMode::Hardened],
            required_classes,
            required_gates,
            summary,
        });
    }
    rows
}

fn parse_plan_scenario_rows(
    packet_id: &str,
    markdown: &str,
) -> (Vec<TraceRowRequirement>, Vec<TraceRowRequirement>) {
    let u_prefix = format!("{packet_id}-U");
    let e_prefix = format!("{packet_id}-E");
    let mut units = Vec::new();
    let mut e2es = Vec::new();
    let mut seen_u = BTreeSet::new();
    let mut seen_e = BTreeSet::new();

    for line in markdown.lines() {
        let cells = parse_markdown_table_cells(line);
        if cells.len() < 4 {
            continue;
        }
        let row_id = strip_code_ticks(cells[0]);
        let middle_cells = &cells[1..cells.len() - 1];
        if is_prefixed_digits(row_id, &u_prefix) && seen_u.insert(row_id.to_string()) {
            let related_contract_rows = extract_short_refs_across(middle_cells, 'C', packet_id);
            let related_threat_rows = extract_short_refs_across(middle_cells, 'T', packet_id);
            let summary = cells
                .last()
                .map_or_else(String::new, |cell| cell.trim().to_string());
            let mut required_gates = vec![V1Gate::G2];
            if !related_threat_rows.is_empty() {
                required_gates.push(V1Gate::G4);
            }
            units.push(TraceRowRequirement {
                row_id: row_id.to_string(),
                packet_id: packet_id.to_string(),
                kind: TraceRowKind::UnitScenario,
                related_contract_rows,
                related_threat_rows,
                required_modes: vec![LogMode::Strict, LogMode::Hardened],
                required_classes: vec![
                    EvidenceClass::Model,
                    EvidenceClass::Fixture,
                    EvidenceClass::LiveOracle,
                    EvidenceClass::Restart,
                    EvidenceClass::Topology,
                ],
                required_gates,
                summary,
            });
        } else if is_prefixed_digits(row_id, &e_prefix) && seen_e.insert(row_id.to_string()) {
            let related_contract_rows = extract_short_refs_across(middle_cells, 'C', packet_id);
            let related_threat_rows = extract_short_refs_across(middle_cells, 'T', packet_id);
            let summary = cells
                .last()
                .map_or_else(String::new, |cell| cell.trim().to_string());
            let mut required_gates = vec![V1Gate::G3];
            if !related_threat_rows.is_empty() {
                required_gates.push(V1Gate::G4);
            }
            if packet_id == "FR-P2C-005" && is_durability_row_num(row_id, 11) {
                required_gates.push(V1Gate::G6);
            }
            e2es.push(TraceRowRequirement {
                row_id: row_id.to_string(),
                packet_id: packet_id.to_string(),
                kind: TraceRowKind::E2eScenario,
                related_contract_rows,
                related_threat_rows,
                required_modes: vec![LogMode::Strict, LogMode::Hardened],
                required_classes: default_live_classes_for_packet(packet_id),
                required_gates,
                summary,
            });
        }
    }

    (units, e2es)
}

fn default_live_classes_for_packet(packet_id: &str) -> Vec<EvidenceClass> {
    match packet_id {
        "FR-P2C-005" => vec![
            EvidenceClass::Restart,
            EvidenceClass::LiveOracle,
            EvidenceClass::Topology,
        ],
        "FR-P2C-006" | "FR-P2C-007" => vec![
            EvidenceClass::Topology,
            EvidenceClass::LiveOracle,
            EvidenceClass::Restart,
        ],
        _ => vec![
            EvidenceClass::LiveOracle,
            EvidenceClass::Restart,
            EvidenceClass::Topology,
        ],
    }
}

fn is_durability_row_num(row_id: &str, min_num: u32) -> bool {
    let digits = row_id
        .rsplit('-')
        .next()
        .and_then(|suffix| suffix.get(1..))
        .and_then(|num| num.parse::<u32>().ok());
    digits.is_some_and(|num| num >= min_num)
}

fn parse_markdown_table_cells(line: &str) -> Vec<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') || !trimmed.ends_with('|') {
        return Vec::new();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    inner.split('|').map(str::trim).collect()
}

fn strip_code_ticks(cell: &str) -> &str {
    cell.trim().trim_matches('`').trim()
}

fn is_prefixed_digits(token: &str, prefix: &str) -> bool {
    token
        .strip_prefix(prefix)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn extract_short_refs_across(cells: &[&str], kind_char: char, packet_id: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    for cell in cells {
        for item in extract_short_refs(cell, kind_char, packet_id) {
            if seen.insert(item.clone()) {
                refs.push(item);
            }
        }
    }
    refs
}

fn extract_short_refs(cell: &str, kind_char: char, packet_id: &str) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_token in cell.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-')) {
        if raw_token.is_empty() {
            continue;
        }
        let normalized = if raw_token.starts_with(packet_id) {
            let full_prefix = format!("{packet_id}-{kind_char}");
            if is_prefixed_digits(raw_token, &full_prefix) {
                Some(raw_token.to_string())
            } else {
                None
            }
        } else {
            let mut chars = raw_token.chars();
            if chars.next() == Some(kind_char) {
                let rest = chars.as_str();
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    Some(format!("{packet_id}-{raw_token}"))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(id) = normalized
            && seen.insert(id.clone())
        {
            refs.push(id);
        }
    }
    refs
}

fn scan_rust_sources_recursive(
    repo_root: &Path,
    dir: &Path,
    catalog: &mut TestSymbolCatalog,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("failed to scan rust dir {}: {err}", dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to read entry in {}: {err}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name == "target" || name.starts_with('.'));
            if !skip {
                scan_rust_sources_recursive(repo_root, &path, catalog)?;
            }
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let rel = path
            .strip_prefix(repo_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        index_rust_source_file(&rel, &content, catalog);
    }
    Ok(())
}

fn scan_scripts_recursive(
    repo_root: &Path,
    dir: &Path,
    catalog: &mut TestSymbolCatalog,
) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|err| format!("failed to scan scripts dir {}: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| format!("failed to read script entry in {}: {err}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            scan_scripts_recursive(repo_root, &path, catalog)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(repo_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            catalog.register_script_path(rel);
        }
    }
    Ok(())
}

fn index_rust_source_file(rel_path: &str, content: &str, catalog: &mut TestSymbolCatalog) {
    let mut pending_test = false;
    let mut pending_ignore = false;
    let mut in_multiline_attr = false;
    let mut attr_bracket_depth = 0_usize;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();

        // Track log-fixture case labels such as `case_name: "fr_p2c_003_u005_unknown_command_parity"`.
        if let Some(rest) = trimmed.strip_prefix("case_name:")
            && let Some(label) = extract_first_double_quoted(rest)
        {
            catalog.register_log_fixture_label(label, format!("{rel_path}:{}", line_idx + 1));
        }

        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if in_multiline_attr {
            attr_bracket_depth = update_bracket_depth(attr_bracket_depth, trimmed);
            if attr_bracket_depth == 0 {
                in_multiline_attr = false;
            }
            continue;
        }
        if trimmed.starts_with("#[") {
            if trimmed == "#[test]" || trimmed.starts_with("#[test]") || trimmed.contains("::test]")
            {
                pending_test = true;
            }
            if trimmed.starts_with("#[ignore") {
                pending_ignore = true;
            }
            attr_bracket_depth = update_bracket_depth(0, trimmed);
            if attr_bracket_depth > 0 {
                in_multiline_attr = true;
            }
            continue;
        }

        if pending_test {
            if let Some(fn_name) = extract_fn_name(trimmed) {
                catalog.register_test_fn(
                    fn_name,
                    format!("{rel_path}:{}", line_idx + 1),
                    pending_ignore,
                );
            }
            pending_test = false;
            pending_ignore = false;
        } else {
            pending_ignore = false;
        }
    }
}

fn update_bracket_depth(mut depth: usize, line: &str) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    for ch in line.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth
}

fn extract_first_double_quoted(text: &str) -> Option<&str> {
    let start = text.find('"')?;
    let rest = &text[start + 1..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_fn_name(line: &str) -> Option<&str> {
    let fn_pos = line.find("fn ")?;
    let before = &line[..fn_pos];
    if !before.is_empty() && !before.ends_with(' ') && !before.ends_with('\t') {
        return None;
    }
    let after = &line[fn_pos + 3..];
    let name_len = after
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    if name_len == 0 {
        None
    } else {
        Some(&after[..name_len])
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TraceabilityLogContext<'a> {
    pub mode_label: &'a str,
    pub seed: u64,
    pub revision: &'a str,
    pub candidate_sha256: &'a str,
    pub duration_ms: u64,
    pub replay_cmd: &'a str,
    pub artifact_ref: &'a str,
}

#[must_use]
pub fn build_traceability_testlog_record(
    report: &PacketTraceabilityReport,
    ctx: TraceabilityLogContext<'_>,
) -> Value {
    let unresolved = report.unresolved_row_ids();
    let expected_digest = sha256_hex_bytes(
        format!(
            "{}:proven_all_active:known={}:superseded={}",
            report.packet_id, report.known_mismatch_count, report.superseded_goal_count
        )
        .as_bytes(),
    );
    let actual_digest = sha256_hex_bytes(
        format!(
            "{}:status={}:proven={}:missing={}:known={}:superseded={}:unmapped={}:rejected={}",
            report.packet_id,
            report.parity_evidence_status.as_str(),
            report.proven_count,
            report.missing_proof_count,
            report.known_mismatch_count,
            report.superseded_goal_count,
            report.unmapped_count,
            report.rejected_records.len(),
        )
        .as_bytes(),
    );
    let input_digest = report
        .parity_report_sha256
        .clone()
        .unwrap_or_else(|| sha256_hex_bytes(report.packet_id.as_bytes()));
    let passed = report.parity_evidence_status == ParityEvidenceStatus::Proven;
    let reason_code = if passed {
        "phase2c_traceability_proven"
    } else if !report.rejected_records.is_empty() {
        report.rejected_records[0].reason_code.as_str()
    } else if report.missing_proof_count > 0 {
        "missing_executed_proof"
    } else {
        "phase2c_traceability_blocked"
    };
    serde_json::json!({
        "schema_version": crate::log_contract::STRUCTURED_LOG_SCHEMA_VERSION,
        "ts_utc": current_utc_rfc3339(),
        "suite_id": "phase2c_traceability_gate",
        "test_or_scenario_id": format!("{}_traceability", report.packet_id.to_ascii_lowercase()),
        "packet_id": report.packet_id,
        "mode": ctx.mode_label,
        "seed": ctx.seed,
        "revision": ctx.revision,
        "candidate_sha256": ctx.candidate_sha256,
        "input_digest": input_digest,
        "expected_digest": expected_digest,
        "actual_digest": actual_digest,
        "state_before": {
            "structural_readiness": report.structural_readiness,
            "parity_report_strict_claim": report.parity_report_strict_claim,
            "parity_report_hardened_claim": report.parity_report_hardened_claim,
            "sidecar_source_hash_matches": report.sidecar_source_hash_matches,
        },
        "state_after": {
            "parity_evidence_status": report.parity_evidence_status.as_str(),
            "contract_rows": report.contract_row_count,
            "threat_rows": report.threat_row_count,
            "unit_ids": report.unit_id_count,
            "e2e_ids": report.e2e_id_count,
            "proven": report.proven_count,
            "missing_proof": report.missing_proof_count,
            "known_mismatch": report.known_mismatch_count,
            "superseded_goal": report.superseded_goal_count,
            "unmapped": report.unmapped_count,
            "rejected_records": report.rejected_records.len(),
            "unresolved_ids": unresolved,
        },
        "duration_ms": ctx.duration_ms,
        "outcome": if passed { "pass" } else { "fail" },
        "reason_code": reason_code,
        "exit_code": i32::from(!passed),
        "replay_cmd": ctx.replay_cmd,
        "artifact_refs": [ctx.artifact_ref],
    })
}

fn current_utc_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        GateAction, NOT_READY, OptimizationGateStatus, PacketReadiness, READY_FOR_IMPL,
        discover_phase2c_packets, validate_phase2c_optimization_gate, validate_phase2c_packet,
        validate_phase2c_packets, validate_phase2c_tree,
    };

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/phase2c")
    }

    fn optimization_root() -> PathBuf {
        // Tests must not depend on ignored local `artifacts/` state. Keep a
        // tracked optimization-gate fixture pack under crate fixtures and let
        // the CLI continue to validate the live artifact root separately.
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/optimization_gate/phase2c-gate")
    }

    fn test_packet_dirs() -> Vec<PathBuf> {
        let mut packets = discover_phase2c_packets(&fixture_root()).expect("discover packets");
        packets.retain(|path| {
            path.file_name()
                .and_then(|v| v.to_str())
                .is_some_and(|name| name.starts_with("FR-P2C-TEST-"))
        });
        packets
    }

    #[test]
    fn discovers_phase2c_packet_dirs() {
        let packets = test_packet_dirs();
        assert_eq!(packets.len(), 2);
        assert_eq!(
            packets[0].file_name().and_then(|v| v.to_str()),
            Some("FR-P2C-TEST-INVALID")
        );
        assert_eq!(
            packets[1].file_name().and_then(|v| v.to_str()),
            Some("FR-P2C-TEST-VALID")
        );
    }

    #[test]
    fn valid_packet_is_ready_for_impl() {
        let packet = fixture_root().join("FR-P2C-TEST-VALID");
        let report = validate_phase2c_packet(&packet).expect("validate valid packet");
        assert!(report.is_ready_for_impl());
        assert_eq!(report.readiness, PacketReadiness::ReadyForImpl);
        assert_eq!(report.readiness.as_str(), READY_FOR_IMPL);
        assert!(report.missing_files.is_empty());
        assert!(report.missing_fields.is_empty());
        assert!(report.errors.is_empty());
        assert_eq!(
            report.decision_ledger.recommended_action,
            GateAction::ProceedImpl
        );
        assert!(report.decision_ledger.posterior_contract_violation < 0.1_f64);
    }

    #[test]
    fn missing_mandatory_field_marks_packet_not_ready() {
        let packet = fixture_root().join("FR-P2C-TEST-INVALID");
        let report = validate_phase2c_packet(&packet).expect("validate invalid packet");
        assert_eq!(report.readiness, PacketReadiness::NotReady);
        assert_eq!(report.readiness.as_str(), NOT_READY);
        assert!(
            report
                .missing_fields
                .contains(&"fixture_manifest.command_acl_contract".to_string()),
            "expected mandatory field failure, missing_fields={:?}",
            report.missing_fields
        );
        assert_eq!(
            report.decision_ledger.recommended_action,
            GateAction::BlockImpl
        );
        assert!(report.decision_ledger.posterior_contract_violation > 0.01_f64);
    }

    #[test]
    fn tree_validation_includes_all_packets() {
        let reports = validate_phase2c_tree(&fixture_root()).expect("validate tree");
        assert!(reports.len() >= 2);
        let test_reports = reports
            .iter()
            .filter(|report| report.packet_id.starts_with("FR-P2C-TEST-"))
            .collect::<Vec<_>>();
        assert_eq!(test_reports.len(), 2);
        assert!(
            test_reports
                .iter()
                .any(|r| r.readiness == PacketReadiness::ReadyForImpl)
        );
        assert!(
            test_reports
                .iter()
                .any(|r| r.readiness == PacketReadiness::NotReady)
        );
    }

    #[test]
    fn packet_validation_parallel_path_is_deterministic() {
        let mut packet_dirs = test_packet_dirs();
        packet_dirs.reverse();
        let reports = validate_phase2c_packets(&packet_dirs).expect("parallel packet validation");
        let packet_ids = reports
            .iter()
            .map(|report| report.packet_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(packet_ids, vec!["FR-P2C-TEST-INVALID", "FR-P2C-TEST-VALID"]);
    }

    #[test]
    fn all_required_packet_files_have_presence_bits() {
        for file_name in super::REQUIRED_PACKET_FILES {
            assert!(
                super::file_presence_bit(file_name).is_some(),
                "missing bit mapping for required file {file_name}"
            );
        }
    }

    #[test]
    fn optimization_gate_validates_canonical_round_artifacts() {
        let report = validate_phase2c_optimization_gate(&optimization_root())
            .expect("validate optimization gate");
        assert_eq!(report.status, OptimizationGateStatus::Ready);
        assert!(
            report.baseline_mean_seconds.is_some(),
            "expected baseline mean from hyperfine summary"
        );
        assert!(
            report.after_mean_seconds.is_some(),
            "expected after mean from hyperfine summary"
        );
        assert!(
            report
                .rounds
                .iter()
                .any(|round| round.round_id == "round_dir_scan_mask"),
            "expected canonical round_dir_scan_mask to be validated"
        );
        assert!(
            report.rounds.iter().all(|round| round.is_ready()),
            "all canonical rounds should be complete: {:#?}",
            report.rounds
        );
    }

    #[test]
    fn optimization_gate_missing_root_is_not_ready() {
        let missing_root = fixture_root().join("missing_optimization_gate_root");
        let report =
            validate_phase2c_optimization_gate(&missing_root).expect("validate missing root");
        assert_eq!(report.status, OptimizationGateStatus::NotReady);
        assert!(
            report
                .missing_files
                .iter()
                .any(|file| file == "run_gate_bench.sh"),
            "missing_files should include run_gate_bench.sh: {:?}",
            report.missing_files
        );
    }

    #[test]
    fn phase2c_001_through_009_inventory_preserves_exact_251_ids_and_static_evidence_audit() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalog = super::TestSymbolCatalog::scan_workspace(&repo_root)
            .expect("scan workspace test symbol catalog");

        let expected_counts: [(&str, usize, usize, usize, usize); 9] = [
            ("FR-P2C-001", 10, 8, 11, 10),
            ("FR-P2C-002", 10, 8, 13, 13),
            ("FR-P2C-003", 17, 12, 18, 18),
            ("FR-P2C-004", 15, 11, 14, 14),
            ("FR-P2C-005", 14, 10, 14, 14),
            ("FR-P2C-006", 16, 11, 14, 14),
            ("FR-P2C-007", 16, 11, 14, 14),
            ("FR-P2C-008", 16, 11, 14, 14),
            ("FR-P2C-009", 16, 11, 14, 14),
        ];

        let mut total_u = 0_usize;
        let mut total_e = 0_usize;
        let mut total_c = 0_usize;
        let mut total_t = 0_usize;
        let mut total_static = 0_usize;
        let mut real_tests = 0_usize;
        let mut ignored_tests = 0_usize;
        let mut opt_labels = 0_usize;
        let mut log_labels = 0_usize;

        for (packet_id, exp_c, exp_t, exp_u, exp_e) in expected_counts {
            let packet_dir = fixture_root().join(packet_id);
            let inv = super::parse_packet_trace_inventory(&packet_dir)
                .expect("parse packet trace inventory");
            assert_eq!(inv.contract_rows.len(), exp_c, "{packet_id} C rows");
            assert_eq!(inv.threat_rows.len(), exp_t, "{packet_id} T rows");
            assert_eq!(inv.unit_scenarios.len(), exp_u, "{packet_id} U rows");
            assert_eq!(inv.e2e_scenarios.len(), exp_e, "{packet_id} E rows");
            if packet_id == "FR-P2C-001" {
                assert!(
                    !inv.e2e_scenarios
                        .iter()
                        .any(|row| row.row_id == "FR-P2C-001-E008"),
                    "FR-P2C-001-E008 must remain absent as in implementation_plan.md"
                );
            }
            if packet_id == "FR-P2C-005" {
                let c14 = inv
                    .contract_rows
                    .iter()
                    .find(|row| row.row_id == "FR-P2C-005-C14")
                    .expect("FR-P2C-005-C14");
                assert!(
                    c14.required_gates.contains(&super::V1Gate::G6),
                    "FR-P2C-005 durability rows must bind G6"
                );
            }
            total_c += inv.contract_rows.len();
            total_t += inv.threat_rows.len();
            total_u += inv.unit_scenarios.len();
            total_e += inv.e2e_scenarios.len();

            for entry in &inv.static_evidence_refs {
                total_static += 1;
                let audit = catalog.classify_static_label(&entry.category, &entry.label);
                match audit.status {
                    super::StaticEvidenceLabelKind::RealTestFn => real_tests += 1,
                    super::StaticEvidenceLabelKind::IgnoredTestFn => ignored_tests += 1,
                    super::StaticEvidenceLabelKind::OptimizationLabel => opt_labels += 1,
                    super::StaticEvidenceLabelKind::LogFixtureLabel => {
                        assert_eq!(entry.label, "fr_p2c_003_u005_unknown_command_parity");
                        log_labels += 1;
                    }
                    other => panic!(
                        "unexpected static label classification for {packet_id} {}: {other:?}",
                        entry.label
                    ),
                }
            }
        }

        assert_eq!(total_u, 126);
        assert_eq!(total_e, 125);
        assert_eq!(total_u + total_e, 251);
        assert_eq!(total_c, 130);
        assert_eq!(total_t, 93);
        assert_eq!(total_static, 84);
        assert_eq!(real_tests, 69);
        assert_eq!(ignored_tests, 5);
        assert_eq!(real_tests + ignored_tests, 74);
        assert_eq!(opt_labels, 9);
        assert_eq!(log_labels, 1);
    }

    #[test]
    fn pristine_packet_readiness_cannot_promote_parity_and_tracks_xzdbc_retirement() {
        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let catalog = super::TestSymbolCatalog::scan_workspace(&repo_root).expect("scan catalog");
        let options = super::EvidenceValidationOptions {
            repo_root: Some(repo_root),
            fixture_root: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")),
            ..super::EvidenceValidationOptions::default()
        };

        let report_001 = super::validate_phase2c_packet_evidence(
            &fixture_root().join("FR-P2C-001"),
            None,
            &catalog,
            &options,
        )
        .expect("validate FR-P2C-001 without evidence");
        assert_eq!(report_001.structural_readiness, READY_FOR_IMPL);
        assert_eq!(
            report_001.parity_report_strict_claim.as_deref(),
            Some("pass")
        );
        assert_eq!(
            report_001.parity_report_hardened_claim.as_deref(),
            Some("pass")
        );
        assert_eq!(
            report_001.parity_evidence_status,
            super::ParityEvidenceStatus::Blocked
        );
        assert_eq!(report_001.proven_count, 0);
        assert_eq!(report_001.missing_proof_count, 10 + 8 + 11 + 10);

        let report_009 = super::validate_phase2c_packet_evidence(
            &fixture_root().join("FR-P2C-009"),
            None,
            &catalog,
            &options,
        )
        .expect("validate FR-P2C-009 without evidence");
        assert_eq!(report_009.structural_readiness, READY_FOR_IMPL);
        assert_eq!(
            report_009.parity_evidence_status,
            super::ParityEvidenceStatus::Blocked
        );
        // 4 C + 3 T + 3 U + 3 E retired native wire-TLS rows under xzdbc.
        assert_eq!(report_009.superseded_goal_count, 13);
        let c05 = report_009
            .rows
            .iter()
            .find(|row| row.row_id == "FR-P2C-009-C05")
            .expect("FR-P2C-009-C05");
        assert!(matches!(
            &c05.disposition,
            super::RowDisposition::SupersededGoal { decision_ref, .. } if decision_ref == "xzdbc"
        ));
    }

    fn make_base_record(
        receipt_path: &std::path::Path,
        record_id: &str,
        selector: &str,
        mode: crate::log_contract::LogMode,
        evidence_class: super::EvidenceClass,
        gates: Vec<super::V1Gate>,
        row_ids: &[&str],
    ) -> super::ExecutedEvidenceRecord {
        let actual_cases = row_ids
            .iter()
            .enumerate()
            .map(|(idx, row_id)| format!("case_{idx}_{row_id}"))
            .collect::<Vec<_>>();
        let asserted_rows = row_ids
            .iter()
            .zip(actual_cases.iter())
            .map(|(row_id, case_name)| super::RowAssertion {
                row_id: (*row_id).to_string(),
                actual_case: case_name.clone(),
                observed_effect: format!("verified {row_id} via {case_name}"),
            })
            .collect::<Vec<_>>();
        super::ExecutedEvidenceRecord {
            schema_version: super::PHASE2C_EVIDENCE_SCHEMA_VERSION.to_string(),
            record_id: record_id.to_string(),
            packet_id: "FR-P2C-001".to_string(),
            candidate_sha256: "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8"
                .to_string(),
            source_revision: "5c2b847b3ea96822e405bed395dc8a67446e30e8".to_string(),
            test_binary: "fr-conformance::smoke".to_string(),
            selector: selector.to_string(),
            actual_cases,
            fixture_name: None,
            fixture_digest: None,
            mode,
            seed: 42,
            observed_event: "observed wire reply parity".to_string(),
            expected_digest: "deadbeef".to_string(),
            actual_digest: "deadbeef".to_string(),
            outcome: crate::log_contract::LogOutcome::Pass,
            evidence_class,
            gates,
            raw_receipt_path: receipt_path.to_string_lossy().to_string(),
            asserted_rows,
        }
    }

    #[test]
    fn evidence_validator_rejects_all_forged_controls_and_accepts_legitimate_multi_row_proofs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let receipt_path = tmp.path().join("raw_receipt.jsonl");
        std::fs::write(&receipt_path, "{\"ok\":true}\n").expect("write receipt");

        let mut catalog = super::TestSymbolCatalog::default();
        catalog.register_test_fn(
            "real_active_test",
            "crates/fr-conformance/tests/smoke.rs:1",
            false,
        );
        catalog.register_test_fn(
            "only_ignored_test",
            "crates/fr-conformance/tests/smoke.rs:2",
            true,
        );
        catalog.register_log_fixture_label(
            "fr_p2c_003_u005_unknown_command_parity",
            "crates/fr-conformance/src/lib.rs:5321",
        );

        let options = super::EvidenceValidationOptions {
            expected_candidate_sha256: Some(
                "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8".to_string(),
            ),
            expected_source_revision: Some("5c2b847b3ea96822e405bed395dc8a67446e30e8".to_string()),
            required_modes: vec![
                crate::log_contract::LogMode::Strict,
                crate::log_contract::LogMode::Hardened,
            ],
            verify_receipt_files: true,
            verify_fixture_files: true,
            require_fresh_sidecar: false,
            repo_root: None,
            fixture_root: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures")),
        };

        let p001 = fixture_root().join("FR-P2C-001");

        // 1. Positive: one multi-row LiveOracle run proves C01 + E001 across strict & hardened,
        //    and a fixture-only run proves U001 (unit) + C02 (explicitly model-scoped),
        //    while KnownMismatch + Unmapped are cleanly distinguished.
        let mut good_manifest = super::PacketEvidenceManifest::empty(
            "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8",
            "5c2b847b3ea96822e405bed395dc8a67446e30e8",
        );
        good_manifest.policy_overrides.insert(
            "FR-P2C-001-C02".to_string(),
            super::RowPolicyOverride::ModelScoped {
                reason: "unit-scoped barrier ordering model claim".to_string(),
            },
        );
        good_manifest.policy_overrides.insert(
            "FR-P2C-001-C03".to_string(),
            super::RowPolicyOverride::KnownMismatch {
                tracking_ref: "frankenredis-test-known".to_string(),
                reason: "tracked intentional edge mismatch".to_string(),
            },
        );
        good_manifest.policy_overrides.insert(
            "FR-P2C-001-C04".to_string(),
            super::RowPolicyOverride::Unmapped {
                reason: "explicitly unmapped pending socket harness".to_string(),
            },
        );

        for (suffix, mode) in [
            ("strict", crate::log_contract::LogMode::Strict),
            ("hardened", crate::log_contract::LogMode::Hardened),
        ] {
            good_manifest.records.push(make_base_record(
                &receipt_path,
                &format!("live_multi_{suffix}"),
                "real_active_test",
                mode,
                super::EvidenceClass::LiveOracle,
                vec![super::V1Gate::G3],
                &["FR-P2C-001-C01", "FR-P2C-001-E001"],
            ));
            let mut fixture_rec = make_base_record(
                &receipt_path,
                &format!("fixture_model_{suffix}"),
                "real_active_test",
                mode,
                super::EvidenceClass::Fixture,
                vec![super::V1Gate::G2],
                &["FR-P2C-001-U001", "FR-P2C-001-C02"],
            );
            let fixture_bytes = std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("fixtures/fr_p2c_001_eventloop_journey.json"),
            )
            .expect("read fixture");
            fixture_rec.fixture_name = Some("fr_p2c_001_eventloop_journey.json".to_string());
            fixture_rec.fixture_digest = Some(super::sha256_hex_bytes(&fixture_bytes));
            fixture_rec.actual_cases = vec![
                "ping_round_trip".to_string(),
                "set_contract_key".to_string(),
            ];
            fixture_rec.asserted_rows[0].actual_case = "ping_round_trip".to_string();
            fixture_rec.asserted_rows[1].actual_case = "set_contract_key".to_string();
            good_manifest.records.push(fixture_rec);
        }

        let report = super::validate_phase2c_packet_evidence(
            &p001,
            Some(&good_manifest),
            &catalog,
            &options,
        )
        .expect("validate good manifest");
        assert!(
            report.rejected_records.is_empty(),
            "{:?}",
            report.rejected_records
        );
        assert_eq!(report.proven_count, 4);
        assert_eq!(report.known_mismatch_count, 1);
        assert_eq!(report.unmapped_count, 1);
        assert_eq!(
            report.parity_evidence_status,
            super::ParityEvidenceStatus::Blocked,
            "remaining unproved rows must still block packet promotion"
        );
        for proven_id in [
            "FR-P2C-001-C01",
            "FR-P2C-001-E001",
            "FR-P2C-001-U001",
            "FR-P2C-001-C02",
        ] {
            let row = report
                .rows
                .iter()
                .find(|r| r.row_id == proven_id)
                .expect("row exists");
            assert!(
                matches!(row.disposition, super::RowDisposition::Proven { .. }),
                "expected {proven_id} Proven, got {:?}",
                row.disposition
            );
        }

        // 2. Negative controls: absent selector, ignored-only, log label posing as test,
        //    empty cases, duplicated case, wrong candidate, wrong revision, missing receipt,
        //    model posing as live TCP, single-mode omission.
        let mut bad_manifest = super::PacketEvidenceManifest::empty(
            "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8",
            "5c2b847b3ea96822e405bed395dc8a67446e30e8",
        );

        let absent_selector = make_base_record(
            &receipt_path,
            "bad_absent",
            "does_not_exist_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        let ignored_selector = make_base_record(
            &receipt_path,
            "bad_ignored",
            "only_ignored_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        let log_label_selector = make_base_record(
            &receipt_path,
            "bad_log_label",
            "fr_p2c_003_u005_unknown_command_parity",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        let mut empty_cases = make_base_record(
            &receipt_path,
            "bad_empty_cases",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        empty_cases.actual_cases.clear();

        let mut dup_cases = make_base_record(
            &receipt_path,
            "bad_dup_cases",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        dup_cases.actual_cases = vec!["dup".to_string(), "dup".to_string()];
        dup_cases.asserted_rows[0].actual_case = "dup".to_string();

        let mut stale_candidate = make_base_record(
            &receipt_path,
            "bad_stale_candidate",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        stale_candidate.candidate_sha256 =
            "f6082e1ae4ac6395478eba52d2e0db0f752dea1425b2936b9f6fe3283e5e6495".to_string();

        let mut wrong_revision = make_base_record(
            &receipt_path,
            "bad_wrong_rev",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        wrong_revision.source_revision = "0000000000000000000000000000000000000000".to_string();

        let mut missing_receipt = make_base_record(
            &tmp.path().join("does_not_exist.jsonl"),
            "bad_missing_receipt",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-C01"],
        );
        missing_receipt.raw_receipt_path = tmp
            .path()
            .join("does_not_exist.jsonl")
            .to_string_lossy()
            .to_string();

        // Model evidence posing as TCP for E001 (both strict & hardened) -> MUST NOT prove E001!
        let model_as_tcp_strict = make_base_record(
            &receipt_path,
            "bad_model_as_tcp_strict",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::Model,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-E001"],
        );
        let model_as_tcp_hardened = make_base_record(
            &receipt_path,
            "bad_model_as_tcp_hardened",
            "real_active_test",
            crate::log_contract::LogMode::Hardened,
            super::EvidenceClass::Model,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-E001"],
        );
        // Single-mode only (Strict without Hardened) -> MUST NOT prove E002!
        let single_mode_only = make_base_record(
            &receipt_path,
            "bad_single_mode_only",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::LiveOracle,
            vec![super::V1Gate::G3],
            &["FR-P2C-001-E002"],
        );

        // Empty fixture file control in isolated temp dir.
        let empty_fixture_path = tmp.path().join("empty_fixture.json");
        std::fs::write(&empty_fixture_path, "{\"suite\":\"empty\",\"cases\":[]}")
            .expect("write empty fixture");
        let mut empty_fixture_rec = make_base_record(
            &receipt_path,
            "bad_empty_fixture",
            "real_active_test",
            crate::log_contract::LogMode::Strict,
            super::EvidenceClass::Fixture,
            vec![super::V1Gate::G2],
            &["FR-P2C-001-U001"],
        );
        empty_fixture_rec.fixture_name = Some("empty_fixture.json".to_string());
        let mut empty_fix_options = options.clone();
        empty_fix_options.fixture_root = Some(tmp.path().to_path_buf());
        empty_fix_options.require_fresh_sidecar = true;
        let mut empty_fix_manifest = super::PacketEvidenceManifest::empty(
            "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8",
            "5c2b847b3ea96822e405bed395dc8a67446e30e8",
        );
        empty_fix_manifest.records.push(empty_fixture_rec);
        let empty_fix_report = super::validate_phase2c_packet_evidence(
            &p001,
            Some(&empty_fix_manifest),
            &catalog,
            &empty_fix_options,
        )
        .expect("validate empty fixture manifest");
        assert!(
            empty_fix_report
                .rejected_records
                .iter()
                .any(|r| r.reason_code == "empty_fixture_file"),
            "empty fixture file must be rejected: {:?}",
            empty_fix_report.rejected_records
        );
        assert!(
            empty_fix_report
                .blocking_reasons
                .iter()
                .any(|r| r.contains("stale_raptorq_sidecar")),
            "stale RaptorQ sidecar must block when require_fresh_sidecar is true: {:?}",
            empty_fix_report.blocking_reasons
        );

        let log_rec = super::build_traceability_testlog_record(
            &empty_fix_report,
            super::TraceabilityLogContext {
                mode_label: "strict+hardened",
                seed: 42,
                revision: "5c2b847b3ea96822e405bed395dc8a67446e30e8",
                candidate_sha256: "3b49321151d689e285f47ab9fc35f7b012ecadbd24b9de25b69977ac270864e8",
                duration_ms: 5,
                replay_cmd: "cargo run -p fr-conformance --bin phase2c_schema_gate -- --trace-audit",
                artifact_ref: "<trace-report>",
            },
        );
        assert_eq!(log_rec["schema_version"], "fr_testlog_v1");
        assert_eq!(log_rec["outcome"], "fail");
        assert_eq!(log_rec["exit_code"], 1);
        assert!(
            !log_rec["state_after"]["unresolved_ids"]
                .as_array()
                .expect("unresolved")
                .is_empty()
        );

        bad_manifest.records = vec![
            absent_selector,
            ignored_selector,
            log_label_selector,
            empty_cases,
            dup_cases,
            stale_candidate,
            wrong_revision,
            missing_receipt,
            model_as_tcp_strict,
            model_as_tcp_hardened,
            single_mode_only,
        ];

        let bad_report =
            super::validate_phase2c_packet_evidence(&p001, Some(&bad_manifest), &catalog, &options)
                .expect("validate bad manifest");
        assert_eq!(bad_report.proven_count, 0);
        assert_eq!(
            bad_report.parity_evidence_status,
            super::ParityEvidenceStatus::Blocked
        );

        let codes = bad_report
            .rejected_records
            .iter()
            .map(|r| r.reason_code.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        for expected_code in [
            "selector_not_found",
            "ignored_selector_not_executed",
            "log_label_not_executable_test",
            "empty_executed_cases",
            "duplicate_case_entry",
            "stale_or_mismatched_candidate",
            "stale_or_mismatched_revision",
            "missing_raw_receipt",
        ] {
            assert!(
                codes.contains(expected_code),
                "expected rejection code '{expected_code}', got {codes:?}"
            );
        }

        let e001 = bad_report
            .rows
            .iter()
            .find(|r| r.row_id == "FR-P2C-001-E001")
            .expect("E001");
        match &e001.disposition {
            super::RowDisposition::MissingProof {
                rejection_reasons, ..
            } => assert!(
                rejection_reasons
                    .iter()
                    .any(|reason| reason.contains("insufficient_evidence_class")),
                "expected insufficient_evidence_class on E001, got {rejection_reasons:?}"
            ),
            other => panic!("expected MissingProof on E001, got {other:?}"),
        }

        let e002 = bad_report
            .rows
            .iter()
            .find(|r| r.row_id == "FR-P2C-001-E002")
            .expect("E002");
        match &e002.disposition {
            super::RowDisposition::MissingProof { missing_modes, .. } => {
                assert_eq!(missing_modes, &[crate::log_contract::LogMode::Hardened]);
            }
            other => panic!("expected MissingProof with missing Hardened on E002, got {other:?}"),
        }
    }
}
