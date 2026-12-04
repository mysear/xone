package evm

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

	"xone/chain-parser-go/internal/domain"
)

// ReadSettlement reads complete execution facts for the next Avalanche window
// and attaches pool state at the execution block committed by its state root.
func (a *Adapter) ReadSettlement(ctx context.Context, start uint64, head domain.BlockRef) (domain.BlockRef, []domain.Pool, *domain.FactBatch, error) {
	var empty domain.BlockRef
	if a.Chain.Key != "evm:43114" || a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || head.ChainKey != a.Chain.Key || start > head.Number {
		return empty, nil, nil, errors.New("SAE_SETTLEMENT_SCOPE")
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	b, err := a.Block(ctx, fmt.Sprintf("0x%x", start))
	if err != nil {
		return empty, nil, nil, err
	}
	b, receipts, err := a.ReadQualifiedReceipts(ctx, b, false)
	if err != nil {
		return empty, nil, nil, err
	}
	coverage := b.NativeCoverage
	if err = coverage.RequireWholeBlockEvents(); err != nil {
		return empty, nil, nil, err
	}
	if coverage.WindowStart != start || coverage.WindowEnd > head.Number || coverage.StateAnchor == nil {
		return empty, nil, nil, errors.New("SAE_SETTLEMENT_WINDOW_BOUNDARY")
	}
	blocks := make([]domain.FactBlock, 0, coverage.WindowEnd-start+1)
	version := AvalancheSettlementSwapDecoder(a.Chain)
	readVersion := withLiquidityDecoders(a.Chain, version)
	stateBlock := b
	appendFacts := func(block RawBlock, receipts []Receipt) error {
		ref, err := blockReference(a.Chain.Key, block)
		if err != nil {
			return err
		}
		facts, err := decodeBlockFacts(ctx, ref, receipts, a.Chain.Pools, readVersion)
		if err != nil {
			return err
		}
		blocks = append(blocks, facts)
		return nil
	}
	if proof := coverage.Evidence.SAE; proof != nil {
		for _, member := range proof.Window {
			var block RawBlock
			if err = json.Unmarshal(member.Header, &block); err != nil {
				return empty, nil, nil, err
			}
			if err = appendFacts(block, member.Receipts); err != nil {
				return empty, nil, nil, err
			}
			stateBlock = block
		}
	} else if err = appendFacts(b, receipts); err != nil {
		return empty, nil, nil, err
	}
	if len(blocks) == 0 || blocks[0].Block.Number != start {
		return empty, nil, nil, errors.New("SAE_SETTLEMENT_WINDOW_BOUNDARY")
	}
	tip := blocks[len(blocks)-1].Block
	if tip.Number != coverage.StateAnchor.Height || tip.Hash != coverage.StateAnchor.BlockHash || tip.Number == head.Number && tip != head {
		return empty, nil, nil, errors.New("SAE_SETTLEMENT_ANCHOR_MISMATCH")
	}
	facts := SettlementFactBatch(version, blocks, []domain.BlockRef{})
	if err = facts.Validate("BLOCK_COMMIT", tip); err != nil {
		return empty, nil, nil, err
	}
	// The complete proof and independent witnesses already covered the state
	// block. Carry their session into state IO and the final canonical checks.
	stateBlock.NativeCoverage = coverage
	stateBlock.CurrentStateAnchor = coverage.StateAnchor
	stateBlock.nativeSession = b.nativeSession
	pools, err := a.readPoolsAt(ctx, stateBlock, tip)
	if err != nil {
		return empty, nil, nil, err
	}
	lastBins := make(map[string]uint32)
	for _, block := range facts.Blocks {
		for _, swap := range block.Swaps {
			if swap.LFJBinID != nil {
				lastBins[swap.PoolID] = *swap.LFJBinID
			}
		}
	}
	for _, pool := range pools {
		if bin, ok := lastBins[pool.PoolID]; ok &&
			(pool.Lfj == nil || domain.LfjField(pool.Lfj.Parameters, 232, 24) != uint64(bin)) {
			return empty, nil, nil, errors.New("LFJ_SWAP_ACTIVE_BIN_MISMATCH")
		}
	}
	if err = a.RecheckQualifiedBlock(ctx, stateBlock); err != nil {
		return empty, nil, nil, err
	}
	return tip, pools, facts, nil
}

func SettlementFactBatch(version string, blocks []domain.FactBlock, reverted []domain.BlockRef) *domain.FactBatch {
	return &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: projectLiquidityDecoders(version, blocks),
		Blocks: blocks, RevertedBlocks: reverted,
	}
}
