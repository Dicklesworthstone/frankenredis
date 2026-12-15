#![forbid(unsafe_code)]

use std::fmt;

/// Advisory checks on the file descriptor used for I/O. Paths and contents
/// never enter the diagnostic or its rate limiter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SensitiveFile {
    Config,
    Sentinel,
    Acl,
    Persistence,
    Ledger,
    Cluster,
    Key,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AccessWarning {
    UnexpectedOwner,
    GroupWrite,
    OtherWrite,
    UnexpectedGroupRead,
    OtherRead,
    ParentDirWritable,
    MetadataUnavailable,
}

impl SensitiveFile {
    /// Only call at open or publication, never for individual AOF appends.
    pub fn inspect(self, file: &std::fs::File) {
        #[cfg(unix)]
        match file.metadata() {
            Ok(metadata) => self.inspect_metadata(&metadata),
            Err(_) => self.warn_keyed(0, 0, AccessWarning::MetadataUnavailable),
        }
        #[cfg(not(unix))]
        {
            use std::io::Write;
            use std::sync::atomic::{AtomicBool, Ordering};
            static NOTIFIED: AtomicBool = AtomicBool::new(false);
            let _ = file;
            if !NOTIFIED.swap(true, Ordering::Relaxed) {
                let _ = writeln!(
                    std::io::stderr(),
                    "warning file_access class=all reason=unsupported review platform file ACLs"
                );
            }
        }
    }

    /// Inspect parent directory permissions for world-writable non-sticky
    /// hazards (`mode & 0o002 != 0 && mode & 0o1000 == 0`). Never prints the
    /// directory path or UID.
    pub fn inspect_parent_dir(self, path: &std::path::Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            if let Ok(metadata) = std::fs::metadata(parent)
                && metadata.is_dir()
                && is_world_writable_non_sticky_dir(metadata.mode())
            {
                self.warn_keyed(
                    metadata.dev(),
                    metadata.ino(),
                    AccessWarning::ParentDirWritable,
                );
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    #[cfg(unix)]
    fn inspect_metadata(self, metadata: &std::fs::Metadata) {
        use std::os::unix::fs::MetadataExt;
        if metadata.is_file() {
            let dev = metadata.dev();
            let ino = metadata.ino();
            check_access(
                metadata.mode(),
                metadata.uid(),
                metadata.gid(),
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
                |reason| self.warn_keyed(dev, ino, reason),
            );
        }
    }

    pub fn open(self, path: &std::path::Path) -> std::io::Result<std::fs::File> {
        let file = std::fs::File::open(path)?;
        self.inspect(&file);
        self.inspect_parent_dir(path);
        Ok(file)
    }

    pub fn read(self, path: &std::path::Path) -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let mut file = self.open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    #[cfg(unix)]
    fn warn_keyed(self, dev: u64, ino: u64, reason: AccessWarning) {
        use std::io::Write;
        use std::sync::OnceLock;
        use std::sync::atomic::AtomicU64;
        use std::time::Instant;

        // Fixed-size lock-free, allocation-free, fork-safe rate-limit table
        // keyed by (class, dev, ino, reason) so two distinct insecure files in
        // the same class BOTH emit warnings while repeated opens of the SAME
        // file inode remain suppressed for 60s without disclosing paths or UIDs.
        const SLOTS: usize = 64;
        static KEYS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
        static NEXT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
        static START: OnceLock<Instant> = OnceLock::new();
        let now = START.get_or_init(Instant::now).elapsed().as_secs();
        let key = file_access_slot_key(self, dev, ino, reason);
        if !claim_keyed_warning(&KEYS, &NEXT, key, now) {
            return;
        }
        let class = match self {
            Self::Config => "config",
            Self::Sentinel => "sentinel",
            Self::Acl => "acl",
            Self::Persistence => "persistence",
            Self::Ledger => "ledger",
            Self::Cluster => "cluster",
            Self::Key => "key",
        };
        let (code, advice) = match reason {
            AccessWarning::UnexpectedOwner => {
                ("unexpected_owner", "verify service or root ownership")
            }
            AccessWarning::GroupWrite => ("group_write", "restrict group writes"),
            AccessWarning::OtherWrite => ("other_write", "restrict public writes"),
            AccessWarning::UnexpectedGroupRead => {
                ("unexpected_group_read", "verify the service group")
            }
            AccessWarning::OtherRead => ("other_read", "restrict public reads"),
            AccessWarning::ParentDirWritable => (
                "parent_dir_writable",
                "restrict parent directory writes or set sticky bit",
            ),
            AccessWarning::MetadataUnavailable => ("metadata_unavailable", "check access manually"),
        };
        let _ = writeln!(
            std::io::stderr(),
            "warning file_access class={class} reason={code} {advice}"
        );
    }
}

#[cfg(unix)]
fn is_world_writable_non_sticky_dir(mode: u32) -> bool {
    (mode & 0o002) != 0 && (mode & 0o1000) == 0
}

#[cfg(unix)]
fn file_access_slot_key(class: SensitiveFile, dev: u64, ino: u64, reason: AccessWarning) -> u64 {
    // Non-zero FNV-1a 64-bit mix over (class, dev, ino, reason).
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for word in [class as u64, reason as u64, dev, ino] {
        h ^= word;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if h == 0 { 1 } else { h }
}

#[cfg(unix)]
fn claim_keyed_warning(
    keys: &[std::sync::atomic::AtomicU64],
    next: &[std::sync::atomic::AtomicU64],
    key: u64,
    now: u64,
) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let n = keys.len();
    let start = (key as usize) % n;
    for probe in 0..n {
        let idx = (start + probe) % n;
        let cur = keys[idx].load(Relaxed);
        if cur == key {
            return claim_warning(&next[idx], now);
        }
        if cur == 0 {
            if keys[idx].compare_exchange(0, key, Relaxed, Relaxed).is_ok() {
                return claim_warning(&next[idx], now);
            }
            if keys[idx].load(Relaxed) == key {
                return claim_warning(&next[idx], now);
            }
        }
    }
    // Table saturated: reuse the primary hashed slot once its 60s window expires.
    if claim_warning(&next[start], now) {
        keys[start].store(key, Relaxed);
        return true;
    }
    false
}

#[cfg(unix)]
fn claim_warning(next: &std::sync::atomic::AtomicU64, now: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    next.try_update(Relaxed, Relaxed, |deadline| {
        (now >= deadline).then_some(now.saturating_add(60))
    })
    .is_ok()
}

#[cfg(unix)]
fn check_access(
    mode: u32,
    owner: u32,
    group: u32,
    service: u32,
    service_group: u32,
    mut warn: impl FnMut(AccessWarning),
) {
    if owner != service && owner != 0 {
        warn(AccessWarning::UnexpectedOwner);
    }
    if mode & 0o020 != 0 {
        warn(AccessWarning::GroupWrite);
    }
    if mode & 0o002 != 0 {
        warn(AccessWarning::OtherWrite);
    }
    if mode & 0o040 != 0 && group != service_group {
        warn(AccessWarning::UnexpectedGroupRead);
    }
    if mode & 0o004 != 0 {
        warn(AccessWarning::OtherRead);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Strict,
    Hardened,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HardenedDeviationCategory {
    /// Allow additional parser diagnostics while preserving wire-level error behavior.
    BoundedParserDiagnostics,
    /// Allow bounded replay repair for recoverable persistence edge cases.
    BoundedReplayRepair,
    /// Allow deterministic resource clamps for hostile or malformed load spikes.
    ResourceClamp,
    /// Allow metadata sanitization when compatibility metadata is malformed.
    MetadataSanitization,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreatClass {
    ParserAbuse,
    MetadataAmbiguity,
    VersionSkew,
    ResourceExhaustion,
    PersistenceTampering,
    ReplicationOrderAttack,
    AuthPolicyConfusion,
    ConfigDowngradeAbuse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriftSeverity {
    S0,
    S1,
    S2,
    S3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionAction {
    FailClosed,
    BoundedDefense,
    RejectNonAllowlisted,
}

pub const HARDENED_ALLOWLIST_DEFAULT: [HardenedDeviationCategory; 4] = [
    HardenedDeviationCategory::BoundedParserDiagnostics,
    HardenedDeviationCategory::BoundedReplayRepair,
    HardenedDeviationCategory::ResourceClamp,
    HardenedDeviationCategory::MetadataSanitization,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibilityGate {
    pub max_array_len: usize,
    pub max_bulk_len: usize,
}

impl Default for CompatibilityGate {
    fn default() -> Self {
        // Strict mode must "maximize observable compatibility" with "no
        // behavior-altering repairs" (AGENTS Compatibility Doctrine), so the
        // default gate imposes NO cap beyond what redis itself enforces:
        //   * multibulk count up to INT_MAX (redis rejects only `ll > INT_MAX`)
        //   * bulk length governed solely by proto-max-bulk-len, which
        //     parser_config()'s `gate.max_bulk_len.min(proto_max_bulk_len)`
        //     already applies — so usize::MAX here defers entirely to it.
        // The tighter array/bulk safety caps are a HARDENED-mode guard, not a
        // strict-mode behavior change — see `CompatibilityGate::hardened()`.
        Self {
            max_array_len: i32::MAX as usize,
            max_bulk_len: usize::MAX,
        }
    }
}

impl CompatibilityGate {
    /// Hardened-mode safety caps: bound the command multibulk count and bulk
    /// length to defend against malformed/hostile oversized frames. These are
    /// deliberate behavioral guards and therefore live in hardened mode, never
    /// strict (AGENTS Security vs Compatibility doctrine).
    #[must_use]
    pub fn hardened() -> Self {
        Self {
            max_array_len: 1024,
            max_bulk_len: 8 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePolicy {
    pub mode: Mode,
    pub gate: CompatibilityGate,
    pub emit_evidence_ledger: bool,
    pub hardened_allowlist: Vec<HardenedDeviationCategory>,
}

impl Default for RuntimePolicy {
    fn default() -> Self {
        Self {
            mode: Mode::Strict,
            gate: CompatibilityGate::default(),
            emit_evidence_ledger: true,
            hardened_allowlist: Vec::new(),
        }
    }
}

impl RuntimePolicy {
    #[must_use]
    pub fn hardened() -> Self {
        Self {
            mode: Mode::Hardened,
            gate: CompatibilityGate::hardened(),
            hardened_allowlist: HARDENED_ALLOWLIST_DEFAULT.to_vec(),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_deviation_allowed(&self, category: HardenedDeviationCategory) -> bool {
        self.mode == Mode::Hardened && self.hardened_allowlist.contains(&category)
    }

    #[must_use]
    pub fn decide(
        &self,
        threat: ThreatClass,
        preferred_deviation: Option<HardenedDeviationCategory>,
    ) -> (DecisionAction, DriftSeverity) {
        match self.mode {
            Mode::Strict => (DecisionAction::FailClosed, DriftSeverity::S0),
            Mode::Hardened => match preferred_deviation {
                Some(category) if self.is_deviation_allowed(category) => {
                    (DecisionAction::BoundedDefense, DriftSeverity::S1)
                }
                Some(_) => (DecisionAction::RejectNonAllowlisted, DriftSeverity::S2),
                None => match threat {
                    ThreatClass::ParserAbuse
                    | ThreatClass::MetadataAmbiguity
                    | ThreatClass::VersionSkew
                    | ThreatClass::ResourceExhaustion
                    | ThreatClass::PersistenceTampering
                    | ThreatClass::ReplicationOrderAttack
                    | ThreatClass::AuthPolicyConfusion
                    | ThreatClass::ConfigDowngradeAbuse => {
                        (DecisionAction::FailClosed, DriftSeverity::S0)
                    }
                },
            },
        }
    }

    /// Evaluate a consequential policy site using explicit deterministic rules.
    ///
    /// Fixed rules never invent a calibrated probability or confidence score.
    #[must_use]
    pub fn decide_fixed_audited(
        &self,
        threat: ThreatClass,
        preferred_deviation: Option<HardenedDeviationCategory>,
    ) -> AuditedDecision {
        let (action, severity) = self.decide(threat, preferred_deviation);
        let fallback_reason = match (self.mode, action) {
            (Mode::Strict, _) => DecisionFallbackReason::StrictModeOverride,
            (Mode::Hardened, DecisionAction::RejectNonAllowlisted) => {
                DecisionFallbackReason::NonAllowlistedDeviation
            }
            _ => DecisionFallbackReason::None,
        };
        AuditedDecision {
            action,
            severity,
            kind: DecisionKind::FixedRule {
                rule_version: POLICY_RULE_VERSION,
            },
            rule_version: POLICY_RULE_VERSION,
            calibrated_confidence: None,
            fallback_reason,
            expected_loss_fail_closed: None,
            expected_loss_bounded_defense: None,
        }
    }

    /// Evaluate an optional risk-estimated decision under an asymmetric loss table,
    /// falling back deterministically to `FailClosed` on strict mode, non-allowlisted
    /// deviations, missing/non-finite/stale signals, drift threshold breaches, or ties.
    ///
    /// Security invariant: degraded confidence or calibration drift can NEVER expand
    /// privileges beyond `self.decide(threat, preferred_deviation)`.
    #[must_use]
    pub fn decide_calibrated_or_fallback(
        &self,
        threat: ThreatClass,
        preferred_deviation: Option<HardenedDeviationCategory>,
        signal: &RiskSignal,
        loss_table: &AsymmetricLossTable,
        model_version: &'static str,
    ) -> AuditedDecision {
        let fixed = self.decide_fixed_audited(threat, preferred_deviation);
        if fixed.action != DecisionAction::BoundedDefense {
            return fixed;
        }

        let fail_closed_with =
            |reason: DecisionFallbackReason, loss_fc: Option<f64>, loss_bd: Option<f64>| {
                AuditedDecision {
                    action: DecisionAction::FailClosed,
                    severity: DriftSeverity::S0,
                    kind: DecisionKind::CalibratedRisk {
                        model_version,
                        calibration_metric: "brier_score",
                        max_brier: signal.max_brier_drift,
                    },
                    rule_version: POLICY_RULE_VERSION,
                    calibrated_confidence: None,
                    fallback_reason: reason,
                    expected_loss_fail_closed: loss_fc,
                    expected_loss_bounded_defense: loss_bd,
                }
            };

        if loss_table.validate().is_err() {
            return fail_closed_with(DecisionFallbackReason::NonFiniteSignal, None, None);
        }
        let Some(hostile_prob) = signal.hostile_probability else {
            return fail_closed_with(DecisionFallbackReason::MissingSignal, None, None);
        };
        if !hostile_prob.is_finite() {
            return fail_closed_with(DecisionFallbackReason::NonFiniteSignal, None, None);
        }
        if !(0.0_f64..=1.0_f64).contains(&hostile_prob) {
            return fail_closed_with(DecisionFallbackReason::OutOfRangeProbability, None, None);
        }
        if signal.signal_age_ms > signal.max_signal_age_ms {
            return fail_closed_with(DecisionFallbackReason::StaleSignal, None, None);
        }
        let Some(drift) = signal.observed_brier_drift else {
            return fail_closed_with(DecisionFallbackReason::MissingSignal, None, None);
        };
        if !drift.is_finite()
            || !signal.max_brier_drift.is_finite()
            || signal.max_brier_drift < 0.0_f64
        {
            return fail_closed_with(DecisionFallbackReason::NonFiniteSignal, None, None);
        }
        if drift < 0.0_f64 {
            return fail_closed_with(DecisionFallbackReason::OutOfRangeProbability, None, None);
        }
        if drift > signal.max_brier_drift {
            return fail_closed_with(DecisionFallbackReason::DriftThresholdExceeded, None, None);
        }

        let loss_fc = loss_table.expected_loss_fail_closed(hostile_prob);
        let loss_bd = loss_table.expected_loss_bounded_defense(hostile_prob);
        if !loss_fc.is_finite() || !loss_bd.is_finite() {
            return fail_closed_with(DecisionFallbackReason::NonFiniteSignal, None, None);
        }

        if (loss_bd - loss_fc).abs() <= f64::EPSILON {
            fail_closed_with(
                DecisionFallbackReason::TieBrokenFailClosed,
                Some(loss_fc),
                Some(loss_bd),
            )
        } else if loss_bd < loss_fc {
            AuditedDecision {
                action: DecisionAction::BoundedDefense,
                severity: DriftSeverity::S1,
                kind: DecisionKind::CalibratedRisk {
                    model_version,
                    calibration_metric: "brier_score",
                    max_brier: signal.max_brier_drift,
                },
                rule_version: POLICY_RULE_VERSION,
                calibrated_confidence: Some(1.0_f64 - hostile_prob),
                fallback_reason: DecisionFallbackReason::None,
                expected_loss_fail_closed: Some(loss_fc),
                expected_loss_bounded_defense: Some(loss_bd),
            }
        } else {
            fail_closed_with(
                DecisionFallbackReason::LowConfidenceFailClosed,
                Some(loss_fc),
                Some(loss_bd),
            )
        }
    }
}

pub const POLICY_RULE_VERSION: &str = "fr_policy_rules_v1";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecisionKind {
    FixedRule {
        rule_version: &'static str,
    },
    CalibratedRisk {
        model_version: &'static str,
        calibration_metric: &'static str,
        max_brier: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionFallbackReason {
    None,
    StrictModeOverride,
    NonAllowlistedDeviation,
    MissingSignal,
    NonFiniteSignal,
    OutOfRangeProbability,
    StaleSignal,
    DriftThresholdExceeded,
    LowConfidenceFailClosed,
    TieBrokenFailClosed,
}

impl DecisionFallbackReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::StrictModeOverride => "strict_mode_override",
            Self::NonAllowlistedDeviation => "non_allowlisted_deviation",
            Self::MissingSignal => "missing_signal",
            Self::NonFiniteSignal => "non_finite_signal",
            Self::OutOfRangeProbability => "out_of_range_probability",
            Self::StaleSignal => "stale_signal",
            Self::DriftThresholdExceeded => "drift_threshold_exceeded",
            Self::LowConfidenceFailClosed => "low_confidence_fail_closed",
            Self::TieBrokenFailClosed => "tie_broken_fail_closed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AsymmetricLossTable {
    pub loss_fail_closed_when_benign: f64,
    pub loss_fail_closed_when_hostile: f64,
    pub loss_bounded_defense_when_benign: f64,
    pub loss_bounded_defense_when_hostile: f64,
}

impl AsymmetricLossTable {
    #[must_use]
    pub const fn conservative_default() -> Self {
        Self {
            loss_fail_closed_when_benign: 4.0,
            loss_fail_closed_when_hostile: 1.0,
            loss_bounded_defense_when_benign: 1.0,
            loss_bounded_defense_when_hostile: 10.0,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let values = [
            self.loss_fail_closed_when_benign,
            self.loss_fail_closed_when_hostile,
            self.loss_bounded_defense_when_benign,
            self.loss_bounded_defense_when_hostile,
        ];
        if values.iter().any(|v| !v.is_finite() || *v < 0.0_f64) {
            return Err("loss table values must be finite and non-negative");
        }
        if self.loss_bounded_defense_when_hostile <= self.loss_fail_closed_when_hostile {
            return Err(
                "hostile loss must be strictly higher for bounded defense than fail-closed",
            );
        }
        Ok(())
    }

    #[must_use]
    pub fn expected_loss_fail_closed(&self, hostile_prob: f64) -> f64 {
        (hostile_prob * self.loss_fail_closed_when_hostile)
            + ((1.0_f64 - hostile_prob) * self.loss_fail_closed_when_benign)
    }

    #[must_use]
    pub fn expected_loss_bounded_defense(&self, hostile_prob: f64) -> f64 {
        (hostile_prob * self.loss_bounded_defense_when_hostile)
            + ((1.0_f64 - hostile_prob) * self.loss_bounded_defense_when_benign)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RiskSignal {
    pub hostile_probability: Option<f64>,
    pub signal_age_ms: u64,
    pub max_signal_age_ms: u64,
    pub observed_brier_drift: Option<f64>,
    pub max_brier_drift: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuditedDecision {
    pub action: DecisionAction,
    pub severity: DriftSeverity,
    pub kind: DecisionKind,
    pub rule_version: &'static str,
    pub calibrated_confidence: Option<f64>,
    pub fallback_reason: DecisionFallbackReason,
    pub expected_loss_fail_closed: Option<f64>,
    pub expected_loss_bounded_defense: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoldoutSample {
    pub predicted_prob: f64,
    pub observed_hostile: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoldoutCalibrationReport {
    pub sample_count: usize,
    pub brier_score: f64,
    pub expected_calibration_error: f64,
    pub observed_loss_fixed_fail_closed: f64,
    pub observed_loss_calibrated: f64,
    pub drift_alarm: bool,
}

pub fn evaluate_calibration_holdout(
    samples: &[HoldoutSample],
    loss_table: &AsymmetricLossTable,
    max_brier_drift: f64,
) -> Result<HoldoutCalibrationReport, &'static str> {
    loss_table.validate()?;
    if samples.is_empty() {
        return Err("holdout population must be non-empty");
    }
    if !max_brier_drift.is_finite() || max_brier_drift < 0.0_f64 {
        return Err("max_brier_drift must be finite and non-negative");
    }

    let mut brier_sum = 0.0_f64;
    let mut fixed_loss_sum = 0.0_f64;
    let mut calibrated_loss_sum = 0.0_f64;
    let mut bin_counts = [0_usize; 10];
    let mut bin_prob_sum = [0.0_f64; 10];
    let mut bin_obs_sum = [0.0_f64; 10];

    for sample in samples {
        if !sample.predicted_prob.is_finite()
            || !(0.0_f64..=1.0_f64).contains(&sample.predicted_prob)
        {
            return Err("holdout predicted_prob must be finite and within [0.0, 1.0]");
        }
        let y = if sample.observed_hostile {
            1.0_f64
        } else {
            0.0_f64
        };
        let diff = sample.predicted_prob - y;
        brier_sum += diff * diff;

        let bin = ((sample.predicted_prob * 10.0_f64).floor() as usize).min(9);
        bin_counts[bin] += 1;
        bin_prob_sum[bin] += sample.predicted_prob;
        bin_obs_sum[bin] += y;

        fixed_loss_sum += if sample.observed_hostile {
            loss_table.loss_fail_closed_when_hostile
        } else {
            loss_table.loss_fail_closed_when_benign
        };
        let loss_bd = loss_table.expected_loss_bounded_defense(sample.predicted_prob);
        let loss_fc = loss_table.expected_loss_fail_closed(sample.predicted_prob);
        let choose_bd = (loss_bd - loss_fc).abs() > f64::EPSILON && loss_bd < loss_fc;
        calibrated_loss_sum += match (choose_bd, sample.observed_hostile) {
            (true, true) => loss_table.loss_bounded_defense_when_hostile,
            (true, false) => loss_table.loss_bounded_defense_when_benign,
            (false, true) => loss_table.loss_fail_closed_when_hostile,
            (false, false) => loss_table.loss_fail_closed_when_benign,
        };
    }

    let n = samples.len() as f64;
    let brier_score = brier_sum / n;
    let mut ece = 0.0_f64;
    for bin in 0..10 {
        if bin_counts[bin] > 0 {
            let count = bin_counts[bin] as f64;
            let avg_prob = bin_prob_sum[bin] / count;
            let avg_obs = bin_obs_sum[bin] / count;
            ece += (count / n) * (avg_prob - avg_obs).abs();
        }
    }

    Ok(HoldoutCalibrationReport {
        sample_count: samples.len(),
        brier_score,
        expected_calibration_error: ece,
        observed_loss_fixed_fail_closed: fixed_loss_sum / n,
        observed_loss_calibrated: calibrated_loss_sum / n,
        drift_alarm: brier_score > max_brier_drift,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecisionSiteDescriptor {
    pub site_id: &'static str,
    pub subsystem: &'static str,
    pub symbol: &'static str,
    pub kind: DecisionKind,
    pub fallback_action: DecisionAction,
    pub invariant_boundary: &'static str,
    pub test_selector: &'static str,
}

/// Complete inventory of consequential decision sites across FrankenRedis.
///
/// Every active production decision site is an explicit deterministic fixed rule
/// (`DecisionKind::FixedRule`) with `calibrated_confidence = None` — no fabricated
/// probabilities and no autonomous model bypass of strict compatibility, ACLs,
/// ordering, or repair proofs.
pub const CONSEQUENTIAL_DECISION_SITES: [DecisionSiteDescriptor; 16] = [
    DecisionSiteDescriptor {
        site_id: "fr-config.policy.decide",
        subsystem: "fr-config",
        symbol: "RuntimePolicy::decide",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "strict mode always FailClosed; hardened only allows listed categories",
        test_selector: "fixed_rule_audit_inventory_and_calibrated_fallback_invariants",
    },
    DecisionSiteDescriptor {
        site_id: "fr-config.compat.gate",
        subsystem: "fr-config",
        symbol: "CompatibilityGate::hardened",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "strict preserves Redis INT_MAX/proto-max-bulk-len; hardened clamps 1024/8MiB",
        test_selector: "strict_gate_is_redis_compatible_hardened_gate_caps",
    },
    DecisionSiteDescriptor {
        site_id: "fr-config.tls.allowlist",
        subsystem: "fr-config",
        symbol: "evaluate_tls_hardened_deviation",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "external TLS per xzdbc; nonzero tls-port fails closed",
        test_selector: "fr_p2c_009_u013_hardened_gate_rejects_non_allowlisted_deviation",
    },
    DecisionSiteDescriptor {
        site_id: "fr-eventloop.tick.budget",
        subsystem: "fr-eventloop",
        symbol: "TickBudget",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "deterministic per-tick read/write/timer bounds; no phase reordering",
        test_selector: "fr_p2c_001_unit_contract_smoke",
    },
    DecisionSiteDescriptor {
        site_id: "fr-eventloop.expire.budget",
        subsystem: "fr-eventloop",
        symbol: "plan_active_expire_cycle",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "deterministic active-expire sample cap and modulo DB cursor rotation",
        test_selector: "fr_p2c_008_u002_active_expire_cycle_budget_is_deterministic",
    },
    DecisionSiteDescriptor {
        site_id: "fr-runtime.admission.auth_acl",
        subsystem: "fr-runtime",
        symbol: "Runtime::execute_frame_admission",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "NOAUTH and ACL NOPERM precede command mutation; no probabilistic bypass",
        test_selector: "fr_p2c_004_u005_noauth_gate_runs_before_dispatch",
    },
    DecisionSiteDescriptor {
        site_id: "fr-runtime.auth.backoff",
        subsystem: "fr-runtime",
        symbol: "AuthBackoffState",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "bounded hardened exponential backoff; strict replies unchanged",
        test_selector: "hardened_auth_backoff_throttles_bounds_memory_and_tls_port_fails_closed",
    },
    DecisionSiteDescriptor {
        site_id: "fr-runtime.memory.eviction",
        subsystem: "fr-runtime",
        symbol: "Runtime::enforce_maxmemory_before_dispatch",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "deterministic maxmemory-policy selection and OOM rejection before writes",
        test_selector: "maxmemory_pass_propagates_expiry_and_eviction_in_logical_db_order",
    },
    DecisionSiteDescriptor {
        site_id: "fr-server.connection.admission",
        subsystem: "fr-server",
        symbol: "accept_over_maxclients",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "excess connections receive -ERR max number of clients reached before close",
        test_selector: "accept_over_maxclients_replies_error_before_close",
    },
    DecisionSiteDescriptor {
        site_id: "fr-server.dispatch.frame_budget",
        subsystem: "fr-server",
        symbol: "process_buffered_frames",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "bounded per-client frame slice under contention (128 frames) vs single-client (4096)",
        test_selector: "process_buffered_frames_defers_after_per_client_frame_budget",
    },
    DecisionSiteDescriptor {
        site_id: "fr-server.parser.rejection",
        subsystem: "fr-server",
        symbol: "handle_parse_error",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "terminal parse error replies -ERR, closes socket, logs once with null confidence",
        test_selector: "tcp_parser_rejections_reach_ledger",
    },
    DecisionSiteDescriptor {
        site_id: "fr-server.pause.admission",
        subsystem: "fr-server",
        symbol: "ClientPauseAdmission",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "arity/unknown/ACL errors reject before queueing under CLIENT PAUSE",
        test_selector: "tcp_pause_write_rejects_bad_arity_and_denied_commands_before_queueing",
    },
    DecisionSiteDescriptor {
        site_id: "fr-repl.psync.fallback",
        subsystem: "fr-repl",
        symbol: "decide_psync",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "replid or backlog mismatch deterministically falls back to FULLRESYNC",
        test_selector: "fr_p2c_006_u002_psync_rejects_replid_mismatch",
    },
    DecisionSiteDescriptor {
        site_id: "fr-sentinel.failover.selection",
        subsystem: "fr-sentinel",
        symbol: "select_slave",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "deterministic replica priority/offset/runid ranking and peer quorum gating",
        test_selector: "select_slave_prefers_lower_priority",
    },
    DecisionSiteDescriptor {
        site_id: "fr-persist.aof.recovery",
        subsystem: "fr-persist",
        symbol: "recover_aof_records",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "complete corruption fails closed without mutating stored dataset",
        test_selector: "aof_eof_recovery_rejects_complete_corruption",
    },
    DecisionSiteDescriptor {
        site_id: "fr-fec.generation.binding",
        subsystem: "fr-fec",
        symbol: "verify_sidecar_generation_binding",
        kind: DecisionKind::FixedRule {
            rule_version: POLICY_RULE_VERSION,
        },
        fallback_action: DecisionAction::FailClosed,
        invariant_boundary: "cryptographic SHA-256 source_hash and RFC 6330 decode proof required; stale sidecars rejected",
        test_selector: "gate_rejects_stale_sidecars_without_replacing_newer_primary_or_backup",
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedConfigFile {
    pub directives: Vec<ParsedConfigDirective>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedConfigDirective {
    pub line_number: usize,
    pub name: Vec<u8>,
    pub args: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFileParseError {
    pub line_number: usize,
    pub reason: ConfigFileParseErrorReason,
    pub line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFileParseErrorReason {
    InvalidQuotedToken,
}

const INVALID_QUOTED_TOKEN_REASON: ConfigFileParseErrorReason =
    ConfigFileParseErrorReason::InvalidQuotedToken;

impl ConfigFileParseError {
    #[must_use]
    pub fn reason_code(&self) -> &'static str {
        match self.reason {
            INVALID_QUOTED_TOKEN_REASON => "configfile.invalid_quoted_token",
        }
    }
}

impl fmt::Display for ConfigFileParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            INVALID_QUOTED_TOKEN_REASON => write!(
                f,
                "{} at line {}: unbalanced quotes or quote followed by non-whitespace",
                self.reason_code(),
                self.line_number
            ),
        }
    }
}

impl std::error::Error for ConfigFileParseError {}

pub fn parse_redis_config(input: &str) -> Result<ParsedConfigFile, ConfigFileParseError> {
    parse_redis_config_bytes(input.as_bytes())
}

pub fn parse_redis_config_bytes(input: &[u8]) -> Result<ParsedConfigFile, ConfigFileParseError> {
    let input = input
        .iter()
        .position(|byte| *byte == 0)
        .map_or(input, |nul_pos| &input[..nul_pos]);
    let mut directives = Vec::new();

    for (line_idx, raw_line) in input.split(|byte| *byte == b'\n').enumerate() {
        let line_number = line_idx + 1;
        let line = trim_redis_config_line(raw_line);
        if line.is_empty() || line.first() == Some(&b'#') {
            continue;
        }

        let mut tokens =
            split_config_line_args_bytes(line).map_err(|reason| ConfigFileParseError {
                line_number,
                reason,
                line: String::from_utf8_lossy(line).into_owned(),
            })?;

        if tokens.is_empty() {
            continue;
        }

        let mut name = tokens.remove(0);
        // Empty quoted strings like "" produce empty tokens; skip them as directive names
        if name.is_empty() {
            continue;
        }
        name.make_ascii_lowercase();
        directives.push(ParsedConfigDirective {
            line_number,
            name,
            args: tokens,
        });
    }

    Ok(ParsedConfigFile { directives })
}

/// Attributable production arm for the config-file parser benchmark.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_parse_redis_config_bytes_candidate(
    input: &[u8],
) -> Result<ParsedConfigFile, ConfigFileParseError> {
    std::hint::black_box(1_u8);
    bench_parse_redis_config_bytes_candidate_impl(input)
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
fn bench_parse_redis_config_bytes_candidate_impl(
    input: &[u8],
) -> Result<ParsedConfigFile, ConfigFileParseError> {
    let mut nul_pos = input.len();
    let mut line_breaks = 0_usize;
    for (pos, &byte) in input.iter().enumerate() {
        if byte == 0 {
            nul_pos = pos;
            break;
        }
        line_breaks += usize::from(byte == b'\n');
    }
    let input = &input[..nul_pos];
    let line_count =
        line_breaks + usize::from(!input.is_empty() && input.last().copied() != Some(b'\n'));
    let mut directives = Vec::with_capacity(line_count);

    for (line_idx, raw_line) in input.split(|byte| *byte == b'\n').enumerate() {
        let line_number = line_idx + 1;
        let line = trim_redis_config_line(raw_line);
        if line.is_empty() || line.first() == Some(&b'#') {
            continue;
        }

        let mut tokens =
            split_config_line_args_bytes(line).map_err(|reason| ConfigFileParseError {
                line_number,
                reason,
                line: String::from_utf8_lossy(line).into_owned(),
            })?;

        if tokens.is_empty() {
            continue;
        }

        let mut name = tokens.remove(0);
        if name.is_empty() {
            continue;
        }
        name.make_ascii_lowercase();
        directives.push(ParsedConfigDirective {
            line_number,
            name,
            args: tokens,
        });
    }

    Ok(ParsedConfigFile { directives })
}

/// Frozen pre-`frankenredis-e5r3k` comparator for the same-binary performance proof.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_parse_redis_config_bytes_reference(
    input: &[u8],
) -> Result<ParsedConfigFile, ConfigFileParseError> {
    std::hint::black_box(0_u8);
    bench_parse_redis_config_bytes_reference_impl(input)
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
fn bench_parse_redis_config_bytes_reference_impl(
    input: &[u8],
) -> Result<ParsedConfigFile, ConfigFileParseError> {
    let input = input
        .iter()
        .position(|byte| *byte == 0)
        .map_or(input, |nul_pos| &input[..nul_pos]);
    let mut directives = Vec::new();

    for (line_idx, raw_line) in input.split(|byte| *byte == b'\n').enumerate() {
        let line_number = line_idx + 1;
        let line = trim_redis_config_line(raw_line);
        if line.is_empty() || line.first() == Some(&b'#') {
            continue;
        }

        let mut tokens =
            split_config_line_args_bytes(line).map_err(|reason| ConfigFileParseError {
                line_number,
                reason,
                line: String::from_utf8_lossy(line).into_owned(),
            })?;

        if tokens.is_empty() {
            continue;
        }

        let mut name = tokens.remove(0);
        if name.is_empty() {
            continue;
        }
        name.make_ascii_lowercase();
        directives.push(ParsedConfigDirective {
            line_number,
            name,
            args: tokens,
        });
    }

    Ok(ParsedConfigFile { directives })
}

pub fn split_config_line_args(line: &str) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    split_config_line_args_bytes(line.as_bytes())
}

#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn split_config_line_args_bytes(
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    split_config_line_args_bytes_impl::<true, true>(bytes)
}

/// Redis sdssplitargs for client-supplied metadata. A line may contain many
/// short quoted tokens, so reserving the entire remaining input per token
/// (as for configuration directives) would use quadratic space.
pub fn split_redis_args(bytes: &[u8]) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    split_config_line_args_bytes_impl::<false, true>(bytes)
}

#[inline(always)]
fn split_config_line_args_bytes_impl<
    const PRESIZE_QUOTED: bool,
    const BULK_COPY_CLEAN_RUNS: bool,
>(
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    let mut pos = 0;
    let mut args = Vec::new();

    loop {
        while byte_at(bytes, pos) != 0 && is_c_isspace(byte_at(bytes, pos)) {
            pos += 1;
        }

        if byte_at(bytes, pos) == 0 {
            return Ok(args);
        }

        let plain_start = pos;
        while !matches!(
            byte_at(bytes, pos),
            b' ' | b'\n' | b'\r' | b'\t' | 0 | b'"' | b'\''
        ) {
            pos += 1;
        }

        if !matches!(byte_at(bytes, pos), b'"' | b'\'') {
            args.push(bytes[plain_start..pos].to_vec());
            continue;
        }
        pos = plain_start;

        // A quoted token can decode to no more bytes than remain in its source line. Reserving
        // that upper bound removes the repeated 8 -> 16 -> ... growth for long passwords,
        // cipher lists, paths, and rename-command aliases. The reference arm retains the exact
        // prior unreserved allocation while sharing every parsing branch below.
        let mut current = if PRESIZE_QUOTED {
            Vec::with_capacity(bytes.len().saturating_sub(plain_start))
        } else {
            Vec::new()
        };
        let mut in_double_quote = false;
        let mut in_single_quote = false;
        let mut done = false;

        while !done {
            let byte = byte_at(bytes, pos);
            if in_double_quote {
                if byte == b'\\'
                    && byte_at(bytes, pos + 1) == b'x'
                    && is_ascii_hex(byte_at(bytes, pos + 2))
                    && is_ascii_hex(byte_at(bytes, pos + 3))
                {
                    let decoded = (hex_value(byte_at(bytes, pos + 2)) << 4)
                        + hex_value(byte_at(bytes, pos + 3));
                    current.push(decoded);
                    pos += 3;
                } else if byte == b'\\' && byte_at(bytes, pos + 1) != 0 {
                    pos += 1;
                    current.push(match byte_at(bytes, pos) {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 0x08,
                        b'a' => 0x07,
                        other => other,
                    });
                } else if byte == b'"' {
                    if byte_at(bytes, pos + 1) != 0 && !is_c_isspace(byte_at(bytes, pos + 1)) {
                        return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                    }
                    done = true;
                } else if byte == 0 {
                    return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                } else if BULK_COPY_CLEAN_RUNS {
                    let run_start = pos;
                    pos += 1;
                    while !matches!(byte_at(bytes, pos), b'\\' | b'"' | 0) {
                        pos += 1;
                    }
                    current.extend_from_slice(&bytes[run_start..pos]);
                    continue;
                } else {
                    current.push(byte);
                }
            } else if in_single_quote {
                if byte == b'\\' && byte_at(bytes, pos + 1) == b'\'' {
                    pos += 1;
                    current.push(b'\'');
                } else if byte == b'\'' {
                    if byte_at(bytes, pos + 1) != 0 && !is_c_isspace(byte_at(bytes, pos + 1)) {
                        return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                    }
                    done = true;
                } else if byte == 0 {
                    return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                } else if BULK_COPY_CLEAN_RUNS {
                    let run_start = pos;
                    pos += 1;
                    while !matches!(byte_at(bytes, pos), b'\\' | b'\'' | 0) {
                        pos += 1;
                    }
                    current.extend_from_slice(&bytes[run_start..pos]);
                    continue;
                } else {
                    current.push(byte);
                }
            } else {
                match byte {
                    b' ' | b'\n' | b'\r' | b'\t' | 0 => done = true,
                    b'"' => in_double_quote = true,
                    b'\'' => in_single_quote = true,
                    _ if BULK_COPY_CLEAN_RUNS => {
                        let run_start = pos;
                        pos += 1;
                        while !matches!(
                            byte_at(bytes, pos),
                            b' ' | b'\n' | b'\r' | b'\t' | 0 | b'"' | b'\''
                        ) {
                            pos += 1;
                        }
                        current.extend_from_slice(&bytes[run_start..pos]);
                        continue;
                    }
                    other => current.push(other),
                }
            }

            if byte != 0 {
                pos += 1;
            }
        }

        args.push(current);
    }
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_split_config_line_args_unreserved_reference(
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    split_config_line_args_bytes_impl::<false, false>(bytes)
}

/// Frozen pre-run-copy implementation for the quoted-token A/B harness. It retains the shipped
/// quoted-token capacity reservation and differs from production only in copying ordinary bytes
/// one at a time.
#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_split_config_line_args_bytewise_quoted_reference(
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    split_config_line_args_bytes_impl::<true, false>(bytes)
}

#[cfg(feature = "bench-reference")]
#[inline(never)]
pub fn bench_split_config_line_args_reference(
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>, ConfigFileParseErrorReason> {
    let mut pos = 0;
    let mut args = Vec::new();

    loop {
        while byte_at(bytes, pos) != 0 && is_c_isspace(byte_at(bytes, pos)) {
            pos += 1;
        }

        if byte_at(bytes, pos) == 0 {
            return Ok(args);
        }

        let mut current = Vec::new();
        let mut in_double_quote = false;
        let mut in_single_quote = false;
        let mut done = false;

        while !done {
            let byte = byte_at(bytes, pos);
            if in_double_quote {
                if byte == b'\\'
                    && byte_at(bytes, pos + 1) == b'x'
                    && is_ascii_hex(byte_at(bytes, pos + 2))
                    && is_ascii_hex(byte_at(bytes, pos + 3))
                {
                    let decoded = (hex_value(byte_at(bytes, pos + 2)) << 4)
                        + hex_value(byte_at(bytes, pos + 3));
                    current.push(decoded);
                    pos += 3;
                } else if byte == b'\\' && byte_at(bytes, pos + 1) != 0 {
                    pos += 1;
                    current.push(match byte_at(bytes, pos) {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'b' => 0x08,
                        b'a' => 0x07,
                        other => other,
                    });
                } else if byte == b'"' {
                    if byte_at(bytes, pos + 1) != 0 && !is_c_isspace(byte_at(bytes, pos + 1)) {
                        return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                    }
                    done = true;
                } else if byte == 0 {
                    return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                } else {
                    current.push(byte);
                }
            } else if in_single_quote {
                if byte == b'\\' && byte_at(bytes, pos + 1) == b'\'' {
                    pos += 1;
                    current.push(b'\'');
                } else if byte == b'\'' {
                    if byte_at(bytes, pos + 1) != 0 && !is_c_isspace(byte_at(bytes, pos + 1)) {
                        return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                    }
                    done = true;
                } else if byte == 0 {
                    return Err(ConfigFileParseErrorReason::InvalidQuotedToken);
                } else {
                    current.push(byte);
                }
            } else {
                match byte {
                    b' ' | b'\n' | b'\r' | b'\t' | 0 => done = true,
                    b'"' => in_double_quote = true,
                    b'\'' => in_single_quote = true,
                    other => current.push(other),
                }
            }

            if byte != 0 {
                pos += 1;
            }
        }

        args.push(current);
    }
}

fn trim_redis_config_line(line: &[u8]) -> &[u8] {
    let start = line
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(start, |idx| idx + 1);
    &line[start..end]
}

fn byte_at(bytes: &[u8], pos: usize) -> u8 {
    bytes.get(pos).copied().unwrap_or(0)
}

fn is_c_isspace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\n' | b'\r' | b'\t' | 0x0b | 0x0c)
}

fn is_ascii_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => 0,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TlsProtocol {
    TlsV1,
    TlsV1_1,
    TlsV1_2,
    TlsV1_3,
}

impl TlsProtocol {
    #[must_use]
    pub fn as_token(self) -> &'static str {
        match self {
            Self::TlsV1 => "TLSv1",
            Self::TlsV1_1 => "TLSv1.1",
            Self::TlsV1_2 => "TLSv1.2",
            Self::TlsV1_3 => "TLSv1.3",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        if token.eq_ignore_ascii_case("tlsv1") {
            return Some(Self::TlsV1);
        }
        if token.eq_ignore_ascii_case("tlsv1.1") {
            return Some(Self::TlsV1_1);
        }
        if token.eq_ignore_ascii_case("tlsv1.2") {
            return Some(Self::TlsV1_2);
        }
        if token.eq_ignore_ascii_case("tlsv1.3") {
            return Some(Self::TlsV1_3);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsAuthClients {
    Off,
    Optional,
    Required,
}

impl TlsAuthClients {
    #[must_use]
    pub fn as_token(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Optional => "optional",
            Self::Required => "yes",
        }
    }

    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        if token.eq_ignore_ascii_case("off") || token.eq_ignore_ascii_case("no") {
            return Some(Self::Off);
        }
        if token.eq_ignore_ascii_case("optional") {
            return Some(Self::Optional);
        }
        if token.eq_ignore_ascii_case("yes")
            || token.eq_ignore_ascii_case("on")
            || token.eq_ignore_ascii_case("required")
        {
            return Some(Self::Required);
        }
        None
    }
}

#[must_use]
pub fn parse_tls_bool(token: &str) -> Option<bool> {
    if token.eq_ignore_ascii_case("yes") || token.eq_ignore_ascii_case("on") {
        return Some(true);
    }
    if token.eq_ignore_ascii_case("no") || token.eq_ignore_ascii_case("off") {
        return Some(false);
    }
    None
}

#[must_use]
pub fn tls_bool_token(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsConfig {
    pub tls_port: Option<u16>,
    pub cert_file: Option<String>,
    pub key_file: Option<String>,
    pub ca_file: Option<String>,
    pub protocols: Vec<TlsProtocol>,
    pub ciphers: Option<String>,
    pub auth_clients: TlsAuthClients,
    pub session_caching: bool,
    pub session_cache_size: usize,
    pub session_cache_timeout_sec: usize,
    pub cluster_announce_tls_port: Option<u16>,
    pub max_new_tls_connections_per_cycle: usize,
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            tls_port: None,
            cert_file: None,
            key_file: None,
            ca_file: None,
            protocols: default_tls_protocols(),
            ciphers: None,
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 1_000,
        }
    }
}

impl TlsConfig {
    #[must_use]
    pub fn tls_enabled(&self) -> bool {
        self.tls_port.is_some_and(|port| port != 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsCfgError {
    ProtocolsParseContractViolation(String),
    ContextBuildContractViolation(String),
    AtomicReconfigureViolation(String),
    ListenerBootstrapContractViolation(String),
    HandshakeVerifyPolicyViolation(String),
    TlsIoStateTransitionViolation(String),
    TlsIoBudgetErrnoContractViolation(String),
    PeerIdentityContractViolation(String),
    DirectiveRegistryContractViolation(String),
    BindAtomicityViolation(String),
    RuntimeApplyContractViolation(String),
    ConnectionTypeConfigureViolation(String),
    OperationalKnobContractViolation(String),
    RewritePersistenceViolation(String),
    SafetyGateContractViolation(String),
    HardenedDeviationRejected(String),
    HardenedPolicyViolation(String),
}

impl TlsCfgError {
    #[must_use]
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::ProtocolsParseContractViolation(_) => "tlscfg.protocols_parse_contract_violation",
            Self::ContextBuildContractViolation(_) => "tlscfg.context_build_contract_violation",
            Self::AtomicReconfigureViolation(_) => "tlscfg.atomic_reconfigure_violation",
            Self::ListenerBootstrapContractViolation(_) => {
                "tls.listener_bootstrap_contract_violation"
            }
            Self::HandshakeVerifyPolicyViolation(_) => "tls.handshake_verify_policy_violation",
            Self::TlsIoStateTransitionViolation(_) => "tls.io_state_transition_violation",
            Self::TlsIoBudgetErrnoContractViolation(_) => "tls.io_budget_errno_contract_violation",
            Self::PeerIdentityContractViolation(_) => "tls.peer_identity_contract_violation",
            Self::DirectiveRegistryContractViolation(_) => {
                "tlscfg.directive_registry_contract_violation"
            }
            Self::BindAtomicityViolation(_) => "tlscfg.bind_atomicity_violation",
            Self::RuntimeApplyContractViolation(_) => "tlscfg.runtime_apply_contract_violation",
            Self::ConnectionTypeConfigureViolation(_) => {
                "tlscfg.connection_type_configure_violation"
            }
            Self::OperationalKnobContractViolation(_) => {
                "tlscfg.operational_knob_contract_violation"
            }
            Self::RewritePersistenceViolation(_) => "tlscfg.rewrite_persistence_violation",
            Self::SafetyGateContractViolation(_) => "tlscfg.safety_gate_contract_violation",
            Self::HardenedDeviationRejected(_) => "tlscfg.hardened_nonallowlisted_rejected",
            Self::HardenedPolicyViolation(_) => "tlscfg.hardened_policy_violation",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::ProtocolsParseContractViolation(detail)
            | Self::ContextBuildContractViolation(detail)
            | Self::AtomicReconfigureViolation(detail)
            | Self::ListenerBootstrapContractViolation(detail)
            | Self::HandshakeVerifyPolicyViolation(detail)
            | Self::TlsIoStateTransitionViolation(detail)
            | Self::TlsIoBudgetErrnoContractViolation(detail)
            | Self::PeerIdentityContractViolation(detail)
            | Self::DirectiveRegistryContractViolation(detail)
            | Self::BindAtomicityViolation(detail)
            | Self::RuntimeApplyContractViolation(detail)
            | Self::ConnectionTypeConfigureViolation(detail)
            | Self::OperationalKnobContractViolation(detail)
            | Self::RewritePersistenceViolation(detail)
            | Self::SafetyGateContractViolation(detail)
            | Self::HardenedDeviationRejected(detail)
            | Self::HardenedPolicyViolation(detail) => detail,
        }
    }
}

impl fmt::Display for TlsCfgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.reason_code(), self.detail())
    }
}

impl std::error::Error for TlsCfgError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsDirective {
    TlsPort,
    TlsCertFile,
    TlsKeyFile,
    TlsCaFile,
    TlsProtocols,
    TlsCiphers,
    TlsAuthClients,
    TlsSessionCaching,
    TlsSessionCacheSize,
    TlsSessionCacheTimeout,
    ClusterAnnounceTlsPort,
    MaxNewTlsConnectionsPerCycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsDirectivePolicy {
    pub mutable_at_runtime: bool,
    pub sensitive: bool,
}

#[must_use]
pub fn tls_directive_policy(directive: TlsDirective) -> TlsDirectivePolicy {
    match directive {
        TlsDirective::TlsPort => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsCertFile => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsKeyFile => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: true,
        },
        TlsDirective::TlsCaFile => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsProtocols => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsCiphers => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsAuthClients => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsSessionCaching => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsSessionCacheSize => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::TlsSessionCacheTimeout => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::ClusterAnnounceTlsPort => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
        TlsDirective::MaxNewTlsConnectionsPerCycle => TlsDirectivePolicy {
            mutable_at_runtime: true,
            sensitive: false,
        },
    }
}

fn default_tls_protocols() -> Vec<TlsProtocol> {
    vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3]
}

pub fn validate_tls_directive_value(
    directive: TlsDirective,
    value: &str,
) -> Result<(), TlsCfgError> {
    match directive {
        TlsDirective::TlsPort | TlsDirective::ClusterAnnounceTlsPort => {
            value.parse::<u16>().map_err(|_| {
                TlsCfgError::DirectiveRegistryContractViolation(format!(
                    "invalid port value '{value}'"
                ))
            })?;
            Ok(())
        }
        TlsDirective::TlsCertFile
        | TlsDirective::TlsKeyFile
        | TlsDirective::TlsCaFile
        | TlsDirective::TlsCiphers => {
            if value.trim().is_empty() {
                return Err(TlsCfgError::DirectiveRegistryContractViolation(
                    "empty TLS string directive".to_string(),
                ));
            }
            Ok(())
        }
        TlsDirective::TlsProtocols => {
            parse_tls_protocols(value)?;
            Ok(())
        }
        TlsDirective::TlsAuthClients => {
            TlsAuthClients::parse(value).ok_or_else(|| {
                TlsCfgError::DirectiveRegistryContractViolation(format!(
                    "invalid tls-auth-clients value '{value}'"
                ))
            })?;
            Ok(())
        }
        TlsDirective::TlsSessionCaching => {
            parse_tls_bool(value).ok_or_else(|| {
                TlsCfgError::DirectiveRegistryContractViolation(format!(
                    "invalid tls-session-caching value '{value}'"
                ))
            })?;
            Ok(())
        }
        TlsDirective::TlsSessionCacheSize => {
            value.parse::<usize>().map_err(|_| {
                TlsCfgError::OperationalKnobContractViolation(format!(
                    "invalid tls-session-cache-size value '{value}'"
                ))
            })?;
            Ok(())
        }
        TlsDirective::TlsSessionCacheTimeout => {
            value.parse::<usize>().map_err(|_| {
                TlsCfgError::OperationalKnobContractViolation(format!(
                    "invalid tls-session-cache-timeout value '{value}'"
                ))
            })?;
            Ok(())
        }
        TlsDirective::MaxNewTlsConnectionsPerCycle => {
            let parsed = value.parse::<usize>().map_err(|_| {
                TlsCfgError::OperationalKnobContractViolation(format!(
                    "invalid max-new-tls-connections-per-cycle value '{value}'"
                ))
            })?;
            if parsed == 0 {
                return Err(TlsCfgError::OperationalKnobContractViolation(
                    "max-new-tls-connections-per-cycle must be > 0".to_string(),
                ));
            }
            Ok(())
        }
    }
}

#[cfg_attr(feature = "bench-reference", inline(never))]
pub fn parse_tls_protocols(raw: &str) -> Result<Vec<TlsProtocol>, TlsCfgError> {
    #[cfg(feature = "bench-reference")]
    std::hint::black_box(1_u8);
    if raw.is_empty() {
        return Ok(default_tls_protocols());
    }

    let mut out = Vec::new();
    let mut seen = 0_u8;
    let raw = raw.trim_matches(|ch: char| ch.is_ascii_whitespace());
    for token in raw.split(' ').filter(|token| !token.is_empty()) {
        let protocol = TlsProtocol::parse(token).ok_or_else(|| {
            TlsCfgError::ProtocolsParseContractViolation(format!("unsupported protocol '{token}'"))
        })?;
        let protocol_bit = match protocol {
            TlsProtocol::TlsV1 => 1 << 0,
            TlsProtocol::TlsV1_1 => 1 << 1,
            TlsProtocol::TlsV1_2 => 1 << 2,
            TlsProtocol::TlsV1_3 => 1 << 3,
        };
        if seen & protocol_bit == 0 {
            seen |= protocol_bit;
            out.push(protocol);
        }
    }

    if out.is_empty() {
        return Err(TlsCfgError::ProtocolsParseContractViolation(
            "empty tls-protocols list".to_string(),
        ));
    }

    Ok(out)
}

/// Frozen pre-`frankenredis-y2ahh` comparator for the same-binary performance proof.
#[cfg(feature = "bench-reference")]
#[doc(hidden)]
#[inline(never)]
pub fn bench_parse_tls_protocols_reference(raw: &str) -> Result<Vec<TlsProtocol>, TlsCfgError> {
    std::hint::black_box(0_u8);
    if raw.is_empty() {
        return Ok(default_tls_protocols());
    }

    let mut out = Vec::new();
    let raw = raw.trim_matches(|ch: char| ch.is_ascii_whitespace());
    for token in raw.split(' ').filter(|token| !token.is_empty()) {
        let protocol = TlsProtocol::parse(token).ok_or_else(|| {
            TlsCfgError::ProtocolsParseContractViolation(format!("unsupported protocol '{token}'"))
        })?;
        if !out.contains(&protocol) {
            out.push(protocol);
        }
    }

    if out.is_empty() {
        return Err(TlsCfgError::ProtocolsParseContractViolation(
            "empty tls-protocols list".to_string(),
        ));
    }

    Ok(out)
}

pub fn validate_tls_config(config: &TlsConfig) -> Result<(), TlsCfgError> {
    if config.protocols.is_empty() {
        return Err(TlsCfgError::ProtocolsParseContractViolation(
            "tls-protocols must not be empty".to_string(),
        ));
    }

    if config.max_new_tls_connections_per_cycle == 0 {
        return Err(TlsCfgError::OperationalKnobContractViolation(
            "max-new-tls-connections-per-cycle must be > 0".to_string(),
        ));
    }

    if config.cluster_announce_tls_port.is_some() && !config.tls_enabled() {
        return Err(TlsCfgError::OperationalKnobContractViolation(
            "cluster-announce-tls-port requires tls-port".to_string(),
        ));
    }

    if config.tls_enabled() {
        let context_material = [
            ("tls-cert-file", config.cert_file.as_deref()),
            ("tls-key-file", config.key_file.as_deref()),
            ("tls-ca-file", config.ca_file.as_deref()),
            ("tls-ciphers", config.ciphers.as_deref()),
        ];
        for (directive, value) in context_material {
            if value.is_none_or(|inner| inner.trim().is_empty()) {
                return Err(TlsCfgError::ContextBuildContractViolation(format!(
                    "missing required TLS context field '{directive}'"
                )));
            }
        }
        return Ok(());
    }

    if config.cert_file.is_some()
        || config.key_file.is_some()
        || config.ca_file.is_some()
        || config.ciphers.is_some()
    {
        return Err(TlsCfgError::SafetyGateContractViolation(
            "TLS material is configured while tls-port is disabled".to_string(),
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TlsRuntimeState {
    pub active_config: Option<TlsConfig>,
    pub tls_listener_enabled: bool,
    pub tcp_listener_enabled: bool,
    pub connection_type_configured: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsListenerTransition {
    Enable,
    Disable,
    Keep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsApplyPlan {
    pub candidate_config: TlsConfig,
    pub listener_transition: TlsListenerTransition,
    pub requires_context_swap: bool,
    pub requires_connection_type_configure: bool,
}

pub fn plan_tls_runtime_apply(
    current: &TlsRuntimeState,
    candidate: TlsConfig,
) -> Result<TlsApplyPlan, TlsCfgError> {
    validate_tls_config(&candidate)?;
    let target_listener_enabled = candidate.tls_enabled();
    let listener_transition = match (current.tls_listener_enabled, target_listener_enabled) {
        (false, true) => TlsListenerTransition::Enable,
        (true, false) => TlsListenerTransition::Disable,
        (false, false) | (true, true) => TlsListenerTransition::Keep,
    };
    let requires_context_swap = current.active_config.as_ref() != Some(&candidate);
    let requires_connection_type_configure =
        target_listener_enabled && (requires_context_swap || !current.connection_type_configured);

    Ok(TlsApplyPlan {
        candidate_config: candidate,
        listener_transition,
        requires_context_swap,
        requires_connection_type_configure,
    })
}

pub fn validate_bind_transition_atomicity(
    before: &TlsRuntimeState,
    after: &TlsRuntimeState,
    apply_succeeded: bool,
) -> Result<(), TlsCfgError> {
    if apply_succeeded {
        return Ok(());
    }

    if before.tcp_listener_enabled != after.tcp_listener_enabled
        || before.tls_listener_enabled != after.tls_listener_enabled
    {
        return Err(TlsCfgError::BindAtomicityViolation(
            "failed bind mutated TCP/TLS listener state".to_string(),
        ));
    }

    Ok(())
}

pub fn rewrite_tls_directives(config: &TlsConfig) -> Result<Vec<(String, String)>, TlsCfgError> {
    validate_tls_config(config)?;
    let mut directives = Vec::with_capacity(12);
    directives.push((
        "tls-port".to_string(),
        config.tls_port.unwrap_or(0).to_string(),
    ));
    directives.push((
        "tls-protocols".to_string(),
        config
            .protocols
            .iter()
            .map(|protocol| protocol.as_token())
            .collect::<Vec<_>>()
            .join(" "),
    ));
    directives.push((
        "tls-auth-clients".to_string(),
        config.auth_clients.as_token().to_string(),
    ));
    directives.push((
        "max-new-tls-connections-per-cycle".to_string(),
        config.max_new_tls_connections_per_cycle.to_string(),
    ));
    directives.push((
        "tls-session-caching".to_string(),
        tls_bool_token(config.session_caching).to_string(),
    ));
    directives.push((
        "tls-session-cache-size".to_string(),
        config.session_cache_size.to_string(),
    ));
    directives.push((
        "tls-session-cache-timeout".to_string(),
        config.session_cache_timeout_sec.to_string(),
    ));

    if config.tls_enabled() {
        directives.push((
            "tls-cert-file".to_string(),
            config.cert_file.clone().ok_or_else(|| {
                TlsCfgError::RewritePersistenceViolation(
                    "tls-cert-file missing for enabled TLS".to_string(),
                )
            })?,
        ));
        directives.push((
            "tls-key-file".to_string(),
            config.key_file.clone().ok_or_else(|| {
                TlsCfgError::RewritePersistenceViolation(
                    "tls-key-file missing for enabled TLS".to_string(),
                )
            })?,
        ));
        directives.push((
            "tls-ca-file".to_string(),
            config.ca_file.clone().ok_or_else(|| {
                TlsCfgError::RewritePersistenceViolation(
                    "tls-ca-file missing for enabled TLS".to_string(),
                )
            })?,
        ));
        directives.push((
            "tls-ciphers".to_string(),
            config.ciphers.clone().ok_or_else(|| {
                TlsCfgError::RewritePersistenceViolation(
                    "tls-ciphers missing for enabled TLS".to_string(),
                )
            })?,
        ));
    }

    if let Some(cluster_tls_port) = config.cluster_announce_tls_port {
        directives.push((
            "cluster-announce-tls-port".to_string(),
            cluster_tls_port.to_string(),
        ));
    }

    Ok(directives)
}

pub fn evaluate_tls_hardened_deviation(
    policy: &RuntimePolicy,
    deviation: HardenedDeviationCategory,
) -> Result<DecisionAction, TlsCfgError> {
    let (action, _) = policy.decide(ThreatClass::ConfigDowngradeAbuse, Some(deviation));

    if policy.mode == Mode::Hardened {
        return match action {
            DecisionAction::BoundedDefense => Ok(action),
            DecisionAction::RejectNonAllowlisted => Err(TlsCfgError::HardenedDeviationRejected(
                format!("deviation '{deviation:?}' is not allowlisted"),
            )),
            DecisionAction::FailClosed => Err(TlsCfgError::HardenedPolicyViolation(
                "hardened policy unexpectedly returned fail_closed".to_string(),
            )),
        };
    }

    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::{
        CompatibilityGate, ConfigFileParseErrorReason, DecisionAction, DriftSeverity,
        HARDENED_ALLOWLIST_DEFAULT, HardenedDeviationCategory, Mode, RuntimePolicy, ThreatClass,
        TlsAuthClients, TlsCfgError, TlsConfig, TlsDirective, TlsListenerTransition, TlsProtocol,
        TlsRuntimeState, default_tls_protocols, evaluate_tls_hardened_deviation,
        parse_redis_config, parse_redis_config_bytes, parse_tls_bool, parse_tls_protocols,
        plan_tls_runtime_apply, rewrite_tls_directives, split_config_line_args,
        split_config_line_args_bytes, tls_bool_token, tls_directive_policy,
        validate_bind_transition_atomicity, validate_tls_config, validate_tls_directive_value,
    };

    #[test]
    #[cfg(unix)]
    fn sensitive_file_checks_distinguish_intended_groups_and_owners() {
        use super::AccessWarning::{
            GroupWrite, OtherRead, OtherWrite, UnexpectedGroupRead, UnexpectedOwner,
        };
        let warnings = |mode, uid, gid| {
            let mut observed = Vec::new();
            super::check_access(mode, uid, gid, 1001, 2001, |reason| observed.push(reason));
            observed
        };
        assert!(warnings(0o600, 1001, 5000).is_empty());
        assert!(warnings(0o640, 1001, 2001).is_empty());
        assert!(warnings(0o640, 0, 2001).is_empty());
        assert_eq!(warnings(0o600, 1002, 2001), [UnexpectedOwner]);
        assert_eq!(warnings(0o640, 1001, 2002), [UnexpectedGroupRead]);
        assert_eq!(warnings(0o660, 1001, 2001), [GroupWrite]);
        assert_eq!(warnings(0o604, 1001, 2001), [OtherRead]);
        assert_eq!(warnings(0o602, 1001, 2001), [OtherWrite]);
        assert_eq!(
            warnings(0o100666, 5000, 6000),
            [
                UnexpectedOwner,
                GroupWrite,
                OtherWrite,
                UnexpectedGroupRead,
                OtherRead
            ]
        );
    }

    #[test]
    #[cfg(unix)]
    fn warning_windows_are_independent_and_reopen_at_the_deadline() {
        use std::sync::atomic::AtomicU64;
        let first = AtomicU64::new(0);
        let second = AtomicU64::new(0);
        assert!(super::claim_warning(&first, 0));
        assert!(!super::claim_warning(&first, 0));
        assert!(super::claim_warning(&second, 0));
        assert!(!super::claim_warning(&first, 59));
        assert!(super::claim_warning(&first, 60));
        assert!(!super::claim_warning(&first, 61));
    }

    #[test]
    #[cfg(unix)]
    fn rc4_5_keyed_file_access_allows_distinct_inodes_and_checks_parent_dir() {
        use super::{
            AccessWarning, SensitiveFile, claim_keyed_warning, file_access_slot_key,
            is_world_writable_non_sticky_dir,
        };
        use std::sync::atomic::AtomicU64;

        let keys: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
        let next: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
        let k_rdb = file_access_slot_key(
            SensitiveFile::Persistence,
            1,
            1001,
            AccessWarning::OtherRead,
        );
        let k_aof = file_access_slot_key(
            SensitiveFile::Persistence,
            1,
            1002,
            AccessWarning::OtherRead,
        );
        let k_ledger =
            file_access_slot_key(SensitiveFile::Ledger, 1, 1003, AccessWarning::OtherWrite);
        assert_ne!(k_rdb, k_aof);
        // Two distinct insecure files in the same class BOTH emit immediately.
        assert!(claim_keyed_warning(&keys, &next, k_rdb, 0));
        assert!(claim_keyed_warning(&keys, &next, k_aof, 0));
        assert!(claim_keyed_warning(&keys, &next, k_ledger, 0));
        // Repeated opens of the SAME inode stay suppressed for 60s, then reopen.
        assert!(!claim_keyed_warning(&keys, &next, k_rdb, 59));
        assert!(claim_keyed_warning(&keys, &next, k_rdb, 60));
        // Parent dir hazard: world-writable without sticky bit warns; /tmp (01777) & 0700 stay quiet.
        assert!(is_world_writable_non_sticky_dir(0o40777));
        assert!(!is_world_writable_non_sticky_dir(0o41777));
        assert!(!is_world_writable_non_sticky_dir(0o40700));
    }

    #[test]
    fn default_policy_is_strict() {
        let policy = RuntimePolicy::default();
        assert_eq!(policy.mode, Mode::Strict);
        assert!(policy.emit_evidence_ledger);
        assert!(policy.hardened_allowlist.is_empty());
        assert!(!policy.is_deviation_allowed(HardenedDeviationCategory::ResourceClamp));
    }

    #[test]
    fn hardened_policy_uses_explicit_allowlist() {
        let policy = RuntimePolicy::hardened();
        assert_eq!(policy.mode, Mode::Hardened);
        assert_eq!(
            policy.hardened_allowlist,
            HARDENED_ALLOWLIST_DEFAULT.to_vec()
        );
        for category in HARDENED_ALLOWLIST_DEFAULT {
            assert!(policy.is_deviation_allowed(category));
        }
    }

    #[test]
    fn strict_mode_decision_is_fail_closed_s0() {
        let policy = RuntimePolicy::default();
        let (action, severity) = policy.decide(ThreatClass::ParserAbuse, None);
        assert_eq!(action, DecisionAction::FailClosed);
        assert_eq!(severity, DriftSeverity::S0);
    }

    #[test]
    fn hardened_mode_respects_allowlist_for_bounded_defense() {
        let policy = RuntimePolicy::hardened();
        let (action, severity) = policy.decide(
            ThreatClass::ResourceExhaustion,
            Some(HardenedDeviationCategory::ResourceClamp),
        );
        assert_eq!(action, DecisionAction::BoundedDefense);
        assert_eq!(severity, DriftSeverity::S1);
    }

    #[test]
    fn hardened_mode_rejects_non_allowlisted_deviation() {
        let mut policy = RuntimePolicy::hardened();
        policy.hardened_allowlist.clear();
        let (action, severity) = policy.decide(
            ThreatClass::ResourceExhaustion,
            Some(HardenedDeviationCategory::ResourceClamp),
        );
        assert_eq!(action, DecisionAction::RejectNonAllowlisted);
        assert_eq!(severity, DriftSeverity::S2);
    }

    #[test]
    fn fr_p2c_002_u013_hardened_gate_rejects_non_allowlisted_parser_drift() {
        let mut policy = RuntimePolicy::hardened();
        policy
            .hardened_allowlist
            .retain(|category| *category != HardenedDeviationCategory::BoundedParserDiagnostics);
        let (action, severity) = policy.decide(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
        );
        assert_eq!(action, DecisionAction::RejectNonAllowlisted);
        assert_eq!(severity, DriftSeverity::S2);
    }

    #[test]
    fn fr_p2c_002_u013_strict_mode_parser_drift_is_fail_closed() {
        let policy = RuntimePolicy::default();
        let (action, severity) = policy.decide(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
        );
        assert_eq!(action, DecisionAction::FailClosed);
        assert_eq!(severity, DriftSeverity::S0);
    }

    #[test]
    fn fr_p2c_009_u001_protocol_parse_rejects_unknown_token() {
        let protocols =
            parse_tls_protocols("TLSv1 TLSv1.1 TLSv1.2 TLSv1.3").expect("supported protocols");
        assert_eq!(
            protocols,
            vec![
                TlsProtocol::TlsV1,
                TlsProtocol::TlsV1_1,
                TlsProtocol::TlsV1_2,
                TlsProtocol::TlsV1_3,
            ]
        );

        let err = parse_tls_protocols("TLSv1.2,TLSv1.4").expect_err("must reject unknown");
        assert_eq!(
            err.reason_code(),
            "tlscfg.protocols_parse_contract_violation"
        );

        let err = parse_tls_protocols("TLSv1.2,TLSv1.3").expect_err("must reject comma separator");
        assert_eq!(
            err.reason_code(),
            "tlscfg.protocols_parse_contract_violation"
        );

        assert_eq!(parse_tls_protocols(""), Ok(default_tls_protocols()));

        let err = parse_tls_protocols("tls1.2").expect_err("must reject Redis-unsupported alias");
        assert_eq!(
            err.reason_code(),
            "tlscfg.protocols_parse_contract_violation"
        );
    }

    #[test]
    fn fr_p2c_009_u002_context_validation_requires_atomic_material() {
        let config = TlsConfig {
            tls_port: Some(6379),
            cert_file: Some("cert.pem".to_string()),
            key_file: None,
            ca_file: Some("ca.pem".to_string()),
            protocols: vec![TlsProtocol::TlsV1_2],
            ciphers: Some("HIGH:!aNULL".to_string()),
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 128,
        };
        let err = validate_tls_config(&config).expect_err("must fail");
        assert_eq!(err.reason_code(), "tlscfg.context_build_contract_violation");
    }

    #[test]
    fn fr_p2c_009_u003_tls_port_zero_is_disabled_sentinel() {
        let config = TlsConfig {
            tls_port: Some(0),
            cert_file: None,
            key_file: None,
            ca_file: None,
            protocols: vec![TlsProtocol::TlsV1_2],
            ciphers: None,
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 16,
        };

        assert!(!config.tls_enabled());
        validate_tls_config(&config).expect("tls-port 0 without material should stay disabled");
        let rewrite = rewrite_tls_directives(&config).expect("rewrite");
        assert_eq!(rewrite[0], ("tls-port".to_string(), "0".to_string()));
        assert!(!rewrite.iter().any(|(name, _)| matches!(
            name.as_str(),
            "tls-cert-file" | "tls-key-file" | "tls-ca-file" | "tls-ciphers"
        )));
    }

    #[test]
    fn fr_p2c_009_u004_cluster_tls_port_requires_nonzero_tls_port() {
        let config = TlsConfig {
            tls_port: Some(0),
            cert_file: None,
            key_file: None,
            ca_file: None,
            protocols: vec![TlsProtocol::TlsV1_2],
            ciphers: None,
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: Some(16380),
            max_new_tls_connections_per_cycle: 16,
        };

        let err =
            validate_tls_config(&config).expect_err("cluster announce should require enabled TLS");
        assert_eq!(
            err.reason_code(),
            "tlscfg.operational_knob_contract_violation"
        );
    }

    #[test]
    fn fr_p2c_009_u008_directive_registry_validation_contract() {
        let policy = tls_directive_policy(TlsDirective::TlsKeyFile);
        assert!(policy.mutable_at_runtime);
        assert!(policy.sensitive);

        validate_tls_directive_value(TlsDirective::TlsPort, "6380").expect("valid port");
        let err = validate_tls_directive_value(TlsDirective::TlsAuthClients, "invalid-mode")
            .expect_err("must fail");
        assert_eq!(
            err.reason_code(),
            "tlscfg.directive_registry_contract_violation"
        );
        assert_eq!(parse_tls_bool("yes"), Some(true));
        assert_eq!(parse_tls_bool("off"), Some(false));
        assert_eq!(tls_bool_token(true), "yes");
        assert_eq!(tls_bool_token(false), "no");
        validate_tls_directive_value(TlsDirective::TlsSessionCaching, "no")
            .expect("valid session caching toggle");
        validate_tls_directive_value(TlsDirective::TlsSessionCacheSize, "0")
            .expect("zero cache size means unlimited");
        validate_tls_directive_value(TlsDirective::TlsSessionCacheTimeout, "300")
            .expect("valid session timeout");
    }

    #[test]
    fn fr_p2c_009_u010_runtime_apply_plan_requires_configure_hook() {
        let current = TlsRuntimeState::default();
        let candidate = TlsConfig {
            tls_port: Some(6380),
            cert_file: Some("cert.pem".to_string()),
            key_file: Some("key.pem".to_string()),
            ca_file: Some("ca.pem".to_string()),
            protocols: vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ciphers: Some("HIGH:!aNULL".to_string()),
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 64,
        };
        let plan = plan_tls_runtime_apply(&current, candidate).expect("plan");
        assert_eq!(plan.listener_transition, TlsListenerTransition::Enable);
        assert!(plan.requires_context_swap);
        assert!(plan.requires_connection_type_configure);
    }

    #[test]
    fn fr_p2c_009_u011_runtime_apply_plan_disables_tls_port_zero_candidate() {
        let current = TlsRuntimeState {
            active_config: Some(TlsConfig {
                tls_port: Some(6380),
                cert_file: Some("cert.pem".to_string()),
                key_file: Some("key.pem".to_string()),
                ca_file: Some("ca.pem".to_string()),
                protocols: vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
                ciphers: Some("HIGH:!aNULL".to_string()),
                auth_clients: TlsAuthClients::Required,
                session_caching: true,
                session_cache_size: 20 * 1024,
                session_cache_timeout_sec: 300,
                cluster_announce_tls_port: None,
                max_new_tls_connections_per_cycle: 64,
            }),
            tls_listener_enabled: true,
            tcp_listener_enabled: true,
            connection_type_configured: true,
        };
        let candidate = TlsConfig {
            tls_port: Some(0),
            cert_file: None,
            key_file: None,
            ca_file: None,
            protocols: vec![TlsProtocol::TlsV1_2],
            ciphers: None,
            auth_clients: TlsAuthClients::Required,
            session_caching: false,
            session_cache_size: 0,
            session_cache_timeout_sec: 0,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 16,
        };

        let plan = plan_tls_runtime_apply(&current, candidate).expect("plan");
        assert_eq!(plan.listener_transition, TlsListenerTransition::Disable);
        assert!(plan.requires_context_swap);
        assert!(!plan.requires_connection_type_configure);
        assert!(!plan.candidate_config.tls_enabled());
    }

    #[test]
    fn fr_p2c_009_u014_runtime_apply_plan_allows_noop_reapply_for_enabled_tls() {
        let candidate = TlsConfig {
            tls_port: Some(6380),
            cert_file: Some("cert.pem".to_string()),
            key_file: Some("key.pem".to_string()),
            ca_file: Some("ca.pem".to_string()),
            protocols: vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ciphers: Some("HIGH:!aNULL".to_string()),
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 64,
        };
        let current = TlsRuntimeState {
            active_config: Some(candidate.clone()),
            tls_listener_enabled: true,
            tcp_listener_enabled: true,
            connection_type_configured: true,
        };

        let plan = plan_tls_runtime_apply(&current, candidate).expect("no-op reapply should plan");
        assert_eq!(plan.listener_transition, TlsListenerTransition::Keep);
        assert!(!plan.requires_context_swap);
        assert!(!plan.requires_connection_type_configure);
    }

    #[test]
    fn fr_p2c_009_u009_bind_atomicity_detects_partial_failure() {
        let before = TlsRuntimeState {
            active_config: None,
            tls_listener_enabled: false,
            tcp_listener_enabled: true,
            connection_type_configured: false,
        };
        let after = TlsRuntimeState {
            active_config: None,
            tls_listener_enabled: true,
            tcp_listener_enabled: true,
            connection_type_configured: false,
        };
        let err =
            validate_bind_transition_atomicity(&before, &after, false).expect_err("must fail");
        assert_eq!(err.reason_code(), "tlscfg.bind_atomicity_violation");
    }

    #[test]
    fn fr_p2c_009_u012_rewrite_is_deterministic() {
        let config = TlsConfig {
            tls_port: Some(6380),
            cert_file: Some("cert.pem".to_string()),
            key_file: Some("key.pem".to_string()),
            ca_file: Some("ca.pem".to_string()),
            protocols: vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ciphers: Some("HIGH:!aNULL".to_string()),
            auth_clients: TlsAuthClients::Optional,
            session_caching: false,
            session_cache_size: 0,
            session_cache_timeout_sec: 60,
            cluster_announce_tls_port: Some(16380),
            max_new_tls_connections_per_cycle: 32,
        };
        let rewrite = rewrite_tls_directives(&config).expect("rewrite");
        let names: Vec<&str> = rewrite.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "tls-port",
                "tls-protocols",
                "tls-auth-clients",
                "max-new-tls-connections-per-cycle",
                "tls-session-caching",
                "tls-session-cache-size",
                "tls-session-cache-timeout",
                "tls-cert-file",
                "tls-key-file",
                "tls-ca-file",
                "tls-ciphers",
                "cluster-announce-tls-port",
            ]
        );
    }

    #[test]
    fn fr_p2c_009_u011_session_resumption_knobs_drive_context_reconfigure() {
        let current = TlsRuntimeState {
            active_config: Some(TlsConfig {
                tls_port: Some(6380),
                cert_file: Some("cert.pem".to_string()),
                key_file: Some("key.pem".to_string()),
                ca_file: Some("ca.pem".to_string()),
                protocols: vec![TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
                ciphers: Some("HIGH:!aNULL".to_string()),
                auth_clients: TlsAuthClients::Required,
                session_caching: true,
                session_cache_size: 20 * 1024,
                session_cache_timeout_sec: 300,
                cluster_announce_tls_port: None,
                max_new_tls_connections_per_cycle: 64,
            }),
            tls_listener_enabled: true,
            tcp_listener_enabled: true,
            connection_type_configured: true,
        };
        let mut candidate = current.active_config.clone().expect("active config");
        candidate.session_cache_timeout_sec = 60;

        let plan = plan_tls_runtime_apply(&current, candidate).expect("plan");
        assert_eq!(plan.listener_transition, TlsListenerTransition::Keep);
        assert!(plan.requires_context_swap);
        assert!(plan.requires_connection_type_configure);
    }

    #[test]
    fn fr_p2c_009_u013_hardened_gate_rejects_non_allowlisted_deviation() {
        let mut policy = RuntimePolicy::hardened();
        policy.hardened_allowlist.clear();
        let err = evaluate_tls_hardened_deviation(
            &policy,
            HardenedDeviationCategory::MetadataSanitization,
        )
        .expect_err("must reject");
        assert_eq!(err.reason_code(), "tlscfg.hardened_nonallowlisted_rejected");
    }

    #[test]
    fn fr_p2c_009_u013_hardened_gate_allows_allowlisted_deviation() {
        let policy = RuntimePolicy::hardened();
        let action = evaluate_tls_hardened_deviation(
            &policy,
            HardenedDeviationCategory::MetadataSanitization,
        )
        .expect("must allow");
        assert_eq!(action, DecisionAction::BoundedDefense);
    }

    #[test]
    fn fr_p2c_009_u013_strict_mode_returns_fail_closed_decision() {
        let policy = RuntimePolicy::default();
        let action = evaluate_tls_hardened_deviation(
            &policy,
            HardenedDeviationCategory::MetadataSanitization,
        )
        .expect("strict still returns decision");
        assert_eq!(action, DecisionAction::FailClosed);
    }

    #[test]
    fn fr_p2c_009_u013_safety_gate_detects_tls_material_when_disabled() {
        let config = TlsConfig {
            tls_port: None,
            cert_file: Some("cert.pem".to_string()),
            key_file: Some("key.pem".to_string()),
            ca_file: Some("ca.pem".to_string()),
            protocols: vec![TlsProtocol::TlsV1_2],
            ciphers: Some("HIGH:!aNULL".to_string()),
            auth_clients: TlsAuthClients::Required,
            session_caching: true,
            session_cache_size: 20 * 1024,
            session_cache_timeout_sec: 300,
            cluster_announce_tls_port: None,
            max_new_tls_connections_per_cycle: 16,
        };
        let err = validate_tls_config(&config).expect_err("must fail");
        assert_eq!(err.reason_code(), "tlscfg.safety_gate_contract_violation");
        assert!(matches!(err, TlsCfgError::SafetyGateContractViolation(_)));
    }

    #[test]
    fn redis_config_parser_skips_comments_and_lowercases_directives() {
        let parsed = parse_redis_config("  # comment\r\nPORT 6380\n\nappendonly yes\n")
            .expect("config should parse");
        assert_eq!(parsed.directives.len(), 2);
        assert_eq!(parsed.directives[0].line_number, 2);
        assert_eq!(parsed.directives[0].name, b"port");
        assert_eq!(parsed.directives[0].args, vec![b"6380".to_vec()]);
        assert_eq!(parsed.directives[1].name, b"appendonly");
        assert_eq!(parsed.directives[1].args, vec![b"yes".to_vec()]);
    }

    #[test]
    fn redis_config_parser_preserves_inline_hash_as_argument() {
        let parsed = parse_redis_config("port 6379 # inline comment is still an arg\n")
            .expect("config should parse like Redis sdssplitargs");
        assert_eq!(parsed.directives[0].name, b"port");
        assert_eq!(
            parsed.directives[0].args,
            vec![
                b"6379".to_vec(),
                b"#".to_vec(),
                b"inline".to_vec(),
                b"comment".to_vec(),
                b"is".to_vec(),
                b"still".to_vec(),
                b"an".to_vec(),
                b"arg".to_vec(),
            ]
        );
    }

    #[test]
    fn redis_config_parser_keeps_vertical_tab_prefixed_hash_line() {
        let parsed = parse_redis_config("\x0b# not a full-line comment\n")
            .expect("vertical tab is not trimmed before Redis comment check");
        assert_eq!(parsed.directives.len(), 1);
        assert_eq!(parsed.directives[0].line_number, 1);
        assert_eq!(parsed.directives[0].name, b"#");
        assert_eq!(
            parsed.directives[0].args,
            vec![
                b"not".to_vec(),
                b"a".to_vec(),
                b"full-line".to_vec(),
                b"comment".to_vec()
            ]
        );
    }

    #[test]
    fn redis_args_handle_mid_token_quotes_without_reserving_the_whole_line_per_token() {
        let line = br#"#!lua NaMe="a\x42" 'c\'d' """#;
        let args = super::split_redis_args(line).expect("quoted metadata");
        assert_eq!(args, split_config_line_args_bytes(line).unwrap());
        assert_eq!(args[1], b"NaMe=aB");
        assert_eq!(args[2], b"c'd");
        assert!(args[3].is_empty());
        assert!(super::split_redis_args(br#"name="a"b"#).is_err());
        assert!(super::split_redis_args(b"").unwrap().is_empty());
        let many = b"\"a\" ".repeat(512);
        let tokens = super::split_redis_args(&many).unwrap();
        assert_eq!(tokens.len(), 512);
        assert!(tokens.iter().map(Vec::capacity).sum::<usize>() <= 4 * many.len());
    }

    #[test]
    fn redis_config_line_split_decodes_double_quote_escapes() {
        let args = split_config_line_args(r#"set "line\n\x41\t\\" tail"#)
            .expect("quoted line should parse");
        assert_eq!(
            args,
            vec![b"set".to_vec(), b"line\nA\t\\".to_vec(), b"tail".to_vec(),]
        );

        let args = split_config_line_args(r#"set "\x4g\xzz" tail"#)
            .expect("malformed hex escapes stay literal like Redis sdssplitargs");
        assert_eq!(
            args,
            vec![b"set".to_vec(), b"x4gxzz".to_vec(), b"tail".to_vec()]
        );

        let args = split_config_line_args(r#"set "a\x00b" tail"#)
            .expect("hex nul escape decodes inside SDS token");
        assert_eq!(
            args,
            vec![b"set".to_vec(), b"a\0b".to_vec(), b"tail".to_vec()]
        );
    }

    #[test]
    fn redis_config_line_split_decodes_single_quote_escape_only() {
        let args = split_config_line_args(r#"dir 'it\'s\nliteral'"#)
            .expect("single quoted line should parse");
        assert_eq!(args, vec![b"dir".to_vec(), br"it's\nliteral".to_vec()]);
    }

    #[test]
    fn redis_config_line_split_preserves_long_runs_across_quote_escapes() {
        let left = "a".repeat(512);
        let right = "b".repeat(512);

        let double_quoted = format!(r#"set prefix"{left}\n{right}" tail"#);
        let mut double_expected = b"prefix".to_vec();
        double_expected.extend_from_slice(left.as_bytes());
        double_expected.push(b'\n');
        double_expected.extend_from_slice(right.as_bytes());
        assert_eq!(
            split_config_line_args(&double_quoted).expect("long double-quoted runs should parse"),
            vec![b"set".to_vec(), double_expected, b"tail".to_vec()]
        );

        let single_quoted = format!(r#"dir prefix'{left}\'{right}' tail"#);
        let mut single_expected = b"prefix".to_vec();
        single_expected.extend_from_slice(left.as_bytes());
        single_expected.push(b'\'');
        single_expected.extend_from_slice(right.as_bytes());
        assert_eq!(
            split_config_line_args(&single_quoted).expect("long single-quoted runs should parse"),
            vec![b"dir".to_vec(), single_expected, b"tail".to_vec()]
        );
    }

    #[test]
    fn redis_config_line_split_preserves_form_feed_in_bare_tokens() {
        assert_eq!(
            split_config_line_args("foo\x0cbar baz").expect("form feed inside bare token"),
            vec![b"foo\x0cbar".to_vec(), b"baz".to_vec()]
        );
        assert_eq!(
            split_config_line_args("\"foo\"\x0cbar").expect("form feed after closed quote"),
            vec![b"foo".to_vec(), b"bar".to_vec()]
        );
    }

    #[test]
    fn redis_config_line_split_rejects_invalid_quoted_tokens() {
        let err = split_config_line_args(r#"port "6379"#).expect_err("unterminated quote");
        assert_eq!(err, ConfigFileParseErrorReason::InvalidQuotedToken);

        let err = split_config_line_args(r#""foo"bar"#).expect_err("adjacent token after quote");
        assert_eq!(err, ConfigFileParseErrorReason::InvalidQuotedToken);
    }

    #[test]
    fn redis_config_line_split_treats_nul_as_c_string_end() {
        let args = split_config_line_args("port 6379\0ignored").expect("nul terminates line");
        assert_eq!(args, vec![b"port".to_vec(), b"6379".to_vec()]);
    }

    #[test]
    fn redis_config_parser_treats_nul_as_config_buffer_end() {
        let parsed = parse_redis_config("port 6380\0\nbind 0.0.0.0\n")
            .expect("nul should terminate full config input");
        assert_eq!(parsed.directives.len(), 1);
        assert_eq!(parsed.directives[0].name, b"port");
        assert_eq!(parsed.directives[0].args, vec![b"6380".to_vec()]);
    }

    #[test]
    fn redis_config_parser_preserves_raw_non_utf8_bytes() {
        let parsed = parse_redis_config_bytes(b"requirepass \xff\n")
            .expect("raw byte config should parse like Redis C strings");
        assert_eq!(parsed.directives.len(), 1);
        assert_eq!(parsed.directives[0].name, b"requirepass");
        assert_eq!(parsed.directives[0].args, vec![vec![0xff]]);

        let args =
            split_config_line_args_bytes(b"rename-command CONFIG \xfe").expect("raw byte token");
        assert_eq!(
            args,
            vec![b"rename-command".to_vec(), b"CONFIG".to_vec(), vec![0xfe]]
        );
    }

    /// Lock the contract for the structured corpus seeds in
    /// `fuzz/corpus/fuzz_config_file/`. The fuzz target runs every
    /// input through `parse_redis_config_bytes` AND
    /// `split_config_line_args_bytes`. The seed generator
    /// (`fuzz/scripts/gen_config_file_seeds.py`) writes byte-level
    /// .conf snippets covering each meaningful branch of the parser:
    ///
    ///   - empty / blank / whitespace / comment-only
    ///   - bare / single-quoted / double-quoted tokens
    ///   - escape sequences (\\xHH, \\n, \\r, \\t, \\\\, \\")
    ///   - leading/trailing whitespace, tabs, CRLF
    ///   - case-mixed directive names (parser must lowercase)
    ///   - mixed bare + quoted tokens (e.g. rename-command CONFIG "")
    ///   - long bare tokens, many-directive stress
    ///
    /// The test verifies:
    ///   1. Every accept seed parses cleanly into ≥0 directives, and
    ///      every directive name is ASCII-lowercased (the property
    ///      `fuzz_raw_config` asserts).
    ///   2. Pinned representative seeds produce the expected
    ///      directive count + names + args so the corpus locks the
    ///      parse outcome for the documented shapes.
    ///   3. Reject seeds (unterminated quotes, dangling backslash)
    ///      surface a `ConfigFileParseError` without panicking.
    ///
    /// Lock the contract for the structured corpus seeds in
    /// `fuzz/corpus/fuzz_tls_config/`. The fuzz target's
    /// `fuzz_raw_protocols` runs every seed through
    /// `parse_tls_protocols` AND
    /// `validate_tls_directive_value(TlsDirective::TlsProtocols, …)`,
    /// asserting the two agree on accept/reject.
    ///
    /// The seed generator (`fuzz/scripts/gen_tls_config_seeds.py`)
    /// covers each branch of `parse_tls_protocols` +
    /// `TlsProtocol::parse`:
    ///
    ///   - canonical "TLSv1 TLSv1.1 TLSv1.2 TLSv1.3"
    ///   - case-insensitive Redis protocol tokens
    ///   - literal-space separators
    ///   - dedup of repeated protocols
    ///   - unsupported aliases/separators and versions (TLSv1.0/1.4, SSL, gibberish)
    ///   - empty / whitespace-only / commas-only / comma-separated
    ///
    /// Verifies the harness invariant: parse_tls_protocols result
    /// agrees with directive-validation result for every seed.
    #[test]
    fn fuzz_tls_config_corpus_matches_documented_contract() -> Result<(), String> {
        use std::path::Path;

        let corpus_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/fuzz_tls_config");
        if !corpus_root.exists() {
            return Ok(());
        }

        fn read_seed(corpus_root: &Path, name: &str) -> Result<String, String> {
            let bytes = std::fs::read(corpus_root.join(name))
                .map_err(|err| format!("read seed {name}: {err}"))?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }

        // Accept-class: parse_tls_protocols must succeed AND
        // produce the listed canonical protocols. The set is
        // ordered by first-seen (dedup preserves order).
        let accepts: &[(&str, &[TlsProtocol])] = &[
            (
                "canonical_all_protocols.txt",
                &[
                    TlsProtocol::TlsV1,
                    TlsProtocol::TlsV1_1,
                    TlsProtocol::TlsV1_2,
                    TlsProtocol::TlsV1_3,
                ],
            ),
            (
                "canonical_both_protocols.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "canonical_legacy_protocols.txt",
                &[TlsProtocol::TlsV1, TlsProtocol::TlsV1_1],
            ),
            (
                "lowercase_both.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "lowercase_legacy.txt",
                &[TlsProtocol::TlsV1, TlsProtocol::TlsV1_1],
            ),
            (
                "mixed_case.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "mixed_case_legacy.txt",
                &[TlsProtocol::TlsV1, TlsProtocol::TlsV1_1],
            ),
            ("only_tlsv1.txt", &[TlsProtocol::TlsV1]),
            ("only_tlsv1_1.txt", &[TlsProtocol::TlsV1_1]),
            ("only_tlsv1_2.txt", &[TlsProtocol::TlsV1_2]),
            ("only_tlsv1_3.txt", &[TlsProtocol::TlsV1_3]),
            (
                "dedup_repeated.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "dedup_legacy_repeated.txt",
                &[TlsProtocol::TlsV1, TlsProtocol::TlsV1_1],
            ),
            (
                "multiple_spaces.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "leading_whitespace.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            (
                "trailing_whitespace.txt",
                &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3],
            ),
            ("empty.txt", &[TlsProtocol::TlsV1_2, TlsProtocol::TlsV1_3]),
        ];
        assert!(
            accepts.len() >= 14,
            "fuzz_tls_config accept seeds must have >= 14 entries"
        );
        for (name, expected) in accepts {
            let body = read_seed(&corpus_root, name)?;
            let parsed = parse_tls_protocols(&body)
                .map_err(|err| format!("seed {name} must parse: {err:?}"))?;
            assert_eq!(&parsed, expected, "seed {name} parsed protocols mismatch");
            // Harness invariant: parse and validate must agree.
            assert!(
                validate_tls_directive_value(TlsDirective::TlsProtocols, &body).is_ok(),
                "seed {name}: parse-OK must imply validate-OK"
            );
        }

        // Reject-class.
        let rejects: &[&str] = &[
            "whitespace_only.txt",
            "commas_only.txt",
            "canonical_comma_separated.txt",
            "alias_tls1_2.txt",
            "alias_tlsv1_2_underscore.txt",
            "alias_tls1_3.txt",
            "alias_tlsv1_3_underscore.txt",
            "dedup_mixed_aliases.txt",
            "tab_separator.txt",
            "multi_separator.txt",
            "leading_comma.txt",
            "trailing_comma.txt",
            "multiple_commas.txt",
            "crlf_separators.txt",
            "unsupported_tls_v1_0.txt",
            "unsupported_tls_v1_1.txt",
            "unsupported_tls_v1_4.txt",
            "unsupported_ssl.txt",
            "mixed_valid_and_invalid.txt",
            "nonsense_token.txt",
            "numeric_only.txt",
            "almost_match.txt",
            "unicode_emoji.txt",
            "just_dot.txt",
            "just_v.txt",
        ];
        for name in rejects {
            let body = read_seed(&corpus_root, name)?;
            assert!(
                parse_tls_protocols(&body).is_err(),
                "seed {name} must reject (got Ok)"
            );
            // Harness invariant: parse-Err must imply validate-Err.
            assert!(
                validate_tls_directive_value(TlsDirective::TlsProtocols, &body).is_err(),
                "seed {name}: parse-Err must imply validate-Err"
            );
        }

        Ok(())
    }

    #[test]
    fn fuzz_config_file_corpus_matches_documented_contract() -> Result<(), String> {
        use std::path::Path;

        let corpus_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/fuzz_config_file");
        if !corpus_root.exists() {
            return Ok(());
        }

        fn read_seed(corpus_root: &Path, name: &str) -> Result<Vec<u8>, String> {
            std::fs::read(corpus_root.join(name)).map_err(|err| format!("read seed {name}: {err}"))
        }

        // Accept-class: every seed must parse and every directive
        // name must be lowercased (the harness invariant).
        let accepts: &[&str] = &[
            "empty.conf",
            "only_blank_lines.conf",
            "only_whitespace.conf",
            "only_comment.conf",
            "comment_with_leading_whitespace.conf",
            "single_directive.conf",
            "two_directives.conf",
            "directive_with_three_args.conf",
            "directive_with_two_save_args.conf",
            "tab_separated_tokens.conf",
            "trailing_whitespace.conf",
            "leading_whitespace.conf",
            "double_quoted_simple.conf",
            "double_quoted_with_spaces.conf",
            "double_quoted_hex_escape.conf",
            "double_quoted_special_escapes.conf",
            "double_quoted_backslash_and_quote.conf",
            "single_quoted_simple.conf",
            "single_quoted_backslash_and_quote.conf",
            "empty_double_quoted_arg.conf",
            "empty_single_quoted_arg.conf",
            "include_directive.conf",
            "module_load_directive.conf",
            "uppercase_directive_name.conf",
            "mixed_case_directive_name.conf",
            "mixed_quoted_and_bare_tokens.conf",
            "user_acl_directive.conf",
            "comment_then_directive.conf",
            "many_directives.conf",
            "long_bare_token.conf",
            "no_trailing_newline.conf",
            "crlf_line_endings.conf",
        ];
        assert!(
            accepts.len() >= 14,
            "fuzz_config_file accept seeds must have >= 14 entries"
        );
        for name in accepts {
            let body = read_seed(&corpus_root, name)?;
            let parsed = parse_redis_config_bytes(&body)
                .map_err(|err| format!("seed {name} must parse: {err:?}"))?;
            for directive in &parsed.directives {
                assert!(
                    !directive.name.is_empty(),
                    "seed {name}: directive name must not be empty"
                );
                assert!(
                    directive.name.iter().all(|byte| !byte.is_ascii_uppercase()),
                    "seed {name}: directive names must be ASCII-lowercased"
                );
            }
        }

        // Pinned outcomes for representative seeds.
        let parsed = parse_redis_config_bytes(&read_seed(&corpus_root, "empty.conf")?).unwrap();
        assert!(parsed.directives.is_empty());

        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "only_comment.conf")?).unwrap();
        assert!(
            parsed.directives.is_empty(),
            "comments must yield 0 directives"
        );

        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "single_directive.conf")?).unwrap();
        assert_eq!(parsed.directives.len(), 1);
        assert_eq!(parsed.directives[0].name, b"port");
        assert_eq!(parsed.directives[0].args, vec![b"6379".to_vec()]);

        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "directive_with_three_args.conf")?)
                .unwrap();
        assert_eq!(parsed.directives.len(), 1);
        assert_eq!(parsed.directives[0].name, b"save");
        assert_eq!(
            parsed.directives[0].args,
            vec![b"900".to_vec(), b"1".to_vec()]
        );

        // Mixed-case name MUST lowercase per upstream sdstolower.
        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "mixed_case_directive_name.conf")?)
                .unwrap();
        assert_eq!(parsed.directives[0].name, b"appendonly");

        // Hex escape inside double-quote decodes to the byte value.
        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "double_quoted_hex_escape.conf")?)
                .unwrap();
        assert_eq!(parsed.directives[0].name, b"requirepass");
        assert_eq!(parsed.directives[0].args, vec![b"pass".to_vec()]);

        // tls-protocols quoted multi-token stays as ONE arg.
        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "double_quoted_with_spaces.conf")?)
                .unwrap();
        assert_eq!(parsed.directives[0].args, vec![b"TLSv1.2 TLSv1.3".to_vec()]);

        // Empty quoted string is an empty arg (not absent).
        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "empty_double_quoted_arg.conf")?)
                .unwrap();
        assert_eq!(parsed.directives[0].args, vec![Vec::<u8>::new()]);

        // Many-directive stress: count must match.
        let parsed =
            parse_redis_config_bytes(&read_seed(&corpus_root, "many_directives.conf")?).unwrap();
        assert_eq!(parsed.directives.len(), 12);

        // ── Reject-class: parser must surface ConfigFileParseError.
        let rejects: &[&str] = &[
            "unterminated_double_quote.conf",
            "unterminated_single_quote.conf",
            "backslash_at_eof_in_double_quote.conf",
        ];
        for name in rejects {
            let body = read_seed(&corpus_root, name)?;
            assert!(
                parse_redis_config_bytes(&body).is_err(),
                "seed {name} must reject (got Ok)"
            );
        }
        Ok(())
    }

    #[test]
    fn strict_gate_is_redis_compatible_hardened_gate_caps() {
        // Strict mode (the default policy) must not impose array/bulk caps
        // tighter than redis: multibulk up to INT_MAX, bulk governed solely by
        // proto-max-bulk-len (usize::MAX defers to it in parser_config).
        let strict = CompatibilityGate::default();
        assert_eq!(strict.max_array_len, i32::MAX as usize);
        assert_eq!(strict.max_bulk_len, usize::MAX);
        assert_eq!(RuntimePolicy::default().gate, strict);

        // Hardened mode keeps the protective safety caps.
        let hardened = CompatibilityGate::hardened();
        assert_eq!(hardened.max_array_len, 1024);
        assert_eq!(hardened.max_bulk_len, 8 * 1024 * 1024);
        assert_eq!(RuntimePolicy::hardened().gate, hardened);
        assert_eq!(RuntimePolicy::hardened().mode, Mode::Hardened);
    }

    #[test]
    fn fixed_rule_audit_inventory_and_calibrated_fallback_invariants() {
        use super::{
            AsymmetricLossTable, CONSEQUENTIAL_DECISION_SITES, DecisionFallbackReason,
            DecisionKind, HoldoutSample, POLICY_RULE_VERSION, RiskSignal,
            evaluate_calibration_holdout,
        };

        // 1. Every consequential decision site across all 6 subsystems is explicitly enumerated,
        //    classified as FixedRule (never fabricating confidence), and carries a non-empty test selector.
        let mut subsystems = std::collections::BTreeSet::new();
        let mut site_ids = std::collections::BTreeSet::new();
        for site in CONSEQUENTIAL_DECISION_SITES {
            assert!(
                site_ids.insert(site.site_id),
                "duplicate site_id {}",
                site.site_id
            );
            subsystems.insert(site.subsystem);
            assert!(
                matches!(
                    site.kind,
                    DecisionKind::FixedRule { rule_version } if rule_version == POLICY_RULE_VERSION
                ),
                "site {} must declare fixed rule version",
                site.site_id
            );
            assert_eq!(site.fallback_action, DecisionAction::FailClosed);
            assert!(!site.test_selector.is_empty());
        }
        for required in [
            "fr-config",
            "fr-eventloop",
            "fr-runtime",
            "fr-server",
            "fr-repl",
            "fr-sentinel",
            "fr-persist",
            "fr-fec",
        ] {
            assert!(
                subsystems.contains(required),
                "missing subsystem '{required}' in CONSEQUENTIAL_DECISION_SITES"
            );
        }

        // 2. Fixed rules NEVER invent confidence and repeat identically across every threat/mode/category.
        let strict = RuntimePolicy::default();
        let hardened = RuntimePolicy::hardened();
        let all_threats = [
            ThreatClass::ParserAbuse,
            ThreatClass::MetadataAmbiguity,
            ThreatClass::VersionSkew,
            ThreatClass::ResourceExhaustion,
            ThreatClass::PersistenceTampering,
            ThreatClass::ReplicationOrderAttack,
            ThreatClass::AuthPolicyConfusion,
            ThreatClass::ConfigDowngradeAbuse,
        ];
        let all_categories = [
            None,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            Some(HardenedDeviationCategory::BoundedReplayRepair),
            Some(HardenedDeviationCategory::ResourceClamp),
            Some(HardenedDeviationCategory::MetadataSanitization),
        ];
        for threat in all_threats {
            for category in all_categories {
                let s1 = strict.decide_fixed_audited(threat, category);
                let s2 = strict.decide_fixed_audited(threat, category);
                assert_eq!(s1, s2);
                assert_eq!(s1.action, DecisionAction::FailClosed);
                assert_eq!(s1.calibrated_confidence, None);
                assert_eq!(
                    s1.fallback_reason,
                    DecisionFallbackReason::StrictModeOverride
                );

                let h1 = hardened.decide_fixed_audited(threat, category);
                let h2 = hardened.decide_fixed_audited(threat, category);
                assert_eq!(h1, h2);
                assert_eq!(h1.calibrated_confidence, None);
            }
        }

        // 3. Calibrated evaluator NEVER expands privileges in strict mode or for non-allowlisted deviations.
        let loss = AsymmetricLossTable::conservative_default();
        let benign_signal = RiskSignal {
            hostile_probability: Some(0.05),
            signal_age_ms: 10,
            max_signal_age_ms: 1_000,
            observed_brier_drift: Some(0.04),
            max_brier_drift: 0.12,
        };
        let strict_eval = strict.decide_calibrated_or_fallback(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            &benign_signal,
            &loss,
            "shadow_v1",
        );
        assert_eq!(strict_eval.action, DecisionAction::FailClosed);
        assert_eq!(strict_eval.calibrated_confidence, None);
        assert_eq!(
            strict_eval.fallback_reason,
            DecisionFallbackReason::StrictModeOverride
        );

        let mut restricted_hardened = RuntimePolicy::hardened();
        restricted_hardened
            .hardened_allowlist
            .retain(|c| *c != HardenedDeviationCategory::BoundedParserDiagnostics);
        let non_allowlisted = restricted_hardened.decide_calibrated_or_fallback(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            &benign_signal,
            &loss,
            "shadow_v1",
        );
        assert_eq!(non_allowlisted.action, DecisionAction::RejectNonAllowlisted);
        assert_eq!(
            non_allowlisted.fallback_reason,
            DecisionFallbackReason::NonAllowlistedDeviation
        );

        // 4. Calibrated evaluator in hardened mode allows BoundedDefense when benign & well-calibrated,
        //    and deterministically falls back to FailClosed on missing, NaN, out-of-range, stale,
        //    drift-breaching, high-risk, or exact-tie inputs.
        let ok_eval = hardened.decide_calibrated_or_fallback(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            &benign_signal,
            &loss,
            "shadow_v1",
        );
        assert_eq!(ok_eval.action, DecisionAction::BoundedDefense);
        assert_eq!(ok_eval.fallback_reason, DecisionFallbackReason::None);
        assert!(
            ok_eval
                .calibrated_confidence
                .is_some_and(|c| (c - 0.95).abs() < 1e-9)
        );

        // Exact tie: 1 + 9p = 4 - 3p => 12p = 3 => p = 0.25 -> must break tie FailClosed!
        let tie_signal = RiskSignal {
            hostile_probability: Some(0.25),
            ..benign_signal
        };
        let tie_eval = hardened.decide_calibrated_or_fallback(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            &tie_signal,
            &loss,
            "shadow_v1",
        );
        assert_eq!(tie_eval.action, DecisionAction::FailClosed);
        assert_eq!(
            tie_eval.fallback_reason,
            DecisionFallbackReason::TieBrokenFailClosed
        );
        assert_eq!(tie_eval.calibrated_confidence, None);

        let fallback_cases = [
            (
                RiskSignal {
                    hostile_probability: None,
                    ..benign_signal
                },
                DecisionFallbackReason::MissingSignal,
            ),
            (
                RiskSignal {
                    hostile_probability: Some(f64::NAN),
                    ..benign_signal
                },
                DecisionFallbackReason::NonFiniteSignal,
            ),
            (
                RiskSignal {
                    hostile_probability: Some(1.5),
                    ..benign_signal
                },
                DecisionFallbackReason::OutOfRangeProbability,
            ),
            (
                RiskSignal {
                    signal_age_ms: 5_000,
                    ..benign_signal
                },
                DecisionFallbackReason::StaleSignal,
            ),
            (
                RiskSignal {
                    observed_brier_drift: None,
                    ..benign_signal
                },
                DecisionFallbackReason::MissingSignal,
            ),
            (
                RiskSignal {
                    observed_brier_drift: Some(-0.01),
                    ..benign_signal
                },
                DecisionFallbackReason::OutOfRangeProbability,
            ),
            (
                RiskSignal {
                    observed_brier_drift: Some(0.25),
                    ..benign_signal
                },
                DecisionFallbackReason::DriftThresholdExceeded,
            ),
            (
                RiskSignal {
                    hostile_probability: Some(0.80),
                    ..benign_signal
                },
                DecisionFallbackReason::LowConfidenceFailClosed,
            ),
        ];
        for (sig, expected_reason) in fallback_cases {
            let out = hardened.decide_calibrated_or_fallback(
                ThreatClass::ParserAbuse,
                Some(HardenedDeviationCategory::BoundedParserDiagnostics),
                &sig,
                &loss,
                "shadow_v1",
            );
            assert_eq!(out.action, DecisionAction::FailClosed);
            assert_eq!(out.fallback_reason, expected_reason);
            assert_eq!(out.calibrated_confidence, None);
        }

        // Invalid loss table fails closed even with a benign signal.
        let bad_loss = AsymmetricLossTable {
            loss_bounded_defense_when_hostile: 0.5,
            ..loss
        };
        assert!(bad_loss.validate().is_err());
        let bad_loss_eval = hardened.decide_calibrated_or_fallback(
            ThreatClass::ParserAbuse,
            Some(HardenedDeviationCategory::BoundedParserDiagnostics),
            &benign_signal,
            &bad_loss,
            "shadow_v1",
        );
        assert_eq!(bad_loss_eval.action, DecisionAction::FailClosed);
        assert_eq!(
            bad_loss_eval.fallback_reason,
            DecisionFallbackReason::NonFiniteSignal
        );

        // Holdout input validation rejects empty, non-finite, and negative thresholds.
        assert!(evaluate_calibration_holdout(&[], &loss, 0.12).is_err());
        assert!(
            evaluate_calibration_holdout(
                &[HoldoutSample {
                    predicted_prob: f64::NAN,
                    observed_hostile: false,
                }],
                &loss,
                0.12
            )
            .is_err()
        );
        assert!(
            evaluate_calibration_holdout(
                &[HoldoutSample {
                    predicted_prob: 0.25,
                    observed_hostile: false,
                }],
                &loss,
                -0.01
            )
            .is_err()
        );

        // 5. Holdout calibration catches planted distribution shift via drift_alarm.
        let calibrated_holdout = [
            HoldoutSample {
                predicted_prob: 0.05,
                observed_hostile: false,
            },
            HoldoutSample {
                predicted_prob: 0.10,
                observed_hostile: false,
            },
            HoldoutSample {
                predicted_prob: 0.90,
                observed_hostile: true,
            },
            HoldoutSample {
                predicted_prob: 0.95,
                observed_hostile: true,
            },
        ];
        let good_report = evaluate_calibration_holdout(&calibrated_holdout, &loss, 0.12)
            .expect("good holdout report");
        assert!(!good_report.drift_alarm);
        assert!(good_report.brier_score < 0.02);
        assert!(good_report.observed_loss_calibrated < good_report.observed_loss_fixed_fail_closed);

        let shifted_holdout = [
            HoldoutSample {
                predicted_prob: 0.05,
                observed_hostile: true,
            },
            HoldoutSample {
                predicted_prob: 0.10,
                observed_hostile: true,
            },
            HoldoutSample {
                predicted_prob: 0.10,
                observed_hostile: true,
            },
            HoldoutSample {
                predicted_prob: 0.95,
                observed_hostile: false,
            },
        ];
        let drift_report =
            evaluate_calibration_holdout(&shifted_holdout, &loss, 0.12).expect("drift report");
        assert!(drift_report.drift_alarm);
        assert!(drift_report.brier_score > 0.50);
    }
}
