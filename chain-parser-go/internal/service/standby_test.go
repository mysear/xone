package service

import (
	"testing"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func TestStandbyTailReseedKeepsRevocationAndReferenceFences(t *testing.T) {
	old := journal.Unit{Kind: "ONLINE_SCOPE_REVOKED", Snapshot: domain.Snapshot{Reference: domain.SnapshotRef{
		Block: domain.BlockRef{ChainKey: "evm:1"}, OwnerService: "chain-parser-go", OwnerAssignmentVersion: 1,
		JournalSeq: 10, WriterEpoch: 4, CanonicalEpoch: 2, OnlineGeneration: 3,
	}}}
	newTail := old
	newTail.Kind = "BLOCK_COMMIT"
	newTail.Snapshot.Reference.JournalSeq += 7
	if err := validateStandbyReseed(old, newTail); err == nil {
		t.Fatal("tail reseed jumped past a revocation in the same generation")
	}
	newTail.Snapshot.Reference.OnlineGeneration++
	if err := validateStandbyReseed(old, newTail); err != nil {
		t.Fatal(err)
	}
	newTail.Snapshot.Reference.WriterEpoch--
	if err := validateStandbyReseed(old, newTail); err == nil {
		t.Fatal("tail reseed rolled back the writer generation")
	}
}
