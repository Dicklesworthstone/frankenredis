#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use fr_conformance::log_contract::LogMode;
use fr_conformance::phase2c_schema::{
    EvidenceValidationOptions, NOT_READY, OptimizationGateStatus, PacketEvidenceManifest,
    PacketReadiness, ParityEvidenceStatus, TestSymbolCatalog, TraceabilityLogContext,
    build_traceability_testlog_record, discover_phase2c_packets,
    validate_phase2c_optimization_gate, validate_phase2c_packet_evidence, validate_phase2c_packets,
};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut emit_decision_ledger = false;
    let mut optimization_gate = false;
    let mut trace_audit = false;
    let mut trace_cfg = TraceAuditArgs::default();
    let mut args = Vec::new();
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--decision-ledger" | "--galaxy-brain" => {
                emit_decision_ledger = true;
            }
            "--optimization-gate" | "--perf-gate" => {
                optimization_gate = true;
            }
            "--trace-audit" => {
                trace_audit = true;
            }
            "--evidence" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--evidence requires a path argument".to_string())?;
                trace_cfg.evidence_path = Some(PathBuf::from(value));
            }
            "--expected-candidate" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--expected-candidate requires a sha256 argument".to_string())?;
                trace_cfg.expected_candidate = Some(value);
            }
            "--expected-revision" => {
                let value = iter.next().ok_or_else(|| {
                    "--expected-revision requires a revision argument".to_string()
                })?;
                trace_cfg.expected_revision = Some(value);
            }
            "--mode" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--mode requires strict|hardened|both".to_string())?;
                trace_cfg.mode_label = value;
            }
            "--repo-root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--repo-root requires a path argument".to_string())?;
                trace_cfg.repo_root = Some(PathBuf::from(value));
            }
            "--fixture-root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--fixture-root requires a path argument".to_string())?;
                trace_cfg.fixture_root = Some(PathBuf::from(value));
            }
            "--json-out" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--json-out requires a path argument".to_string())?;
                trace_cfg.json_out = Some(PathBuf::from(value));
            }
            "--log-jsonl" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--log-jsonl requires a path argument".to_string())?;
                trace_cfg.log_jsonl = Some(PathBuf::from(value));
            }
            "--require-fresh-sidecar" => {
                trace_cfg.require_fresh_sidecar = true;
            }
            "--report-only" => {
                trace_cfg.report_only = true;
            }
            _ => args.push(arg),
        }
    }

    if optimization_gate {
        return run_optimization_gate(args);
    }
    if trace_audit {
        return run_trace_audit(args, trace_cfg);
    }

    let default_root = resolve_repo_root(None).join("artifacts/phase2c");

    let packet_dirs = if args.is_empty() {
        discover_phase2c_packets(&default_root)?
    } else {
        args.into_iter().map(PathBuf::from).collect::<Vec<_>>()
    };

    if packet_dirs.is_empty() {
        println!(
            "status: {NOT_READY}\nreason: no packet directories found (expected FR-P2C-* under {})",
            default_root.display()
        );
        return Ok(ExitCode::from(1));
    }

    let mut has_not_ready = false;

    let reports = validate_phase2c_packets(&packet_dirs)?;
    for report in reports {
        println!("packet: {}", report.packet_id);
        println!(
            "schema_version: {}",
            report.schema_version.as_deref().unwrap_or("<missing>")
        );
        println!("status: {}", report.readiness.as_str());
        if !report.missing_files.is_empty() {
            println!("missing_files: {}", report.missing_files.join(", "));
        }
        if !report.missing_fields.is_empty() {
            println!("missing_fields: {}", report.missing_fields.join(", "));
        }
        if !report.errors.is_empty() {
            println!("errors: {}", report.errors.join(" | "));
        }
        if emit_decision_ledger {
            println!(
                "decision.posterior_contract_violation: {:.6}",
                report.decision_ledger.posterior_contract_violation
            );
            println!(
                "decision.expected_loss.proceed_impl: {:.6}",
                report.decision_ledger.expected_loss_proceed
            );
            println!(
                "decision.expected_loss.block_impl: {:.6}",
                report.decision_ledger.expected_loss_block
            );
            println!(
                "decision.recommended_action: {}",
                report.decision_ledger.recommended_action.as_str()
            );
            if !report.decision_ledger.evidence_terms.is_empty() {
                let summary = report
                    .decision_ledger
                    .evidence_terms
                    .iter()
                    .map(|term| {
                        format!(
                            "{}(count={},log_odds_shift={:.3})",
                            term.signal, term.count, term.log_odds_shift
                        )
                    })
                    .collect::<Vec<_>>();
                println!("decision.evidence_terms: {}", summary.join(", "));
            }
        }
        println!("---");

        if report.readiness == PacketReadiness::NotReady {
            has_not_ready = true;
        }
    }

    if has_not_ready {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

fn run_optimization_gate(args: Vec<String>) -> Result<ExitCode, String> {
    let default_root = resolve_repo_root(None).join("artifacts/optimization/phase2c-gate");
    let gate_root = match args.as_slice() {
        [] => default_root,
        [root] => PathBuf::from(root),
        _ => {
            return Err(
                "optimization gate accepts at most one optional path argument: <optimization_root>"
                    .to_string(),
            );
        }
    };

    let report = validate_phase2c_optimization_gate(&gate_root)?;
    println!("optimization_root: {}", report.root.display());
    println!("status: {}", report.status.as_str());
    if let Some(mean) = report.baseline_mean_seconds {
        println!("baseline_mean_seconds: {mean:.9}");
    }
    if let Some(mean) = report.after_mean_seconds {
        println!("after_mean_seconds: {mean:.9}");
    }
    if !report.missing_files.is_empty() {
        println!("missing_files: {}", report.missing_files.join(", "));
    }
    if !report.errors.is_empty() {
        println!("errors: {}", report.errors.join(" | "));
    }
    for round in &report.rounds {
        println!("round: {}", round.round_id);
        println!(
            "round_status: {}",
            if round.is_ready() {
                OptimizationGateStatus::Ready.as_str()
            } else {
                OptimizationGateStatus::NotReady.as_str()
            }
        );
        if let Some(claim_id) = round.claim_id.as_deref() {
            println!("round_claim_id: {claim_id}");
        }
        if let Some(evidence_id) = round.evidence_id.as_deref() {
            println!("round_evidence_id: {evidence_id}");
        }
        if let Some(delta_percent) = round.delta_percent {
            println!("round_delta_percent: {delta_percent:.3}");
        }
        if !round.missing_files.is_empty() {
            println!("round_missing_files: {}", round.missing_files.join(", "));
        }
        if !round.errors.is_empty() {
            println!("round_errors: {}", round.errors.join(" | "));
        }
        println!("---");
    }

    if report.status == OptimizationGateStatus::Ready {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

#[derive(Debug, Default)]
struct TraceAuditArgs {
    evidence_path: Option<PathBuf>,
    expected_candidate: Option<String>,
    expected_revision: Option<String>,
    mode_label: String,
    repo_root: Option<PathBuf>,
    fixture_root: Option<PathBuf>,
    json_out: Option<PathBuf>,
    log_jsonl: Option<PathBuf>,
    require_fresh_sidecar: bool,
    report_only: bool,
}

fn resolve_repo_root(explicit: Option<&std::path::Path>) -> PathBuf {
    if let Some(root) = explicit {
        return root.to_path_buf();
    }
    if let Ok(cwd) = env::current_dir() {
        for ancestor in cwd.ancestors() {
            if ancestor
                .join("crates/fr-conformance/fixtures/phase2c")
                .is_dir()
            {
                return ancestor.to_path_buf();
            }
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run_trace_audit(args: Vec<String>, cfg: TraceAuditArgs) -> Result<ExitCode, String> {
    let started = Instant::now();
    let repo_root = resolve_repo_root(cfg.repo_root.as_deref());
    let default_phase2c_root = repo_root.join("crates/fr-conformance/fixtures/phase2c");
    let default_fixture_root = repo_root.join("crates/fr-conformance/fixtures");

    let packet_dirs = if args.is_empty() {
        discover_phase2c_packets(&default_phase2c_root)?
            .into_iter()
            .filter(|dir| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| !name.starts_with("FR-P2C-TEST-"))
            })
            .collect::<Vec<_>>()
    } else {
        args.into_iter().map(PathBuf::from).collect::<Vec<_>>()
    };

    if packet_dirs.is_empty() {
        return Err(format!(
            "no Phase 2C packet directories found under {}",
            default_phase2c_root.display()
        ));
    }

    let mode_label = if cfg.mode_label.is_empty() {
        "strict+hardened".to_string()
    } else {
        cfg.mode_label.clone()
    };
    let required_modes = match mode_label.as_str() {
        "strict" => vec![LogMode::Strict],
        "hardened" => vec![LogMode::Hardened],
        "both" | "strict+hardened" => vec![LogMode::Strict, LogMode::Hardened],
        other => {
            return Err(format!(
                "invalid --mode '{other}': expected strict, hardened, or both"
            ));
        }
    };

    let manifest = match cfg.evidence_path.as_deref() {
        Some(path) => {
            let raw = fs::read(path).map_err(|err| {
                format!("failed to read evidence manifest {}: {err}", path.display())
            })?;
            let parsed = serde_json::from_slice::<PacketEvidenceManifest>(&raw).map_err(|err| {
                format!("invalid evidence manifest JSON {}: {err}", path.display())
            })?;
            Some(parsed)
        }
        None => None,
    };

    let catalog = TestSymbolCatalog::scan_workspace(&repo_root)?;
    let options = EvidenceValidationOptions {
        expected_candidate_sha256: cfg.expected_candidate.clone(),
        expected_source_revision: cfg.expected_revision.clone(),
        required_modes,
        verify_receipt_files: true,
        verify_fixture_files: true,
        require_fresh_sidecar: cfg.require_fresh_sidecar,
        repo_root: Some(repo_root),
        fixture_root: Some(cfg.fixture_root.unwrap_or(default_fixture_root)),
    };

    let mut reports = Vec::with_capacity(packet_dirs.len());
    let mut log_lines = Vec::with_capacity(packet_dirs.len());
    let mut any_blocked = false;
    let candidate_label = cfg
        .expected_candidate
        .as_deref()
        .or_else(|| manifest.as_ref().map(|m| m.candidate_sha256.as_str()))
        .unwrap_or("unpinned");
    let revision_label = cfg
        .expected_revision
        .as_deref()
        .or_else(|| manifest.as_ref().map(|m| m.source_revision.as_str()))
        .unwrap_or("unpinned");

    for packet_dir in &packet_dirs {
        let packet_started = Instant::now();
        let report =
            validate_phase2c_packet_evidence(packet_dir, manifest.as_ref(), &catalog, &options)?;
        let elapsed_ms = u64::try_from(packet_started.elapsed().as_millis()).unwrap_or(u64::MAX);

        println!("packet: {}", report.packet_id);
        println!("structural_readiness: {}", report.structural_readiness);
        println!(
            "parity_evidence_status: {}",
            report.parity_evidence_status.as_str()
        );
        println!(
            "inventory: C={} T={} U={} E={} (U+E={})",
            report.contract_row_count,
            report.threat_row_count,
            report.unit_id_count,
            report.e2e_id_count,
            report.unit_id_count + report.e2e_id_count
        );
        println!(
            "dispositions: proven={} missing_proof={} known_mismatch={} superseded_goal={} unmapped={} rejected_records={}",
            report.proven_count,
            report.missing_proof_count,
            report.known_mismatch_count,
            report.superseded_goal_count,
            report.unmapped_count,
            report.rejected_records.len()
        );
        println!(
            "sidecar_source_hash_matches: {}",
            report.sidecar_source_hash_matches
        );
        if !report.blocking_reasons.is_empty() {
            println!("blocking_reasons: {}", report.blocking_reasons.join(" | "));
        }
        println!("---");

        if report.parity_evidence_status == ParityEvidenceStatus::Blocked {
            any_blocked = true;
        }

        let log_rec = build_traceability_testlog_record(
            &report,
            TraceabilityLogContext {
                mode_label: &mode_label,
                seed: 0,
                revision: revision_label,
                candidate_sha256: candidate_label,
                duration_ms: elapsed_ms,
                replay_cmd: "cargo run -p fr-conformance --bin phase2c_schema_gate -- --trace-audit",
                artifact_ref: "<trace-report>",
            },
        );
        log_lines.push(
            serde_json::to_string(&log_rec)
                .map_err(|err| format!("failed to serialize trace log record: {err}"))?,
        );
        reports.push(report);
    }

    if let Some(json_out) = cfg.json_out {
        if let Some(parent) = json_out.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create directory {}: {err}", parent.display()))?;
        }
        let summary = serde_json::json!({
            "schema_version": fr_conformance::phase2c_schema::PHASE2C_EVIDENCE_SCHEMA_VERSION,
            "mode": mode_label,
            "candidate_sha256": candidate_label,
            "source_revision": revision_label,
            "duration_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "all_proven": !any_blocked,
            "packets": reports,
        });
        let encoded = serde_json::to_string_pretty(&summary)
            .map_err(|err| format!("failed to serialize JSON report: {err}"))?;
        fs::write(&json_out, encoded)
            .map_err(|err| format!("failed to write {}: {err}", json_out.display()))?;
    }

    if let Some(log_jsonl) = cfg.log_jsonl {
        if let Some(parent) = log_jsonl.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create directory {}: {err}", parent.display()))?;
        }
        let mut payload = log_lines.join("\n");
        payload.push('\n');
        fs::write(&log_jsonl, payload)
            .map_err(|err| format!("failed to write {}: {err}", log_jsonl.display()))?;
    }

    if any_blocked && !cfg.report_only {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}
