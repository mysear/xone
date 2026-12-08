package evm

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type v3ParentTransition struct {
	before, after        *domain.V3State
	price                domain.Amount
	tick                 int32
	liquidity            *big.Int
	positions            map[int32]*domain.V3TickLiquidity
	checkOracle          bool
	oracleHeadMayChange  bool
	oracleTicksMayChange bool
}

// VerifyNativePoolTransitions checks observations linked by a complete native
// receipt window. The caller supplies the snapshot immediately before it.
func VerifyNativePoolTransitions(chain config.Chain, parent, child []domain.Pool, blocks []domain.FactBlock) error {
	if chain.BlockIntegrity != ChainNativeCommitmentsV2 || len(parent) == 0 || len(blocks) == 0 {
		return nil
	}
	decoder := SwapJournalDecoder(chain, child)
	if chain.Key == "evm:43114" {
		decoder = AvalancheSettlementSwapDecoder(chain)
	} else {
		if err := verifyNativeV2Window(chain, parent, child, blocks); err != nil {
			return err
		}
	}
	decoder, _ = domain.SplitTridentSwapDecoder(decoder)
	return verifyNativeV3ParentTransitions(decoder, parent, child, blocks)
}

func verifyNativeV3ParentTransitions(decoder string, parent, child []domain.Pool, blocks []domain.FactBlock) error {
	before := make(map[string]*domain.V3State)
	for _, pool := range parent {
		if domain.NativeV3JournalPool(decoder, pool) {
			before[pool.PoolID] = pool.ConcentratedCore()
		}
	}
	if len(before) == 0 {
		return nil
	}
	states := make(map[string]*v3ParentTransition)
	for _, pool := range child {
		parent := before[pool.PoolID]
		if parent == nil || !domain.NativeV3JournalPool(decoder, pool) {
			continue
		}
		core := pool.ConcentratedCore()
		if core == nil || parent.TickSpacing != core.TickSpacing {
			return errors.New("V3_PARENT_TICK_SPACING_MISMATCH")
		}
		liquidity := parent.Liquidity.Big()
		if liquidity == nil {
			return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
		}
		states[pool.PoolID] = &v3ParentTransition{
			before: parent, after: core, price: parent.SqrtPriceX96, tick: parent.Tick, liquidity: liquidity,
			checkOracle: pool.Protocol == "uniswap-v3" || pool.Protocol == "pancake-v3",
		}
	}
	if len(states) == 0 {
		return nil
	}
	for _, block := range blocks {
		lastSwap := make(map[string]uint64)
		for _, swap := range block.Swaps {
			state := states[swap.PoolID]
			if state == nil {
				continue
			}
			end := swap.Concentrated
			if end == nil {
				return errors.New("V3_NATIVE_SWAP_STATE_REQUIRED")
			}
			liquidity := end.Liquidity.Big()
			if liquidity == nil {
				return errors.New("V3_NATIVE_SWAP_STATE_REQUIRED")
			}
			if end.Tick != state.tick {
				state.oracleHeadMayChange = true
				state.oracleTicksMayChange = true
			}
			state.price, state.tick, state.liquidity = end.SqrtPriceX96, end.Tick, liquidity
			lastSwap[swap.PoolID] = swap.LogIndex
		}
		for _, event := range block.Liquidity {
			state := states[event.PoolID]
			if state == nil {
				continue
			}
			if event.Initialization != nil {
				return errors.New("FACT_CL_INITIALIZATION_ORDER")
			}
			if event.Concentrated == nil {
				// A retained position event without its original range or delta
				// cannot establish that this pool's oracle was untouched.
				if event.Kind == "MINT" || event.Kind == "BURN" {
					state.oracleHeadMayChange = true
					state.oracleTicksMayChange = true
				}
				continue
			}
			last, swapped := lastSwap[event.PoolID]
			if err := state.applyPosition(event, !swapped || event.LogIndex > last); err != nil {
				return err
			}
		}
	}
	for _, pool := range child {
		if state := states[pool.PoolID]; state != nil {
			if err := state.verify(); err != nil {
				return err
			}
		}
	}
	return nil
}

func (s *v3ParentTransition) applyPosition(event domain.LiquidityFact, afterLastSwap bool) error {
	change := event.Concentrated
	delta := change.Liquidity.Big()
	if delta == nil || delta.Sign() < 0 {
		return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
	}
	if delta.Sign() == 0 {
		return nil
	}
	if event.Kind == "BURN" {
		delta.Neg(delta)
	}
	for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
		value := s.positions[tick]
		if value == nil {
			if !s.before.CoversPositionTick(tick) || !s.after.CoversPositionTick(tick) {
				continue
			}
			var err error
			value, err = s.before.PositionTickLiquidity(tick)
			if err != nil {
				return err
			}
			if s.positions == nil {
				s.positions = make(map[int32]*domain.V3TickLiquidity)
			}
			s.positions[tick] = value
		}
		if !value.Apply(delta, side == 1) {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_WIDTH")
		}
	}
	inRange := change.TickLower <= s.tick && s.tick < change.TickUpper
	// If any swap changed tick, the head is already marked as writable.
	// Otherwise this tick is valid for every position event in the block.
	s.oracleHeadMayChange = s.oracleHeadMayChange || inRange
	if afterLastSwap && inRange {
		s.liquidity.Add(s.liquidity, delta)
		if s.liquidity.Sign() < 0 || s.liquidity.BitLen() > 128 {
			return errors.New("V3_PARENT_LIQUIDITY_WIDTH")
		}
	}
	return nil
}

func (s *v3ParentTransition) verifyOracle() error {
	before, after := s.before.Oracle, s.after.Oracle
	if !s.checkOracle || before == nil || after == nil {
		return nil
	}
	// The permissionless growth call can raise the target cardinality even
	// when no swap or position update took place in this window.
	if after.ObservationCardinalityNext < before.ObservationCardinalityNext {
		return errors.New("V3_PARENT_ORACLE_CARDINALITY_NEXT_MISMATCH")
	}
	if !s.oracleHeadMayChange && (before.ObservationIndex != after.ObservationIndex ||
		before.ObservationCardinality != after.ObservationCardinality || before.LatestObservation != after.LatestObservation) {
		return errors.New("V3_PARENT_ORACLE_HEAD_MISMATCH")
	}
	if s.oracleTicksMayChange {
		return nil
	}
	left, right := before.Ticks, after.Ticks
	for len(left) > 0 && len(right) > 0 {
		switch {
		case left[0].Tick < right[0].Tick:
			left = left[1:]
		case right[0].Tick < left[0].Tick:
			right = right[1:]
		default:
			if s.positions[left[0].Tick] == nil && left[0] != right[0] {
				return errors.New("V3_PARENT_ORACLE_TICK_MISMATCH")
			}
			left, right = left[1:], right[1:]
		}
	}
	return nil
}

func (s *v3ParentTransition) verify() error {
	if s.after.Tick != s.tick || s.after.SqrtPriceX96 != s.price {
		return errors.New("V3_PARENT_PRICE_MISMATCH")
	}
	if s.after.Liquidity.String() != s.liquidity.String() {
		return errors.New("V3_PARENT_LIQUIDITY_MISMATCH")
	}
	for tick, value := range s.positions {
		matches, err := value.Matches(s.after, tick)
		if err != nil {
			return err
		}
		if !matches {
			return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
		}
	}
	// A swap moves the bitmap window, but changes no tick's gross or net.
	// Compare unchanged rows only where both snapshots prove the word.
	left, right := s.before.Ticks, s.after.Ticks
	for len(left) > 0 || len(right) > 0 {
		switch {
		case len(right) == 0 || len(left) > 0 && left[0].Tick < right[0].Tick:
			tick := left[0].Tick
			if s.positions[tick] == nil && s.after.CoversPositionTick(tick) {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			left = left[1:]
		case len(left) == 0 || right[0].Tick < left[0].Tick:
			tick := right[0].Tick
			if s.positions[tick] == nil && s.before.CoversPositionTick(tick) {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			right = right[1:]
		default:
			if s.positions[left[0].Tick] == nil && left[0] != right[0] {
				return errors.New("V3_PARENT_TICK_LIQUIDITY_MISMATCH")
			}
			left, right = left[1:], right[1:]
		}
	}
	return s.verifyOracle()
}
