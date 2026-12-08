package service

import (
	"errors"
	"reflect"
	"testing"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

func TestSettlementRepairSelectsOnlyRetainedInteriorBlocks(t *testing.T) {
	const chain = "evm:43114"
	first := domain.BlockRef{ChainKey: chain, Number: 50, Hash: runtimeHash("a"), ParentHash: runtimeHash("9"), TimestampMS: 1000}
	second := domain.BlockRef{ChainKey: chain, Number: 51, Hash: runtimeHash("b"), ParentHash: first.Hash, TimestampMS: 2000}
	tip := domain.BlockRef{ChainKey: chain, Number: 52, Hash: runtimeHash("c"), ParentHash: second.Hash, TimestampMS: 3000}
	normal := domain.Record{
		Reference: domain.SnapshotRef{Block: tip, CanonicalEpoch: 2, JournalSeq: 8}, Kind: "BLOCK_COMMIT",
		NormalizedFacts: &domain.FactBatch{DecoderVersion: domain.AvalancheSettlementDecoder, Blocks: []domain.FactBlock{{Block: first}, {Block: second}, {Block: tip}}},
	}
	before := domain.Record{Reference: domain.SnapshotRef{Block: first, JournalSeq: 7}, Kind: "ONLINE_BASELINE_COMMIT"}
	after := normal
	after.Reference.JournalSeq = 9
	after.Kind = "REORG_COMMIT"
	records := []domain.Record{before, normal, after}
	progress := settlementDiscoveryRepair{Through: 9}
	next, block, epoch, err := nextSettlementRepairBlock(chain, progress, records)
	if err != nil || block != first || epoch != 2 || next.Cursor != 7 || next.BlockOffset != 1 {
		t.Fatalf("wrong first retained block %+v %+v %d %v", next, block, epoch, err)
	}
	next, block, epoch, err = nextSettlementRepairBlock(chain, next, records[1:])
	if err != nil || block != second || epoch != 2 || next.Cursor != 8 || next.BlockOffset != 0 {
		t.Fatalf("failed to resume without repeating the first block or touching tip %+v %+v %d %v", next, block, epoch, err)
	}
	next, block, _, err = nextSettlementRepairBlock(chain, next, records[2:])
	if err != nil || block.ChainKey != "" || next.Cursor != next.Through {
		t.Fatalf("replacement records should not be rescanned %+v %+v %v", next, block, err)
	}
	pruned := settlementDiscoveryRepair{Through: 10, Cursor: 7, BlockOffset: 1}
	normal.Reference.JournalSeq = 10
	next, block, _, err = nextSettlementRepairBlock(chain, pruned, []domain.Record{normal})
	if err != nil || block != first || next.Cursor != 9 || next.BlockOffset != 1 {
		t.Fatalf("offset from a pruned record leaked into the next retained record %+v %+v %v", next, block, err)
	}
	normal.NormalizedFacts.Blocks[1].Block.ParentHash = runtimeHash("f")
	if _, _, _, err = nextSettlementRepairBlock(chain, pruned, []domain.Record{normal}); !errors.Is(err, ingest.ErrCorrupt) {
		t.Fatalf("broken settlement ancestry accepted: %v", err)
	}
}

func TestSettlementRepairAtomicallyQualifiesAtNewOwnerAnchor(t *testing.T) {
	ctx := t.Context()
	fixture := catalogFixture(t)
	catalog, err := OpenCatalogRuntime(fixture.options)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()
	block := fixture.block(t)
	oldAnchor := ingest.CatalogAnchor{Chain: block.Chain, Height: block.Anchor.Height, Hash: block.Anchor.Hash, Generation: 1}
	ownerAnchor := ingest.CatalogAnchor{Chain: block.Chain, Height: 10, Hash: runtimeHash("c"), Generation: 1}
	fence := CatalogFence{1, 1, 1, 1}
	if err := catalog.Begin(ctx, oldAnchor, fence); err != nil {
		t.Fatal(err)
	}
	// Simulate a creation block known only to a separate retained namespace.
	candidates, err := catalog.Discover(ctx, ingest.CatalogHistory, block)
	if err != nil || len(candidates) != 1 {
		t.Fatalf("setting up history: %+v %v", candidates, err)
	}
	if err := catalog.Admit(ctx, ingest.CatalogHistory, candidates); err != nil {
		t.Fatal(err)
	}
	before := catalog.CatalogSnapshot(ingest.CatalogHistory)
	if !before.Ready {
		t.Fatal("history fixture is not ready")
	}
	fixture.tokenBad.Store(true)
	if err := catalog.admitSettlementRepairBlock(ctx, ownerAnchor, fence, block); err == nil {
		t.Fatal("failed current state was accepted")
	}
	if after := catalog.CatalogSnapshot(ingest.CatalogHistory); !reflect.DeepEqual(after, before) {
		t.Fatalf("repair failure disturbed active history: %+v", after)
	}
	if online := catalog.CatalogSnapshot(ingest.CatalogOnline); online.Ready {
		t.Fatalf("repair published unqualified state: %+v", online)
	}
	fixture.tokenBad.Store(false)
	if err := catalog.admitSettlementRepairBlock(ctx, ownerAnchor, fence, block); err != nil {
		t.Fatal(err)
	}
	for _, ns := range []ingest.CatalogNamespace{ingest.CatalogOnline, ingest.CatalogHistory} {
		got := catalog.CatalogSnapshot(ns)
		if !got.Ready || got.Anchor != ownerAnchor || len(got.Entries) != 1 || got.Entries[0].Admission.At != ownerAnchor || got.Revision <= before.Revision {
			t.Fatalf("snapshot was not qualified at current owner anchor: %+v", got)
		}
	}
}

func TestSettlementRepairProgressDoesNotMoveNormalDiscoveryCursor(t *testing.T) {
	fixture := catalogFixture(t)
	catalog, err := OpenCatalogRuntime(fixture.options)
	if err != nil {
		t.Fatal(err)
	}
	queue := runtimeDiscoveryQueue{Version: 1, Chain: fixture.options.Chain.Key, Cursor: 40, ReorgProcessed: 3}
	progress := settlementDiscoveryRepair{Through: 30, Cursor: 13, BlockOffset: 1}
	catalog.mu.Lock()
	queueErr := saveRuntimeDiscoveryLocked(catalog, queue)
	repairErr := saveSettlementDiscoveryRepairLocked(catalog, progress)
	catalog.mu.Unlock()
	if queueErr != nil || repairErr != nil {
		catalog.Close()
		t.Fatalf("saving independent discovery progress: %v %v", queueErr, repairErr)
	}
	if err := catalog.Close(); err != nil {
		t.Fatal(err)
	}
	catalog, err = OpenCatalogRuntime(fixture.options)
	if err != nil {
		t.Fatal(err)
	}
	defer catalog.Close()
	catalog.mu.Lock()
	restored, repairErr := loadSettlementDiscoveryRepairLocked(catalog)
	actualQueue, queueErr := loadRuntimeDiscoveryLocked(catalog)
	catalog.mu.Unlock()
	if repairErr != nil || restored == nil || *restored != progress || queueErr != nil || actualQueue.Cursor != queue.Cursor || actualQueue.ReorgProcessed != queue.ReorgProcessed {
		t.Fatalf("repair modified prior discovery progress: %+v %+v %v %v", restored, actualQueue, repairErr, queueErr)
	}
}
