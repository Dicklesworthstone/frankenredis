//! Offline, format-validated repair before server configuration or network startup.

use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "use frankenredis --repair-rdb <PATH> or frankenredis --repair-aof <PATH>; offline repair must be used alone";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairFormat {
    Rdb,
    Aof,
}

#[derive(Debug, PartialEq, Eq)]
struct RepairCommand {
    format: RepairFormat,
    path: PathBuf,
}

impl RepairCommand {
    fn execute(self, now_unix_ms: u64) -> Result<String, String> {
        let proof = match self.format {
            RepairFormat::Rdb => {
                fr_persist::recover_rdb_file_in_place_verified(&self.path, now_unix_ms)
            }
            RepairFormat::Aof => {
                fr_persist::recover_aof_artifact_in_place_verified(&self.path, now_unix_ms)
            }
        }
        .map_err(|error| format!("offline repair of {} failed: {error}", self.path.display()))?;

        // Keep the persisted receipt's schema and publication state intact. A
        // successful wrapper has completed both data and receipt publication.
        serde_json::to_string_pretty(&proof).map_err(|error| {
            format!(
                "repair of {} completed and its receipt is saved at {}, but JSON output failed: {error}",
                self.path.display(),
                proof.proof_path
            )
        })
    }
}

fn parse(args: &[OsString]) -> Result<Option<RepairCommand>, String> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    let format = if first == "--repair-rdb" {
        RepairFormat::Rdb
    } else if first == "--repair-aof" {
        RepairFormat::Aof
    } else {
        // Only the leading option selects offline mode. A later argument may
        // be a password or configuration value that happens to match a flag.
        return Ok(None);
    };
    if args.len() != 2 || args[1].is_empty() || args[1].as_encoded_bytes().starts_with(b"-") {
        return Err(format!(
            "{USAGE}; prefix a filename beginning with '-' with './'"
        ));
    }
    Ok(Some(RepairCommand {
        format,
        path: PathBuf::from(&args[1]),
    }))
}

/// Handle a standalone repair command, or leave ordinary server arguments to
/// the existing parser. Arguments exclude the executable name. No Runtime or
/// listener is created here, and no redis.conf directives are read or applied.
pub(crate) fn run(args: &[OsString], now_unix_ms: u64) -> Option<Result<String, String>> {
    match parse(args) {
        Ok(Some(command)) => Some(command.execute(now_unix_ms)),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fr_persist::{AofBase, AofRecord, RdbEntry, RdbValue};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(|value| OsString::from(*value)).collect()
    }

    fn scratch(label: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let sequence = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fr_server_offline_repair_{label}_{}_{unique}_{sequence}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).expect("create retained test scratch");
        dir
    }

    fn run_repair(flag: &str, path: &Path) -> Result<String, String> {
        run(
            &[OsString::from(flag), path.as_os_str().to_os_string()],
            2_000,
        )
        .expect("repair mode selected")
    }

    fn assert_no_recovery_publication(dir: &Path) {
        for entry in std::fs::read_dir(dir).expect("read scratch") {
            let name = entry.expect("directory entry").file_name();
            let name = name.to_string_lossy();
            assert!(!name.contains(".corrupt."), "{name}");
            assert!(!name.contains(".recovery-proof."), "{name}");
        }
    }

    fn assert_committed_repair(flag: &str, path: &Path, original: &[u8]) {
        let damaged = b"damaged primary retained for forensics";
        std::fs::write(path, damaged).expect("damage primary");
        let json = run_repair(flag, path).expect("validated repair");
        let receipt: serde_json::Value = serde_json::from_str(&json).expect("JSON receipt");
        assert_eq!(
            receipt["schema_version"],
            "frankenredis_fec_in_place_recovery/v2"
        );
        assert_eq!(receipt["publication_state"], "committed");
        assert_eq!(receipt["primary_generation_verified"], true);
        assert_eq!(std::fs::read(path).expect("repaired primary"), original);
        let backup = receipt["preserved_corrupt_primary_path"]
            .as_str()
            .expect("backup path");
        assert_eq!(std::fs::read(backup).expect("forensic backup"), damaged);
        let saved = std::fs::read(
            receipt["proof_path"]
                .as_str()
                .expect("persisted receipt path"),
        )
        .expect("read persisted receipt");
        let saved: serde_json::Value =
            serde_json::from_slice(&saved).expect("persisted JSON receipt");
        assert_eq!(saved, receipt);
    }

    #[test]
    fn ordinary_server_options_and_flag_shaped_values_do_not_select_repair() {
        for values in [
            vec![],
            vec!["--port", "6380"],
            vec!["--masterauth", "--repair-rdb"],
            vec!["--config", "--repair-aof"],
        ] {
            assert!(run(&args(&values), 0).is_none(), "{values:?}");
        }
    }

    #[test]
    fn repair_requires_one_path_and_excludes_server_configuration() {
        for flag in ["--repair-rdb", "--repair-aof"] {
            let command = parse(&args(&[flag, "data/dump with spaces.rdb"]))
                .expect("parse")
                .expect("repair");
            assert_eq!(command.path, PathBuf::from("data/dump with spaces.rdb"));
            assert_eq!(
                command.format,
                if flag == "--repair-rdb" {
                    RepairFormat::Rdb
                } else {
                    RepairFormat::Aof
                }
            );
            for values in [
                vec![flag],
                vec![flag, ""],
                vec![flag, "--help"],
                vec![flag, "dump.rdb", "--port", "6380"],
                vec![flag, "dump.rdb", "--repair-aof", "appendonly.aof"],
                vec![flag, "dump.rdb", "--config", "redis.conf"],
            ] {
                let error = run(&args(&values), 0)
                    .expect("repair mode")
                    .expect_err("reject combined or incomplete invocation");
                assert!(
                    error.contains("offline repair must be used alone"),
                    "{error}"
                );
            }
        }
        assert!(parse(&args(&["--repair-rdb", "./-dump.rdb"])).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn repair_parser_preserves_non_utf8_path_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let path = OsString::from_vec(b"dump-\xff.rdb".to_vec());
        let command = parse(&[OsString::from("--repair-rdb"), path.clone()])
            .expect("parse")
            .expect("repair");
        assert_eq!(command.path.into_os_string(), path);
    }

    #[test]
    fn rdb_dispatch_repairs_a_snapshot_and_prints_its_committed_receipt() {
        let dir = scratch("rdb");
        let path = dir.join("dump.rdb");
        let entries = vec![RdbEntry {
            db: 3,
            key: b"important".to_vec(),
            value: RdbValue::String(b"preserved".to_vec()),
            expire_ms: Some(50_000),
        }];
        fr_persist::write_rdb_file_with_sidecar(&path, &entries, &[], 1_000)
            .expect("write snapshot and sidecar");
        let original = std::fs::read(&path).expect("original snapshot");
        assert_committed_repair("--repair-rdb", &path, &original);
        let (recovered, _) =
            fr_persist::decode_rdb(&std::fs::read(&path).expect("repaired snapshot"))
                .expect("decode repaired snapshot");
        assert_eq!(recovered, entries);
    }

    #[test]
    fn aof_dispatch_repairs_manifest_rdb_base_and_resp_base() {
        let dir = scratch("multipart");
        let rdb = fr_persist::encode_rdb(&[], &[]);
        let resp = fr_persist::encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
        }]);
        for (name, base, base_name) in [
            ("rdb", AofBase::Rdb(&rdb), "rdb.1.base.rdb"),
            ("resp", AofBase::Resp(&resp), "resp.1.base.aof"),
        ] {
            fr_persist::write_aof_manifest_dir_with_sidecar(&dir, name, 1, base, &[], 1_000)
                .expect("write multipart generation");
            for path in [dir.join(base_name), dir.join(format!("{name}.manifest"))] {
                let original = std::fs::read(&path).expect("original artifact");
                assert_committed_repair("--repair-aof", &path, &original);
            }
        }
    }

    #[test]
    fn aof_dispatch_repairs_a_complete_incremental_stream() {
        let dir = scratch("incremental");
        let path = dir.join("appendonly.1.incr.aof");
        let original = fr_persist::encode_aof_stream(&[
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
            },
            AofRecord {
                argv: vec![b"EXEC".to_vec()],
            },
        ]);
        // This byte writer also creates authenticated sidecars for non-RDB
        // artifacts; the repair dispatcher must choose their format validator.
        fr_persist::write_rdb_bytes_with_sidecar(&path, &original, 1_000)
            .expect("write authenticated incremental stream");
        assert_committed_repair("--repair-aof", &path, &original);
    }

    #[test]
    fn authenticated_but_invalid_payloads_never_replace_the_primary() {
        let unfinished_transaction = fr_persist::encode_aof_stream(&[AofRecord {
            argv: vec![b"MULTI".to_vec()],
        }]);
        let rdb_preamble = fr_persist::encode_rdb(&[], &[]);
        for (flag, name, invalid) in [
            ("--repair-rdb", "dump.rdb", b"not an RDB".as_slice()),
            (
                "--repair-aof",
                "appendonly.aof",
                unfinished_transaction.as_slice(),
            ),
            (
                "--repair-aof",
                "appendonly.1.incr.aof",
                rdb_preamble.as_slice(),
            ),
            (
                "--repair-aof",
                "appendonly.manifest",
                b"invalid manifest\n".as_slice(),
            ),
        ] {
            let dir = scratch("invalid");
            let path = dir.join(name);
            // The raw writer intentionally accepts arbitrary bytes. These
            // valid authenticated sidecars must fail application validation,
            // rather than being accepted merely because their hashes match.
            fr_persist::write_rdb_bytes_with_sidecar(&path, invalid, 1_000)
                .expect("write authenticated invalid payload");
            assert!(dir.join(format!("{name}.generation.json")).is_file());
            let damaged = b"existing corrupt primary must remain untouched";
            std::fs::write(&path, damaged).expect("damage primary");
            let error = run_repair(flag, &path).expect_err("reject invalid recovered format");
            assert!(error.contains("failed decode verification"), "{error}");
            assert_eq!(std::fs::read(&path).expect("unchanged primary"), damaged);
            assert_no_recovery_publication(&dir);
        }
    }

    #[test]
    fn missing_or_unauthorized_artifacts_return_actionable_errors() {
        let dir = scratch("missing");
        let missing = dir.join("missing.rdb");
        let error = run_repair("--repair-rdb", &missing).expect_err("missing primary");
        assert!(error.contains("missing primary artifact"), "{error}");
        assert!(!missing.exists());
        assert_no_recovery_publication(&dir);

        let unbound = dir.join("unbound.rdb");
        let original = fr_persist::encode_rdb(&[], &[]);
        std::fs::write(&unbound, &original).expect("write unversioned primary");
        let error = run_repair("--repair-rdb", &unbound).expect_err("missing generation authority");
        assert!(error.contains("offline repair of"), "{error}");
        assert_eq!(
            std::fs::read(&unbound).expect("untouched primary"),
            original
        );
        assert_no_recovery_publication(&dir);

        let error = run_repair("--repair-aof", &dir.join("unsupported.rdb"))
            .expect_err("unsupported AOF artifact");
        assert!(error.contains("unsupported AOF recovery target"), "{error}");
    }
}
