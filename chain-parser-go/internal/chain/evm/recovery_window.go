package evm

import (
	"context"
	"encoding/json"
	"errors"

	"xone/chain-parser-go/internal/domain"
)

// VerifyRecoveryWindow reconciles the previously committed pool state with
// a full current read. The caller has pinned every intermediate block to the
// terminal hash. Never request prior account state or read the terminal block
// twice. Byte accounting uses the normalized block reference and receipts
// actually consumed, not the HTTP envelope or the complete account image.
func (a *Adapter) VerifyRecoveryWindow(ctx context.Context, parent domain.Snapshot,
	head domain.BlockRef, child []domain.Pool, terminal []Receipt,
	tail map[uint64]domain.BlockRef, limit uint64) (uint64, error) {
	base := parent.Reference.Block
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || base.ChainKey != a.Chain.Key || head.ChainKey != a.Chain.Key ||
		head.Number <= base.Number || head.Number-base.Number != uint64(len(tail)) || tail[head.Number] != head {
		return 0, ErrCommittedReceiptAnchor
	}
	var used uint64
	var groups [][]Receipt
	var blocks []domain.FactBlock
	version := swapDecoderVersion(a.Chain) + domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
	for previous := base; previous.Number < head.Number; {
		if err := ctx.Err(); err != nil {
			return 0, err
		}
		ref := tail[previous.Number+1]
		if !ref.Extends(previous) || ref.Hash == "" {
			return 0, ErrCommittedReceiptAnchor
		}
		receipts := terminal
		if ref != head {
			block, qualified, err := a.ReadCommittedReceipts(ctx, ref, int(limit-used))
			if err != nil {
				return 0, err
			}
			if block.NativeCoverage == nil || block.NativeCoverage.WindowStart != ref.Number || block.NativeCoverage.WindowEnd != ref.Number {
				return 0, ErrCommittedReceiptLimit
			}
			if block.NativeCoverage.RequireWholeBlockEvents() != nil {
				return 0, ErrCommittedReceiptLimit
			}
			receipts = qualified
		}
		raw, err := json.Marshal(struct {
			Block    domain.BlockRef
			Receipts []Receipt
		}{ref, receipts})
		if err != nil {
			return 0, err
		}
		if uint64(len(raw)) > limit-used {
			return 0, ErrCommittedReceiptLimit
		}
		used += uint64(len(raw))
		facts, err := decodeBlockFacts(ctx, ref, receipts, a.Chain.Pools, version)
		if err != nil {
			return 0, err
		}
		blocks = append(blocks, facts)
		groups = append(groups, receipts)
		previous = ref
	}
	logs := qualifiedLogStream(groups...)
	if err := verifyPairReserveEvents(ctx, logs, child); err != nil {
		return 0, err
	}
	if err := verifyV3PriceEvents(ctx, logs, child); err != nil {
		return 0, err
	}
	if err := verifyLFJActiveBin(ctx, logs, child); err != nil {
		return 0, err
	}
	if err := a.verifySingletonSnapshots(ctx, blocks, groups, child, true); err != nil {
		return 0, err
	}
	if err := attachNativeV3ReceiptWitness(ctx, blocks, groups, child); err != nil {
		return 0, err
	}
	if err := VerifyNativePoolTransitions(a.Chain, parent.Pools, child, blocks); err != nil {
		return 0, err
	}
	if len(parent.Pools) != len(child) {
		return 0, errors.New("INGEST_TAIL_POOL_SCOPE_CHANGED")
	}
	for i, pool := range parent.Pools {
		if pool.PoolID != child[i].PoolID || pool.AdapterVersion != child[i].AdapterVersion {
			return 0, errors.New("INGEST_TAIL_POOL_SCOPE_CHANGED")
		}
	}
	return used, ctx.Err()
}
