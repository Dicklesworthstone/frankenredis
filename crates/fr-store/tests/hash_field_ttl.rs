//! Hash field TTL storage primitives (Redis 7.4 HEXPIRE family).
//!
//! Part 1 of br-frankenredis-rv89 — tests the Store-level primitives
//! without any command-layer or lazy-expiry integration.
//! (br-frankenredis-wwz3)

use fr_store::{
    HashFieldPersistResult, HashFieldTtl, HashFieldTtlCondition, HashFieldTtlSet, HashFieldTtlUnit,
    MaxmemoryPolicy, Store, encode_db_key,
};

const NOW: u64 = 1_700_000_000_000; // 2023-11-14

fn seed_hash(store: &mut Store, key: &[u8], fields: &[(&[u8], &[u8])]) {
    for (f, v) in fields {
        store.hset(key, f.to_vec(), v.to_vec(), NOW).expect("hset");
    }
}

// ── Set + get roundtrip ────────────────────────────────────────────

#[test]
fn hash_field_ttl_set_unconditional_then_read_ms() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    let set =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(set, HashFieldTtlSet::Applied);

    let ttl = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::Remaining(60_000));

    let abs = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Milliseconds, true);
    assert_eq!(abs, HashFieldTtl::Remaining(NOW + 60_000));
}

#[test]
fn hash_field_ttl_read_seconds_rounds_remaining_up() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    store.hash_field_set_abs_expiry(
        b"h",
        b"f",
        NOW + 600, // 600 ms
        HashFieldTtlCondition::None,
        NOW,
    );
    let ttl = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Seconds, false);
    assert_eq!(
        ttl,
        HashFieldTtl::Remaining(1),
        "600ms should round up to 1s"
    );

    let abs = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Seconds, true);
    // Absolute seconds truncates: floor((NOW+600) / 1000).
    assert_eq!(abs, HashFieldTtl::Remaining((NOW + 600) / 1000));
}

// ── Missing / WRONGTYPE paths ──────────────────────────────────────

#[test]
fn hash_field_ttl_missing_key_returns_key_missing() {
    let mut store = Store::new();
    let set = store.hash_field_set_abs_expiry(
        b"missing",
        b"f",
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    assert_eq!(set, HashFieldTtlSet::KeyMissing);

    let ttl = store.hash_field_ttl(b"missing", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::KeyMissing);

    let persist = store.hash_field_persist(b"missing", b"f");
    assert_eq!(persist, HashFieldPersistResult::KeyMissing);
}

#[test]
fn hash_field_ttl_missing_field_returns_field_missing() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"only", b"v")]);
    let set = store.hash_field_set_abs_expiry(
        b"h",
        b"nofield",
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    assert_eq!(set, HashFieldTtlSet::FieldMissing);

    let ttl = store.hash_field_ttl(b"h", b"nofield", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::FieldMissing);

    let persist = store.hash_field_persist(b"h", b"nofield");
    assert_eq!(persist, HashFieldPersistResult::FieldMissing);
}

#[test]
fn hash_field_ttl_wrong_type_is_surfaced_distinctly() {
    let mut store = Store::new();
    store.set(b"s".to_vec(), b"a string".to_vec(), None, NOW);

    let set =
        store.hash_field_set_abs_expiry(b"s", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(set, HashFieldTtlSet::WrongType);

    let ttl = store.hash_field_ttl(b"s", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::WrongType);

    let persist = store.hash_field_persist(b"s", b"f");
    assert_eq!(persist, HashFieldPersistResult::WrongType);
}

// ── NX / XX / GT / LT flag matrix ──────────────────────────────────

#[test]
fn hash_field_ttl_nx_applies_only_when_no_ttl() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    let first =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::Nx, NOW);
    assert_eq!(first, HashFieldTtlSet::Applied);

    let second =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 120_000, HashFieldTtlCondition::Nx, NOW);
    assert_eq!(second, HashFieldTtlSet::ConditionNotMet);

    // The original TTL stands.
    let ttl = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::Remaining(60_000));
}

#[test]
fn hash_field_ttl_xx_applies_only_when_ttl_exists() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    let blocked =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::Xx, NOW);
    assert_eq!(blocked, HashFieldTtlSet::ConditionNotMet);

    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 30_000, HashFieldTtlCondition::None, NOW);
    let allowed =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::Xx, NOW);
    assert_eq!(allowed, HashFieldTtlSet::Applied);
}

#[test]
fn hash_field_ttl_gt_requires_existing_and_stricter_deadline() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    // No existing TTL → GT is a no-op.
    let no_prior =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::Gt, NOW);
    assert_eq!(no_prior, HashFieldTtlSet::ConditionNotMet);

    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);

    let shorter = store.hash_field_set_abs_expiry(
        b"h",
        b"f",
        NOW + 30_000, // earlier deadline
        HashFieldTtlCondition::Gt,
        NOW,
    );
    assert_eq!(shorter, HashFieldTtlSet::ConditionNotMet);

    let longer =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 120_000, HashFieldTtlCondition::Gt, NOW);
    assert_eq!(longer, HashFieldTtlSet::Applied);
}

#[test]
fn hash_field_ttl_lt_applies_when_no_existing_or_stricter_deadline() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    // No existing TTL → LT applies (anything is less than "infinity").
    let no_prior =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::Lt, NOW);
    assert_eq!(no_prior, HashFieldTtlSet::Applied);

    let longer =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 120_000, HashFieldTtlCondition::Lt, NOW);
    assert_eq!(longer, HashFieldTtlSet::ConditionNotMet);

    let shorter =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW + 30_000, HashFieldTtlCondition::Lt, NOW);
    assert_eq!(shorter, HashFieldTtlSet::Applied);
}

// ── Past-deadline + persist ─────────────────────────────────────────

#[test]
fn hash_field_ttl_set_to_past_deadline_reports_already_expired() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);

    let set =
        store.hash_field_set_abs_expiry(b"h", b"f", NOW - 1, HashFieldTtlCondition::None, NOW);
    assert_eq!(set, HashFieldTtlSet::AppliedAlreadyExpired);
    assert!(store.hash_field_is_expired(b"h", b"f", NOW));
}

#[test]
fn hash_field_persist_reports_no_ttl_when_never_set() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    let persist = store.hash_field_persist(b"h", b"f");
    assert_eq!(persist, HashFieldPersistResult::NoTtl);
}

#[test]
fn hash_field_persist_clears_existing_ttl_and_is_idempotent() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);

    assert_eq!(
        store.hash_field_persist(b"h", b"f"),
        HashFieldPersistResult::Persisted
    );
    // Second call → NoTtl (the field still exists).
    assert_eq!(
        store.hash_field_persist(b"h", b"f"),
        HashFieldPersistResult::NoTtl
    );
    let ttl = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::NoTtl);
}

// ── Read for field with no TTL returns NoTtl ───────────────────────

#[test]
fn hash_field_ttl_read_without_prior_set_returns_no_ttl() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    let ttl = store.hash_field_ttl(b"h", b"f", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(ttl, HashFieldTtl::NoTtl);
}

// ── Cleanup when the whole key or field is deleted ──────────────────

#[test]
fn hash_field_ttl_clear_for_key_removes_every_field_entry() {
    let mut store = Store::new();
    seed_hash(
        &mut store,
        b"h",
        &[(b"f1", b"v1"), (b"f2", b"v2"), (b"f3", b"v3")],
    );
    for f in [b"f1".as_slice(), b"f2".as_slice(), b"f3".as_slice()] {
        store.hash_field_set_abs_expiry(b"h", f, NOW + 60_000, HashFieldTtlCondition::None, NOW);
    }
    assert_eq!(store.hash_field_ttl_carrier_count(), 1);

    store.hash_field_ttl_clear_for_key(b"h");

    for f in [b"f1".as_slice(), b"f2".as_slice(), b"f3".as_slice()] {
        let ttl = store.hash_field_ttl(b"h", f, NOW, HashFieldTtlUnit::Milliseconds, false);
        assert_eq!(ttl, HashFieldTtl::NoTtl);
    }
    assert_eq!(store.hash_field_ttl_carrier_count(), 0);
}

#[test]
fn hash_field_ttl_clear_for_field_is_targeted() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"keep", b"v"), (b"drop", b"v")]);
    store.hash_field_set_abs_expiry(
        b"h",
        b"keep",
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        b"h",
        b"drop",
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
    );

    store.hash_field_ttl_clear_for_field(b"h", b"drop");

    let keep_ttl = store.hash_field_ttl(b"h", b"keep", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(keep_ttl, HashFieldTtl::Remaining(60_000));
    let drop_ttl = store.hash_field_ttl(b"h", b"drop", NOW, HashFieldTtlUnit::Milliseconds, false);
    assert_eq!(drop_ttl, HashFieldTtl::NoTtl);
}

// ── Carrier count ───────────────────────────────────────────────────

// ── Keyspace events (part 4b: br-frankenredis-7jhg) ────────────────

fn enable_all_keyspace_events(store: &mut Store) {
    // K + E + g + h + x bits → covers hset / hexpire / hexpired streams.
    store.notify_keyspace_events = 0xFFFF;
    let _ = store.drain_keyspace_notifications();
}

fn collect_event_pairs(store: &mut Store) -> Vec<(String, String)> {
    store
        .drain_keyspace_notifications()
        .into_iter()
        .map(|(chan, key)| {
            (
                String::from_utf8_lossy(&chan).into_owned(),
                String::from_utf8_lossy(&key).into_owned(),
            )
        })
        .collect()
}

#[test]
fn hash_field_set_with_event_emits_hexpire_on_applied() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    enable_all_keyspace_events(&mut store);

    let outcome = store.hash_field_set_abs_expiry_with_event(
        b"h",
        b"f",
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
        "hexpire",
    );
    assert_eq!(outcome, HashFieldTtlSet::Applied);

    let events = collect_event_pairs(&mut store);
    // Expect both __keyspace@0__:h → hexpire and __keyevent@0__:hexpire → h.
    assert!(
        events
            .iter()
            .any(|(c, k)| c == "__keyspace@0__:h" && k == "hexpire")
    );
    assert!(
        events
            .iter()
            .any(|(c, k)| c == "__keyevent@0__:hexpire" && k == "h")
    );
}

/// An already-expired deadline does NOT emit the per-command event.
///
/// (frankenredis-lyni9) This test previously asserted the opposite. Commit
/// 2248c4de3 (frankenredis-g1nuo) deliberately narrowed the wrapper's notify
/// guard from `Applied | AppliedAlreadyExpired` to `Applied` and rewrote its doc
/// comment to say so, because an already-expired deadline DELETES the field
/// rather than scheduling one — so the honest event is a deletion, not an
/// "expiry was set". The command layer owns that: `hexpire` in fr-command reaps
/// the field via `reap_expired_hash_field_without_expiry_event`, then emits ONE
/// aggregate `hdel` for the whole command (plus `del` when the reap empties the
/// key), which is why the per-field wrapper must stay silent — otherwise the
/// same logical deletion would notify twice.
///
/// The assertion was left behind by that commit, so it had been failing at HEAD.
/// It now pins the current contract, including the negative half: no `hpexpireat`,
/// and specifically no per-field `hdel` from this layer.
///
/// The other half of the contract — that the deletion IS reported, once, by the
/// command — is pinned by `hash_field_ttl_dispatch_uses_aggregate_immediate_expiry_events`
/// in fr-command, which asserts the exact `hdel` then `del` sequence for
/// `HEXPIRE h 0 FIELDS 1 f`. Neither test is meaningful without the other: this
/// one alone would be satisfied by losing the notification entirely.
#[test]
fn hash_field_set_with_event_stays_silent_on_already_expired() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    enable_all_keyspace_events(&mut store);

    let outcome = store.hash_field_set_abs_expiry_with_event(
        b"h",
        b"f",
        NOW - 1,
        HashFieldTtlCondition::None,
        NOW,
        "hpexpireat",
    );
    assert_eq!(outcome, HashFieldTtlSet::AppliedAlreadyExpired);

    let events = collect_event_pairs(&mut store);
    assert!(
        !events.iter().any(|(_, k)| k == "hpexpireat"),
        "an already-expired deadline sets no expiry, so it must not report one: {events:?}"
    );
    assert!(
        !events.iter().any(|(_, k)| k == "hdel"),
        "the deletion event is the command layer's aggregate, not this wrapper's: {events:?}"
    );
}

#[test]
fn hash_field_set_with_event_suppresses_event_on_condition_miss() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    // Set initial TTL so an NX attempt blocks.
    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    enable_all_keyspace_events(&mut store);
    let outcome = store.hash_field_set_abs_expiry_with_event(
        b"h",
        b"f",
        NOW + 120_000,
        HashFieldTtlCondition::Nx,
        NOW,
        "hexpire",
    );
    assert_eq!(outcome, HashFieldTtlSet::ConditionNotMet);
    let events = collect_event_pairs(&mut store);
    assert!(
        events.is_empty(),
        "no event on blocked condition: {events:?}"
    );
}

#[test]
fn hash_field_persist_with_event_emits_hpersist_on_clear() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    enable_all_keyspace_events(&mut store);
    let outcome = store.hash_field_persist_with_event(b"h", b"f");
    assert_eq!(outcome, HashFieldPersistResult::Persisted);
    let events = collect_event_pairs(&mut store);
    assert!(events.iter().any(|(_, k)| k == "hpersist"));
}

#[test]
fn hash_field_persist_with_event_suppresses_event_when_no_ttl() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    enable_all_keyspace_events(&mut store);
    let outcome = store.hash_field_persist_with_event(b"h", b"f");
    assert_eq!(outcome, HashFieldPersistResult::NoTtl);
    let events = collect_event_pairs(&mut store);
    assert!(events.is_empty(), "no event on no-op persist: {events:?}");
}

// ── OBJECT ENCODING / listpack_ex / hashtable_ex (part 4a) ─────────

#[test]
fn object_encoding_reports_listpack_ex_for_hash_with_any_field_ttl() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    // No TTL yet → plain listpack.
    assert_eq!(store.object_encoding(b"h", NOW), Some("listpack"));

    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(store.object_encoding(b"h", NOW), Some("listpack_ex"));
}

#[test]
fn object_encoding_reports_hashtable_ex_when_big_hash_has_field_ttl() {
    let mut store = Store::new();
    // Seed >512 entries to push over the listpack threshold (upstream 7.2 default).
    let fields: Vec<Vec<u8>> = (0..520_u32).map(|i| format!("f{i}").into_bytes()).collect();
    for f in &fields {
        store
            .hset(b"h", f.clone(), b"v".to_vec(), NOW)
            .expect("hset");
    }
    assert_eq!(store.object_encoding(b"h", NOW), Some("hashtable"));

    store.hash_field_set_abs_expiry(
        b"h",
        &fields[0],
        NOW + 60_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    assert_eq!(store.object_encoding(b"h", NOW), Some("hashtable_ex"));
}

// ── Lazy-expiry hook (part 3: br-frankenredis-b8ut) ────────────────
//
// Once a per-field TTL lapses, every hash-read surface must act as if
// the field is gone, and the entries map + hash_field_expires must both
// be cleaned up. A hash with no remaining fields after reaping is
// removed entirely.

#[test]
fn hget_reaps_expired_field_returning_none() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"alive", b"v"), (b"doomed", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"doomed", NOW - 1, HashFieldTtlCondition::None, NOW);
    // Past-deadline write already marked the field as reaped in the
    // field_expires map; the first read (via hget on the doomed field)
    // must drop it from the hash too.
    let v = store.hget(b"h", b"doomed", NOW).expect("hget");
    assert_eq!(v, None);
    // Subsequent hget on a non-expired field still returns its value.
    let alive = store.hget(b"h", b"alive", NOW).expect("hget alive");
    assert_eq!(alive, Some(b"v".to_vec()));
}

#[test]
fn hgetall_hkeys_hvals_hide_expired_fields() {
    let mut store = Store::new();
    seed_hash(
        &mut store,
        b"h",
        &[(b"keep", b"k"), (b"drop1", b"d"), (b"drop2", b"d")],
    );
    store.hash_field_set_abs_expiry(b"h", b"drop1", NOW - 1, HashFieldTtlCondition::None, NOW);
    store.hash_field_set_abs_expiry(b"h", b"drop2", NOW - 5, HashFieldTtlCondition::None, NOW);

    let all = store.hgetall(b"h", NOW).expect("hgetall");
    assert_eq!(all, vec![(b"keep".to_vec(), b"k".to_vec())]);

    let keys = store.hkeys(b"h", NOW).expect("hkeys");
    assert_eq!(keys, vec![b"keep".to_vec()]);

    let vals = store.hvals(b"h", NOW).expect("hvals");
    assert_eq!(vals, vec![b"k".to_vec()]);

    assert_eq!(store.hlen(b"h", NOW).expect("hlen"), 1);
}

#[test]
fn hmget_returns_none_for_fields_that_have_just_expired() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"alive", b"v"), (b"dead", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"dead", NOW - 1, HashFieldTtlCondition::None, NOW);
    let got = store
        .hmget(b"h", &[&b"alive"[..], b"dead", b"nope"], NOW)
        .expect("hmget");
    assert_eq!(got, vec![Some(b"v".to_vec()), None, None]);
}

#[test]
fn hexists_treats_expired_field_as_missing() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"dead", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"dead", NOW - 1, HashFieldTtlCondition::None, NOW);
    assert!(!store.hexists(b"h", b"dead", NOW).expect("hexists"));
}

#[test]
fn reaping_last_field_deletes_the_whole_hash_key() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"only", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"only", NOW - 1, HashFieldTtlCondition::None, NOW);
    // HLEN triggers a sweep that reaps the only field and should also
    // drop the hash key itself.
    let len = store.hlen(b"h", NOW).expect("hlen");
    assert_eq!(len, 0);
    // Directly asserting the key vanished — no raw getter for this so
    // use key_type which returns None for missing keys.
    let ty = store.key_type(b"h", NOW);
    assert_eq!(ty, None);
}

#[test]
fn hdel_clears_the_per_field_ttl_entry() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(store.hash_field_ttl_carrier_count(), 1);
    // HDEL drops the field AND its TTL entry.
    let removed = store.hdel(b"h", &[&b"f"[..]], NOW).expect("hdel");
    assert_eq!(removed, 1);
    assert_eq!(store.hash_field_ttl_carrier_count(), 0);
}

#[test]
fn whole_key_removal_clears_all_field_ttls() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"f1", b"v"), (b"f2", b"v")]);
    store.hash_field_set_abs_expiry(b"h", b"f1", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    store.hash_field_set_abs_expiry(b"h", b"f2", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(store.hash_field_ttl_carrier_count(), 1);
    assert_eq!(store.del(&[b"h".to_vec()], NOW), 1);
    assert_eq!(store.hash_field_ttl_carrier_count(), 0);
}

#[test]
fn hash_field_ttl_carrier_count_tracks_distinct_keys() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h1", &[(b"f", b"v")]);
    seed_hash(&mut store, b"h2", &[(b"f", b"v")]);
    seed_hash(&mut store, b"h3", &[(b"f", b"v")]);

    assert_eq!(store.hash_field_ttl_carrier_count(), 0);

    store.hash_field_set_abs_expiry(b"h1", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    store.hash_field_set_abs_expiry(b"h2", b"f", NOW + 60_000, HashFieldTtlCondition::None, NOW);
    assert_eq!(store.hash_field_ttl_carrier_count(), 2);

    store.hash_field_persist(b"h1", b"f");
    // h1 no longer carries a TTL; h2 still does.
    assert_eq!(store.hash_field_ttl_carrier_count(), 1);
}

#[test]
fn rename_preserves_absolute_hash_field_deadlines_and_replaces_destination_metadata() {
    let mut store = Store::new();
    seed_hash(
        &mut store,
        b"source",
        &[(b"timed", b"value"), (b"keep", b"persistent")],
    );
    seed_hash(
        &mut store,
        b"dest",
        &[(b"timed", b"old"), (b"obsolete", b"old")],
    );
    store.hash_field_set_abs_expiry(
        b"source",
        b"timed",
        NOW + 2_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        b"dest",
        b"timed",
        NOW + 500,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        b"dest",
        b"obsolete",
        NOW + 500,
        HashFieldTtlCondition::None,
        NOW,
    );
    store
        .hash_field_expired_counts
        .insert(b"source".to_vec(), 3);
    store.hash_field_expired_counts.insert(b"dest".to_vec(), 9);
    assert!(store.expire_milliseconds(b"source", 90_000, NOW));

    store.rename(b"source", b"dest", NOW + 100).expect("rename");

    assert_eq!(store.hash_field_ttls(b"source"), Vec::new());
    assert_eq!(store.hash_field_expired_count(b"source"), 0);
    assert_eq!(
        store.hash_field_ttls(b"dest"),
        vec![(b"timed".as_slice(), NOW + 2_000)]
    );
    assert_eq!(store.hash_field_expired_count(b"dest"), 3);
    assert_eq!(
        store.get_expires_at_ms(b"dest", NOW + 100),
        Some(NOW + 90_000)
    );
    assert_eq!(
        store.hget(b"dest", b"timed", NOW + 500).expect("hget"),
        Some(b"value".to_vec())
    );
    assert_eq!(
        store.hget(b"dest", b"timed", NOW + 2_000).expect("hget"),
        None
    );
    assert_eq!(
        store.hget(b"dest", b"keep", NOW + 2_000).expect("hget"),
        Some(b"persistent".to_vec())
    );
}

#[test]
fn renamenx_and_failed_transfers_do_not_drop_hash_field_deadlines() {
    let mut store = Store::new();
    seed_hash(&mut store, b"source", &[(b"timed", b"value")]);
    seed_hash(&mut store, b"occupied", &[(b"timed", b"other")]);
    store.hash_field_set_abs_expiry(
        b"source",
        b"timed",
        NOW + 2_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        b"occupied",
        b"timed",
        NOW + 5_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    let before = store.hash_field_expires.clone();

    store
        .rename(b"source", b"source", NOW + 100)
        .expect("same-key rename");
    assert!(
        !store
            .renamenx(b"source", b"source", NOW + 100)
            .expect("same-key renamenx")
    );
    assert!(
        !store
            .renamenx(b"source", b"occupied", NOW + 100)
            .expect("occupied renamenx")
    );
    assert!(
        !store
            .copy(b"source", b"occupied", false, NOW + 100)
            .expect("occupied copy")
    );
    assert!(
        !store
            .copy(b"missing", b"occupied", true, NOW + 100)
            .expect("missing copy")
    );
    assert_eq!(store.hash_field_expires, before);

    assert!(
        store
            .renamenx(b"source", b"dest", NOW + 100)
            .expect("renamenx")
    );
    assert!(store.hash_field_ttls(b"source").is_empty());
    assert_eq!(
        store.hash_field_ttls(b"dest"),
        vec![(b"timed".as_slice(), NOW + 2_000)]
    );
    assert_eq!(
        store.hget(b"dest", b"timed", NOW + 2_000).expect("hget"),
        None
    );
    assert_eq!(
        store
            .hget(b"occupied", b"timed", NOW + 2_000)
            .expect("hget"),
        Some(b"other".to_vec())
    );
}

#[test]
fn copy_across_databases_preserves_independent_hash_field_deadlines() {
    let mut store = Store::new();
    let source = encode_db_key(0, b"hash");
    let dest = encode_db_key(2, b"hash");
    seed_hash(
        &mut store,
        &source,
        &[(b"first", b"one"), (b"second", b"two")],
    );
    store.hash_field_set_abs_expiry(
        &source,
        b"first",
        NOW + 2_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        &source,
        b"second",
        NOW + 5_000,
        HashFieldTtlCondition::None,
        NOW,
    );
    assert!(store.expire_milliseconds(&source, 90_000, NOW));

    assert!(store.copy(&source, &dest, false, NOW + 100).expect("copy"));
    assert_eq!(store.hash_field_ttls(&source), store.hash_field_ttls(&dest));
    assert_eq!(
        store.get_expires_at_ms(&dest, NOW + 100),
        Some(NOW + 90_000)
    );
    assert_eq!(
        store.hash_field_persist(&dest, b"first"),
        HashFieldPersistResult::Persisted
    );
    assert_eq!(
        store
            .hget(&source, b"first", NOW + 2_000)
            .expect("hget source"),
        None
    );
    assert_eq!(
        store.hget(&dest, b"first", NOW + 2_000).expect("hget dest"),
        Some(b"one".to_vec())
    );
    assert_eq!(
        store
            .hget(&source, b"second", NOW + 5_000)
            .expect("hget source"),
        None
    );
    assert_eq!(
        store
            .hget(&dest, b"second", NOW + 5_000)
            .expect("hget dest"),
        None
    );
    assert_eq!(
        store
            .hget(&dest, b"first", NOW + 5_000)
            .expect("persistent copied field"),
        Some(b"one".to_vec())
    );
}

#[test]
fn copy_replace_does_not_inherit_destination_hash_field_deadlines() {
    let mut store = Store::new();
    seed_hash(&mut store, b"source", &[(b"shared", b"new")]);
    seed_hash(
        &mut store,
        b"dest",
        &[(b"shared", b"old"), (b"obsolete", b"old")],
    );
    store.hash_field_set_abs_expiry(
        b"dest",
        b"shared",
        NOW + 100,
        HashFieldTtlCondition::None,
        NOW,
    );
    store.hash_field_set_abs_expiry(
        b"dest",
        b"obsolete",
        NOW + 200,
        HashFieldTtlCondition::None,
        NOW,
    );

    assert!(
        store
            .copy(b"source", b"dest", true, NOW + 10)
            .expect("replace")
    );
    assert!(store.hash_field_ttls(b"dest").is_empty());
    assert_eq!(
        store.hget(b"dest", b"shared", NOW + 500).expect("hget"),
        Some(b"new".to_vec())
    );
    assert_eq!(
        store.hget(b"dest", b"obsolete", NOW + 500).expect("hget"),
        None
    );
}

#[test]
fn move_across_databases_preserves_hash_field_deadlines() {
    let mut store = Store::new();
    let source = encode_db_key(0, b"hash");
    let dest = encode_db_key(3, b"hash");
    seed_hash(&mut store, &source, &[(b"timed", b"value")]);
    store.hash_field_set_abs_expiry(
        &source,
        b"timed",
        NOW + 2_000,
        HashFieldTtlCondition::None,
        NOW,
    );

    assert!(
        store
            .move_existing_no_stat(&source, &dest, NOW + 100)
            .expect("move")
    );
    assert!(!store.exists_no_stat(&source, NOW + 100));
    assert!(store.hash_field_ttls(&source).is_empty());
    assert_eq!(
        store.hash_field_ttls(&dest),
        vec![(b"timed".as_slice(), NOW + 2_000)]
    );
    assert_eq!(
        store.hget(&dest, b"timed", NOW + 2_000).expect("hget"),
        None
    );
    assert!(!store.exists_no_stat(&dest, NOW + 2_000));
}

#[test]
fn transferring_a_hash_with_only_elapsed_fields_does_not_revive_them() {
    for operation in ["rename", "renamenx", "copy", "move"] {
        let mut store = Store::new();
        seed_hash(&mut store, b"source", &[(b"expired", b"value")]);
        store.hash_field_set_abs_expiry(
            b"source",
            b"expired",
            NOW + 100,
            HashFieldTtlCondition::None,
            NOW,
        );
        match operation {
            "rename" => store.rename(b"source", b"dest", NOW + 200).expect("rename"),
            "renamenx" => assert!(
                store
                    .renamenx(b"source", b"dest", NOW + 200)
                    .expect("renamenx")
            ),
            "copy" => assert!(
                store
                    .copy(b"source", b"dest", false, NOW + 200)
                    .expect("copy")
            ),
            "move" => assert!(
                store
                    .move_existing_no_stat(b"source", b"dest", NOW + 200)
                    .expect("move")
            ),
            _ => unreachable!(),
        }
        assert_eq!(
            store.hget(b"dest", b"expired", NOW + 200).expect("hget"),
            None,
            "{operation}"
        );
        assert!(!store.exists_no_stat(b"dest", NOW + 200), "{operation}");
        assert!(store.hash_field_ttls(b"dest").is_empty(), "{operation}");
    }
}

#[test]
fn scalar_overwrites_clear_hash_field_expiration_metadata() {
    type Overwrite = fn(&mut Store);
    let overwrites: &[(&str, Overwrite)] = &[
        ("plain borrowed", |store| {
            store.set_plain_borrowed(b"h", b"string", NOW)
        }),
        ("plain owned", |store| {
            store.set_plain_owned(b"h".to_vec(), b"string".to_vec(), NOW)
        }),
        ("keep ttl", |store| {
            store.set_keep_ttl_borrowed(b"h", b"string", NOW)
        }),
        ("conditional expire", |store| {
            assert!(store.set_cond_relexpire_borrowed(true, b"h", b"string", 90_000, NOW))
        }),
        ("xx", |store| assert!(store.setxx(b"h", b"string", NOW))),
        ("set borrowed", |store| {
            store.set_borrowed(b"h", b"string", Some(90_000), NOW)
        }),
        ("set owned", |store| {
            store.set(b"h".to_vec(), b"string".to_vec(), Some(90_000), NOW)
        }),
        ("absolute expiry", |store| {
            store.set_with_abs_expiry_borrowed(b"h", b"string", Some(NOW + 90_000), NOW)
        }),
    ];
    for &(label, overwrite) in overwrites {
        let mut store = Store::new();
        seed_hash(&mut store, b"h", &[(b"field", b"old")]);
        store.hash_field_set_abs_expiry(
            b"h",
            b"field",
            NOW + 1_000,
            HashFieldTtlCondition::None,
            NOW,
        );
        store.hash_field_expired_counts.insert(b"h".to_vec(), 7);

        overwrite(&mut store);

        assert!(store.hash_field_ttls(b"h").is_empty(), "{label}");
        assert_eq!(store.hash_field_expired_count(b"h"), 0, "{label}");
        assert_eq!(
            store.get(b"h", NOW).expect("get"),
            Some(b"string".to_vec()),
            "{label}"
        );
        assert_eq!(store.del(&[b"h".to_vec()], NOW), 1);
        seed_hash(&mut store, b"h", &[(b"field", b"new")]);
        assert_eq!(
            store.hget(b"h", b"field", NOW + 2_000).expect("hget"),
            Some(b"new".to_vec()),
            "{label}"
        );
    }
}

#[test]
fn hset_variants_clear_deadlines_without_reaping_existing_fields() {
    type WriteField = fn(&mut Store, u64) -> bool;
    let writers: &[(&str, WriteField)] = &[
        ("owned", |store, now| {
            store
                .hset(b"h", b"field".to_vec(), b"value".to_vec(), now)
                .expect("hset")
        }),
        ("borrowed", |store, now| {
            store
                .hset_borrowed(b"h", b"field", b"value".to_vec(), now)
                .expect("hset borrowed")
        }),
        ("slice", |store, now| {
            store
                .hset_borrowed_slice(b"h", b"field", b"value", now)
                .expect("hset slice")
        }),
        ("coalesced", |store, now| {
            store
                .hset_same_field_many_borrowed(
                    b"h",
                    b"field",
                    &[b"intermediate".as_slice(), b"value".as_slice()],
                    now,
                )
                .expect("hset coalesced")
        }),
    ];
    for &(label, write) in writers {
        for policy in [MaxmemoryPolicy::Noeviction, MaxmemoryPolicy::AllkeysLfu] {
            for elapsed in [false, true] {
                let mut store = Store::new();
                store.maxmemory_policy = policy;
                seed_hash(
                    &mut store,
                    b"h",
                    &[(b"field", b"value"), (b"untouched", b"keep")],
                );
                let deadline = if elapsed { NOW + 100 } else { NOW + 10_000 };
                store.hash_field_set_abs_expiry(
                    b"h",
                    b"field",
                    deadline,
                    HashFieldTtlCondition::None,
                    NOW,
                );
                store.hash_field_set_abs_expiry(
                    b"h",
                    b"untouched",
                    NOW + 20_000,
                    HashFieldTtlCondition::None,
                    NOW,
                );
                assert!(store.expire_milliseconds(b"h", 90_000, NOW));

                assert!(
                    !write(&mut store, NOW + 1_000),
                    "{label}, {policy:?}, elapsed={elapsed}"
                );
                assert_eq!(store.stat_expired_keys, 0, "{label}");
                assert_eq!(store.hash_field_expired_count(b"h"), 0, "{label}");
                assert_eq!(
                    store.hash_field_ttls(b"h"),
                    vec![(b"untouched".as_slice(), NOW + 20_000)],
                    "{label}"
                );
                assert_eq!(
                    store.get_expires_at_ms(b"h", NOW + 1_000),
                    Some(NOW + 90_000),
                    "{label}"
                );
                assert_eq!(
                    store
                        .hget(b"h", b"field", NOW + 10_000)
                        .expect("persistent replacement"),
                    Some(b"value".to_vec()),
                    "{label}"
                );
                assert_eq!(
                    store
                        .hget(b"h", b"untouched", NOW + 20_000)
                        .expect("untouched deadline"),
                    None,
                    "{label}"
                );
                assert_eq!(
                    store
                        .hget(b"h", b"field", NOW + 20_000)
                        .expect("replacement survives"),
                    Some(b"value".to_vec()),
                    "{label}"
                );
            }
        }
    }
}

#[test]
fn hash_batch_writes_clear_only_assigned_deadlines() {
    for route in ["owned", "borrowed"] {
        for policy in [MaxmemoryPolicy::Noeviction, MaxmemoryPolicy::AllkeysLfu] {
            let mut store = Store::new();
            store.maxmemory_policy = policy;
            seed_hash(
                &mut store,
                b"h",
                &[
                    (b"live", b"old"),
                    (b"elapsed", b"old"),
                    (b"untouched", b"keep"),
                ],
            );
            for (field, deadline) in [
                (b"live".as_slice(), NOW + 10_000),
                (b"elapsed".as_slice(), NOW + 100),
                (b"untouched".as_slice(), NOW + 20_000),
            ] {
                store.hash_field_set_abs_expiry(
                    b"h",
                    field,
                    deadline,
                    HashFieldTtlCondition::None,
                    NOW,
                );
            }
            assert!(store.expire_milliseconds(b"h", 90_000, NOW));
            let pairs: &[&[u8]] = &[
                b"live", b"first", b"elapsed", b"revived", b"live", b"final", b"added", b"new",
            ];
            if route == "owned" {
                let fields = pairs
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[field, value]| (field.to_vec(), value.to_vec()))
                    .collect();
                store
                    .hset_many(b"h", fields, NOW + 1_000)
                    .expect("owned batch");
            } else {
                assert_eq!(
                    store
                        .hset_borrowed_many(b"h", pairs, NOW + 1_000)
                        .expect("borrowed batch"),
                    1,
                    "{policy:?}"
                );
            }

            assert_eq!(store.stat_expired_keys, 0, "{route}, {policy:?}");
            assert_eq!(store.hash_field_expired_count(b"h"), 0, "{route}");
            assert_eq!(
                store.get_expires_at_ms(b"h", NOW + 1_000),
                Some(NOW + 90_000),
                "{route}"
            );
            assert_eq!(
                store.hash_field_ttls(b"h"),
                vec![(b"untouched".as_slice(), NOW + 20_000)],
                "{route}, {policy:?}"
            );
            assert_eq!(
                store.hget(b"h", b"live", NOW + 10_000).expect("hget live"),
                Some(b"final".to_vec()),
                "{route}"
            );
            assert_eq!(
                store
                    .hget(b"h", b"elapsed", NOW + 10_000)
                    .expect("hget elapsed"),
                Some(b"revived".to_vec()),
                "{route}"
            );
            assert_eq!(
                store
                    .hget(b"h", b"added", NOW + 10_000)
                    .expect("hget added"),
                Some(b"new".to_vec()),
                "{route}"
            );
            assert_eq!(
                store
                    .hget(b"h", b"untouched", NOW + 20_000)
                    .expect("hget untouched"),
                None,
                "{route}"
            );
        }
    }
}

#[test]
fn hset_preserves_key_ttl_when_its_only_field_deadline_has_elapsed() {
    for route in ["scalar", "batch"] {
        for policy in [MaxmemoryPolicy::Noeviction, MaxmemoryPolicy::AllkeysLfu] {
            let mut store = Store::new();
            store.maxmemory_policy = policy;
            seed_hash(&mut store, b"h", &[(b"field", b"old")]);
            store.hash_field_set_abs_expiry(
                b"h",
                b"field",
                NOW + 100,
                HashFieldTtlCondition::None,
                NOW,
            );
            assert!(store.expire_milliseconds(b"h", 90_000, NOW));

            let added = if route == "scalar" {
                usize::from(
                    store
                        .hset_borrowed_slice(b"h", b"field", b"new", NOW + 1_000)
                        .expect("hset"),
                )
            } else {
                store
                    .hset_borrowed_many(
                        b"h",
                        &[b"field".as_slice(), b"new".as_slice()],
                        NOW + 1_000,
                    )
                    .expect("batch hset")
            };

            assert_eq!(added, 0, "{route}, {policy:?}");
            assert!(store.hash_field_ttls(b"h").is_empty(), "{route}");
            assert_eq!(store.stat_expired_keys, 0, "{route}");
            assert_eq!(store.hash_field_expired_count(b"h"), 0, "{route}");
            assert_eq!(
                store.get_expires_at_ms(b"h", NOW + 1_000),
                Some(NOW + 90_000),
                "{route}"
            );
            assert_eq!(
                store.hget(b"h", b"field", NOW + 20_000).expect("hget"),
                Some(b"new".to_vec()),
                "{route}"
            );
        }
    }
}

#[test]
fn failed_hsetnx_preserves_the_existing_field_deadline() {
    let mut store = Store::new();
    seed_hash(&mut store, b"h", &[(b"field", b"old")]);
    store.hash_field_set_abs_expiry(
        b"h",
        b"field",
        NOW + 1_000,
        HashFieldTtlCondition::None,
        NOW,
    );

    assert!(
        !store
            .hsetnx_borrowed(b"h", b"field", b"new", NOW + 100)
            .expect("hsetnx")
    );
    assert_eq!(
        store.hash_field_ttls(b"h"),
        vec![(b"field".as_slice(), NOW + 1_000)]
    );
    assert_eq!(
        store
            .hget(b"h", b"field", NOW + 100)
            .expect("original field"),
        Some(b"old".to_vec())
    );
    assert_eq!(
        store
            .hget(b"h", b"field", NOW + 1_000)
            .expect("field expires"),
        None
    );
}
