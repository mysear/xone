//! Independent randomized model for the three recovery boundaries that are
//! deliberately separate from the journal cursor model in `journal_model.rs`.
//! The model records only the published reference, archive floor and whether
//! the current pool group has searchable edges.  It never calls Replica's
//! admission predicates.
//!
//! The rules exercised here follow XONE_SYSTEM_DESIGN.md §9.1-§9.6,
//! §9.24-§9.25 and §10.1-§10.5 for history-gap watermarks, four-field cursor
//! fencing, atomic publication, reorg and generation barriers, quote
//! capability, and complete checkpoint manifests.  The implementation anchors
//! are state-replica/src/lib.rs:476-496, :539-546, :590-594, :688-690, and
//! :848-859.

use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{hash, scope_hash, HistoryGapArchiveRef, Pool, Record, Snapshot, SnapshotRef};
use xone_state_replica::Replica;

const SOLANA: &str = "solana:localnet";

fn solana_baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap()
}

fn solana_multi_baseline() -> Snapshot {
    let mut snapshot = solana_baseline();
    let template = snapshot.pools[0].clone();
    for index in 0..4 {
        let mut data = template.clone().into_data();
        data.chain_key = SOLANA.into();
        data.pool_id = format!("{}-{index}", data.pool_id);
        snapshot.pools.push(Pool::from(data));
    }
    snapshot.reference.owner_service = "chain-parser-rust".into();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    snapshot
}

fn record(snapshot: &Snapshot) -> Record {
    record_kind(snapshot, "BLOCK_COMMIT")
}

fn record_kind(snapshot: &Snapshot, kind: &str) -> Record {
    Record {
        reference: snapshot.reference.clone(),
        kind: kind.into(),
        normalized_facts: None,
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        pools: snapshot.pools.clone(),
    }
}

fn advance(mut snapshot: Snapshot, serial: u64) -> Snapshot {
    snapshot.reference.journal_seq += 1;
    snapshot.reference.block.number_or_slot += 1;
    snapshot.reference.block.parent_hash = snapshot.reference.block.hash.clone();
    snapshot.reference.block.hash = format!("0x{serial:064x}");
    snapshot
}

fn blocked(snapshot: &Snapshot) -> Snapshot {
    let mut next = snapshot.clone();
    for pool in &mut next.pools {
        pool.clone_from(&Pool::from({
            let mut data = pool.clone().into_data();
            data.token_behavior = "blocked".into();
            data
        }));
    }
    next.reference.scope_hash = scope_hash(&next.pools).unwrap();
    next
}

fn archive(snapshot: &Snapshot, through: u64, byte: char) -> Snapshot {
    let mut next = snapshot.clone();
    next.history_gap_archive = Some(HistoryGapArchiveRef {
        through,
        sha256: std::iter::repeat(byte).take(64).collect(),
    });
    next
}

#[derive(Clone, Debug)]
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
    fn choice(&mut self, n: u64) -> u64 {
        (self.next() >> 32) % n
    }
}

fn error_code(result: xone_domain::Result<()>) -> Option<String> {
    result.err().map(|error| error.0)
}

#[derive(Debug, PartialEq, Eq)]
struct ReplicaState {
    reference: Option<SnapshotRef>,
    pools: Option<Vec<Pool>>,
    last: Option<SnapshotRef>,
    barrier: bool,
    valid: Option<bool>,
    ready: bool,
    excluded: BTreeMap<String, String>,
    adjacency_empty: bool,
}

fn state(replica: &Replica, chain: &str) -> ReplicaState {
    let view = replica.diagnostic_view(chain).unwrap();
    ReplicaState {
        reference: Some(view.reference.clone()),
        pools: Some((*view.pools).clone()),
        last: replica.last_reference(chain).unwrap(),
        barrier: replica.reorg_pending(chain).unwrap(),
        valid: Some(view.is_valid()),
        ready: replica.view(chain).is_ok(),
        excluded: view.graph.excluded_pools.clone(),
        adjacency_empty: view.graph.adjacency.is_empty(),
    }
}

#[derive(Clone, Debug)]
struct FloorModel {
    reference: SnapshotRef,
    digest: String,
}

#[derive(Clone, Debug)]
struct UnifiedModel {
    head: Snapshot,
    last: SnapshotRef,
    barrier: Option<Record>,
    valid: bool,
    journal_conflict: bool,
    floor: Option<FloorModel>,
    archive: Option<HistoryGapArchiveRef>,
    all_excluded: bool,
    head_kind: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExpectedOutcome {
    Accepted,
    Error(&'static str),
}

fn snapshot_digest(snapshot: &Snapshot) -> String {
    hash(&(
        &snapshot.pools,
        &snapshot.history_gap_archive,
        snapshot
            .history_gap_archive
            .as_ref()
            .map(|_| &snapshot.history_gaps),
    ))
    .unwrap()
}

fn blocked_some(snapshot: &Snapshot, index: usize) -> Snapshot {
    let mut next = snapshot.clone();
    if let Some(pool) = next.pools.get_mut(index) {
        let mut data = pool.clone().into_data();
        data.token_behavior = "blocked".into();
        pool.clone_from(&Pool::from(data));
    }
    next.reference.scope_hash = scope_hash(&next.pools).unwrap();
    next
}

impl UnifiedModel {
    fn archive_regresses(&self, next: &Snapshot) -> bool {
        let Some(previous) = &self.archive else {
            return false;
        };
        next.history_gap_archive.as_ref().is_none_or(|candidate| {
            candidate.through < previous.through
                || (candidate.through == previous.through && candidate.sha256 != previous.sha256)
        })
    }

    fn baseline(&mut self, next: Snapshot, empty_graph: bool) -> ExpectedOutcome {
        if let Some(floor) = &self.floor {
            let r = &next.reference;
            let f = &floor.reference;
            if r.canonical_epoch < f.canonical_epoch
                || r.online_generation < f.online_generation
                || r.writer_epoch < f.writer_epoch
                || r.journal_seq < f.journal_seq
                || (r.online_generation == f.online_generation
                    && (r.scope_hash != f.scope_hash || r.adapter_set_hash != f.adapter_set_hash))
            {
                return ExpectedOutcome::Error("STALE_BASELINE");
            }
            if r.journal_seq == f.journal_seq && (r != f || snapshot_digest(&next) != floor.digest)
            {
                return ExpectedOutcome::Error("SNAPSHOT_CONTENT_CONFLICT");
            }
        }
        if let Some(begin) = &self.barrier {
            if next.reference.online_generation <= begin.reference.online_generation
                || next.reference.journal_seq <= begin.reference.journal_seq
                || next.reference.canonical_epoch < begin.reference.canonical_epoch
                || next.reference.writer_epoch < begin.reference.writer_epoch
            {
                return ExpectedOutcome::Error("REORG_IN_PROGRESS");
            }
        }
        if self.archive_regresses(&next) {
            return ExpectedOutcome::Error("HISTORY_GAP_ARCHIVE_REGRESSION");
        }
        if empty_graph {
            self.floor = Some(FloorModel {
                reference: next.reference.clone(),
                digest: snapshot_digest(&next),
            });
            self.valid = false;
            return ExpectedOutcome::Error("NO_QUOTE_CAPABLE_SCOPE");
        }
        self.head = next.clone();
        self.last = next.reference.clone();
        self.archive = next.history_gap_archive.clone();
        self.barrier = None;
        self.floor = None;
        self.valid = true;
        self.journal_conflict = false;
        self.all_excluded = false;
        self.head_kind = None;
        ExpectedOutcome::Accepted
    }

    fn apply(&mut self, record: &Record) -> ExpectedOutcome {
        if self.floor.is_some() {
            return ExpectedOutcome::Error("REANCHOR_REQUIRED");
        }
        if let Some(begin) = self.barrier.clone() {
            if self.journal_conflict {
                return ExpectedOutcome::Error("REANCHOR_REQUIRED");
            }
            if record.reference.journal_seq == begin.reference.journal_seq
                && record.kind == begin.kind
                && record.reference == begin.reference
                && record.pools == begin.pools
            {
                return ExpectedOutcome::Accepted;
            }
            if begin.kind == "ONLINE_SCOPE_REVOKED"
                && record.kind == "REORG_BEGIN"
                && record.reference.journal_seq == begin.reference.journal_seq + 1
                && record.reference.canonical_epoch == self.head.reference.canonical_epoch + 1
                && record.reference.block == self.head.reference.block
                && record.pools == self.head.pools
            {
                self.barrier = Some(record.clone());
                self.last = record.reference.clone();
                return ExpectedOutcome::Accepted;
            }
            if begin.kind == "REORG_BEGIN"
                && record.kind == "REORG_COMMIT"
                && record.reference.journal_seq == begin.reference.journal_seq + 1
                && record.reference.canonical_epoch == begin.reference.canonical_epoch
                && record.reference.online_generation == begin.reference.online_generation
                && record.reference.writer_epoch == begin.reference.writer_epoch
                && record.reference.scope_hash == begin.reference.scope_hash
                && record.reference.adapter_set_hash == begin.reference.adapter_set_hash
                && record.pools == begin.pools
            {
                self.head = Snapshot {
                    reference: record.reference.clone(),
                    pools: record.pools.clone(),
                    history_gaps: self.head.history_gaps.clone(),
                    history_gap_archive: self.head.history_gap_archive.clone(),
                    source: self.head.source.clone(),
                };
                self.last = record.reference.clone();
                self.barrier = None;
                self.valid = true;
                self.journal_conflict = false;
                self.all_excluded = record
                    .pools
                    .iter()
                    .all(|pool| pool.token_behavior == "blocked");
                return ExpectedOutcome::Accepted;
            }
            if record.reference.journal_seq == begin.reference.journal_seq {
                self.valid = false;
                self.journal_conflict = true;
                return ExpectedOutcome::Error("DUPLICATE_CONTENT_CONFLICT");
            }
            self.valid = false;
            return ExpectedOutcome::Error(if begin.kind == "REORG_BEGIN" {
                "REORG_COMMIT_MISMATCH"
            } else {
                "REORG_BEGIN_MISMATCH"
            });
        }
        if record.reference.writer_epoch < self.head.reference.writer_epoch {
            return ExpectedOutcome::Error("WRITER_FENCED");
        }
        if record.reference.journal_seq == self.head.reference.journal_seq {
            if self
                .head_kind
                .as_ref()
                .is_none_or(|kind| kind == &record.kind)
                && record.reference == self.head.reference
                && record.pools == self.head.pools
            {
                return if self.valid {
                    ExpectedOutcome::Accepted
                } else {
                    ExpectedOutcome::Error("REANCHOR_REQUIRED")
                };
            }
            self.valid = false;
            self.journal_conflict = true;
            return ExpectedOutcome::Error("DUPLICATE_CONTENT_CONFLICT");
        }
        if record.reference.journal_seq != self.head.reference.journal_seq + 1 {
            return ExpectedOutcome::Error("JOURNAL_SEQUENCE_GAP");
        }
        if record.reference.online_generation != self.head.reference.online_generation {
            return ExpectedOutcome::Error("GENERATION_MISMATCH");
        }
        if record.kind == "REORG_COMMIT" {
            return ExpectedOutcome::Error("REORG_BEGIN_REQUIRED");
        }
        if record.kind == "REORG_BEGIN" {
            if record.reference.canonical_epoch != self.head.reference.canonical_epoch + 1
                || record.reference.block != self.head.reference.block
                || record.pools != self.head.pools
            {
                return ExpectedOutcome::Error("REORG_BEGIN_MISMATCH");
            }
            self.barrier = Some(record.clone());
            self.last = record.reference.clone();
            self.valid = false;
            return ExpectedOutcome::Accepted;
        }
        if record.kind == "ONLINE_SCOPE_REVOKED" {
            if record.reference.canonical_epoch != self.head.reference.canonical_epoch
                || record.reference.block != self.head.reference.block
                || record.pools != self.head.pools
            {
                return ExpectedOutcome::Error("SCOPE_REVOCATION_MISMATCH");
            }
            self.barrier = Some(record.clone());
            self.last = record.reference.clone();
            self.valid = false;
            return ExpectedOutcome::Accepted;
        }
        if record.kind != "BLOCK_COMMIT"
            || record.reference.canonical_epoch != self.head.reference.canonical_epoch
            || !record.reference.block.extends(&self.head.reference.block)
            || record.reference.scope_hash != self.head.reference.scope_hash
        {
            return ExpectedOutcome::Error("BLOCK_CONTINUITY");
        }
        if !self.valid {
            return ExpectedOutcome::Error("REANCHOR_REQUIRED");
        }
        self.head = Snapshot {
            reference: record.reference.clone(),
            pools: record.pools.clone(),
            history_gaps: self.head.history_gaps.clone(),
            history_gap_archive: self.head.history_gap_archive.clone(),
            source: self.head.source.clone(),
        };
        self.last = record.reference.clone();
        self.all_excluded = record
            .pools
            .iter()
            .all(|pool| pool.token_behavior == "blocked");
        ExpectedOutcome::Accepted
    }
}

fn apply_expected(replica: &Replica, model: &mut UnifiedModel, record: Record) -> ExpectedOutcome {
    let applied_kind = record.kind.clone();
    let expected = model.apply(&record);
    let kind = record.kind.clone();
    let sequence = record.reference.journal_seq;
    let actual = replica.apply(record);
    match (expected, actual) {
        (ExpectedOutcome::Accepted, Ok(())) => {
            model.head_kind = Some(applied_kind);
            expected
        }
        (ExpectedOutcome::Error(want), Err(error)) => {
            assert_eq!(error.0, want, "kind={kind} seq={sequence} model={model:?}");
            expected
        }
        (want, got) => panic!(
            "model/replica mismatch kind={} seq={} want={want:?} got={got:?}",
            kind, sequence
        ),
    }
}

#[test]
fn single_replica_random_actions_cover_recovery_interactions() {
    let mut initial = archive(&solana_multi_baseline(), 100, 'a');
    // Keep room for a valid sequence-lower floor candidate. Snapshot
    // validation rejects journal sequence zero before RecoveryFloor can
    // classify it as stale.
    initial.reference.journal_seq = 100;
    initial.reference.canonical_epoch = 100;
    initial.reference.online_generation = 100;
    initial.reference.writer_epoch = 100;
    let replica = Replica::new(vec![(SOLANA.into(), "chain-parser-rust".into(), 1)]);
    replica.install_baseline(initial.clone()).unwrap();
    let mut model = UnifiedModel {
        head: initial.clone(),
        last: initial.reference.clone(),
        barrier: None,
        valid: true,
        journal_conflict: false,
        floor: None,
        archive: initial.history_gap_archive.clone(),
        all_excluded: false,
        head_kind: None,
    };
    let mut rng = Lcg(0x6a91_2026_1228);
    let mut serial = 50_000;
    let mut counts = BTreeMap::<&'static str, usize>::new();

    for _ in 0..20_000 {
        serial += 1;
        let choice = rng.choice(17);
        if let Some(begin) = model.barrier.clone() {
            // A pending floor cannot be installed while a barrier exists. The
            // install path checks an existing floor first and then the barrier
            // at lib.rs:486-496. This candidate demonstrates the incompatible
            // combination without mutating either state.
            let mut floor_candidate = blocked(&model.head);
            floor_candidate.reference = begin.reference.clone();
            assert_eq!(
                model.baseline(floor_candidate.clone(), true),
                ExpectedOutcome::Error("REORG_IN_PROGRESS")
            );
            assert_eq!(
                error_code(replica.install_baseline(floor_candidate)),
                Some("REORG_IN_PROGRESS".into())
            );
            *counts.entry("floor_barrier_incompatible").or_default() += 1;
            if choice % 4 == 0 {
                let mut recovered = advance(model.head.clone(), serial);
                recovered.reference.online_generation = begin.reference.online_generation + 1;
                recovered.reference.journal_seq = begin.reference.journal_seq + 1;
                recovered.reference.canonical_epoch = begin.reference.canonical_epoch;
                recovered.reference.writer_epoch = begin.reference.writer_epoch;
                if model.all_excluded {
                    recovered.pools = initial.pools.clone();
                    recovered.reference.scope_hash = scope_hash(&recovered.pools).unwrap();
                }
                recovered = archive(
                    &recovered,
                    model.archive.as_ref().map_or(101, |a| a.through + 1),
                    'b',
                );
                let expected = model.baseline(recovered.clone(), false);
                assert_eq!(
                    expected,
                    ExpectedOutcome::Accepted,
                    "all exclusion mismatch model={model:?}"
                );
                replica.restore_owner_checkpoint(recovered.clone()).unwrap();
                *counts.entry("archive_barrier_recover").or_default() += 1;
            } else if choice % 4 == 1 && begin.kind == "REORG_BEGIN" {
                let mut commit = begin.clone();
                commit.kind = "REORG_COMMIT".into();
                commit.reference.journal_seq += 1;
                let expected = apply_expected(&replica, &mut model, commit);
                match expected {
                    ExpectedOutcome::Accepted => {
                        *counts.entry("reorg_commit_accept").or_default() += 1;
                    }
                    ExpectedOutcome::Error("REANCHOR_REQUIRED") => {
                        *counts.entry("reorg_commit_reanchor_reject").or_default() += 1;
                    }
                    other => panic!("unexpected reorg commit outcome {other:?}"),
                }
            } else {
                let mut bad = begin.clone();
                bad.reference.journal_seq += 2;
                let _ = apply_expected(&replica, &mut model, bad);
                *counts.entry("barrier_reject").or_default() += 1;
            }
        } else if let Some(floor) = model.floor.clone() {
            // A pending floor and a barrier cannot coexist. install checks the
            // floor before the barrier at lib.rs:486-496, while apply rejects
            // every pending-floor write at lib.rs:688-690 with REANCHOR_REQUIRED.
            match choice % 10 {
                0 => {
                    let mut candidate = advance(model.head.clone(), serial);
                    candidate.reference.canonical_epoch = floor.reference.canonical_epoch;
                    candidate.reference.online_generation = floor.reference.online_generation;
                    candidate.reference.writer_epoch = floor.reference.writer_epoch;
                    candidate.reference.journal_seq = floor.reference.journal_seq + 1;
                    if model.all_excluded {
                        candidate.pools = initial.pools.clone();
                        candidate.reference.scope_hash = scope_hash(&candidate.pools).unwrap();
                    }
                    candidate = archive(
                        &candidate,
                        model.archive.as_ref().map_or(101, |a| a.through + 1),
                        'b',
                    );
                    let expected = model.baseline(candidate.clone(), false);
                    assert_eq!(expected, ExpectedOutcome::Accepted);
                    replica.restore_owner_checkpoint(candidate).unwrap();
                    *counts.entry("floor_checkpoint_accept").or_default() += 1;
                }
                1 | 5..=8 => {
                    let mut candidate = advance(model.head.clone(), serial);
                    candidate.reference.canonical_epoch = floor.reference.canonical_epoch;
                    candidate.reference.online_generation = floor.reference.online_generation;
                    candidate.reference.writer_epoch = floor.reference.writer_epoch;
                    candidate.reference.journal_seq = floor.reference.journal_seq + 1;
                    let key = match choice % 4 {
                        1 => {
                            if floor.reference.canonical_epoch > 1 {
                                candidate.reference.canonical_epoch -= 1;
                            } else {
                                candidate.reference.journal_seq =
                                    floor.reference.journal_seq.saturating_sub(1);
                            }
                            "floor_reject_canonical"
                        }
                        2 => {
                            candidate.reference.online_generation =
                                candidate.reference.online_generation.saturating_sub(1);
                            "floor_reject_generation"
                        }
                        3 => {
                            if floor.reference.writer_epoch > 1 {
                                candidate.reference.writer_epoch -= 1;
                            } else {
                                candidate.reference.journal_seq =
                                    floor.reference.journal_seq.saturating_sub(1);
                            }
                            "floor_reject_writer"
                        }
                        _ => {
                            candidate.reference.journal_seq =
                                candidate.reference.journal_seq.saturating_sub(2);
                            "floor_reject_sequence"
                        }
                    };
                    let expected = model.baseline(candidate.clone(), false);
                    assert!(
                        matches!(expected, ExpectedOutcome::Error("STALE_BASELINE")),
                        "floor mode {key} produced {expected:?} candidate={candidate:?} floor={floor:?}"
                    );
                    let actual = replica.install_baseline(candidate);
                    assert_eq!(error_code(actual), Some("STALE_BASELINE".into()));
                    *counts.entry(key).or_default() += 1;
                }
                2 => {
                    let advanced = advance(model.head.clone(), serial);
                    let mut candidate = blocked(&advanced);
                    candidate.reference = floor.reference.clone();
                    let expected = model.baseline(candidate.clone(), true);
                    assert_eq!(expected, ExpectedOutcome::Error("NO_QUOTE_CAPABLE_SCOPE"));
                    assert_eq!(
                        error_code(replica.install_baseline(candidate)),
                        Some("NO_QUOTE_CAPABLE_SCOPE".into())
                    );
                    *counts.entry("floor_repeat_empty").or_default() += 1;
                }
                3 => {
                    let advanced = advance(model.head.clone(), serial);
                    let mut candidate = blocked(&advanced);
                    candidate.reference.canonical_epoch = floor.reference.canonical_epoch;
                    candidate.reference.online_generation = floor.reference.online_generation;
                    candidate.reference.writer_epoch = floor.reference.writer_epoch;
                    candidate.reference.journal_seq = floor.reference.journal_seq + 2;
                    let expected = model.baseline(candidate.clone(), true);
                    assert_eq!(expected, ExpectedOutcome::Error("NO_QUOTE_CAPABLE_SCOPE"));
                    assert_eq!(
                        error_code(replica.install_baseline(candidate)),
                        Some("NO_QUOTE_CAPABLE_SCOPE".into())
                    );
                    *counts.entry("floor_raise_empty").or_default() += 1;
                }
                4 => {
                    let mut candidate = advance(model.head.clone(), serial);
                    candidate.reference.canonical_epoch = floor.reference.canonical_epoch;
                    candidate.reference.online_generation = floor.reference.online_generation + 1;
                    candidate.reference.writer_epoch = floor.reference.writer_epoch + 1;
                    candidate.reference.journal_seq = floor.reference.journal_seq + 1;
                    if model.all_excluded {
                        candidate.pools = initial.pools.clone();
                        candidate.reference.scope_hash = scope_hash(&candidate.pools).unwrap();
                    }
                    candidate = archive(
                        &candidate,
                        model.archive.as_ref().map_or(101, |a| a.through + 1),
                        'b',
                    );
                    assert_eq!(
                        model.baseline(candidate.clone(), false),
                        ExpectedOutcome::Accepted
                    );
                    replica.restore_owner_checkpoint(candidate).unwrap();
                    *counts.entry("floor_generation_accept").or_default() += 1;
                }
                _ => {
                    let mut record = record(&model.head);
                    record.reference.journal_seq += 1;
                    let _ = apply_expected(&replica, &mut model, record);
                    *counts.entry("floor_record_reject").or_default() += 1;
                }
            }
        } else if choice < 5 {
            let mut next = advance(model.head.clone(), serial);
            next.reference.online_generation += 1;
            if model.all_excluded {
                next.pools = initial.pools.clone();
                next.reference.scope_hash = scope_hash(&next.pools).unwrap();
            }
            let (kind, byte, through, key) = match choice {
                0 => (
                    "forward",
                    'b',
                    model.archive.as_ref().unwrap().through + 1,
                    "archive_forward_accept",
                ),
                1 => (
                    "same",
                    'a',
                    model.archive.as_ref().unwrap().through,
                    "archive_same_accept",
                ),
                2 => (
                    "same_bad",
                    'c',
                    model.archive.as_ref().unwrap().through,
                    "archive_same_reject",
                ),
                3 => (
                    "lower",
                    'd',
                    model.archive.as_ref().unwrap().through - 1,
                    "archive_lower_reject",
                ),
                _ => ("missing", 'a', 0, "archive_missing_reject"),
            };
            if kind != "missing" {
                next = archive(&next, through, byte);
            } else {
                next.history_gap_archive = None;
            }
            let expected = model.baseline(next.clone(), false);
            let actual = replica.install_baseline(next.clone());
            match expected {
                ExpectedOutcome::Accepted => {
                    assert!(
                        actual.is_ok(),
                        "archive accepted model but replica rejected {:?}",
                        error_code(actual)
                    );
                    *counts.entry(key).or_default() += 1;
                }
                ExpectedOutcome::Error(code) => {
                    assert_eq!(error_code(actual), Some(code.into()));
                    *counts.entry(key).or_default() += 1;
                }
            }
        } else if choice == 5 {
            if model.valid {
                let mut empty = blocked(&advance(model.head.clone(), serial));
                empty.reference.online_generation += 1;
                empty.reference.writer_epoch += 1;
                let expected = model.baseline(empty.clone(), true);
                assert_eq!(expected, ExpectedOutcome::Error("NO_QUOTE_CAPABLE_SCOPE"));
                assert_eq!(
                    error_code(replica.install_baseline(empty)),
                    Some("NO_QUOTE_CAPABLE_SCOPE".into())
                );
                *counts.entry("floor_empty_reject").or_default() += 1;
            } else {
                let mut checkpoint = advance(model.head.clone(), serial);
                checkpoint.pools = initial.pools.clone();
                checkpoint.reference.scope_hash = scope_hash(&checkpoint.pools).unwrap();
                assert_eq!(
                    model.baseline(checkpoint.clone(), false),
                    ExpectedOutcome::Accepted
                );
                replica.restore_owner_checkpoint(checkpoint).unwrap();
            }
        } else if choice == 6 {
            if !replica.diagnostic_view(SOLANA).unwrap().is_valid() {
                let was_excluded = model.all_excluded;
                let mut checkpoint = advance(model.head.clone(), serial);
                checkpoint.pools = initial.pools.clone();
                checkpoint.reference.scope_hash = scope_hash(&checkpoint.pools).unwrap();
                assert_eq!(
                    model.baseline(checkpoint.clone(), false),
                    ExpectedOutcome::Accepted
                );
                replica.restore_owner_checkpoint(checkpoint).unwrap();
                if was_excluded {
                    *counts.entry("all_exclusion_restart").or_default() += 1;
                }
            } else {
                let next = blocked_some(&advance(model.head.clone(), serial), 0);
                let expected = apply_expected(&replica, &mut model, record(&next));
                assert_eq!(expected, ExpectedOutcome::Accepted);
                *counts.entry("partial_exclusion_accept").or_default() += 1;
            }
        } else if choice == 7 {
            let was_excluded = model.all_excluded;
            let old_view = replica.diagnostic_view(SOLANA).unwrap();
            let old_valid = old_view.is_valid();
            let next = blocked(&advance(model.head.clone(), serial));
            let expected = apply_expected(&replica, &mut model, record(&next));
            match expected {
                ExpectedOutcome::Accepted => {
                    *counts.entry("all_exclusion_accept").or_default() += 1;
                }
                ExpectedOutcome::Error("REANCHOR_REQUIRED") => {
                    *counts.entry("all_exclusion_reanchor_reject").or_default() += 1;
                }
                other => panic!("unexpected whole-exclusion outcome {other:?}"),
            }
            if !was_excluded && old_valid && expected == ExpectedOutcome::Accepted {
                assert!(
                    !old_view.is_valid(),
                    "pool admission change must fence old handle"
                );
            }
        } else if choice == 8 {
            let mut conflict = record(&model.head);
            conflict.pools[0].reserve0 = "999999".parse().unwrap();
            conflict.payload_hash = hash(&conflict.pools).unwrap();
            let expected = apply_expected(&replica, &mut model, conflict);
            assert_eq!(
                expected,
                ExpectedOutcome::Error("DUPLICATE_CONTENT_CONFLICT")
            );
            if model.all_excluded {
                *counts.entry("all_exclusion_conflict_reject").or_default() += 1;
            } else {
                *counts.entry("duplicate_conflict_reject").or_default() += 1;
            }
        } else if choice == 9 {
            let mut begin = model.head.clone();
            begin.reference.journal_seq += 1;
            begin.reference.canonical_epoch += 1;
            let expected = apply_expected(&replica, &mut model, record_kind(&begin, "REORG_BEGIN"));
            if expected == ExpectedOutcome::Accepted && model.all_excluded {
                *counts.entry("all_exclusion_reorg").or_default() += 1;
            }
        } else if choice == 10 {
            let was_excluded = model.all_excluded;
            replica.suspend(SOLANA);
            model.valid = false;
            let mut checkpoint = advance(model.head.clone(), serial);
            checkpoint.reference.online_generation += 1;
            if model.all_excluded {
                checkpoint.pools = initial.pools.clone();
                checkpoint.reference.scope_hash = scope_hash(&checkpoint.pools).unwrap();
            }
            let expected = model.baseline(checkpoint.clone(), false);
            assert_eq!(expected, ExpectedOutcome::Accepted);
            replica.restore_owner_checkpoint(checkpoint).unwrap();
            if was_excluded {
                *counts.entry("all_exclusion_restart").or_default() += 1;
            }
        } else if choice == 11 {
            let mut gap = advance(model.head.clone(), serial);
            gap.reference.journal_seq += 2;
            let expected = apply_expected(&replica, &mut model, record(&gap));
            assert_eq!(expected, ExpectedOutcome::Error("JOURNAL_SEQUENCE_GAP"));
        } else if choice == 12 {
            let mut old_writer = advance(model.head.clone(), serial);
            old_writer.reference.writer_epoch = model.head.reference.writer_epoch - 1;
            let expected = apply_expected(&replica, &mut model, record(&old_writer));
            assert_eq!(expected, ExpectedOutcome::Error("WRITER_FENCED"));
            *counts.entry("old_writer_reject").or_default() += 1;
        } else if choice == 13 {
            let mut generation = advance(model.head.clone(), serial);
            if model.valid {
                generation.reference.online_generation += 1;
            }
            let expected = apply_expected(&replica, &mut model, record(&generation));
            let wanted = if model.valid {
                ExpectedOutcome::Error("GENERATION_MISMATCH")
            } else {
                ExpectedOutcome::Error("REANCHOR_REQUIRED")
            };
            assert_eq!(expected, wanted);
        } else if choice == 14 {
            let mut revoked = record(&model.head);
            revoked.kind = "ONLINE_SCOPE_REVOKED".into();
            revoked.reference.journal_seq += 1;
            let expected = apply_expected(&replica, &mut model, revoked);
            assert_eq!(expected, ExpectedOutcome::Accepted);
            *counts.entry("scope_revocation_accept").or_default() += 1;
        } else if choice == 15 {
            let mut commit = record(&model.head);
            commit.kind = "REORG_COMMIT".into();
            commit.reference.journal_seq += 1;
            let expected = apply_expected(&replica, &mut model, commit);
            assert_eq!(expected, ExpectedOutcome::Error("REORG_BEGIN_REQUIRED"));
            *counts.entry("reorg_commit_reject").or_default() += 1;
        } else {
            let correct = model
                .head_kind
                .clone()
                .unwrap_or_else(|| "BLOCK_COMMIT".into());
            let kind = if rng.choice(2) == 0 {
                correct
            } else if correct == "BLOCK_COMMIT" {
                "REORG_COMMIT".into()
            } else {
                "BLOCK_COMMIT".into()
            };
            let duplicate = record_kind(&model.head, &kind);
            let expected = apply_expected(&replica, &mut model, duplicate);
            match expected {
                ExpectedOutcome::Accepted => *counts.entry("duplicate_accept").or_default() += 1,
                ExpectedOutcome::Error("REANCHOR_REQUIRED") => {
                    *counts.entry("duplicate_reanchor_reject").or_default() += 1
                }
                ExpectedOutcome::Error("DUPLICATE_CONTENT_CONFLICT") => {
                    *counts.entry("duplicate_kind_conflict").or_default() += 1
                }
                other => panic!("unexpected duplicate outcome {other:?}"),
            }
        }

        let after = state(&replica, SOLANA);
        assert_eq!(after.reference, Some(model.head.reference.clone()));
        assert_eq!(after.pools, Some(model.head.pools.clone()));
        assert_eq!(
            after.last,
            Some(model.last.clone()),
            "last cursor mismatch choice={choice} model={model:?} after={after:?}"
        );
        let expected_excluded: BTreeSet<_> = model
            .head
            .pools
            .iter()
            .filter(|pool| pool.token_behavior == "blocked")
            .map(|pool| pool.pool_id.clone())
            .collect();
        let actual_excluded: BTreeSet<_> = after.excluded.keys().cloned().collect();
        assert_eq!(
            actual_excluded, expected_excluded,
            "excluded pools mismatch choice={choice} model={model:?} after={after:?}"
        );
        assert_eq!(
            after.barrier,
            model.barrier.is_some(),
            "barrier mismatch after={after:?} model={model:?} choice={choice}"
        );
        assert_eq!(
            after.valid,
            Some(model.valid),
            "valid mismatch choice={choice} model={model:?} after={after:?}"
        );
        assert_eq!(
            after.ready,
            model.valid && model.barrier.is_none() && !model.all_excluded,
            "ready mismatch choice={choice} model={model:?} after={after:?}"
        );
        assert_eq!(
            after.adjacency_empty, model.all_excluded,
            "adjacency mismatch choice={choice} model={model:?} after={after:?}"
        );
        if model.all_excluded {
            assert_eq!(after.excluded.len(), model.head.pools.len());
            assert!(!after.ready);
        }
    }

    for key in [
        "archive_forward_accept",
        "archive_same_accept",
        "archive_same_reject",
        "archive_lower_reject",
        "archive_missing_reject",
        "floor_checkpoint_accept",
        "floor_generation_accept",
        "floor_repeat_empty",
        "floor_raise_empty",
        "floor_reject_canonical",
        "floor_reject_generation",
        "floor_reject_writer",
        "floor_reject_sequence",
        "all_exclusion_accept",
        "all_exclusion_conflict_reject",
        "all_exclusion_reanchor_reject",
        "duplicate_accept",
        "scope_revocation_accept",
    ] {
        assert!(
            counts.get(key).copied().unwrap_or(0) >= 100,
            "coverage {key}: {counts:?}"
        );
    }
    for key in [
        "archive_barrier_recover",
        "floor_barrier_incompatible",
        "all_exclusion_reorg",
        "all_exclusion_restart",
        "old_writer_reject",
        "reorg_commit_accept",
        "duplicate_reanchor_reject",
        "duplicate_kind_conflict",
    ] {
        assert!(
            counts.get(key).copied().unwrap_or(0) >= 30,
            "interaction {key}: {counts:?}"
        );
    }
}

#[test]
fn random_replay_cutpoints_match_direct_application() {
    for seed in 0..12_u64 {
        let initial = solana_multi_baseline();
        let mut rng = Lcg(0xabc0_2026_u64.wrapping_add(seed));
        let cut;
        let mut snapshots = Vec::new();
        let mut kinds = Vec::new();
        let mut cursor = initial.clone();
        let mut blocked_index = None;
        for index in 0..24 {
            if rng.choice(5) == 0 && kinds.last().map_or(false, |kind| kind == "BLOCK_COMMIT") {
                snapshots.push(cursor.clone());
                kinds.push("BLOCK_COMMIT".to_owned());
                continue;
            }
            if rng.choice(7) == 0 {
                let mut begin = cursor.clone();
                begin.reference.journal_seq += 1;
                begin.reference.canonical_epoch += 1;
                snapshots.push(begin.clone());
                kinds.push("REORG_BEGIN".to_owned());
                cursor = begin;
                let mut commit = cursor.clone();
                commit.reference.journal_seq += 1;
                snapshots.push(commit.clone());
                kinds.push("REORG_COMMIT".to_owned());
                cursor = commit;
                continue;
            }
            cursor = advance(cursor, 70_000 + seed * 100 + index);
            if blocked_index.is_none() && rng.choice(4) == 0 {
                let selected = (rng.choice(cursor.pools.len() as u64 - 1)) as usize;
                cursor = blocked_some(&cursor, selected);
                blocked_index = Some(selected);
            } else if let Some(selected) = blocked_index {
                cursor = blocked_some(&cursor, selected);
            }
            snapshots.push(cursor.clone());
            kinds.push("BLOCK_COMMIT".to_owned());
        }
        let safe_cuts: Vec<_> = (1..snapshots.len())
            .filter(|cut| kinds[*cut - 1] != "REORG_BEGIN")
            .collect();
        cut = safe_cuts[rng.choice(safe_cuts.len() as u64) as usize];
        let direct = Replica::new(vec![(SOLANA.into(), "chain-parser-rust".into(), 1)]);
        direct.install_baseline(initial.clone()).unwrap();
        for (snapshot, kind) in snapshots.iter().zip(&kinds) {
            direct.apply(record_kind(snapshot, kind)).unwrap();
        }
        let resumed = Replica::new(vec![(SOLANA.into(), "chain-parser-rust".into(), 1)]);
        resumed.install_baseline(initial.clone()).unwrap();
        for (snapshot, kind) in snapshots[..cut].iter().zip(&kinds[..cut]) {
            resumed.apply(record_kind(snapshot, kind)).unwrap();
        }
        resumed.suspend(SOLANA);
        let replay = resumed.begin_owner_journal(SOLANA).unwrap();
        for (snapshot, kind) in snapshots[cut..].iter().zip(&kinds[cut..]) {
            replay.apply(record_kind(snapshot, kind)).unwrap();
        }
        resumed
            .restore_owner_journal(snapshots.last().unwrap().clone(), replay)
            .unwrap();
        assert_eq!(
            state(&direct, SOLANA),
            state(&resumed, SOLANA),
            "seed={seed} cut={cut}"
        );
    }
}

#[test]
fn whole_pool_exclusion_fences_the_previous_valid_handle() {
    let initial = solana_multi_baseline();
    let replica = Replica::new(vec![(SOLANA.into(), "chain-parser-rust".into(), 1)]);
    replica.install_baseline(initial.clone()).unwrap();
    let old = replica.diagnostic_view(SOLANA).unwrap();
    let next = blocked(&advance(initial, 90_000));
    replica.apply(record(&next)).unwrap();
    assert!(!old.is_valid());
    let current = replica.diagnostic_view(SOLANA).unwrap();
    assert_eq!(current.graph.excluded_pools.len(), next.pools.len());
    assert!(current.graph.adjacency.is_empty());
    assert!(replica.view(SOLANA).is_err());
}
