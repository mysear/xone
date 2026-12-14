package evm

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"iter"
	"slices"

	"xone/chain-parser-go/internal/domain"
)

// Replays the verified receipt order across blocks without copying receipts.
// Its ordinal keeps log positions distinct when a new block resets logIndex.
func qualifiedLogStream(blocks ...[]Receipt) iter.Seq2[uint64, Log] {
	return func(yield func(uint64, Log) bool) {
		var ordinal uint64
		for _, block := range blocks {
			for _, receipt := range block {
				for _, log := range receipt.Logs {
					if !yield(ordinal, log) {
						return
					}
					ordinal++
				}
			}
		}
	}
}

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
	var receiptGroups [][]Receipt
	version := AvalancheSettlementSwapDecoder(a.Chain)
	readVersion := withLiquidityDecoders(a.Chain, version) + domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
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
		receiptGroups = append(receiptGroups, receipts)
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
	// The complete proof and independent witnesses already covered the state
	// block. Carry their session into state IO and the final canonical checks.
	stateBlock.NativeCoverage = coverage
	stateBlock.CurrentStateAnchor = coverage.StateAnchor
	stateBlock.nativeSession = b.nativeSession
	stateBlock.nativeContext = b.nativeContext
	if coverage.Evidence.SAE != nil {
		if err = bindSAEWindowEndBody(&stateBlock, b.NativeBodyProof, coverage.saeWindowEndBody); err != nil {
			return empty, nil, nil, err
		}
	}
	pools, _, err := a.readPoolsAt(ctx, stateBlock, tip)
	if err != nil {
		return empty, nil, nil, err
	}
	logs := qualifiedLogStream(receiptGroups...)
	if err = verifyPairReserveEvents(ctx, logs, pools); err != nil {
		return empty, nil, nil, err
	}
	if err = verifyV3PriceEvents(ctx, logs, pools); err != nil {
		return empty, nil, nil, err
	}
	if err = verifyLFJActiveBin(ctx, logs, pools); err != nil {
		return empty, nil, nil, err
	}
	if err = a.verifySingletonSnapshots(ctx, blocks, receiptGroups, pools, true); err != nil {
		return empty, nil, nil, err
	}
	if err = attachNativeV3ReceiptWitness(ctx, blocks, receiptGroups, pools); err != nil {
		return empty, nil, nil, err
	}
	facts := SettlementFactBatch(version, blocks, []domain.BlockRef{}, pools)
	if err = facts.Validate("BLOCK_COMMIT", tip); err != nil {
		return empty, nil, nil, err
	}
	checked, err := a.recheckBlock(ctx, stateBlock)
	if err != nil {
		return empty, nil, nil, err
	}
	if !sameReceiptAnchor(stateBlock, checked) {
		return empty, nil, nil, errNativeAnchorReorged
	}
	if err := ctx.Err(); err != nil {
		return empty, nil, nil, err
	}
	recordNativeRPCBodySource(ctx, tip, checked.NativeBodyProof)
	return tip, pools, facts, nil
}

func bindSAEWindowEndBody(stateBlock *RawBlock, opening, terminal *ChainBlockBodyProof) error {
	if opening == nil || terminal == nil || !sameReceiptAnchor(terminal.Block, *stateBlock) {
		return errors.New("SAE_SETTLEMENT_TERMINAL_BODY")
	}
	// Retain the observed branch pins in the original read session. The final
	// body recheck uses the terminal execution member's own verified header.
	body := *terminal
	body.observedSettlement = opening.observedSettlement
	stateBlock.NativeBodyProof = &body
	return nil
}

func SettlementFactBatch(version string, blocks []domain.FactBlock, reverted []domain.BlockRef, pools []domain.Pool) *domain.FactBatch {
	fullCL := len(blocks) != 0 && slices.ContainsFunc(pools, func(pool domain.Pool) bool {
		return domain.NativeV3JournalPool(version, pool)
	})
	return &domain.FactBatch{
		SchemaVersion: 1, DecoderVersion: projectLiquidityDecoders(version, blocks, fullCL, slices.ContainsFunc(pools, domain.SingletonFactPool)),
		Blocks: blocks, RevertedBlocks: reverted,
	}
}
