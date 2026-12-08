package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/cockroachdb/pebble"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

func configureHistoryFixturePool(cfg *config.Snapshot) {
	cfg.Config.Chains[0].Pools = []config.PoolConfig{{ID: "0x" + strings.Repeat("03", 20), Protocol: "uniswap-v2",
		Token0: "0x" + strings.Repeat("01", 20), Token1: "0x" + strings.Repeat("02", 20), FeeNumerator: 3, FeeDenominator: 1000}}
}

func TestNormalHistoryLifecycleRegistersGapsWithoutBlockingFirstScope(t *testing.T) {
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	configureHistoryFixturePool(cfg)
	service, e := NewWithSource(cfg, historySnapshotSource)
	if e != nil {
		t.Fatal(e)
	}
	defer service.Close()
	if e = service.Start(context.Background()); e != nil {
		t.Fatal(e)
	}
	key := cfg.Config.Chains[0].Key
	history := service.historyRuntime[key]
	if history == nil {
		t.Fatal("normal baseline did not initialize isolated history runtime")
	}
	history.Pause(true)
	status, e := history.SourceStatus(context.Background())
	if e != nil {
		t.Fatal(e)
	}
	if len(status.Queue.Gaps) == 0 || status.Queue.Complete {
		t.Fatal("old baseline gaps not independently registered", status.Queue)
	}
	current, ready := service.stores[key].Current()
	if !ready || len(current.Pools) == 0 {
		t.Fatal("paused/unavailable history blocked qualified online scope")
	}
	baselineQueued := false
	for _, job := range status.Queue.Jobs {
		if job.From <= current.Reference.Block.Number && job.To >= current.Reference.Block.Number {
			baselineQueued = true
		}
	}
	if !baselineQueued {
		t.Fatal("snapshot H has no fact batch and was omitted from background history", status.Queue)
	}
	service.setHistoryInitError(key, errors.New("HISTORY_CAPACITY_RETRY"))
	service.recordHistoryBaseline(context.Background(), cfg.Config.Chains[0], current)
	merged := map[string]any{}
	service.addNormalHistoryStatus(context.Background(), key, merged)
	if _, staleError := merged["history_runtime_error"]; staleError {
		t.Fatal("successful scope refresh retained old background error", merged)
	}
}

func TestNormalReorgRefreshesHistoryCanonicalScope(t *testing.T) {
	s, ch, tip, reader := forkService(t)
	history := s.historyRuntime[ch.Key]
	history.Pause(true)
	before, err := history.SourceStatus(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if err = s.recoverFork(context.Background(), ch, tip, reader); err != nil {
		t.Fatal(err)
	}
	current, ready := s.stores[ch.Key].Current()
	after, err := history.SourceStatus(context.Background())
	if err != nil || !ready || after.Queue.ScopeStale || after.Queue.CanonicalEpoch != current.Reference.CanonicalEpoch || after.Queue.Revision == before.Queue.Revision {
		t.Fatalf("committed reorg left history on old revision: before=%+v after=%+v owner=%+v ready=%v err=%v", before.Queue, after.Queue, current.Reference, ready, err)
	}
	if s.historyInitErrors[ch.Key] != "" {
		t.Fatal("history refresh failed", s.historyInitErrors[ch.Key])
	}
}

func TestReorgContinuesHistoryForAdmittedSlipstreamPool(t *testing.T) {
	ctx := t.Context()
	raw, err := os.ReadFile("../../test/contracts/slipstream-context-state.json")
	if err != nil {
		t.Fatal(err)
	}
	var sample struct {
		Cases []struct {
			Pool   domain.Pool
			Config config.PoolConfig
		}
	}
	if err := json.Unmarshal(raw, &sample); err != nil || len(sample.Cases) == 0 {
		t.Fatal("missing Slipstream fixture", err)
	}
	pool, poolConfig := sample.Cases[0].Pool, sample.Cases[0].Config
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	ch := cfg.Config.Chains[0]
	ch.Key, ch.Confirmation, ch.SlipstreamJournal = "evm:8453", "finalized", true
	ch.BlockIntegrity = evm.ChainNativeCommitmentsV2
	ch.NativeProof = &config.NativeProofConfig{MaxBytes: 4 << 20, MaxHeaders: 16, MaxWindowBlocks: 8, MaxTransactions: 128, MaxLookahead: 16}
	cfg.Config.Chains[0] = ch
	s, err := NewWithSource(cfg, historySnapshotSource)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()

	stamp := uint64(time.Now().Unix())
	bank := func(height uint64, hash, parent string) domain.Snapshot {
		block := domain.BlockRef{ChainKey: ch.Key, Number: height, Hash: hash, ParentHash: parent, TimestampMS: stamp * 1000}
		view, state := pool, *pool.SlipstreamContext
		state.BlockNumber, state.BlockHash, state.Timestamp = block.Number, block.Hash, stamp
		view.ChainKey, view.SlipstreamContext = ch.Key, &state
		snapshot, err := domain.NewCurrentStateBaseline(block, []domain.Pool{view}, ch.Owner, ch.Assignment, 0)
		if err != nil {
			t.Fatal(err)
		}
		snapshot.Reference.WriterEpoch, snapshot.Reference.OnlineGeneration, snapshot.Reference.JournalSeq = 1, 1, 1
		return snapshot
	}
	base := bank(100, runtimeHash("a"), runtimeHash("9"))
	tip := bank(101, runtimeHash("b"), base.Reference.Block.Hash)
	tip.Reference.JournalSeq = 2
	replacement := bank(101, runtimeHash("c"), base.Reference.Block.Hash)
	creation := bank(97, runtimeHash("7"), runtimeHash("6"))
	store := s.stores[ch.Key]
	if err := store.InstallBaseline(base); err != nil {
		t.Fatal(err)
	}
	selected := ch
	selected.Pools = []config.PoolConfig{poolConfig}
	s.initHistoryLifecycle(ctx)
	s.recordHistoryBaseline(ctx, selected, base)
	history := s.historyRuntime[ch.Key]
	if history == nil {
		t.Fatal("initial history binding failed", s.historyInitErrors[ch.Key])
	}
	history.Pause(true)
	if err := store.Commit(tip); err != nil {
		t.Fatal(err)
	}

	anchor, fence := runtimeAnchor(tip.Reference), runtimeFence(tip.Reference)
	factory := pool.SlipstreamContext.Core.Factory
	candidate := ingest.FactoryCandidate{Chain: ch.Key, Factory: factory, Version: historicalFactoryVersion,
		Height: creation.Reference.Block.Number, BlockHash: creation.Reference.Block.Hash, Pool: pool.PoolID}
	entry := RuntimeCatalogEntry{Admission: ingest.PoolAdmission{Candidate: candidate}, Config: poolConfig, Pool: tip.Pools[0]}
	db, err := pebble.Open(t.TempDir(), &pebble.Options{})
	if err != nil {
		t.Fatal(err)
	}
	client := rpc.New(ch.RPCURLs, time.Second, 1<<20)
	supported := rpc.Capability{Status: rpc.Supported}
	provider := ProviderRuntimeStatus{Identity: supported, Head: supported, CurrentHashPinned: supported,
		CurrentCodePinned: supported, CurrentCallPinned: supported, HTTPHead: anchor, CheckedAt: time.Now()}
	catalog := &CatalogRuntime{db: db, active: true, anchor: anchor,
		options: CatalogRuntimeOptions{Chain: ch, HistoryClient: client, Archive: historyArchive(t),
			Providers:  &ProviderRuntime{chain: ch.Key, cfg: probeConfig(), snapshot: ProviderSnapshot{Providers: []ProviderRuntimeStatus{provider}}},
			Config:     config.DynamicCatalogConfig{MaxCandidates: 8, MaxBytes: 1 << 20, Sources: []config.FactoryDeployment{{Address: factory, Version: historicalFactoryVersion}}},
			CheckFence: func(context.Context, CatalogFence) error { return nil }},
		disk:   catalogDisk{Version: 1, Chain: ch.Key, Fence: fence, Online: []RuntimeCatalogEntry{entry}},
		online: RuntimeCatalogSnapshot{Namespace: ingest.CatalogOnline, Ready: true, Anchor: anchor, Fence: fence, Entries: []RuntimeCatalogEntry{entry}},
	}
	log := ingest.FactoryLog{Address: factory, BlockHash: candidate.BlockHash, BlockNumber: candidate.Height,
		TransactionHash: runtimeHash("5"), Topics: []string{ingest.SlipstreamPoolCreatedTopic,
			"0x" + strings.Repeat("0", 24) + pool.Token0[2:], "0x" + strings.Repeat("0", 24) + pool.Token1[2:], fmt.Sprintf("0x%064x", pool.ConcentratedCore().TickSpacing)},
		Data: "0x" + strings.Repeat("0", 24) + pool.PoolID[2:]}
	catalog.disk.Blocks = []catalogSavedBlock{{Namespace: ingest.CatalogOnline, Block: ingest.FactoryBlock{Chain: ch.Key,
		Anchor:   ingest.Cursor{Height: candidate.Height, Hash: candidate.BlockHash},
		Raw:      ingest.RawRef{Owner: ingest.Owner{ProviderID: historicalFactoryProvider}},
		Receipts: []ingest.FactoryReceipt{{Logs: []ingest.FactoryLog{log}}}}}}
	s.catalogRuntime = map[string]*CatalogRuntime{ch.Key: catalog}
	s.adapters[ch.Key] = &evm.Adapter{Client: client, Chain: ch}
	reader := &headerFirstForkFixture{forkFixture: &forkFixture{head: 101, blocks: map[uint64]domain.Snapshot{97: creation, 100: base, 101: replacement}}}
	if err := s.recoverFork(ctx, ch, tip, reader); err != nil {
		t.Fatal(err)
	}
	current, ready := store.Current()
	status, err := history.SourceStatus(ctx)
	wantDataset, datasetErr := evm.HistoryDatasetID(selected)
	if err != nil || datasetErr != nil || !ready || current.Reference.Block != replacement.Reference.Block || status.Queue.ScopeStale ||
		status.Queue.CanonicalEpoch != current.Reference.CanonicalEpoch || status.Queue.DatasetID != wantDataset || s.historyInitErrors[ch.Key] != "" {
		t.Fatalf("reorg did not retain the admitted history scope: ready=%v ref=%+v history=%+v err=%v dataset_err=%v", ready, current.Reference, status.Queue, err, datasetErr)
	}

	// The catalog begins the new epoch before the history worker has renewed
	// the old creation seal. Stay at the committed reference until admission.
	catalog.active, catalog.onlineChecked = true, true
	catalog.anchor, catalog.disk.Fence = runtimeAnchor(current.Reference), runtimeFence(current.Reference)
	if _, _, err := s.runtimeScopeAdapter(ctx, ch, current); !errors.Is(err, errHistoricalFactoryRequalificationPending) {
		t.Fatal("an unqualified historical pool did not pause incremental collection", err)
	}
	unrelated := []historicalFactoryWork{{Block: domain.BlockRef{ChainKey: ch.Key, Hash: runtimeHash("8")}, Sealed: true, SealEpoch: current.Reference.CanonicalEpoch}}
	if work := catalog.nextHistoricalFactoryInboxLocked(current.Reference, unrelated); work == nil {
		t.Fatal("the unrelated sealed candidate must be eligible to exercise contention")
	}
	if retry := catalog.preferredHistoricalFactoryRetryLocked(current); retry != nil {
		t.Fatal("an old-epoch creation was reused before independent requalification")
	}
	catalog.rememberHistoricalEpochLocked(candidate.BlockHash, current.Reference.CanonicalEpoch)
	if retry := catalog.preferredHistoricalFactoryRetryLocked(current); retry == nil || retry.Block.Anchor.Hash != candidate.BlockHash {
		t.Fatal("an unrelated deferred inbox candidate blocked restoration of the committed pool")
	}
	if _, _, err := s.runtimeScopeAdapter(ctx, ch, current); !errors.Is(err, errHistoricalFactoryRequalificationPending) {
		t.Fatal("epoch renewal without catalog admission did not pause incremental collection", err)
	}
	catalog.disk.Revoked = append(catalog.disk.Revoked, candidate.BlockHash)
	if _, _, err := s.runtimeScopeAdapter(ctx, ch, current); !errors.Is(err, bootstrap.ErrUnknownPool) {
		t.Fatal("an orphaned creation cannot justify waiting", err)
	}
	catalog.disk.Revoked = catalog.disk.Revoked[:len(catalog.disk.Revoked)-1]
	entry.Pool = current.Pools[0]
	provider.HTTPHead = catalog.anchor
	catalog.options.Providers.snapshot.Providers[0] = provider
	catalog.online = RuntimeCatalogSnapshot{Namespace: ingest.CatalogOnline, Ready: true, Anchor: catalog.anchor,
		Fence: catalog.disk.Fence, Revision: catalog.revision, Entries: []RuntimeCatalogEntry{entry}}
	adapter, selection, err := s.runtimeScopeAdapter(ctx, ch, current)
	if err != nil || selection == nil || len(adapter.Chain.Pools) != 1 || adapter.Chain.Pools[0].ID != pool.PoolID {
		t.Fatal("incremental reads did not recover the re-admitted historical pool", err)
	}
}
