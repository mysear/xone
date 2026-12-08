package service

import (
	"context"
	"errors"
	"fmt"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/rpc"
)

type forkFixture struct {
	blocks   map[uint64]domain.Snapshot
	head     uint64
	disagree bool
	reads    []uint64
}

func (f *forkFixture) ReadState(_ context.Context, tag string, complete bool) (domain.BlockRef, []domain.Pool, error) {
	n := f.head
	if strings.HasPrefix(tag, "0x") {
		n, _ = strconv.ParseUint(tag[2:], 16, 64)
	}
	s, ok := f.blocks[n]
	if !ok {
		return domain.BlockRef{}, nil, fmt.Errorf("MISSING_FIXTURE_BLOCK")
	}
	if complete {
		f.reads = append(f.reads, n)
	}
	return s.Reference.Block, s.Pools, nil
}
func (f *forkFixture) ConfirmBlock(_ context.Context, _ domain.BlockRef) error {
	if f.disagree {
		return fmt.Errorf("FORK_PROVIDER_DISAGREEMENT")
	}
	return nil
}
func forkService(t *testing.T) (*Service, config.Chain, domain.Snapshot, *forkFixture) {
	t.Helper()
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	configureHistoryFixturePool(cfg)
	s, e := NewWithSource(cfg, historySnapshotSource)
	if e != nil {
		t.Fatal(e)
	}
	t.Cleanup(s.Close)
	if e = s.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	ch := cfg.Config.Chains[0]
	ch.ReorgWindow = 4
	base, _ := s.stores[ch.Key].Current()
	tip := base
	for n := uint64(101); n <= 102; n++ {
		next := tip
		next.Reference.JournalSeq++
		next.Reference.Block.Number = n
		next.Reference.Block.ParentHash = tip.Reference.Block.Hash
		next.Reference.Block.Hash = fmt.Sprintf("0x%064x", n+1000)
		if e = s.stores[ch.Key].Commit(next); e != nil {
			t.Fatal(e)
		}
		tip = next
	}
	f := &forkFixture{blocks: map[uint64]domain.Snapshot{100: base}, head: 103}
	parent := base.Reference.Block.Hash
	for n := uint64(101); n <= 103; n++ {
		next := base
		next.Reference.Block.Number = n
		next.Reference.Block.ParentHash = parent
		next.Reference.Block.Hash = fmt.Sprintf("0x%064x", n+2000)
		next.Pools = append([]domain.Pool(nil), base.Pools...)
		next.Pools[0].Reserve0 = domain.Amount(fmt.Sprint(1000000 + n))
		f.blocks[n] = next
		parent = next.Reference.Block.Hash
	}
	return s, ch, tip, f
}
func TestBoundedForkPublishesOnlyBeginAndCompleteBranch(t *testing.T) {
	s, ch, tip, f := forkService(t)
	if e := s.recoverFork(context.Background(), ch, tip, f); e != nil {
		t.Fatal(e)
	}
	got, ready := s.stores[ch.Key].Current()
	if !ready || got.Reference.Block.Hash != fmt.Sprintf("0x%064x", 2103) || got.Reference.CanonicalEpoch != tip.Reference.CanonicalEpoch+1 || got.Reference.JournalSeq != tip.Reference.JournalSeq+3 || got.Reference.OnlineGeneration != tip.Reference.OnlineGeneration {
		t.Fatal(got.Reference, ready)
	}
	if fmt.Sprint(f.reads) != "[101 102 103]" {
		t.Fatal("new branch not read in order", f.reads)
	}
	records, e := s.stores[ch.Key].Records(tip.Reference.JournalSeq, 10)
	if e != nil || len(records) != 3 || records[0].Kind != "ONLINE_SCOPE_REVOKED" || records[1].Kind != "REORG_BEGIN" || records[2].Kind != "REORG_COMMIT" {
		t.Fatal(records, e)
	}
	parent, e := s.stores[ch.Key].UndoParent(got)
	if e != nil || parent.Reference.Block.Hash != fmt.Sprintf("0x%064x", 2102) {
		t.Fatal("replacement undo lost", e)
	}
}

type headerFirstForkFixture struct {
	*forkFixture
	stateReads  []string
	headerReads []string
}

func (f *headerFirstForkFixture) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	f.headerReads = append(f.headerReads, tag)
	block, _, err := f.forkFixture.ReadState(ctx, tag, false)
	return block, err
}

func TestForkRecoveryUsesTheObservedHeadAndAlreadyQualifiedTail(t *testing.T) {
	s, ch, tip, fixture := forkService(t)
	observedHead := fixture.blocks[103].Reference.Block
	// A subsequent moving-tag request would point at a different height.
	fixture.head = 100
	reader := &headerFirstForkFixture{forkFixture: fixture}
	observation := &forkObservation{head: observedHead, tail: map[uint64]domain.BlockRef{
		101: fixture.blocks[101].Reference.Block,
		102: fixture.blocks[102].Reference.Block,
		103: observedHead,
	}}
	if err := s.recoverForkFrom(t.Context(), ch, tip, reader, observation); err != nil {
		t.Fatal(err)
	}
	got, ready := s.stores[ch.Key].Current()
	if !ready || got.Reference.Block != observedHead || got.Reference.CanonicalEpoch != tip.Reference.CanonicalEpoch+1 {
		t.Fatal(got.Reference, ready)
	}
	if !slices.Equal(reader.headerReads, []string{"0x64"}) || len(observation.tail) != 3 {
		t.Fatal("recovery changed or reacquired the observed range", reader.headerReads, observation.tail)
	}
}

func TestForkRecoveryKeepsCanonicalEpochWhenFreshHeadExtendsPublishedTip(t *testing.T) {
	s, ch, tip, _ := forkService(t)
	next := tip
	next.Reference.Block.Number++
	next.Reference.Block.ParentHash = tip.Reference.Block.Hash
	next.Reference.Block.Hash = fmt.Sprintf("0x%064x", 1103)
	reader := &forkFixture{head: next.Reference.Block.Number, blocks: map[uint64]domain.Snapshot{
		tip.Reference.Block.Number:  tip,
		next.Reference.Block.Number: next,
	}}
	if err := s.recoverFork(t.Context(), ch, tip, reader); !errors.Is(err, errObservedHeadChanged) {
		t.Fatal("expected a new baseline qualification", err)
	}
	store := s.stores[ch.Key]
	if _, ready := store.Current(); ready || store.DurableRef().CanonicalEpoch != tip.Reference.CanonicalEpoch {
		t.Fatal("a non-fork published a canonical epoch", store.DurableRef(), ready)
	}
	records, err := store.Records(tip.Reference.JournalSeq, 3)
	if err != nil || len(records) != 1 || records[0].Kind != "ONLINE_SCOPE_REVOKED" || len(reader.reads) != 0 {
		t.Fatal(records, reader.reads, err)
	}
}

func (f *headerFirstForkFixture) ReadState(ctx context.Context, tag string, complete bool) (domain.BlockRef, []domain.Pool, error) {
	f.stateReads = append(f.stateReads, tag)
	if tag == "0x65" || tag == "0x66" {
		return domain.BlockRef{}, nil, errors.New("unexpected state read at replaced height")
	}
	return f.forkFixture.ReadState(ctx, tag, complete)
}

func TestForkReadsPoolStateOnlyAtMatchingAncestor(t *testing.T) {
	s, ch, tip, fixture := forkService(t)
	reader := &headerFirstForkFixture{forkFixture: fixture}
	if err := s.recoverFork(context.Background(), ch, tip, reader); err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(reader.stateReads, []string{"0x64"}) {
		t.Fatalf("unexpected state reads while finding the ancestor: %v", reader.stateReads)
	}
}

type settlementForkFixture struct {
	*forkFixture
	ends map[uint64]bool
}

func (f settlementForkFixture) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	block, _, err := f.forkFixture.ReadState(ctx, tag, false)
	return block, err
}

func (f settlementForkFixture) ReadState(ctx context.Context, tag string, complete bool) (domain.BlockRef, []domain.Pool, error) {
	block, pools, err := f.forkFixture.ReadState(ctx, tag, complete)
	if err == nil && !f.ends[block.Number] {
		return block, nil, evm.ErrExecutionStateNotDirectlySettled
	}
	return block, pools, err
}

func (f settlementForkFixture) ReadSettlement(_ context.Context, first uint64, head domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error) {
	facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder}
	for height := first; height <= head.Number; height++ {
		state := f.blocks[height]
		facts.Blocks = append(facts.Blocks, domain.FactBlock{Block: state.Reference.Block})
		if f.ends[height] {
			f.reads = append(f.reads, height)
			return state.Reference.Block, state.Pools, facts, nil
		}
	}
	return domain.BlockRef{}, nil, nil, errors.New("MISSING_SETTLEMENT_FIXTURE")
}

type settlementReadFunc func(context.Context, uint64, domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error)

func (f settlementReadFunc) ReadSettlement(ctx context.Context, first uint64, head domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error) {
	return f(ctx, first, head)
}

func TestAvalancheBoundedForkRestoresSettledWindows(t *testing.T) {
	ctx := context.Background()
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	chain := cfg.Config.Chains[0]
	chain.Key, chain.BlockIntegrity, chain.Confirmation, chain.ReorgWindow = "evm:43114", evm.ChainNativeCommitmentsV2, "finalized", 8
	chain.NativeProof = &config.NativeProofConfig{MaxBytes: 64 << 20, MaxHeaders: 64, MaxTransactions: 4096, MaxLookahead: 32, MaxWindowBlocks: 16}
	cfg.Config.Chains[0] = chain
	cfg.Config.State.Path = t.TempDir()
	s, err := NewWithSource(cfg, historySnapshotSource)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err = s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	store := s.stores[chain.Key]
	base, ready := store.Current()
	if !ready {
		t.Fatal("missing baseline")
	}
	old := base
	oldBlocks := make([]domain.BlockRef, 0, 4)
	for height := uint64(101); height <= 104; height++ {
		block := old.Reference.Block
		if len(oldBlocks) > 0 {
			block = oldBlocks[len(oldBlocks)-1]
		}
		block.Number, block.ParentHash, block.Hash = height, block.Hash, fmt.Sprintf("0x%064x", height+1000)
		oldBlocks = append(oldBlocks, block)
		if height%2 == 0 {
			old.Reference.Block = block
			old.Reference.JournalSeq++
			facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder,
				Blocks: []domain.FactBlock{{Block: oldBlocks[len(oldBlocks)-2]}, {Block: block}}}
			if err = store.ApplyLocal(journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: old, NormalizedFacts: facts}); err != nil {
				t.Fatal(err)
			}
		}
	}
	alt := settlementForkFixture{forkFixture: &forkFixture{blocks: map[uint64]domain.Snapshot{100: base}, head: 105}, ends: map[uint64]bool{100: true, 103: true, 105: true}}
	for height := uint64(101); height <= alt.head; height++ {
		state := base
		block := &state.Reference.Block
		block.Number, block.ParentHash, block.Hash = height, alt.blocks[height-1].Reference.Block.Hash, fmt.Sprintf("0x%064x", height+2000)
		if height <= 102 {
			*block = oldBlocks[height-101]
		}
		alt.blocks[height] = state
	}
	if err = s.recoverFork(ctx, chain, old, alt); err != nil {
		t.Fatal(err)
	}
	current, ready := store.Current()
	if !ready || current.Reference.Block != alt.blocks[105].Reference.Block || current.Reference.CanonicalEpoch != old.Reference.CanonicalEpoch+1 || !slices.Equal(alt.reads, []uint64{103, 105}) {
		t.Fatal(current.Reference, ready, alt.reads)
	}
	records, err := store.Records(old.Reference.JournalSeq, 3)
	if err != nil || len(records) != 3 || records[2].Kind != "REORG_COMMIT" {
		t.Fatal(records, err)
	}
	reverted := append([]domain.BlockRef(nil), oldBlocks...)
	slices.Reverse(reverted)
	facts := records[2].NormalizedFacts
	if facts == nil || !slices.Equal(facts.RevertedBlocks, reverted) || len(facts.Blocks) != 5 {
		t.Fatal(facts)
	}
	parent, removed, err := store.UndoSettlement(current)
	if err != nil || parent.Reference.Block != alt.blocks[103].Reference.Block || len(removed) != 2 {
		t.Fatal(parent.Reference, removed, err)
	}
	parent, removed, err = store.UndoSettlement(parent)
	if err != nil || parent.Reference.Block != base.Reference.Block || len(removed) != 3 {
		t.Fatal(parent.Reference, removed, err)
	}

	for _, timeout := range []error{
		context.DeadlineExceeded,
		&rpc.CallError{Class: rpc.Transient, Code: rpc.ErrAttemptTimeout.Error(), Cause: rpc.ErrAttemptTimeout},
	} {
		t.Run(timeout.Error()+" retries the same unpublished window", func(t *testing.T) {
			next := current.Reference.Block
			next.Number++
			next.ParentHash, next.Hash = next.Hash, fmt.Sprintf("0x%064x", next.Number+2000)
			reads := 0
			reader := settlementReadFunc(func(_ context.Context, first uint64, head domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error) {
				reads++
				if first != next.Number || head != next {
					t.Fatalf("retry changed the requested window: %d %v", first, head)
				}
				if reads == 1 {
					return domain.BlockRef{}, nil, nil, timeout
				}
				facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder,
					Blocks: []domain.FactBlock{{Block: next}}}
				return next, current.Pools, facts, nil
			})
			updated, err := s.publishAvalancheSettlement(ctx, chain, current, next, reader, nil,
				map[uint64]domain.BlockRef{next.Number: next})
			if err != nil || reads != 2 || updated.Reference.Block != next || updated.Reference.JournalSeq != current.Reference.JournalSeq+1 ||
				updated.Reference.OnlineGeneration != current.Reference.OnlineGeneration {
				t.Fatal(updated.Reference, reads, err)
			}
			records, err := store.Records(current.Reference.JournalSeq, 2)
			if err != nil || len(records) != 1 || records[0].Kind != "BLOCK_COMMIT" || records[0].Reference != updated.Reference {
				t.Fatal(records, err)
			}
			current = updated
		})
	}
}
func TestDeepOrUnconfirmedForkCannotPublishReady(t *testing.T) {
	for _, mode := range []string{"deep", "disagree", "gap"} {
		t.Run(mode, func(t *testing.T) {
			s, ch, tip, f := forkService(t)
			switch mode {
			case "deep":
				ch.ReorgWindow = 1
			case "disagree":
				f.disagree = true
			case "gap":
				b := f.blocks[102]
				b.Reference.Block.ParentHash = "wrong"
				f.blocks[102] = b
			}
			if e := s.recoverFork(context.Background(), ch, tip, f); e == nil {
				t.Fatal("invalid branch accepted")
			}
			if mode == "disagree" && s.stores[ch.Key].DurableRef().CanonicalEpoch != tip.Reference.CanonicalEpoch {
				t.Fatal("unconfirmed fork advanced canonical epoch")
			}
			if _, ready := s.stores[ch.Key].Current(); ready {
				t.Fatal("failed reorg made ready")
			}
			if _, e := s.stores[ch.Key].Bootstrap(); e == nil {
				t.Fatal("failed reorg bootstrap")
			}
		})
	}
}

func (f *forkFixture) ReadComplete(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error) {
	b, p, e := f.ReadState(ctx, tag, true)
	return b, p, []domain.SwapFact{}, e
}

// A corrupt discovery queue must not keep the last branch readable or prevent
// consumers from observing the revocation in the owner journal.
func TestForkRevocationSurvivesDiscoveryCleanupFailure(t *testing.T) {
	s, ch, parent := runtimeQueueFixture(t)
	ctx := t.Context()
	adapter := s.adapters[ch.Key].CopyWithChain(ch)
	primary := adapter.Client
	endpoint, err := url.Parse(primary.URLs[0])
	if err != nil {
		t.Fatal(err)
	}
	// Two controlled endpoints corroborate the replacement in this fixture.
	peer := httptest.NewServer(httputil.NewSingleHostReverseProxy(endpoint))
	t.Cleanup(peer.Close)
	adapter.Client = rpc.New([]string{primary.URLs[0], peer.URL}, primary.HTTP.Timeout, primary.MaxBytes)
	adapter.Client.HTTP.Transport = primary.HTTP.Transport
	if err = adapter.Client.VerifyEVM(ctx, ch.Key, ch.Genesis); err != nil {
		t.Fatal(err)
	}
	s.adapters[ch.Key] = adapter
	replacement, err := adapter.Header(ctx, "0xb")
	if err != nil || !replacement.Extends(parent.Reference.Block) {
		t.Fatalf("invalid replacement fixture: %+v, %v", replacement, err)
	}
	old := parent
	old.Reference.JournalSeq++
	old.Reference.Block = replacement
	old.Reference.Block.Hash = runtimeHash("7")
	store := s.stores[ch.Key]
	if err = store.Commit(old); err != nil {
		t.Fatal(err)
	}
	catalog := s.catalogRuntime[ch.Key]
	if err := catalog.db.Set(runtimeDiscoveryKey, []byte(`{"digest":"invalid"}`), nil); err != nil {
		t.Fatal(err)
	}
	if err := s.recoverForkFrom(ctx, ch, old, nil, &forkObservation{head: replacement}); !errors.Is(err, ingest.ErrCorrupt) {
		t.Fatalf("expected discovery corruption, got %v", err)
	}
	if _, ready := store.Current(); ready {
		t.Fatal("discovery cleanup failure left the old baseline online")
	}
	if _, err := store.Bootstrap(); err == nil {
		t.Fatal("discovery cleanup failure left bootstrap online")
	}
	records, err := store.Records(old.Reference.JournalSeq, 2)
	if err != nil || len(records) != 1 || records[0].Kind != "ONLINE_SCOPE_REVOKED" || store.DurableRef().CanonicalEpoch != old.Reference.CanonicalEpoch {
		t.Fatalf("missing revocation at original epoch: %+v, %v", records, err)
	}
	catalog.mu.Lock()
	defer catalog.mu.Unlock()
	if !catalog.revokedLocked(old.Reference.Block.Hash) {
		t.Fatal("discovery cleanup failure skipped catalog orphan tombstone")
	}
}
