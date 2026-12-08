package service

import (
	"context"
	"encoding/json"
	"errors"
	"path/filepath"
	"testing"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

func TestArchivedSettlementRepairResumesAfterJournalPruning(t *testing.T) {
	ctx := t.Context()
	chain := config.Chain{Key: "evm:43114", Owner: "chain-parser-go", Assignment: 1, ReorgWindow: 128}
	openStore := func() *reducer.Store {
		t.Helper()
		store, err := reducer.Open(t.TempDir(), chain.Owner, chain.Assignment, chain.ReorgWindow)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = store.Close() })
		return store
	}
	const maxRaw = 4 << 20
	archive, err := ingest.OpenArchive(t.TempDir(), ingest.ArchiveLimits{MaxBytes: 64 << 20, MaxRecords: 128, MaxRecordBytes: maxRaw})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = archive.Close() })
	sink, err := ingest.OpenBoundedLocalArchiveSink(t.TempDir(), ingest.LocalArchiveLimits{MaxBytes: 64 << 20, MaxRecords: 128})
	if err != nil {
		t.Fatal(err)
	}
	recorder := newRawRecorder(chain.Key, archive)
	s := &Service{stores: map[string]*reducer.Store{chain.Key: openStore()}}
	m := &RawMaintenance{
		s: s, cfg: config.RawMaintenanceConfig{TimeoutMS: 10_000, MaxRawBytes: maxRaw, MaxPinsPerCapture: 8},
		chains: map[string]*rawChainMaintenance{
			chain.Key: {recorder: recorder, sink: sink, ledgers: map[string]rawOwnerLedgerEntry{}},
		},
		captureCancels: make(map[*rawCapture]context.CancelFunc),
	}
	s.rawMaintenance = m
	recorder.maintenance = m
	t.Cleanup(func() { _ = m.Close() })

	fixture, err := testSnapshotSource(t)(ctx, chain)
	if err != nil {
		t.Fatal(err)
	}
	anchor := fixture.Reference.Block
	anchor.ChainKey, anchor.Hash, anchor.ParentHash = chain.Key, runtimeHash("a"), runtimeHash("9")
	for i := range fixture.Pools {
		fixture.Pools[i].ChainKey = chain.Key
	}
	baseline, err := domain.NewCurrentStateBaseline(anchor, fixture.Pools, chain.Owner, chain.Assignment, 0)
	if err != nil {
		t.Fatal(err)
	}
	baseline.Reference.OnlineGeneration, baseline.Reference.WriterEpoch, baseline.Reference.JournalSeq = 1, 1, 1
	if err := s.stores[chain.Key].InstallBaseline(baseline); err != nil {
		t.Fatal(err)
	}

	commitSettlement := func(previous domain.Snapshot, tags string) (journal.Unit, rawOwnerLedgerEntry) {
		t.Helper()
		next := previous
		facts := &domain.FactBatch{SchemaVersion: 1, DecoderVersion: domain.AvalancheSettlementDecoder}
		for _, tag := range tags {
			block := next.Reference.Block
			block.Number++
			block.TimestampMS += 1_000
			block.ParentHash, block.Hash = block.Hash, runtimeHash(string(tag))
			facts.Blocks = append(facts.Blocks, domain.FactBlock{Block: block, Swaps: []domain.SwapFact{}})
			next.Reference.Block = block
		}
		next.Reference.JournalSeq++
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: facts}
		commit, err := unit.CanonicalHash()
		if err != nil {
			t.Fatal(err)
		}
		capture, finish, err := m.BeginOwnerCapture(ctx, chain.Key, "settlement")
		if err != nil {
			t.Fatal(err)
		}
		defer finish()
		params := json.RawMessage(`["` + next.Reference.Block.Hash + `"]`)
		if err := recorder.capture(capture, "local-settlement-fixture", "eth_getBlockReceipts", params, []byte(`{"jsonrpc":"2.0","id":1,"result":[]}`)); err != nil {
			t.Fatal(err)
		}
		records, err := m.OwnerUnitRecords(capture, unit)
		if err != nil {
			t.Fatal(err)
		}
		if err := s.stores[chain.Key].ApplyLocalOwnerRecords(unit, records, nil); err != nil {
			t.Fatal(err)
		}
		if err := m.AcknowledgeOwnerRecords(unit, records); err != nil {
			t.Fatal(err)
		}
		entry, ok, err := m.nextSettlementLedger(chain.Key, next.Reference.JournalSeq-1, next.Reference.JournalSeq)
		if err != nil || !ok || !entry.Retired || entry.Ledger.Record.CommitID != commit {
			t.Fatalf("missing durable settlement owner ledger: %+v %v", entry, err)
		}
		return unit, entry
	}
	archived, ledger := commitSettlement(baseline, "bcd")
	proof, err := decodeOwnerProof(ledger.Ledger.Record, chain.Key)
	if err != nil {
		t.Fatal(err)
	}
	meta := ingest.ArchiveMetadata{Namespace: ingest.NamespaceOnline, DecoderVersion: rawSettlementDecoderVersion, CanonicalProof: ledger.Ledger.Record.CommitID}
	if _, err := archive.ArchiveRaw(ctx, proof.Raw, meta, sink); err != nil {
		t.Fatal(err)
	}
	if err := archive.ReclaimRaw(ctx, proof.Raw, sink); err != nil {
		t.Fatal(err)
	}
	if _, err := archive.Read(proof.Raw); !errors.Is(err, ingest.ErrRawReclaimed) {
		t.Fatalf("archive lookup would read the original local payload: %v", err)
	}

	// Start from a newer checkpoint with no live journal entry for the archived unit.
	cold := openStore()
	s.stores[chain.Key] = cold
	checkpoint := archived.Snapshot
	checkpoint.Reference.JournalSeq += 256
	if err := cold.InstallBaseline(checkpoint); err != nil {
		t.Fatal(err)
	}
	live, _ := commitSettlement(checkpoint, "ef")
	oldSeq := archived.Snapshot.Reference.JournalSeq
	rows, err := cold.Records(oldSeq-1, 1)
	if err != nil || len(rows) != 1 || rows[0].Reference != checkpoint.Reference {
		t.Fatalf("setup did not remove the old journal record: %+v %v", rows, err)
	}
	through := live.Snapshot.Reference.JournalSeq
	progress := settlementDiscoveryRepair{Through: through, Cursor: through}
	next, block, epoch, err := s.nextArchivedSettlementRepair(ctx, chain.Key, progress)
	if err != nil || block != archived.NormalizedFacts.Blocks[0].Block || epoch != archived.Snapshot.Reference.CanonicalEpoch ||
		next.ArchiveCursor != oldSeq-1 || next.ArchiveBlockOffset != 1 || next.Cursor != through {
		t.Fatalf("wrong first archived interior block: %+v %+v %d %v", next, block, epoch, err)
	}

	progressPath := filepath.Join(t.TempDir(), "catalog")
	db, err := pebble.Open(progressPath, &pebble.Options{})
	if err != nil {
		t.Fatal(err)
	}
	if err := saveSettlementDiscoveryRepairLocked(&CatalogRuntime{db: db}, next); err != nil {
		_ = db.Close()
		t.Fatal(err)
	}
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	db, err = pebble.Open(progressPath, &pebble.Options{})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	resumed, err := loadSettlementDiscoveryRepairLocked(&CatalogRuntime{db: db})
	if err != nil || resumed == nil || *resumed != next {
		t.Fatalf("archive offset did not survive reopen: %+v %v", resumed, err)
	}
	next, block, epoch, err = s.nextArchivedSettlementRepair(ctx, chain.Key, *resumed)
	if err != nil || block != archived.NormalizedFacts.Blocks[1].Block || epoch != archived.Snapshot.Reference.CanonicalEpoch ||
		next.ArchiveCursor != oldSeq || next.ArchiveBlockOffset != 0 || next.Cursor != through {
		t.Fatalf("wrong archived resume or terminal exclusion: %+v %+v %d %v", next, block, epoch, err)
	}
	next, block, epoch, err = s.nextArchivedSettlementRepair(ctx, chain.Key, next)
	if err != nil || block != (domain.BlockRef{}) || epoch != 0 || next.ArchiveCursor != through || next.Cursor != through {
		t.Fatalf("archive pass repeated a retained settlement: %+v %+v %d %v", next, block, epoch, err)
	}
	// An earlier owner receipt can be registered after saving the archive cursor.
	next.ArchiveLedgerCount--
	rewound, block, _, err := s.nextArchivedSettlementRepair(ctx, chain.Key, next)
	if err != nil || block != archived.NormalizedFacts.Blocks[0].Block || rewound.ArchiveCursor != oldSeq-1 {
		t.Fatalf("new owner receipt below the cursor did not restart archive repair: %+v %+v %v", rewound, block, err)
	}
}
