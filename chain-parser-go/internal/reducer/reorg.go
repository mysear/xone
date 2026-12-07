package reducer

import (
	"encoding/json"
	"errors"
	"fmt"
	"slices"

	"github.com/cockroachdb/pebble"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

func (s *Store) ReorgPending() bool { s.mu.RLock(); defer s.mu.RUnlock(); return s.reorg != nil }

// UndoParent only returns the exact parent block's state. Callers walk this
// backwards before staging replacement blocks; it never changes the read view.
func (s *Store) UndoParent(child domain.Snapshot) (domain.Snapshot, error) {
	parent, _, err := s.undo(child, false)
	return parent, err
}

// UndoSettlement returns the preceding pool state and the execution blocks to
// revoke, ordered from newest to oldest.
func (s *Store) UndoSettlement(child domain.Snapshot) (domain.Snapshot, []domain.BlockRef, error) {
	return s.undo(child, true)
}

func (s *Store) undo(child domain.Snapshot, settlement bool) (domain.Snapshot, []domain.BlockRef, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.failed {
		return domain.Snapshot{}, nil, ErrOwnerReopenRequired
	}
	return s.readUndo(child.Reference, settlement)
}

func (s *Store) readUndo(child domain.SnapshotRef, settlement bool) (domain.Snapshot, []domain.BlockRef, error) {
	blocks := []domain.BlockRef{child.Block}
	if settlement {
		var err error
		blocks, err = s.settlementBlocks(child)
		if err != nil {
			return domain.Snapshot{}, nil, err
		}
	}
	first := blocks[0]
	b, c, e := s.db.Get([]byte("undo/" + first.ParentHash))
	if e != nil {
		return domain.Snapshot{}, nil, errors.New("REORG_UNDO_UNAVAILABLE")
	}
	defer c.Close()
	var parent domain.Snapshot
	if e = json.Unmarshal(b, &parent); e != nil {
		return parent, nil, e
	}
	if e = parent.Validate(s.owner, s.assignment); e != nil {
		return parent, nil, e
	}
	p := parent.Reference
	if !first.Extends(p.Block) || p.ScopeHash != child.ScopeHash || p.AdapterSetHash != child.AdapterSetHash {
		return domain.Snapshot{}, nil, errors.New("REORG_UNDO_IDENTITY")
	}
	slices.Reverse(blocks)
	return clone(parent), blocks, nil
}

const settlementUndoPrefix = "settlement-undo/"

func reorgDiscoveryKey(seq uint64) []byte {
	return []byte(fmt.Sprintf("reorg-discovery/%020d", seq))
}

// ReorgDiscoveryBlocks returns the locally committed replacement identities
// for a journal record without a normalized fact batch. An empty replacement
// is a committed rollback to the ancestor.
func (s *Store) ReorgDiscoveryBlocks(ref domain.SnapshotRef) ([]domain.BlockRef, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.failed {
		return nil, ErrOwnerReopenRequired
	}
	raw, closer, err := s.db.Get(reorgDiscoveryKey(ref.JournalSeq))
	if err != nil {
		return nil, err
	}
	defer closer.Close()
	var branch []domain.BlockRef
	if err = json.Unmarshal(raw, &branch); err != nil {
		return nil, err
	}
	if len(branch) == 0 || uint64(len(branch)-1) > s.window || branch[len(branch)-1] != ref.Block {
		return nil, errors.New("REORG_DISCOVERY_BRANCH")
	}
	for i := 1; i < len(branch); i++ {
		if !branch[i].Extends(branch[i-1]) {
			return nil, errors.New("REORG_DISCOVERY_BRANCH")
		}
	}
	return branch[1:], nil
}

func (s *Store) settlementBlocks(child domain.SnapshotRef) ([]domain.BlockRef, error) {
	encoded, closer, err := s.db.Get([]byte(settlementUndoPrefix + child.Block.Hash))
	var blocks []domain.BlockRef
	if err == nil {
		err = json.Unmarshal(encoded, &blocks)
		closer.Close()
		if err != nil {
			return nil, err
		}
	} else if errors.Is(err, pebble.ErrNotFound) {
		// Earlier owners retained the full execution window in the journal.
		for skip := uint64(0); skip <= 2 && skip < child.JournalSeq; skip++ {
			data, closeRecord, readErr := s.db.Get([]byte(fmt.Sprintf("journal/%020d", child.JournalSeq-skip)))
			if errors.Is(readErr, pebble.ErrNotFound) {
				continue
			}
			if readErr != nil {
				return nil, readErr
			}
			var record domain.Record
			readErr = json.Unmarshal(data, &record)
			closeRecord.Close()
			if readErr != nil {
				return nil, readErr
			}
			if record.Reference.Block != child.Block || record.Reference.OnlineGeneration != child.OnlineGeneration || record.Reference.ScopeHash != child.ScopeHash {
				break
			}
			if record.Kind == "BLOCK_COMMIT" && record.NormalizedFacts != nil && domain.IsAvalancheSettlementDecoder(record.NormalizedFacts.DecoderVersion) {
				for _, fact := range record.NormalizedFacts.Blocks {
					blocks = append(blocks, fact.Block)
				}
				break
			}
			if record.Kind != "REORG_BEGIN" && record.Kind != "ONLINE_SCOPE_REVOKED" {
				break
			}
		}
		if len(blocks) == 0 {
			return []domain.BlockRef{child.Block}, nil
		}
	} else {
		return nil, err
	}
	if len(blocks) == 0 || len(blocks) > 128 || blocks[len(blocks)-1] != child.Block {
		return nil, errors.New("REORG_UNDO_SETTLEMENT_IDENTITY")
	}
	for i, block := range blocks {
		if block.ChainKey != child.Block.ChainKey || i > 0 && (block.Number <= blocks[i-1].Number || block.Number-blocks[i-1].Number != 1 || block.ParentHash != blocks[i-1].Hash) {
			return nil, errors.New("REORG_UNDO_SETTLEMENT_IDENTITY")
		}
	}
	return blocks, nil
}

// StageReorg persists a bounded, complete replacement branch without publishing
// any intermediate state. The final KV commit retains these states as undo.
func (s *Store) StageReorg(branch []domain.Snapshot, maxBytes int) error {
	return s.stageReorg(branch, nil, maxBytes)
}

func (s *Store) StageSettlementReorg(branch []domain.Snapshot, facts *domain.FactBatch, maxBytes int) error {
	if facts == nil || !domain.IsAvalancheSettlementDecoder(facts.DecoderVersion) {
		return errors.New("REORG_STAGE_SETTLEMENT_FACTS")
	}
	return s.stageReorg(branch, facts, maxBytes)
}

func (s *Store) stageReorg(branch []domain.Snapshot, facts *domain.FactBatch, maxBytes int) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || s.failed {
		return ErrOwnerReopenRequired
	}
	if s.reorg == nil || s.reorgKind != "REORG_BEGIN" {
		return errors.New("REORG_BEGIN_REQUIRED")
	}
	if len(branch) == 0 || uint64(len(branch)-1) > s.window || maxBytes <= 0 {
		return errors.New("REORG_STAGE_LIMIT")
	}
	begin := s.reorg.Reference
	if facts != nil {
		if err := facts.Validate("REORG_COMMIT", branch[len(branch)-1].Reference.Block); err != nil {
			return err
		}
		if _, err := settlementBranchSpans(branch, facts, s.window); err != nil {
			return err
		}
		if _, err := s.reorgOldTips(begin, branch[0].Reference.Block, facts.RevertedBlocks, true); err != nil {
			return err
		}
	}
	for i, snapshot := range branch {
		if e := snapshot.Validate(s.owner, s.assignment); e != nil {
			return e
		}
		r := snapshot.Reference
		expected := begin
		expected.JournalSeq++
		expected.Block = r.Block
		if r != expected {
			return errors.New("REORG_STAGE_VERSION")
		}
		if i == 0 {
			if r.Block.Number > begin.Block.Number || begin.Block.Number-r.Block.Number > s.window {
				return errors.New("REORG_STAGE_WINDOW")
			}
		} else if facts == nil {
			p := branch[i-1].Reference.Block
			if !r.Block.Extends(p) {
				return errors.New("REORG_STAGE_CONTINUITY")
			}
		}
	}
	if facts == nil {
		if _, err := s.reorgOldTips(begin, branch[0].Reference.Block, nil, false); err != nil {
			return err
		}
	}
	b, e := json.Marshal(branch)
	if e != nil {
		return e
	}
	if len(b) > maxBytes {
		return errors.New("REORG_STAGE_LIMIT")
	}
	if old, c, e := s.db.Get([]byte("online/reorg-stage")); e == nil {
		same := string(old) == string(b)
		c.Close()
		if !same {
			return errors.New("REORG_STAGE_CONFLICT")
		}
		return nil
	} else if !errors.Is(e, pebble.ErrNotFound) {
		return e
	}
	return s.setOwnerValue([]byte("online/reorg-stage"), b)
}

func settlementBranchSpans(branch []domain.Snapshot, facts *domain.FactBatch, window uint64) ([][]domain.BlockRef, error) {
	base := branch[0].Reference.Block
	tip := branch[len(branch)-1].Reference.Block
	if tip.Number < base.Number || tip.Number-base.Number > window || tip.Number-base.Number != uint64(len(facts.Blocks)) ||
		len(facts.Blocks) != 0 && facts.Blocks[0].Block.ParentHash != base.Hash {
		return nil, errors.New("REORG_STAGE_SETTLEMENT_CONTINUITY")
	}
	spans := make([][]domain.BlockRef, 0, len(branch)-1)
	start := 0
	for _, state := range branch[1:] {
		block := state.Reference.Block
		if block.Number <= base.Number || block.Number > tip.Number {
			return nil, errors.New("REORG_STAGE_SETTLEMENT_CONTINUITY")
		}
		end := int(block.Number - base.Number)
		if end <= start || end-start > 128 || facts.Blocks[end-1].Block != block {
			return nil, errors.New("REORG_STAGE_SETTLEMENT_CONTINUITY")
		}
		span := make([]domain.BlockRef, 0, end-start)
		for _, fact := range facts.Blocks[start:end] {
			span = append(span, fact.Block)
		}
		spans = append(spans, span)
		start = end
	}
	return spans, nil
}

func saveSettlementUndo(batch *pebble.Batch, blocks []domain.BlockRef) error {
	if len(blocks) == 0 {
		return errors.New("REORG_UNDO_SETTLEMENT_IDENTITY")
	}
	key := []byte(settlementUndoPrefix + blocks[len(blocks)-1].Hash)
	if len(blocks) == 1 {
		return batch.Delete(key, nil)
	}
	encoded, err := json.Marshal(blocks)
	if err != nil {
		return err
	}
	return batch.Set(key, encoded, nil)
}

func (s *Store) reorgOldTips(child domain.SnapshotRef, anchor domain.BlockRef, expected []domain.BlockRef, settlement bool) ([]string, error) {
	identityError := "REORG_UNDO_IDENTITY"
	if settlement {
		identityError = "REORG_UNDO_SETTLEMENT_IDENTITY"
	}
	var tips []string
	verify := expected != nil
	for child.Block.Number > anchor.Number {
		parent, blocks, err := s.readUndo(child, settlement)
		if err != nil {
			return nil, err
		}
		if verify {
			if len(blocks) > len(expected) || !slices.Equal(blocks, expected[:len(blocks)]) {
				return nil, errors.New(identityError)
			}
			expected = expected[len(blocks):]
		}
		tips = append(tips, child.Block.Hash)
		child = parent.Reference
	}
	if child.Block != anchor || len(expected) != 0 {
		return nil, errors.New(identityError)
	}
	return tips, nil
}

// ApplyLocal is restricted to the explicit HTTP development transport. Kafka
// sessions always call ApplyPrepared with the actual committed Kafka cursor.
func (s *Store) ApplyLocal(u journal.Unit) error {
	return s.ApplyLocalGuard(u, nil)
}
func (s *Store) ApplyLocalGuard(u journal.Unit, gate func() error) error {
	if e := s.PrepareGuard(u, gate); e != nil {
		return e
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	var undo *domain.Snapshot
	if u.Kind == "BLOCK_COMMIT" && s.current != nil {
		previous := clone(*s.current)
		undo = &previous
	}
	return s.persistScope(u, undo, nil, nil, gate)
}

func (s *Store) ReorgRevoked() bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.reorgKind == "ONLINE_SCOPE_REVOKED"
}
