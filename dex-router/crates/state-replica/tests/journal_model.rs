//! Randomized journal/recovery checks against a small, data-only model.
//!
//! The model deliberately knows nothing about `Replica` or `Graph`.  It only
//! tracks the journal cursor, the barrier, the immutable pool bank and the
//! readiness bit required by the public publication contract in design §§10-11.

use std::collections::BTreeMap;
use std::sync::Arc;
use xone_domain::{hash, Amount, Pool, Record, Snapshot, SnapshotRef};
use xone_state_replica::Replica;

const CHAIN: &str = "evm:31337";
const OWNER: &str = "chain-parser-go";

fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}

fn record(snapshot: &Snapshot, kind: &str) -> Record {
    Record {
        reference: snapshot.reference.clone(),
        kind: kind.to_owned(),
        normalized_facts: None,
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        pools: snapshot.pools.clone(),
    }
}

fn child(previous: &Snapshot, serial: u64) -> Snapshot {
    let mut next = previous.clone();
    next.reference.journal_seq += 1;
    next.reference.block.number_or_slot += 1;
    next.reference.block.parent_hash = previous.reference.block.hash.clone();
    next.reference.block.hash = format!("0x{serial:064x}");
    let value = next.pools[0].reserve0.to_string().parse::<u128>().unwrap() + serial as u128;
    next.pools[0].reserve0 = value.to_string().parse::<Amount>().unwrap();
    next
}

fn ref_snapshot(s: &Snapshot) -> SnapshotRef {
    s.reference.clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Accepted,
    Owner,
    Sequence,
    Generation,
    Reorg,
    Continuity,
    Reanchor,
    Stale,
    Conflict,
    Kind,
}

#[derive(Clone, Debug)]
struct Model {
    head: Snapshot,
    barrier: Option<Record>,
    valid: bool,
    journal_conflict: bool,
    suspended: bool,
    last_kind: String,
}

impl Model {
    fn new(s: Snapshot) -> Self {
        Self {
            head: s,
            barrier: None,
            valid: true,
            journal_conflict: false,
            suspended: false,
            last_kind: "BLOCK_COMMIT".into(),
        }
    }

    fn ready(&self) -> bool {
        self.valid && self.barrier.is_none()
    }

    fn last_reference(&self) -> SnapshotRef {
        self.barrier
            .as_ref()
            .map_or_else(|| ref_snapshot(&self.head), |r| r.reference.clone())
    }

    fn baseline(&mut self, next: Snapshot, checkpoint: bool) -> Class {
        if next.reference.owner_service != OWNER || next.reference.owner_assignment_version != 1 {
            return Class::Owner;
        }
        if let Some(begin) = self.barrier.clone() {
            if next.reference.online_generation > begin.reference.online_generation
                && next.reference.journal_seq > begin.reference.journal_seq
                && next.reference.canonical_epoch >= begin.reference.canonical_epoch
                && next.reference.writer_epoch >= begin.reference.writer_epoch
            {
                self.head = next;
                self.barrier = None;
                self.valid = true;
                self.journal_conflict = false;
                self.suspended = false;
                self.last_kind = "BLOCK_COMMIT".into();
                return Class::Accepted;
            }
            return Class::Reorg;
        }
        if next.reference.writer_epoch < self.head.reference.writer_epoch {
            return Class::Stale;
        }
        if self.journal_conflict && next.reference.journal_seq == self.head.reference.journal_seq {
            return Class::Conflict;
        }
        if next.reference.journal_seq == self.head.reference.journal_seq
            && next.reference != self.head.reference
        {
            self.valid = false;
            self.journal_conflict = true;
            return Class::Conflict;
        }
        if next.reference == self.head.reference && next.pools == self.head.pools {
            if self.journal_conflict {
                return Class::Conflict;
            }
            if checkpoint || self.valid {
                self.valid = true;
                self.suspended = false;
                return Class::Accepted;
            }
            return Class::Reanchor;
        }
        if next.reference == self.head.reference && next.pools != self.head.pools {
            if self.journal_conflict {
                return Class::Conflict;
            }
            self.valid = false;
            self.journal_conflict = true;
            return Class::Conflict;
        }
        let generation_stale = if checkpoint {
            next.reference.online_generation < self.head.reference.online_generation
        } else {
            next.reference.online_generation <= self.head.reference.online_generation
        };
        let sequence_stale = if checkpoint {
            next.reference.journal_seq < self.head.reference.journal_seq
        } else {
            next.reference.journal_seq <= self.head.reference.journal_seq
        };
        if generation_stale || sequence_stale {
            return Class::Stale;
        }
        self.head = next;
        self.valid = true;
        self.journal_conflict = false;
        self.suspended = false;
        self.last_kind = "BLOCK_COMMIT".into();
        Class::Accepted
    }

    fn exact_reorg_begin(&self, r: &Record) -> bool {
        r.reference.canonical_epoch == self.head.reference.canonical_epoch + 1
            && r.reference.block == self.head.reference.block
            && r.pools == self.head.pools
            && r.reference.writer_epoch == self.head.reference.writer_epoch
            && r.reference.online_generation == self.head.reference.online_generation
            && r.reference.scope_hash == self.head.reference.scope_hash
            && r.reference.adapter_set_hash == self.head.reference.adapter_set_hash
    }

    fn apply_record(&mut self, r: &Record) -> Class {
        if r.reference.owner_service != OWNER || r.reference.owner_assignment_version != 1 {
            return Class::Owner;
        }
        if r.reference.writer_epoch < self.head.reference.writer_epoch {
            return Class::Owner;
        }
        if let Some(begin) = self.barrier.clone() {
            if self.journal_conflict {
                return Class::Reanchor;
            }
            if r.reference.journal_seq == begin.reference.journal_seq {
                if r.kind == begin.kind && r.reference == begin.reference && r.pools == begin.pools
                {
                    return Class::Accepted;
                }
                self.valid = false;
                self.journal_conflict = true;
                return Class::Conflict;
            }
            if begin.kind == "ONLINE_SCOPE_REVOKED"
                && r.kind == "REORG_BEGIN"
                && r.reference.journal_seq == begin.reference.journal_seq + 1
                && r.reference.canonical_epoch == begin.reference.canonical_epoch + 1
                && r.reference.block == begin.reference.block
                && r.pools == begin.pools
                && r.reference.writer_epoch == begin.reference.writer_epoch
                && r.reference.online_generation == begin.reference.online_generation
                && r.reference.scope_hash == begin.reference.scope_hash
                && r.reference.adapter_set_hash == begin.reference.adapter_set_hash
            {
                self.barrier = Some(r.clone());
                return Class::Accepted;
            }
            if begin.kind == "ONLINE_SCOPE_REVOKED" {
                return Class::Reorg;
            }
            if r.kind != "REORG_COMMIT"
                || r.reference.journal_seq != begin.reference.journal_seq + 1
                || r.reference.canonical_epoch != begin.reference.canonical_epoch
                || r.reference.writer_epoch != begin.reference.writer_epoch
                || r.reference.online_generation != begin.reference.online_generation
                || r.reference.scope_hash != begin.reference.scope_hash
                || r.reference.adapter_set_hash != begin.reference.adapter_set_hash
            {
                return Class::Reorg;
            }
            self.head = Snapshot {
                reference: r.reference.clone(),
                pools: r.pools.clone(),
                history_gaps: self.head.history_gaps.clone(),
                history_gap_archive: self.head.history_gap_archive.clone(),
                source: self.head.source.clone(),
            };
            self.barrier = None;
            self.valid = true;
            self.journal_conflict = false;
            self.suspended = false;
            self.last_kind = r.kind.clone();
            return Class::Accepted;
        }

        if r.reference.journal_seq == self.head.reference.journal_seq {
            if self.journal_conflict {
                return Class::Reanchor;
            }
            if r.kind == self.last_kind
                && r.reference == self.head.reference
                && r.pools == self.head.pools
            {
                return if self.valid {
                    Class::Accepted
                } else {
                    Class::Reanchor
                };
            }
            self.valid = false;
            self.journal_conflict = true;
            return Class::Conflict;
        }
        if r.reference.journal_seq != self.head.reference.journal_seq + 1 {
            return Class::Sequence;
        }
        if r.reference.online_generation != self.head.reference.online_generation {
            return Class::Generation;
        }
        if r.kind == "REORG_COMMIT" {
            return Class::Reorg;
        }
        if r.kind == "REORG_BEGIN" {
            if !self.exact_reorg_begin(r) {
                return Class::Reorg;
            }
            self.barrier = Some(r.clone());
            self.valid = false;
            self.suspended = false;
            return Class::Accepted;
        }
        if r.kind == "ONLINE_SCOPE_REVOKED" {
            if r.reference.canonical_epoch != self.head.reference.canonical_epoch
                || r.reference.writer_epoch != self.head.reference.writer_epoch
                || r.reference.block != self.head.reference.block
                || r.pools != self.head.pools
                || r.reference.scope_hash != self.head.reference.scope_hash
                || r.reference.adapter_set_hash != self.head.reference.adapter_set_hash
            {
                return Class::Reorg;
            }
            self.barrier = Some(r.clone());
            self.valid = false;
            self.suspended = false;
            return Class::Accepted;
        }
        if r.kind != "BLOCK_COMMIT" {
            return Class::Kind;
        }
        if !self.valid {
            return Class::Reanchor;
        }
        if r.reference.canonical_epoch != self.head.reference.canonical_epoch
            || !r.reference.block.extends(&self.head.reference.block)
            || r.reference.scope_hash != self.head.reference.scope_hash
            || r.reference.adapter_set_hash != self.head.reference.adapter_set_hash
        {
            return Class::Continuity;
        }
        self.head = Snapshot {
            reference: r.reference.clone(),
            pools: r.pools.clone(),
            history_gaps: self.head.history_gaps.clone(),
            history_gap_archive: self.head.history_gap_archive.clone(),
            source: self.head.source.clone(),
        };
        self.journal_conflict = false;
        self.last_kind = r.kind.clone();
        Class::Accepted
    }
}

#[derive(Clone, Debug)]
enum Event {
    Baseline {
        snapshot: Snapshot,
        checkpoint: bool,
    },
    Record(Record),
    Pause,
}

impl Event {
    fn label(&self) -> String {
        match self {
            Self::Baseline {
                checkpoint,
                snapshot,
            } => format!(
                "{}(seq={},gen={})",
                if *checkpoint {
                    "checkpoint"
                } else {
                    "baseline"
                },
                snapshot.reference.journal_seq,
                snapshot.reference.online_generation
            ),
            Self::Record(r) => format!("{}(seq={})", r.kind, r.reference.journal_seq),
            Self::Pause => "pause".into(),
        }
    }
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

    fn choice(&mut self, modulo: u64) -> u64 {
        (self.next() >> 32) % modulo
    }
}

fn generate(seed: u64, initial: &Snapshot) -> Vec<Event> {
    let mut rng = Lcg(seed);
    let mut model = Model::new(initial.clone());
    let mut serial = 200u64;
    let mut events = Vec::with_capacity(128);

    let mut push = |event: Event, model: &mut Model| {
        match &event {
            Event::Pause => {
                model.valid = false;
                model.suspended = true;
            }
            Event::Baseline {
                snapshot,
                checkpoint,
            } => {
                let _ = model.baseline(snapshot.clone(), *checkpoint);
            }
            Event::Record(record) => {
                let _ = model.apply_record(record);
            }
        }
        events.push(event);
    };

    for _ in 0..128 {
        let choice = rng.choice(16);
        let event = if let Some(begin) = model.barrier.clone() {
            // Barrier traffic is randomized. Most choices are invalid units,
            // while a smaller branch eventually emits the required successor.
            match (begin.kind.as_str(), choice) {
                (_, 0) => {
                    let mut r = begin.clone();
                    r.pools[0].reserve0 = (serial + 901_000).to_string().parse().unwrap();
                    r.payload_hash = hash(&r.pools).unwrap();
                    Event::Record(r)
                }
                ("ONLINE_SCOPE_REVOKED", 1) => {
                    let mut r = begin.clone();
                    r.kind = "REORG_BEGIN".into();
                    r.reference.journal_seq += 1;
                    r.reference.canonical_epoch += 1;
                    Event::Record(r)
                }
                ("REORG_BEGIN", 1) => {
                    let mut r = begin.clone();
                    r.kind = "REORG_COMMIT".into();
                    r.reference.journal_seq += 1;
                    r.reference.block.hash = format!("0x{serial:064x}");
                    r.pools[0].reserve0 = (serial + 700_000).to_string().parse().unwrap();
                    r.payload_hash = hash(&r.pools).unwrap();
                    serial += 1;
                    Event::Record(r)
                }
                (_, 3) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    Event::Baseline {
                        snapshot,
                        checkpoint: true,
                    }
                }
                (_, 4) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    Event::Baseline {
                        snapshot,
                        checkpoint: false,
                    }
                }
                (_, 5) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    snapshot.reference.online_generation = begin.reference.online_generation;
                    Event::Baseline {
                        snapshot,
                        checkpoint: false,
                    }
                }
                (_, 6) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    snapshot.reference.journal_seq = begin.reference.journal_seq;
                    Event::Baseline {
                        snapshot,
                        checkpoint: false,
                    }
                }
                (_, 7) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    snapshot.reference.canonical_epoch = if begin.reference.canonical_epoch > 1 {
                        begin.reference.canonical_epoch - 1
                    } else {
                        begin.reference.canonical_epoch
                    };
                    Event::Baseline {
                        snapshot,
                        checkpoint: false,
                    }
                }
                (_, 8) => {
                    let mut snapshot = begin_snapshot(&begin);
                    snapshot.reference.online_generation += 1;
                    snapshot.reference.journal_seq += 1;
                    snapshot.reference.writer_epoch = if begin.reference.writer_epoch > 1 {
                        begin.reference.writer_epoch - 1
                    } else {
                        begin.reference.writer_epoch
                    };
                    Event::Baseline {
                        snapshot,
                        checkpoint: false,
                    }
                }
                _ => {
                    let mut r = begin.clone();
                    r.kind = if choice.is_multiple_of(2) {
                        "BLOCK_COMMIT"
                    } else {
                        "REORG_COMMIT"
                    }
                    .into();
                    r.reference.journal_seq += 1 + (choice % 2);
                    r.reference.canonical_epoch += choice % 3;
                    Event::Record(r)
                }
            }
        } else if !model.valid {
            // Paused and conflicted views receive randomized rejected traffic
            // until a checkpoint or a newer baseline reanchors them.
            match choice {
                0 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.owner_service = "chain-parser-rust".into();
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                1..=4 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.journal_seq += 1 + choice % 2;
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                5 => {
                    let mut s = model.head.clone();
                    s.pools[0].reserve0 = (serial + 321).to_string().parse().unwrap();
                    Event::Baseline {
                        snapshot: s,
                        checkpoint: true,
                    }
                }
                6..=8 => Event::Baseline {
                    snapshot: model.head.clone(),
                    checkpoint: true,
                },
                _ => {
                    let mut s = child(&model.head, serial);
                    serial += 1;
                    s.reference.online_generation += 1;
                    Event::Baseline {
                        snapshot: s,
                        checkpoint: choice.is_multiple_of(2),
                    }
                }
            }
        } else {
            match choice {
                0..=3 => {
                    let s = child(&model.head, serial);
                    serial += 1;
                    Event::Record(record(&s, "BLOCK_COMMIT"))
                }
                4 => Event::Record(record(&model.head, "BLOCK_COMMIT")),
                5 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.journal_seq += 1;
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                6 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.online_generation += 1;
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                7 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.writer_epoch = r.reference.writer_epoch.saturating_sub(1).max(1);
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                8 => {
                    let mut r = model.head.clone();
                    r.reference.journal_seq += 1;
                    r.reference.block.hash = format!("0x{serial:064x}");
                    serial += 1;
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                9 => {
                    let mut r = child(&model.head, serial);
                    serial += 1;
                    r.reference.owner_service = "chain-parser-rust".into();
                    Event::Record(record(&r, "BLOCK_COMMIT"))
                }
                10 => {
                    let mut r = model.head.clone();
                    r.reference.journal_seq += 1;
                    r.reference.canonical_epoch += 1;
                    Event::Record(record(&r, "REORG_BEGIN"))
                }
                11 => {
                    let mut r = model.head.clone();
                    r.reference.journal_seq += 1;
                    Event::Record(record(&r, "ONLINE_SCOPE_REVOKED"))
                }
                12 => Event::Pause,
                13 => {
                    let mut s = model.head.clone();
                    s.reference.online_generation += 1;
                    Event::Baseline {
                        snapshot: s,
                        checkpoint: true,
                    }
                }
                14 => {
                    let mut s = model.head.clone();
                    s.reference.journal_seq = s.reference.journal_seq.saturating_sub(1).max(1);
                    Event::Baseline {
                        snapshot: s,
                        checkpoint: true,
                    }
                }
                _ => {
                    let mut s = child(&model.head, serial);
                    serial += 1;
                    s.reference.writer_epoch += 1;
                    Event::Record(record(&s, "BLOCK_COMMIT"))
                }
            }
        };
        push(event, &mut model);
    }
    events
}

fn begin_snapshot(begin: &Record) -> Snapshot {
    Snapshot {
        reference: begin.reference.clone(),
        pools: begin.pools.clone(),
        source: "random-model".into(),
        history_gaps: vec![],
        history_gap_archive: None,
    }
}

fn error_class(code: &str) -> Class {
    match code {
        "OWNER_MISMATCH" | "WRITER_FENCED" => Class::Owner,
        "JOURNAL_SEQUENCE_GAP" => Class::Sequence,
        "GENERATION_MISMATCH" => Class::Generation,
        "REORG_BEGIN_MISMATCH"
        | "REORG_COMMIT_MISMATCH"
        | "REORG_BEGIN_REQUIRED"
        | "REORG_IN_PROGRESS"
        | "SCOPE_REVOCATION_MISMATCH" => Class::Reorg,
        "BLOCK_CONTINUITY" => Class::Continuity,
        "REANCHOR_REQUIRED" => Class::Reanchor,
        "STALE_BASELINE" | "HISTORY_GAP_ARCHIVE_REGRESSION" => Class::Stale,
        "DUPLICATE_CONTENT_CONFLICT" | "SNAPSHOT_CONTENT_CONFLICT" => Class::Conflict,
        "RECORD_KIND_NOT_ONLINE" => Class::Kind,
        other => panic!("unknown state-replica error code {other}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Visible {
    reference: Option<SnapshotRef>,
    pools: Option<Vec<Pool>>,
    valid: Option<bool>,
    last: Option<SnapshotRef>,
    barrier: bool,
    quote_ready: bool,
}

#[derive(Default)]
struct RunStats {
    counts: BTreeMap<&'static str, usize>,
    state_event_combinations: BTreeMap<String, usize>,
    barrier_rejects: usize,
    paused_rejects: usize,
}

fn model_state(model: &Model) -> &'static str {
    if let Some(begin) = &model.barrier {
        if begin.kind == "ONLINE_SCOPE_REVOKED" {
            "revocation_barrier"
        } else {
            "reorg_barrier"
        }
    } else if model.suspended {
        "paused"
    } else if model.journal_conflict {
        "conflict"
    } else {
        "normal"
    }
}

fn event_category(event: &Event) -> &'static str {
    match event {
        Event::Pause => "pause",
        Event::Baseline {
            checkpoint: true, ..
        } => "checkpoint",
        Event::Baseline { .. } => "baseline",
        Event::Record(record) => match record.kind.as_str() {
            "BLOCK_COMMIT" => "commit",
            "REORG_BEGIN" => "reorg_begin",
            "REORG_COMMIT" => "reorg_end",
            "ONLINE_SCOPE_REVOKED" => "scope_revoke",
            _ => "record",
        },
    }
}

fn visible(replica: &Replica) -> Visible {
    let diagnostic = replica.diagnostic_view(CHAIN).ok();
    Visible {
        reference: diagnostic.as_ref().map(|v| v.reference.clone()),
        pools: diagnostic.as_ref().map(|v| (*v.pools).clone()),
        valid: diagnostic.as_ref().map(|v| v.is_valid()),
        last: replica.last_reference(CHAIN).unwrap(),
        barrier: replica.reorg_pending(CHAIN).unwrap(),
        quote_ready: replica.view(CHAIN).is_ok(),
    }
}

fn run_seed(seed: u64) -> RunStats {
    let initial = baseline();
    let events = generate(seed, &initial);
    let replica = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
    replica.install_baseline(initial.clone()).unwrap();
    let mut model = Model::new(initial);
    let mut held: Vec<(Arc<xone_state_replica::QuoteView>, SnapshotRef, Vec<Pool>)> = vec![];
    let mut labels = vec![];
    let mut counts = BTreeMap::<&'static str, usize>::new();
    let mut state_event_combinations = BTreeMap::<String, usize>::new();
    let mut barrier_rejects = 0;
    let mut paused_rejects = 0;

    for (index, event) in events.iter().enumerate() {
        labels.push(event.label());
        let before = visible(&replica);
        let was_barrier = model.barrier.is_some();
        let barrier_is_reorg = model
            .barrier
            .as_ref()
            .is_some_and(|record| record.kind == "REORG_BEGIN");
        let barrier_begin = model
            .barrier
            .as_ref()
            .map(|record| record.reference.clone());
        let was_paused = model.suspended;
        let state = model_state(&model);
        let category = event_category(event);
        *state_event_combinations
            .entry(format!("{state}:{category}"))
            .or_default() += 1;
        let old = replica.diagnostic_view(CHAIN).ok();
        if let Some(v) = old {
            held.push((v.clone(), v.reference.clone(), (*v.pools).clone()));
        }
        let expected = match event {
            Event::Pause => {
                model.valid = false;
                model.suspended = true;
                *counts.entry("pause").or_default() += 1;
                replica.suspend(CHAIN);
                Class::Accepted
            }
            Event::Baseline {
                snapshot,
                checkpoint,
            } => {
                if let Some(begin) = model.barrier.as_ref() {
                    let valid = snapshot.reference.online_generation
                        > begin.reference.online_generation
                        && snapshot.reference.journal_seq > begin.reference.journal_seq
                        && snapshot.reference.canonical_epoch >= begin.reference.canonical_epoch
                        && snapshot.reference.writer_epoch >= begin.reference.writer_epoch;
                    if valid {
                        let key = match (begin.kind.as_str(), *checkpoint) {
                            ("REORG_BEGIN", true) => "reorg_checkpoint_recover",
                            ("REORG_BEGIN", false) => "reorg_baseline_recover",
                            ("ONLINE_SCOPE_REVOKED", true) => "revoke_checkpoint_recover",
                            _ => "revoke_baseline_recover",
                        };
                        *counts.entry(key).or_default() += 1;
                    } else if snapshot.reference.online_generation
                        <= begin.reference.online_generation
                    {
                        *counts.entry("barrier_bad_generation").or_default() += 1;
                    } else if snapshot.reference.journal_seq <= begin.reference.journal_seq {
                        *counts.entry("barrier_bad_sequence").or_default() += 1;
                    } else if snapshot.reference.canonical_epoch < begin.reference.canonical_epoch {
                        *counts.entry("barrier_bad_canonical").or_default() += 1;
                    } else if snapshot.reference.writer_epoch < begin.reference.writer_epoch {
                        *counts.entry("barrier_bad_writer").or_default() += 1;
                    }
                }
                let class = model.baseline(snapshot.clone(), *checkpoint);
                if *checkpoint {
                    *counts.entry("checkpoint").or_default() += 1;
                } else {
                    *counts.entry("baseline").or_default() += 1;
                }
                if was_barrier {
                    *counts.entry("barrier_baseline").or_default() += 1;
                    let begin = barrier_begin.as_ref().unwrap();
                    let generation_ok =
                        snapshot.reference.online_generation > begin.online_generation;
                    let sequence_ok = snapshot.reference.journal_seq > begin.journal_seq;
                    let canonical_ok = snapshot.reference.canonical_epoch >= begin.canonical_epoch;
                    let writer_ok = snapshot.reference.writer_epoch >= begin.writer_epoch;
                    if generation_ok && sequence_ok && canonical_ok && writer_ok {
                        let barrier_name = if barrier_is_reorg {
                            "reorg"
                        } else {
                            "revocation"
                        };
                        let entry_name = if *checkpoint {
                            "checkpoint"
                        } else {
                            "baseline"
                        };
                        *counts
                            .entry(match (barrier_name, entry_name) {
                                ("reorg", "checkpoint") => "recovery_reorg_checkpoint",
                                ("reorg", "baseline") => "recovery_reorg_baseline",
                                ("revocation", "checkpoint") => "recovery_revocation_checkpoint",
                                _ => "recovery_revocation_baseline",
                            })
                            .or_default() += usize::from(class == Class::Accepted);
                    } else {
                        let violations = [!generation_ok, !sequence_ok, !canonical_ok, !writer_ok];
                        if violations.iter().filter(|violated| **violated).count() == 1 {
                            let key = match violations.iter().position(|violated| *violated) {
                                Some(0) => "barrier_violate_generation",
                                Some(1) => "barrier_violate_sequence",
                                Some(2) => "barrier_violate_canonical",
                                Some(3) => "barrier_violate_writer",
                                _ => unreachable!(),
                            };
                            *counts.entry(key).or_default() += usize::from(class == Class::Reorg);
                        }
                    }
                }
                let actual = if *checkpoint {
                    replica.restore_owner_checkpoint(snapshot.clone())
                } else {
                    replica.install_baseline(snapshot.clone())
                };
                assert_outcome(seed, index, &labels, class, actual);
                if class == Class::Conflict {
                    *counts.entry("same_seq_conflict").or_default() += 1;
                }
                class
            }
            Event::Record(record) => {
                let name = match record.kind.as_str() {
                    "BLOCK_COMMIT"
                        if record.reference == model.head.reference
                            && record.pools == model.head.pools =>
                    {
                        "duplicate"
                    }
                    "BLOCK_COMMIT" if record.reference == model.head.reference => {
                        "same_seq_conflict"
                    }
                    "BLOCK_COMMIT" => "commit",
                    "REORG_BEGIN" => "reorg_begin",
                    "REORG_COMMIT" => "reorg_end",
                    "ONLINE_SCOPE_REVOKED" => "scope_revoke",
                    _ => "record",
                };
                *counts.entry(name).or_default() += 1;
                let class = model.apply_record(record);
                let special = match class {
                    Class::Sequence => Some("gap"),
                    Class::Owner if record.reference.owner_service != OWNER => Some("owner"),
                    Class::Generation => Some("generation"),
                    Class::Owner
                        if record.reference.writer_epoch < model.head.reference.writer_epoch =>
                    {
                        Some("old_writer")
                    }
                    Class::Continuity
                        if record.reference.block.number_or_slot
                            == model.head.reference.block.number_or_slot =>
                    {
                        Some("same_height")
                    }
                    Class::Conflict => Some("same_seq_conflict"),
                    _ => None,
                };
                if let Some(key) = special {
                    *counts.entry(key).or_default() += 1;
                }
                let actual = replica.apply(record.clone());
                assert_outcome(seed, index, &labels, class, actual);
                class
            }
        };
        if expected != Class::Accepted && was_barrier {
            barrier_rejects += 1;
        }
        if expected != Class::Accepted && was_paused {
            paused_rejects += 1;
        }
        let after = visible(&replica);
        // Content conflicts and reanchor-required deliveries intentionally
        // fence the current view in the publication protocol. Their rejected
        // result therefore changes only validity, while the reference and
        // pool bank remain immutable and are checked below.
        if expected != Class::Accepted {
            assert_eq!(
                before.reference, after.reference,
                "seed={seed} rejected reference changed"
            );
            assert_eq!(
                before.pools, after.pools,
                "seed={seed} rejected pools changed"
            );
            assert_eq!(
                before.last, after.last,
                "seed={seed} rejected cursor changed"
            );
            assert_eq!(
                before.barrier, after.barrier,
                "seed={seed} rejected barrier changed"
            );
            assert_eq!(
                after.valid,
                Some(model.valid),
                "seed={seed} rejected validity mismatch"
            );
            assert_eq!(
                after.quote_ready,
                model.ready(),
                "seed={seed} rejected readiness mismatch"
            );
        }
        if let Event::Record(r) = event {
            if expected == Class::Accepted && r.kind == "REORG_BEGIN" {
                assert!(
                    replica.view(CHAIN).is_err(),
                    "seed={seed} reorg begin stayed quote-ready"
                );
            }
            if expected == Class::Accepted && r.kind == "ONLINE_SCOPE_REVOKED" {
                assert!(
                    replica.view(CHAIN).is_err(),
                    "seed={seed} scope revoke stayed quote-ready"
                );
            }
        }
        for (view, reference, pools) in &held {
            assert_eq!(
                &view.reference, reference,
                "seed={seed} old view reference changed"
            );
            assert_eq!(
                &*view.pools, pools,
                "seed={seed} old view pool bank changed"
            );
        }
        assert_eq!(
            after.last,
            Some(model.last_reference()),
            "seed={seed} cursor mismatch"
        );
        assert_eq!(
            after.reference,
            Some(model.head.reference.clone()),
            "seed={seed} diagnostic reference mismatch"
        );
        assert_eq!(
            after.pools,
            Some(model.head.pools.clone()),
            "seed={seed} pool bank mismatch"
        );
        assert_eq!(
            after.valid,
            Some(model.valid),
            "seed={seed} event={index} {} view validity mismatch",
            event.label()
        );
        assert_eq!(
            after.quote_ready,
            model.ready(),
            "seed={seed} quote readiness mismatch"
        );
    }

    RunStats {
        counts,
        state_event_combinations,
        barrier_rejects,
        paused_rejects,
    }
}

fn assert_outcome(
    seed: u64,
    index: usize,
    labels: &[String],
    expected: Class,
    actual: xone_domain::Result<()>,
) {
    match (expected, actual) {
        (Class::Accepted, Ok(())) => {}
        (want, Err(error)) => assert_eq!(
            want,
            error_class(&error.0),
            "seed={seed} event={index} expected={want:?} actual={} prefix={labels:?}",
            error.0
        ),
        (want, Ok(())) => {
            panic!("seed={seed} event={index} expected rejection {want:?}, prefix={labels:?}")
        }
    }
}

#[test]
fn fixed_seed_random_journal_matches_reference_model() {
    let mut total = RunStats::default();
    for offset in 0..64_u64 {
        let seed = 0x517a_2026_u64.wrapping_add(offset.wrapping_mul(0x9e37_79b9));
        let stats = run_seed(seed);
        for (key, value) in stats.counts {
            *total.counts.entry(key).or_default() += value;
        }
        for (key, value) in stats.state_event_combinations {
            *total.state_event_combinations.entry(key).or_default() += value;
        }
        total.barrier_rejects += stats.barrier_rejects;
        total.paused_rejects += stats.paused_rejects;
    }
    for key in [
        "baseline",
        "checkpoint",
        "commit",
        "duplicate",
        "gap",
        "generation",
        "old_writer",
        "same_height",
        "reorg_begin",
        "reorg_end",
        "scope_revoke",
        "pause",
        "owner",
    ] {
        let minimum = if key == "old_writer" { 32 } else { 64 };
        assert!(
            total.counts.get(key).copied().unwrap_or(0) >= minimum,
            "random coverage missing {key}: {:?}",
            total.counts
        );
    }
    assert!(
        total.counts.get("same_seq_conflict").copied().unwrap_or(0) >= 64,
        "random same-seq conflict coverage too low"
    );
    for key in [
        "recovery_reorg_checkpoint",
        "recovery_reorg_baseline",
        "recovery_revocation_checkpoint",
        "recovery_revocation_baseline",
        "barrier_violate_generation",
        "barrier_violate_sequence",
        "barrier_violate_canonical",
        "barrier_violate_writer",
    ] {
        assert!(
            total.counts.get(key).copied().unwrap_or(0) >= 16,
            "random barrier recovery coverage too low for {key}: {:?}",
            total.counts
        );
    }
    assert!(
        total.barrier_rejects >= 64,
        "random barrier rejects too low"
    );
    assert!(total.paused_rejects >= 32, "random paused rejects too low");
    for key in [
        "reorg_checkpoint_recover",
        "reorg_baseline_recover",
        "revoke_checkpoint_recover",
        "revoke_baseline_recover",
        "barrier_bad_generation",
        "barrier_bad_sequence",
        "barrier_bad_canonical",
        "barrier_bad_writer",
    ] {
        assert!(
            total.counts.get(key).copied().unwrap_or(0) >= 16,
            "barrier recovery coverage too low for {key}: {:?}",
            total.counts
        );
    }
    for state in [
        "normal",
        "paused",
        "conflict",
        "revocation_barrier",
        "reorg_barrier",
    ] {
        assert!(
            total
                .state_event_combinations
                .keys()
                .any(|key| key.starts_with(&format!("{state}:"))),
            "random state was not exercised: {state}"
        );
    }
    assert!(
        total.state_event_combinations.len() >= 20,
        "random state/event combinations too low: {:?}",
        total.state_event_combinations
    );
}

#[test]
fn barrier_baseline_recovery_requires_all_four_monotone_fields() {
    for kind in ["REORG_BEGIN", "ONLINE_SCOPE_REVOKED"] {
        for checkpoint in [false, true] {
            let mut initial = baseline();
            initial.reference.canonical_epoch = 2;
            initial.reference.writer_epoch = 2;
            let replica = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
            replica.install_baseline(initial.clone()).unwrap();
            let mut model = Model::new(initial.clone());
            let mut begin = initial.clone();
            begin.reference.journal_seq += 1;
            if kind == "REORG_BEGIN" {
                begin.reference.canonical_epoch += 1;
            }
            assert_eq!(model.apply_record(&record(&begin, kind)), Class::Accepted);
            replica.apply(record(&begin, kind)).unwrap();
            let mut recovered = begin.clone();
            recovered.reference.journal_seq += 1;
            recovered.reference.online_generation += 1;
            assert_eq!(
                model.baseline(recovered.clone(), checkpoint),
                Class::Accepted
            );
            let result = if checkpoint {
                replica.restore_owner_checkpoint(recovered.clone())
            } else {
                replica.install_baseline(recovered.clone())
            };
            result.unwrap();
            assert!(!replica.reorg_pending(CHAIN).unwrap());
            let restored = replica.view(CHAIN).unwrap();
            assert_eq!(restored.reference, recovered.reference);
            assert_eq!(&*restored.pools, &recovered.pools);
            assert!(restored.is_valid());
            assert!(model.ready());
            assert_eq!(model.head.reference, recovered.reference);
            assert_eq!(model.head.pools, recovered.pools);
            let next = child(&recovered, 70_000);
            replica.apply(record(&next, "BLOCK_COMMIT")).unwrap();
            let continued = replica.view(CHAIN).unwrap();
            assert_eq!(continued.reference, next.reference);
            assert_eq!(&*continued.pools, &next.pools);
        }
        for (name, field) in [
            ("generation", 0_u8),
            ("sequence", 1),
            ("canonical", 2),
            ("writer", 3),
        ] {
            let mut initial = baseline();
            initial.reference.canonical_epoch = 2;
            initial.reference.writer_epoch = 2;
            let replica = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
            replica.install_baseline(initial.clone()).unwrap();
            let mut begin = initial.clone();
            begin.reference.journal_seq += 1;
            if kind == "REORG_BEGIN" {
                begin.reference.canonical_epoch += 1;
            }
            replica.apply(record(&begin, kind)).unwrap();
            let mut invalid = begin.clone();
            invalid.reference.journal_seq += 1;
            invalid.reference.online_generation += 1;
            match field {
                0 => invalid.reference.online_generation = 1,
                1 => invalid.reference.journal_seq -= 1,
                2 => {
                    invalid.reference.canonical_epoch =
                        invalid.reference.canonical_epoch.saturating_sub(1).max(1)
                }
                _ => {
                    invalid.reference.writer_epoch =
                        invalid.reference.writer_epoch.saturating_sub(1).max(1)
                }
            }
            let result = replica.restore_owner_checkpoint(invalid);
            assert!(result.is_err(), "bad {name} accepted unexpectedly");
            assert_eq!(result.unwrap_err().0, "REORG_IN_PROGRESS", "bad {name}");
        }
    }
}

#[test]
fn checkpoint_content_conflict_has_priority_after_reanchor_required() {
    let mut initial = baseline();
    initial.reference.journal_seq = 14;
    initial.reference.online_generation = 6;
    let replica = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
    replica.install_baseline(initial.clone()).unwrap();
    let mut model = Model::new(initial.clone());

    let mut first = initial.clone();
    first.pools[0].reserve0 = "1000001".parse().unwrap();
    assert_eq!(
        model.apply_record(&record(&first, "BLOCK_COMMIT")),
        Class::Conflict
    );
    assert_eq!(
        replica.apply(record(&first, "BLOCK_COMMIT")).unwrap_err().0,
        "DUPLICATE_CONTENT_CONFLICT"
    );
    assert_eq!(
        replica.restore_owner_checkpoint(first).unwrap_err().0,
        "SNAPSHOT_CONTENT_CONFLICT"
    );
    replica.suspend(CHAIN);
    model.suspended = true;

    let blocked = child(&model.head, 70000);
    assert_eq!(
        model.apply_record(&record(&blocked, "BLOCK_COMMIT")),
        Class::Reanchor
    );
    assert_eq!(
        replica
            .apply(record(&blocked, "BLOCK_COMMIT"))
            .unwrap_err()
            .0,
        "REANCHOR_REQUIRED"
    );

    let mut same_cursor = initial.clone();
    same_cursor.reference.online_generation += 1;
    assert_eq!(model.baseline(same_cursor.clone(), true), Class::Conflict);
    assert_eq!(
        replica.restore_owner_checkpoint(same_cursor).unwrap_err().0,
        "SNAPSHOT_CONTENT_CONFLICT"
    );

    let mut final_checkpoint = initial;
    final_checkpoint.pools[0].reserve0 = "1000002".parse().unwrap();
    assert_eq!(
        model.baseline(final_checkpoint.clone(), true),
        Class::Conflict
    );
    assert_eq!(
        replica
            .restore_owner_checkpoint(final_checkpoint)
            .unwrap_err()
            .0,
        "SNAPSHOT_CONTENT_CONFLICT"
    );
}

#[test]
fn reorg_commit_rejects_canonical_epoch_mismatch() {
    let initial = baseline();
    let replica = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
    replica.install_baseline(initial.clone()).unwrap();
    let mut model = Model::new(initial.clone());
    let mut begin = initial.clone();
    begin.reference.journal_seq += 1;
    begin.reference.canonical_epoch += 1;
    assert_eq!(
        model.apply_record(&record(&begin, "REORG_BEGIN")),
        Class::Accepted
    );
    replica.apply(record(&begin, "REORG_BEGIN")).unwrap();
    let mut commit = begin;
    commit.reference.journal_seq += 1;
    commit.reference.canonical_epoch += 1;
    commit.reference.block.hash = "0xreorg-canonical-mismatch".into();
    assert_eq!(
        model.apply_record(&record(&commit, "REORG_COMMIT")),
        Class::Reorg
    );
    assert_eq!(
        replica
            .apply(record(&commit, "REORG_COMMIT"))
            .unwrap_err()
            .0,
        "REORG_COMMIT_MISMATCH"
    );
}

fn accepted_sequence(seed: u64) -> Vec<Event> {
    let mut rng = Lcg(seed);
    let mut current = baseline();
    let mut serial = 50_000 + seed % 10_000;
    let mut accepted = Vec::new();
    for _ in 0..(4 + rng.choice(8)) {
        current = child(&current, serial);
        serial += 1;
        accepted.push(Event::Record(record(&current, "BLOCK_COMMIT")));
    }
    let mut begin = current.clone();
    begin.reference.journal_seq += 1;
    begin.reference.canonical_epoch += 1;
    accepted.push(Event::Record(record(&begin, "REORG_BEGIN")));
    current = begin;
    current.reference.journal_seq += 1;
    current.reference.block.hash = format!("0x{serial:064x}");
    current.pools[0].reserve0 = (serial + 700_000).to_string().parse().unwrap();
    serial += 1;
    accepted.push(Event::Record(record(&current, "REORG_COMMIT")));
    for _ in 0..(3 + rng.choice(8)) {
        current = child(&current, serial);
        serial += 1;
        accepted.push(Event::Record(record(&current, "BLOCK_COMMIT")));
    }
    accepted
}

fn event_snapshot(event: &Event, base: &Snapshot) -> Option<(Snapshot, bool)> {
    match event {
        Event::Baseline {
            snapshot,
            checkpoint,
        } => Some((snapshot.clone(), *checkpoint)),
        Event::Record(record) => Some((
            Snapshot {
                reference: record.reference.clone(),
                pools: record.pools.clone(),
                source: base.source.clone(),
                history_gaps: base.history_gaps.clone(),
                history_gap_archive: base.history_gap_archive.clone(),
            },
            true,
        )),
        Event::Pause => None,
    }
}

fn apply_segment_event(replica: &Replica, event: &Event, journal: bool) {
    match event {
        Event::Record(record) if journal => replica
            .apply_journal(
                record.kind.clone(),
                record.reference.clone(),
                record.pools.clone(),
                None,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "segment journal event {} seq {} failed {:?}",
                    record.kind, record.reference.journal_seq, error
                )
            }),
        Event::Record(record) => replica.apply(record.clone()).unwrap_or_else(|error| {
            panic!(
                "segment external event {} seq {} writer {} failed {:?}",
                record.kind, record.reference.journal_seq, record.reference.writer_epoch, error
            )
        }),
        Event::Baseline {
            snapshot,
            checkpoint,
        } if *checkpoint => replica.restore_owner_checkpoint(snapshot.clone()).unwrap(),
        Event::Baseline { snapshot, .. } => replica.install_baseline(snapshot.clone()).unwrap(),
        Event::Pause => replica.suspend(CHAIN),
    }
}

#[test]
fn journal_segments_are_equivalent_after_random_replay_and_checkpoint_reanchor() {
    for seed in 0..64_u64 {
        let sequence = accepted_sequence(0xa5a5_0000_u64 + seed * 0x9e37_79b9);
        let stepped = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
        let journal = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
        let reanchored = Replica::new(vec![(CHAIN.into(), OWNER.into(), 1)]);
        let initial = baseline();
        for replica in [&stepped, &journal, &reanchored] {
            replica.install_baseline(initial.clone()).unwrap();
        }
        let breakpoint = (Lcg(0x1234_5678 + seed).choice(sequence.len() as u64 - 1) + 1) as usize;
        for event in &sequence {
            apply_segment_event(&stepped, event, false);
            apply_segment_event(&journal, event, true);
        }
        for (index, event) in sequence.iter().enumerate() {
            apply_segment_event(&reanchored, event, false);
            if index + 1 == breakpoint {
                // Checkpoint restore is only valid after a published bank. A
                // reorg-begin is a barrier, so the random breakpoint is chosen
                // from the accepted prefix and the restore uses its committed
                // snapshot after the event has been applied.
                if let Some((snapshot, _)) = event_snapshot(event, &initial) {
                    let current_writer = reanchored
                        .diagnostic_view(CHAIN)
                        .unwrap()
                        .reference
                        .writer_epoch;
                    if !reanchored.reorg_pending(CHAIN).unwrap()
                        && snapshot.reference.writer_epoch >= current_writer
                    {
                        reanchored.suspend(CHAIN);
                        reanchored.restore_owner_checkpoint(snapshot).unwrap();
                    }
                }
            }
        }
        let a = stepped.diagnostic_view(CHAIN).unwrap();
        let b = journal.diagnostic_view(CHAIN).unwrap();
        let c = reanchored.diagnostic_view(CHAIN).unwrap();
        assert_eq!(a.reference, b.reference);
        assert_eq!(a.reference, c.reference);
        assert_eq!(*a.pools, *b.pools);
        assert_eq!(*a.pools, *c.pools);
        assert_eq!(a.graph.adjacency, b.graph.adjacency);
        assert_eq!(a.graph.adjacency, c.graph.adjacency);
        assert_eq!(a.is_valid(), b.is_valid());
        assert_eq!(a.is_valid(), c.is_valid());
        assert_eq!(stepped.view(CHAIN).is_ok(), journal.view(CHAIN).is_ok());
        assert_eq!(stepped.view(CHAIN).is_ok(), reanchored.view(CHAIN).is_ok());
    }
}
