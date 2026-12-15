package service

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/rpc"
)

func TestCommittedAlignmentBudgetsAndRecordingFailure(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	snapshot, err := testSnapshotSource(t)(ctx, config.Chain{})
	if err != nil {
		t.Fatal(err)
	}
	snapshot.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli()) - 2000
	ref := snapshot.Reference
	ch := config.Chain{Key: ref.Block.ChainKey, Owner: ref.OwnerService, Assignment: ref.OwnerAssignmentVersion, BlockIntegrity: evm.ChainNativeCommitmentsV2}
	for _, pool := range snapshot.Pools {
		ch.Pools = append(ch.Pools, config.PoolConfig{ID: pool.PoolID, Token0: pool.Token0, Token1: pool.Token1, Protocol: pool.Protocol, FeeNumerator: pool.FeeNumerator, FeeDenominator: pool.FeeDenominator})
	}
	digest, err := recoveryDigest(ch)
	if err != nil {
		t.Fatal(err)
	}
	base := &committedBaseline{snapshot: snapshot, evidence: journal.RecoveryEvidence{Policy: digest}}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`{"jsonrpc":"2.0","id":1,"result":null}`))
	}))
	defer server.Close()
	client := rpc.New([]string{server.URL}, time.Second, 1<<20)
	client.SetRecorder(func(context.Context, string, string, json.RawMessage, []byte) error {
		return errors.New("archive unavailable")
	})
	a := &evm.Adapter{Chain: ch, Client: client}
	s := &Service{cfg: &config.Snapshot{}}
	cfg := &s.cfg.Config
	cfg.Startup.MaxAge = 60000
	cfg.Startup.MaxTail = 1
	cfg.Journal.TimeoutMS = 1000
	cfg.Journal.MaxBytes = 1 << 20
	head := domain.BlockRef{ChainKey: ch.Key, Number: ref.Block.Number + 1, ParentHash: ref.Block.Hash, Hash: "0x" + strings.Repeat("c", 64), TimestampMS: ref.Block.TimestampMS + 1000}
	align := func() (*scopeBaseline, error) {
		return s.alignCommittedTail(ctx, a, base, digest, head, snapshot.Pools, []evm.Receipt{})
	}
	aligned, err := align()
	if err != nil || aligned == nil || aligned.tailBytes == 0 || aligned.anchor.Height != ref.Block.Number || aligned.source != base.source() {
		t.Fatalf("adjacent alignment = %+v, err = %v", aligned, err)
	}
	cfg.Journal.MaxBytes = int(aligned.tailBytes) - 1
	if got, err := align(); err != nil || got != nil {
		t.Fatalf("byte fallback = %+v, err = %v", got, err)
	}
	cfg.Journal.MaxBytes = 1 << 20
	head.Number++
	head.ParentHash, head.Hash = head.Hash, "0x"+strings.Repeat("d", 64)
	head.TimestampMS += 1000
	if got, err := align(); err != nil || got != nil {
		t.Fatalf("block fallback = %+v, err = %v", got, err)
	}
	cfg.Startup.MaxTail = 2
	if got, err := align(); !errors.Is(err, rpc.ErrRecordingFailed) || got != nil {
		t.Fatalf("archive failure = %+v, err = %v", got, err)
	}
}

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
