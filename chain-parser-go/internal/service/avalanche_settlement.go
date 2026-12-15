package service

import (
	"context"
	"encoding/json"
	"errors"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/rpc"
)

const rawSettlementProvider = "settlement-state-from-recorded-rpc/v1"

type settlementReader interface {
	ReadSettlement(context.Context, uint64, domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error)
}

// One polling or recovery attempt owns this observation. Numeric diagnostic
// reads leave its finalized successor path untouched.
type avalancheHeadReader struct {
	adapter    *evm.Adapter
	successors map[uint64]domain.BlockRef
}

func (r *avalancheHeadReader) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	if tag != "finalized" {
		return r.adapter.Header(ctx, tag)
	}
	view, err := r.adapter.ReadAvalancheFinalizedView(ctx)
	if err != nil {
		return domain.BlockRef{}, err
	}
	r.successors = make(map[uint64]domain.BlockRef, len(view.Successors))
	for _, ref := range view.Successors {
		r.successors[ref.Number] = ref
	}
	return view.Settled, nil
}

func (r *avalancheHeadReader) withSuccessors(ctx context.Context) context.Context {
	if r == nil || len(r.successors) == 0 {
		return ctx
	}
	successors := r.successors
	return evm.WithBlockReferenceCheck(ctx, func(ref domain.BlockRef) error {
		if expected, ok := successors[ref.Number]; ok && ref.ChainKey == expected.ChainKey && ref != expected {
			return evm.ErrPinnedBlockMismatch
		}
		return nil
	})
}

func (s *Service) syncAvalancheSettlement(ctx context.Context, chain config.Chain, current domain.Snapshot, head domain.BlockRef, adapter *evm.Adapter, selection *RuntimeScopeSelection, tail map[uint64]domain.BlockRef) error {
	for current.Reference.Block.Number < head.Number {
		started := time.Now()
		next, err := s.publishAvalancheSettlement(ctx, chain, current, head, adapter, selection, tail)
		if err != nil {
			return err
		}
		s.traceBlock(chain.Key, "settlement", started, next.Reference.Block, &next.Reference, false, nil)
		current = next
	}
	return ctx.Err()
}

func (s *Service) publishAvalancheSettlement(ctx context.Context, chain config.Chain, current domain.Snapshot, head domain.BlockRef, adapter settlementReader, selection *RuntimeScopeSelection, tail map[uint64]domain.BlockRef) (domain.Snapshot, error) {
	writer := s.session(chain.Key)
	source := ctx
	if writer != nil {
		if err := writer.heartbeat(ctx); err != nil {
			return current, err
		}
		reserve := time.Duration(writer.cfg.Config.Control.LeaseTTLMS-writer.cfg.Config.Control.MinCommitMS) * time.Millisecond
		var cancel context.CancelFunc
		source, cancel = context.WithDeadline(ctx, writer.renewed.Add(reserve))
		defer cancel()
	}
	capture, finish, err := s.rawMaintenance.BeginOwnerCapture(source, chain.Key, "settlement")
	if err != nil {
		return current, err
	}
	defer finish()
	if group, _ := capture.Value(rawCaptureKey{}).(*rawCapture); group != nil {
		capture = group.captureNativeBody(capture)
	}
	first := current.Reference.Block.Number + 1
	block, pools, facts, err := adapter.ReadSettlement(capture, first, head)
	if capture.Err() == nil && (errors.Is(err, context.DeadlineExceeded) || errors.Is(err, rpc.ErrAttemptTimeout)) {
		// Retry the same unpublished window while the owner still has time to
		// verify it. A new read checks the native proof and both anchors again.
		s.log.Event("warn", "settlement_read_retry", map[string]any{"chain_key": chain.Key, "first_height": first, "error_code": err.Error()})
		block, pools, facts, err = adapter.ReadSettlement(capture, first, head)
	}
	if err != nil {
		return current, err
	}
	if block.ChainKey != head.ChainKey || block.Number > head.Number ||
		(block.Number == head.Number && block != head) {
		return current, errObservedHeadChanged
	}
	if facts == nil || !domain.IsAvalancheSettlementDecoder(facts.DecoderVersion) || len(facts.Blocks) == 0 {
		return current, errors.New("SAE_SETTLEMENT_FACTS_REQUIRED")
	}
	for _, fact := range facts.Blocks {
		if expected, pinned := tail[fact.Block.Number]; !pinned || fact.Block != expected {
			return current, errObservedHeadChanged
		}
	}
	next := current
	next.Reference.Block = block
	next.Reference.JournalSeq++
	next.Pools = pools
	unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next, NormalizedFacts: facts}
	if !unit.Extends(current.Reference.Block) {
		return current, errors.New("INGEST_PARENT_HASH_MISMATCH")
	}
	if err = evm.VerifyNativePoolTransitions(chain, current.Pools, pools, facts.Blocks); err != nil {
		return current, err
	}
	if err = bootstrap.CheckFresh(next, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(chain.Key)); err != nil {
		return current, err
	}
	if err = next.Validate(chain.Owner, chain.Assignment); err != nil {
		return current, err
	}
	if err = unit.ValidateFacts(); err != nil {
		return current, err
	}
	if tracker := s.rawSources[chain.Key]; s.rawMaintenance == nil && tracker != nil {
		data, err := json.Marshal(unit)
		if err != nil {
			return current, err
		}
		if len(data) > s.cfg.Config.Journal.MaxBytes {
			return current, ingest.ErrBudget
		}
		if _, err = tracker.archive.Put(ingest.Owner{Chain: chain.Key, Height: block.Number, Hash: block.Hash, ProviderID: rawSettlementProvider}, data); err != nil {
			return current, err
		}
	}
	records, err := s.rawMaintenance.OwnerUnitRecords(capture, unit)
	if err != nil {
		return current, err
	}
	gate := s.runtimeScopeGate(ctx, selection, next)
	if writer != nil {
		err = writer.publishOwnerRecords(ctx, unit, records, gate)
	} else if len(records) > 0 {
		err = s.stores[chain.Key].ApplyLocalOwnerRecords(unit, records, gate)
	} else {
		err = s.stores[chain.Key].ApplyLocalGuard(unit, gate)
	}
	if err != nil {
		return current, err
	}
	if len(records) != 0 {
		err = s.rawMaintenance.AcknowledgeOwnerRecords(unit, records)
	}
	return next, err
}
