//! End-to-end acceptance tests for RaptorQ writer convergence, wire-dialect
//! qualification, fail-closed corruption/mixed-generation rejection, and
//! crash-safe interrupted migration across real Redis RDB snapshots and sealed
//! incremental AOF segments (`Dicklesworthstone/frankenredis#10`).
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fr_fec::{
    CODEC_ID_RAPTORQ_2_RFC6330, FecCodec, InPlaceRecoveryPublicationState,
    LEGACY_RAPTORQ_V1_COMPILED, OtiParameters, SidecarContainerFormat, describe_envelope_dialect,
    deserialize_symbol_stream, envelope_from_json, envelope_to_json, generation_path,
    load_or_create_generation_auth_key, read_generation_record, recover_sidecar_in_place,
    serialize_symbol_stream, sha256_hex, sidecar_paths, verify_generation_binding,
    verify_sidecar_gate, write_generation_bound_sidecar,
};
use fr_persist::startup_recovery::{recover_aof_manifest_for_startup, recover_rdb_for_startup};
use fr_persist::{
    AofBase, AofRecord, RdbEntry, RdbValue, canonicalise_rdb_entries, decode_aof_stream,
    decode_rdb, encode_aof_stream, encode_rdb, read_aof_manifest_dir,
    seal_incremental_aof_with_sidecar, write_aof_manifest_dir_with_sidecar,
    write_rdb_bytes_with_sidecar,
};

const NOW: u64 = 1_790_000_000_000;

fn unique_test_dir(label: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "fr-raptorq-conv-{}-{id}-{label}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create test directory");
    dir
}

/// Build a real Redis RDB payload >= 12.8 KiB so `K >= 25 != K'` at `symbol_size = 512`,
/// exercising the exact RFC 6330 Table 2 extended source-block (`K'`) ESI divergence
/// between `raptorq 1.8.1` and `raptorq 2.0.2`.
fn build_realistic_rdb_fixture() -> (Vec<RdbEntry>, Vec<u8>) {
    let mut entries = Vec::new();
    for idx in 0..80_usize {
        let key = format!("conv:str:{idx:03}").into_bytes();
        // Deterministic incompressible payload so LZF RDB compression still leaves
        // > 14 KiB on disk (K >= 28 != K' at symbol_size = 512).
        let mut val = Vec::with_capacity(200);
        let mut state = (idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
        for _ in 0..200 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            val.push(((state >> 33) & 0xff) as u8);
        }
        entries.push(RdbEntry {
            db: 0,
            key,
            value: RdbValue::String(val),
            expire_ms: if idx % 7 == 0 {
                Some(NOW + 86_400_000)
            } else {
                None
            },
        });
    }
    entries.push(RdbEntry {
        db: 0,
        key: b"conv:list:items".to_vec(),
        value: RdbValue::List(
            (0..24)
                .map(|i| format!("list-elem-{i:02}-alpha-beta-gamma").into_bytes())
                .collect(),
        ),
        expire_ms: None,
    });
    entries.sort_by(|a, b| (a.db, &a.key).cmp(&(b.db, &b.key)));
    let bytes = encode_rdb(&entries, &[("redis-ver", "7.2.4")]);
    assert!(
        bytes.len() > 12_800,
        "RDB fixture must exceed 25 * 512 bytes to exercise K != K' (got {} bytes)",
        bytes.len()
    );
    (entries, bytes)
}

/// Build a real Redis RESP AOF stream >= 12.8 KiB so `K >= 25 != K'` at `symbol_size = 512`.
fn build_realistic_aof_records() -> (Vec<AofRecord>, Vec<u8>) {
    let mut records = Vec::new();
    for idx in 0..95_usize {
        records.push(AofRecord {
            argv: vec![
                b"SET".to_vec(),
                format!("conv:aof:key:{idx:03}").into_bytes(),
                format!("aof-value-{idx:03}-{}", "z".repeat(120 + (idx % 13) * 4)).into_bytes(),
            ],
        });
    }
    let bytes = encode_aof_stream(&records);
    assert!(
        bytes.len() > 12_800,
        "AOF fixture must exceed 25 * 512 bytes to exercise K != K' (got {} bytes)",
        bytes.len()
    );
    (records, bytes)
}

/// Erase `drop_indices` from a `v1` `.symbols` stream so RaptorQ repair symbols
/// MUST be decoded to reconstruct the artifact.
fn erase_v1_symbols(artifact_path: &Path, drop_indices: &[usize]) {
    let (_, sym_path) = sidecar_paths(artifact_path);
    let raw = fs::read(&sym_path).expect("read v1 symbols");
    let mut packets = deserialize_symbol_stream(&raw).expect("parse v1 symbol stream");
    let mut sorted = drop_indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    for idx in sorted.into_iter().rev() {
        packets.remove(idx);
    }
    fs::write(&sym_path, serialize_symbol_stream(&packets)).expect("write damaged v1 symbols");
}

/// Corrupt bytes inside the primary artifact without changing length, forcing
/// startup preflight / in-place recovery to run real RaptorQ repair.
fn corrupt_primary_bytes(artifact_path: &Path) {
    let mut bytes = fs::read(artifact_path).expect("read primary");
    let len = bytes.len();
    for offset in [0, len / 4, len / 2, (3 * len) / 4, len.saturating_sub(1)] {
        if offset < len {
            bytes[offset] ^= 0x5a;
        }
    }
    fs::write(artifact_path, &bytes).expect("write corrupted primary");
}

/// Corrupt `drop_count` source symbols inside chunk 0 of a `v2` chunked `.symbols` file
/// by flipping payload bytes (hash verification treats them as erasures so chunk 0 repair
/// symbols must reconstruct the chunk).
fn corrupt_v2_chunk0_symbols(artifact_path: &Path, corrupt_count: usize) {
    let (env_path, sym_path) = sidecar_paths(artifact_path);
    let env = envelope_from_json(&fs::read_to_string(&env_path).expect("read env")).expect("env");
    let layout = env.chunked.expect("v2 chunked layout");
    let chunk0 = &layout.chunks[0];
    let mut file_bytes = fs::read(&sym_path).expect("read v2 symbols");
    let start = usize::try_from(chunk0.symbol_stream_offset).expect("offset");
    let end = start + usize::try_from(chunk0.symbol_stream_bytes).expect("len");
    let mut packets = deserialize_symbol_stream(&file_bytes[start..end]).expect("parse chunk0");
    assert!(packets.len() > corrupt_count + 1);
    for pkt in packets.iter_mut().take(corrupt_count) {
        let mut serialized = pkt.serialize();
        let last = serialized.len() - 1;
        serialized[last] ^= 0xff;
        *pkt = fr_fec::deserialize_symbol(&serialized).expect("reserialize damaged packet");
    }
    let damaged_chunk = serialize_symbol_stream(&packets);
    assert_eq!(
        damaged_chunk.len(),
        end - start,
        "in-place byte flip preserves v2 chunk stream length"
    );
    file_bytes[start..end].copy_from_slice(&damaged_chunk);
    fs::write(&sym_path, &file_bytes).expect("write damaged v2 symbols");
}

#[test]
fn wire_dialect_and_oti_parameter_encoding_qualified_across_formats() {
    let dir = unique_test_dir("dialect-oti");
    let (_, rdb_bytes) = build_realistic_rdb_fixture();
    let rdb_v1 = dir.join("dump-v1.rdb");
    fs::write(&rdb_v1, &rdb_bytes).expect("write rdb v1");
    let key = load_or_create_generation_auth_key(&dir).expect("key");

    // 1. Current v1 single-object 2.x sidecar.
    let (_, env_v1, _, _, _) =
        write_generation_bound_sidecar(&rdb_v1, "state", 8, 512, None, &key, NOW)
            .expect("write v1 2.x sidecar");
    let d_v1 = describe_envelope_dialect(&env_v1).expect("describe v1 2.x");
    assert_eq!(
        d_v1.container_format,
        SidecarContainerFormat::SingleObjectV1
    );
    assert_eq!(d_v1.codec, FecCodec::RaptorQ2Rfc6330);
    assert!(d_v1.codec_id_explicit);
    assert!(d_v1.generation_bound);
    assert!(!d_v1.legacy_decoder_required);
    assert!(d_v1.supported_by_this_build);
    assert_eq!(d_v1.primary_oti.symbol_size, 512);
    assert_eq!(d_v1.primary_oti.symbol_alignment, 8);
    assert_eq!(d_v1.primary_oti.to_bytes(), env_v1.oti);
    assert_eq!(
        env_v1.oti[5], 0,
        "RFC 6330 reserved OTI byte 5 must be 0x00"
    );

    // 2. Current v2 chunked 2.x sidecar (`FRFQ2\0\0\0`).
    let rdb_v2 = dir.join("dump-v2.rdb");
    fs::write(&rdb_v2, &rdb_bytes).expect("write rdb v2");
    let (_, env_v2, _, _, sym_v2) =
        write_generation_bound_sidecar(&rdb_v2, "state", 8, 512, Some(4096), &key, NOW + 1)
            .expect("write v2 chunked 2.x sidecar");
    let d_v2 = describe_envelope_dialect(&env_v2).expect("describe v2 2.x");
    assert_eq!(d_v2.container_format, SidecarContainerFormat::ChunkedV2);
    assert_eq!(d_v2.codec, FecCodec::RaptorQ2Rfc6330);
    assert!(d_v2.chunk_count.unwrap_or(0) >= 3);
    assert_eq!(
        &fs::read(&sym_v2).expect("read v2 sym")[..8],
        b"FRFQ2\0\0\0"
    );

    // 3. Production writer MUST fail closed on legacy 1.8.1 codec requests.
    assert!(
        fr_fec::encode_artifact_with_codec(
            "refused-legacy",
            "state",
            &rdb_bytes,
            8,
            512,
            NOW,
            FecCodec::RaptorQ1_8_1
        )
        .is_err()
    );

    // 4. Checked-in historical legacy pre-codec_id golden dump reflects exact build support.
    let golden_dump = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/stream_type21_vendored_redis_724.dump");
    let (golden_env_path, _) = sidecar_paths(&golden_dump);
    let golden_env =
        envelope_from_json(&fs::read_to_string(&golden_env_path).expect("read golden env"))
            .expect("parse golden env");
    let golden_dialect = describe_envelope_dialect(&golden_env).expect("describe golden");
    assert_eq!(golden_dialect.codec, FecCodec::RaptorQ1_8_1);
    assert!(!golden_dialect.codec_id_explicit);
    assert!(golden_dialect.legacy_decoder_required);
    assert_eq!(
        golden_dialect.supported_by_this_build,
        LEGACY_RAPTORQ_V1_COMPILED
    );

    let gate = verify_sidecar_gate(&golden_dump, NOW);
    if LEGACY_RAPTORQ_V1_COMPILED {
        gate.expect("legacy golden dump must verify when legacy-raptorq-v1 is compiled");
    } else {
        let err = gate.expect_err("pure 2.x build must fail closed on legacy 1.8.1 sidecar");
        assert!(err.contains("legacy-raptorq-v1"), "unexpected error: {err}");
    }

    // 5. Reserved-byte / zero-field OTI corruption fails closed.
    let mut bad_oti = env_v1.oti;
    bad_oti[5] = 0x7f;
    assert!(OtiParameters::from_bytes(&bad_oti).is_err());
    assert!(OtiParameters::from_bytes(&[0u8; 12]).is_err());
}

#[test]
fn recover_new_2x_rdb_v1_and_v2_and_sealed_aof_after_controlled_symbol_loss() {
    let dir = unique_test_dir("new-2x-recovery");
    let (expected_entries, rdb_bytes) = build_realistic_rdb_fixture();
    let (expected_aof_records, aof_bytes) = build_realistic_aof_records();

    // --- 1. Real RDB snapshot under current 2.x v1 single-object sidecar ---
    let rdb_v1 = dir.join("dump-v1.rdb");
    write_rdb_bytes_with_sidecar(&rdb_v1, &rdb_bytes, NOW).expect("write rdb + 2.x v1 sidecar");
    let gen_v1 = read_generation_record(&rdb_v1).expect("read rdb v1 generation");
    assert_eq!(gen_v1.codec_id.as_deref(), Some(CODEC_ID_RAPTORQ_2_RFC6330));

    // Inject controlled symbol loss (erase 4 source symbols) AND corrupt primary RDB!
    erase_v1_symbols(&rdb_v1, &[0, 5, 11, 19]);
    corrupt_primary_bytes(&rdb_v1);
    let proofs_v1 = recover_rdb_for_startup(&rdb_v1, NOW + 10).expect("recover 2.x v1 RDB");
    assert_eq!(proofs_v1.len(), 1);
    assert_eq!(
        proofs_v1[0].publication_state,
        InPlaceRecoveryPublicationState::Committed
    );
    assert_eq!(proofs_v1[0].codec_id, CODEC_ID_RAPTORQ_2_RFC6330);
    assert_eq!(proofs_v1[0].generation_id, gen_v1.generation_id);
    assert_eq!(proofs_v1[0].generation_seq, gen_v1.generation_seq);
    assert_eq!(
        proofs_v1[0].recovered_primary_sha256,
        sha256_hex(&rdb_bytes)
    );
    let repaired_v1 = fs::read(&rdb_v1).expect("read repaired v1 RDB");
    assert_eq!(
        repaired_v1, rdb_bytes,
        "reconstructed v1 RDB must match byte-for-byte"
    );
    let (decoded_entries, _) = decode_rdb(&repaired_v1).expect("decode repaired v1 RDB");
    assert_eq!(
        canonicalise_rdb_entries(decoded_entries),
        canonicalise_rdb_entries(expected_entries)
    );

    // --- 2. Real RDB snapshot under current 2.x v2 chunked sidecar ---
    let rdb_v2 = dir.join("dump-v2.rdb");
    fs::write(&rdb_v2, &rdb_bytes).expect("write rdb v2");
    let key = load_or_create_generation_auth_key(&dir).expect("key");
    let (gen_v2, env_v2, _, _, _) =
        write_generation_bound_sidecar(&rdb_v2, "state", 8, 512, Some(4096), &key, NOW + 20)
            .expect("write 2.x v2 chunked sidecar");
    assert_eq!(
        env_v2.schema_version,
        fr_fec::CHUNKED_ENVELOPE_SCHEMA_VERSION
    );
    assert_eq!(gen_v2.codec_id.as_deref(), Some(CODEC_ID_RAPTORQ_2_RFC6330));
    let binding_v2 = verify_generation_binding(&rdb_v2, &key).expect("verify v2 gen binding");
    assert!(binding_v2.symbols_file_intact);

    corrupt_v2_chunk0_symbols(&rdb_v2, 3);
    corrupt_primary_bytes(&rdb_v2);
    let proofs_v2 = recover_rdb_for_startup(&rdb_v2, NOW + 30).expect("recover 2.x v2 chunked RDB");
    assert_eq!(proofs_v2.len(), 1);
    assert_eq!(proofs_v2[0].generation_id, gen_v2.generation_id);
    assert_eq!(proofs_v2[0].codec_id, CODEC_ID_RAPTORQ_2_RFC6330);
    assert_eq!(fs::read(&rdb_v2).expect("read repaired v2 RDB"), rdb_bytes);

    // --- 3. Real multi-part AOF base + sealed incremental AOF under 2.x after symbol loss ---
    let aof_dir = dir.join("appendonlydir-2x");
    write_aof_manifest_dir_with_sidecar(
        &aof_dir,
        "appendonly.aof",
        1,
        AofBase::Rdb(&rdb_bytes),
        &expected_aof_records,
        NOW + 40,
    )
    .expect("write multipart AOF dir with sidecars");
    let incr_path = aof_dir.join("appendonly.aof.1.incr.aof");
    let base_path = aof_dir.join("appendonly.aof.1.base.rdb");
    let manifest_path = aof_dir.join("appendonly.aof.manifest");
    assert!(
        seal_incremental_aof_with_sidecar(&incr_path, NOW + 45).expect("seal incr AOF"),
        "non-empty incremental AOF must be sealed"
    );
    let incr_gen = read_generation_record(&incr_path).expect("read sealed incr AOF generation");
    assert_eq!(
        incr_gen.codec_id.as_deref(),
        Some(CODEC_ID_RAPTORQ_2_RFC6330)
    );
    assert_eq!(fs::read(&incr_path).expect("read sealed incr"), aof_bytes);

    // Erase symbols AND corrupt BOTH base RDB and sealed incremental AOF!
    erase_v1_symbols(&base_path, &[0, 3, 9]);
    erase_v1_symbols(&incr_path, &[1, 6, 14]);
    corrupt_primary_bytes(&base_path);
    corrupt_primary_bytes(&incr_path);

    let aof_proofs =
        recover_aof_manifest_for_startup(&manifest_path, NOW + 50).expect("recover multipart AOF");
    assert_eq!(
        aof_proofs.len(),
        2,
        "expected recovery of both base RDB and sealed incr AOF"
    );
    assert_eq!(fs::read(&base_path).expect("repaired base"), rdb_bytes);
    let repaired_incr = fs::read(&incr_path).expect("repaired sealed incr AOF");
    assert_eq!(
        repaired_incr, aof_bytes,
        "reconstructed sealed AOF must match byte-for-byte"
    );
    assert_eq!(
        decode_aof_stream(&repaired_incr).expect("decode repaired sealed AOF"),
        expected_aof_records
    );
    assert_eq!(aof_proofs[1].generation_id, incr_gen.generation_id);
    assert_eq!(aof_proofs[1].codec_id, CODEC_ID_RAPTORQ_2_RFC6330);
    let loaded = read_aof_manifest_dir(&manifest_path).expect("reload multipart AOF");
    assert_eq!(loaded.records, expected_aof_records);
}

#[test]
fn reject_wrong_format_corrupted_metadata_mixed_generations_and_insufficient_repairs() {
    let dir = unique_test_dir("fail-closed-negatives");
    let (_, rdb_bytes) = build_realistic_rdb_fixture();
    let (_, aof_bytes) = build_realistic_aof_records();
    let key = load_or_create_generation_auth_key(&dir).expect("key");

    // Helper: assert primary + generation record remain byte-for-byte unchanged after rejection.
    let assert_checkpoint_unchanged =
        |path: &Path, expected_primary: &[u8], expected_gen: &[u8]| {
            assert_eq!(
                fs::read(path).expect("read primary after rejection"),
                expected_primary,
                "damaged checkpoint MUST NOT replace current primary"
            );
            assert_eq!(
                fs::read(generation_path(path)).expect("read generation after rejection"),
                expected_gen,
                "generation record MUST NOT mutate on rejected recovery"
            );
        };

    // 1. Unknown codec_id and unknown schema_version fail closed.
    {
        let p = dir.join("unknown-format.rdb");
        write_rdb_bytes_with_sidecar(&p, &rdb_bytes, NOW).expect("seed");
        let (env_p, _) = sidecar_paths(&p);
        let orig_gen = fs::read(generation_path(&p)).expect("orig gen");
        corrupt_primary_bytes(&p);
        let corrupt_primary = fs::read(&p).expect("corrupt primary");

        let mut env =
            envelope_from_json(&fs::read_to_string(&env_p).expect("read env")).expect("parse");
        env.codec_id = Some("raptorq-3.0-unknown".to_string());
        fs::write(&env_p, envelope_to_json(&env)).expect("write unknown codec");
        assert!(recover_rdb_for_startup(&p, NOW + 1).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);

        env.codec_id = Some(CODEC_ID_RAPTORQ_2_RFC6330.to_string());
        env.schema_version = "frankenredis_fec_envelope/v99".to_string();
        fs::write(&env_p, envelope_to_json(&env)).expect("write unknown schema");
        assert!(recover_rdb_for_startup(&p, NOW + 2).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);
    }

    // 2. Corrupted v2 chunked magic header fails closed.
    {
        let p = dir.join("bad-v2-magic.rdb");
        fs::write(&p, &rdb_bytes).expect("write");
        let (_, _, _, _, sym_p) =
            write_generation_bound_sidecar(&p, "state", 6, 512, Some(4096), &key, NOW)
                .expect("write v2");
        let orig_gen = fs::read(generation_path(&p)).expect("orig gen");
        corrupt_primary_bytes(&p);
        let corrupt_primary = fs::read(&p).expect("corrupt");

        let mut sym = fs::read(&sym_p).expect("read sym");
        sym[0..8].copy_from_slice(b"BADMAGC!");
        fs::write(&sym_p, &sym).expect("corrupt magic");
        assert!(recover_rdb_for_startup(&p, NOW + 3).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);
    }

    // 3. Corrupted metadata: tampered OTI, tampered padding, tampered symbol_hashes, tampered HMAC.
    {
        let p = dir.join("corrupt-metadata.rdb");
        write_rdb_bytes_with_sidecar(&p, &rdb_bytes, NOW).expect("seed");
        let (env_p, _) = sidecar_paths(&p);
        let orig_env_raw = fs::read_to_string(&env_p).expect("orig env");
        let orig_gen = fs::read(generation_path(&p)).expect("orig gen");
        corrupt_primary_bytes(&p);
        let corrupt_primary = fs::read(&p).expect("corrupt");

        // Tamper OTI reserved byte.
        let mut env = envelope_from_json(&orig_env_raw).expect("parse");
        env.oti[5] = 0x01;
        fs::write(&env_p, envelope_to_json(&env)).expect("tamper oti");
        assert!(recover_rdb_for_startup(&p, NOW + 4).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);

        // Tamper padding.
        let mut env = envelope_from_json(&orig_env_raw).expect("parse");
        env.padding = env.padding.saturating_add(7);
        fs::write(&env_p, envelope_to_json(&env)).expect("tamper padding");
        assert!(recover_rdb_for_startup(&p, NOW + 5).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);

        // Tamper symbol_hashes.
        let mut env = envelope_from_json(&orig_env_raw).expect("parse");
        env.raptorq.symbol_hashes[0] = "sha256:0000".to_string();
        fs::write(&env_p, envelope_to_json(&env)).expect("tamper symbol hash");
        assert!(recover_rdb_for_startup(&p, NOW + 6).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);

        // Restore envelope and tamper generation HMAC.
        fs::write(&env_p, &orig_env_raw).expect("restore env");
        let rec = read_generation_record(&p).expect("read gen");
        let orig_gen_str = String::from_utf8(orig_gen.clone()).expect("utf8 gen");
        let tampered_gen_str = orig_gen_str.replace(&rec.auth_mac, "hmac-sha256:deadbeef");
        assert_ne!(tampered_gen_str, orig_gen_str);
        let tampered_gen = tampered_gen_str.into_bytes();
        fs::write(generation_path(&p), &tampered_gen).expect("tamper gen mac");
        assert!(recover_rdb_for_startup(&p, NOW + 7).is_err());
        assert_checkpoint_unchanged(&p, &corrupt_primary, &tampered_gen);
    }

    // 4. Mixed generations: generation 1 sidecar paired with generation 2 primary/generation record,
    //    AND cross-artifact generation authority copy.
    {
        let p = dir.join("mixed-gen.rdb");
        write_rdb_bytes_with_sidecar(&p, &rdb_bytes, NOW).expect("gen 1");
        let (env_p, sym_p) = sidecar_paths(&p);
        let gen1_env = fs::read(&env_p).expect("gen1 env");
        let gen1_sym = fs::read(&sym_p).expect("gen1 sym");

        // Advance to generation 2 with distinct payload.
        let mut rdb_gen2 = rdb_bytes.clone();
        let mut entries2 = decode_rdb(&rdb_gen2).expect("decode").0;
        entries2.push(RdbEntry {
            db: 0,
            key: b"gen2:extra".to_vec(),
            value: RdbValue::String(b"generation-two-value".to_vec()),
            expire_ms: None,
        });
        rdb_gen2 = encode_rdb(&entries2, &[("redis-ver", "7.2.4")]);
        write_rdb_bytes_with_sidecar(&p, &rdb_gen2, NOW + 10).expect("gen 2");
        let gen2_rec_bytes = fs::read(generation_path(&p)).expect("gen2 rec");

        // Overwrite active sidecars with generation 1's sidecars and corrupt primary.
        fs::write(&env_p, &gen1_env).expect("plant stale gen1 env");
        fs::write(&sym_p, &gen1_sym).expect("plant stale gen1 sym");
        corrupt_primary_bytes(&p);
        let corrupt_primary = fs::read(&p).expect("corrupt");

        assert!(
            recover_rdb_for_startup(&p, NOW + 11).is_err(),
            "stale gen1 sidecars must never recover gen2 primary"
        );
        assert_checkpoint_unchanged(&p, &corrupt_primary, &gen2_rec_bytes);

        // Cross-artifact authority transplant: copy donor's generation + sidecars to victim.
        let donor = dir.join("donor.rdb");
        let victim = dir.join("victim.rdb");
        write_rdb_bytes_with_sidecar(&donor, &rdb_bytes, NOW + 12).expect("donor");
        fs::write(&victim, b"corrupt-victim").expect("victim");
        let (donor_env, donor_sym) = sidecar_paths(&donor);
        let (victim_env, victim_sym) = sidecar_paths(&victim);
        fs::copy(&donor_env, &victim_env).expect("copy env");
        fs::copy(&donor_sym, &victim_sym).expect("copy sym");
        fs::copy(generation_path(&donor), generation_path(&victim)).expect("copy gen");
        let victim_gen = fs::read(generation_path(&victim)).expect("victim gen");
        assert!(
            recover_rdb_for_startup(&victim, NOW + 13).is_err(),
            "cross-artifact generation authority must fail closed"
        );
        assert_checkpoint_unchanged(&victim, b"corrupt-victim", &victim_gen);
    }

    // 5. Insufficient repair symbols on BOTH RDB and sealed AOF fail closed with zero state mutation.
    {
        let p = dir.join("insufficient-rdb.rdb");
        fs::write(&p, &rdb_bytes).expect("write rdb");
        let (_, env, _, _, _) =
            write_generation_bound_sidecar(&p, "state", 4, 512, None, &key, NOW + 20)
                .expect("write 4-repair sidecar");
        let orig_gen = fs::read(generation_path(&p)).expect("orig gen");
        // Drop repair_symbols + 2 = 6 packets so fewer than K intact packets remain.
        let drop_count = usize::try_from(env.raptorq.repair_symbols).unwrap() + 2;
        let indices: Vec<usize> = (0..drop_count).collect();
        erase_v1_symbols(&p, &indices);
        corrupt_primary_bytes(&p);
        let corrupt_primary = fs::read(&p).expect("corrupt rdb");

        assert!(
            recover_rdb_for_startup(&p, NOW + 21).is_err(),
            "insufficient repair symbols on RDB must fail closed"
        );
        assert_checkpoint_unchanged(&p, &corrupt_primary, &orig_gen);

        let aof_p = dir.join("insufficient.incr.aof");
        fs::write(&aof_p, &aof_bytes).expect("write sealed aof");
        let (_, aof_env, _, _, _) =
            write_generation_bound_sidecar(&aof_p, "state", 4, 512, None, &key, NOW + 22)
                .expect("write aof sidecar");
        let orig_aof_gen = fs::read(generation_path(&aof_p)).expect("orig aof gen");
        let aof_drops: Vec<usize> =
            (0..(usize::try_from(aof_env.raptorq.repair_symbols).unwrap() + 2)).collect();
        erase_v1_symbols(&aof_p, &aof_drops);
        corrupt_primary_bytes(&aof_p);
        let corrupt_aof = fs::read(&aof_p).expect("corrupt aof");

        assert!(
            recover_sidecar_in_place(&aof_p, Some(&key), NOW + 23).is_err(),
            "insufficient repair symbols on sealed AOF must fail closed"
        );
        assert_checkpoint_unchanged(&aof_p, &corrupt_aof, &orig_aof_gen);
    }
}

#[cfg(feature = "legacy-raptorq-v1-fixtures")]
mod legacy_compat_and_interrupted_migration_tests {
    use super::*;
    use fr_fec::{
        CODEC_ID_RAPTORQ_1_8_1, MigrationJournalState, MigrationOptions, MigrationStatus,
        MigrationTransitionStep, migrate_sidecar_to_current_codec,
        migrate_sidecar_to_current_codec_with_hook, read_migration_journal,
        rollback_interrupted_migration, write_legacy_v1_generation_bound_sidecar_fixture,
        write_legacy_v1_sidecar_fixture,
    };

    #[test]
    fn recover_real_legacy_1_8_1_rdb_and_sealed_aof_after_controlled_symbol_loss() {
        let dir = unique_test_dir("legacy-181-recovery");
        let (expected_entries, rdb_bytes) = build_realistic_rdb_fixture();
        let (expected_aof_records, aof_bytes) = build_realistic_aof_records();
        let key = load_or_create_generation_auth_key(&dir).expect("key");

        // Test BOTH explicit `"codec_id": "raptorq-1.8.1"` AND historical omitted `codec_id: None`!
        for omit_codec_id in [false, true] {
            let tag = if omit_codec_id { "omitted" } else { "explicit" };

            // 1. Legacy 1.8.1 RDB snapshot with controlled symbol loss.
            let rdb_path = dir.join(format!("legacy-{tag}.rdb"));
            fs::write(&rdb_path, &rdb_bytes).expect("write legacy rdb");
            let (gen_rec, env, _, _, _) = write_legacy_v1_generation_bound_sidecar_fixture(
                &rdb_path,
                "state",
                8,
                512,
                omit_codec_id,
                &key,
                NOW,
            )
            .expect("write legacy 1.8.1 RDB sidecar");
            let dialect = describe_envelope_dialect(&env).expect("describe legacy rdb");
            assert_eq!(dialect.codec, FecCodec::RaptorQ1_8_1);
            assert_eq!(dialect.codec_id_explicit, !omit_codec_id);
            assert!(dialect.legacy_decoder_required);
            assert!(dialect.supported_by_this_build);

            // Erase 4 source symbols so legacy 1.8.1 repair symbols MUST run, then corrupt primary.
            erase_v1_symbols(&rdb_path, &[0, 4, 12, 20]);
            corrupt_primary_bytes(&rdb_path);
            let proofs =
                recover_rdb_for_startup(&rdb_path, NOW + 10).expect("recover legacy 1.8.1 RDB");
            assert_eq!(proofs.len(), 1);
            assert_eq!(
                proofs[0].publication_state,
                InPlaceRecoveryPublicationState::Committed
            );
            assert_eq!(proofs[0].codec_id, CODEC_ID_RAPTORQ_1_8_1);
            assert_eq!(proofs[0].generation_id, gen_rec.generation_id);
            assert_eq!(proofs[0].generation_seq, gen_rec.generation_seq);
            assert_eq!(proofs[0].recovered_primary_sha256, sha256_hex(&rdb_bytes));
            let repaired = fs::read(&rdb_path).expect("read repaired legacy RDB");
            assert_eq!(
                repaired, rdb_bytes,
                "reconstructed legacy RDB must match byte-for-byte"
            );
            let (decoded, _) = decode_rdb(&repaired).expect("decode repaired legacy RDB");
            assert_eq!(
                canonicalise_rdb_entries(decoded),
                canonicalise_rdb_entries(expected_entries.clone())
            );

            // 2. Legacy 1.8.1 multi-part AOF base + sealed incremental AOF with symbol loss.
            let aof_dir = dir.join(format!("appendonlydir-legacy-{tag}"));
            fs::create_dir_all(&aof_dir).expect("create legacy aof dir");
            let aof_key = load_or_create_generation_auth_key(&aof_dir).expect("aof key");
            let base_path = aof_dir.join("appendonly.aof.1.base.rdb");
            let incr_path = aof_dir.join("appendonly.aof.1.incr.aof");
            let manifest_path = aof_dir.join("appendonly.aof.manifest");
            fs::write(&base_path, &rdb_bytes).expect("write legacy base");
            fs::write(&incr_path, &aof_bytes).expect("write legacy sealed incr");
            let manifest_body = "file appendonly.aof.1.base.rdb seq 1 type b\nfile appendonly.aof.1.incr.aof seq 1 type i\n";
            fs::write(&manifest_path, manifest_body).expect("write legacy manifest");

            write_legacy_v1_generation_bound_sidecar_fixture(
                &manifest_path,
                "state",
                8,
                512,
                omit_codec_id,
                &aof_key,
                NOW + 1,
            )
            .expect("legacy manifest sidecar");
            let (base_gen, _, _, _, _) = write_legacy_v1_generation_bound_sidecar_fixture(
                &base_path,
                "state",
                8,
                512,
                omit_codec_id,
                &aof_key,
                NOW + 2,
            )
            .expect("legacy base sidecar");
            let (incr_gen, _, _, _, _) = write_legacy_v1_generation_bound_sidecar_fixture(
                &incr_path,
                "state",
                8,
                512,
                omit_codec_id,
                &aof_key,
                NOW + 3,
            )
            .expect("legacy sealed incr sidecar");

            erase_v1_symbols(&base_path, &[1, 7, 15]);
            erase_v1_symbols(&incr_path, &[0, 6, 13, 18]);
            corrupt_primary_bytes(&base_path);
            corrupt_primary_bytes(&incr_path);

            let aof_proofs = recover_aof_manifest_for_startup(&manifest_path, NOW + 20)
                .expect("recover legacy 1.8.1 multipart AOF");
            assert_eq!(aof_proofs.len(), 2);
            assert_eq!(aof_proofs[0].generation_id, base_gen.generation_id);
            assert_eq!(aof_proofs[0].codec_id, CODEC_ID_RAPTORQ_1_8_1);
            assert_eq!(aof_proofs[1].generation_id, incr_gen.generation_id);
            assert_eq!(aof_proofs[1].codec_id, CODEC_ID_RAPTORQ_1_8_1);
            assert_eq!(
                fs::read(&base_path).expect("repaired legacy base"),
                rdb_bytes
            );
            let repaired_incr = fs::read(&incr_path).expect("repaired legacy incr");
            assert_eq!(repaired_incr, aof_bytes);
            assert_eq!(
                decode_aof_stream(&repaired_incr).expect("decode legacy incr"),
                expected_aof_records
            );
            let loaded = read_aof_manifest_dir(&manifest_path).expect("load legacy multipart AOF");
            assert_eq!(loaded.records, expected_aof_records);
        }
    }

    #[test]
    fn interrupted_generation_bound_migration_reopens_both_sides_across_every_step() {
        let (_, rdb_bytes) = build_realistic_rdb_fixture();
        let (_, aof_bytes) = build_realistic_aof_records();

        let all_steps = [
            MigrationTransitionStep::StageSymbols,
            MigrationTransitionStep::StageEnvelope,
            MigrationTransitionStep::VerifyStaged,
            MigrationTransitionStep::StageGeneration,
            MigrationTransitionStep::BackupLegacySidecars,
            MigrationTransitionStep::WriteJournal,
            MigrationTransitionStep::PublishSymbols,
            MigrationTransitionStep::PublishEnvelope,
            MigrationTransitionStep::PublishGeneration,
            MigrationTransitionStep::CommitJournal,
        ];

        // Test BOTH real RDB and real sealed AOF fixtures across every injectable transition step!
        for (kind, payload, filename, chunk_override) in [
            ("rdb", rdb_bytes.as_slice(), "dump.rdb", None),
            (
                "aof-chunked",
                aof_bytes.as_slice(),
                "appendonly.aof.1.incr.aof",
                Some(4096_u64),
            ),
        ] {
            for fail_step in all_steps {
                // Branch A: interrupt -> verify old sidecar / rollback to reopen OLD side!
                {
                    let dir = unique_test_dir(&format!("mig-old-{kind}-{fail_step:?}"));
                    let path = dir.join(filename);
                    fs::write(&path, payload).expect("write primary");
                    let key = load_or_create_generation_auth_key(&dir).expect("key");
                    let (old_gen, _, _, _, _) = write_legacy_v1_generation_bound_sidecar_fixture(
                        &path, "state", 8, 512, true, &key, NOW,
                    )
                    .expect("seed legacy pre-codec_id fixture");

                    let opts = MigrationOptions {
                        chunk_size_override: chunk_override,
                        ..MigrationOptions::default()
                    };
                    let err = migrate_sidecar_to_current_codec_with_hook(
                        &path,
                        Some(&key),
                        opts,
                        NOW + 5,
                        |step| {
                            if step == fail_step {
                                Err(std::io::Error::other("injected migration crash"))
                            } else {
                                Ok(())
                            }
                        },
                    )
                    .expect_err("injected crash must fail migration");
                    assert!(err.contains("injected migration crash"), "{err}");

                    match fail_step {
                        // Before active files are touched: old legacy 1.8.1 store is directly readable!
                        MigrationTransitionStep::StageSymbols
                        | MigrationTransitionStep::StageEnvelope
                        | MigrationTransitionStep::VerifyStaged
                        | MigrationTransitionStep::StageGeneration
                        | MigrationTransitionStep::BackupLegacySidecars
                        | MigrationTransitionStep::WriteJournal => {
                            let binding = verify_generation_binding(&path, &key)
                                .expect("pre-cutover interruption must keep old store readable");
                            assert_eq!(binding.record.generation_id, old_gen.generation_id);
                            assert_eq!(
                                describe_envelope_dialect(&binding.envelope).unwrap().codec,
                                FecCodec::RaptorQ1_8_1
                            );
                            // Prove full legacy recovery still works after symbol loss!
                            erase_v1_symbols(&path, &[0, 5, 11]);
                            corrupt_primary_bytes(&path);
                            let proof = recover_sidecar_in_place(&path, Some(&key), NOW + 10)
                                .expect(
                                    "old legacy sidecar must still repair after pre-cutover crash",
                                );
                            assert_eq!(proof.codec_id, CODEC_ID_RAPTORQ_1_8_1);
                            assert_eq!(fs::read(&path).expect("repaired"), payload);
                        }
                        // Mid-cutover (mixed active files): ordinary readers MUST fail closed;
                        // rollback restores 100% readable & recoverable old legacy 1.8.1 store!
                        MigrationTransitionStep::PublishSymbols => {
                            // `WriteJournal` succeeded, `PublishSymbols` failed before rename ->
                            // active files still match source 100%, and rollback cleanly marks RolledBack.
                            let rb = rollback_interrupted_migration(&path, Some(&key), NOW + 6)
                                .expect("rollback at PublishSymbols");
                            assert_eq!(rb.restored_codec, FecCodec::RaptorQ1_8_1);
                            assert_eq!(
                                rb.restored_generation_id.as_deref(),
                                Some(old_gen.generation_id.as_str())
                            );
                            let journal = read_migration_journal(&path).unwrap().unwrap();
                            assert_eq!(journal.state, MigrationJournalState::RolledBack);
                            erase_v1_symbols(&path, &[1, 6, 12]);
                            corrupt_primary_bytes(&path);
                            let proof = recover_sidecar_in_place(&path, Some(&key), NOW + 10)
                                .expect("rolled-back legacy sidecar must repair cleanly");
                            assert_eq!(proof.codec_id, CODEC_ID_RAPTORQ_1_8_1);
                            assert_eq!(fs::read(&path).expect("repaired"), payload);
                        }
                        MigrationTransitionStep::PublishEnvelope
                        | MigrationTransitionStep::PublishGeneration => {
                            // Active files are half-switched (mixed generation/codec):
                            // ordinary verification & recovery MUST FAIL CLOSED!
                            let mixed_err = verify_generation_binding(&path, &key)
                                .expect_err("mixed mid-cutover state must fail closed");
                            assert!(
                                mixed_err.contains("interrupted sidecar migration journal"),
                                "expected migration journal fail-closed error, got: {mixed_err}"
                            );
                            assert!(recover_sidecar_in_place(&path, Some(&key), NOW + 6).is_err());

                            // Rollback restores exact preserved legacy 1.8.1 sidecar + G_old!
                            let rb = rollback_interrupted_migration(&path, Some(&key), NOW + 7)
                                .expect("rollback mid-cutover must restore legacy store");
                            assert_eq!(rb.restored_codec, FecCodec::RaptorQ1_8_1);
                            assert_eq!(
                                rb.restored_generation_id.as_deref(),
                                Some(old_gen.generation_id.as_str())
                            );
                            let binding = verify_generation_binding(&path, &key)
                                .expect("rolled-back legacy store must verify clean");
                            assert_eq!(binding.record.generation_id, old_gen.generation_id);
                            assert!(binding.symbols_file_intact);
                            // Inject symbol loss + primary corruption and verify legacy repair works!
                            erase_v1_symbols(&path, &[0, 4, 9]);
                            corrupt_primary_bytes(&path);
                            let proof = recover_sidecar_in_place(&path, Some(&key), NOW + 10)
                                .expect("rolled-back legacy store must repair after symbol loss");
                            assert_eq!(proof.codec_id, CODEC_ID_RAPTORQ_1_8_1);
                            assert_eq!(fs::read(&path).expect("repaired"), payload);
                        }
                        // Post-commit (generation record already points to G_new):
                        // new 2.x side is ALREADY live and readable, and rollback MUST refuse downgrade!
                        MigrationTransitionStep::CommitJournal => {
                            let binding = verify_generation_binding(&path, &key).expect(
                                "post-PublishGeneration store must be readable on new 2.x side",
                            );
                            assert_eq!(
                                binding.record.codec_id.as_deref(),
                                Some(CODEC_ID_RAPTORQ_2_RFC6330)
                            );
                            assert!(
                                rollback_interrupted_migration(&path, Some(&key), NOW + 7).is_err(),
                                "rollback must refuse to downgrade an already-committed generation"
                            );
                        }
                    }
                }

                // Branch B: interrupt -> resume/retry migration to reopen NEW 2.x side!
                {
                    let dir = unique_test_dir(&format!("mig-new-{kind}-{fail_step:?}"));
                    let path = dir.join(filename);
                    fs::write(&path, payload).expect("write primary");
                    let key = load_or_create_generation_auth_key(&dir).expect("key");
                    let (old_gen, _, _, _, _) = write_legacy_v1_generation_bound_sidecar_fixture(
                        &path, "state", 8, 512, false, &key, NOW,
                    )
                    .expect("seed legacy explicit 1.8.1 fixture");

                    let opts = MigrationOptions {
                        chunk_size_override: chunk_override,
                        ..MigrationOptions::default()
                    };
                    let _ = migrate_sidecar_to_current_codec_with_hook(
                        &path,
                        Some(&key),
                        opts,
                        NOW + 5,
                        |step| {
                            if step == fail_step {
                                Err(std::io::Error::other("injected migration crash"))
                            } else {
                                Ok(())
                            }
                        },
                    )
                    .expect_err("injected crash must fail");

                    // Reopen NEW side by re-running/resuming migration!
                    let outcome =
                        migrate_sidecar_to_current_codec(&path, Some(&key), opts, NOW + 8)
                            .expect("retry/resume migration must succeed");
                    let expected_status = match fail_step {
                        MigrationTransitionStep::PublishSymbols
                        | MigrationTransitionStep::PublishEnvelope
                        | MigrationTransitionStep::PublishGeneration
                        | MigrationTransitionStep::CommitJournal => {
                            MigrationStatus::ResumedAndCommitted
                        }
                        _ => MigrationStatus::Migrated,
                    };
                    assert_eq!(outcome.status, expected_status);
                    assert_eq!(outcome.source_codec, FecCodec::RaptorQ1_8_1);
                    assert_eq!(outcome.target_codec, FecCodec::RaptorQ2Rfc6330);
                    assert_eq!(
                        outcome.previous_generation_id.as_deref(),
                        Some(old_gen.generation_id.as_str())
                    );
                    assert_ne!(
                        outcome.current_generation_id,
                        outcome.previous_generation_id
                    );

                    // Verify preserved legacy backups still exist intact on disk!
                    assert!(outcome.backup_envelope_path.as_ref().unwrap().is_file());
                    assert!(outcome.backup_symbols_path.as_ref().unwrap().is_file());
                    assert!(outcome.backup_generation_path.as_ref().unwrap().is_file());

                    // Verify journal is Committed and new 2.x sidecar verifies & recovers!
                    let journal = read_migration_journal(&path).unwrap().unwrap();
                    assert_eq!(journal.state, MigrationJournalState::Committed);
                    let binding = verify_generation_binding(&path, &key)
                        .expect("migrated 2.x generation binding must verify");
                    assert_eq!(binding.record.generation_seq, old_gen.generation_seq + 1);
                    assert_eq!(
                        binding.record.codec_id.as_deref(),
                        Some(CODEC_ID_RAPTORQ_2_RFC6330)
                    );
                    let new_dialect = describe_envelope_dialect(&binding.envelope).unwrap();
                    assert_eq!(new_dialect.codec, FecCodec::RaptorQ2Rfc6330);
                    assert!(!new_dialect.legacy_decoder_required);

                    // Re-running migration on already-current 2.x is an idempotent no-op!
                    let noop = migrate_sidecar_to_current_codec(&path, Some(&key), opts, NOW + 9)
                        .expect("second migration must be AlreadyCurrent");
                    assert_eq!(noop.status, MigrationStatus::AlreadyCurrent);

                    // Inject controlled symbol loss + primary corruption on migrated 2.x store!
                    if chunk_override.is_some() {
                        corrupt_v2_chunk0_symbols(&path, 3);
                    } else {
                        erase_v1_symbols(&path, &[0, 6, 13]);
                    }
                    corrupt_primary_bytes(&path);
                    let proof = recover_sidecar_in_place(&path, Some(&key), NOW + 12)
                        .expect("migrated 2.x sidecar must recover after symbol loss");
                    assert_eq!(proof.codec_id, CODEC_ID_RAPTORQ_2_RFC6330);
                    assert_eq!(proof.generation_id, binding.record.generation_id);
                    assert_eq!(fs::read(&path).expect("repaired 2.x primary"), payload);
                }
            }
        }
    }

    #[test]
    fn interrupted_unversioned_legacy_migration_reopens_both_sides() {
        let (_, rdb_bytes) = build_realistic_rdb_fixture();

        // Test rollback on OLD side and resume on NEW side for unversioned legacy 1.8.1 sidecars
        // (matching pre-generation-binding operator archives & checked-in artifacts).
        for reopen_new in [false, true] {
            let dir = unique_test_dir(if reopen_new {
                "unversioned-mig-new"
            } else {
                "unversioned-mig-old"
            });
            let path = dir.join("archive.rdb");
            fs::write(&path, &rdb_bytes).expect("write archive");
            write_legacy_v1_sidecar_fixture(&path, "state", 8, 512, true, NOW)
                .expect("write unversioned pre-codec_id 1.8.1 sidecar");

            // Interrupt right after `PublishSymbols` (before `PublishEnvelope`): mixed cutover!
            let _ = migrate_sidecar_to_current_codec_with_hook(
                &path,
                None,
                MigrationOptions::default(),
                NOW + 1,
                |step| {
                    if step == MigrationTransitionStep::PublishEnvelope {
                        Err(std::io::Error::other("crash between symbols and envelope"))
                    } else {
                        Ok(())
                    }
                },
            )
            .expect_err("crash mid-cutover");

            // Ordinary gate MUST fail closed on mixed unversioned cutover state!
            let mixed_err = verify_sidecar_gate(&path, NOW + 2)
                .expect_err("mixed unversioned cutover must fail closed");
            assert!(
                mixed_err.contains("interrupted sidecar migration journal"),
                "unexpected error: {mixed_err}"
            );

            if reopen_new {
                let outcome = migrate_sidecar_to_current_codec(
                    &path,
                    None,
                    MigrationOptions::default(),
                    NOW + 3,
                )
                .expect("resume unversioned migration");
                assert_eq!(outcome.status, MigrationStatus::ResumedAndCommitted);
                assert!(!outcome.generation_bound);
                verify_sidecar_gate(&path, NOW + 4).expect("migrated 2.x sidecar verifies");
                let (env_p, _) = sidecar_paths(&path);
                let env = envelope_from_json(&fs::read_to_string(&env_p).unwrap()).unwrap();
                assert_eq!(env.codec_id.as_deref(), Some(CODEC_ID_RAPTORQ_2_RFC6330));
            } else {
                let rb = rollback_interrupted_migration(&path, None, NOW + 3)
                    .expect("rollback unversioned migration");
                assert_eq!(rb.restored_codec, FecCodec::RaptorQ1_8_1);
                assert!(!rb.generation_bound);
                verify_sidecar_gate(&path, NOW + 4)
                    .expect("restored legacy 1.8.1 sidecar verifies");
                let (env_p, _) = sidecar_paths(&path);
                let env = envelope_from_json(&fs::read_to_string(&env_p).unwrap()).unwrap();
                assert_eq!(
                    env.codec_id, None,
                    "original pre-codec_id envelope restored intact"
                );
            }
        }
    }
}
