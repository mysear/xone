//! Independent randomized Store model.
//!
//! Existing Store coverage includes `store_block_tests.rs`,
//! `store_scope_handoff_tests.rs`, and `tests/store.rs`, plus service,
//! checkpoint, scope, and recovery modules. This file keeps its model and
//! validation rules separate from production validation.

use super::{owner_scope, store::Store};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use xone_domain::{hash, scope_hash, Amount, Gap, Pool, Record, Snapshot, SnapshotRef};
use xone_kafka_transport::{Cursor, Unit};

#[path = "../tests/orca_support.rs"]
mod orca_fixture;

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Default)]
struct Model {
    persisted: Option<Snapshot>,
    previous: Option<SnapshotRef>,
    previous_history_gaps: Vec<Gap>,
    previous_history_gap_archive: Option<xone_domain::HistoryGapArchiveRef>,
    records: Vec<Record>,
    cursor: Option<Cursor>,
    prepared: Option<Unit>,
    visible: bool,
    revoked: bool,
    uncertain: bool,
    generation_floor: u64,
}

fn fixture() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap()
}
fn heterogeneous_templates(chain_key: &str, slot: u64, timestamp_ms: u64) -> Vec<Pool> {
    static TEMPLATES: OnceLock<Vec<Pool>> = OnceLock::new();
    let templates = TEMPLATES.get_or_init(|| {
        let orca_fixture = orca_fixture::Fixture::new(false);
        let orca = crate::orca::decode_orca_whirlpool(
            &orca_fixture.chain,
            &orca_fixture.pool,
            &orca_fixture.accounts,
            100,
        )
        .unwrap();
        let json: serde_json::Value =
            serde_json::from_str(include_str!("../../../test/contracts/meteora-mm.json")).unwrap();
        let meteora: Pool =
            serde_json::from_value(json["decoder"]["cases"][0]["pool"].clone()).unwrap();
        vec![orca, meteora]
    });
    let mut orca = templates[0].clone();
    orca.chain_key = chain_key.into();
    if let Some(state) = orca.orca_whirlpool.as_mut() {
        state.bank_slot = slot;
        state.bank_unix_timestamp = timestamp_ms / 1000;
    }
    let mut meteora = templates[1].clone();
    meteora.chain_key = chain_key.into();
    if let Some(state) = meteora.meteora.as_mut() {
        state.slot = slot;
        state.timestamp = timestamp_ms / 1000;
    }
    vec![orca, meteora]
}
fn path(seed: u64) -> PathBuf {
    let root = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    root.join(format!(
        "xone-random-store-{}-{seed}-{nonce}",
        std::process::id()
    ))
}
fn durable(store: &Store) -> BTreeMap<Vec<u8>, Vec<u8>> {
    store
        .db
        .iterator(rocksdb::IteratorMode::Start)
        .map(|r| r.unwrap())
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect()
}
fn cursor(n: u64) -> Cursor {
    Cursor {
        topic: "random-store".into(),
        partition: 0,
        offset: n as i64,
    }
}

fn log_uniform_amount(rng: &mut Rng) -> Amount {
    let digits = 1 + rng.range(39) as usize;
    let mut text = String::with_capacity(digits);
    text.push((b'1' + rng.range(9) as u8) as char);
    for _ in 1..digits {
        text.push((b'0' + rng.range(10) as u8) as char);
    }
    text.parse().unwrap()
}

fn mutate_multiple_fields(candidate: &mut Snapshot, current: &Snapshot, rng: &mut Rng) {
    let count = 2 + rng.range(3) as usize;
    let mut chosen = [false; 11];
    let mut changed = 0;
    while changed < count {
        let field = rng.range(chosen.len() as u64) as usize;
        if chosen[field] {
            continue;
        }
        chosen[field] = true;
        changed += 1;
        match field {
            0 => candidate.pools.clear(),
            1 => candidate.reference.schema_version = 0,
            2 => candidate.reference.owner_service.push('x'),
            3 => candidate.reference.owner_assignment_version += 1,
            4 => candidate.reference.online_generation += 1,
            5 => candidate.reference.writer_epoch += 1,
            6 => candidate.reference.block.parent_hash = "multi-parent".into(),
            7 => candidate.reference.block.number_or_slot = current.reference.block.number_or_slot,
            8 => candidate.source = current.source.clone(),
            9 => {
                candidate.history_gaps = vec![Gap {
                    from: 1,
                    to: 2,
                    reason: "random".into(),
                }]
            }
            10 => candidate.reference.adapter_set_hash.push('x'),
            _ => unreachable!(),
        }
    }
}

fn next_generation_gaps(rng: &mut Rng, slot: u64, old: &[Gap]) -> Vec<Gap> {
    let mut mode = rng.range(3);
    let make = |mode: u64| match mode {
        0 => Vec::new(),
        1 => vec![Gap {
            from: slot.saturating_add(100),
            to: slot.saturating_add(100),
            reason: "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN".into(),
        }],
        _ => vec![
            Gap {
                from: slot.saturating_add(100),
                to: slot.saturating_add(101),
                reason: "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN".into(),
            },
            Gap {
                from: slot.saturating_add(200),
                to: slot.saturating_add(200),
                reason: "FINALIZED_HISTORY_SOURCE_SESSION_CONTINUITY_UNPROVEN".into(),
            },
        ],
    };
    let mut gaps = make(mode);
    if gaps == old {
        mode = (mode + 1) % 3;
        gaps = make(mode);
    }
    gaps
}

fn expected_block(old: &Snapshot, next: &Snapshot) -> Option<&'static str> {
    let a = &old.reference;
    let b = &next.reference;
    if next.pools.is_empty() {
        return Some("EMPTY_POOL_SCOPE");
    }
    if b.schema_version != a.schema_version {
        return Some("UNKNOWN_SCHEMA");
    }
    if b.owner_service != a.owner_service
        || b.owner_assignment_version != a.owner_assignment_version
    {
        return Some("OWNER_MISMATCH");
    }
    if b.block.chain_key != a.block.chain_key {
        return Some("BLOCK_CHAIN_MISMATCH");
    }
    if b.online_generation != a.online_generation {
        return Some("BLOCK_GENERATION_MISMATCH");
    }
    if b.writer_epoch != a.writer_epoch {
        return Some("BLOCK_WRITER_EPOCH_MISMATCH");
    }
    if b.canonical_epoch != a.canonical_epoch {
        return Some("BLOCK_CANONICAL_EPOCH_MISMATCH");
    }
    if b.scope_hash != a.scope_hash {
        return Some("BLOCK_SCOPE_MISMATCH");
    }
    if b.adapter_set_hash != a.adapter_set_hash {
        return Some("BLOCK_ADAPTER_MISMATCH");
    }
    if b.journal_seq != a.journal_seq.saturating_add(1) {
        return Some("BLOCK_SEQUENCE_GAP");
    }
    if b.block.parent_hash != a.block.hash {
        return Some("BLOCK_PARENT_MISMATCH");
    }
    if b.block.number_or_slot <= a.block.number_or_slot {
        return Some("BLOCK_SLOT_NOT_INCREASING");
    }
    if next.source == old.source {
        return Some("BLOCK_SOURCE_NOT_NEW");
    }
    if next.history_gaps != old.history_gaps {
        return Some("BLOCK_HISTORY_GAPS_MISMATCH");
    }
    if next.history_gap_archive != old.history_gap_archive {
        return Some("BLOCK_HISTORY_ARCHIVE_MISMATCH");
    }
    None
}
fn next_valid(old: &Snapshot, slot: u64, seq: u64, source: &str) -> Snapshot {
    let mut s = old.clone();
    s.reference.journal_seq = seq;
    s.reference.block.number_or_slot = slot;
    s.reference.block.parent_hash = old.reference.block.hash.clone();
    s.reference.block.hash = hash(&slot).unwrap();
    s.reference.block.timestamp_ms = old.reference.block.timestamp_ms.saturating_add(1000);
    s.source = source.into();
    for p in &mut s.pools {
        if let Some(v) = p.raydium_cpmm.as_mut() {
            v.bank_slot = slot;
            v.bank_unix_timestamp = s.reference.block.timestamp_ms / 1000;
        }
        if let Some(v) = p.orca_whirlpool.as_mut() {
            v.bank_slot = slot;
            v.bank_unix_timestamp = s.reference.block.timestamp_ms / 1000;
        }
        if let Some(v) = p.meteora.as_mut() {
            v.slot = slot;
            v.timestamp = s.reference.block.timestamp_ms / 1000;
        }
        if let Some(v) = p.pump.as_mut() {
            v.slot = slot;
            v.timestamp = s.reference.block.timestamp_ms / 1000;
        }
    }
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s
}
fn sync_bank_context(s: &mut Snapshot) {
    let slot = s.reference.block.number_or_slot;
    let timestamp = s.reference.block.timestamp_ms / 1000;
    for p in &mut s.pools {
        if let Some(v) = p.raydium_cpmm.as_mut() {
            v.bank_slot = slot;
            v.bank_unix_timestamp = timestamp;
        }
        if let Some(v) = p.orca_whirlpool.as_mut() {
            v.bank_slot = slot;
            v.bank_unix_timestamp = timestamp;
        }
        if let Some(v) = p.meteora.as_mut() {
            v.slot = slot;
            v.timestamp = timestamp;
        }
        if let Some(v) = p.pump.as_mut() {
            v.slot = slot;
            v.timestamp = timestamp;
        }
    }
}
fn record(s: &Snapshot, kind: &str) -> Record {
    Record {
        reference: s.reference.clone(),
        kind: kind.into(),
        normalized_facts: None,
        record_id: format!(
            "{}/{}/{}",
            s.reference.block.chain_key, s.reference.online_generation, s.reference.journal_seq
        ),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools.clone(),
    }
}
fn model_commit(m: &mut Model, s: Snapshot, c: Option<Cursor>, kind: &str) {
    m.persisted = Some(s.clone());
    m.previous = Some(s.reference.clone());
    m.previous_history_gaps = s.history_gaps.clone();
    m.previous_history_gap_archive = s.history_gap_archive.clone();
    m.records.push(record(&s, kind));
    if let Some(c) = c {
        m.cursor = Some(c);
    }
    m.prepared = None;
    m.revoked = kind == "ONLINE_SCOPE_REVOKED";
    m.visible = !m.revoked && !m.uncertain;
    m.generation_floor = s.reference.online_generation;
}
fn assert_state(store: &Store, m: &Model) {
    assert_eq!(store.previous(), m.previous);
    assert_eq!(
        store.previous_history_gaps(),
        m.previous_history_gaps.as_slice()
    );
    assert_eq!(
        store.previous_history_gap_archive(),
        m.previous_history_gap_archive.as_ref()
    );
    assert_eq!(
        serde_json::to_vec(&store.journal(0, 1000).unwrap()).unwrap(),
        serde_json::to_vec(&m.records).unwrap()
    );
    assert_eq!(store.persisted_snapshot().unwrap(), m.persisted);
    assert_eq!(store.current().is_some(), m.visible);
    assert_eq!(
        store
            .prepared()
            .unwrap()
            .map(|u| serde_json::to_vec(&u).unwrap()),
        m.prepared.as_ref().map(|u| serde_json::to_vec(u).unwrap())
    );
    assert_eq!(
        store
            .db
            .get(b"online/cursor")
            .unwrap()
            .map(|b| serde_json::from_slice::<Cursor>(&b).unwrap()),
        m.cursor
    );
    match (store.bootstrap_head(), m.visible) {
        (Ok((reference, actual_cursor)), true) => {
            assert_eq!(Some(reference), m.previous);
            assert_eq!(Some(actual_cursor), m.cursor);
        }
        (Err(error), false) => assert_eq!(error.0, "CHAIN_NOT_READY"),
        (Ok(_), false) => panic!("bootstrap_head unexpectedly exposed an invisible head"),
        (Err(error), true) => panic!("bootstrap_head failed while visible: {error:?}"),
    }
}
fn apply_scoped(db: &Arc<Mutex<Store>>, s: Snapshot, c: Cursor, kind: &str) {
    let u = Unit {
        kind: kind.into(),
        snapshot: s,
        normalized_facts: None,
    };
    owner_scope::prepare_test_scope(db.clone(), &u, &c).unwrap_or_else(|e| {
        panic!(
            "scope proof failed seq={} gen={} writer={} canon={} adapter={} source={:?}: {e:?}",
            u.snapshot.reference.journal_seq,
            u.snapshot.reference.online_generation,
            u.snapshot.reference.writer_epoch,
            u.snapshot.reference.canonical_epoch,
            u.snapshot.reference.adapter_set_hash,
            u.snapshot.source
        )
    });
    db.lock().unwrap().prepare(&u).unwrap();
    db.lock().unwrap().apply_prepared(c).unwrap();
}

fn assert_stale_baseline_probe(db: &Arc<Mutex<Store>>, current: &Snapshot, backward: bool) {
    let mut stale = current.clone();
    stale.reference.online_generation = stale.reference.online_generation.saturating_add(1);
    stale.reference.journal_seq = if backward {
        current.reference.journal_seq.saturating_sub(1).max(1)
    } else {
        current.reference.journal_seq
    };
    let mut store = db.lock().unwrap();
    let before_bytes = durable(&store);
    let before_visible = store.current().is_some();
    let error = store.publish_baseline(stale).unwrap_err();
    assert_eq!(error.0, "STALE_BASELINE");
    assert_eq!(durable(&store), before_bytes);
    assert_eq!(store.current().is_some(), before_visible);
}

fn assert_stale_baseline_epoch_probe(
    db: &Arc<Mutex<Store>>,
    current: &Snapshot,
    lower_writer: bool,
) {
    let mut stale = current.clone();
    stale.reference.online_generation = stale.reference.online_generation.saturating_add(1);
    stale.reference.journal_seq = current.reference.journal_seq.saturating_add(1);
    if lower_writer {
        stale.reference.writer_epoch = stale.reference.writer_epoch.saturating_sub(1).max(1);
    } else {
        stale.reference.canonical_epoch = stale.reference.canonical_epoch.saturating_sub(1).max(1);
    }
    let mut store = db.lock().unwrap();
    let before_bytes = durable(&store);
    let before_visible = store.current().is_some();
    let error = store.publish_baseline(stale).unwrap_err();
    assert_eq!(error.0, "STALE_BASELINE");
    assert_eq!(durable(&store), before_bytes);
    assert_eq!(store.current().is_some(), before_visible);
}

fn begin_scope(db: &Arc<Mutex<Store>>, s: &Snapshot) {
    let fence = crate::scope::Fence {
        chain_key: s.reference.block.chain_key.clone(),
        chain_identity: "localnet".into(),
        owner: s.reference.owner_service.clone(),
        assignment: s.reference.owner_assignment_version,
        generation: s.reference.online_generation,
        canonical_epoch: s.reference.canonical_epoch,
        writer_epoch: s.reference.writer_epoch,
        adapter_version: s.reference.adapter_set_hash.clone(),
        schema_version: s.reference.schema_version.to_string(),
    };
    let scope = owner_scope::OwnerScopeStore::new(
        db.clone(),
        crate::scope::FileScopeLimits {
            max_jobs: 16,
            max_account_bytes: 4096,
            max_retained_jobs: 16,
            max_snapshot_bytes: 4 << 20,
            attempt_lease_ms: 60_000,
            max_authority_lease_ms: 60_000,
        },
        Arc::new(xone_observability::now_ms),
        Arc::new(|_| Ok(())),
        None,
    )
    .unwrap();
    scope
        .begin(fence, xone_observability::now_ms().saturating_add(59_000))
        .unwrap();
}

fn run_seed_range(seed_start: u64, seed_end: u64) {
    let mut success = 0usize;
    let mut reject = 0usize;
    let mut action_counts = [0usize; 27];
    let mut interrupted = 0usize;
    let mut reopened_same_generation = 0usize;
    let mut stale_baseline_by_kind = [0usize; 3];
    let mut stale_baseline_epoch = [0usize; 2];
    let mut multi_error_samples = 0usize;
    let mut post_reanchor_success = 0usize;
    let mut three_generation_sequences = 0usize;
    for seed in seed_start..seed_end {
        let path = path(seed);
        let _ = std::fs::remove_dir_all(&path);
        let base = fixture();
        let db = Arc::new(Mutex::new(
            Store::open(&path, "chain-parser-rust", 1).unwrap(),
        ));
        apply_scoped(&db, base.clone(), cursor(1), "ONLINE_BASELINE_COMMIT");
        success += 1;
        let mut m = Model::default();
        model_commit(
            &mut m,
            base.clone(),
            Some(cursor(1)),
            "ONLINE_BASELINE_COMMIT",
        );
        let mut current = base;
        let mut rng = Rng(seed ^ 0x9e3779b97f4a7c15);
        let mut no_live = false;
        let mut generation_count = 1usize;
        let mut reopen_count = 0usize;
        // The last committed unit is used to classify the stale-baseline
        // probe.  The three expected predecessor kinds are baseline,
        // block-commit, and revoked.
        let mut current_kind = "ONLINE_BASELINE_COMMIT";
        assert_state(&db.lock().unwrap(), &m);
        for step in 0..20usize {
            // Keep this coverage independent of action selection and seed
            // partitioning.  It does not add a state-machine step.  The
            // candidate is a newer generation whose journal sequence is
            // equal to, or behind, the preceding unit.
            let kind_index = match current_kind {
                "ONLINE_BASELINE_COMMIT" => Some(0),
                "BLOCK_COMMIT" => Some(1),
                "ONLINE_SCOPE_REVOKED" => Some(2),
                _ => None,
            };
            if let Some(index) = kind_index {
                if stale_baseline_by_kind[index] < 20 {
                    assert_stale_baseline_probe(
                        &db,
                        &current,
                        stale_baseline_by_kind[index] % 2 == 1,
                    );
                    stale_baseline_by_kind[index] += 1;
                }
            }
            // Mutation matrix for the four independent STALE_BASELINE
            // predicates: generation and journal sequence are covered by
            // the probe above, while these two probes isolate writer and
            // canonical epoch regressions with a forward journal sequence.
            for (index, lower_writer) in [true, false].into_iter().enumerate() {
                if stale_baseline_epoch[index] < 20
                    && ((lower_writer && current.reference.writer_epoch > 1)
                        || (!lower_writer && current.reference.canonical_epoch > 1))
                {
                    assert_stale_baseline_epoch_probe(&db, &current, lower_writer);
                    stale_baseline_epoch[index] += 1;
                }
            }
            // Keep the expensive reopen paths explicitly covered while the
            // ordinary state-machine steps remain broadly random.
            let mut action = if seed % 100 < 30 && step < 3 {
                24 + step
            } else {
                rng.range(24) as usize
            };
            if generation_count >= 5 && action == 20 {
                action = 0;
            }
            if reopen_count >= 3 && matches!(action, 24 | 25 | 26) {
                action = 0;
            }
            action_counts[action] += 1;
            let state_before = (action >= 6).then(|| durable(&db.lock().unwrap()));
            let slot = current.reference.block.number_or_slot + 1 + rng.range(1000);
            let seq = current.reference.journal_seq + 1;
            let mut candidate = next_valid(&current, slot, seq, &format!("SRC-{seed}-{step}"));
            match action {
                0..=5 => {
                    if step % 5 == 0 {
                        for pool in &mut candidate.pools {
                            // Raydium/neutral pools expose free reserve fields.
                            // Orca keeps reserves zero and Meteora ties them to
                            // raw vault bytes, so their fixture state is kept
                            // intact to remain Snapshot::validate-legitimate.
                            if pool.raydium_cpmm.is_some()
                                || pool.raydium_clmm.is_some()
                                || (pool.orca_whirlpool.is_none()
                                    && pool.meteora.is_none()
                                    && pool.pump.is_none())
                            {
                                pool.reserve0 = log_uniform_amount(&mut rng);
                                pool.reserve1 = log_uniform_amount(&mut rng);
                            }
                        }
                        candidate.reference.scope_hash = scope_hash(&candidate.pools).unwrap();
                    }
                    if step == 0 {
                        // Current Store accepts an empty source when it differs
                        // from the predecessor. Upstream stream admission is
                        // the component that must establish whether empty
                        // source values can reach Store.
                        candidate.source.clear();
                    }
                    apply_scoped(&db, candidate.clone(), cursor(seq), "BLOCK_COMMIT");
                    model_commit(&mut m, candidate.clone(), Some(cursor(seq)), "BLOCK_COMMIT");
                    current = candidate;
                    current_kind = "BLOCK_COMMIT";
                    success += 1;
                    if current.reference.online_generation > 1 {
                        post_reanchor_success += 1;
                    }
                }
                6..=19 => {
                    let mutation = action - 6;
                    if rng.range(3) == 0 {
                        multi_error_samples += 1;
                        mutate_multiple_fields(&mut candidate, &current, &mut rng);
                    } else {
                        match mutation {
                            0 => candidate.reference.journal_seq += 2,
                            1 => candidate = current.clone(),
                            2 => {
                                candidate = current.clone();
                                candidate.pools[0].reserve0 = "17".parse().unwrap();
                            }
                            3 => candidate.reference.online_generation += 1,
                            4 => candidate.reference.writer_epoch += 1,
                            5 => candidate.reference.block.parent_hash = "bad-parent".into(),
                            6 => {
                                candidate.reference.block.number_or_slot =
                                    current.reference.block.number_or_slot
                            }
                            7 => {
                                candidate.reference.block.number_or_slot =
                                    current.reference.block.number_or_slot.saturating_sub(1)
                            }
                            8 => candidate.source = current.source.clone(),
                            9 => {
                                candidate.history_gaps = vec![Gap {
                                    from: 1,
                                    to: 2,
                                    reason: "random".into(),
                                }]
                            }
                            10 => candidate.reference.adapter_set_hash.push('x'),
                            11 => candidate.reference.canonical_epoch += 1,
                            12 => candidate.reference.owner_service.push('x'),
                            13 => candidate.reference.owner_assignment_version += 1,
                            14 => candidate.reference.schema_version = 0,
                            _ => unreachable!(),
                        }
                    }
                    sync_bank_context(&mut candidate);
                    let expected =
                        expected_block(&current, &candidate).unwrap_or("EMPTY_POOL_SCOPE");
                    let result = db.lock().unwrap().prepare(&Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: candidate,
                        normalized_facts: None,
                    });
                    assert_eq!(result.unwrap_err().0, expected);
                    assert_eq!(durable(&db.lock().unwrap()), state_before.unwrap());
                    reject += 1;
                }
                20 => {
                    let mut next = current.clone();
                    let old_generation_gaps = current.history_gaps.clone();
                    let pool_count = 1 + rng.range(20) as usize;
                    let template = next.pools[0].clone();
                    let future_slot = next.reference.block.number_or_slot + 1;
                    let future_timestamp = next.reference.block.timestamp_ms + 1000;
                    let hetero = heterogeneous_templates(
                        &next.reference.block.chain_key,
                        future_slot,
                        future_timestamp,
                    );
                    let mut pools = vec![template.clone()];
                    if pool_count >= 2 {
                        pools.push(hetero[(seed as usize + step) % 2].clone());
                    }
                    while pools.len() < pool_count {
                        let mut pool = template.clone();
                        pool.pool_id = format!("pool-{seed}-{step}-{}", pools.len());
                        pools.push(pool);
                    }
                    next.pools = pools;
                    next.reference.scope_hash = scope_hash(&next.pools).unwrap();
                    next.reference.online_generation += 1;
                    next.reference.writer_epoch += 1;
                    next.reference.canonical_epoch += 1;
                    next.reference.journal_seq += 1;
                    next.reference.block.parent_hash = current.reference.block.hash.clone();
                    next.reference.block.number_or_slot = future_slot;
                    next.reference.block.timestamp_ms = future_timestamp;
                    next.reference.block.hash =
                        hash(&(seed, step, next.reference.block.number_or_slot)).unwrap();
                    next.source = format!("REANCHOR-{seed}-{step}");
                    next.history_gaps = next_generation_gaps(
                        &mut rng,
                        next.reference.block.number_or_slot,
                        &old_generation_gaps,
                    );
                    begin_scope(&db, &next);
                    apply_scoped(
                        &db,
                        next.clone(),
                        cursor(next.reference.journal_seq),
                        "ONLINE_BASELINE_COMMIT",
                    );
                    model_commit(
                        &mut m,
                        next.clone(),
                        Some(cursor(next.reference.journal_seq)),
                        "ONLINE_BASELINE_COMMIT",
                    );
                    current = next;
                    current_kind = "ONLINE_BASELINE_COMMIT";
                    no_live = false;
                    generation_count += 1;
                    success += 1;

                    // The previous generation's gap declaration is not a
                    // valid same-generation tail after a re-anchor.
                    let stale = {
                        let mut s = next_valid(
                            &current,
                            current.reference.block.number_or_slot + 1,
                            current.reference.journal_seq + 1,
                            &format!("STALE-GAPS-{seed}-{step}"),
                        );
                        s.history_gaps = old_generation_gaps;
                        s
                    };
                    let before_stale = durable(&db.lock().unwrap());
                    let error = db
                        .lock()
                        .unwrap()
                        .prepare(&Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: stale,
                            normalized_facts: None,
                        })
                        .unwrap_err();
                    assert_eq!(error.0, "BLOCK_HISTORY_GAPS_MISMATCH");
                    assert_eq!(durable(&db.lock().unwrap()), before_stale);
                    reject += 1;
                }
                21 => {
                    candidate.pools.clear();
                    candidate.reference.scope_hash = "x".into();
                    let result = db.lock().unwrap().prepare(&Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: candidate,
                        normalized_facts: None,
                    });
                    assert_eq!(result.unwrap_err().0, "EMPTY_POOL_SCOPE");
                    assert_eq!(durable(&db.lock().unwrap()), state_before.unwrap());
                    reject += 1;
                }
                22 => {
                    let u = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: candidate.clone(),
                        normalized_facts: None,
                    };
                    let c = cursor(seq);
                    owner_scope::prepare_test_scope(db.clone(), &u, &c).unwrap();
                    db.lock().unwrap().prepare(&u).unwrap();
                    m.prepared = Some(u.clone());
                    let mut conflict = u.clone();
                    conflict.snapshot.source.push('x');
                    let e = db.lock().unwrap().prepare(&conflict).unwrap_err();
                    assert_eq!(e.0, "PREPARED_CONFLICT");
                    db.lock().unwrap().discard_prepared().unwrap();
                    m.prepared = None;
                    let mut stale = current.clone();
                    stale.reference.journal_seq += 1;
                    let before = durable(&db.lock().unwrap());
                    let e = db.lock().unwrap().publish_baseline(stale).unwrap_err();
                    assert_eq!(e.0, "STALE_BASELINE");
                    assert_eq!(durable(&db.lock().unwrap()), before);
                }
                23 => {
                    let old = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
                    db.lock().unwrap().revoke_local(old.clone()).unwrap();
                    let mut revoked = old;
                    revoked.reference.journal_seq += 1;
                    model_commit(&mut m, revoked.clone(), None, "ONLINE_SCOPE_REVOKED");
                    current = revoked;
                    current_kind = "ONLINE_SCOPE_REVOKED";
                    if stale_baseline_by_kind[2] < 20 {
                        assert_stale_baseline_probe(
                            &db,
                            &current,
                            stale_baseline_by_kind[2] % 2 == 1,
                        );
                        stale_baseline_by_kind[2] += 1;
                    }
                    let blocked = next_valid(
                        &current,
                        current.reference.block.number_or_slot + 1,
                        current.reference.journal_seq + 1,
                        "AFTER-REVOKE",
                    );
                    let before = durable(&db.lock().unwrap());
                    let e = db
                        .lock()
                        .unwrap()
                        .prepare(&Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: blocked,
                            normalized_facts: None,
                        })
                        .unwrap_err();
                    assert_eq!(e.0, "BLOCK_PREDECESSOR_KIND");
                    assert_eq!(durable(&db.lock().unwrap()), before);
                    no_live = true;
                }
                24 => {
                    interrupted += 1;
                    reopen_count += 1;
                    let u = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: candidate.clone(),
                        normalized_facts: None,
                    };
                    let c = cursor(seq);
                    db.lock().unwrap().prepare(&u).unwrap();
                    let e = db.lock().unwrap().apply_prepared(c.clone()).unwrap_err();
                    assert_eq!(e.0, "SCOPE_PROOF_REQUIRED");
                    db.lock().unwrap().discard_prepared().unwrap();
                    owner_scope::prepare_test_scope(db.clone(), &u, &c).unwrap();
                    db.lock().unwrap().prepare(&u).unwrap();
                    m.prepared = Some(u.clone());
                    db.lock().unwrap().reopen().unwrap();
                    m.visible = false;
                    db.lock().unwrap().apply_prepared(c.clone()).unwrap();
                    model_commit(&mut m, candidate.clone(), Some(c), "BLOCK_COMMIT");
                    m.visible = false;
                    current = candidate;
                    current_kind = "BLOCK_COMMIT";
                    no_live = true;
                    success += 1;
                }
                25 => {
                    reopen_count += 1;
                    db.lock().unwrap().mark_uncertain();
                    m.uncertain = true;
                    m.visible = false;
                    let before = durable(&db.lock().unwrap());
                    let e = db
                        .lock()
                        .unwrap()
                        .prepare(&Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: candidate,
                            normalized_facts: None,
                        })
                        .unwrap_err();
                    assert_eq!(e.0, "OWNER_REOPEN_RECONCILE_REQUIRED");
                    assert_eq!(durable(&db.lock().unwrap()), before);
                    db.lock().unwrap().reopen().unwrap();
                    m.uncertain = false;
                    no_live = true;
                }
                26 => {
                    // Prepare a bank-specific unit, reopen, and continue the
                    // same generation with the prepared cursor.
                    reopen_count += 1;
                    let u = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: candidate.clone(),
                        normalized_facts: None,
                    };
                    let c = cursor(seq);
                    owner_scope::prepare_test_scope(db.clone(), &u, &c).unwrap();
                    db.lock().unwrap().prepare(&u).unwrap();
                    db.lock().unwrap().reopen().unwrap();
                    db.lock().unwrap().apply_prepared(c.clone()).unwrap();
                    model_commit(&mut m, candidate.clone(), Some(c), "BLOCK_COMMIT");
                    m.visible = false;
                    current = candidate;
                    current_kind = "BLOCK_COMMIT";
                    reopened_same_generation += 1;
                    success += 1;
                    no_live = true;
                }
                _ => unreachable!(),
            }
            assert_state(&db.lock().unwrap(), &m);
            if no_live && action != 20 {
                let mut next = current.clone();
                let old_generation_gaps = current.history_gaps.clone();
                next.reference.online_generation += 1;
                next.reference.writer_epoch += 1;
                next.reference.canonical_epoch += 1;
                next.reference.journal_seq += 1;
                next.reference.block.parent_hash = current.reference.block.hash.clone();
                next.reference.block.number_or_slot += 1;
                next.reference.block.hash =
                    hash(&(seed, step, next.reference.block.number_or_slot)).unwrap();
                next.reference.block.timestamp_ms += 1000;
                sync_bank_context(&mut next);
                next.source = format!("REANCHOR-{seed}-{step}");
                next.history_gaps = next_generation_gaps(
                    &mut rng,
                    next.reference.block.number_or_slot,
                    &old_generation_gaps,
                );
                begin_scope(&db, &next);
                apply_scoped(
                    &db,
                    next.clone(),
                    cursor(next.reference.journal_seq),
                    "ONLINE_BASELINE_COMMIT",
                );
                model_commit(
                    &mut m,
                    next.clone(),
                    Some(cursor(next.reference.journal_seq)),
                    "ONLINE_BASELINE_COMMIT",
                );
                current = next;
                current_kind = "ONLINE_BASELINE_COMMIT";
                no_live = false;
                generation_count += 1;
                success += 1;

                let stale = {
                    let mut s = next_valid(
                        &current,
                        current.reference.block.number_or_slot + 1,
                        current.reference.journal_seq + 1,
                        &format!("STALE-GAPS-{seed}-{step}"),
                    );
                    s.history_gaps = old_generation_gaps;
                    s
                };
                let before_stale = durable(&db.lock().unwrap());
                let error = db
                    .lock()
                    .unwrap()
                    .prepare(&Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: stale,
                        normalized_facts: None,
                    })
                    .unwrap_err();
                assert_eq!(error.0, "BLOCK_HISTORY_GAPS_MISMATCH");
                assert_eq!(durable(&db.lock().unwrap()), before_stale);
                reject += 1;
                assert_state(&db.lock().unwrap(), &m);
            }
        }
        if generation_count >= 3 {
            three_generation_sequences += 1;
        }
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
    assert!(success >= 650, "successes={success}");
    assert!(reject >= 10, "rejects={reject}");
    assert!(interrupted >= 10, "interrupted={interrupted}");
    assert!(
        action_counts.iter().all(|n| *n >= 10),
        "action_counts={action_counts:?}"
    );
    assert!(
        multi_error_samples >= 30,
        "multi_error_samples={multi_error_samples}"
    );
    assert!(
        post_reanchor_success >= 180,
        "post_reanchor_success={post_reanchor_success}"
    );
    assert!(
        three_generation_sequences >= 15,
        "three_generation_sequences={three_generation_sequences}"
    );
    assert!(
        reopened_same_generation >= 10,
        "reopened_same_generation={reopened_same_generation}"
    );
    assert!(
        stale_baseline_by_kind.iter().all(|count| *count >= 20),
        "stale_baseline_by_kind={stale_baseline_by_kind:?}"
    );
    assert!(
        stale_baseline_epoch.iter().all(|count| *count >= 20),
        "stale_baseline_epoch={stale_baseline_epoch:?}"
    );
}

#[test]
fn fixed_seed_random_store_model_0_100() {
    run_seed_range(0, 100);
}

#[test]
fn fixed_seed_random_store_model_100_200() {
    run_seed_range(100, 200);
}

#[test]
fn fixed_seed_random_store_model_200_300() {
    run_seed_range(200, 300);
}
