package service

import (
	"bytes"
	"context"
	"encoding/json"
	"slices"
	"sort"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

type rawSettlementLedgerRef struct {
	sequence uint64
	key      string
}

// The caller owns the maintenance lock. ledgerMu keeps the position stable
// across the durable write and subsequent index update.
func (state *rawChainMaintenance) settlementLedgerPosition(seq uint64) (int, error) {
	if seq == 0 {
		return 0, ingest.ErrCorrupt
	}
	at := sort.Search(len(state.settlements), func(i int) bool { return state.settlements[i].sequence >= seq })
	if at < len(state.settlements) && state.settlements[at].sequence == seq {
		return 0, ingest.ErrCorrupt
	}
	return at, nil
}

func (state *rawChainMaintenance) insertSettlementLedger(at int, record reducer.OwnerRecord) {
	state.settlements = slices.Insert(state.settlements, at, rawSettlementLedgerRef{record.Reference.JournalSeq, record.Key})
}

func (m *RawMaintenance) settlementLedgerCount(chain string, through uint64) (int, bool) {
	if m == nil {
		return 0, false
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	state := m.chains[chain]
	if state == nil {
		return 0, false
	}
	return sort.Search(len(state.settlements), func(i int) bool { return state.settlements[i].sequence > through }), true
}

func (m *RawMaintenance) nextSettlementLedger(chain string, after, through uint64) (rawOwnerLedgerEntry, bool, error) {
	if m == nil {
		return rawOwnerLedgerEntry{}, false, nil
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	state := m.chains[chain]
	if state == nil {
		return rawOwnerLedgerEntry{}, false, nil
	}
	at := sort.Search(len(state.settlements), func(i int) bool { return state.settlements[i].sequence > after })
	if at == len(state.settlements) || state.settlements[at].sequence > through {
		return rawOwnerLedgerEntry{}, false, nil
	}
	ref := state.settlements[at]
	entry, present := state.ledgers[ref.key]
	if !present || entry.Ledger.Record.Reference.JournalSeq != ref.sequence ||
		at+1 < len(state.settlements) && state.settlements[at+1].sequence == ref.sequence {
		return rawOwnerLedgerEntry{}, false, ingest.ErrCorrupt
	}
	return entry, true, nil
}

// An uncommitted settlement capture can have the same terminal block hash.
// Bind the archive locator and the decoded unit to the durable owner record.
func (m *RawMaintenance) readSettlementLedger(ctx context.Context, chain string, entry rawOwnerLedgerEntry) (journal.Unit, error) {
	var empty journal.Unit
	data, err := m.readEvidence(ctx, chain, entry.Raw)
	if err != nil {
		return empty, err
	}
	var archived rawOwnerLedger
	want := entry.Ledger.Record
	if json.Unmarshal(data, &archived) != nil || archived.Kind != rawOwnerLedgerVersion ||
		archived.Record.Key != want.Key || archived.Record.Kind != want.Kind || archived.Record.CommitID != want.CommitID ||
		archived.Record.Reference != want.Reference || !bytes.Equal(archived.Record.Payload, want.Payload) {
		return empty, ingest.ErrCorrupt
	}
	proof, err := decodeOwnerProof(archived.Record, chain)
	if err != nil || proof.Kind != rawSettlementOwnerKind {
		return empty, ingest.ErrCorrupt
	}
	raw, err := m.readEvidence(ctx, chain, proof.Raw)
	if err != nil {
		return empty, err
	}
	return archivedSettlementUnit(want, raw)
}

func archivedSettlementUnit(owner reducer.OwnerRecord, raw []byte) (journal.Unit, error) {
	var unit journal.Unit
	if json.Unmarshal(raw, &unit) != nil || unit.Kind != "BLOCK_COMMIT" || unit.Kind != owner.Kind ||
		unit.Snapshot.Reference != owner.Reference || unit.NormalizedFacts == nil ||
		!domain.IsAvalancheSettlementDecoder(unit.NormalizedFacts.DecoderVersion) {
		return journal.Unit{}, ingest.ErrCorrupt
	}
	commit, err := unit.CanonicalHash()
	if err != nil || commit != owner.CommitID {
		return journal.Unit{}, ingest.ErrCorrupt
	}
	return unit, nil
}

// The retained-journal pass may precede this deployment. Keep a separate
// archive cursor so a previously pruned settlement can still be discovered.
func (s *Service) nextArchivedSettlementRepair(ctx context.Context, chain string, repair settlementDiscoveryRepair) (settlementDiscoveryRepair, domain.BlockRef, uint64, error) {
	count, configured := s.rawMaintenance.settlementLedgerCount(chain, repair.Through)
	if !configured {
		return repair, domain.BlockRef{}, 0, nil
	}
	// Ledger registration is append-only, including reclaimed raw records.
	// Restart the bounded archive pass if an older receipt was registered late.
	if repair.ArchiveLedgerCount != count {
		repair.ArchiveLedgerCount = count
		repair.ArchiveCursor, repair.ArchiveBlockOffset = 0, 0
	}
	entry, ok, err := s.rawMaintenance.nextSettlementLedger(chain, repair.ArchiveCursor, repair.Through)
	if err != nil {
		return repair, domain.BlockRef{}, 0, err
	}
	if repair.ArchiveBlockOffset != 0 && (!ok || entry.Ledger.Record.Reference.JournalSeq != repair.ArchiveCursor+1) {
		return repair, domain.BlockRef{}, 0, ErrRuntimeDiscoveryGap
	}
	if !ok {
		return repair, domain.BlockRef{}, 0, nil
	}
	ref := entry.Ledger.Record.Reference
	rows, err := s.stores[chain].Records(ref.JournalSeq-1, 1)
	if err != nil {
		return repair, domain.BlockRef{}, 0, err
	}
	unit, err := s.rawMaintenance.readSettlementLedger(ctx, chain, entry)
	if err != nil {
		return repair, domain.BlockRef{}, 0, err
	}
	if len(rows) == 1 && rows[0].Reference.JournalSeq == ref.JournalSeq {
		retained := rows[0]
		if retained.Reference != ref || retained.Kind != unit.Kind {
			return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
		}
		liveUnit := unit
		liveUnit.Snapshot.Pools = retained.Pools
		liveUnit.NormalizedFacts = retained.NormalizedFacts
		commit, err := liveUnit.CanonicalHash()
		if err != nil || commit != entry.Ledger.Record.CommitID {
			return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
		}
		// The retained pass has already reached Through. Resume a partially
		// repaired unit if its journal record reappeared during recovery.
		if repair.ArchiveBlockOffset == 0 {
			repair.ArchiveCursor = ref.JournalSeq
			return repair, domain.BlockRef{}, 0, nil
		}
	}
	record := domain.Record{Reference: ref, Kind: unit.Kind, NormalizedFacts: unit.NormalizedFacts}
	archived := settlementDiscoveryRepair{Through: ref.JournalSeq, Cursor: repair.ArchiveCursor, BlockOffset: repair.ArchiveBlockOffset}
	next, block, epoch, err := nextSettlementRepairBlock(chain, archived, []domain.Record{record})
	if err != nil {
		return repair, domain.BlockRef{}, 0, err
	}
	repair.ArchiveCursor, repair.ArchiveBlockOffset = next.Cursor, next.BlockOffset
	return repair, block, epoch, nil
}
