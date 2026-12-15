package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

// ValidateRecoveryTransition checks a pinned receipt window against the last
// committed parent before an independent head read becomes a new baseline.
// No intermediate block is published and the recovery does not advance the
// journal or fill an existing history gap.
func ValidateRecoveryTransition(parent domain.Snapshot, head domain.BlockRef, pools []domain.Pool, blocks []domain.FactBlock, decoder string) error {
	child := domain.Snapshot{Reference: domain.SnapshotRef{Block: head}, Pools: pools}
	return validateLiquidityTransition(parent, child, blocks, decoder)
}

// For pools without a swap in the interval, the committed parent supplies
// both the price and the initial active liquidity for position changes.
func validateLiquidityTransition(parent, child domain.Snapshot, blocks []domain.FactBlock, decoder string) error {
	if err := validateV2ParentTransitions(parent, child, blocks, decoder); err != nil {
		return err
	}
	if err := domain.ValidateSingletonParentTransition(decoder, blocks, parent.Pools, child.Pools); err != nil {
		return err
	}
	if err := validateSwapCrossings(parent, child, blocks); err != nil {
		return err
	}
	hasPositions := false
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			hasPositions = hasPositions || event.Concentrated != nil || event.Initialization != nil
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
		for _, event := range block.Liquidity {
			if event.Initialization != nil {
				swapped[event.PoolID] = true
			}
		}
	}
	before := make(map[string]*domain.V3State)
	after := make(map[string]*domain.V3State)
	for _, pool := range parent.Pools {
		if core := pool.ConcentratedCore(); core != nil {
			before[pool.PoolID] = core
		}
	}
	for _, pool := range child.Pools {
		if core := pool.ConcentratedCore(); core != nil {
			after[pool.PoolID] = core
		}
	}
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			if event.Initialization != nil && before[event.PoolID] != nil {
				return errors.New("FACT_CL_INITIALIZATION_ORDER")
			}
		}
	}
	active := make(map[string]*big.Int)
	type boundaryKey struct {
		pool string
		tick int32
	}
	boundaries := make(map[boundaryKey]*domain.V3TickLiquidity)
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			change, core := event.Concentrated, before[event.PoolID]
			if change == nil || core == nil {
				continue
			}
			delta := change.Liquidity.Big()
			if event.Kind == "BURN" {
				delta.Neg(delta)
			}
			if next := after[event.PoolID]; next != nil {
				if core.TickSpacing != next.TickSpacing {
					return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
				}
				for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
					key := boundaryKey{event.PoolID, tick}
					value, exists := boundaries[key]
					if !exists {
						if !core.CoversPositionTick(tick) || !next.CoversPositionTick(tick) {
							continue
						}
						var err error
						value, err = core.PositionTickLiquidity(tick)
						if err != nil {
							return err
						}
						boundaries[key] = value
					}
					if !value.Apply(delta, side == 1) {
						return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
					}
				}
			}
			if swapped[event.PoolID] {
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
			value.Add(value, delta)
			if value.Sign() < 0 || value.BitLen() > 128 {
				return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
			}
		}
	}
	for key, value := range boundaries {
		matches, err := value.Matches(after[key.pool], key.tick)
		if err != nil {
			return err
		}
		if !matches {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
		}
	}
	for _, pool := range child.Pools {
		if value := active[pool.PoolID]; value != nil {
			core, prior := pool.ConcentratedCore(), before[pool.PoolID]
			if core == nil || core.Tick != prior.Tick || core.SqrtPriceX96 != prior.SqrtPriceX96 ||
				core.Liquidity != domain.Amount(value.String()) {
				return errors.New("V3_PARENT_LIQUIDITY_MISMATCH")
			}
		}
	}
	return nil
}
