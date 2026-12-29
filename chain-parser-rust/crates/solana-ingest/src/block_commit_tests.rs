use super::*;

#[derive(Clone)]
struct Case {
    enabled: bool,
    startup: bool,
    takeover: bool,
    lease: Lease,
    floor: Option<SnapshotRef>,
    proof: Option<Snapshot>,
    previous: Option<SnapshotRef>,
    current: Option<Snapshot>,
    next: Snapshot,
}

impl Case {
    fn valid() -> Self {
        let mut snapshot = crate::owner_baseline::snapshot(1_000_000);
        snapshot.reference.writer_epoch = 9;
        snapshot.reference.online_generation = 7;
        snapshot.reference.journal_seq = 32;
        snapshot.history_gaps = vec![Gap {
            from: 1,
            to: 42,
            reason: "HEAD_FIRST".into(),
        }];
        snapshot.history_gap_archive = Some(HistoryGapArchiveRef {
            through: 3,
            sha256: "a".repeat(64),
        });
        let old = &snapshot.reference;
        let mut next = snapshot.clone();
        next.reference.block.number_or_slot += 5;
        next.reference.block.parent_hash.clone_from(&old.block.hash);
        next.reference.block.hash = bs58::encode([105; 32]).into_string();
        next.source = "BANK_105".into();
        next.reference.writer_epoch = 1;
        next.reference.online_generation = 1;
        next.reference.journal_seq = 1;
        Self {
            enabled: true,
            startup: false,
            takeover: false,
            lease: Lease {
                chain: old.block.chain_key.clone(),
                owner_service: old.owner_service.clone(),
                assignment: old.owner_assignment_version,
                holder: "owner".into(),
                writer_epoch: 9,
                expires_ms: 2_000_000,
                generation: 7,
                canonical_epoch: 1,
                journal_seq: 32,
            },
            floor: Some(old.clone()),
            proof: Some(snapshot.clone()),
            previous: Some(old.clone()),
            current: Some(snapshot),
            next,
        }
    }

    fn select(&self) -> Decision {
        select(
            self.enabled,
            self.startup,
            Head {
                floor: self.floor.as_ref(),
                evidence: self.proof.as_ref().map(evidence),
                takeover: self.takeover,
                lease: Some(&self.lease),
            },
            self.previous.as_ref(),
            self.current.as_ref(),
            &self.next,
        )
    }

    // Reconstruct the entire expected successor reference from the visible
    // Bank, instead of duplicating the selector's ordered reason branches.
    fn eligible(&self) -> bool {
        let (Some(old), Some(proof)) = (&self.current, &self.proof) else {
            return false;
        };
        let r = &old.reference;
        let mut expected = r.clone();
        let mut proposal = self.next.reference.clone();
        let Some(sequence) = r
            .journal_seq
            .checked_add(1)
            .filter(|seq| *seq < i64::MAX as u64)
        else {
            return false;
        };
        expected.journal_seq = sequence;
        expected.block.number_or_slot = proposal.block.number_or_slot;
        expected.block.timestamp_ms = proposal.block.timestamp_ms;
        expected.block.hash.clone_from(&proposal.block.hash);
        expected.block.parent_hash.clone_from(&r.block.hash);
        for (field, allowed) in [
            (&mut proposal.writer_epoch, self.lease.writer_epoch),
            (&mut proposal.online_generation, self.lease.generation),
            (&mut proposal.canonical_epoch, self.lease.canonical_epoch),
            (
                &mut proposal.journal_seq,
                self.lease.journal_seq.saturating_add(1),
            ),
        ] {
            if *field != 1 && *field != allowed {
                return false;
            }
            *field = allowed;
        }
        self.enabled
            && !self.startup
            && !self.takeover
            && self.floor.as_ref() == Some(r)
            && self.previous.as_ref() == Some(r)
            && r.block.chain_key == self.lease.chain
            && r.owner_service == self.lease.owner_service
            && r.owner_assignment_version == self.lease.assignment
            && r.canonical_epoch == self.lease.canonical_epoch
            && proposal == expected
            && proposal.block.number_or_slot > r.block.number_or_slot
            && !self.next.source.is_empty()
            && old.source != self.next.source
            && old.source == proof.source
            && old.history_gaps == proof.history_gaps
            && old.history_gaps == self.next.history_gaps
            && old.history_gap_archive == proof.history_gap_archive
            && old.history_gap_archive == self.next.history_gap_archive
    }
}

type BreakRule = (&'static str, fn(&mut Case));
const BREAKS: &[BreakRule] = &[
    ("disabled", |c| c.enabled = false),
    ("startup", |c| c.startup = true),
    ("takeover", |c| c.takeover = true),
    ("missing_floor", |c| c.floor = None),
    ("previous_mismatch", |c| c.previous = None),
    ("previous_mismatch", |c| {
        if let Some(p) = &mut c.previous {
            p.block.hash.push('x')
        }
    }),
    ("not_visible", |c| c.current = None),
    ("current_mismatch", |c| {
        if let Some(p) = &mut c.current {
            p.reference.writer_epoch += 1
        }
    }),
    ("missing_evidence", |c| c.proof = None),
    ("evidence_mismatch", |c| {
        if let Some(p) = &mut c.proof {
            p.source.push('x')
        }
    }),
    ("evidence_mismatch", |c| {
        if let Some(p) = &mut c.proof {
            p.history_gaps.clear()
        }
    }),
    ("evidence_mismatch", |c| {
        if let Some(p) = &mut c.proof {
            p.history_gap_archive = None
        }
    }),
    ("lease_owner", |c| c.lease.chain.push('x')),
    ("lease_owner", |c| c.lease.owner_service.push('x')),
    ("lease_owner", |c| c.lease.assignment += 1),
    ("writer_epoch", |c| c.lease.writer_epoch += 1),
    ("online_generation", |c| c.lease.generation += 1),
    ("canonical_epoch", |c| c.lease.canonical_epoch += 1),
    ("lease_sequence", |c| c.lease.journal_seq -= 1),
    ("sequence_overflow", |c| {
        let seq = i64::MAX as u64 - 1;
        c.lease.journal_seq = seq;
        if let Some(p) = &mut c.floor {
            p.journal_seq = seq
        }
        if let Some(p) = &mut c.previous {
            p.journal_seq = seq
        }
        if let Some(p) = &mut c.current {
            p.reference.journal_seq = seq
        }
    }),
    ("chain", |c| c.next.reference.block.chain_key.push('x')),
    ("owner", |c| c.next.reference.owner_service.push('x')),
    ("assignment", |c| {
        c.next.reference.owner_assignment_version += 1
    }),
    ("schema", |c| c.next.reference.schema_version += 1),
    ("writer_epoch", |c| c.next.reference.writer_epoch = 12),
    ("online_generation", |c| {
        c.next.reference.online_generation = 10
    }),
    ("sequence", |c| c.next.reference.journal_seq = 32),
    ("canonical_epoch", |c| c.next.reference.canonical_epoch += 1),
    ("scope", |c| c.next.reference.scope_hash.push('x')),
    ("adapters", |c| c.next.reference.adapter_set_hash.push('x')),
    ("parent_hash", |c| {
        c.next.reference.block.parent_hash.push('x')
    }),
    ("slot", |c| c.next.reference.block.number_or_slot = 100),
    ("slot", |c| c.next.reference.block.number_or_slot = 99),
    ("source", |c| c.next.source = "OWNER_SCOPE_TEST".into()),
    ("source", |c| c.next.source.clear()),
    ("history_gaps", |c| c.next.history_gaps[0].reason.push('x')),
    ("history_gap_archive", |c| c.next.history_gap_archive = None),
    ("history_gap_archive", |c| {
        if let Some(p) = &mut c.next.history_gap_archive {
            p.through += 1
        }
    }),
];

#[test]
fn every_baseline_reason_and_stamped_successor() {
    let valid = Case::valid();
    let predecessor = valid.floor.clone().unwrap();
    assert_eq!(
        valid.select(),
        Decision::Block {
            predecessor: predecessor.clone()
        }
    );
    let mut next = valid.next.clone();
    stamp(&mut next, &predecessor).unwrap();
    assert_eq!(next.reference.journal_seq, 33);
    assert_eq!(next.reference.online_generation, 7);
    assert_eq!(next.reference.writer_epoch, 9);
    assert_eq!(next.reference.canonical_epoch, 1);
    assert_eq!(next.pools, valid.next.pools);
    for (index, &(reason, change)) in BREAKS.iter().enumerate() {
        let mut case = valid.clone();
        change(&mut case);
        assert_eq!(
            case.select(),
            Decision::Baseline { reason },
            "rule {index}: {reason}"
        );
    }
}

#[test]
fn fixed_seed_4096_independent_successor_checks() {
    let mut seed = 0xadd1_57a7_e222_7b31_u64;
    let mut draw = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let template = Case::valid();
    let mut blocks = 0;
    for trial in 0..4096 {
        let mut case = template.clone();
        case.next.reference.block.number_or_slot = 101 + draw() % 512;
        case.next.reference.block.timestamp_ms += draw() % 60_000;
        case.next.source = format!("bank-{}", draw());
        for _ in 0..draw() % 6 {
            BREAKS[draw() as usize % BREAKS.len()].1(&mut case);
        }
        let actual = matches!(case.select(), Decision::Block { .. });
        assert_eq!(actual, case.eligible(), "trial {trial}");
        blocks += usize::from(actual);
    }
    assert!(blocks > 500 && blocks < 1500);
}
