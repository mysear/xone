package service

import (
	"testing"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
)

func TestStandbyTailCoversLeaseAndLocalFloor(t *testing.T) {
	local := domain.SnapshotRef{JournalSeq: 10, WriterEpoch: 2, OnlineGeneration: 3, CanonicalEpoch: 4}
	lease := control.Lease{JournalSeq: 11, WriterEpoch: 4, Generation: 4, CanonicalEpoch: 5}
	last := domain.SnapshotRef{JournalSeq: 11, WriterEpoch: 3, OnlineGeneration: 4, CanonicalEpoch: 5}
	if !standbyTailCoversFloor(last, local, lease) {
		t.Fatal("anchored tail meets both floors with a fenced prior writer")
	}
	for _, edit := range []func(*domain.SnapshotRef){
		func(ref *domain.SnapshotRef) { ref.WriterEpoch = lease.WriterEpoch },
		func(ref *domain.SnapshotRef) { ref.WriterEpoch = local.WriterEpoch - 1 },
		func(ref *domain.SnapshotRef) { ref.JournalSeq = lease.JournalSeq - 1 },
		func(ref *domain.SnapshotRef) { ref.OnlineGeneration = lease.Generation - 1 },
		func(ref *domain.SnapshotRef) { ref.CanonicalEpoch = lease.CanonicalEpoch - 1 },
	} {
		wrong := last
		edit(&wrong)
		if standbyTailCoversFloor(wrong, local, lease) {
			t.Fatalf("regressed or unfenced tail accepted: %+v", wrong)
		}
	}
	local = last
	local.Block.Hash = "different-block"
	if standbyTailCoversFloor(last, local, lease) {
		t.Fatal("same sequence overrode a conflicting local reference")
	}
}
