//! Tests for fr-fec sidecar filesystem operations, symbol streams, and gate verification.

use fr_fec::{
    ScrubOutcome, deserialize_symbol_stream, read_sidecar, scrub_sidecar, serialize_symbol_stream,
    verify_sidecar_gate, write_sidecar,
};
use std::fs;
use std::path::PathBuf;

const NOW: u64 = 1_788_700_000_000;

fn setup_temp_artifact(name: &str, content: &[u8]) -> PathBuf {
    let tmp_dir = std::env::temp_dir().join(format!("fr_fec_test_{}", std::process::id()));
    let _ = fs::create_dir_all(&tmp_dir);
    let file_path = tmp_dir.join(name);
    fs::write(&file_path, content).expect("write test artifact");
    file_path
}

#[test]
fn sidecar_write_read_scrub_roundtrip() {
    let content = b"{\"benchmark\": \"set\", \"ops_sec\": 123456.78, \"p99_us\": 42.0}\n";
    let artifact = setup_temp_artifact("baseline_test.json", content);

    // 1. Write sidecar
    let (env, env_path, sym_path) =
        write_sidecar(&artifact, "benchmark", 4, 128, NOW).expect("write sidecar");
    assert!(env_path.exists());
    assert!(sym_path.exists());
    assert_eq!(env.raptorq.repair_symbols, 4);

    // 2. Read sidecar
    let (read_env, symbols) = read_sidecar(&artifact).expect("read sidecar");
    assert_eq!(read_env.source_hash, env.source_hash);
    assert_eq!(symbols.len(), (read_env.raptorq.k + 4) as usize);

    // 3. Scrub intact sidecar
    let outcome = scrub_sidecar(&artifact, NOW + 1_000).expect("scrub intact");
    assert!(matches!(outcome, ScrubOutcome::Clean));

    // 4. Verify gate passes
    verify_sidecar_gate(&artifact, NOW + 2_000).expect("gate check passes");

    // 5. Corrupt one symbol in the symbols file
    let mut sym_bytes = fs::read(&sym_path).expect("read symbols");
    // Flip bytes in the middle of a symbol payload
    let mid = sym_bytes.len() / 2;
    sym_bytes[mid] ^= 0xFF;
    fs::write(&sym_path, &sym_bytes).expect("write corrupted symbols");

    // 6. Scrub should detect corruption and recover
    let outcome2 = scrub_sidecar(&artifact, NOW + 3_000).expect("scrub after damage");
    assert!(matches!(outcome2, ScrubOutcome::Recovered { .. }));
    if let ScrubOutcome::Recovered { source, proof } = outcome2 {
        assert_eq!(source, content);
        assert!(proof.reason.contains("hash-damaged") || proof.reason.contains("missing"));
    }

    // 7. Envelope on disk should now record the proof and "recovered" status
    let (recheck_env, _) = read_sidecar(&artifact).expect("read after recovery");
    assert_eq!(recheck_env.scrub.status, "recovered");
    assert_eq!(recheck_env.decode_proofs.len(), 1);
    assert_eq!(recheck_env.scrub.last_ok_unix_ms, NOW + 3_000);
    assert_eq!(
        fs::read(&artifact).expect("read unchanged primary"),
        content
    );

    // 8. Gate still passes because it recovered
    verify_sidecar_gate(&artifact, NOW + 4_000).expect("gate passes after recovery");
}

#[test]
fn scrub_rejects_primary_tampering_without_overwriting_evidence() {
    let content = b"{\"snapshot\": \"primary_v1\", \"checksum\": 999}\n";
    let artifact = setup_temp_artifact("primary_tamper_test.json", content);

    let (env, env_path, sym_path) =
        write_sidecar(&artifact, "snapshot", 4, 64, NOW).expect("write sidecar");
    assert!(env_path.exists());
    assert!(sym_path.exists());

    // Verify backward-compatible deserialization when source_hash is omitted from JSON.
    let legacy_json = serde_json::json!({
        "schema_version": "frankenredis_fec_envelope/v1",
        "artifact_id": "legacy.rdb",
        "artifact_type": "snapshot",
        "padding": 22,
        "symbol_size": 64,
        "oti": [0, 0, 0, 42, 0, 0, 0, 64, 1, 0, 1, 8],
        "raptorq": {
            "k": 1,
            "repair_symbols": 4,
            "overhead_ratio": 4.0,
            "symbol_hashes": []
        },
        "scrub": {
            "last_ok_unix_ms": NOW,
            "status": "ok"
        },
        "decode_proofs": []
    })
    .to_string();
    let legacy_env: fr_fec::FecSidecarEnvelope = fr_fec::envelope_from_json(&legacy_json)
        .expect("deserialize legacy envelope without source_hash");
    assert!(legacy_env.source_hash.is_empty());

    // Tamper with the primary file on disk while leaving .symbols completely intact.
    let tampered = b"{\"snapshot\": \"TAMPERED!\", \"checksum\": 000}\n";
    fs::write(&artifact, tampered).expect("write tampered primary");

    let corrupt_path = fr_fec::corrupt_backup_path(&artifact);
    fs::write(&corrupt_path, b"retained forensic evidence").expect("write existing backup");
    let before = sidecar_bytes(&artifact);

    let outcome = scrub_sidecar(&artifact, NOW + 5_000).expect("scrub tampered primary");
    match outcome {
        ScrubOutcome::Failed { reason } => {
            assert!(reason.contains("refusing to replace"), "{reason}");
        }
        other => panic!("expected Failed outcome, got {other:?}"),
    }

    assert_eq!(fs::read(&artifact).expect("read primary"), tampered);
    assert_eq!(
        fs::read(&corrupt_path).expect("read original backup"),
        b"retained forensic evidence"
    );
    assert_eq!(sidecar_bytes(&artifact), before);
    let (recheck_env, _) = read_sidecar(&artifact).expect("read unchanged envelope");
    assert_eq!(recheck_env.source_hash, env.source_hash);
}

#[test]
fn symbol_stream_serialization_roundtrip() {
    let content = b"Some test data for symbol stream serialization testing";
    let artifact = setup_temp_artifact("stream_test.bin", content);

    let (_env, _, _) = write_sidecar(&artifact, "test", 4, 32, NOW).expect("write sidecar");
    let (_, symbols) = read_sidecar(&artifact).expect("read sidecar");

    let stream = serialize_symbol_stream(&symbols);
    let deserialized = deserialize_symbol_stream(&stream).expect("deserialize stream");

    assert_eq!(symbols.len(), deserialized.len());
    for (orig, deser) in symbols.iter().zip(deserialized.iter()) {
        assert_eq!(orig.serialize(), deser.serialize());
    }
}

fn verify_tracked_artifact_sidecar_clean(path: &std::path::Path, rel: &str) {
    let (env_path, sym_path) = fr_fec::sidecar_paths(path);
    if rel.starts_with("artifacts/") && (!path.exists() || !env_path.exists() || !sym_path.exists())
    {
        // `.rchignore` excludes `artifacts/` when syncing to remote build workers.
        return;
    }
    assert!(path.exists(), "artifact missing: {}", path.display());
    let (envelope, symbols) =
        read_sidecar(path).unwrap_or_else(|err| panic!("read sidecar {}: {err}", path.display()));
    let dialect = fr_fec::describe_envelope_dialect(&envelope)
        .unwrap_or_else(|err| panic!("inspect dialect {}: {err}", path.display()));
    let outcome = fr_fec::scrub(&envelope, &symbols, NOW);
    if dialect.supported_by_this_build {
        assert!(
            matches!(outcome, ScrubOutcome::Clean),
            "expected Clean scrub for {}, got {outcome:?}",
            path.display()
        );
    } else {
        match outcome {
            ScrubOutcome::Failed { reason } => {
                assert!(
                    reason.contains("legacy-raptorq-v1"),
                    "legacy sidecar {} must fail closed naming legacy-raptorq-v1, got: {reason}",
                    path.display()
                );
            }
            other => panic!(
                "expected fail-closed ScrubOutcome::Failed for legacy sidecar {} without legacy-raptorq-v1, got {other:?}",
                path.display()
            ),
        }
    }
    let disk_bytes = fs::read(path).expect("read primary artifact");
    assert_eq!(
        fr_fec::sha256_hex(&disk_bytes),
        envelope.source_hash,
        "primary sha256 mismatch for {}",
        path.display()
    );
}

#[test]
fn reproducibility_ledgers_raptorq_sidecars_scrub_clean() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ledgers = [
        "artifacts/evidence/LEDGER_CONTRACT.md",
        "artifacts/optimization/campaign-20260725-cc/ledger_resurrection.json",
        "artifacts/optimization/cod-pass49-borrowed-set-v2-20260606T2353Z/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/cod-perf-20260604-8yfmt-zero-copy-argv/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/cod-perf-20260605-ds9o7/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/frankenredis-9mh3o/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/frankenredis-incr-floor/20260724T0100Z/PENDING_LEDGER_ENTRY.md",
        "artifacts/optimization/frankenredis-ptqye/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/frankenredis-vlis9/20260722T1810Z/PENDING_LEDGER_ENTRIES.md",
        "artifacts/optimization/icywolf-perf-20260603-pass23-lazy-entry-digest/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/icywolf-perf-20260603-pass24-write-interest/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/icywolf-perf-20260603-pass25-rss-sampling/ISOMORPHISM_PROOF.md",
        "artifacts/optimization/ISOMORPHISM_PROOF_ROUND1.md",
        "artifacts/optimization/ISOMORPHISM_PROOF_ROUND2.md",
        "artifacts/optimization/phase2c-gate/decision_ledger_sample.txt",
        "artifacts/optimization/throughput-gap/ISOMORPHISM_PROOF_LAZY_DIGEST.md",
    ];

    for rel in ledgers {
        let path = repo_root.join(rel);
        verify_tracked_artifact_sidecar_clean(&path, rel);
    }
}

#[test]
fn release_grade_state_artifacts_raptorq_sidecars_scrub_clean() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let state_artifacts = [
        "crates/fr-persist/tests/golden/stream_type21_vendored_redis_724.dump",
        "artifacts/optimization/codex-fv18u-rdb-capacity-20260605T1620Z/baseline-golden.rdb",
        "artifacts/optimization/codex-fv18u-rdb-capacity-20260605T1620Z/candidate-golden.rdb",
        "artifacts/optimization/codex-pass15-rdb-inline-writer-20260605T1645Z/baseline-golden.rdb",
        "artifacts/optimization/codex-pass15-rdb-inline-writer-20260605T1645Z/candidate-golden.rdb",
        "artifacts/optimization/codex-pass15-rdb-inline-writer-20260605T1645Z/candidate2-golden.rdb",
        "artifacts/optimization/codex-pass17-rdb-short-record-20260605T2050Z/baseline-golden.rdb",
        "artifacts/optimization/codex-pass17-rdb-short-record-20260605T2050Z/candidate-golden.rdb",
        "artifacts/optimization/codex-pass18-rdb-sorted-input-20260605T2100Z/baseline-sorted-golden.rdb",
        "artifacts/optimization/codex-pass18-rdb-sorted-input-20260605T2100Z/baseline-unsorted-multidb-golden.rdb",
        "artifacts/optimization/codex-pass18-rdb-sorted-input-20260605T2100Z/candidate-sorted-golden.rdb",
        "artifacts/optimization/codex-pass18-rdb-sorted-input-20260605T2100Z/candidate-unsorted-multidb-golden.rdb",
        "artifacts/optimization/coralox-47bzu/pass204/baseline-golden-restored.dump",
        "artifacts/optimization/coralox-47bzu/pass204/baseline-golden-source.dump",
        "artifacts/optimization/coralox-47bzu/pass204/candidate-golden-restored.dump",
        "artifacts/optimization/coralox-47bzu/pass204/candidate-golden-source.dump",
        "artifacts/optimization/coralox-qbs5q/pass202/baseline-golden-restored.dump",
        "artifacts/optimization/coralox-qbs5q/pass202/baseline-golden-source.dump",
        "artifacts/optimization/coralox-qbs5q/pass202/candidate-golden-restored.dump",
        "artifacts/optimization/coralox-qbs5q/pass202/candidate-golden-source.dump",
        "artifacts/optimization/icywolf-perf-20260605-pass49-rdb-streaming-crc/baseline-golden.rdb",
        "artifacts/optimization/icywolf-perf-20260605-pass49-rdb-streaming-crc/candidate-golden.rdb",
    ];

    for rel in state_artifacts {
        let path = repo_root.join(rel);
        verify_tracked_artifact_sidecar_clean(&path, rel);
    }
}

#[test]
fn short_symbol_payload_ids_return_errors() {
    for len in 0..4 {
        assert!(
            fr_fec::deserialize_symbol(&[0_u8; 4][..len]).is_err(),
            "{len}-byte packet must not reach RaptorQ's payload ID parser"
        );
    }
}

#[test]
fn malformed_symbol_stream_counts_lengths_and_trailing_bytes_return_errors() {
    assert!(deserialize_symbol_stream(&u32::MAX.to_le_bytes()).is_err());
    assert!(
        deserialize_symbol_stream(&0_u32.to_le_bytes())
            .expect("empty stream")
            .is_empty()
    );

    let mut short_packet = 1_u32.to_le_bytes().to_vec();
    short_packet.extend_from_slice(&3_u32.to_le_bytes());
    short_packet.extend_from_slice(&[0; 3]);
    assert!(deserialize_symbol_stream(&short_packet).is_err());

    let mut invalid_length = 1_u32.to_le_bytes().to_vec();
    invalid_length.extend_from_slice(&u32::MAX.to_le_bytes());
    invalid_length.extend_from_slice(&[0; 4]);
    assert!(deserialize_symbol_stream(&invalid_length).is_err());

    let encoded = fr_fec::encode_artifact("stream", "fixture", b"stream validation", 4, 64, NOW)
        .expect("encode");
    let original = serialize_symbol_stream(&encoded.symbols);
    assert_eq!(
        deserialize_symbol_stream(&original).expect("valid stream"),
        encoded.symbols
    );
    let mut trailing = original.clone();
    trailing.push(0);
    assert!(deserialize_symbol_stream(&trailing).is_err());

    let mut missing_packet = original;
    let claimed_count = u32::try_from(encoded.symbols.len() + 1).expect("packet count");
    missing_packet[..4].copy_from_slice(&claimed_count.to_le_bytes());
    assert!(deserialize_symbol_stream(&missing_packet).is_err());
}

fn sidecar_bytes(artifact: &std::path::Path) -> (Vec<u8>, Vec<u8>) {
    let (envelope_path, symbols_path) = fr_fec::sidecar_paths(artifact);
    (
        fs::read(envelope_path).expect("read envelope bytes"),
        fs::read(symbols_path).expect("read symbol bytes"),
    )
}

#[test]
fn gate_verification_is_read_only_for_intact_and_recoverable_sidecars() {
    let content = b"gate verification must preserve the artifact and its evidence";
    for legacy in [false, true] {
        for missing_source in [false, true] {
            let name = format!("gate_read_only_{legacy}_{missing_source}.bin");
            let artifact = setup_temp_artifact(&name, content);
            let (mut envelope, envelope_path, symbols_path) =
                write_sidecar(&artifact, "test", 4, 128, NOW).expect("write sidecar");
            if legacy {
                envelope.source_hash.clear();
                fs::write(&envelope_path, fr_fec::envelope_to_json(&envelope))
                    .expect("write legacy envelope");
            }
            if missing_source {
                let (_, mut symbols) = read_sidecar(&artifact).expect("read symbols");
                symbols.remove(0);
                fs::write(&symbols_path, serialize_symbol_stream(&symbols))
                    .expect("write surviving repair symbols");
            }
            let before = sidecar_bytes(&artifact);

            verify_sidecar_gate(&artifact, NOW + 1_000).expect("verified source matches primary");

            assert_eq!(fs::read(&artifact).expect("read primary"), content);
            assert_eq!(
                sidecar_bytes(&artifact),
                before,
                "verification wrote evidence"
            );
        }
    }
}

#[test]
fn gate_rejects_stale_sidecars_without_replacing_newer_primary_or_backup() {
    let old_content = b"original artifact generation";
    let new_content = b"newer committed artifact generation";
    for legacy in [false, true] {
        for missing_source in [false, true] {
            let name = format!("gate_stale_{legacy}_{missing_source}.bin");
            let artifact = setup_temp_artifact(&name, old_content);
            let (mut envelope, envelope_path, symbols_path) =
                write_sidecar(&artifact, "test", 4, 128, NOW).expect("write sidecar");
            if legacy {
                envelope.source_hash.clear();
                fs::write(&envelope_path, fr_fec::envelope_to_json(&envelope))
                    .expect("write legacy envelope");
            }
            if missing_source {
                let (_, mut symbols) = read_sidecar(&artifact).expect("read symbols");
                symbols.remove(0);
                fs::write(&symbols_path, serialize_symbol_stream(&symbols))
                    .expect("write surviving repair symbols");
            }
            fs::write(&artifact, new_content).expect("commit newer primary");
            let backup = fr_fec::corrupt_backup_path(&artifact);
            fs::write(&backup, b"previous forensic backup").expect("write existing backup");
            let before = sidecar_bytes(&artifact);

            let error = verify_sidecar_gate(&artifact, NOW + 1_000).unwrap_err();

            assert!(error.contains("primary artifact does not match"), "{error}");
            let outcome = scrub_sidecar(&artifact, NOW + 1_000).expect("scrub stale sidecar");
            assert!(
                matches!(outcome, ScrubOutcome::Failed { .. }),
                "stale sidecar unexpectedly accepted: {outcome:?}"
            );
            assert_eq!(
                fs::read(&artifact).expect("read newer primary"),
                new_content
            );
            assert_eq!(
                fs::read(&backup).expect("read original forensic backup"),
                b"previous forensic backup"
            );
            assert_eq!(sidecar_bytes(&artifact), before);
        }
    }
}

#[test]
fn gate_rejects_missing_and_unreadable_primaries_without_recreating_them() {
    for unreadable in [false, true] {
        for missing_source in [false, true] {
            let name = format!("gate_absent_{unreadable}_{missing_source}.bin");
            let artifact = setup_temp_artifact(&name, b"must not recreate this primary");
            let (_, _, symbols_path) =
                write_sidecar(&artifact, "test", 4, 128, NOW).expect("write sidecar");
            if missing_source {
                let (_, mut symbols) = read_sidecar(&artifact).expect("read symbols");
                symbols.remove(0);
                fs::write(&symbols_path, serialize_symbol_stream(&symbols))
                    .expect("write surviving repair symbols");
            }
            let saved_primary = artifact.with_extension("saved");
            fs::rename(&artifact, &saved_primary).expect("move primary out of the way");
            if unreadable {
                fs::create_dir(&artifact).expect("replace primary with a directory");
            }
            let before = sidecar_bytes(&artifact);

            let error = verify_sidecar_gate(&artifact, NOW + 1_000).unwrap_err();

            assert!(error.contains("read primary artifact"), "{error}");
            let error = scrub_sidecar(&artifact, NOW + 1_000).unwrap_err();
            assert!(error.contains("read primary artifact"), "{error}");
            if unreadable {
                assert!(artifact.is_dir());
            } else {
                assert!(!artifact.exists());
            }
            assert_eq!(
                fs::read(&saved_primary).expect("read retained primary"),
                b"must not recreate this primary"
            );
            assert_eq!(sidecar_bytes(&artifact), before);
        }
    }
}

#[test]
fn gate_rejects_undecodable_sidecars_without_writing_files() {
    let content = b"a valid primary cannot compensate for an undecodable sidecar";
    let artifact = setup_temp_artifact("gate_undecodable.bin", content);
    let (_, _, symbols_path) =
        write_sidecar(&artifact, "test", 4, 128, NOW).expect("write sidecar");
    fs::write(&symbols_path, serialize_symbol_stream(&[])).expect("empty symbol stream");
    let before = sidecar_bytes(&artifact);

    assert!(verify_sidecar_gate(&artifact, NOW + 1_000).is_err());
    assert!(matches!(
        scrub_sidecar(&artifact, NOW + 1_000).expect("scrub undecodable sidecar"),
        ScrubOutcome::Failed { .. }
    ));

    assert_eq!(fs::read(&artifact).expect("read primary"), content);
    assert_eq!(sidecar_bytes(&artifact), before);
}

#[test]
fn recovery_exports_verified_candidates_without_changing_any_original() {
    let old = b"older generation retained by the sidecar";
    let current = b"newer committed primary";
    for legacy in [false, true] {
        for damaged in [false, true] {
            for missing_primary in [false, true] {
                let name = format!("export_{legacy}_{damaged}_{missing_primary}.bin");
                let artifact = setup_temp_artifact(&name, old);
                let (mut envelope, envelope_path, symbols_path) =
                    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
                if legacy {
                    envelope.source_hash.clear();
                    fs::write(&envelope_path, fr_fec::envelope_to_json(&envelope))
                        .expect("write legacy envelope");
                }
                if damaged {
                    let (_, mut symbols) = read_sidecar(&artifact).expect("read symbols");
                    symbols.remove(0);
                    fs::write(&symbols_path, serialize_symbol_stream(&symbols))
                        .expect("retain repair symbols");
                }
                fs::write(&artifact, current).expect("commit newer primary");
                let retained = artifact.with_extension("retained");
                if missing_primary {
                    fs::rename(&artifact, &retained).expect("retain primary elsewhere");
                }
                let backup = fr_fec::corrupt_backup_path(&artifact);
                fs::write(&backup, b"earlier forensic evidence").expect("write backup");
                let before = sidecar_bytes(&artifact);
                let output = artifact.with_extension("recovery");

                let proof = fr_fec::recover_sidecar_to_directory(&artifact, &output, NOW + 1_000)
                    .expect("export recovery candidate");

                let exported = fs::read(output.join("artifact")).expect("read exported artifact");
                assert_eq!(exported, old);
                assert_eq!(proof.proof_hash, fr_fec::sha256_hex(old));
                let receipt_bytes = fs::read(output.join("proof.json")).expect("read proof");
                let receipt: serde_json::Value =
                    serde_json::from_slice(&receipt_bytes).expect("parse complete proof");
                assert_eq!(receipt["artifact_bytes"], exported.len());
                assert_eq!(receipt["artifact_hash"], fr_fec::sha256_hex(&exported));
                assert_eq!(receipt["decode_proof"]["proof_hash"], proof.proof_hash);
                assert_eq!(receipt["envelope_source_hash"], envelope.source_hash);
                assert_eq!(receipt["primary_generation_verified"], false);
                assert_eq!(sidecar_bytes(&artifact), before);
                assert_eq!(
                    fs::read(&backup).expect("read retained backup"),
                    b"earlier forensic evidence"
                );
                if missing_primary {
                    assert!(!artifact.exists());
                    assert_eq!(fs::read(&retained).expect("read retained primary"), current);
                } else {
                    assert_eq!(fs::read(&artifact).expect("read primary"), current);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let permissions = fs::metadata(&output).expect("stat bundle").permissions();
                    assert_eq!(
                        permissions.mode() & 0o077,
                        0,
                        "recovered state must not be exposed to other users"
                    );
                }
            }
        }
    }
}

#[test]
fn invalid_recovery_creates_no_bundle_and_preserves_evidence() {
    for wrong_hash in [false, true] {
        let artifact = setup_temp_artifact(
            &format!("export_invalid_{wrong_hash}.bin"),
            b"intact primary",
        );
        let (mut envelope, envelope_path, symbols_path) =
            write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
        if wrong_hash {
            envelope.source_hash = fr_fec::sha256_hex(b"unrelated source");
            fs::write(&envelope_path, fr_fec::envelope_to_json(&envelope))
                .expect("replace claimed source hash");
        } else {
            fs::write(&symbols_path, serialize_symbol_stream(&[])).expect("remove all symbols");
        }
        let before = sidecar_bytes(&artifact);
        let output = artifact.with_extension("recovery");

        assert!(fr_fec::recover_sidecar_to_directory(&artifact, &output, NOW).is_err());

        assert!(!output.exists());
        assert_eq!(
            fs::read(&artifact).expect("read primary"),
            b"intact primary"
        );
        assert_eq!(sidecar_bytes(&artifact), before);
    }
}

#[test]
fn recovery_refuses_existing_files_directories_and_in_place_destinations() {
    let artifact = setup_temp_artifact("export_existing.bin", b"original artifact");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    let file_output = artifact.with_extension("existing-file");
    fs::write(&file_output, b"existing output").expect("write existing output");
    let directory_output = artifact.with_extension("existing-directory");
    fs::create_dir(&directory_output).expect("create existing directory");
    fs::write(directory_output.join("artifact"), b"previous export")
        .expect("write previous export");
    let (envelope_path, symbols_path) = fr_fec::sidecar_paths(&artifact);
    let before = sidecar_bytes(&artifact);

    for output in [
        &file_output,
        &directory_output,
        &artifact,
        &envelope_path,
        &symbols_path,
    ] {
        assert!(
            fr_fec::recover_sidecar_to_directory(&artifact, output, NOW).is_err(),
            "must refuse {}",
            output.display()
        );
    }

    assert_eq!(
        fs::read(&file_output).expect("read output"),
        b"existing output"
    );
    assert_eq!(
        fs::read(directory_output.join("artifact")).expect("read previous export"),
        b"previous export"
    );
    assert_eq!(
        fs::read(&artifact).expect("read primary"),
        b"original artifact"
    );
    assert_eq!(sidecar_bytes(&artifact), before);
}

#[test]
fn recovery_rejects_normalized_alias_of_a_missing_primary() {
    let artifact = setup_temp_artifact("export_missing_alias.bin", b"recoverable source");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    let retained = artifact.with_extension("retained");
    fs::rename(&artifact, &retained).expect("retain primary");
    let directory = artifact.with_extension("alias-parent");
    fs::create_dir(&directory).expect("create path for parent traversal");
    let alias = directory
        .join("..")
        .join(artifact.file_name().expect("artifact name"));
    let before = sidecar_bytes(&artifact);

    let error = fr_fec::recover_sidecar_to_directory(&artifact, &alias, NOW).unwrap_err();

    assert!(error.contains("aliases"), "{error}");
    assert!(
        !artifact.exists(),
        "must not create a directory at the missing primary"
    );
    assert_eq!(
        fs::read(&retained).expect("read retained primary"),
        b"recoverable source"
    );
    assert_eq!(sidecar_bytes(&artifact), before);
}

#[cfg(unix)]
#[test]
fn recovery_rejects_symlinked_parent_aliases_and_existing_symlink_outputs() {
    use std::os::unix::fs::symlink;

    let artifact = setup_temp_artifact("export_symlink_alias.bin", b"recoverable source");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    let retained = artifact.with_extension("retained");
    fs::rename(&artifact, &retained).expect("retain primary");
    let directory_alias = artifact.with_extension("parent-link");
    symlink(
        artifact.parent().expect("artifact parent"),
        &directory_alias,
    )
    .expect("create parent symlink");
    let alias = directory_alias.join(artifact.file_name().expect("artifact name"));
    let error = fr_fec::recover_sidecar_to_directory(&artifact, alias, NOW).unwrap_err();
    assert!(error.contains("aliases"), "{error}");
    assert!(!artifact.exists());

    let existing_alias = artifact.with_extension("output-link");
    symlink(&retained, &existing_alias).expect("create output symlink");
    assert!(fr_fec::recover_sidecar_to_directory(&artifact, &existing_alias, NOW).is_err());
    assert!(
        fs::symlink_metadata(&existing_alias)
            .expect("stat symlink")
            .is_symlink()
    );
    assert_eq!(
        fs::read(&retained).expect("read retained primary"),
        b"recoverable source"
    );
}

#[test]
fn concurrent_exports_cannot_replace_an_existing_recovery_bundle() {
    let artifact = setup_temp_artifact("export_concurrent.bin", b"concurrent recovery");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    let output = artifact.with_extension("recovery");
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| fr_fec::recover_sidecar_to_directory(&artifact, &output, NOW));
        let second = scope.spawn(|| fr_fec::recover_sidecar_to_directory(&artifact, &output, NOW));
        [
            first.join().expect("first recovery"),
            second.join().expect("second recovery"),
        ]
    });

    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        fs::read(output.join("artifact")).expect("read export"),
        b"concurrent recovery"
    );
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(output.join("proof.json")).expect("read proof"))
            .expect("complete proof");
    assert_eq!(
        receipt["artifact_hash"],
        fr_fec::sha256_hex(b"concurrent recovery")
    );
}

#[test]
fn cli_recovery_requires_a_new_bundle_and_scrub_reports_mismatches() {
    let artifact = setup_temp_artifact("export_cli.bin", b"sidecar generation");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    fs::write(&artifact, b"newer primary").expect("commit newer primary");
    let before = sidecar_bytes(&artifact);

    let unsafe_form = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("recover")
        .arg(&artifact)
        .output()
        .expect("run legacy recovery syntax");
    assert!(!unsafe_form.status.success());
    assert!(String::from_utf8_lossy(&unsafe_form.stderr).contains("requires --output"));

    let scrub = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("scrub")
        .arg(&artifact)
        .output()
        .expect("run CLI scrub");
    assert!(!scrub.status.success());
    assert_eq!(sidecar_bytes(&artifact), before);

    let output = artifact.with_extension("recovery");
    let export = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args(["recover", "--output"])
        .arg(&output)
        .arg(&artifact)
        .output()
        .expect("run recovery export");
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert_eq!(
        fs::read(output.join("artifact")).expect("read export"),
        b"sidecar generation"
    );
    assert_eq!(fs::read(&artifact).expect("read primary"), b"newer primary");
    assert_eq!(sidecar_bytes(&artifact), before);
}

#[cfg(unix)]
#[test]
fn recovery_does_not_activate_a_dangling_primary_symlink() {
    use std::os::unix::fs::symlink;

    let artifact = setup_temp_artifact("export_dangling_source.bin", b"historical generation");
    write_sidecar(&artifact, "state", 4, 128, NOW).expect("write sidecar");
    let retained = artifact.with_extension("retained");
    fs::rename(&artifact, &retained).expect("retain original source");
    let output = artifact.with_extension("recovery");
    symlink(output.join("artifact"), &artifact).expect("create dangling primary link");
    let before = sidecar_bytes(&artifact);

    let error = fr_fec::recover_sidecar_to_directory(&artifact, &output, NOW).unwrap_err();

    assert!(error.contains("is a symlink"), "{error}");
    assert!(!output.exists());
    assert!(!artifact.exists(), "must not activate the dangling primary");
    assert_eq!(
        fs::read(&retained).expect("read retained source"),
        b"historical generation"
    );
    assert_eq!(sidecar_bytes(&artifact), before);
}

fn unique_gen_dir(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("fr_fec_gen_{}_{}_{label}", std::process::id(), id));
    fs::create_dir_all(&dir).expect("create gen test dir");
    dir
}

#[test]
fn hmac_sha256_matches_rfc4231_test_vectors() {
    // RFC 4231 Test Case 1: key = 0x0b * 20, data = "Hi There"
    let mac1 = fr_fec::hmac_sha256_hex(&[0x0b; 20], b"Hi There");
    assert_eq!(
        mac1,
        "hmac-sha256:b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
    let mac2 = fr_fec::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        mac2,
        "hmac-sha256:5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[test]
fn generation_bound_sidecar_roundtrip_export_and_in_place_recovery() {
    let dir = unique_gen_dir("in-place");
    let primary = dir.join("dump.rdb");
    let original = b"REDIS0011\xfe\x00authentic committed generation payload for recovery!";
    fs::write(&primary, original).expect("write primary");

    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("provision key");
    let (record, env, gen_path, env_path, sym_path) =
        fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
            .expect("write generation-bound sidecar");
    assert!(gen_path.is_file() && env_path.is_file() && sym_path.is_file());
    assert_eq!(record.generation_seq, 1);
    assert!(record.fec_enabled);
    assert_eq!(
        record.sidecar_generation_id.as_deref(),
        Some(record.generation_id.as_str())
    );
    assert_eq!(
        env.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );

    // Read-only generation-bound gate succeeds on intact primary.
    let verified = fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 10)
        .expect("verified generation gate");
    assert!(verified.symbols_file_intact);

    // Export recovery reports primary_generation_verified: true.
    let export_dir = dir.join("export-verified");
    fr_fec::recover_sidecar_to_directory(&primary, &export_dir, NOW + 20)
        .expect("export verified generation");
    let export_receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(export_dir.join("proof.json")).expect("read proof"))
            .expect("parse proof");
    assert_eq!(export_receipt["primary_generation_verified"], true);
    assert_eq!(export_receipt["generation_id"], record.generation_id);
    assert_eq!(export_receipt["generation_seq"], 1);

    // Seed an existing legacy .corrupt backup to prove in-place recovery never clobbers it.
    let legacy_backup = fr_fec::corrupt_backup_path(&primary);
    fs::write(&legacy_backup, b"existing forensic backup").expect("seed legacy backup");

    // Corrupt BOTH the primary file AND one source symbol in .symbols simultaneously!
    let corrupt_primary = b"REDIS0099\xffCORRUPTED_PRIMARY_BYTES";
    fs::write(&primary, corrupt_primary).expect("corrupt primary");
    let (_, mut packets) = read_sidecar(&primary).expect("read packets");
    packets.remove(0);
    fs::write(&sym_path, serialize_symbol_stream(&packets)).expect("drop one source symbol");

    // Read-only gate now detects primary damage without modifying anything.
    assert!(fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 30).is_err());

    // Atomic in-place recovery preserves the corrupt primary, repairs atomically, and emits proof.
    let proof = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 40)
        .expect("atomic in-place recovery");
    assert_eq!(
        proof.schema_version,
        fr_fec::IN_PLACE_RECOVERY_SCHEMA_VERSION
    );
    assert_eq!(
        proof.publication_state,
        fr_fec::InPlaceRecoveryPublicationState::Committed
    );
    assert!(proof.primary_generation_verified);
    assert_eq!(proof.generation_id, record.generation_id);
    assert_eq!(proof.generation_seq, 1);
    assert_eq!(proof.recovered_primary_sha256, fr_fec::sha256_hex(original));
    assert_eq!(
        proof.preserved_corrupt_primary_sha256,
        fr_fec::sha256_hex(corrupt_primary)
    );
    assert_eq!(fs::read(&primary).expect("read repaired primary"), original);
    assert_eq!(
        fs::read(&proof.preserved_corrupt_primary_path).expect("read preserved corrupt primary"),
        corrupt_primary
    );
    assert_eq!(
        fs::read(&legacy_backup).expect("legacy backup untouched"),
        b"existing forensic backup"
    );
    let written_proof: fr_fec::InPlaceRecoveryProof =
        serde_json::from_slice(&fs::read(&proof.proof_path).expect("read written proof"))
            .expect("parse written proof");
    assert_eq!(written_proof, proof);

    // Post-repair verification gate passes again.
    fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 50)
        .expect("gate passes after verified in-place recovery");
}

#[test]
fn authenticated_generation_rejects_a_complete_sidecar_trio_from_another_artifact() {
    for disabled in [false, true] {
        let dir = unique_gen_dir("cross-artifact-authority");
        let donor = dir.join("other.rdb");
        let target = dir.join("dump.rdb");
        let donor_bytes = b"the other database's authentic committed snapshot";
        let target_bytes = b"this database's existing bytes must never be replaced";
        let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("directory key");
        fs::write(&donor, donor_bytes).expect("write donor");
        fs::write(&target, target_bytes).expect("write target");
        fr_fec::write_generation_bound_sidecar(&donor, "state", 4, 64, None, &key, NOW)
            .expect("protect donor");
        if disabled {
            fr_fec::commit_primary_generation(
                &donor,
                &fr_fec::sha256_hex(donor_bytes),
                donor_bytes.len() as u64,
                false,
                &key,
                NOW + 1,
            )
            .expect("disable donor recovery");
        }
        let (donor_envelope, donor_symbols) = fr_fec::sidecar_paths(&donor);
        let (target_envelope, target_symbols) = fr_fec::sidecar_paths(&target);
        for (from, to) in [
            (
                fr_fec::generation_path(&donor),
                fr_fec::generation_path(&target),
            ),
            (donor_envelope, target_envelope),
            (donor_symbols, target_symbols),
        ] {
            fs::copy(from, to).expect("transplant authenticated recovery authority");
        }
        let authority_before = fs::read(fr_fec::generation_path(&target)).unwrap();
        let sidecars_before = sidecar_bytes(&target);

        for error in [
            fr_fec::read_authenticated_generation_record(&target, &key).unwrap_err(),
            fr_fec::verify_generation_binding(&target, &key).unwrap_err(),
            fr_fec::verify_generation_bound_sidecar_gate(&target, Some(&key), NOW + 2).unwrap_err(),
            fr_fec::recover_sidecar_in_place(&target, Some(&key), NOW + 2).unwrap_err(),
            fr_fec::retire_superseded_sidecar(&target, &key).unwrap_err(),
        ] {
            assert!(error.contains("cross-artifact authority"), "{error}");
        }

        assert_eq!(fs::read(&target).unwrap(), target_bytes);
        assert_eq!(fs::read(&donor).unwrap(), donor_bytes);
        assert_eq!(
            fs::read(fr_fec::generation_path(&target)).unwrap(),
            authority_before
        );
        assert_eq!(sidecar_bytes(&target), sidecars_before);
        assert!(fs::read_dir(&dir).unwrap().all(|entry| {
            let name = entry.unwrap().file_name();
            let name = name.to_string_lossy();
            !name.contains(".corrupt.") && !name.contains(".recovery-proof.")
        }));
    }
}

#[test]
fn authenticated_generation_survives_directory_relocation_and_parent_path_aliases() {
    let root = unique_gen_dir("relocated-authority");
    let original_dir = root.join("original");
    let moved_dir = root.join("moved");
    fs::create_dir(&original_dir).expect("create original directory");
    let original = original_dir.join("dump.rdb");
    let bytes = b"snapshot whose authority moves with the data directory";
    fs::write(&original, bytes).expect("write primary");
    let key = fr_fec::load_or_create_generation_auth_key(&original_dir).expect("key");
    let (record, ..) =
        fr_fec::write_generation_bound_sidecar(&original, "state", 4, 64, None, &key, NOW)
            .expect("protect original");

    fs::rename(&original_dir, &moved_dir).expect("relocate entire directory including key");
    let moved = moved_dir.join("dump.rdb");
    let dotted = moved_dir.join(".").join("dump.rdb");
    let parent_alias = moved_dir.join("..").join("moved").join("dump.rdb");
    let moved_key = fr_fec::load_existing_generation_auth_key(&moved_dir).expect("relocated key");
    assert_eq!(moved_key, key);
    for path in [&moved, &dotted, &parent_alias] {
        assert_eq!(
            fr_fec::read_authenticated_generation_record(path, &moved_key).unwrap(),
            record
        );
        fr_fec::verify_generation_bound_sidecar_gate(path, Some(&moved_key), NOW + 1)
            .expect("same basename remains authenticated after relocation");
    }

    let damaged = b"damaged relocated primary";
    fs::write(&moved, damaged).expect("damage relocated primary");
    let proof = fr_fec::recover_sidecar_in_place(&parent_alias, None, NOW + 2)
        .expect("repair using relocated authority and an equivalent parent path");
    assert_eq!(fs::read(&moved).unwrap(), bytes);
    assert_eq!(
        fs::read(&proof.preserved_corrupt_primary_path).unwrap(),
        damaged
    );
    assert_eq!(proof.generation_id, record.generation_id);
}

#[cfg(unix)]
#[test]
fn authenticated_generation_rejects_ambiguous_non_utf8_basenames() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = unique_gen_dir("non-utf8-authority");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    let lossy = dir.join("snapshot-\u{fffd}.rdb");
    fs::write(&lossy, b"valid UTF-8 basename").unwrap();
    fr_fec::write_generation_bound_sidecar(&lossy, "state", 4, 64, None, &key, NOW)
        .expect("protect unambiguous UTF-8 target");
    for byte in [0x80, 0x81] {
        let mut name = b"snapshot-".to_vec();
        name.push(byte);
        name.extend_from_slice(b".rdb");
        let path = dir.join(OsString::from_vec(name));
        let bytes = b"distinct raw filename with an ambiguous display name";
        fs::write(&path, bytes).unwrap();
        write_sidecar(&path, "state", 4, 64, NOW).expect("unversioned sidecars still work");
        let sidecars_before = sidecar_bytes(&path);
        for error in [
            fr_fec::write_generation_bound_sidecar(&path, "state", 4, 64, None, &key, NOW)
                .unwrap_err(),
            fr_fec::commit_primary_generation(
                &path,
                &fr_fec::sha256_hex(bytes),
                bytes.len() as u64,
                false,
                &key,
                NOW,
            )
            .unwrap_err(),
        ] {
            assert!(error.contains("unambiguous UTF-8 basename"), "{error}");
        }
        assert!(!fr_fec::generation_path(&path).exists());
        assert_eq!(sidecar_bytes(&path), sidecars_before);

        fs::copy(
            fr_fec::generation_path(&lossy),
            fr_fec::generation_path(&path),
        )
        .expect("transplant authority with colliding display name");
        let error = fr_fec::read_authenticated_generation_record(&path, &key).unwrap_err();
        assert!(error.contains("unambiguous UTF-8 basename"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn recovery_proof_path_exhaustion_leaves_the_corrupt_primary_unchanged() {
    let dir = unique_gen_dir("proof-path-exhaustion");
    let primary = dir.join("dump.rdb");
    let original = b"authenticated snapshot available from the sidecar";
    let corrupt = b"operator's damaged primary must not change without an audit";
    let key = [0x4b_u8; 32];
    fs::write(&primary, original).expect("write primary");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
        .expect("write sidecars");
    fs::write(&primary, corrupt).expect("damage primary");
    let before = sidecar_bytes(&primary);
    let existing = b"previous recovery proof must remain byte-for-byte intact";
    for seq in 0..1024_u32 {
        fs::write(
            dir.join(format!("dump.rdb.recovery-proof.{}.{seq}.json", NOW + 1)),
            existing,
        )
        .expect("occupy recovery proof path");
    }

    let error = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 1)
        .expect_err("all exclusive proof paths are occupied");

    assert!(
        error.contains("could not allocate recovery proof path"),
        "{error}"
    );
    assert!(error.contains("primary not replaced"), "{error}");
    assert_eq!(fs::read(&primary).expect("read unchanged primary"), corrupt);
    assert_eq!(sidecar_bytes(&primary), before);
    for seq in 0..1024_u32 {
        assert_eq!(
            fs::read(dir.join(format!("dump.rdb.recovery-proof.{}.{seq}.json", NOW + 1)))
                .expect("read existing proof"),
            existing
        );
    }
}

#[test]
#[cfg(unix)]
fn recovery_proof_reservation_preserves_files_directories_and_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = unique_gen_dir("proof-path-collisions");
    let primary = dir.join("dump.rdb");
    let original = b"authenticated primary for proof path collision checks";
    let key = [0x2a_u8; 32];
    fs::write(&primary, original).expect("write primary");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
        .expect("write sidecars");
    fs::write(&primary, b"corrupt bytes").expect("damage primary");
    let candidate = |seq| dir.join(format!("dump.rdb.recovery-proof.{}.{seq}.json", NOW + 1));
    let previous = b"previous operator audit";
    let operator_file = dir.join("operator-audit.json");
    fs::write(&operator_file, previous).expect("write operator audit");
    fs::hard_link(&operator_file, candidate(0)).expect("existing proof hard link");
    fs::create_dir(candidate(1)).expect("existing proof directory");
    fs::write(candidate(1).join("retain"), previous).expect("retain directory contents");
    symlink(&operator_file, candidate(2)).expect("existing proof symlink");

    let proof = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 1)
        .expect("reserve the first actually unused proof name");

    assert_eq!(std::path::Path::new(&proof.proof_path), candidate(3));
    assert_eq!(
        proof.publication_state,
        fr_fec::InPlaceRecoveryPublicationState::Committed
    );
    assert_eq!(fs::read(&primary).expect("read repaired primary"), original);
    assert_eq!(
        fs::read(&operator_file).expect("read operator audit"),
        previous
    );
    assert_eq!(
        fs::read(candidate(0)).expect("existing proof file"),
        previous
    );
    assert_eq!(
        fs::read(candidate(1).join("retain")).expect("existing directory"),
        previous
    );
    assert!(
        fs::symlink_metadata(candidate(2))
            .expect("existing symlink")
            .is_symlink()
    );
    assert_eq!(
        fs::metadata(&proof.proof_path)
            .expect("proof metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn generation_bound_recovery_refuses_stale_disabled_tampered_interrupted_missing_and_bad_codec() {
    // 1. Unversioned sidecar (no .generation.json) is refused for in-place recovery.
    let dir_unv = unique_gen_dir("unversioned");
    let p_unv = dir_unv.join("dump.rdb");
    fs::write(&p_unv, b"unversioned primary").expect("write");
    write_sidecar(&p_unv, "state", 4, 64, NOW).expect("unversioned sidecar");
    let key_unv = fr_fec::load_or_create_generation_auth_key(&dir_unv).expect("key");
    let err = fr_fec::recover_sidecar_in_place(&p_unv, Some(&key_unv), NOW + 1).unwrap_err();
    assert!(err.contains("read generation record"), "{err}");

    // 2. Disabled-FEC transition invalidates older sidecars and allows safe retirement.
    let dir_dis = unique_gen_dir("disabled-fec");
    let p_dis = dir_dis.join("dump.rdb");
    fs::write(&p_dis, b"gen1 bytes").expect("write gen1");
    let key_dis = fr_fec::load_or_create_generation_auth_key(&dir_dis).expect("key");
    fr_fec::write_generation_bound_sidecar(&p_dis, "state", 4, 64, None, &key_dis, NOW)
        .expect("write gen1 sidecar");
    // Cannot retire active current-generation sidecar.
    assert!(fr_fec::retire_superseded_sidecar(&p_dis, &key_dis).is_err());

    let gen2_bytes = b"gen2 committed with FEC disabled";
    fs::write(&p_dis, gen2_bytes).expect("write gen2");
    fr_fec::commit_primary_generation(
        &p_dis,
        &fr_fec::sha256_hex(gen2_bytes),
        gen2_bytes.len() as u64,
        false,
        &key_dis,
        NOW + 10,
    )
    .expect("commit disabled-FEC gen2");
    let err = fr_fec::recover_sidecar_in_place(&p_dis, Some(&key_dis), NOW + 20).unwrap_err();
    assert!(err.contains("FEC disabled"), "{err}");
    assert_eq!(fs::read(&p_dis).expect("gen2 untouched"), gen2_bytes);
    let retired = fr_fec::retire_superseded_sidecar(&p_dis, &key_dis).expect("retire superseded");
    assert!(
        retired
            .retired_envelope
            .as_ref()
            .is_some_and(|p| p.is_file())
    );
    assert!(
        retired
            .retired_symbols
            .as_ref()
            .is_some_and(|p| p.is_file())
    );
    let (active_env, active_sym) = fr_fec::sidecar_paths(&p_dis);
    assert!(!active_env.exists() && !active_sym.exists());

    // 3. Interrupted sidecar publication (Phase 1 committed, Phase 2 never finished) refuses recovery.
    let dir_int = unique_gen_dir("interrupted");
    let p_int = dir_int.join("dump.rdb");
    fs::write(&p_int, b"gen1 bytes").expect("write gen1");
    let key_int = fr_fec::load_or_create_generation_auth_key(&dir_int).expect("key");
    fr_fec::write_generation_bound_sidecar(&p_int, "state", 4, 64, None, &key_int, NOW)
        .expect("write gen1");
    let gen2_int = b"gen2 crashed before sidecar phase 2";
    fs::write(&p_int, gen2_int).expect("write gen2");
    fr_fec::commit_primary_generation(
        &p_int,
        &fr_fec::sha256_hex(gen2_int),
        gen2_int.len() as u64,
        true,
        &key_int,
        NOW + 10,
    )
    .expect("phase 1 commit");
    let err = fr_fec::recover_sidecar_in_place(&p_int, Some(&key_int), NOW + 20).unwrap_err();
    assert!(err.contains("no committed sidecar"), "{err}");

    // 4. Tampered generation record MAC is rejected.
    let dir_tamper = unique_gen_dir("tamper-mac");
    let p_tamper = dir_tamper.join("dump.rdb");
    fs::write(&p_tamper, b"authentic").expect("write");
    let key_tamper = fr_fec::load_or_create_generation_auth_key(&dir_tamper).expect("key");
    let (mut rec, _, gen_path, _, _) =
        fr_fec::write_generation_bound_sidecar(&p_tamper, "state", 4, 64, None, &key_tamper, NOW)
            .expect("write");
    rec.generation_seq = 999;
    fs::write(&gen_path, serde_json::to_vec_pretty(&rec).expect("json")).expect("tamper rec");
    let err = fr_fec::recover_sidecar_in_place(&p_tamper, Some(&key_tamper), NOW + 5).unwrap_err();
    assert!(err.contains("authentication failed"), "{err}");

    // 5. Missing primary is never resurrected in place.
    let dir_miss = unique_gen_dir("missing-primary");
    let p_miss = dir_miss.join("dump.rdb");
    fs::write(&p_miss, b"do not resurrect").expect("write");
    let key_miss = fr_fec::load_or_create_generation_auth_key(&dir_miss).expect("key");
    fr_fec::write_generation_bound_sidecar(&p_miss, "state", 4, 64, None, &key_miss, NOW)
        .expect("write");
    fs::rename(&p_miss, dir_miss.join("moved-aside.rdb")).expect("move primary");
    let err = fr_fec::recover_sidecar_in_place(&p_miss, Some(&key_miss), NOW + 5).unwrap_err();
    assert!(err.contains("missing primary artifact"), "{err}");
    assert!(!p_miss.exists());

    // 6. Unknown/future codec_id fails closed.
    let dir_codec = unique_gen_dir("bad-codec");
    let p_codec = dir_codec.join("dump.rdb");
    fs::write(&p_codec, b"codec discrimination").expect("write");
    let (mut env, env_path, _) = write_sidecar(&p_codec, "state", 4, 64, NOW).expect("sidecar");
    env.codec_id = Some("raptorq-9.9-unknown".to_string());
    fs::write(&env_path, fr_fec::envelope_to_json(&env)).expect("write future codec");
    let err = verify_sidecar_gate(&p_codec, NOW + 5).unwrap_err();
    assert!(err.contains("unsupported FEC codec_id"), "{err}");
}

#[test]
fn dual_codec_raptorq_1_8_1_and_2x_interop_and_mismatch_fail_closed() {
    // Use 25 * 128 = 3200 bytes so K = 25 != K' (RFC 6330 Table 2 extended source
    // block size), exercising the exact PayloadId ESI divergence between
    // raptorq 1.8.1 and RFC 6330-compliant raptorq 2.x.
    let payload: Vec<u8> = (0..3200u32)
        .map(|i| ((i.wrapping_mul(37) ^ (i >> 3)) & 0xff) as u8)
        .collect();

    // 0. Production encoder MUST refuse to emit legacy raptorq-1.8.1 sidecars.
    let refuse_legacy_write = fr_fec::encode_artifact_with_codec(
        "legacy-v1-refused",
        "state",
        &payload,
        6,
        128,
        NOW,
        fr_fec::FecCodec::RaptorQ1_8_1,
    )
    .expect_err("production writer must refuse legacy 1.8.1 encoding");
    assert!(
        refuse_legacy_write.contains("raptorq-1.8.1")
            && refuse_legacy_write.contains("raptorq-2.x-rfc6330"),
        "unexpected refusal message: {refuse_legacy_write}"
    );

    // 1. Legacy 1.8.1 fixture repair & cross-codec spoofing (when fixture feature is enabled).
    #[cfg(feature = "legacy-raptorq-v1-fixtures")]
    {
        let enc_v1 =
            fr_fec::encode_legacy_v1_fixture("legacy-v1-fixture", "state", &payload, 6, 128, NOW)
                .expect("encode v1 fixture");
        assert_eq!(
            enc_v1.envelope.codec_id.as_deref(),
            Some(fr_fec::CODEC_ID_RAPTORQ_1_8_1)
        );
        // Drop 3 source symbols so repair symbols MUST be used by the 1.8.1 decoder!
        let mut damaged_v1 = enc_v1.symbols.clone();
        damaged_v1.remove(0);
        damaged_v1.remove(2);
        damaged_v1.remove(4);
        let (rec_v1, proof_v1) =
            fr_fec::decode_artifact(&enc_v1.envelope, &damaged_v1, "v1 repair drill", NOW + 1)
                .expect("v1 repair must succeed");
        assert_eq!(rec_v1, payload);
        assert_eq!(proof_v1.proof_hash, fr_fec::sha256_hex(&payload));

        // Adversarial cross-codec mismatch: pairing 1.8.1 repair symbols with a 2.x codec_id
        // MUST fail closed — NEVER silently returning corrupt bytes!
        let mut spoofed_as_v2 = enc_v1.envelope.clone();
        spoofed_as_v2.codec_id = Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330.to_string());
        assert!(
            fr_fec::decode_artifact(&spoofed_as_v2, &damaged_v1, "spoofed v1->v2", NOW + 4)
                .is_err(),
            "1.8.1 repair symbols must fail closed under 2.x decoder"
        );
    }

    // 2. Default 2.x RFC 6330 encoded artifact stamps CODEC_ID_RAPTORQ_2_RFC6330 and repairs cleanly.
    let enc_v2 = fr_fec::encode_artifact("v2-default", "state", &payload, 6, 128, NOW + 2)
        .expect("encode v2");
    assert_eq!(
        enc_v2.envelope.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );
    let mut damaged_v2 = enc_v2.symbols.clone();
    damaged_v2.remove(0);
    damaged_v2.remove(2);
    damaged_v2.remove(4);
    let (rec_v2, proof_v2) =
        fr_fec::decode_artifact(&enc_v2.envelope, &damaged_v2, "v2 repair drill", NOW + 3)
            .expect("v2 repair must succeed");
    assert_eq!(rec_v2, payload);
    assert_eq!(proof_v2.proof_hash, fr_fec::sha256_hex(&payload));

    // 3. Adversarial cross-codec mismatch: pairing 2.x repair symbols with 1.8.1 or unknown
    //    codec_id MUST fail closed — regardless of whether legacy-raptorq-v1 is compiled!
    let mut spoofed_as_v1 = enc_v2.envelope.clone();
    spoofed_as_v1.codec_id = Some(fr_fec::CODEC_ID_RAPTORQ_1_8_1.to_string());
    assert!(
        fr_fec::decode_artifact(&spoofed_as_v1, &damaged_v2, "spoofed v2->v1", NOW + 5).is_err(),
        "2.x repair symbols must fail closed under 1.8.1 codec_id"
    );

    let mut unknown_codec = enc_v2.envelope.clone();
    unknown_codec.codec_id = Some("raptorq-99.0-unknown".to_string());
    assert!(
        fr_fec::decode_artifact(&unknown_codec, &damaged_v2, "unknown codec", NOW + 5).is_err(),
        "unknown codec_id must fail closed"
    );

    // 4. Generation-bound codec_id rollover & tamper rejection.
    let dir = unique_gen_dir("codec-v2-gen");
    let primary = dir.join("dump.rdb");
    fs::write(&primary, &payload).expect("write primary");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    let (mut rec, env, gen_path, _, _) = fr_fec::write_generation_bound_sidecar(
        &primary,
        "state",
        6,
        128,
        Some(1024),
        &key,
        NOW + 6,
    )
    .expect("chunked v2 generation-bound sidecar");
    assert_eq!(
        rec.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );
    assert_eq!(
        env.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );
    // Corrupt primary and recover in-place under 2.x chunked layout!
    let mut corrupted = payload.clone();
    corrupted[0] ^= 0xff;
    corrupted[2048] ^= 0xaa;
    fs::write(&primary, &corrupted).expect("corrupt primary");
    let proof = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 7)
        .expect("recover 2.x chunked primary");
    assert_eq!(proof.codec_id, fr_fec::CODEC_ID_RAPTORQ_2_RFC6330);
    assert_eq!(fs::read(&primary).expect("read repaired"), payload);

    // Tampering generation record codec_id without valid HMAC fails closed!
    rec.codec_id = Some(fr_fec::CODEC_ID_RAPTORQ_1_8_1.to_string());
    fs::write(&gen_path, serde_json::to_vec_pretty(&rec).unwrap()).expect("tamper gen");
    assert!(
        fr_fec::verify_generation_binding(&primary, &key).is_err(),
        "tampered generation record codec_id must fail HMAC authentication"
    );

    // 5. Verify RFC 6330 recovery-failure upper bound helper monotonicity and precision.
    assert!(fr_fec::rfc6330_recovery_failure_upper_bound(0) <= 0.01);
    assert!(fr_fec::rfc6330_recovery_failure_upper_bound(2) <= 1.6e-5);
    assert!(fr_fec::rfc6330_recovery_failure_upper_bound(4) <= 2.4e-10);
    assert!(fr_fec::rfc6330_recovery_failure_upper_bound(8) <= 6.0e-20);
}

#[test]
fn invalid_chunk_budget_preserves_last_recoverable_generation() {
    let dir = unique_gen_dir("invalid-chunks");
    let path = dir.join("dump.rdb");
    let original = b"last usable snapshot";
    fs::write(&path, original).expect("write snapshot");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("provision key");
    let (_, envelope, _, _, _) =
        fr_fec::write_generation_bound_sidecar(&path, "state", 2, 64, None, &key, NOW)
            .expect("encode using the default chunk budget");
    assert_eq!(envelope.schema_version, fr_fec::ENVELOPE_SCHEMA_VERSION);

    // Bad options must be diagnosed before invalidating a usable generation.
    fr_fec::write_generation_bound_sidecar(&path, "state", 2, 64, Some(0), &key, NOW + 1)
        .expect_err("zero-sized chunks cannot encode a replacement");
    fs::write(&path, b"unreadable snapshot").expect("damage snapshot");
    fr_fec::recover_sidecar_in_place(&path, Some(&key), NOW + 2).expect("recover last generation");
    assert_eq!(fs::read(&path).expect("recovered snapshot"), original);
}

#[test]
fn chunked_v2_streaming_encode_scrub_export_and_in_place_recovery() {
    // Validate chunked preflight on both sides of the 255-source-block limit
    // without allocating multi-GiB memory.
    #[cfg(target_pointer_width = "64")]
    {
        let max_single_chunk = 14_382_765_u64 * 512;
        fr_fec::validate_chunked_options(fr_fec::ChunkedEncodeOptions {
            chunk_size: max_single_chunk,
            repair_symbols: 4,
            symbol_size: 512,
        })
        .expect("largest single chunk at 255-block ceiling");
        assert!(
            fr_fec::validate_chunked_options(fr_fec::ChunkedEncodeOptions {
                chunk_size: max_single_chunk + 1,
                repair_symbols: 4,
                symbol_size: 512,
            })
            .is_err()
        );
    }
    assert!(
        fr_fec::validate_chunked_options(fr_fec::ChunkedEncodeOptions {
            chunk_size: 0,
            repair_symbols: 4,
            symbol_size: 64,
        })
        .is_err()
    );

    // Multi-chunk streaming roundtrip (5 chunks of 300 bytes + tail = 1,337 bytes)
    let dir = unique_gen_dir("chunked-v2");
    let primary = dir.join("large-sim.rdb");
    let original: Vec<u8> = (0..1_337_usize)
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    fs::write(&primary, &original).expect("write multi-chunk artifact");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");

    let (record, env, _, _, sym_path) =
        fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, Some(300), &key, NOW)
            .expect("write chunked v2 generation-bound sidecar");
    assert_eq!(env.schema_version, fr_fec::CHUNKED_ENVELOPE_SCHEMA_VERSION);
    let layout = env.chunked.as_ref().expect("chunked layout");
    assert_eq!(layout.chunks.len(), 5);
    assert_eq!(layout.total_source_bytes, 1_337);

    // Clean gate + clean scrub pass.
    fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 10)
        .expect("chunked gate passes");
    assert!(matches!(
        scrub_sidecar(&primary, NOW + 15).expect("chunked scrub"),
        ScrubOutcome::Clean
    ));

    // Flip 1 payload byte inside chunk 0's first symbol AND corrupt the primary file!
    let mut sym_bytes = fs::read(&sym_path).expect("read v2 symbols");
    let c0_payload_offset = layout.chunks[0].symbol_stream_offset as usize + 16;
    sym_bytes[c0_payload_offset] ^= 0xFF;
    fs::write(&sym_path, &sym_bytes).expect("damage chunk 0 symbol");
    let corrupt_primary = vec![0xDE_u8; 77];
    fs::write(&primary, &corrupt_primary).expect("corrupt primary");

    // Export recovery works for v2 and reports primary_generation_verified = true.
    let export_dir = dir.join("chunked-export");
    fr_fec::recover_sidecar_to_directory(&primary, &export_dir, NOW + 20)
        .expect("export chunked recovery");
    assert_eq!(
        fs::read(export_dir.join("artifact")).expect("exported bytes"),
        original
    );
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(export_dir.join("proof.json")).expect("proof"))
            .expect("parse proof");
    assert_eq!(receipt["primary_generation_verified"], true);

    // Atomic in-place recovery repairs from v2 chunked symbols despite damaged chunk-0 symbol.
    let proof = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 30)
        .expect("chunked in-place recovery");
    assert_eq!(proof.generation_id, record.generation_id);
    assert_eq!(fs::read(&primary).expect("repaired bytes"), original);
    assert_eq!(
        fs::read(&proof.preserved_corrupt_primary_path).expect("preserved corrupt"),
        corrupt_primary
    );
    // Scrub now sees the damaged symbol on repaired primary and recovers cleanly.
    assert!(matches!(
        scrub_sidecar(&primary, NOW + 40).expect("scrub chunked after damage"),
        ScrubOutcome::Recovered { .. }
    ));
}

#[test]
fn cli_generation_bound_in_place_recovery_and_retire_superseded() {
    let dir = unique_gen_dir("cli-gen");
    let primary = dir.join("snapshot.rdb");
    let original = b"cli generation-bound recovery test payload 0123456789";
    fs::write(&primary, original).expect("write primary");

    let gen_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args([
            "sidecar",
            "--type",
            "state",
            "--repair-symbols",
            "4",
            "--symbol-size",
            "64",
            "--chunk-size",
            "32",
            "--generation-bound",
        ])
        .arg(&primary)
        .output()
        .expect("run sidecar --generation-bound");
    assert!(
        gen_out.status.success(),
        "{}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    let gate_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args(["verify-gate", "--generation-bound"])
        .arg(&primary)
        .output()
        .expect("run verify-gate --generation-bound");
    assert!(
        gate_out.status.success(),
        "{}",
        String::from_utf8_lossy(&gate_out.stderr)
    );

    // Corrupt primary and repair via CLI --in-place.
    fs::write(&primary, b"corrupted").expect("corrupt");
    let rec_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args(["recover", "--in-place"])
        .arg(&primary)
        .output()
        .expect("run recover --in-place");
    assert!(
        rec_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rec_out.stderr)
    );
    assert_eq!(fs::read(&primary).expect("repaired"), original);

    // Commit FEC-disabled generation and retire superseded sidecars via CLI.
    let key = fr_fec::load_existing_generation_auth_key(&dir).expect("key");
    let newer = b"newer generation without FEC";
    fs::write(&primary, newer).expect("write newer");
    fr_fec::commit_primary_generation(
        &primary,
        &fr_fec::sha256_hex(newer),
        newer.len() as u64,
        false,
        &key,
        NOW + 100,
    )
    .expect("disable fec");
    let retire_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("retire-superseded")
        .arg(&primary)
        .output()
        .expect("run retire-superseded");
    assert!(
        retire_out.status.success(),
        "{}",
        String::from_utf8_lossy(&retire_out.stderr)
    );
    let (env_p, sym_p) = fr_fec::sidecar_paths(&primary);
    assert!(!env_p.exists() && !sym_p.exists());
}

#[test]
fn generation_guard_excludes_all_sidecar_mutators_and_allows_independent_artifacts() {
    let dir = unique_gen_dir("generation-lock");
    let primary = dir.join("snapshot.rdb");
    let original = b"committed primary generation";
    fs::write(&primary, original).expect("write primary");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
        .expect("publish sidecars");
    let generation_before = fs::read(fr_fec::generation_path(&primary)).expect("read generation");
    let sidecars_before = sidecar_bytes(&primary);
    let guard = fr_fec::ArtifactGenerationGuard::acquire(&primary).expect("hold publication lock");

    let attempts = [
        fr_fec::commit_primary_generation(
            &primary,
            &fr_fec::sha256_hex(original),
            original.len() as u64,
            false,
            &key,
            NOW + 1,
        )
        .map(|_| ()),
        fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW + 1)
            .map(|_| ()),
        write_sidecar(&primary, "state", 4, 64, NOW + 1).map(|_| ()),
        fr_fec::write_sidecar_chunked(
            &primary,
            "state",
            fr_fec::ChunkedEncodeOptions {
                chunk_size: 16,
                repair_symbols: 4,
                symbol_size: 64,
            },
            NOW + 1,
        )
        .map(|_| ()),
        scrub_sidecar(&primary, NOW + 1).map(|_| ()),
        fr_fec::retire_superseded_sidecar(&primary, &key).map(|_| ()),
        fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 1).map(|_| ()),
    ];
    for attempt in attempts {
        let error = attempt.expect_err("overlapping mutation must be refused");
        assert!(error.contains("artifact generation is busy"), "{error}");
    }
    // Read-only validation remains available while a publisher holds the lock.
    fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 1)
        .expect("read-only verification");
    let other = dir.join("independent.rdb");
    fs::write(&other, b"other dataset").expect("write independent primary");
    fr_fec::write_generation_bound_sidecar(&other, "state", 4, 64, None, &key, NOW + 1)
        .expect("independent artifact must not contend");
    assert_eq!(fs::read(&primary).expect("read primary"), original);
    assert_eq!(sidecar_bytes(&primary), sidecars_before);
    assert_eq!(
        fs::read(fr_fec::generation_path(&primary)).expect("read authority"),
        generation_before
    );
    drop(guard);
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW + 2)
        .expect("publication succeeds after guard release");
}

#[test]
fn in_place_recovery_excludes_another_process_until_validation_and_commit_finish() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = unique_gen_dir("recovery-process-lock");
    let primary = dir.join("snapshot.rdb");
    let original = b"recover this authenticated committed snapshot";
    fs::write(&primary, original).expect("write primary");
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
        .expect("publish sidecars");
    fs::write(&primary, b"damaged primary").expect("damage primary");
    let (entered, entered_rx) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel();
    let recovering = primary.clone();
    let worker = std::thread::spawn(move || {
        fr_fec::recover_sidecar_in_place_with_validation(
            &recovering,
            Some(&key),
            NOW + 1,
            |candidate| {
                assert_eq!(fs::read(candidate).expect("read staged recovery"), original);
                entered.send(()).expect("signal validation");
                resume_rx
                    .recv_timeout(Duration::from_secs(30))
                    .map_err(|err| format!("wait for competing process: {err}"))
            },
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("recovery reaches validation");
    let competing = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args(["sidecar", "--generation-bound"])
        .arg(&primary)
        .output()
        .expect("run competing publisher");
    resume.send(()).expect("resume recovery");
    let proof = worker
        .join()
        .expect("join recovery")
        .expect("finish repair");
    assert!(!competing.status.success());
    let diagnostic = String::from_utf8_lossy(&competing.stderr);
    assert!(
        diagnostic.contains("artifact generation is busy"),
        "{diagnostic}"
    );
    assert_eq!(fs::read(&primary).expect("read restored primary"), original);
    assert_eq!(
        fs::read(&proof.preserved_corrupt_primary_path).expect("read forensic backup"),
        b"damaged primary"
    );
    let _guard =
        fr_fec::ArtifactGenerationGuard::acquire(&primary).expect("repair released the lock");
}

#[test]
fn recovery_refuses_a_new_authenticated_generation_installed_during_validation() {
    let dir = unique_gen_dir("recovery-generation-race");
    let primary = dir.join("snapshot.rdb");
    let original = b"previous committed snapshot";
    let replacement = b"newest committed snapshot with additional writes";
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    fs::write(&primary, original).expect("write previous primary");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
        .expect("publish previous generation");
    let generation_path = fr_fec::generation_path(&primary);
    let previous_generation = fs::read(&generation_path).expect("previous generation");
    let previous_sidecars = sidecar_bytes(&primary);
    fs::write(&primary, replacement).expect("write newer primary");
    fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW + 1)
        .expect("publish newer generation");
    let newer_generation = fs::read(&generation_path).expect("newer generation");
    let newer_sidecars = sidecar_bytes(&primary);
    let (envelope_path, symbols_path) = fr_fec::sidecar_paths(&primary);

    // Start repair from the older committed state. The validation hook then
    // simulates an out-of-band writer restoring a different, valid generation.
    fs::write(&generation_path, &previous_generation).expect("restore previous authority");
    fs::write(&envelope_path, &previous_sidecars.0).expect("restore previous envelope");
    fs::write(&symbols_path, &previous_sidecars.1).expect("restore previous symbols");
    fs::write(&primary, b"damaged older snapshot").expect("damage older snapshot");
    let error =
        fr_fec::recover_sidecar_in_place_with_validation(&primary, Some(&key), NOW + 2, |_| {
            fs::write(&primary, replacement).expect("install newest primary");
            fs::write(&envelope_path, &newer_sidecars.0).expect("install newest envelope");
            fs::write(&symbols_path, &newer_sidecars.1).expect("install newest symbols");
            fs::write(&generation_path, &newer_generation).expect("install newest authority");
            Ok(())
        })
        .expect_err("a stale decode must not roll back the new generation");
    assert!(error.contains("primary generation changed"), "{error}");
    assert_eq!(
        fs::read(&primary).expect("new primary survives"),
        replacement
    );
    assert_eq!(
        fs::read(&generation_path).expect("new authority survives"),
        newer_generation
    );
    assert_eq!(sidecar_bytes(&primary), newer_sidecars);
    assert!(fs::read_dir(&dir).expect("list artifacts").all(|entry| {
        let name = entry.expect("entry").file_name();
        let name = name.to_string_lossy();
        !name.contains(".corrupt.") && !name.contains(".recovery-proof.")
    }));
    fr_fec::verify_generation_bound_sidecar_gate(&primary, Some(&key), NOW + 3)
        .expect("newest generation remains usable");
}

#[test]
fn recovery_refuses_primary_changes_even_without_a_generation_update() {
    for replace_inode in [false, true] {
        let dir = unique_gen_dir("recovery-primary-race");
        let primary = dir.join("snapshot.rdb");
        let original = b"authenticated snapshot";
        fs::write(&primary, original).expect("write primary");
        let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
        fr_fec::write_generation_bound_sidecar(&primary, "state", 4, 64, None, &key, NOW)
            .expect("publish generation");
        fs::write(&primary, b"broken state").expect("damage primary");
        let modified = fs::metadata(&primary)
            .expect("metadata")
            .modified()
            .expect("mtime");
        let replacement = b"newest state";
        let error =
            fr_fec::recover_sidecar_in_place_with_validation(&primary, Some(&key), NOW + 1, |_| {
                if replace_inode {
                    let staged = dir.join("operator-replacement.rdb");
                    fs::write(&staged, replacement).expect("stage operator replacement");
                    fs::rename(staged, &primary).expect("replace primary outside lock protocol");
                } else {
                    fs::write(&primary, replacement)
                        .expect("overwrite primary outside lock protocol");
                }
                // Equal size and restored mtime force content/identity checks.
                fs::File::open(&primary)
                    .expect("open changed primary")
                    .set_modified(modified)
                    .expect("restore original mtime");
                Ok(())
            })
            .expect_err("operator changes must survive a stale recovery");
        assert!(error.contains("during recovery"), "{error}");
        assert_eq!(fs::read(&primary).expect("read operator data"), replacement);
        let _guard = fr_fec::ArtifactGenerationGuard::acquire(&primary)
            .expect("failed repair releases lock");
    }
}

#[test]
#[cfg(unix)]
fn generation_guard_uses_canonical_parent_and_distinct_non_utf8_names() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let dir = unique_gen_dir("generation-lock-alias");
    let real = dir.join("real");
    let alias = dir.join("alias");
    fs::create_dir(&real).expect("create real parent");
    symlink(&real, &alias).expect("create parent alias");
    let first_name = OsString::from_vec(b"snapshot-\x80.rdb".to_vec());
    let second_name = OsString::from_vec(b"snapshot-\x81.rdb".to_vec());
    let first = real.join(&first_name);
    let first_guard = fr_fec::ArtifactGenerationGuard::acquire(&first).expect("first lock");
    let error = fr_fec::ArtifactGenerationGuard::acquire(alias.join(&first_name))
        .expect_err("parent aliases must contend for the same artifact");
    assert!(error.contains("artifact generation is busy"), "{error}");
    let _other_guard = fr_fec::ArtifactGenerationGuard::acquire(real.join(second_name))
        .expect("non-UTF8 names must not collapse to the same lock");
    let _long_guard = fr_fec::ArtifactGenerationGuard::acquire(real.join("x".repeat(255)))
        .expect("NAME_MAX primary filenames need short lock names");
    drop(first_guard);
    let _alias_guard = fr_fec::ArtifactGenerationGuard::acquire(alias.join(first_name))
        .expect("aliased path works after release");
}

#[test]
fn rfc6330_recovery_failure_bounds_and_configurable_overhead_ratio() {
    // Exact RFC 6330 §5.3 upper bounds P_fail <= 2^(-8 * extra_symbols).
    assert!((fr_fec::rfc6330_recovery_failure_upper_bound(0) - 0.01).abs() < 1e-12);
    assert!((fr_fec::rfc6330_recovery_failure_upper_bound(1) - 2.0_f64.powi(-8)).abs() < 1e-15);
    assert!((fr_fec::rfc6330_recovery_failure_upper_bound(2) - 2.0_f64.powi(-16)).abs() < 1e-18);
    assert!((fr_fec::rfc6330_recovery_failure_upper_bound(4) - 2.0_f64.powi(-32)).abs() < 1e-24);
    assert!(
        fr_fec::rfc6330_recovery_failure_upper_bound(8)
            < fr_fec::rfc6330_recovery_failure_upper_bound(4)
    );
    assert!(fr_fec::rfc6330_recovery_failure_upper_bound(8) <= 2.0_f64.powi(-64) * 1.0001);

    // Configurable repair-symbol overhead ratio calculations & clamping.
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(64, 0.125, 8, 128),
        8
    );
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(64, 0.25, 8, 128),
        16
    );
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(200, 0.50, 8, 128),
        100
    );
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(1000, 0.25, 8, 128),
        128
    );
    assert_eq!(fr_fec::repair_symbol_count_for_overhead(2, 0.05, 8, 128), 8);
    // Non-positive or NaN overhead ratios fall back safely to DEFAULT_REPAIR_OVERHEAD_RATIO.
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(128, 0.0, 8, 128),
        fr_fec::repair_symbol_count_for_overhead(
            128,
            fr_fec::DEFAULT_REPAIR_OVERHEAD_RATIO,
            8,
            128
        )
    );
    assert_eq!(
        fr_fec::repair_symbol_count_for_overhead(128, f64::NAN, 8, 128),
        16
    );

    // Multi-sector byte corruption injection + recovery under high overhead (25%) with RaptorQ 2.x.
    let dir = unique_gen_dir("multi-sector-v2-drill");
    let primary = dir.join("dataset.rdb");
    let original: Vec<u8> = (0..16_384_usize)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 4)) & 0xff) as u8)
        .collect();
    fs::write(&primary, &original).expect("write primary");
    let symbol_size = 512_u16;
    let k = original.len().div_ceil(symbol_size as usize);
    let repair_symbols = fr_fec::repair_symbol_count_for_overhead(k, 0.25, 8, 128);
    assert_eq!(repair_symbols, 8);
    let key = fr_fec::load_or_create_generation_auth_key(&dir).expect("key");
    let (record, env, _, _, _) = fr_fec::write_generation_bound_sidecar(
        &primary,
        "state",
        repair_symbols,
        symbol_size,
        None,
        &key,
        NOW,
    )
    .expect("write v2 sidecar");
    assert_eq!(
        env.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );
    assert_eq!(
        record.codec_id.as_deref(),
        Some(fr_fec::CODEC_ID_RAPTORQ_2_RFC6330)
    );

    // Inject multi-sector corruption across 4 distinct 512-byte sectors.
    let mut damaged = original.clone();
    for sector in [0_usize, 5, 17, 30] {
        let start = sector * 512;
        for byte in &mut damaged[start..start + 64] {
            *byte ^= 0xa5;
        }
    }
    fs::write(&primary, &damaged).expect("inject multi-sector corruption");

    let proof = fr_fec::recover_sidecar_in_place(&primary, Some(&key), NOW + 10).expect("recover");
    assert_eq!(
        proof.publication_state,
        fr_fec::InPlaceRecoveryPublicationState::Committed
    );
    assert_eq!(proof.codec_id, fr_fec::CODEC_ID_RAPTORQ_2_RFC6330);
    assert_eq!(fs::read(&primary).expect("repaired primary"), original);
    assert!(std::path::Path::new(&proof.preserved_corrupt_primary_path).is_file());
    assert!(std::path::Path::new(&proof.proof_path).is_file());
}

#[test]
fn cli_inspect_and_migrate_end_to_end() {
    let dir = unique_gen_dir("cli-inspect-migrate");
    let primary = dir.join("snapshot.rdb");
    let payload: Vec<u8> = (0..4096_u32)
        .map(|i| ((i.wrapping_mul(41) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    fs::write(&primary, &payload).expect("write primary");

    // 1. Create a 2.x generation-bound sidecar via CLI and inspect its dialect JSON.
    let sidecar_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .args([
            "sidecar",
            "--type",
            "state",
            "--repair-symbols",
            "6",
            "--symbol-size",
            "128",
            "--generation-bound",
        ])
        .arg(&primary)
        .output()
        .expect("run fr-fec sidecar");
    assert!(
        sidecar_out.status.success(),
        "fr-fec sidecar failed: {}",
        String::from_utf8_lossy(&sidecar_out.stderr)
    );

    let inspect_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("inspect")
        .arg(&primary)
        .output()
        .expect("run fr-fec inspect");
    assert!(
        inspect_out.status.success(),
        "fr-fec inspect failed: {}",
        String::from_utf8_lossy(&inspect_out.stderr)
    );
    let dialect: fr_fec::FecWireDialect =
        serde_json::from_slice(&inspect_out.stdout).expect("parse inspect JSON");
    assert_eq!(dialect.codec, fr_fec::FecCodec::RaptorQ2Rfc6330);
    assert!(dialect.generation_bound);
    assert!(!dialect.legacy_decoder_required);
    assert!(dialect.supported_by_this_build);

    // 2. Migrating an already-current 2.x sidecar via CLI is an idempotent no-op.
    let noop_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("migrate")
        .arg(&primary)
        .output()
        .expect("run fr-fec migrate noop");
    assert!(
        noop_out.status.success(),
        "fr-fec migrate noop failed: {}",
        String::from_utf8_lossy(&noop_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&noop_out.stdout).contains("AlreadyCurrent"),
        "expected AlreadyCurrent, got: {}",
        String::from_utf8_lossy(&noop_out.stdout)
    );

    // 3. Under legacy-raptorq-v1-fixtures, verify CLI migrates a legacy 1.8.1 sidecar cleanly
    //    and handles `--rollback` after an interrupted cutover!
    #[cfg(feature = "legacy-raptorq-v1-fixtures")]
    {
        let legacy_dir = unique_gen_dir("cli-legacy-migrate");
        let legacy_primary = legacy_dir.join("legacy.rdb");
        fs::write(&legacy_primary, &payload).expect("write legacy primary");
        let key = fr_fec::load_or_create_generation_auth_key(&legacy_dir).expect("key");
        fr_fec::write_legacy_v1_generation_bound_sidecar_fixture(
            &legacy_primary,
            "state",
            6,
            128,
            true,
            &key,
            NOW,
        )
        .expect("write legacy 1.8.1 fixture");

        let insp = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
            .arg("inspect")
            .arg(&legacy_primary)
            .output()
            .expect("inspect legacy");
        assert!(insp.status.success());
        let leg_dialect: fr_fec::FecWireDialect =
            serde_json::from_slice(&insp.stdout).expect("parse legacy dialect");
        assert_eq!(leg_dialect.codec, fr_fec::FecCodec::RaptorQ1_8_1);
        assert!(leg_dialect.legacy_decoder_required);

        // Interrupt mid-cutover, then use CLI `migrate --rollback` to reopen old legacy side!
        let _ = fr_fec::migrate_sidecar_to_current_codec_with_hook(
            &legacy_primary,
            Some(&key),
            fr_fec::MigrationOptions::default(),
            NOW + 1,
            |step| {
                if step == fr_fec::MigrationTransitionStep::PublishEnvelope {
                    Err(std::io::Error::other("cli crash test"))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("interrupted cutover");

        let rb_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
            .args(["migrate", "--rollback"])
            .arg(&legacy_primary)
            .output()
            .expect("run fr-fec migrate --rollback");
        assert!(
            rb_out.status.success(),
            "fr-fec migrate --rollback failed: {}",
            String::from_utf8_lossy(&rb_out.stderr)
        );
        assert!(String::from_utf8_lossy(&rb_out.stdout).contains("ROLLBACK OK"));

        // Now complete full CLI migration to 2.x and verify-gate!
        let mig_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
            .arg("migrate")
            .arg(&legacy_primary)
            .output()
            .expect("run fr-fec migrate");
        assert!(
            mig_out.status.success(),
            "fr-fec migrate failed: {}",
            String::from_utf8_lossy(&mig_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&mig_out.stdout).contains("target_codec=raptorq-2.x-rfc6330")
        );

        let gate_out = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
            .args(["verify-gate", "--generation-bound"])
            .arg(&legacy_primary)
            .output()
            .expect("run verify-gate after migrate");
        assert!(
            gate_out.status.success(),
            "verify-gate after migrate failed: {}",
            String::from_utf8_lossy(&gate_out.stderr)
        );
    }
}

#[test]
fn verify_sidecar_gate_and_scrub_enforce_generation_authority_on_disabled_tampered_and_interrupted_sidecars()
 {
    // 1. Disabled-FEC transition with IDENTICAL primary bytes: even though decoded
    //    bytes still equal the primary, .generation.json says fec_enabled=false, so
    //    verify_sidecar_gate, scrub_sidecar, and CLI verify-gate/scrub MUST refuse
    //    and scrub must not rewrite .envelope.json.
    let dir_dis = unique_gen_dir("gate-scrub-disabled-same-bytes");
    let primary_dis = dir_dis.join("dump.rdb");
    let same_bytes = b"REDIS0011\xfe\x00identical-snapshot-bytes-across-fec-disable";
    fs::write(&primary_dis, same_bytes).expect("write primary");
    let key_dis = fr_fec::load_or_create_generation_auth_key(&dir_dis).expect("key");
    fr_fec::write_generation_bound_sidecar(&primary_dis, "state", 4, 64, None, &key_dis, NOW)
        .expect("write gen1 sidecar");
    verify_sidecar_gate(&primary_dis, NOW + 1).expect("active gen1 passes gate");

    let (env_dis_path, _) = fr_fec::sidecar_paths(&primary_dis);
    let env_dis_before = fs::read(&env_dis_path).expect("read env before disable");
    fr_fec::commit_primary_generation(
        &primary_dis,
        &fr_fec::sha256_hex(same_bytes),
        same_bytes.len() as u64,
        false,
        &key_dis,
        NOW + 10,
    )
    .expect("commit fec_enabled=false generation with identical bytes");

    let gate_err = verify_sidecar_gate(&primary_dis, NOW + 20)
        .expect_err("verify_sidecar_gate must refuse disabled-FEC generation even on equal bytes");
    assert!(gate_err.contains("FEC disabled"), "{gate_err}");

    match scrub_sidecar(&primary_dis, NOW + 25).expect("scrub disabled generation") {
        ScrubOutcome::Failed { reason } => {
            assert!(reason.contains("FEC disabled"), "{reason}");
        }
        other => panic!("expected ScrubOutcome::Failed on disabled-FEC generation, got {other:?}"),
    }
    assert_eq!(
        fs::read(&env_dis_path).expect("env untouched by failed scrub"),
        env_dis_before
    );

    let cli_gate = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("verify-gate")
        .arg(&primary_dis)
        .output()
        .expect("run fr-fec verify-gate");
    assert!(!cli_gate.status.success());
    assert!(
        String::from_utf8_lossy(&cli_gate.stderr).contains("FEC disabled"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&cli_gate.stderr)
    );

    let cli_scrub = std::process::Command::new(env!("CARGO_BIN_EXE_fr-fec"))
        .arg("scrub")
        .arg(&primary_dis)
        .output()
        .expect("run fr-fec scrub");
    assert!(!cli_scrub.status.success());
    assert!(
        String::from_utf8_lossy(&cli_scrub.stderr).contains("FEC disabled"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&cli_scrub.stderr)
    );

    // 2. Interrupted Phase 1 commit with identical primary bytes fails both gate and scrub.
    let dir_int = unique_gen_dir("gate-scrub-interrupted-same-bytes");
    let primary_int = dir_int.join("dump.rdb");
    fs::write(&primary_int, same_bytes).expect("write primary");
    let key_int = fr_fec::load_or_create_generation_auth_key(&dir_int).expect("key");
    fr_fec::write_generation_bound_sidecar(&primary_int, "state", 4, 64, Some(32), &key_int, NOW)
        .expect("write chunked gen1 sidecar");
    fr_fec::commit_primary_generation(
        &primary_int,
        &fr_fec::sha256_hex(same_bytes),
        same_bytes.len() as u64,
        true,
        &key_int,
        NOW + 10,
    )
    .expect("phase 1 commit leaving sidecar_generation_id=None");
    let int_err = verify_sidecar_gate(&primary_int, NOW + 20)
        .expect_err("interrupted phase 1 must fail verify_sidecar_gate");
    assert!(int_err.contains("no committed sidecar"), "{int_err}");
    assert!(matches!(
        scrub_sidecar(&primary_int, NOW + 25).expect("scrub interrupted"),
        ScrubOutcome::Failed { reason } if reason.contains("no committed sidecar")
    ));

    // 3. Tampered .generation.json MAC fails gate and scrub.
    let dir_tamper = unique_gen_dir("gate-scrub-tampered-mac");
    let primary_tamper = dir_tamper.join("dump.rdb");
    fs::write(&primary_tamper, same_bytes).expect("write primary");
    let key_tamper = fr_fec::load_or_create_generation_auth_key(&dir_tamper).expect("key");
    let (mut rec, _, gen_path, _, _) = fr_fec::write_generation_bound_sidecar(
        &primary_tamper,
        "state",
        4,
        64,
        None,
        &key_tamper,
        NOW,
    )
    .expect("write gen1");
    rec.generation_seq = 42;
    fs::write(&gen_path, serde_json::to_vec_pretty(&rec).expect("json")).expect("tamper rec");
    let tamper_err = verify_sidecar_gate(&primary_tamper, NOW + 20)
        .expect_err("tampered generation record must fail verify_sidecar_gate");
    assert!(tamper_err.contains("authentication failed"), "{tamper_err}");
    assert!(matches!(
        scrub_sidecar(&primary_tamper, NOW + 25).expect("scrub tampered"),
        ScrubOutcome::Failed { reason } if reason.contains("authentication failed")
    ));

    // 4. Stripped .generation.json while envelope.generation is present fails gate and scrub.
    let dir_strip = unique_gen_dir("gate-scrub-stripped-gen");
    let primary_strip = dir_strip.join("dump.rdb");
    fs::write(&primary_strip, same_bytes).expect("write primary");
    let key_strip = fr_fec::load_or_create_generation_auth_key(&dir_strip).expect("key");
    let (_, _, strip_gen_path, _, _) = fr_fec::write_generation_bound_sidecar(
        &primary_strip,
        "state",
        4,
        64,
        None,
        &key_strip,
        NOW,
    )
    .expect("write gen1");
    fs::rename(
        &strip_gen_path,
        dir_strip.join("moved-aside.generation.json"),
    )
    .expect("move generation record aside");
    let strip_err = verify_sidecar_gate(&primary_strip, NOW + 20)
        .expect_err("missing generation record for generation-bound envelope must fail gate");
    assert!(strip_err.contains("read generation record"), "{strip_err}");
    assert!(matches!(
        scrub_sidecar(&primary_strip, NOW + 25).expect("scrub stripped"),
        ScrubOutcome::Failed { reason } if reason.contains("read generation record")
    ));
}
