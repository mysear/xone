package service

import (
	"bytes"
	"context"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
)

func TestCommittedBaselineRequiresTheSameCurrentBlockAndPolicy(t *testing.T) {
	ctx := context.Background()
	s, err := testSnapshotSource(t)(ctx, config.Chain{})
	if err != nil {
		t.Fatal(err)
	}
	s.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli())
	ref := s.Reference
	ch := config.Chain{Key: ref.Block.ChainKey, Owner: ref.OwnerService, Assignment: ref.OwnerAssignmentVersion}
	for _, pool := range s.Pools {
		ch.Pools = append(ch.Pools, config.PoolConfig{ID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1, Protocol: pool.Protocol, FeeNumerator: pool.FeeNumerator, FeeDenominator: pool.FeeDenominator})
	}
	digest, err := recoveryDigest(ch)
	if err != nil {
		t.Fatal(err)
	}
	candidate := committedBaseline{snapshot: s, evidence: journal.RecoveryEvidence{Policy: digest}}
	check := func(block domain.BlockRef, policy string, budget int) bool {
		return candidate.available(ctx, ch, block, policy, 60000, budget, nil)
	}
	if !check(ref.Block, digest, 1<<20) {
		t.Fatal("same anchored state not selected")
	}
	other := ref.Block
	other.Hash = "fork"
	if check(other, digest, 1<<20) || check(ref.Block, "", 1<<20) || check(ref.Block, digest, 1) {
		t.Fatal("unqualified snapshot reused")
	}
	ch.Pools[0].FeeNumerator++
	changed, err := recoveryDigest(ch)
	if err != nil || check(ref.Block, changed, 1<<20) {
		t.Fatal("changed fee policy accepted", err)
	}
	policy := scopePolicy{ref: ref, digest: digest}
	unit := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: s}
	if policy.forUnit(unit) != digest {
		t.Fatal("missing baseline policy")
	}
	payload, err := journal.EncodeUnit(unit)
	if err != nil {
		t.Fatal(err)
	}
	candidate.evidence.Payload = payload
	candidate.evidence.PayloadSHA256 = rawDigest(payload)
	candidate.evidence.TopicID = "1234567890abcdef1234567890abcdef"
	candidate.evidence.Position = journal.UnitPosition{BeginOffset: 12, Cursor: journal.Cursor{Topic: "test", Offset: 15}}
	archive, err := ingest.OpenArchive(t.TempDir(), ingest.ArchiveLimits{MaxBytes: 1 << 20, MaxRecords: 10, MaxRecordBytes: 1 << 18})
	if err != nil {
		t.Fatal(err)
	}
	defer archive.Close()
	receipt, err := candidate.retain(newRawRecorder(ch.Key, archive))
	if err != nil || receipt.Owner.ProviderID != "kafka-unit/1234567890abcdef1234567890abcdef/0/12/15/"+digest {
		t.Fatal("raw location", receipt, err)
	}
	got, err := archive.Read(receipt)
	if err != nil || !bytes.Equal(got, payload) {
		t.Fatal("lost original Unit", err)
	}
	unit.Kind = "BLOCK_COMMIT"
	unit.Snapshot.Reference.JournalSeq++
	unit.Snapshot.Reference.Block.Number++
	if policy.forUnit(unit) != digest {
		t.Fatal("missing child policy")
	}
	unit.Snapshot.Reference.OnlineGeneration++
	if policy.forUnit(unit) != "" {
		t.Fatal("inherited stale policy")
	}
}
