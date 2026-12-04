package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

// For pools without a swap in the interval, the committed parent supplies
// both the price and the initial active liquidity for position changes.
func validateLiquidityTransition(parent, child domain.Snapshot, blocks []domain.FactBlock) error {
	hasPositions := false
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			hasPositions = hasPositions || event.Concentrated != nil
		}
	}
	if !hasPositions {
		return nil
	}
	swapped := make(map[string]bool)
	for _, block := range blocks {
		for _, swap := range block.Swaps {
			swapped[swap.PoolID] = true
		}
	}
	before := make(map[string]*domain.V3State)
	for _, pool := range parent.Pools {
		if core := concentratedCore(pool); core != nil && !swapped[pool.PoolID] {
			before[pool.PoolID] = core
		}
	}
	active := make(map[string]*big.Int)
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			change, core := event.Concentrated, before[event.PoolID]
			if change == nil || core == nil {
				continue
			}
			value := active[event.PoolID]
			if value == nil {
				value = core.Liquidity.Big()
				active[event.PoolID] = value
			}
			if core.Tick < change.TickLower || core.Tick >= change.TickUpper {
				continue
			}
			delta := change.Liquidity.Big()
			if event.Kind == "MINT" {
				value.Add(value, delta)
			} else {
				value.Sub(value, delta)
			}
			if value.Sign() < 0 || value.BitLen() > 128 {
				return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
			}
		}
	}
	for _, pool := range child.Pools {
		if value := active[pool.PoolID]; value != nil {
			core, prior := concentratedCore(pool), before[pool.PoolID]
			if core == nil || core.Tick != prior.Tick || core.SqrtPriceX96 != prior.SqrtPriceX96 ||
				core.Liquidity != domain.Amount(value.String()) {
				return errors.New("V3_PARENT_LIQUIDITY_MISMATCH")
			}
		}
	}
	return nil
}

func concentratedCore(pool domain.Pool) *domain.V3State {
	switch {
	case pool.PancakeBscLm != nil:
		return pool.PancakeBscLm.Ledger.Core
	case pool.PancakeLm != nil:
		return pool.PancakeLm.Core
	case pool.SlipstreamContext != nil:
		return pool.SlipstreamContext.Core
	default:
		return pool.V3
	}
}
