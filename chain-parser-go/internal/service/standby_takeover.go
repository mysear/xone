package service

import (
	"context"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

type standbyTakeoverProof struct {
	evidence     journal.RecoveryEvidence
	anchorOffset int64
	scanStart    int64
}

// The mirror is a scan anchor, never the source of the pool bytes. Only a
// committed Unit read back from the bound topic can qualify for reuse.
func (w *writerSession) standbyTail(ctx context.Context) (*journal.Unit, journal.Cursor, *standbyTakeoverProof) {
	deadline, ok := ctx.Deadline()
	if !ok || ctx.Err() != nil {
		return nil, journal.Cursor{}, nil
	}
	// Leave most of the existing transaction deadline for a full scan if the
	// mirror is stale, cut by retention, or slow to attest.
	budget := min(time.Until(deadline)/4, time.Duration(w.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	if budget <= 0 {
		return nil, journal.Cursor{}, nil
	}
	try, cancel := context.WithTimeout(ctx, budget)
	defer cancel()
	checkpoint, err := w.store.LoadStandbyCheckpoint(w.cfg.Config.Journal.MaxBytes)
	if err != nil || checkpoint == nil || try.Err() != nil {
		return nil, journal.Cursor{}, nil
	}
	ref := checkpoint.Unit.Snapshot.Reference
	if !standbyOwnsReference(w.chain, ref) || ref.WriterEpoch >= w.lease.WriterEpoch ||
		bootstrap.CheckFresh(checkpoint.Unit.Snapshot, uint64(time.Now().UnixMilli()), w.cfg.Config.MaxBaselineAgeMS(w.chain.Key)) != nil {
		return nil, journal.Cursor{}, nil
	}
	hash, err := checkpoint.Unit.CanonicalHash()
	if err != nil || try.Err() != nil {
		return nil, journal.Cursor{}, nil
	}
	anchor := journal.TailAnchor{TopicID: checkpoint.TopicID, UnitHash: hash,
		Position: journal.UnitPosition{BeginOffset: checkpoint.BeginOffset, Cursor: checkpoint.Cursor}}
	recovery, err := w.kafka.ReadBoundRecoveryTail(try, 0, &anchor)
	latest, cursor := recovery.Latest, recovery.Cursor
	if err != nil || latest == nil || try.Err() != nil ||
		bootstrap.CheckTimestampMS(ref.Block.TimestampMS, uint64(time.Now().UnixMilli()), w.cfg.Config.MaxBaselineAgeMS(w.chain.Key)) != nil ||
		!standbyOwnsReference(w.chain, latest.Snapshot.Reference) ||
		!standbyTailCoversFloor(latest.Snapshot.Reference, w.store.DurableRef(), w.lease) {
		return nil, journal.Cursor{}, nil
	}
	return latest, cursor, &standbyTakeoverProof{anchorOffset: checkpoint.Cursor.Offset, scanStart: anchor.Position.BeginOffset, evidence: recovery.Evidence}
}

func standbyTailCoversFloor(ref, local domain.SnapshotRef, lease control.Lease) bool {
	if ref.WriterEpoch >= lease.WriterEpoch || ref.WriterEpoch < local.WriterEpoch ||
		ref.JournalSeq < max(lease.JournalSeq, local.JournalSeq) ||
		ref.OnlineGeneration < max(lease.Generation, local.OnlineGeneration) ||
		ref.CanonicalEpoch < max(lease.CanonicalEpoch, local.CanonicalEpoch) {
		return false
	}
	return local.JournalSeq == 0 || ref.JournalSeq > local.JournalSeq || ref == local
}
