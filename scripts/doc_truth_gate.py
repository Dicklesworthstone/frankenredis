#!/usr/bin/env python3
"""Mechanical documentation & configuration truth gate for FrankenRedis.

Verifies that factual claims across README.md, AGENTS.md, docs/THREAT_MODEL.md,
fuzz/README.md, .gitignore, and perf scorecards match live source ground truth
on disk. Runs locally and via /dsr (never GitHub Actions).

Usage:
    python3 scripts/doc_truth_gate.py [--root <repo>] [--json-out <path>]
    python3 scripts/doc_truth_gate.py --self-test
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import List, Optional, Tuple


@dataclass
class Violation:
    rule_id: str
    file: str
    line: int
    expected: str
    observed: str


def _line_of_offset(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def _read_text(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def parse_workspace_crates(root: Path) -> List[str]:
    cargo_toml = _read_text(root / "Cargo.toml")
    m = re.search(r"members\s*=\s*\[([^\]]+)\]", cargo_toml, re.S)
    if not m:
        return []
    crates: List[str] = []
    for raw in re.findall(r'"([^"]+)"', m.group(1)):
        if raw.startswith("crates/"):
            crates.append(raw.split("/", 1)[1])
    return sorted(crates)


def scan_unsafe_ground_truth(root: Path) -> Tuple[List[str], List[str], dict]:
    """Return (forbid_crates, audited_crates, per_crate_prod_unsafe_counts)."""
    forbid: List[str] = []
    audited: List[str] = []
    per_crate: dict = {}

    for cargo_path in sorted((root / "crates").glob("*/Cargo.toml")):
        crate = cargo_path.parent.name
        txt = _read_text(cargo_path)
        has_forbid = bool(re.search(r'^\s*unsafe_code\s*=\s*"forbid"', txt, re.M))
        for entry in ("src/lib.rs", "src/main.rs"):
            p = cargo_path.parent / entry
            if p.exists():
                for line in _read_text(p).splitlines():
                    if re.match(r"^\s*#!\[forbid\(unsafe_code\)\]", line):
                        has_forbid = True
        if has_forbid:
            forbid.append(crate)
        else:
            audited.append(crate)

        count = 0
        src_dir = cargo_path.parent / "src"
        if src_dir.exists():
            for rs_file in sorted(src_dir.rglob("*.rs")):
                for line in _read_text(rs_file).splitlines():
                    stripped = line.strip()
                    if (
                        stripped.startswith("//")
                        or stripped.startswith("/*")
                        or stripped.startswith("*")
                    ):
                        continue
                    if "unsafe " in line:
                        count += 1
        if count > 0:
            per_crate[crate] = count

    return sorted(forbid), sorted(audited), per_crate


def parse_bench_workloads(root: Path) -> List[str]:
    bench_main = root / "crates" / "fr-bench" / "src" / "main.rs"
    if not bench_main.exists():
        return []
    txt = _read_text(bench_main)
    m = re.search(r"enum\s+Workload\s*\{([^}]+)\}", txt, re.S)
    if not m:
        return []
    workloads: List[str] = []
    for line in m.group(1).splitlines():
        s = line.strip().rstrip(",")
        if not s or s.startswith("//") or s.startswith("#"):
            continue
        workloads.append(s)
    return workloads


def count_fuzz_targets(root: Path) -> List[str]:
    targets = sorted((root / "fuzz" / "fuzz_targets").glob("*.rs"))
    return [p.stem for p in targets]


def count_conformance_fixtures(root: Path) -> Tuple[int, int]:
    fixture_dir = root / "crates" / "fr-conformance" / "fixtures"
    suite_files = 0
    total_cases = 0
    for path in sorted(fixture_dir.glob("*.json")):
        try:
            data = json.loads(_read_text(path))
        except Exception:
            continue
        if isinstance(data, dict) and isinstance(data.get("cases"), list):
            suite_files += 1
            total_cases += len(data["cases"])
    return suite_files, total_cases


def check_rule_1_workspace_crates(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    crates = parse_workspace_crates(root)
    expected_n = len(crates)
    for rel in ("README.md", "AGENTS.md"):
        p = root / rel
        txt = _read_text(p)
        for crate in crates:
            if crate not in txt:
                violations.append(
                    Violation(
                        rule_id="R1_WORKSPACE_CRATES",
                        file=rel,
                        line=1,
                        expected=f"crate `{crate}` documented (workspace has {expected_n} crates)",
                        observed=f"missing `{crate}` in {rel}",
                    )
                )
        if rel == "README.md":
            m = re.search(r"\|\s*Crates in the workspace\s*\|\s*(\d+)\s*\|", txt)
            if not m or int(m.group(1)) != expected_n:
                line = _line_of_offset(txt, m.start()) if m else 1
                obs = m.group(1) if m else "missing"
                violations.append(
                    Violation(
                        rule_id="R1_WORKSPACE_CRATES",
                        file=rel,
                        line=line,
                        expected=str(expected_n),
                        observed=obs,
                    )
                )
    return violations


def check_rule_2_unsafe_counts(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    forbid, audited, per_crate = scan_unsafe_ground_truth(root)
    total_crates = len(forbid) + len(audited)
    total_sites = sum(per_crate.values())

    readme = _read_text(root / "README.md")
    expected_ratio = f"{len(forbid)}/{total_crates}"
    if expected_ratio not in readme and f"{len(forbid)} of {total_crates}" not in readme:
        violations.append(
            Violation(
                rule_id="R2_UNSAFE_COUNTS",
                file="README.md",
                line=1,
                expected=f"{len(forbid)}/{total_crates} forbid crates",
                observed="forbid crate ratio missing or mismatched",
            )
        )

    m = re.search(
        r"\|\s*`unsafe` sites across all \d+ crates\s*\|\s*(\d+)\s*:([^\n|]+)\|",
        readme,
    )
    if not m:
        violations.append(
            Violation(
                rule_id="R2_UNSAFE_COUNTS",
                file="README.md",
                line=1,
                expected=f"{total_sites} total unsafe sites table row",
                observed="missing table row",
            )
        )
    else:
        row_line = _line_of_offset(readme, m.start())
        claimed_total = int(m.group(1))
        if claimed_total != total_sites:
            violations.append(
                Violation(
                    rule_id="R2_UNSAFE_COUNTS",
                    file="README.md",
                    line=row_line,
                    expected=f"{total_sites} total unsafe sites",
                    observed=f"{claimed_total} claimed in README.md",
                )
            )
        detail = m.group(2)
        for crate, cnt in sorted(per_crate.items()):
            cm = re.search(rf"`{re.escape(crate)}`\s+(\d+)", detail)
            if not cm or int(cm.group(1)) != cnt:
                obs = cm.group(1) if cm else "missing"
                violations.append(
                    Violation(
                        rule_id="R2_UNSAFE_COUNTS",
                        file="README.md",
                        line=row_line,
                        expected=f"`{crate}` {cnt}",
                        observed=f"`{crate}` {obs}",
                    )
                )
    return violations


def check_rule_3_profiles(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    cargo = _read_text(root / "Cargo.toml")
    has_release_profile = bool(re.search(r"^\[profile\.release\]", cargo, re.M))
    has_release_perf = bool(re.search(r"^\[profile\.release-perf\]", cargo, re.M))

    for rel in ("README.md", "AGENTS.md"):
        txt = _read_text(root / rel)
        if has_release_profile:
            for pat in (
                r"does\s+not\s+override\s+`\[profile\.release\]`",
                r"does\s+NOT\s+override\s+`\[profile\.release\]`",
            ):
                m = re.search(pat, txt)
                if m:
                    violations.append(
                        Violation(
                            rule_id="R3_CARGO_PROFILES",
                            file=rel,
                            line=_line_of_offset(txt, m.start()),
                            expected="accurately states Cargo.toml defines [profile.release]",
                            observed=m.group(0),
                        )
                    )
        if has_release_perf and "release-perf" not in txt:
            violations.append(
                Violation(
                    rule_id="R3_CARGO_PROFILES",
                    file=rel,
                    line=1,
                    expected="documents [profile.release-perf]",
                    observed="missing release-perf",
                )
            )
    return violations


def check_rule_4_bench_workloads(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    workloads = parse_bench_workloads(root)
    expected_n = len(workloads)
    readme = _read_text(root / "README.md")

    for pat in (
        r"issues\s+(\d+)\s+(?:standard\s+)?workloads",
        r"harness\s+for\s+(\d+)\s+workloads",
    ):
        for m in re.finditer(pat, readme):
            obs = int(m.group(1))
            if obs != expected_n:
                violations.append(
                    Violation(
                        rule_id="R4_BENCH_WORKLOADS",
                        file="README.md",
                        line=_line_of_offset(readme, m.start()),
                        expected=f"{expected_n} workloads",
                        observed=f"{obs} workloads ({m.group(0)})",
                    )
                )
    if f"issues {expected_n} workloads" not in readme:
        violations.append(
            Violation(
                rule_id="R4_BENCH_WORKLOADS",
                file="README.md",
                line=1,
                expected=f"README.md mentions `issues {expected_n} workloads`",
                observed="missing exact workload count statement",
            )
        )
    # A correct count alone allowed names the CLI rejected. Use the spelling
    # emitted by Workload::as_str, scoped away from the CommandKind impl.
    source = _read_text(root / "crates/fr-bench/src/main.rs")
    impl = re.search(r"^impl Workload \{(.*?)^\}", source, re.M | re.S)
    names = dict(re.findall(r'Self::(\w+)\s*=>\s*"([^"]+)"', impl[1] if impl else ""))
    table = re.search(r"^\| Workload \| Shape \|\n(?:^\|.*\n)+", readme, re.M)
    rows = re.findall(r"^\|\s*`([^`]+)`\s*\|", table[0] if table else "", re.M)
    if (not workloads or set(names) != set(workloads)
            or len(set(names.values())) != expected_n
            or sorted(rows) != sorted(names.values())):
        violations.append(Violation(
            rule_id="R4_BENCH_WORKLOADS", file="README.md",
            line=_line_of_offset(readme, table.start()) if table else 1,
            expected=f"one row per Workload::as_str name: {sorted(names.values())}",
            observed=f"workload table: {rows}",
        ))
    return violations


def check_rule_5_fuzz_targets(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    targets = count_fuzz_targets(root)
    expected_n = len(targets)

    readme = _read_text(root / "README.md")
    m = re.search(r"\|\s*`cargo-fuzz` targets\s*\|\s*(\d+)\s*\|", readme)
    if not m or int(m.group(1)) != expected_n:
        line = _line_of_offset(readme, m.start()) if m else 1
        violations.append(
            Violation(
                rule_id="R5_FUZZ_TARGETS",
                file="README.md",
                line=line,
                expected=str(expected_n),
                observed=m.group(1) if m else "missing",
            )
        )

    fuzz_readme = _read_text(root / "fuzz" / "README.md")
    documented = set(re.findall(r"\|\s*`(fuzz_[a-z0-9_]+)`\s*\|", fuzz_readme))
    missing = sorted(set(targets) - documented)
    extra = sorted(documented - set(targets))
    if missing or extra:
        violations.append(
            Violation(
                rule_id="R5_FUZZ_TARGETS",
                file="fuzz/README.md",
                line=1,
                expected=f"{expected_n} exact targets matching fuzz/fuzz_targets/*.rs",
                observed=f"missing={missing}, extra={extra}",
            )
        )
    return violations


def check_rule_6_conformance_fixtures(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    suite_files, total_cases = count_conformance_fixtures(root)
    readme = _read_text(root / "README.md")

    m_cases = re.search(r"\|\s*Conformance fixture cases\s*\|\s*([\d,]+)\s*\|", readme)
    if not m_cases or int(m_cases.group(1).replace(",", "")) != total_cases:
        line = _line_of_offset(readme, m_cases.start()) if m_cases else 1
        violations.append(
            Violation(
                rule_id="R6_CONFORMANCE_FIXTURES",
                file="README.md",
                line=line,
                expected=f"{total_cases:,}",
                observed=m_cases.group(1) if m_cases else "missing",
            )
        )

    m_files = re.search(
        r"\|\s*Conformance fixture (?:suite files|families)\s*\|\s*(\d+)\s*\|", readme
    )
    if not m_files or int(m_files.group(1)) != suite_files:
        line = _line_of_offset(readme, m_files.start()) if m_files else 1
        violations.append(
            Violation(
                rule_id="R6_CONFORMANCE_FIXTURES",
                file="README.md",
                line=line,
                expected=str(suite_files),
                observed=m_files.group(1) if m_files else "missing",
            )
        )
    return violations


def check_rule_7_rch_fail_closed(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    readme = _read_text(root / "README.md")
    sec = re.search(r"## Validation commands(.*?)(?:\n---|\n## )", readme, re.S)
    if not sec:
        return [
            Violation(
                rule_id="R7_RCH_FAIL_CLOSED",
                file="README.md",
                line=1,
                expected="Validation commands section present",
                observed="missing section",
            )
        ]
    prefix = "RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo "
    fmt_prefix = "RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec --job -- cargo fmt "
    if not any(line.strip().startswith(prefix) for line in sec.group(1).splitlines()):
        violations.append(Violation(
            "R7_RCH_FAIL_CLOSED", "README.md", _line_of_offset(readme, sec.start()),
            "at least one remote validation command", "none",
        ))
    # Installation, conformance and fuzzing commands are copied independently.
    # Also catch a completely bare Cargo line, which has no 'rch exec' to match.
    for number, line in enumerate(readme.splitlines(), 1):
        command = line.strip().removeprefix("$ ")
        # A quoted example in prose can have surrounding text. Remove
        # complete, valid prefixes before looking for a second invocation.
        remainder = command.replace(prefix, "").replace(fmt_prefix, "")
        if re.match(r"cargo\s", command) or re.search(r"rch exec (?:--job )?-- cargo\b", remainder):
            violations.append(
                Violation(
                    rule_id="R7_RCH_FAIL_CLOSED",
                    file="README.md",
                    line=number,
                    expected="RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec -- cargo ...",
                    observed=command,
                )
            )
    return violations


def check_rule_8_banned_contradictions(root: Path) -> List[Violation]:
    violations: List[Violation] = []
    _, _, per_crate = scan_unsafe_ground_truth(root)
    total_sites = sum(per_crate.values())

    readme = _read_text(root / "README.md")
    if total_sites > 0:
        m = re.search(r"badge/unsafe-forbidden", readme)
        if m:
            violations.append(
                Violation(
                    rule_id="R8_BANNED_CONTRADICTIONS",
                    file="README.md",
                    line=_line_of_offset(readme, m.start()),
                    expected="accurate fenced-unsafe badge (since production unsafe sites > 0)",
                    observed=m.group(0),
                )
            )

    for stale_path in (
        "crates/fr-store/src/key_dict.rs",
        "crates/fr-store/src/skiplist.rs",
        "scripts/untracked_compiled_sources_gate.py",
    ):
        for rel in ("README.md", ".gitignore"):
            p = root / rel
            if not p.exists():
                continue
            txt = _read_text(p)
            idx = txt.find(stale_path)
            if idx != -1 and not (root / stale_path).exists():
                violations.append(
                    Violation(
                        rule_id="R8_BANNED_CONTRADICTIONS",
                        file=rel,
                        line=_line_of_offset(txt, idx),
                        expected="no reference to nonexistent source/script path",
                        observed=stale_path,
                    )
                )

    # Check GitHub Actions workflow links/instructions are absent from README.md (dsr-only policy)
    for pat in (
        r"\.github/workflows/",
        r"github\.com/[^/]+/[^/]+/actions/workflows/",
    ):
        m = re.search(pat, readme)
        if m:
            violations.append(
                Violation(
                    rule_id="R8_BANNED_CONTRADICTIONS",
                    file="README.md",
                    line=_line_of_offset(readme, m.start()),
                    expected="zero GitHub Actions references (/dsr-only policy)",
                    observed=m.group(0),
                )
            )

    # Check THREAT_MODEL.md does not list TLS for replication as an open priority mitigation
    tm = _read_text(root / "docs" / "THREAT_MODEL.md")
    prio = re.search(r"## Priority of Remaining Mitigations(.*)", tm, re.S)
    if prio:
        m = re.search(r"Add TLS support for replication", prio.group(1), re.I)
        if m:
            violations.append(
                Violation(
                    rule_id="R8_BANNED_CONTRADICTIONS",
                    file="docs/THREAT_MODEL.md",
                    line=_line_of_offset(tm, prio.start() + m.start()),
                    expected="replication TLS not listed as open priority (WONTFIX xzdbc)",
                    observed=m.group(0),
                )
            )
    return violations


def check_rule_9_scorecard_provenance(root: Path) -> List[Violation]:
    """Every newly added KEEP section (dated >= 2026-12-10) in scorecards must carry
    both an ELF SHA-256 provenance digest and an A/A null CI reference."""
    violations: List[Violation] = []
    for rel in (
        "docs/RELEASE_READINESS_SCORECARD.md",
        "docs/perf_domination_scorecard.md",
    ):
        p = root / rel
        if not p.exists():
            continue
        txt = _read_text(p)
        # Split on level-2 headings while tracking offsets
        headings = list(re.finditer(r"^##\s+(.+)$", txt, re.M))
        for idx, h in enumerate(headings):
            start = h.start()
            end = headings[idx + 1].start() if idx + 1 < len(headings) else len(txt)
            section = txt[start:end]
            date_m = re.search(r"(202[6-9]|203\d)-(\d{2})-(\d{2})", h.group(1))
            if not date_m:
                continue
            date_str = date_m.group(0)
            if date_str < "2026-12-10":
                continue
            if not re.search(r"\bKEEP\b", section):
                continue
            has_sha = bool(
                re.search(r"(?:sha256|SHA-256|ELF)[^\n]*[0-9a-f]{12,64}", section, re.I)
            )
            has_aa = bool(re.search(r"A/A\s*null", section, re.I)) and bool(
                re.search(r"\bCI\b|\[[0-9.]+,\s*[0-9.]+\]", section)
            )
            if not (has_sha and has_aa):
                missing = []
                if not has_sha:
                    missing.append("ELF SHA-256")
                if not has_aa:
                    missing.append("A/A null CI")
                violations.append(
                    Violation(
                        rule_id="R9_SCORECARD_PROVENANCE",
                        file=rel,
                        line=_line_of_offset(txt, start),
                        expected="new KEEP entry (>= 2026-12-10) carries ELF SHA-256 and A/A null CI provenance",
                        observed=f"section `{h.group(1).strip()}` missing {', '.join(missing)}",
                    )
                )
    return violations


# Specific regressions from the two 0.3.0 binaries. These prose checks
# supplement the live tests and cannot certify a new binary.
STALE_CLAIMS = {
    "acl_order": r"\bdeny[- ]first (?:precedence|acl|rule)|explicit deny\s*>\s*explicit allow",
    "cluster_bus": r"\b(?:no|without) (?:cluster bus|gossip or automatic failover)\b",
    "lua_debug": r"\b(?:supports? (?:the )?interactive lua debugger|script debug opens (?:an? )?debugger)",
    "hash_files": r"\b(?:a 7\.4-produced file loads|(?:loads?|reads?|supports?) (?:all )?redis 7\.4 (?:rdb )?files)\b",
    "active_tail": r"\b(?:protects?|repairs?|covers?) (?:every |all |the )?(?:unsealed|active) (?:incremental )?aof tails?\b",
    "saturation": r"\b(?:p|pipeline)\s*=\s*1\s+(?:saturates the server|is server[- ]saturated)\b",
    "ledger": r"\bevery (?:malformed frame|threat ?event|rejection) is (?:logged|appended|recorded)\b",
    "continuous_fuzzing": r"\b(?:fuzz targets|they) are run continuously\b",
    "repair": r"\bautomatic startup sidecar replacement remains disabled\b",
}


def capability_violations(rel: str, text: str) -> List[Violation]:
    result = []
    for number, line in enumerate(text.splitlines(), 1):
        plain = line.lower().replace("**", "").replace("`", "")
        for claim, pattern in STALE_CLAIMS.items():
            for match in re.finditer(pattern, plain):
                if re.search(r"\b(?:not|cannot|never|doesn't|can't) (?:\w+ )?$", plain[:match.start()]):
                    continue
                result.append(Violation("R10_CAPABILITY_SCOPE", rel, number,
                                        f"qualify {claim} against the tested build", line.strip()))
    return result


def check_rule_10_capability_scope(root: Path) -> List[Violation]:
    return [
        violation
        for rel in ("README.md", "docs/THREAT_MODEL.md")
        for violation in capability_violations(rel, _read_text(root / rel))
    ]


def tracked_inventory(root: Path) -> dict:
    """Count only committed src modules, including inline tests, at an identified HEAD."""
    def git(*args):
        return subprocess.check_output(
            ["git", "-C", str(root), *args], stderr=subprocess.PIPE, timeout=15,
        )

    try:
        revision = git("rev-parse", "--verify", "HEAD").decode().strip()
        names = git("ls-tree", "-rz", "--name-only", revision, "--", "crates").split(b"\0")
        paths = [os.fsdecode(p) for p in names if re.fullmatch(rb"crates/[^/]+/src/.+\.rs", p)]
        if not paths:
            return {"status": "unverified", "reason": "no tracked Rust source modules"}
        lines = sum(git("show", f"{revision}:{path}").count(b"\n") for path in paths)
        return dict(status="measured", revision=revision, rust_src_files=len(paths),
                    rust_src_lines=lines)
    except (OSError, subprocess.SubprocessError) as error:
        return {"status": "unverified", "reason": str(error)}


ALL_CHECKS = [
    ("R1_WORKSPACE_CRATES", check_rule_1_workspace_crates),
    ("R2_UNSAFE_COUNTS", check_rule_2_unsafe_counts),
    ("R3_CARGO_PROFILES", check_rule_3_profiles),
    ("R4_BENCH_WORKLOADS", check_rule_4_bench_workloads),
    ("R5_FUZZ_TARGETS", check_rule_5_fuzz_targets),
    ("R6_CONFORMANCE_FIXTURES", check_rule_6_conformance_fixtures),
    ("R7_RCH_FAIL_CLOSED", check_rule_7_rch_fail_closed),
    ("R8_BANNED_CONTRADICTIONS", check_rule_8_banned_contradictions),
    ("R9_SCORECARD_PROVENANCE", check_rule_9_scorecard_provenance),
    ("R10_CAPABILITY_SCOPE", check_rule_10_capability_scope),
]


def run_all_checks(root: Path) -> List[Violation]:
    out: List[Violation] = []
    for _, fn in ALL_CHECKS:
        out.extend(fn(root))
    return out


def _copy_minimal_fixture_repo(src_root: Path, dst_root: Path) -> None:
    """Copy only the files inspected by doc_truth_gate into a temp directory."""
    direct_files = [
        "Cargo.toml",
        "README.md",
        "AGENTS.md",
        ".gitignore",
        "docs/THREAT_MODEL.md",
        "docs/RELEASE_READINESS_SCORECARD.md",
        "docs/perf_domination_scorecard.md",
        "fuzz/README.md",
        "crates/fr-bench/src/main.rs",
    ]
    for rel in direct_files:
        src = src_root / rel
        if src.exists():
            dst = dst_root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)

    for cargo_path in (src_root / "crates").glob("*/Cargo.toml"):
        rel = cargo_path.relative_to(src_root)
        dst = dst_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(cargo_path, dst)
        src_dir = cargo_path.parent / "src"
        if src_dir.exists():
            for rs in src_dir.rglob("*.rs"):
                r = rs.relative_to(src_root)
                d = dst_root / r
                d.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(rs, d)

    for fuzz_rs in (src_root / "fuzz" / "fuzz_targets").glob("*.rs"):
        r = fuzz_rs.relative_to(src_root)
        d = dst_root / r
        d.parent.mkdir(parents=True, exist_ok=True)
        d.write_text("// stub\n", encoding="utf-8")

    for fix in (src_root / "crates" / "fr-conformance" / "fixtures").glob("*.json"):
        r = fix.relative_to(src_root)
        d = dst_root / r
        d.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(fix, d)


def run_self_test(repo_root: Path) -> int:
    """Start with clean inputs and exercise each detection rule independently."""
    with tempfile.TemporaryDirectory(prefix="fr_doc_truth_selftest_") as td:
        base = Path(td) / "base"
        _copy_minimal_fixture_repo(repo_root, base)

        baseline_v = run_all_checks(base)
        if baseline_v:
            print(
                json.dumps(
                    {
                        "self_test_ok": False,
                        "stage": "baseline",
                        "violations": [asdict(v) for v in baseline_v],
                    },
                    indent=2,
                )
            )
            return 1

        def mutate_and_verify(rule_id: str, mutator) -> Tuple[bool, List[Violation]]:
            work = Path(td) / f"case_{rule_id}"
            shutil.copytree(base, work)
            mutator(work)
            vs = [v for v in run_all_checks(work) if v.rule_id == rule_id]
            return len(vs) > 0, vs

        def m_r1(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                _read_text(p).replace("| Crates in the workspace | 16 |", "| Crates in the workspace | 15 |"),
                encoding="utf-8",
            )

        def m_r2(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                re.sub(
                    r"(\|\s*`unsafe` sites across all \d+ crates\s*\|\s*)\d+",
                    r"\g<1>61",
                    _read_text(p),
                ),
                encoding="utf-8",
            )

        def m_r3(w: Path) -> None:
            p = w / "AGENTS.md"
            p.write_text(
                _read_text(p) + "\nThe workspace does NOT override `[profile.release]`.\n",
                encoding="utf-8",
            )

        def m_r4(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                _read_text(p).replace("issues 15 workloads", "issues 8 standard workloads"),
                encoding="utf-8",
            )

        def m_r5(w: Path) -> None:
            (w / "fuzz" / "fuzz_targets" / "fuzz_planted_new.rs").write_text(
                "// planted\n", encoding="utf-8"
            )

        def m_r6(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                _read_text(p).replace("| Conformance fixture suite files | 44 |", "| Conformance fixture suite files | 43 |"),
                encoding="utf-8",
            )

        def m_r7(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                "cargo build --release\nrch exec -- cargo fmt --check\n" + _read_text(p).replace(
                    "RCH_REQUIRE_REMOTE=1 env -u CARGO_TARGET_DIR rch exec --job -- cargo fmt --all -- --check",
                    "rch exec --job -- cargo fmt --all -- --check",
                ),
                encoding="utf-8",
            )

        def m_r8(w: Path) -> None:
            p = w / "README.md"
            p.write_text(
                _read_text(p) + "\n![bad](https://img.shields.io/badge/unsafe-forbidden-success)\n",
                encoding="utf-8",
            )

        def m_r9(w: Path) -> None:
            p = w / "docs" / "perf_domination_scorecard.md"
            p.write_text(
                _read_text(p)
                + "\n## 2026-12-11 synthetic unverified claim\n- Decision: **KEEP** (no sha or null)\n",
                encoding="utf-8",
            )

        cases = [
            ("R1_WORKSPACE_CRATES", m_r1),
            ("R2_UNSAFE_COUNTS", m_r2),
            ("R3_CARGO_PROFILES", m_r3),
            ("R4_BENCH_WORKLOADS", m_r4),
            ("R5_FUZZ_TARGETS", m_r5),
            ("R6_CONFORMANCE_FIXTURES", m_r6),
            ("R7_RCH_FAIL_CLOSED", m_r7),
            ("R8_BANNED_CONTRADICTIONS", m_r8),
            ("R9_SCORECARD_PROVENANCE", m_r9),
        ]

        results = []
        all_ok = True
        for rule_id, fn in cases:
            caught, vs = mutate_and_verify(rule_id, fn)
            if rule_id == "R7_RCH_FAIL_CLOSED":
                caught = {v.observed for v in vs} == {
                    "cargo build --release", "rch exec -- cargo fmt --check",
                    "rch exec --job -- cargo fmt --all -- --check",
                }
            if not caught:
                all_ok = False
            results.append(
                {
                    "rule_id": rule_id,
                    "planted_negative_caught": caught,
                    "violations": [asdict(v) for v in vs],
                }
            )

        # Keep the count intact. Each previously undocumented CLI mismatch
        # must fail on the table itself, including duplicate rows.
        original = _read_text(base / "README.md")
        for valid, invalid in (("integer-get", "integer_get"),
                               ("zrange-withscores", "zrange_withscores"),
                               ("lrange", "lpop")):
            broken = original.replace(f"| `{valid}` |", f"| `{invalid}` |", 1)
            (base / "README.md").write_text(broken, encoding="utf-8")
            vs = check_rule_4_bench_workloads(base)
            caught = (broken != original and len(vs) == 1 and repr(invalid) in vs[0].observed
                      and vs[0].observed.startswith("workload table:"))
            all_ok &= caught
            results.append(dict(rule_id="R4_BENCH_WORKLOADS", planted_negative_caught=caught,
                                violations=[asdict(v) for v in vs]))
        (base / "README.md").write_text(original, encoding="utf-8")

        # Plant each old claim on its own in both documents. Matching another
        # row or another rule must never count as catching the planted row.
        examples = (
            "Deny-first precedence at dispatch",
            "The cluster has no gossip or automatic failover.",
            "The server supports the interactive Lua debugger.",
            "It reads all Redis 7.4 RDB files.",
            "FEC protects every unsealed AOF tail.",
            "P=1 saturates the server.",
            "Every malformed frame is logged.",
            "Fuzz targets are run continuously.",
            "Automatic startup sidecar replacement remains disabled.",
        )
        for rel in ("README.md", "docs/THREAT_MODEL.md"):
            original = _read_text(base / rel).rstrip() + "\n"
            for example in examples:
                vs = capability_violations(rel, original + example)
                caught = (len(vs) == 1 and vs[0].observed == example
                          and vs[0].line == original.count("\n") + 1)
                all_ok &= caught
                results.append(dict(rule_id="R10_CAPABILITY_SCOPE", planted_negative_caught=caught,
                                    violations=[asdict(v) for v in vs]))
        report = {"self_test_ok": all_ok, "cases_tested": len(results), "results": results}
        print(json.dumps(report, indent=2))
        return 0 if all_ok else 1


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="FrankenRedis documentation truth gate")
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root directory",
    )
    parser.add_argument("--json-out", type=Path, default=None, help="Write JSON report to path")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run planted-negative self-tests across all rules",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test(args.root)

    violations = run_all_checks(args.root)
    report = {
        "ok": len(violations) == 0,
        "rules_checked": [rid for rid, _ in ALL_CHECKS],
        "committed_inventory": tracked_inventory(args.root),
        "violation_count": len(violations),
        "violations": [asdict(v) for v in violations],
    }
    encoded = json.dumps(report, indent=2)
    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)
    return 0 if not violations else 1


if __name__ == "__main__":
    sys.exit(main())
