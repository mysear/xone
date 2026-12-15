package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"maps"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
)

type forkReader interface {
	ReadState(context.Context, string, bool) (domain.BlockRef, []domain.Pool, error)
	ReadComplete(context.Context, string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error)
	ConfirmBlock(context.Context, domain.BlockRef) error
}

type settlementForkReader interface {
	settlementReader
	forkHeaderReader
}

type forkHeaderReader interface {
	Header(context.Context, string) (domain.BlockRef, error)
}

type runtimeReorgReplacementKey struct{}

type forkObservation struct {
	head domain.BlockRef
	tail map[uint64]domain.BlockRef
}

func (s *Service) recoverFork(ctx context.Context, ch config.Chain, old domain.Snapshot, a forkReader) error {
	return s.recoverForkFrom(ctx, ch, old, a, nil)
}

// recoverForkFrom publishes a revocation barrier before doing bounded rollback and
// replacement reads. Intermediate branch states never become Current/Bootstrap.
func (s *Service) recoverForkFrom(ctx context.Context, ch config.Chain, old domain.Snapshot, a forkReader, observation *forkObservation) (result error) {
	started := time.Now()
	var head domain.BlockRef
	if observation != nil {
		head = observation.head
	}
	var committed *domain.SnapshotRef
	defer func(parent context.Context) {
		s.traceBlock(ch.Key, "reorg", started, head, committed, true, s.traceResult(parent, result))
	}(ctx)
	if ch.BeaconFinality != nil {
		return errors.Join(errors.New("BEACON_FINALITY_PARENT_CONFLICT"), s.revokeScope(ctx, ch, old))
	}
	if ch.ParliaFinality != nil {
		return errors.Join(errors.New("PARLIA_FINALITY_PARENT_CONFLICT"), s.revokeScope(ctx, ch, old))
	}
	// Keep only the identities that were admitted while the old scope was
	// live. The old catalog is revoked before any branch reads, and these
	// identities must prove they belong to the shared ancestor.
	selected := ch
	var selection *RuntimeScopeSelection
	var selectionErr error
	if a == nil {
		var adapter *evm.Adapter
		adapter, selection, selectionErr = s.scopeAdapter(ctx, ch, old, false)
		if selectionErr == nil {
			a, selected = adapter, adapter.Chain
		}
	} else {
		if adapter, ok := a.(*evm.Adapter); ok {
			selected = adapter.Chain
		} else if s.catalogRuntime[ch.Key] != nil {
			var missing map[string]domain.Pool
			selected, missing = s.committedRuntimeScope(ch, old)
			if len(missing) != 0 {
				selectionErr = bootstrap.ErrUnknownPool
			}
		}
		if selectionErr == nil {
			selection, selectionErr = s.freezeRuntimeScope(ctx, selected)
		}
	}
	if selection != nil && selection.Base != old.Reference {
		selectionErr = ingest.ErrFactoryStale
	}
	barrierErr := s.revokeScope(ctx, ch, old)
	cleanupErr := s.revokeRuntimeSources(ctx, ch, nil)
	if err := errors.Join(barrierErr, cleanupErr, selectionErr); err != nil {
		return err
	}
	var settlement settlementForkReader
	if ch.Key == "evm:43114" && ch.BlockIntegrity == evm.ChainNativeCommitmentsV2 && ch.Confirmation == "finalized" {
		var ok bool
		settlement, ok = a.(settlementForkReader)
		if !ok {
			return errors.New("REORG_SETTLEMENT_READER_REQUIRED")
		}
	}
	store := s.stores[ch.Key]
	revoked := old
	revoked.Reference.JournalSeq++
	publish := func(u journal.Unit) error {
		if w := s.session(ch.Key); w != nil {
			return w.publish(ctx, u)
		}
		return store.ApplyLocal(u)
	}
	// The total recovery budget is bounded as well as each RPC. Expiration leaves
	// the durable barrier in place for qualified HEAD_FIRST recovery.
	sidecarContext := ctx
	ctx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	endCapture := func() {}
	if s.rawMaintenance != nil {
		captured, finish, err := s.rawMaintenance.BeginOwnerCapture(ctx, ch.Key, "reorg")
		if err != nil {
			return err
		}
		ctx, endCapture = captured, finish
		defer finish()
	}
	var tail map[uint64]domain.BlockRef
	var e error
	var avalancheHead *avalancheHeadReader
	if observation != nil {
		tail = maps.Clone(observation.tail)
	} else {
		headReader, _ := a.(forkHeaderReader)
		if adapter, ok := a.(*evm.Adapter); settlement != nil && ok {
			avalancheHead = &avalancheHeadReader{adapter: adapter}
			headReader = avalancheHead
		}
		if headReader != nil {
			head, e = headReader.Header(ctx, ch.Confirmation)
		} else {
			head, _, e = a.ReadState(ctx, ch.Confirmation, false)
		}
	}
	if e != nil {
		return e
	}
	if head.ChainKey != ch.Key || head.Hash == "" ||
		(head.Hash == old.Reference.Block.Hash && head != old.Reference.Block) {
		return errors.New("REORG_HEAD_IDENTITY")
	}
	candidate := old
	candidate.Reference.Block = head
	if e = bootstrap.CheckFresh(candidate, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
		return e
	}
	if e = a.ConfirmBlock(ctx, head); e != nil {
		return e
	}
	if e = s.verifyRuntimeAnchor(ctx, ch, head); e != nil {
		return e
	}
	stateCtx := avalancheHead.withSuccessors(ctx)
	// Only ancestry proved from the confirmed head can select a rollback
	// point. An individual numeric lookup may still be on the old branch.
	writer := s.session(ch.Key)
	header, _ := a.(forkHeaderReader)
	reads := tailHeaderReads{number: func(probe context.Context, tag string) (domain.BlockRef, error) {
		if header != nil {
			return readHeaderWithLease(probe, header, writer, tag)
		}
		block, _, err := a.ReadState(probe, tag, false)
		return block, err
	}}
	if adapter, ok := a.(*evm.Adapter); ok {
		reads = adapterTailHeaderReads(adapter, writer)
	}
	pinned := head
	if tail == nil {
		tail = make(map[uint64]domain.BlockRef)
	}
	tail[head.Number] = head
	replacementLimit := min(ch.ReorgWindow, s.cfg.Config.Startup.MaxTail)
	ancestor := old
	reverted := []domain.BlockRef{}
	for {
		if ctx.Err() != nil {
			return errors.New("REORG_DEADLINE")
		}
		if writer != nil {
			if e = writer.heartbeat(ctx); e != nil {
				return e
			}
		}
		height := ancestor.Reference.Block.Number
		if height <= head.Number {
			if head.Number-height > replacementLimit {
				return errors.New("REORG_REPLACEMENT_LIMIT")
			}
			pinned, e = pinTailThrough(ctx, pinned, height, tail, reads)
			if e != nil {
				return e
			}
			matched, err := matchReorgAncestor(stateCtx, a, settlement, ancestor, pinned)
			if err != nil {
				return err
			}
			if matched {
				break
			}
		}
		if old.Reference.Block.Number-ancestor.Reference.Block.Number >= ch.ReorgWindow || ancestor.Reference.Block.Number == 0 {
			return errors.New("DEEP_REORG_REQUIRES_CURRENT_BASELINE")
		}
		if settlement != nil {
			var blocks []domain.BlockRef
			ancestor, blocks, e = store.UndoSettlement(ancestor)
			reverted = append(reverted, blocks...)
		} else {
			reverted = append(reverted, ancestor.Reference.Block)
			ancestor, e = store.UndoParent(ancestor)
		}
		if e != nil {
			return e
		}
		if old.Reference.Block.Number-ancestor.Reference.Block.Number > ch.ReorgWindow {
			return errors.New("DEEP_REORG_REQUIRES_CURRENT_BASELINE")
		}
	}
	if len(reverted) == 0 {
		// Requalification proceeds from a current baseline if a later head
		// no longer demonstrates a fork. Keep the canonical epoch intact.
		return errObservedHeadChanged
	}
	if e = a.ConfirmBlock(ctx, ancestor.Reference.Block); e != nil {
		return e
	}
	if s.catalogRuntime[ch.Key] != nil && len(reverted) != 0 {
		hashes := make([]string, 0, len(reverted))
		for _, block := range reverted {
			hashes = append(hashes, block.Hash)
		}
		if e = s.revokeRuntimeSources(ctx, ch, hashes); e != nil {
			return e
		}
	}
	if selection != nil {
		if e = s.verifyReorgCatalog(ctx, a, ancestor, selection); e != nil {
			return e
		}
	}
	begin := revoked
	begin.Reference.CanonicalEpoch++
	begin.Reference.JournalSeq++
	if begin.Reference.CanonicalEpoch == 0 || begin.Reference.JournalSeq == 0 {
		return errors.New("REORG_VERSION_OVERFLOW")
	}
	if e := publish(journal.Unit{Kind: "REORG_BEGIN", Snapshot: begin}); e != nil {
		return e
	}
	s.log.Event("warn", "reorg_begin", map[string]any{"chain_key": ch.Key, "canonical_epoch": begin.Reference.CanonicalEpoch, "journal_seq": begin.Reference.JournalSeq})
	block := ancestor.Reference.Block
	ancestor.Reference = begin.Reference
	ancestor.Reference.JournalSeq++
	ancestor.Reference.Block = block
	branch := []domain.Snapshot{ancestor}
	factBlocks := []domain.FactBlock{}
	settlementDecoder := evm.AvalancheSettlementSwapDecoder(selected)
	raw, e := json.Marshal(ancestor)
	if e != nil {
		return e
	}
	size := len(raw) + 2
	revertedBytes, e := json.Marshal(reverted)
	if e != nil {
		return e
	}
	factBytes := len(revertedBytes)
	replacementCtx := evm.WithBlockReferenceCheck(stateCtx, func(ref domain.BlockRef) error {
		if expected, ok := tail[ref.Number]; ok && ref.ChainKey == head.ChainKey && ref != expected {
			return evm.ErrPinnedBlockMismatch
		}
		return nil
	})
	for branch[len(branch)-1].Reference.Block.Number < head.Number {
		if ctx.Err() != nil {
			return errors.New("REORG_DEADLINE")
		}
		previous := branch[len(branch)-1]
		nextBlock, pools, facts, err := s.readReorgReplacement(replacementCtx, ch.Key, a, settlement, settlementDecoder, previous.Reference.Block.Number+1, head)
		if err != nil {
			return err
		}
		if len(facts) == 0 || !facts[0].Block.Extends(previous.Reference.Block) ||
			facts[len(facts)-1].Block != nextBlock || nextBlock.Number > head.Number {
			return errors.New("REORG_BRANCH_CONTINUITY")
		}
		for _, fact := range facts {
			if expected, ok := tail[fact.Block.Number]; !ok || fact.Block != expected {
				return errors.New("REORG_REPLACEMENT_BRANCH_CONFLICT")
			}
		}
		if e := evm.VerifyNativePoolTransitions(selected, previous.Pools, pools, facts); e != nil {
			return e
		}
		next := previous
		next.Reference.Block = nextBlock
		next.Pools = pools
		if e = next.Validate(ch.Owner, ch.Assignment); e != nil {
			return e
		}
		raw, e = json.Marshal(next)
		if e != nil {
			return e
		}
		size += len(raw) + 1
		if size > s.cfg.Config.Journal.MaxBytes {
			return errors.New("REORG_STAGE_LIMIT")
		}
		encodedFacts, err := json.Marshal(facts)
		if err != nil {
			return err
		}
		// Reserve room before retaining the batch. Replacement swaps can be
		// substantially larger than the corresponding pool-state snapshots.
		if len(encodedFacts) > s.cfg.Config.Journal.MaxBytes-factBytes {
			return errors.New("REORG_STAGE_LIMIT")
		}
		factBytes += len(encodedFacts)
		factBlocks = append(factBlocks, facts...)
		branch = append(branch, next)
	}
	next := branch[len(branch)-1]
	if next.Reference.Block != head {
		return errors.New("REORG_HEAD_CHANGED")
	}
	if e = a.ConfirmBlock(ctx, head); e != nil {
		return e
	}
	if e = bootstrap.CheckFresh(next, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
		return e
	}
	projectFacts := evm.SwapJournalFacts
	if _, complete := a.(completeFactReader); complete {
		projectFacts = evm.NativeSwapJournalFacts
	}
	facts := projectFacts(selected, next.Pools, factBlocks, reverted)
	if settlement != nil {
		facts = evm.SettlementFactBatch(settlementDecoder, factBlocks, reverted, next.Pools)
	}
	unit := journal.Unit{Kind: "REORG_COMMIT", Snapshot: next, NormalizedFacts: facts}
	if s.session(ch.Key) != nil {
		// The wire unit contains both the final snapshot and all replacement
		// facts. Check their combined size before persisting the staged branch.
		encoded, err := journal.EncodeUnit(unit)
		if err != nil {
			return err
		}
		if len(encoded) > s.cfg.Config.Journal.MaxBytes {
			return errors.New("REORG_STAGE_LIMIT")
		}
	}
	if settlement != nil {
		e = store.StageSettlementReorg(branch, facts, s.cfg.Config.Journal.MaxBytes)
	} else {
		e = store.StageReorg(branch, s.cfg.Config.Journal.MaxBytes)
	}
	if e != nil {
		return e
	}
	gate := s.runtimeScopeGate(ctx, nil, next)
	if selection != nil {
		sourceGate := gate
		gate = func() error {
			if err := sourceGate(); err != nil {
				return err
			}
			return validateReorgScopePools(selection, next)
		}
	}
	var records map[string]json.RawMessage
	if s.rawMaintenance != nil {
		records, e = s.rawMaintenance.OwnerUnitRecords(ctx, unit)
		if e != nil {
			return e
		}
	}
	if w := s.session(ch.Key); w != nil {
		if len(records) > 0 {
			e = w.publishOwnerRecords(ctx, unit, records, gate)
		} else {
			e = w.publishOwner(ctx, unit, nil, gate)
		}
	} else if len(records) > 0 {
		e = store.ApplyLocalOwnerRecords(unit, records, gate)
	} else {
		e = store.ApplyLocalGuard(unit, gate)
	}
	if e != nil {
		return e
	}
	committed = &next.Reference
	if s.rawMaintenance != nil && len(records) > 0 {
		if e = s.rawMaintenance.AcknowledgeOwnerRecords(unit, records); e != nil {
			return e
		}
	}
	endCapture()
	s.recordHistoryBaseline(sidecarContext, selected, next)
	s.log.Event("info", "reorg_committed", map[string]any{"chain_key": ch.Key, "canonical_epoch": next.Reference.CanonicalEpoch, "journal_seq": next.Reference.JournalSeq, "ancestor_height": block.Number, "replacement_block_count": len(branch) - 1})
	return nil
}

func matchReorgAncestor(ctx context.Context, reader forkReader, settlement settlementForkReader, ancestor domain.Snapshot, pinned domain.BlockRef) (bool, error) {
	previous := ancestor.Reference.Block
	if pinned.ChainKey != previous.ChainKey || pinned.Number != previous.Number {
		return false, errors.New("REORG_ANCESTOR_POSITION_CONFLICT")
	}
	if pinned.Hash != previous.Hash {
		return false, nil
	}
	if pinned != previous {
		return false, errors.New("REORG_ANCESTOR_CONTENT_CONFLICT")
	}
	source := evm.WithPinnedBlockReference(ctx, pinned)
	block, pools, err := reader.ReadState(source, fmt.Sprintf("0x%x", previous.Number), false)
	if settlement != nil && errors.Is(err, evm.ErrExecutionStateNotDirectlySettled) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	if block.ChainKey != previous.ChainKey || block.Number != previous.Number {
		return false, errors.New("REORG_ANCESTOR_POSITION_CONFLICT")
	}
	if block != pinned {
		return false, errors.New("REORG_ANCESTOR_CONTENT_CONFLICT")
	}
	before, err := domain.Hash(ancestor.Pools)
	if err != nil {
		return false, err
	}
	after, err := domain.Hash(pools)
	if err != nil {
		return false, err
	}
	if before != after {
		return false, errors.New("REORG_ANCESTOR_CONTENT_CONFLICT")
	}
	return true, nil
}

func validateReorgScopePools(selection *RuntimeScopeSelection, target domain.Snapshot) error {
	// A stable pool's fee is pinned to the newly read block. Only the
	// exact admission anchor must reuse the saved fee.
	return validateRuntimeScopePools(selection, target, target.Reference.Block.Hash != selection.Frozen.Anchor.Hash)
}

func (s *Service) verifyReorgCatalog(ctx context.Context, reader forkReader, ancestor domain.Snapshot, selection *RuntimeScopeSelection) error {
	header, ok := reader.(forkHeaderReader)
	if !ok {
		return ingest.ErrFactoryStale
	}
	if err := validateReorgScopePools(selection, ancestor); err != nil {
		return err
	}
	common := ancestor.Reference.Block
	confirmed := map[uint64]string{common.Number: common.Hash}
	for _, entry := range selection.Frozen.Entries {
		creation := entry.Admission.Candidate
		if creation.Chain != selection.Chain || creation.Height > common.Number {
			return ingest.ErrFactoryStale
		}
		if hash, found := confirmed[creation.Height]; found {
			if hash != creation.BlockHash {
				return ingest.ErrFactoryStale
			}
			continue
		}
		if writer := s.session(selection.Chain); writer != nil {
			if err := writer.heartbeat(ctx); err != nil {
				return err
			}
		}
		block, err := header.Header(ctx, fmt.Sprintf("0x%x", creation.Height))
		if err != nil {
			return err
		}
		if block.ChainKey != selection.Chain || block.Number != creation.Height || block.Hash != creation.BlockHash {
			return ingest.ErrFactoryStale
		}
		if err = reader.ConfirmBlock(ctx, block); err != nil {
			return err
		}
		confirmed[block.Number] = block.Hash
	}
	return nil
}

func (s *Service) readReorgReplacement(ctx context.Context, key string, reader forkReader, settlement settlementForkReader, settlementDecoder string, first uint64, head domain.BlockRef) (domain.BlockRef, []domain.Pool, []domain.FactBlock, error) {
	// Discovery captures these blocks from the committed replacement branch.
	// The normal adapter's other completion hooks still run while staging.
	ctx = context.WithValue(ctx, runtimeReorgReplacementKey{}, true)
	writer := s.session(key)
	if settlement == nil {
		block, pools, facts, err := readCompleteWithLease(ctx, reader, writer, fmt.Sprintf("0x%x", first))
		return block, pools, []domain.FactBlock{facts}, err
	}
	if writer != nil {
		if err := writer.heartbeat(ctx); err != nil {
			return domain.BlockRef{}, nil, nil, err
		}
		deadline := writer.renewed.Add(time.Duration(writer.cfg.Config.Control.LeaseTTLMS-writer.cfg.Config.Control.MinCommitMS) * time.Millisecond)
		var cancel context.CancelFunc
		ctx, cancel = context.WithDeadline(ctx, deadline)
		defer cancel()
	}
	block, pools, batch, err := settlement.ReadSettlement(ctx, first, head)
	if err != nil {
		return domain.BlockRef{}, nil, nil, err
	}
	if batch == nil || domain.SettlementDecoderBase(batch.DecoderVersion) != settlementDecoder || block.Number > head.Number {
		return domain.BlockRef{}, nil, nil, errors.New("REORG_SETTLEMENT_FACTS_REQUIRED")
	}
	if err = batch.Validate("BLOCK_COMMIT", block); err != nil {
		return domain.BlockRef{}, nil, nil, err
	}
	return block, pools, batch.Blocks, nil
}

func (s *Service) revokeScope(ctx context.Context, ch config.Chain, old domain.Snapshot) error {
	// Stop local readers before the journal write or any sidecar I/O.
	s.stores[ch.Key].Suspend()
	s.historyMu.Lock()
	history := s.historyRuntime[ch.Key]
	delete(s.historyBoundScope, ch.Key)
	s.historyMu.Unlock()
	if history != nil {
		history.suspendScope()
	}
	revoked := old
	revoked.Reference.JournalSeq++
	if revoked.Reference.JournalSeq == 0 {
		return errors.New("REORG_VERSION_OVERFLOW")
	}
	unit := journal.Unit{Kind: "ONLINE_SCOPE_REVOKED", Snapshot: revoked}
	if w := s.session(ch.Key); w != nil {
		return w.publish(ctx, unit)
	}
	return s.stores[ch.Key].ApplyLocal(unit)
}
