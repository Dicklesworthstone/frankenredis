//! Explicit startup verification and recovery of authenticated persistence files.
//!
//! These preflights do not load a dataset or enable recovery in ordinary readers.
//! They authenticate existing generation records, restore only protected primary
//! bytes that differ from their committed generation, and leave semantic replay
//! to the caller. A repair is atomic per file: if a later multipart member fails,
//! earlier repairs and their committed receipts remain on disk for inspection.

use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io,
    path::{Path, PathBuf},
};

pub use fr_fec::InPlaceRecoveryProof;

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
    let bytes = fs::read(manifest_path).map_err(|error| {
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
    let primary = File::open(path)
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
    let bytes = fs::read(path)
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
        let directory = directory("repeated");
        let manifest = directory.join("appendonly.aof.manifest");
        let tail = directory.join("tail.payload");
        let original = aof(b"10");
        protect(&tail, &original);
        fs::write(&tail, aof(b"90")).unwrap();
        fs::write(
            &manifest,
            b"file tail.payload seq 1 type i\nfile tail.payload seq 2 type i\n",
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
}
