//! Explicit startup verification and recovery of authenticated persistence files.
//!
//! These preflights do not load a dataset or enable recovery in ordinary readers.
//! They authenticate existing generation records, restore only protected primary
//! bytes that differ from their committed generation, and leave semantic replay
//! to the caller. A repair is atomic per file: if a later multipart member fails,
//! earlier repairs and their committed receipts remain on disk for inspection.

use std::{
    collections::BTreeSet,
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
};

use fr_config::SensitiveFile::Persistence;
pub use fr_fec::{InPlaceRecoveryProof, sha256_hex as artifact_sha256_hex};

use crate::{AofManifestFileType, PersistError, decode_aof_for_recovery, decode_rdb_prefix};

#[derive(Clone, Copy, Debug)]
enum ArtifactKind {
    Rdb,
    Manifest,
    AofBase,
    AofIncremental,
}

/// Verify a configured RDB before the ordinary loader runs.
///
/// Missing unprotected files retain first-start behavior. An existing generation
/// record makes a missing, linked, or nonregular primary an error, even when
/// recovery was disabled for that generation. No auth key or recovery authority
/// is created by this operation.
pub fn recover_rdb_for_startup(
    path: &Path,
    now_unix_ms: u64,
) -> Result<Vec<InPlaceRecoveryProof>, String> {
    recover_single_for_startup(path, ArtifactKind::Rdb, now_unix_ms)
}

/// Verify a legacy RESP or RDB-preamble AOF before replay and EOF truncation.
///
/// A protected stream is compared with its authenticated digest even when its
/// altered bytes would still parse. Recovered candidates must be complete;
/// aof-load-truncated is applied only by the subsequent ordinary loader.
pub fn recover_aof_file_for_startup(
    path: &Path,
    now_unix_ms: u64,
) -> Result<Vec<InPlaceRecoveryProof>, String> {
    recover_aof_file_if_present_for_startup(path, now_unix_ms).map(Option::unwrap_or_default)
}

/// Like [`recover_aof_file_for_startup`], returning `Ok(None)` only when `path`
/// is absent and unprotected so startup callers can check a legacy fallback.
/// Missing protected primaries still fail closed with `Err(...)`.
pub fn recover_aof_file_if_present_for_startup(
    path: &Path,
    now_unix_ms: u64,
) -> Result<Option<Vec<InPlaceRecoveryProof>>, String> {
    let (present, repaired) = preflight_artifact(
        path,
        ArtifactKind::AofBase,
        false,
        now_unix_ms,
        &mut BTreeSet::new(),
    )?;
    Ok(present.then(|| repaired.into_iter().collect()))
}

/// Verify the manifest first, then only its active base and ordered incrementals.
///
/// Roles come from the manifest, so imported filenames need no special suffix.
/// History entries and unrelated directory artifacts are never recovered. There
/// is at most one decode attempt per artifact, with no retry of a failing load.
/// Missing unprotected manifests return no repairs; missing referenced members
/// and missing protected manifests always fail without resurrecting a file.
pub fn recover_aof_manifest_for_startup(
    manifest_path: &Path,
    now_unix_ms: u64,
) -> Result<Vec<InPlaceRecoveryProof>, String> {
    recover_aof_manifest_if_present_for_startup(manifest_path, now_unix_ms)
        .map(Option::unwrap_or_default)
}

/// Like [`recover_aof_manifest_for_startup`], returning `Ok(None)` only when
/// `manifest_path` is absent and unprotected so callers can distinguish a
/// multipart generation from a legacy single-file AOF. Missing protected
/// manifests still fail closed with `Err(...)`.
pub fn recover_aof_manifest_if_present_for_startup(
    manifest_path: &Path,
    now_unix_ms: u64,
) -> Result<Option<Vec<InPlaceRecoveryProof>>, String> {
    let mut attempted = BTreeSet::new();
    let (present, repaired) = preflight_artifact(
        manifest_path,
        ArtifactKind::Manifest,
        false,
        now_unix_ms,
        &mut attempted,
    )?;
    let mut recoveries: Vec<_> = repaired.into_iter().collect();
    if !present {
        return Ok(None);
    }

    // Parse only after any authenticated manifest repair. Never use references
    // from damaged primary bytes or infer a generation from orphan sidecars.
    let bytes = Persistence.read(manifest_path).map_err(|error| {
        with_completed_recoveries(
            format!(
                "read startup AOF manifest {}: {error}",
                manifest_path.display()
            ),
            &recoveries,
        )
    })?;
    let manifest = std::str::from_utf8(&bytes)
        .map_err(|_| PersistError::InvalidFrame)
        .and_then(crate::parse_aof_manifest)
        .map_err(|error| {
            with_completed_recoveries(
                format!(
                    "parse startup AOF manifest {}: {error:?}",
                    manifest_path.display()
                ),
                &recoveries,
            )
        })?;
    let directory = artifact_parent(manifest_path);
    for entry in manifest.replay_entries() {
        let kind = match entry.file_type {
            AofManifestFileType::Base => ArtifactKind::AofBase,
            AofManifestFileType::Incremental => ArtifactKind::AofIncremental,
            AofManifestFileType::History => continue,
        };
        let path = directory.join(&entry.file_name);
        let (_, repaired) = preflight_artifact(&path, kind, true, now_unix_ms, &mut attempted)
            .map_err(|error| with_completed_recoveries(error, &recoveries))?;
        recoveries.extend(repaired);
    }
    Ok(Some(recoveries))
}

fn recover_single_for_startup(
    path: &Path,
    kind: ArtifactKind,
    now_unix_ms: u64,
) -> Result<Vec<InPlaceRecoveryProof>, String> {
    let (_, repaired) = preflight_artifact(path, kind, false, now_unix_ms, &mut BTreeSet::new())?;
    Ok(repaired.into_iter().collect())
}

fn artifact_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn optional_metadata(path: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "inspect startup artifact {}: {error}",
            path.display()
        )),
    }
}

fn preflight_artifact(
    path: &Path,
    kind: ArtifactKind,
    required: bool,
    now_unix_ms: u64,
    attempted: &mut BTreeSet<PathBuf>,
) -> Result<(bool, Option<InPlaceRecoveryProof>), String> {
    let generation_path = fr_fec::generation_path(path);
    let protected = match optional_metadata(&generation_path)? {
        Some(metadata) => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(format!(
                    "startup generation record {} is not a regular file",
                    generation_path.display()
                ));
            }
            true
        }
        None => false,
    };
    let Some(mut named) = optional_metadata(path)? else {
        if protected || required {
            return Err(format!(
                "missing primary artifact {}; startup recovery will not resurrect it",
                path.display()
            ));
        }
        return Ok((false, None));
    };
    if named.file_type().is_symlink() {
        if protected {
            return Err(format!(
                "protected primary artifact {} is a symlink; refusing startup recovery",
                path.display()
            ));
        }
        // Preserve ordinary readers' support for valid unprotected links while
        // keeping dangling links distinct from a genuinely absent first start.
        named = fs::metadata(path)
            .map_err(|error| format!("inspect startup primary link {}: {error}", path.display()))?;
    }
    if !named.is_file() {
        return Err(format!(
            "startup primary artifact {} is not a regular file",
            path.display()
        ));
    }
    if !protected {
        return Ok((true, None));
    }

    // An active append writer retains this same guard. Never inspect or repair
    // protected bytes while another participating writer owns their generation.
    let guard = fr_fec::ArtifactGenerationGuard::acquire(path)?;
    let auth_key = fr_fec::load_existing_generation_auth_key(artifact_parent(path))?;
    let generation = fr_fec::read_authenticated_generation_record(path, &auth_key)?;
    if !generation.fec_enabled {
        // Append revocation intentionally leaves the old snapshot hash in a
        // disabled record. It cannot be used to judge a growing incremental.
        return Ok((true, None));
    }
    let primary = Persistence
        .open(path)
        .map_err(|error| format!("open startup primary {}: {error}", path.display()))?;
    let opened = primary
        .metadata()
        .map_err(|error| format!("inspect startup primary handle {}: {error}", path.display()))?;
    ensure_primary_unchanged(path, &named, &opened)?;
    let (length, hash) = fr_fec::sha256_reader(primary)
        .map_err(|error| format!("hash startup primary {}: {error}", path.display()))?;
    let after = fs::symlink_metadata(path)
        .map_err(|error| format!("recheck startup primary {}: {error}", path.display()))?;
    ensure_primary_unchanged(path, &opened, &after)?;
    if length != opened.len() {
        return Err(format!(
            "primary artifact {} changed during startup verification",
            path.display()
        ));
    }
    if length == generation.primary_len && hash == generation.primary_sha256 {
        // A healthy committed primary does not depend on auxiliary files being
        // present or readable: sidecar publication remains best effort.
        return Ok((true, None));
    }
    if !attempted.insert(path.to_path_buf()) {
        return Err(format!(
            "primary artifact {} changed again after its startup recovery attempt",
            path.display()
        ));
    }

    // The verified recovery operation owns its own guard. Recheck the exact
    // authenticated record inside its validation callback, under that guard,
    // so a publication during this handoff cannot silently change our target.
    drop(guard);
    let proof = fr_fec::recover_sidecar_in_place_with_validation(
        path,
        Some(&auth_key),
        now_unix_ms,
        |candidate| {
            if fr_fec::read_authenticated_generation_record(path, &auth_key)? != generation {
                return Err(format!(
                    "primary generation {} changed during startup verification",
                    path.display()
                ));
            }
            validate_candidate(candidate, kind)
        },
    )?;
    Ok((true, Some(proof)))
}

fn ensure_primary_unchanged(
    path: &Path,
    expected: &Metadata,
    observed: &Metadata,
) -> Result<(), String> {
    let changed = !observed.is_file()
        || observed.file_type().is_symlink()
        || expected.len() != observed.len()
        || expected.modified().ok() != observed.modified().ok();
    #[cfg(unix)]
    let changed = {
        use std::os::unix::fs::MetadataExt;
        changed || expected.dev() != observed.dev() || expected.ino() != observed.ino()
    };
    if changed {
        return Err(format!(
            "primary artifact {} changed during startup verification",
            path.display()
        ));
    }
    Ok(())
}

fn validate_candidate(path: &Path, kind: ArtifactKind) -> Result<(), String> {
    let bytes = Persistence
        .read(path)
        .map_err(|error| format!("read staged startup recovery {}: {error}", path.display()))?;
    let validation = match kind {
        ArtifactKind::Rdb => decode_rdb_prefix(&bytes).and_then(|decoded| {
            if decoded.consumed == bytes.len() {
                Ok(())
            } else {
                Err(PersistError::InvalidFrame)
            }
        }),
        ArtifactKind::Manifest => std::str::from_utf8(&bytes)
            .map_err(|_| PersistError::InvalidFrame)
            .and_then(crate::parse_aof_manifest)
            .map(|_| ()),
        ArtifactKind::AofBase => decode_aof_for_recovery(&bytes, false, true).map(|_| ()),
        ArtifactKind::AofIncremental => decode_aof_for_recovery(&bytes, false, false).map(|_| ()),
    };
    validation.map_err(|error| {
        format!(
            "staged startup recovery {} failed complete {kind:?} format validation: {error:?}",
            path.display()
        )
    })
}

fn with_completed_recoveries(error: String, recoveries: &[InPlaceRecoveryProof]) -> String {
    if recoveries.is_empty() {
        return error;
    }
    let receipts = recoveries
        .iter()
        .map(|proof| format!("{} (receipt {})", proof.source_artifact, proof.proof_path))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{error}; earlier startup repairs remain committed: {receipts}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AofRecord, RdbEntry, RdbValue};
    use fr_fec::InPlaceRecoveryPublicationState;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn directory(label: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "fr_startup_recovery_{label}_{}_{}_{}",
            std::process::id(),
            nonce,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn aof(value: &[u8]) -> Vec<u8> {
        crate::encode_aof_stream(&[AofRecord {
            argv: vec![b"SET".to_vec(), b"counter".to_vec(), value.to_vec()],
        }])
    }

    fn rdb() -> Vec<u8> {
        crate::encode_rdb(
            &[RdbEntry {
                db: 0,
                key: b"snapshot".to_vec(),
                value: RdbValue::String(b"original".to_vec()),
                expire_ms: None,
            }],
            &[],
        )
    }

    fn protect(path: &Path, bytes: &[u8]) -> Vec<u8> {
        fs::write(path, bytes).unwrap();
        let key = fr_fec::load_or_create_generation_auth_key(artifact_parent(path)).unwrap();
        fr_fec::write_generation_bound_sidecar(path, "state", 8, 512, None, &key, 1).unwrap();
        key
    }

    fn receipt_count(directory: &Path) -> usize {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".recovery-proof."))
            .count()
    }

    #[test]
    fn startup_recovers_valid_resp_corruption_and_is_idempotent() {
        let directory = directory("valid_resp");
        let path = directory.join("appendonly.aof");
        let original = aof(b"10");
        let damaged = aof(b"90");
        protect(&path, &original);
        fs::write(&path, &damaged).unwrap();
        assert!(crate::read_aof_file_for_replay(&path, false).is_ok());

        let proofs = recover_aof_file_for_startup(&path, 2).unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(
            proofs[0].publication_state,
            InPlaceRecoveryPublicationState::Committed
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            fs::read(&proofs[0].preserved_corrupt_primary_path).unwrap(),
            damaged
        );
        assert!(Path::new(&proofs[0].proof_path).is_file());
        assert!(recover_aof_file_for_startup(&path, 3).unwrap().is_empty());
        assert_eq!(receipt_count(&directory), 1);
    }

    #[test]
    fn startup_current_primary_does_not_require_auxiliary_sidecars() {
        let directory = directory("healthy");
        let path = directory.join("dump.rdb");
        let original = rdb();
        protect(&path, &original);
        let (envelope, symbols) = fr_fec::sidecar_paths(&path);
        fs::rename(&envelope, directory.join("retained-envelope")).unwrap();
        fs::rename(&symbols, directory.join("retained-symbols")).unwrap();
        assert!(recover_rdb_for_startup(&path, 2).unwrap().is_empty());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!envelope.exists());
        assert!(!symbols.exists());
        assert_eq!(receipt_count(&directory), 0);
    }

    #[test]
    fn startup_skips_disabled_generation_hashes_and_leaves_unprotected_errors_to_loader() {
        let directory = directory("disabled");
        let path = directory.join("tail.aof");
        let original = aof(b"10");
        let key = protect(&path, &original);
        let guard = fr_fec::ArtifactGenerationGuard::acquire(&path).unwrap();
        guard
            .commit_primary_generation(
                &fr_fec::sha256_hex(&original),
                original.len() as u64,
                false,
                &key,
                2,
            )
            .unwrap();
        drop(guard);
        let appended = aof(b"newer");
        fs::write(&path, &appended).unwrap();
        assert!(recover_aof_file_for_startup(&path, 3).unwrap().is_empty());
        assert_eq!(fs::read(&path).unwrap(), appended);

        let unprotected = directory.join("unprotected.rdb");
        fs::write(&unprotected, b"invalid RDB").unwrap();
        assert!(recover_rdb_for_startup(&unprotected, 3).unwrap().is_empty());
        assert!(crate::read_rdb_file(&unprotected).is_err());
        assert!(!fr_fec::generation_path(&unprotected).exists());
        assert_eq!(receipt_count(&directory), 0);
    }

    #[test]
    fn startup_rejects_untrusted_authority_without_rebinding_it() {
        let directory = directory("tampered");
        let path = directory.join("appendonly.aof");
        protect(&path, &aof(b"10"));
        let damaged = aof(b"90");
        fs::write(&path, &damaged).unwrap();
        let record = fr_fec::read_generation_record(&path).unwrap();
        let original_record = fs::read_to_string(fr_fec::generation_path(&path)).unwrap();
        let tampered =
            original_record.replace(&record.primary_sha256, &fr_fec::sha256_hex(&damaged));
        assert_ne!(tampered, original_record);
        fs::write(fr_fec::generation_path(&path), &tampered).unwrap();
        assert!(recover_aof_file_for_startup(&path, 2).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert_eq!(
            fs::read(fr_fec::generation_path(&path)).unwrap(),
            tampered.as_bytes()
        );
        assert_eq!(receipt_count(&directory), 0);
    }

    #[test]
    fn startup_rejects_another_artifacts_authenticated_authority_even_when_disabled() {
        for disabled in [false, true] {
            let directory = directory("cross_artifact");
            let donor = directory.join("other.aof");
            let target = directory.join("appendonly.aof");
            let donor_bytes = aof(b"10");
            let target_bytes = aof(b"90");
            let key = protect(&donor, &donor_bytes);
            fs::write(&target, &target_bytes).unwrap();
            if disabled {
                fr_fec::commit_primary_generation(
                    &donor,
                    &fr_fec::sha256_hex(&donor_bytes),
                    donor_bytes.len() as u64,
                    false,
                    &key,
                    2,
                )
                .unwrap();
            }
            let (source_envelope, source_symbols) = fr_fec::sidecar_paths(&donor);
            let (target_envelope, target_symbols) = fr_fec::sidecar_paths(&target);
            for (source, destination) in [
                (
                    fr_fec::generation_path(&donor),
                    fr_fec::generation_path(&target),
                ),
                (source_envelope, target_envelope),
                (source_symbols, target_symbols),
            ] {
                fs::copy(source, destination).unwrap();
            }
            let authority = fs::read(fr_fec::generation_path(&target)).unwrap();

            let error = recover_aof_file_for_startup(&target, 3).unwrap_err();

            assert!(error.contains("cross-artifact authority"), "{error}");
            assert_eq!(fs::read(&target).unwrap(), target_bytes);
            assert_eq!(fs::read(&donor).unwrap(), donor_bytes);
            assert_eq!(
                fs::read(fr_fec::generation_path(&target)).unwrap(),
                authority
            );
            assert_eq!(receipt_count(&directory), 0);
        }
    }

    #[test]
    fn startup_missing_protected_roots_are_never_resurrected() {
        type Preflight = fn(&Path, u64) -> Result<Vec<InPlaceRecoveryProof>, String>;
        for (name, bytes, preflight) in [
            ("dump.rdb", rdb(), recover_rdb_for_startup as Preflight),
            (
                "appendonly.aof",
                aof(b"10"),
                recover_aof_file_for_startup as Preflight,
            ),
            (
                "appendonly.aof.manifest",
                b"file missing.aof seq 1 type i\n".to_vec(),
                recover_aof_manifest_for_startup as Preflight,
            ),
        ] {
            let directory = directory("missing");
            let path = directory.join(name);
            assert!(preflight(&path, 0).unwrap().is_empty());
            protect(&path, &bytes);
            let retained = directory.join("retained-primary");
            fs::rename(&path, &retained).unwrap();
            let error = preflight(&path, 2).unwrap_err();
            assert!(error.contains("missing primary artifact"), "{error}");
            assert!(!path.exists());
            assert_eq!(fs::read(retained).unwrap(), bytes);
            assert_eq!(receipt_count(&directory), 0);
        }
    }

    #[test]
    fn startup_multipart_repairs_only_active_members_using_manifest_roles() {
        let directory = directory("multipart");
        let manifest = directory.join("appendonly.aof.manifest");
        let base = directory.join("base.payload");
        let tail = directory.join("tail.payload");
        let history = directory.join("history.payload");
        let base_bytes = rdb();
        let tail_bytes = aof(b"10");
        let manifest_bytes = b"file history.payload seq 1 type h\nfile base.payload seq 2 type b\nfile tail.payload seq 3 type i\n";
        protect(&base, &base_bytes);
        protect(&tail, &tail_bytes);
        protect(&history, &aof(b"history"));
        protect(&manifest, manifest_bytes);
        fs::write(&base, b"damaged base").unwrap();
        fs::write(&tail, aof(b"90")).unwrap();
        fs::write(&history, b"history stays untouched").unwrap();
        fs::write(
            &manifest,
            b"file missing.payload seq 2 type b\nfile tail.payload seq 3 type i\n",
        )
        .unwrap();

        let proofs = recover_aof_manifest_for_startup(&manifest, 2).unwrap();
        assert_eq!(proofs.len(), 3);
        assert_eq!(proofs[0].source_artifact, manifest.to_string_lossy());
        assert_eq!(proofs[1].source_artifact, base.to_string_lossy());
        assert_eq!(proofs[2].source_artifact, tail.to_string_lossy());
        assert!(proofs.iter().all(|proof| {
            proof.publication_state == InPlaceRecoveryPublicationState::Committed
        }));
        assert_eq!(fs::read(&manifest).unwrap(), manifest_bytes);
        assert_eq!(fs::read(&base).unwrap(), base_bytes);
        assert_eq!(fs::read(&tail).unwrap(), tail_bytes);
        assert_eq!(fs::read(&history).unwrap(), b"history stays untouched");
        let loaded = crate::read_aof_manifest_dir(&manifest).unwrap();
        assert_eq!(loaded.base_rdb_entries.len(), 1);
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.records[0].argv[2], b"10");
        assert!(
            recover_aof_manifest_for_startup(&manifest, 3)
                .unwrap()
                .is_empty()
        );
        assert_eq!(receipt_count(&directory), 3);
    }

    #[test]
    fn startup_recovered_incrementals_never_accept_rdb_or_incomplete_transactions() {
        let unfinished = crate::encode_aof_stream(&[
            AofRecord {
                argv: vec![b"MULTI".to_vec()],
            },
            AofRecord {
                argv: vec![b"SET".to_vec(), b"key".to_vec(), b"value".to_vec()],
            },
        ]);
        for invalid in [rdb(), unfinished] {
            let directory = directory("invalid_candidate");
            let manifest = directory.join("appendonly.aof.manifest");
            let tail = directory.join("custom.payload");
            fs::write(&manifest, b"file custom.payload seq 1 type i\n").unwrap();
            protect(&tail, &invalid);
            let damaged = b"damaged current incremental";
            fs::write(&tail, damaged).unwrap();
            let error = recover_aof_manifest_for_startup(&manifest, 2).unwrap_err();
            assert!(error.contains("format validation"), "{error}");
            assert_eq!(fs::read(&tail).unwrap(), damaged);
            assert_eq!(receipt_count(&directory), 0);
        }
    }

    #[test]
    fn startup_recovery_rejects_corrupt_retained_quicklist_before_publication() {
        type Preflight = fn(&Path, u64) -> Result<Vec<InPlaceRecoveryProof>, String>;
        for (name, preflight, append_tail) in [
            ("dump.rdb", recover_rdb_for_startup as Preflight, false),
            (
                "appendonly.aof",
                recover_aof_file_for_startup as Preflight,
                true,
            ),
        ] {
            let directory = directory("invalid_quicklist_candidate");
            let path = directory.join(name);
            let mut node =
                crate::encode_listpack_strings_blob(&[b"value"]).expect("valid listpack fixture");
            // The outer RDB CRC is generated after corrupting the node count.
            // An authenticated generation and a valid CRC must not bypass the
            // embedded data-structure validation before recovery publication.
            node[4..6].copy_from_slice(&2u16.to_le_bytes());
            let mut invalid = crate::encode_rdb(
                &[RdbEntry {
                    db: 0,
                    key: b"list".to_vec(),
                    value: RdbValue::ListQuicklist2Packed(vec![node]),
                    expire_ms: None,
                }],
                &[],
            );
            if append_tail {
                invalid.extend_from_slice(&aof(b"10"));
            }
            protect(&path, &invalid);
            let authority = fs::read(fr_fec::generation_path(&path)).unwrap();
            let damaged = b"damaged current artifact";
            fs::write(&path, damaged).unwrap();

            let error = preflight(&path, 2).unwrap_err();

            assert!(error.contains("format validation"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), damaged);
            assert_eq!(fs::read(fr_fec::generation_path(&path)).unwrap(), authority);
            assert_eq!(receipt_count(&directory), 0);
        }
    }

    #[test]
    fn startup_later_failure_discloses_retained_earlier_repairs() {
        let directory = directory("partial");
        let manifest = directory.join("appendonly.aof.manifest");
        let base = directory.join("base.payload");
        let tail = directory.join("tail.payload");
        let original = rdb();
        protect(&base, &original);
        protect(&tail, &aof(b"10"));
        fs::write(
            &manifest,
            b"file base.payload seq 1 type b\nfile tail.payload seq 2 type i\n",
        )
        .unwrap();
        fs::write(&base, b"broken base").unwrap();
        fs::rename(&tail, directory.join("retained-tail")).unwrap();

        let error = recover_aof_manifest_for_startup(&manifest, 2).unwrap_err();
        assert!(error.contains("missing primary artifact"), "{error}");
        assert!(
            error.contains("earlier startup repairs remain committed"),
            "{error}"
        );
        assert!(error.contains(".recovery-proof."), "{error}");
        assert!(error.contains(base.to_str().unwrap()), "{error}");
        assert_eq!(fs::read(&base).unwrap(), original);
        assert!(!tail.exists());
        assert_eq!(receipt_count(&directory), 1);
    }

    #[test]
    fn startup_refuses_an_active_generation_writer() {
        let directory = directory("busy");
        let path = directory.join("appendonly.aof");
        protect(&path, &aof(b"10"));
        let damaged = aof(b"90");
        fs::write(&path, &damaged).unwrap();
        let guard = fr_fec::ArtifactGenerationGuard::acquire(&path).unwrap();
        let error = recover_aof_file_for_startup(&path, 2).unwrap_err();
        assert!(error.contains("busy"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), damaged);
        assert_eq!(receipt_count(&directory), 0);
        drop(guard);
    }

    #[test]
    fn startup_repeated_manifest_references_do_not_repeat_repair() {
        // Duplicate active replay entries are rejected by manifest parsing before
        // any member repair runs, preventing double replay of non-idempotent AOFs.
        let duplicate_dir = directory("repeated-active");
        let duplicate_manifest = duplicate_dir.join("appendonly.aof.manifest");
        let duplicate_tail = duplicate_dir.join("tail.payload");
        let original = aof(b"10");
        let damaged = aof(b"90");
        protect(&duplicate_tail, &original);
        fs::write(&duplicate_tail, &damaged).unwrap();
        fs::write(
            &duplicate_manifest,
            b"file tail.payload seq 1 type i\nfile tail.payload seq 2 type i\n",
        )
        .unwrap();
        let err = recover_aof_manifest_for_startup(&duplicate_manifest, 2)
            .expect_err("duplicate active replay filenames must fail closed");
        assert!(err.contains("duplicate replay file"), "{err}");
        assert_eq!(fs::read(&duplicate_tail).unwrap(), damaged);
        assert_eq!(receipt_count(&duplicate_dir), 0);

        // Superseded history referencing the same filename is ignored while the
        // active entry is repaired exactly once.
        let directory = directory("repeated-history-and-active");
        let manifest = directory.join("appendonly.aof.manifest");
        let tail = directory.join("tail.payload");
        protect(&tail, &original);
        fs::write(&tail, &damaged).unwrap();
        fs::write(
            &manifest,
            b"file tail.payload seq 1 type h\nfile tail.payload seq 2 type i\n",
        )
        .unwrap();
        let proofs = recover_aof_manifest_for_startup(&manifest, 2).unwrap();
        assert_eq!(proofs.len(), 1);
        assert_eq!(fs::read(&tail).unwrap(), original);
        assert_eq!(receipt_count(&directory), 1);
    }

    #[cfg(unix)]
    #[test]
    fn startup_refuses_protected_symlinks_and_dangling_unprotected_manifests() {
        let directory = directory("links");
        let path = directory.join("dump.rdb");
        let original = rdb();
        protect(&path, &original);
        let retained = directory.join("retained-primary");
        fs::rename(&path, &retained).unwrap();
        std::os::unix::fs::symlink(&retained, &path).unwrap();
        let error = recover_rdb_for_startup(&path, 2).unwrap_err();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(fs::read(retained).unwrap(), original);

        let manifest = directory.join("appendonly.aof.manifest");
        std::os::unix::fs::symlink(directory.join("absent"), &manifest).unwrap();
        assert!(recover_aof_manifest_for_startup(&manifest, 2).is_err());
        assert_eq!(receipt_count(&directory), 0);
    }

    #[test]
    fn rolling_segmented_aof_raptorq_v2_recovery_and_unsealed_active_fail_closed() {
        use std::io::Write;

        let directory = directory("rolling-segmented-aof-v2");
        let basename = "appendonly.aof";
        let base_rdb = rdb();
        let initial_records = vec![AofRecord {
            argv: vec![b"SET".to_vec(), b"seg1_a".to_vec(), b"alpha".to_vec()],
        }];
        crate::write_aof_manifest_dir_with_sidecar(
            &directory,
            basename,
            1,
            crate::AofBase::Rdb(&base_rdb),
            &initial_records,
            100,
        )
        .expect("write initial manifest with sidecars");

        // Append more commands to seq 1 via AofAppendSession, then release lock and rotate.
        let incr1_path = directory.join(format!("{basename}.1.incr.aof"));
        let incr1_len = fs::metadata(&incr1_path).expect("meta incr1").len();
        {
            let mut session =
                crate::AofAppendSession::open(&incr1_path, incr1_len).expect("open incr1");
            let more = crate::encode_aof_stream(&[AofRecord {
                argv: vec![b"SET".to_vec(), b"seg1_b".to_vec(), b"beta".to_vec()],
            }]);
            session.file_mut().write_all(&more).expect("append incr1");
            session.file().sync_all().expect("sync incr1");
        }

        let gen2 = crate::rotate_aof_incremental_with_sidecar(&directory, basename, 2, true, 200)
            .expect("rotate to seq 2 and seal seq 1");
        assert_eq!(gen2.sequence, 2);
        let (incr1_env_path, _) = fr_fec::sidecar_paths(&incr1_path);
        assert!(
            incr1_env_path.is_file(),
            "rotating with sidecars must seal previous incremental segment"
        );
        let incr1_env = fr_fec::envelope_from_json(
            &fs::read_to_string(&incr1_env_path).expect("read incr1 envelope"),
        )
        .expect("parse incr1 envelope");
        assert_eq!(
            incr1_env.codec_id.as_deref(),
            Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
        );

        // Append to seq 2 and rotate to seq 3 so seq 2 is also sealed.
        let incr2_path = gen2.incremental_path();
        {
            let mut session = crate::AofAppendSession::open(&incr2_path, 0).expect("open incr2");
            let rec2 = crate::encode_aof_stream(&[AofRecord {
                argv: vec![b"SET".to_vec(), b"seg2_c".to_vec(), b"gamma".to_vec()],
            }]);
            session.file_mut().write_all(&rec2).expect("append incr2");
            session.file().sync_all().expect("sync incr2");
        }
        let gen3 = crate::rotate_aof_incremental_with_sidecar(&directory, basename, 3, true, 300)
            .expect("rotate to seq 3 and seal seq 2");
        assert_eq!(gen3.sequence, 3);
        let (incr2_env_path, _) = fr_fec::sidecar_paths(&incr2_path);
        let incr2_env = fr_fec::envelope_from_json(
            &fs::read_to_string(&incr2_env_path).expect("read incr2 envelope"),
        )
        .expect("parse incr2 envelope");
        assert_eq!(
            incr2_env.codec_id.as_deref(),
            Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
        );

        // Append to active tail seq 3 and seal it cleanly (as on graceful shutdown).
        let incr3_path = gen3.incremental_path();
        {
            let mut session = crate::AofAppendSession::open(&incr3_path, 0).expect("open incr3");
            let rec3 = crate::encode_aof_stream(&[AofRecord {
                argv: vec![b"SET".to_vec(), b"seg3_d".to_vec(), b"delta".to_vec()],
            }]);
            session.file_mut().write_all(&rec3).expect("append incr3");
            session.file().sync_all().expect("sync incr3");
        }
        assert!(
            crate::seal_incremental_aof_with_sidecar(&incr3_path, 350).expect("seal tail incr3"),
            "non-empty tail incremental must be sealed"
        );

        // Snapshot originals, then corrupt base RDB, sealed seq 1, and sealed seq 2 simultaneously.
        let manifest_path = directory.join(format!("{basename}.manifest"));
        let base_path = directory.join(format!("{basename}.1.base.rdb"));
        let orig_base = fs::read(&base_path).expect("read base");
        let orig_incr1 = fs::read(&incr1_path).expect("read incr1");
        let orig_incr2 = fs::read(&incr2_path).expect("read incr2");
        let orig_incr3 = fs::read(&incr3_path).expect("read incr3");

        let mut bad_base = orig_base.clone();
        bad_base[0] ^= 0xff;
        fs::write(&base_path, &bad_base).expect("corrupt base");

        let mut bad_incr1 = orig_incr1.clone();
        bad_incr1[4] ^= 0xff;
        fs::write(&incr1_path, &bad_incr1).expect("corrupt incr1");

        let mut bad_incr2 = orig_incr2.clone();
        bad_incr2[2] ^= 0xff;
        fs::write(&incr2_path, &bad_incr2).expect("corrupt incr2");

        let proofs =
            recover_aof_manifest_for_startup(&manifest_path, 400).expect("recover all 3 files");
        assert_eq!(proofs.len(), 3, "expected repairs for base + incr1 + incr2");
        for proof in &proofs {
            assert_eq!(
                proof.publication_state,
                fr_fec::InPlaceRecoveryPublicationState::Committed
            );
            assert_eq!(proof.codec_id, fr_fec::CODEC_ID_RAPTORQ_2_RFC6330);
            assert!(Path::new(&proof.preserved_corrupt_primary_path).is_file());
            assert!(Path::new(&proof.proof_path).is_file());
        }
        assert_eq!(fs::read(&base_path).expect("repaired base"), orig_base);
        assert_eq!(fs::read(&incr1_path).expect("repaired incr1"), orig_incr1);
        assert_eq!(fs::read(&incr2_path).expect("repaired incr2"), orig_incr2);
        assert_eq!(fs::read(&incr3_path).expect("intact incr3"), orig_incr3);

        let replayed = crate::read_aof_manifest_dir(&manifest_path).expect("replay repaired AOF");
        assert_eq!(replayed.records.len(), 4);
        assert_eq!(replayed.records[0].argv[1], b"seg1_a");
        assert_eq!(replayed.records[1].argv[1], b"seg1_b");
        assert_eq!(replayed.records[2].argv[1], b"seg2_c");
        assert_eq!(replayed.records[3].argv[1], b"seg3_d");

        // Negative test: reopen seq 3 for live append (which atomically revokes fec_enabled),
        // write a record, simulate crash (no seal), then corrupt seq 3 -> startup preflight
        // must NOT silently roll back to the pre-append generation; ordinary AOF load fails closed.
        let incr3_len = fs::metadata(&incr3_path).expect("meta incr3").len();
        {
            let mut session =
                crate::AofAppendSession::open(&incr3_path, incr3_len).expect("reopen incr3");
            let rec4 = crate::encode_aof_stream(&[AofRecord {
                argv: vec![b"SET".to_vec(), b"seg3_live".to_vec(), b"unsealed".to_vec()],
            }]);
            session.file_mut().write_all(&rec4).expect("append live");
            session.file().sync_all().expect("sync live");
        }
        let unsealed_corrupt = b"***CORRUPT_UNSEALED_ACTIVE_AOF***";
        fs::write(&incr3_path, unsealed_corrupt).expect("corrupt unsealed active incr3");
        let after_crash_proofs = recover_aof_manifest_for_startup(&manifest_path, 500)
            .expect("preflight must skip disabled/unsealed active tail without silent rollback");
        assert!(
            after_crash_proofs.is_empty(),
            "must not roll back unsealed active incremental"
        );
        assert_eq!(
            fs::read(&incr3_path).expect("unsealed bytes preserved"),
            unsealed_corrupt
        );
        assert!(
            crate::read_aof_manifest_dir(&manifest_path).is_err(),
            "ordinary AOF replay must fail closed on corrupted unsealed active incremental"
        );
    }
}
