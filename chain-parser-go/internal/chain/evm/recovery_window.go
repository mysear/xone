package evm

import (
	"context"
	"encoding/json"
	"errors"
	"slices"

	"xone/chain-parser-go/internal/domain"
)

// RecoveryWindow retains the decoded observations only until the reducer has
// checked the transition. These facts must not be published as history.
type RecoveryWindow struct {
	Bytes          uint64
	Blocks         []domain.FactBlock
	DecoderVersion string
}

// VerifyRecoveryWindow reconciles the previously committed pool state with
// a full current read. The caller has pinned every intermediate block to the
// terminal hash. Never request prior account state or read the terminal block
// twice. Byte accounting uses the normalized block reference and receipts
// actually consumed, not the HTTP envelope or the complete account image.
func (a *Adapter) VerifyRecoveryWindow(ctx context.Context, parent domain.Snapshot,
	head domain.BlockRef, child []domain.Pool, terminal []Receipt,
	tail map[uint64]domain.BlockRef, limit uint64) (*RecoveryWindow, error) {
	base := parent.Reference.Block
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || base.ChainKey != a.Chain.Key || head.ChainKey != a.Chain.Key ||
		head.Number <= base.Number || head.Number-base.Number != uint64(len(tail)) || tail[head.Number] != head {
		return nil, ErrCommittedReceiptAnchor
	}
	var used uint64
	var groups [][]Receipt
	var blocks []domain.FactBlock
	version := swapDecoderVersion(a.Chain) + domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
	for previous := base; previous.Number < head.Number; {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		ref := tail[previous.Number+1]
		if !ref.Extends(previous) || ref.Hash == "" {
			return nil, ErrCommittedReceiptAnchor
		}
		receipts := terminal
		if ref != head {
			block, qualified, err := a.ReadCommittedReceipts(ctx, ref, int(limit-used))
			if err != nil {
				return nil, err
			}
			if block.NativeCoverage == nil || block.NativeCoverage.WindowStart != ref.Number || block.NativeCoverage.WindowEnd != ref.Number {
				return nil, ErrCommittedReceiptLimit
			}
			if block.NativeCoverage.RequireWholeBlockEvents() != nil {
				return nil, ErrCommittedReceiptLimit
			}
			receipts = qualified
		}
		raw, err := json.Marshal(struct {
			Block    domain.BlockRef
			Receipts []Receipt
		}{ref, receipts})
		if err != nil {
			return nil, err
		}
		if uint64(len(raw)) > limit-used {
			return nil, ErrCommittedReceiptLimit
		}
		used += uint64(len(raw))
		facts, err := decodeBlockFacts(ctx, ref, receipts, a.Chain.Pools, version)
		if err != nil {
			return nil, err
		}
		blocks = append(blocks, facts)
		groups = append(groups, receipts)
		previous = ref
	}
	logs := qualifiedLogStream(groups...)
	if err := verifyPairReserveEvents(ctx, logs, child); err != nil {
		return nil, err
	}
	if err := verifyV3PriceEvents(ctx, logs, child); err != nil {
		return nil, err
	}
	if err := verifyLFJActiveBin(ctx, logs, child); err != nil {
		return nil, err
	}
	if err := a.verifySingletonSnapshots(ctx, blocks, groups, child, true); err != nil {
		return nil, err
	}
	if err := attachNativeV3ReceiptWitness(ctx, blocks, groups, child); err != nil {
		return nil, err
	}
	if err := VerifyNativePoolTransitions(a.Chain, parent.Pools, child, blocks); err != nil {
		return nil, err
	}
	if len(parent.Pools) != len(child) {
		return nil, errors.New("INGEST_TAIL_POOL_SCOPE_CHANGED")
	}
	for i, pool := range parent.Pools {
		if pool.PoolID != child[i].PoolID || pool.AdapterVersion != child[i].AdapterVersion {
			return nil, errors.New("INGEST_TAIL_POOL_SCOPE_CHANGED")
		}
	}
	if err := verifyTridentReserveEvents(blocks, child); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if slices.ContainsFunc(child, domain.SingletonFactPool) {
		version += domain.FullSingletonJournalDecoderSuffix
	}
	return &RecoveryWindow{Bytes: used, Blocks: blocks, DecoderVersion: version}, nil
}
