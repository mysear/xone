package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

// runtimeDiscoveryBlock selects one durable block at a time from a journal
// record. A settlement or replacement branch can span multiple worker deadlines.
func (s *Service) runtimeDiscoveryBlock(ctx context.Context, ch config.Chain, record domain.Record, processed int) (domain.BlockRef, bool, error) {
	if record.Kind == "BLOCK_COMMIT" && record.NormalizedFacts != nil &&
		domain.IsAvalancheSettlementDecoder(record.NormalizedFacts.DecoderVersion) {
		blocks := record.NormalizedFacts.Blocks
		tip := record.Reference.Block
		if ch.Key != "evm:43114" || tip.ChainKey != ch.Key || processed < 0 || processed >= len(blocks) || blocks[len(blocks)-1].Block != tip {
			return domain.BlockRef{}, false, ingest.ErrCorrupt
		}
		return blocks[processed].Block, processed+1 == len(blocks), nil
	}
	if record.Kind != "REORG_COMMIT" {
		if processed != 0 {
			return domain.BlockRef{}, false, ingest.ErrCorrupt
		}
		if record.Kind == "BLOCK_COMMIT" {
			return record.Reference.Block, true, nil
		}
		return domain.BlockRef{}, true, nil
	}
	if facts := record.NormalizedFacts; facts != nil {
		if len(facts.Blocks) == 0 && processed == 0 {
			return domain.BlockRef{}, true, nil
		}
		if processed < 0 || processed >= len(facts.Blocks) {
			return domain.BlockRef{}, false, ingest.ErrCorrupt
		}
		return facts.Blocks[processed].Block, processed+1 == len(facts.Blocks), nil
	}
	blocks, err := s.stores[ch.Key].ReorgDiscoveryBlocks(record.Reference)
	if errors.Is(err, pebble.ErrNotFound) {
		blocks, err = s.legacyRuntimeReorgBlocks(ctx, ch, record.Reference)
	}
	if err != nil {
		return domain.BlockRef{}, false, errors.Join(ErrRuntimeDiscoveryGap, err)
	}
	if len(blocks) == 0 && processed == 0 {
		return domain.BlockRef{}, true, nil
	}
	if processed < 0 || processed >= len(blocks) {
		return domain.BlockRef{}, false, ingest.ErrCorrupt
	}
	return blocks[processed], processed+1 == len(blocks), nil
}

// Legacy commits may have only a staged branch's surviving undo states and
// the original branch's journal. Recover the shared ancestor without querying
// the live head or treating an unverified height range as covered.
func (s *Service) legacyRuntimeReorgBlocks(ctx context.Context, ch config.Chain, tip domain.SnapshotRef) ([]domain.BlockRef, error) {
	if tip.JournalSeq < 2 {
		return nil, ErrRuntimeDiscoveryGap
	}
	store := s.stores[ch.Key]
	previous, err := store.Records(tip.JournalSeq-2, 1)
	if err != nil {
		return nil, err
	}
	if len(previous) != 1 || previous[0].Kind != "REORG_BEGIN" {
		return nil, ErrRuntimeDiscoveryGap
	}
	begin := previous[0].Reference
	expected := tip
	expected.JournalSeq--
	expected.Block = begin.Block
	if begin != expected || begin.Block.ChainKey != ch.Key {
		return nil, ErrRuntimeDiscoveryGap
	}
	window := runtimeDiscoveryReorgWindow(ch)
	original := runtimeCanonicalView{
		service: s, chain: ch.Key, lowest: domain.Snapshot{Reference: begin},
		journalBefore: begin.JournalSeq - 1, journalBudget: max(1000, 4*window),
		minHeight:      begin.Block.Number - min(begin.Block.Number, window),
		journalParents: make(map[string]domain.BlockRef),
	}
	var replacements []domain.BlockRef
	latest := domain.Snapshot{Reference: tip}
	old := begin.Block
	for latest.Reference.Block != old {
		if err = ctx.Err(); err != nil {
			return nil, err
		}
		current := latest.Reference.Block
		if current.Number >= old.Number {
			if uint64(len(replacements)) == window || current.Hash == old.Hash {
				return nil, ErrRuntimeDiscoveryGap
			}
			parent, err := store.UndoParent(latest)
			if err != nil {
				return nil, err
			}
			replacements = append(replacements, current)
			latest = parent
			continue
		}
		if old.Number <= original.minHeight {
			return nil, ErrRuntimeDiscoveryGap
		}
		if old.Extends(current) {
			break
		}
		parent, ok, err := original.journalParent(ctx, old)
		if err != nil {
			return nil, err
		}
		if !ok || !old.Extends(parent) {
			return nil, ErrRuntimeDiscoveryGap
		}
		old = parent
	}
	slices.Reverse(replacements)
	return replacements, nil
}

func (s *Service) discoverRuntimeCommittedBlock(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, committed domain.BlockRef, q runtimeDiscoveryQueue) error {
	c := s.catalogRuntime[ch.Key]
	find := func(q runtimeDiscoveryQueue) (runtimeObservedBlock, bool) {
		for _, entry := range q.Observed {
			if entry.Height == committed.Number && entry.Hash == committed.Hash {
				return entry, true
			}
		}
		return runtimeObservedBlock{}, false
	}
	observed, ok := find(q)
	if !ok {
		proof, err := s.readRuntimeCommittedProof(ctx, ch, committed)
		if err != nil {
			return err
		}
		if err = s.providerRuntime[ch.Key].normal.check(ctx, runtimeFence(owner)); err != nil {
			return err
		}
		if err = s.captureRuntimeComplete(ctx, ch, proof.Header, proof.Receipts); err != nil {
			return err
		}
		c.mu.Lock()
		q, err = loadRuntimeDiscoveryLocked(c)
		c.mu.Unlock()
		if err != nil {
			return err
		}
		observed, ok = find(q)
		if !ok {
			return ErrRuntimeDiscoveryGap
		}
	}
	if observed.Raw.ID == "" {
		return nil
	}
	if observed.Raw.Bytes < 0 || observed.Raw.Bytes > ch.DynamicCatalog.MaxBytes {
		return ingest.ErrBudget
	}
	if err := s.ensureRuntimeCatalogAnchor(ctx, ch, owner); err != nil {
		return err
	}
	raw, err := c.options.Archive.Read(observed.Raw)
	if err != nil {
		return err
	}
	var proof factoryHTTPProof
	if err = json.Unmarshal(raw, &proof); err != nil {
		return err
	}
	if ch.BlockIntegrity == evm.ChainNativeCommitmentsV2 &&
		proof.NativeEvidence == nil && proof.NativeSemanticsID == "" {
		proof, observed.Raw, err = s.repairRuntimeDiscoveryProof(ctx, ch, owner, committed, observed)
		if err != nil {
			return err
		}
	}
	block, err := c.projectHTTPProofContext(ctx, proof)
	if err != nil {
		return err
	}
	if block.Chain != committed.ChainKey || block.Anchor.Height != committed.Number ||
		block.Anchor.Hash != committed.Hash || proof.Header.ParentHash != committed.ParentHash {
		return errors.New("RUNTIME_DISCOVERY_PROOF_ANCHOR")
	}
	block.Raw = observed.Raw
	candidates, err := c.Discover(ctx, ingest.CatalogOnline, block)
	if err != nil || len(candidates) == 0 {
		return err
	}
	return c.Admit(ctx, ingest.CatalogOnline, candidates)
}

func (s *Service) readRuntimeCommittedProof(ctx context.Context, ch config.Chain, committed domain.BlockRef) (factoryHTTPProof, error) {
	chain := ch
	chain.Pools = nil
	adapter := s.adapters[ch.Key].CopyWithChain(chain)
	header, receipts, err := adapter.ReadCommittedReceipts(ctx, committed, ch.DynamicCatalog.MaxReceipts)
	switch {
	case errors.Is(err, evm.ErrCommittedReceiptAnchor):
		return factoryHTTPProof{}, errors.Join(ingest.ErrFactoryStale, err)
	case errors.Is(err, evm.ErrCommittedReceiptLimit):
		return factoryHTTPProof{}, errors.Join(ingest.ErrBudget, err)
	case err != nil:
		return factoryHTTPProof{}, err
	}
	return (factoryHTTPProof{Header: header, Receipts: receipts}).withNativeCoverage(), nil
}

func (s *Service) repairRuntimeDiscoveryProof(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, committed domain.BlockRef, old runtimeObservedBlock) (factoryHTTPProof, ingest.RawRef, error) {
	c := s.catalogRuntime[ch.Key]
	proof, err := s.readRuntimeCommittedProof(ctx, ch, committed)
	if err != nil {
		return proof, ingest.RawRef{}, err
	}
	if proof.NativeEvidence == nil || proof.NativeSemanticsID == "" {
		return proof, ingest.RawRef{}, ingest.ErrFactoryStale
	}
	if err = s.providerRuntime[ch.Key].normal.check(ctx, runtimeFence(owner)); err != nil {
		return proof, ingest.RawRef{}, err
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

func runtimeDiscoveryReorgWindow(ch config.Chain) uint64 {
	if ch.ReorgWindow == 0 {
		return 128
	}
	return min(ch.ReorgWindow, 1024)
}

func (s *Service) runtimeCanonicalView(ch config.Chain) (*runtimeCanonicalView, error) {
	current, ok := s.stores[ch.Key].Current()
	if !ok {
		return nil, ErrRuntimeDiscoveryGap
	}
	limit := runtimeDiscoveryReorgWindow(ch)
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
			if record.NormalizedFacts != nil && (record.Kind == "REORG_COMMIT" || domain.IsAvalancheSettlementDecoder(record.NormalizedFacts.DecoderVersion)) {
				for _, fact := range record.NormalizedFacts.Blocks {
					if err = remember(fact.Block); err != nil {
						return domain.BlockRef{}, false, err
					}
				}
			}
			if record.Kind == "REORG_COMMIT" && record.NormalizedFacts == nil && record.Reference.Block.Number >= v.minHeight {
				blocks, err := v.service.stores[v.chain].ReorgDiscoveryBlocks(record.Reference)
				if err != nil && !errors.Is(err, pebble.ErrNotFound) {
					return domain.BlockRef{}, false, err
				}
				for _, block := range blocks {
					if err = remember(block); err != nil {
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
