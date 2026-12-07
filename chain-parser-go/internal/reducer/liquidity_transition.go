package reducer

import (
	"errors"
	"math/big"
	"sort"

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
	active := make(map[string]*big.Int)
	type boundaryKey struct {
		pool string
		tick int32
	}
	type amounts struct{ gross, net *big.Int }
	boundaries := make(map[boundaryKey]amounts)
	netLimit := new(big.Int).Lsh(big.NewInt(1), 127)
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
						if !coversPositionTick(core, tick) || !coversPositionTick(next, tick) {
							continue
						}
						gross, net, err := positionTickAmounts(core, tick)
						if err != nil {
							return err
						}
						value = amounts{gross, net}
						boundaries[key] = value
					}
					value.gross.Add(value.gross, delta)
					if side == 0 {
						value.net.Add(value.net, delta)
					} else {
						value.net.Sub(value.net, delta)
					}
					if value.gross.Sign() < 0 || value.gross.BitLen() > 128 || value.net.CmpAbs(value.gross) > 0 {
						return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
					}
					if cmp := value.net.CmpAbs(netLimit); cmp > 0 || cmp == 0 && value.net.Sign() > 0 {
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
		gross, net, err := positionTickAmounts(after[key.pool], key.tick)
		if err != nil {
			return err
		}
		if value.gross.Cmp(gross) != 0 || value.net.Cmp(net) != 0 {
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

func coversPositionTick(state *domain.V3State, tick int32) bool {
	if state.TickSpacing <= 0 || tick%state.TickSpacing != 0 {
		return false
	}
	word := (tick / state.TickSpacing) >> 8
	i := sort.Search(len(state.TickWords), func(i int) bool { return state.TickWords[i].WordPos >= word })
	return i < len(state.TickWords) && state.TickWords[i].WordPos == word
}

func positionTickAmounts(state *domain.V3State, tick int32) (*big.Int, *big.Int, error) {
	i := sort.Search(len(state.Ticks), func(i int) bool { return state.Ticks[i].Tick >= tick })
	if i == len(state.Ticks) || state.Ticks[i].Tick != tick {
		return new(big.Int), new(big.Int), nil
	}
	row := state.Ticks[i]
	net, err := domain.ParseLiquidityNet(row.LiquidityNet)
	return row.LiquidityGross.Big(), net, err
}
