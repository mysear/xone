//! Eligibility is decided once, before prepare. A failed publication is never
//! retried as a different kind at the same sequence.
use xone_control::Lease;
use xone_domain::{err, Gap, HistoryGapArchiveRef, Result, Snapshot, SnapshotRef};

pub(crate) const BASELINE: &str = "ONLINE_BASELINE_COMMIT";
pub(crate) const BLOCK: &str = "BLOCK_COMMIT";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Block { predecessor: SnapshotRef },
    Baseline { reason: &'static str },
}

impl Decision {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Block { .. } => BLOCK,
            Self::Baseline { .. } => BASELINE,
        }
    }
}

pub(crate) type Evidence<'a> = (&'a str, &'a [Gap], Option<&'a HistoryGapArchiveRef>);

pub(crate) fn evidence(snapshot: &Snapshot) -> Evidence<'_> {
    (
        &snapshot.source,
        &snapshot.history_gaps,
        snapshot.history_gap_archive.as_ref(),
    )
}

pub(crate) struct Head<'a> {
    pub floor: Option<&'a SnapshotRef>,
    pub evidence: Option<Evidence<'a>>,
    pub takeover: bool,
    // Embedded owners use the committed local fence.
    pub lease: Option<&'a Lease>,
}

pub(crate) fn select(
    enabled: bool,
    startup: bool,
    head: Head<'_>,
    previous: Option<&SnapshotRef>,
    current: Option<&Snapshot>,
    candidate: &Snapshot,
) -> Decision {
    use Decision::Baseline;
    if !enabled {
        return Baseline { reason: "disabled" };
    }
    if startup {
        return Baseline { reason: "startup" };
    }
    if head.takeover {
        return Baseline { reason: "takeover" };
    }
    let Some(old) = head.floor else {
        return Baseline {
            reason: "missing_floor",
        };
    };
    if previous != Some(old) {
        return Baseline {
            reason: "previous_mismatch",
        };
    }
    let Some(visible) = current else {
        return Baseline {
            reason: "not_visible",
        };
    };
    if &visible.reference != old {
        return Baseline {
            reason: "current_mismatch",
        };
    }
    let Some(proof) = head.evidence else {
        return Baseline {
            reason: "missing_evidence",
        };
    };
    if evidence(visible) != proof {
        return Baseline {
            reason: "evidence_mismatch",
        };
    }
    if let Some(lease) = head.lease {
        if lease.chain != old.block.chain_key
            || lease.owner_service != old.owner_service
            || lease.assignment != old.owner_assignment_version
        {
            return Baseline {
                reason: "lease_owner",
            };
        }
        if lease.writer_epoch != old.writer_epoch {
            return Baseline {
                reason: "writer_epoch",
            };
        }
        if lease.generation != old.online_generation {
            return Baseline {
                reason: "online_generation",
            };
        }
        if lease.canonical_epoch != old.canonical_epoch {
            return Baseline {
                reason: "canonical_epoch",
            };
        }
        if lease.journal_seq != old.journal_seq {
            return Baseline {
                reason: "lease_sequence",
            };
        }
    }
    // Reserve space for revocation in the signed PG sequence domain too.
    if old.journal_seq > i64::MAX as u64 - 2 {
        return Baseline {
            reason: "sequence_overflow",
        };
    }
    let next = &candidate.reference;
    if next.block.chain_key != old.block.chain_key {
        return Baseline { reason: "chain" };
    }
    if next.owner_service != old.owner_service {
        return Baseline { reason: "owner" };
    }
    if next.owner_assignment_version != old.owner_assignment_version {
        return Baseline {
            reason: "assignment",
        };
    }
    if next.schema_version != old.schema_version {
        return Baseline { reason: "schema" };
    }
    // The Bank decoder initializes all four counters at one. Never overwrite
    // a conflicting explicit stamp when filling those placeholders.
    if next.writer_epoch != 1 && next.writer_epoch != old.writer_epoch {
        return Baseline {
            reason: "writer_epoch",
        };
    }
    if next.online_generation != 1 && next.online_generation != old.online_generation {
        return Baseline {
            reason: "online_generation",
        };
    }
    if next.journal_seq != 1 && next.journal_seq != old.journal_seq + 1 {
        return Baseline { reason: "sequence" };
    }
    if next.canonical_epoch != 1 && next.canonical_epoch != old.canonical_epoch {
        return Baseline {
            reason: "canonical_epoch",
        };
    }
    if next.scope_hash != old.scope_hash {
        return Baseline { reason: "scope" };
    }
    if next.adapter_set_hash != old.adapter_set_hash {
        return Baseline { reason: "adapters" };
    }
    if next.block.parent_hash != old.block.hash {
        return Baseline {
            reason: "parent_hash",
        };
    }
    if next.block.number_or_slot <= old.block.number_or_slot {
        return Baseline { reason: "slot" };
    }
    if candidate.source.is_empty() || candidate.source == proof.0 {
        return Baseline { reason: "source" };
    }
    if candidate.history_gaps != proof.1 {
        return Baseline {
            reason: "history_gaps",
        };
    }
    if candidate.history_gap_archive.as_ref() != proof.2 {
        return Baseline {
            reason: "history_gap_archive",
        };
    }
    Decision::Block {
        predecessor: old.clone(),
    }
}

pub(crate) fn stamp(snapshot: &mut Snapshot, predecessor: &SnapshotRef) -> Result<()> {
    let next = &mut snapshot.reference;
    next.writer_epoch = predecessor.writer_epoch;
    next.online_generation = predecessor.online_generation;
    next.canonical_epoch = predecessor.canonical_epoch;
    next.journal_seq = predecessor
        .journal_seq
        .checked_add(1)
        .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
    Ok(())
}

#[cfg(test)]
#[path = "block_commit_tests.rs"]
mod tests;
