package service

import (
	"context"
	"net/http"
	"slices"
	"sync/atomic"
	"testing"
	"time"

	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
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
	if err != nil || !slices.Equal(result.GetPoolIds(), []string{id}) || result.GetStrictHistoricalBankProof() || result.GetAcceptedReference() != nil {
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

func TestStateControlAnchoredPoolScope(t *testing.T) {
	cfg := startupIsolationConfig(t)
	cfg.Config.Journal.TimeoutMS = 30000
	cfg.Config.History.Enabled = false
	chain, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "pool-state")
	node.broken.Store(false)
	for i := 0; i < initialOwnerPoolLimit; i++ {
		pool := chain.Pools[0]
		pool.ID = catalogAddr(100 + i)
		chain.Pools = append(chain.Pools, pool)
	}
	cfg.Config.Chains = []config.Chain{chain}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	client := s.adapters[chain.Key].Client.HTTP
	upstream := client.Transport
	var stallNext atomic.Bool
	client.Transport = runtimeTestTransport(func(req *http.Request) (*http.Response, error) {
		if stallNext.Swap(false) {
			defer req.Body.Close()
			select {
			case <-req.Context().Done():
				return nil, req.Context().Err()
			case <-time.After(3 * time.Second):
				t.Error("scope budget did not reach RPC")
				return nil, context.DeadlineExceeded
			}
		}
		return upstream.RoundTrip(req)
	})
	ctx := context.Background()
	if err := s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	control := &stateControl{owner: s}
	store := s.stores[chain.Key]
	before := store.DurableRef()
	anchor, err := domain.RefToProto(before)
	if err != nil {
		t.Fatal(err)
	}
	request := &pb.StateScopeRequest{
		ChainKey: chain.Key, PoolIds: []string{chain.Pools[initialOwnerPoolLimit].ID},
		ExpectedOnlineGeneration: before.OnlineGeneration, ExpectedReference: anchor,
		BudgetMs: cfg.Config.Journal.TimeoutMS,
	}
	reads := node.identityReads.Load()
	for _, tc := range []struct {
		name string
		code codes.Code
		edit func(*pb.StateScopeRequest)
	}{
		{"missing budget", codes.InvalidArgument, func(r *pb.StateScopeRequest) { r.BudgetMs = 0 }},
		{"excess budget", codes.InvalidArgument, func(r *pb.StateScopeRequest) { r.BudgetMs++ }},
		{"missing anchor", codes.InvalidArgument, func(r *pb.StateScopeRequest) { r.ExpectedReference = nil }},
		{"malformed anchor", codes.InvalidArgument, func(r *pb.StateScopeRequest) { r.ExpectedReference.Block.Hash = nil }},
		{"different block", codes.FailedPrecondition, func(r *pb.StateScopeRequest) { r.ExpectedReference.Block.Hash[0] ^= 1 }},
		{"new assignment", codes.FailedPrecondition, func(r *pb.StateScopeRequest) { r.ExpectedReference.OwnerAssignmentVersion++ }},
		{"other writer", codes.FailedPrecondition, func(r *pb.StateScopeRequest) { r.ExpectedReference.WriterEpoch++ }},
		{"other cursor", codes.FailedPrecondition, func(r *pb.StateScopeRequest) { r.ExpectedReference.JournalSeq++ }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			invalid := proto.Clone(request).(*pb.StateScopeRequest)
			tc.edit(invalid)
			if _, err := control.EnsurePoolScope(ctx, invalid); status.Code(err) != tc.code {
				t.Fatalf("expected %v, got %v", tc.code, err)
			}
		})
	}
	if reads != node.identityReads.Load() || before != store.DurableRef() {
		t.Fatal("rejected anchor triggered acquisition")
	}
	stallNext.Store(true)
	short := proto.Clone(request).(*pb.StateScopeRequest)
	short.BudgetMs = 200
	if _, err := control.EnsurePoolScope(ctx, short); status.Code(err) != codes.DeadlineExceeded || stallNext.Load() {
		t.Fatalf("expected RPC deadline, got %v", err)
	}
	if current, ready := store.CurrentReference(); !ready || current != before {
		t.Fatal("timeout changed original scope")
	}
	node.broken.Store(true)
	legacy := proto.Clone(request).(*pb.StateScopeRequest)
	legacy.ExpectedReference, legacy.BudgetMs = nil, 0
	for _, tc := range []struct {
		req     *pb.StateScopeRequest
		message string
	}{
		{legacy, "POOL_SCOPE_RESTORE_FAILED"},
		{request, "POOL_SCOPE_RETAINED"},
	} {
		_, err := control.EnsurePoolScope(ctx, tc.req)
		if status.Code(err) != codes.Unavailable || status.Convert(err).Message() != tc.message {
			t.Fatalf("expected unavailable %s, got %v", tc.message, err)
		}
		if current, ready := store.CurrentReference(); !ready || current != before {
			t.Fatal("failed expansion changed original scope")
		}
	}
	node.broken.Store(false)
	// A moving head must not redirect an anchored request to a new block.
	node.nextLatest.Store(before.Block.Number + 1)
	result, err := control.EnsurePoolScope(ctx, request)
	if err != nil || !proto.Equal(result.GetAcceptedReference(), anchor) || !slices.Equal(result.GetPoolIds(), request.PoolIds) {
		t.Fatalf("missing accepted reference or pool: %v, %v", result, err)
	}
	after, err := domain.RefFromProto(result.Reference)
	if err != nil || after != store.DurableRef() || after.OnlineGeneration <= before.OnlineGeneration ||
		after.Block != before.Block || after.WriterEpoch != before.WriterEpoch || after.CanonicalEpoch != before.CanonicalEpoch {
		t.Fatalf("expanded reference mismatch: %+v, %v", after, err)
	}
	store.Suspend()
	request.ExpectedReference = result.Reference
	request.ExpectedOnlineGeneration = after.OnlineGeneration
	_, err = control.EnsurePoolScope(ctx, request)
	if status.Code(err) != codes.Unavailable || status.Convert(err).Message() != "POOL_SCOPE_NOT_READY" {
		t.Fatalf("suspended scope incorrectly qualified: %v", err)
	}
}
