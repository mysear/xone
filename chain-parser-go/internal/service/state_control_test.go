package service

import (
	"context"
	"slices"
	"testing"
	"time"

	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	pb "xone/common/protoc/golang/dexpb"
)

func TestStateControlRequiresCurrentCommittedOwnerState(t *testing.T) {
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Token = "parser-state-control-fixture-token"
	fixture := testSnapshotSource(t)
	s, err := NewWithSource(cfg, func(ctx context.Context, chain config.Chain) (domain.Snapshot, error) {
		snapshot, err := fixture(ctx, chain)
		snapshot.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli())
		return snapshot, err
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	ctx := context.Background()
	if err := s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	control := &stateControl{owner: s}
	key := cfg.Config.Chains[0].Key
	request := &pb.StateChainRequest{ChainKey: key}
	watermark := func(ctx context.Context, req any) (any, error) {
		return control.GetWatermark(ctx, req.(*pb.StateChainRequest))
	}
	assertStatus := func(err error, code codes.Code, message string) {
		t.Helper()
		got := status.Convert(err)
		if got.Code() != code || got.Message() != message {
			t.Fatalf("expected %s %s, got %v", code, message, err)
		}
	}
	_, err = s.authorizeStateControl(ctx, request, nil, watermark)
	assertStatus(err, codes.Unauthenticated, "UNAUTHORIZED")
	duplicate := metadata.NewIncomingContext(ctx, metadata.Pairs("authorization", "Bearer "+cfg.Token, "authorization", "Bearer "+cfg.Token))
	_, err = s.authorizeStateControl(duplicate, request, nil, watermark)
	assertStatus(err, codes.Unauthenticated, "UNAUTHORIZED")
	valid := metadata.NewIncomingContext(ctx, metadata.Pairs("authorization", "Bearer "+cfg.Token))
	if _, err = s.authorizeStateControl(valid, request, nil, watermark); err != nil {
		t.Fatal(err)
	}
	_, err = control.GetWatermark(ctx, &pb.StateChainRequest{ChainKey: "evm:123456"})
	assertStatus(err, codes.NotFound, "UNKNOWN_CHAIN")
	_, err = control.GetWatermark(ctx, &pb.StateChainRequest{ChainKey: "invalid"})
	assertStatus(err, codes.InvalidArgument, "INVALID_CHAIN_KEY")
	_, err = control.GetCheckpoint(ctx, request)
	assertStatus(err, codes.Unavailable, "BOOTSTRAP_NOT_READY")
	store := s.stores[key]
	current, ok := store.Current()
	if !ok {
		t.Fatal("baseline missing")
	}
	id := current.Pools[0].PoolID
	// Match the admitted catalog used by the existing HTTP scope fixture.
	cfg.Config.Chains[0].Pools = []config.PoolConfig{{ID: id}}
	scope := &pb.StateScopeRequest{ChainKey: key, PoolIds: []string{id}, ExpectedOnlineGeneration: current.Reference.OnlineGeneration + 1}
	_, err = control.EnsurePoolScope(ctx, scope)
	assertStatus(err, codes.FailedPrecondition, "POOL_SCOPE_GENERATION_CHANGED")
	scope.ExpectedOnlineGeneration--
	result, err := control.EnsurePoolScope(ctx, scope)
	if err != nil || !slices.Equal(result.GetPoolIds(), []string{id}) || result.GetStrictHistoricalBankProof() {
		t.Fatalf("scope result %v, %v", result, err)
	}
	current.Reference.OnlineGeneration++
	current.Reference.JournalSeq++
	current.HistoryGaps = []domain.Gap{{From: 1, To: 2, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}}
	if err := store.Prepare(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: current}); err != nil {
		t.Fatal(err)
	}
	cursor := journal.Cursor{Topic: "state-control-fixture", Partition: 0, Offset: 9007199254741013}
	if err := store.ApplyPrepared(cursor); err != nil {
		t.Fatal(err)
	}
	water, err := control.GetWatermark(ctx, request)
	if err != nil || len(water.GetHistoryGaps()) != 1 || water.GetHistoryGaps()[0].GetTo() != 2 {
		t.Fatalf("watermark evidence %v, %v", water, err)
	}
	ref, err := domain.RefFromProto(water.GetReference())
	if err != nil || ref != current.Reference {
		t.Fatalf("watermark reference %v, %v", ref, err)
	}
	boot, err := control.GetCheckpoint(ctx, request)
	if err != nil || boot.GetCursor().GetNextOffset() != cursor.Offset {
		t.Fatalf("committed checkpoint %v, %v", boot, err)
	}
	ref, err = domain.RefFromProto(boot.GetSnapshot().GetReference())
	if err != nil || ref != current.Reference {
		t.Fatalf("checkpoint reference %v, %v", ref, err)
	}
	store.SetAuthorityDeadline(time.Now().Add(-time.Second))
	_, err = control.GetWatermark(ctx, request)
	assertStatus(err, codes.Unavailable, "CHAIN_NOT_READY")
	_, err = control.GetCheckpoint(ctx, request)
	assertStatus(err, codes.Unavailable, "BOOTSTRAP_NOT_READY")
}
