package service

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"sort"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

var settlementDiscoveryRepairKey = []byte("settlement-discovery-repair/v1")

const settlementRepairJournalPage = 16

type settlementDiscoveryRepair struct {
	Through            uint64
	Cursor             uint64
	BlockOffset        int    `json:",omitempty"`
	ArchiveCursor      uint64 `json:",omitempty"`
	ArchiveBlockOffset int    `json:",omitempty"`
	ArchiveLedgerCount int    `json:",omitempty"`
}

// Freeze the old normal cursor before draining it with the fixed selector.
// Repair progress is independent of normal discovery and owner publication.
func (s *Service) prepareSettlementDiscoveryRepair(ch config.Chain) (*settlementDiscoveryRepair, error) {
	if ch.Key != "evm:43114" || ch.BlockIntegrity != evm.ChainNativeCommitmentsV2 {
		return nil, nil
	}
	catalog := s.catalogRuntime[ch.Key]
	catalog.mu.Lock()
	defer catalog.mu.Unlock()
	if catalog.closed {
		return nil, ingest.ErrClosed
	}
	repair, err := loadSettlementDiscoveryRepairLocked(catalog)
	if !errors.Is(err, pebble.ErrNotFound) {
		return repair, err
	}
	queue, err := loadRuntimeDiscoveryLocked(catalog)
	if err != nil {
		return nil, err
	}
	repair = &settlementDiscoveryRepair{Through: queue.Cursor}
	return repair, saveSettlementDiscoveryRepairLocked(catalog, *repair)
}

func loadSettlementDiscoveryRepairLocked(catalog *CatalogRuntime) (*settlementDiscoveryRepair, error) {
	raw, close, err := catalog.db.Get(settlementDiscoveryRepairKey)
	if err != nil {
		return nil, err
	}
	defer close.Close()
	var envelope catalogEnvelope
	if len(raw) > 1024 || json.Unmarshal(raw, &envelope) != nil {
		return nil, ingest.ErrCorrupt
	}
	digest := sha256.Sum256(envelope.Data)
	var repair settlementDiscoveryRepair
	if envelope.Digest != hex.EncodeToString(digest[:]) || json.Unmarshal(envelope.Data, &repair) != nil ||
		!validSettlementRepairPosition(repair.Cursor, repair.Through, repair.BlockOffset) ||
		!validSettlementRepairPosition(repair.ArchiveCursor, repair.Through, repair.ArchiveBlockOffset) ||
		repair.ArchiveLedgerCount < 0 ||
		(repair.Cursor != repair.Through && (repair.ArchiveCursor != 0 || repair.ArchiveBlockOffset != 0 || repair.ArchiveLedgerCount != 0)) {
		return nil, ingest.ErrCorrupt
	}
	return &repair, nil
}

func validSettlementRepairPosition(cursor, through uint64, offset int) bool {
	return cursor <= through && offset >= 0 && offset < 127 && (cursor < through || offset == 0)
}

func saveSettlementDiscoveryRepairLocked(catalog *CatalogRuntime, repair settlementDiscoveryRepair) error {
	if catalog.closed {
		return ingest.ErrClosed
	}
	raw, err := runtimeDiscoveryEnvelope(repair, 1024)
	if err != nil {
		return err
	}
	return catalog.db.Set(settlementDiscoveryRepairKey, raw, pebble.Sync)
}

func (s *Service) drainSettlementDiscoveryRepair(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, progress *settlementDiscoveryRepair) error {
	if progress == nil || progress.Through == 0 {
		return nil
	}
	if progress.Through > owner.JournalSeq {
		return ingest.ErrFactoryStale
	}
	var next settlementDiscoveryRepair
	var block domain.BlockRef
	var epoch uint64
	var err error
	if progress.Cursor < progress.Through {
		var records []domain.Record
		records, err = s.stores[ch.Key].Records(progress.Cursor, settlementRepairJournalPage)
		if err != nil {
			return err
		}
		next, block, epoch, err = nextSettlementRepairBlock(ch.Key, *progress, records)
	} else {
		next, block, epoch, err = s.nextArchivedSettlementRepair(ctx, ch.Key, *progress)
	}
	if err != nil {
		return err
	}
	if next == *progress {
		return nil
	}
	normal := s.providerRuntime[ch.Key].normal
	if err := normal.check(ctx, runtimeFence(owner)); err != nil {
		return err
	}
	if block.ChainKey != "" {
		if err := s.repairSettlementFactoryBlock(ctx, ch, owner, block, epoch); err != nil {
			return err
		}
	}
	catalog := s.catalogRuntime[ch.Key]
	catalog.mu.Lock()
	defer catalog.mu.Unlock()
	fence := runtimeFence(owner)
	if !catalog.active || catalog.disk.Fence != fence {
		return ingest.ErrFactoryStale
	}
	if err := normal.check(ctx, fence); err != nil {
		return err
	}
	stored, err := loadSettlementDiscoveryRepairLocked(catalog)
	if err != nil {
		return err
	}
	if *stored != *progress {
		return ingest.ErrFactoryStale
	}
	return saveSettlementDiscoveryRepairLocked(catalog, next)
}

// Pick only interior blocks from retained normal settlement records. A retained
// journal may start after a checkpoint or discard a partly scanned old record;
// an offset only applies to its own sequence, never to the next retained record.
func nextSettlementRepairBlock(chain string, repair settlementDiscoveryRepair, records []domain.Record) (settlementDiscoveryRepair, domain.BlockRef, uint64, error) {
	for _, record := range records {
		seq := record.Reference.JournalSeq
		if seq > repair.Through {
			break
		}
		if seq <= repair.Cursor || record.Reference.Block.ChainKey != chain {
			return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
		}
		offset := repair.BlockOffset
		if seq != repair.Cursor+1 {
			offset = 0
		}
		facts := record.NormalizedFacts
		if record.Kind != "BLOCK_COMMIT" || facts == nil || !domain.IsAvalancheSettlementDecoder(facts.DecoderVersion) {
			if offset != 0 {
				return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
			}
			repair.Cursor, repair.BlockOffset = seq, 0
			continue
		}
		blocks := facts.Blocks
		if len(blocks) == 0 || len(blocks) > 128 || blocks[len(blocks)-1].Block != record.Reference.Block {
			return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
		}
		if len(blocks) == 1 && offset == 0 {
			repair.Cursor, repair.BlockOffset = seq, 0
			continue
		}
		if offset >= len(blocks)-1 {
			return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
		}
		for i, fact := range blocks {
			if fact.Block.ChainKey != chain || (i > 0 && !fact.Block.Extends(blocks[i-1].Block)) {
				return repair, domain.BlockRef{}, 0, ingest.ErrCorrupt
			}
		}
		if offset+1 == len(blocks)-1 {
			repair.Cursor, repair.BlockOffset = seq, 0
		} else {
			repair.Cursor, repair.BlockOffset = seq-1, offset+1
		}
		return repair, blocks[offset].Block, record.Reference.CanonicalEpoch, nil
	}
	if len(records) < settlementRepairJournalPage || records[len(records)-1].Reference.JournalSeq > repair.Through {
		repair.Cursor, repair.BlockOffset = repair.Through, 0
	}
	return repair, domain.BlockRef{}, 0, nil
}

func (s *Service) repairSettlementFactoryBlock(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, block domain.BlockRef, epoch uint64) error {
	catalog := s.catalogRuntime[ch.Key]
	if epoch == 0 || epoch > owner.CanonicalEpoch || block.Number > owner.Block.Number {
		return ingest.ErrCorrupt
	}
	catalog.mu.Lock()
	known := catalog.revokedLocked(block.Hash)
	for _, saved := range catalog.disk.Blocks {
		known = known || (saved.Namespace == ingest.CatalogOnline && saved.Block.Anchor.Height == block.Number && saved.Block.Anchor.Hash == block.Hash)
	}
	catalog.mu.Unlock()
	if known {
		return nil
	}
	if epoch < owner.CanonicalEpoch && owner.Block.Number-block.Number <= runtimeDiscoveryReorgWindow(ch) {
		view, err := s.runtimeCanonicalView(ch)
		if err != nil {
			return err
		}
		canonical, err := view.contains(ctx, block.Number, block.Hash)
		if err == nil && !canonical {
			return nil
		}
		if err != nil && !errors.Is(err, ErrRuntimeDiscoveryGap) {
			return err
		}
	}
	if ch.NativeProof != nil {
		limits := *ch.NativeProof
		limits.MaxBytes = min(limits.MaxBytes, int(ch.DynamicCatalog.MaxBytes))
		ch.NativeProof = &limits
	}
	proof, err := s.readRuntimeCommittedProof(ctx, ch, block)
	if err != nil {
		// Very old epochs may fall beyond the local ancestry budget. A block is
		// skipped there only if distinct configured RPCs confirm its replacement.
		if epoch < owner.CanonicalEpoch && errors.Is(err, evm.ErrCommittedReceiptAnchor) {
			adapter := s.adapters[ch.Key]
			replacement, confirmErr := adapter.Header(ctx, fmt.Sprintf("0x%x", block.Number))
			if confirmErr == nil && replacement.ChainKey == ch.Key && replacement.Number == block.Number && replacement.Hash != block.Hash {
				confirmErr = adapter.ConfirmBlock(ctx, replacement)
				if confirmErr == nil {
					return nil
				}
			}
			return errors.Join(err, confirmErr)
		}
		return err
	}
	for _, receipt := range proof.Receipts {
		for _, log := range receipt.Logs {
			if catalog.observesFactoryCreation(block.Number, log.Address, log.Topics) {
				return s.admitSettlementFactoryProof(ctx, ch, owner, block, proof)
			}
		}
	}
	return ctx.Err()
}

func (s *Service) admitSettlementFactoryProof(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, at domain.BlockRef, proof factoryHTTPProof) error {
	catalog := s.catalogRuntime[ch.Key]
	block, err := catalog.projectHTTPProofContext(ctx, proof)
	if err != nil {
		return err
	}
	if block.Chain != at.ChainKey || block.Anchor.Height != at.Number || block.Anchor.Hash != at.Hash || proof.Header.ParentHash != at.ParentHash {
		return errors.New("RUNTIME_DISCOVERY_PROOF_ANCHOR")
	}
	raw, err := json.Marshal(proof)
	if err != nil {
		return err
	}
	if int64(len(raw)) > ch.DynamicCatalog.MaxBytes {
		return ingest.ErrBudget
	}
	rawOwner := ingest.Owner{
		Chain: ch.Key, Height: at.Number, Hash: at.Hash,
		ProviderID: fmt.Sprintf("settlement-discovery-repair/%x", sha256.Sum256(raw)),
	}
	return catalog.options.Archive.WithRaw(rawOwner, raw, func(ref ingest.RawRef) error {
		block.Raw = ref
		return catalog.admitSettlementRepairBlock(ctx, runtimeAnchor(owner), runtimeFence(owner), block)
	})
}

func (r *CatalogRuntime) admitSettlementRepairBlock(ctx context.Context, anchor ingest.CatalogAnchor, fence CatalogFence, block ingest.FactoryBlock) error {
	return r.admitStagedFactoryBlock(ctx, anchor, fence, block, nil)
}

func (r *CatalogRuntime) admitStagedFactoryBlock(ctx context.Context, anchor ingest.CatalogAnchor, fence CatalogFence, block ingest.FactoryBlock, checkOwner func() error) error {
	ctx, done, revision, err := r.operation(ctx)
	if err != nil {
		return err
	}
	defer done()
	if err := r.check(ctx, revision); err != nil {
		return err
	}
	r.mu.Lock()
	if r.disk.Fence != fence || r.revokedLocked(block.Anchor.Hash) || r.revokedLocked(anchor.Hash) || !r.active ||
		anchor.Chain != r.anchor.Chain || anchor.Generation != r.anchor.Generation ||
		anchor.Height < r.anchor.Height || anchor.Height == r.anchor.Height && anchor.Hash != r.anchor.Hash {
		r.mu.Unlock()
		return ingest.ErrFactoryStale
	}
	alreadySaved := false
	for _, saved := range r.disk.Blocks {
		if saved.Namespace == ingest.CatalogOnline && saved.Block.Anchor == block.Anchor {
			if checkOwner == nil || !historicalFactoryRaw(saved.Block.Raw) {
				r.mu.Unlock()
				return nil
			}
			if r.historicalAdmissionsReadyLocked(block.Anchor.Hash) {
				r.mu.Unlock()
				return nil
			}
			block = saved.Block
			alreadySaved = true
			break
		}
	}
	client := r.client
	oldAnchor := r.anchor
	blocks := append([]catalogSavedBlock(nil), r.disk.Blocks...)
	historyWasReady := r.history.Ready
	r.mu.Unlock()
	if oldAnchor != anchor {
		if err := r.options.Providers.VerifyAnchor(ctx, anchor); err != nil {
			return err
		}
		client, err = r.selectAnchorClient(ctx, anchor)
		if err != nil {
			return err
		}
	}

	// Stage the complete current directory using the normal proof and read paths.
	// Unlike Begin, this auxiliary operation keeps the previous directory visible
	// until every healthy namespace and the new evidence can be saved atomically.
	options := r.factoryOptions(client)
	staged := make(map[string]RuntimeCatalogEntry)
	qualified := make(map[ingest.CatalogNamespace][]RuntimeCatalogEntry)
	actorRevision := revision
	installed := false
	options.VerifyCurrent = func(ctx context.Context, at ingest.CatalogAnchor) error {
		if err := r.check(ctx, actorRevision); err != nil {
			return err
		}
		if checkOwner != nil && !installed {
			if err := checkOwner(); err != nil {
				return err
			}
		}
		return r.verifyAnchor(ctx, client, at)
	}
	options.ReadCurrent = func(ctx context.Context, candidate ingest.FactoryCandidate, at ingest.CatalogAnchor) (ingest.PoolAdmission, error) {
		isHistoricalPeer := historicalFactoryRaw(candidate.Raw) && candidate.BlockHash != block.Anchor.Hash
		readCtx := ctx
		if isHistoricalPeer {
			var cancel context.CancelFunc
			readCtx, cancel = historicalFactoryCurrentReadContext(ctx)
			defer cancel()
		}
		entry, err := r.readCurrent(readCtx, client, candidate, at)
		if err != nil && isHistoricalPeer && ctx.Err() == nil {
			return ingest.PoolAdmission{}, ingest.ErrFactoryCandidateDeferred
		}
		if err == nil {
			staged[candidate.ID] = entry
		}
		return entry.Admission, err
	}
	options.Publish = func(ctx context.Context, batch ingest.CatalogBatch) error {
		if installed {
			return r.publish(ctx, batch, actorRevision, staged)
		}
		if batch.Anchor != anchor {
			return ingest.ErrFactoryStale
		}
		entries := make([]RuntimeCatalogEntry, 0, len(batch.Entries))
		for _, admission := range batch.Entries {
			entry, ok := staged[admission.Candidate.ID]
			if !ok || entry.Admission != admission {
				return ingest.ErrFactoryAdmission
			}
			entries = append(entries, entry)
		}
		sort.Slice(entries, func(i, j int) bool { return entries[i].Config.ID < entries[j].Config.ID })
		qualified[batch.Namespace] = entries
		return nil
	}
	discovery, err := ingest.NewFactoryDiscovery(options)
	if err != nil {
		return err
	}
	candidates, err := discovery.Discover(ctx, block)
	if err != nil || len(candidates) == 0 {
		return err
	}
	byNamespace := map[ingest.CatalogNamespace]map[string]ingest.FactoryCandidate{
		ingest.CatalogOnline: {}, ingest.CatalogHistory: {},
	}
	for _, candidate := range candidates {
		byNamespace[ingest.CatalogOnline][candidate.ID] = candidate
	}
	historyError := ""
	for _, namespace := range []ingest.CatalogNamespace{ingest.CatalogOnline, ingest.CatalogHistory} {
		admitCtx, cancel := ctx, func() {}
		if namespace == ingest.CatalogHistory {
			admitCtx, cancel = r.historyContext(ctx)
		}
		err := r.replaySettlementRepairNamespace(admitCtx, discovery, anchor, namespace, blocks, byNamespace[namespace])
		cancel()
		if err != nil {
			if namespace == ingest.CatalogOnline || historyWasReady {
				r.noteProviderFailure(revision, client, err)
				return err
			}
			historyError = err.Error()
			clear(byNamespace[namespace])
		}
	}
	if err := r.check(ctx, revision); err != nil {
		return err
	}
	if checkOwner != nil {
		if err := checkOwner(); err != nil {
			return err
		}
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if revision != r.revision || !r.active || r.closed || ctx.Err() != nil {
		return ingest.ErrFactoryStale
	}
	for namespace, before := range map[ingest.CatalogNamespace][]RuntimeCatalogEntry{
		ingest.CatalogOnline: r.disk.Online, ingest.CatalogHistory: r.disk.History,
	} {
		after := make(map[string]struct{}, len(qualified[namespace]))
		for _, entry := range qualified[namespace] {
			after[entry.Admission.Candidate.ID] = struct{}{}
		}
		for _, entry := range before {
			if _, ok := after[entry.Admission.Candidate.ID]; !ok {
				return ingest.ErrFactoryAdmission
			}
		}
	}
	previousDisk := r.disk
	r.disk.Revision = revision + 1
	r.disk.Online, r.disk.History = qualified[ingest.CatalogOnline], qualified[ingest.CatalogHistory]
	if alreadySaved {
		err = r.saveLocked()
	} else {
		err = r.rememberFactoryBlockLocked(ingest.CatalogOnline, block)
	}
	if err != nil {
		r.disk = previousDisk
		return err
	}
	actorRevision, installed = r.disk.Revision, true
	r.revision, r.anchor, r.client = actorRevision, anchor, client
	r.discovery, r.candidates, r.staged = discovery, byNamespace, staged
	r.onlineChecked = true
	r.online = settlementRepairSnapshot(ingest.CatalogOnline, fence, anchor, actorRevision, r.disk.Online, "CATALOG_NO_INITIALIZED_POOL")
	r.history = settlementRepairSnapshot(ingest.CatalogHistory, fence, anchor, actorRevision, r.disk.History, historyError)
	return nil
}

func (r *CatalogRuntime) replaySettlementRepairNamespace(ctx context.Context, discovery *ingest.FactoryDiscovery, anchor ingest.CatalogAnchor, namespace ingest.CatalogNamespace, blocks []catalogSavedBlock, known map[string]ingest.FactoryCandidate) error {
	for _, saved := range blocks {
		if saved.Namespace != namespace || r.revoked(saved.Block.Anchor.Hash) {
			continue
		}
		candidates, err := discovery.Discover(ctx, saved.Block)
		if err != nil {
			if historicalFactoryRaw(saved.Block.Raw) && ctx.Err() == nil {
				continue
			}
			return err
		}
		for _, candidate := range candidates {
			known[candidate.ID] = candidate
		}
	}
	if len(known) == 0 {
		return ctx.Err()
	}
	candidates := make([]ingest.FactoryCandidate, 0, len(known))
	for _, candidate := range known {
		candidates = append(candidates, candidate)
	}
	sort.Slice(candidates, func(i, j int) bool { return candidates[i].ID < candidates[j].ID })
	return discovery.Admit(ctx, namespace, anchor, candidates)
}

func settlementRepairSnapshot(namespace ingest.CatalogNamespace, fence CatalogFence, anchor ingest.CatalogAnchor, revision uint64, entries []RuntimeCatalogEntry, absent string) RuntimeCatalogSnapshot {
	if len(entries) != 0 {
		absent = ""
	}
	return RuntimeCatalogSnapshot{Namespace: namespace, Fence: fence, Anchor: anchor, Revision: revision, Ready: len(entries) != 0,
		Entries: entries, LastError: absent, Coverage: "bounded-verified-creation-events"}
}
