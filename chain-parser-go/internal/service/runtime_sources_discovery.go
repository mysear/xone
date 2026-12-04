package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

func (s *Service) repairRuntimeDiscoveryProof(ctx context.Context, ch config.Chain, committed domain.BlockRef, old runtimeObservedBlock) (factoryHTTPProof, ingest.RawRef, error) {
	c := s.catalogRuntime[ch.Key]
	chain := ch
	chain.Pools = nil
	adapter := s.adapters[ch.Key].CopyWithChain(chain)
	var proof factoryHTTPProof
	adapter.OnComplete = func(_ context.Context, header evm.RawBlock, receipts []evm.Receipt) error {
		proof = (factoryHTTPProof{Header: header, Receipts: receipts}).withNativeCoverage()
		return nil
	}
	block, _, _, err := adapter.ReadComplete(ctx, fmt.Sprintf("0x%x", committed.Number))
	if err != nil {
		return proof, ingest.RawRef{}, err
	}
	if block != committed || proof.NativeEvidence == nil || proof.NativeSemanticsID == "" {
		return proof, ingest.RawRef{}, ingest.ErrFactoryStale
	}
	raw, err := json.Marshal(proof)
	if err != nil {
		return proof, ingest.RawRef{}, err
	}
	if int64(len(raw)) > c.options.Config.MaxBytes {
		return proof, ingest.RawRef{}, ingest.ErrBudget
	}
	replacement := old
	replacement.Raw, err = ingest.FactoryProofReference(old.Raw.Owner, raw)
	if err != nil {
		return proof, ingest.RawRef{}, err
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	q, err := loadRuntimeDiscoveryLocked(c)
	if err != nil {
		return proof, ingest.RawRef{}, err
	}
	intent := runtimeDiscoveryIntent{Version: 1, Observation: replacement, Proof: raw, Replaces: &old}
	if err = prepareRuntimeDiscoveryIntentLocked(c, q, intent); err != nil {
		return proof, ingest.RawRef{}, err
	}
	err = finishRuntimeDiscoveryIntentLocked(ctx, c, q, intent)
	return proof, replacement.Raw, err
}

// Epochs fence writers; block ancestry determines whether committed events are
// canonical. Missing/pruned undo is unknown and leaves the discovery cursor put.
type runtimeCanonicalView struct {
	service        *Service
	chain          string
	lowest         domain.Snapshot
	blocks         map[uint64]domain.BlockRef
	remaining      uint64
	journalBefore  uint64
	journalBudget  uint64
	minHeight      uint64
	journalParents map[string]domain.BlockRef
}

func (s *Service) runtimeCanonicalView(ch config.Chain) (*runtimeCanonicalView, error) {
	current, ok := s.stores[ch.Key].Current()
	if !ok {
		return nil, ErrRuntimeDiscoveryGap
	}
	limit := ch.ReorgWindow
	if limit == 0 {
		limit = 128
	}
	if limit > 1024 {
		limit = 1024
	}
	head := current.Reference
	return &runtimeCanonicalView{
		service: s, chain: ch.Key, lowest: current,
		blocks:    map[uint64]domain.BlockRef{head.Block.Number: head.Block},
		remaining: limit, journalBefore: head.JournalSeq, journalBudget: max(1000, 4*limit),
		minHeight:      head.Block.Number - min(head.Block.Number, limit),
		journalParents: make(map[string]domain.BlockRef),
	}, nil
}

func (v *runtimeCanonicalView) journalParent(ctx context.Context, child domain.BlockRef) (domain.BlockRef, bool, error) {
	remember := func(b domain.BlockRef) error {
		if b.ChainKey != v.chain || b.Number >= v.lowest.Reference.Block.Number || b.Number < v.minHeight {
			return nil
		}
		if old, ok := v.journalParents[b.Hash]; ok && old != b {
			return ingest.ErrCorrupt
		}
		v.journalParents[b.Hash] = b
		return nil
	}
	for {
		if parent, ok := v.journalParents[child.ParentHash]; ok {
			return parent, parent.Number == child.Number-1, nil
		}
		if v.journalBefore == 0 || v.journalBudget == 0 {
			return domain.BlockRef{}, false, nil
		}
		if err := ctx.Err(); err != nil {
			return domain.BlockRef{}, false, err
		}
		count := min(v.journalBefore, v.journalBudget, 128)
		after := v.journalBefore - count
		records, err := v.service.stores[v.chain].Records(after, int(count))
		if err != nil {
			return domain.BlockRef{}, false, err
		}
		for _, record := range records {
			if record.Reference.JournalSeq > v.journalBefore {
				break
			}
			if err = remember(record.Reference.Block); err != nil {
				return domain.BlockRef{}, false, err
			}
			if record.NormalizedFacts != nil && domain.IsAvalancheSettlementDecoder(record.NormalizedFacts.DecoderVersion) {
				for _, fact := range record.NormalizedFacts.Blocks {
					if err = remember(fact.Block); err != nil {
						return domain.BlockRef{}, false, err
					}
				}
			}
		}
		v.journalBefore = after
		v.journalBudget -= count
	}
}
func (v *runtimeCanonicalView) contains(ctx context.Context, height uint64, hash string) (bool, error) {
	if height > v.lowest.Reference.Block.Number {
		b, ok := v.blocks[height]
		return ok && strings.EqualFold(b.Hash, hash), nil
	}
	for v.lowest.Reference.Block.Number > height {
		// The child's durable parent hash is sufficient for the immediate
		// ancestor even when a new baseline intentionally pruned old undo.
		if v.lowest.Reference.Block.Number-height == 1 {
			return strings.EqualFold(v.lowest.Reference.Block.ParentHash, hash), nil
		}
		if err := ctx.Err(); err != nil {
			return false, err
		}
		if v.remaining == 0 {
			return false, ErrRuntimeDiscoveryGap
		}
		parent, err := v.service.stores[v.chain].UndoParent(v.lowest)
		if err != nil {
			b, ok, journalErr := v.journalParent(ctx, v.lowest.Reference.Block)
			if journalErr != nil {
				return false, errors.Join(ErrRuntimeDiscoveryGap, journalErr)
			}
			if !ok {
				return false, errors.Join(ErrRuntimeDiscoveryGap, fmt.Errorf("canonical ancestor %d from %d: %w", height, v.lowest.Reference.Block.Number, err))
			}
			parent = v.lowest
			parent.Reference.Block = b
		}
		v.remaining--
		v.lowest = parent
		v.blocks[parent.Reference.Block.Number] = parent.Reference.Block
	}
	return strings.EqualFold(v.lowest.Reference.Block.Hash, hash), nil
}

// Retire observations from superseded read fences only after comparing them to
// the durable canonical chain. Release authority is saved before touching pins.
// No reducer method is called while holding the catalog mutex.
func (s *Service) reconcileRuntimeDiscovery(ctx context.Context, ch config.Chain, owner domain.SnapshotRef) error {
	c := s.catalogRuntime[ch.Key]
	c.mu.Lock()
	q, err := loadRuntimeDiscoveryLocked(c)
	c.mu.Unlock()
	if err != nil {
		return err
	}
	obsolete := map[runtimeObservedBlock]bool{}
	var view *runtimeCanonicalView
	for _, entry := range q.Observed {
		if err = ctx.Err(); err != nil {
			return err
		}
		if entry.Source == runtimeFence(owner) {
			continue
		}
		if view == nil {
			view, err = s.runtimeCanonicalView(ch)
			if err != nil {
				return err
			}
		}
		canonical, e := view.contains(ctx, entry.Height, entry.Hash)
		if e != nil {
			return e
		}
		if !canonical {
			obsolete[entry] = true
		}
	}
	if len(obsolete) == 0 {
		return nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	q, err = loadRuntimeDiscoveryLocked(c)
	if err != nil {
		return err
	}
	kept := make([]runtimeObservedBlock, 0, len(q.Observed))
	for _, entry := range q.Observed {
		if !obsolete[entry] {
			kept = append(kept, entry)
			continue
		}
		q.Orphaned++
		if entry.Raw.ID != "" {
			q.Releases = append(q.Releases, runtimeRawRelease{entry.Raw, entry.Pin})
		}
	}
	q.Observed = kept
	return saveRuntimeDiscoveryLocked(c, q)
}
