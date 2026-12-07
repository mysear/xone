package reducer

import (
	"errors"
	"math/big"

	"xone/chain-parser-go/internal/domain"
)

// v3SwapReplay retains the parent bitmap's coverage. A swap that crosses
// outside it still supplies the next active-liquidity anchor.
type v3SwapReplay struct {
	parent    *domain.V3State
	spacing   int32
	first     int32
	width     int
	net       map[int]*big.Int
	tick      int32
	liquidity *big.Int
	price     *big.Int
	feePips   uint64
	bitmap    *v3ReplayBitmap
}

func newV3SwapReplay(parent *domain.V3State) *v3SwapReplay {
	replay := &v3SwapReplay{
		parent: parent, spacing: parent.TickSpacing, tick: parent.Tick, liquidity: parent.Liquidity.Big(),
	}
	if len(parent.TickWords) != 0 {
		replay.first = parent.TickWords[0].WordPos * 256
		replay.width = len(parent.TickWords) * 256
		replay.net = make(map[int]*big.Int)
	}
	return replay
}

func (r *v3SwapReplay) seedParentTicks() error {
	if r.parent == nil {
		return nil
	}
	for _, row := range r.parent.Ticks {
		net, err := domain.ParseLiquidityNet(row.LiquidityNet)
		if err != nil {
			return err
		}
		r.addNet(row.Tick, net)
	}
	r.parent = nil
	return nil
}

func (r *v3SwapReplay) compressed(tick int32) int32 {
	position := tick / r.spacing
	if tick%r.spacing < 0 {
		position--
	}
	return position
}

// A Fenwick tree keeps a covered crossing logarithmic even in dense words
// and tracks boundary updates from earlier position logs.
func (r *v3SwapReplay) addNet(tick int32, delta *big.Int) {
	if delta.Sign() == 0 {
		return
	}
	index := int(r.compressed(tick)-r.first) + 1
	for index > 0 && index <= r.width {
		if r.net[index] == nil {
			r.net[index] = new(big.Int)
		}
		r.net[index].Add(r.net[index], delta)
		index += index & -index
	}
}

func (r *v3SwapReplay) prefix(count int) *big.Int {
	sum := new(big.Int)
	for count > 0 {
		if state := r.net[count]; state != nil {
			sum.Add(sum, state)
		}
		count -= count & -count
	}
	return sum
}

func (r *v3SwapReplay) applySwap(fact domain.SwapFact) error {
	swap := fact.Concentrated
	start, end := r.compressed(r.tick), r.compressed(swap.Tick)
	low, high := min(start, end), max(start, end)
	liquidity := swap.Liquidity.Big()
	// When ticks differ, only the spacing-aligned boundaries in (low, high]
	// contribute. A step within the same spacing bucket needs no bitmap.
	if low == high {
		if r.liquidity.Cmp(liquidity) != 0 {
			return errors.New("V3_SWAP_CROSSING_LIQUIDITY_MISMATCH")
		}
		if r.price != nil {
			if err := validateV3SwapStep(r.price, swap.SqrtPriceX96.Big(), r.liquidity, r.feePips, fact); err != nil {
				return err
			}
		}
	} else if low+1 >= r.first && high < r.first+int32(r.width) {
		if err := r.seedParentTicks(); err != nil {
			return err
		}
		delta := r.prefix(int(high-r.first) + 1)
		delta.Sub(delta, r.prefix(int(low-r.first)+1))
		if end < start {
			delta.Neg(delta)
		}
		if delta.Add(delta, r.liquidity).Cmp(liquidity) != 0 {
			return errors.New("V3_SWAP_CROSSING_LIQUIDITY_MISMATCH")
		}
		if r.bitmap != nil {
			if err := r.validateCrossingAmounts(fact); err != nil {
				return err
			}
		}
	}
	r.tick, r.liquidity = swap.Tick, liquidity
	if r.price != nil {
		r.price = swap.SqrtPriceX96.Big()
	}
	return nil
}

func (r *v3SwapReplay) applyPosition(event domain.LiquidityFact) error {
	if r.price != nil {
		if err := validateV3PositionAmounts(r.price, r.tick, event); err != nil {
			return err
		}
	}
	change := event.Concentrated
	delta := change.Liquidity.Big()
	if event.Kind == "BURN" {
		delta.Neg(delta)
	}
	if r.bitmap != nil {
		if err := r.bitmap.applyPosition(change.TickLower, delta, false); err != nil {
			return err
		}
		if err := r.bitmap.applyPosition(change.TickUpper, delta, true); err != nil {
			return err
		}
	}
	if change.TickLower <= r.tick && r.tick < change.TickUpper {
		r.liquidity.Add(r.liquidity, delta)
		if r.liquidity.Sign() < 0 || r.liquidity.BitLen() > 128 {
			return errors.New("V3_ACTIVE_LIQUIDITY_WIDTH")
		}
	}
	r.addNet(change.TickLower, delta)
	r.addNet(change.TickUpper, delta.Neg(delta))
	return nil
}

func originalV3ReceiptMath(pool domain.Pool) bool {
	return (pool.Protocol == "uniswap-v3" || pool.Protocol == "pancake-v3") &&
		pool.TokenBehavior == "standard" && pool.FeeDenominator == 1_000_000 && pool.FeeNumerator < pool.FeeDenominator
}

func initializedV3Replay(pool *domain.Pool, state *domain.ConcentratedSwapState) *v3SwapReplay {
	if pool == nil {
		return nil
	}
	core := pool.ConcentratedCore()
	if core == nil || core.TickSpacing <= 0 {
		return nil
	}
	// The Initialize log anchors the price and an empty bitmap.
	initial := &domain.V3State{Tick: state.Tick, Liquidity: "0", TickSpacing: core.TickSpacing}
	replay := newV3SwapReplay(initial)
	first, last := replay.compressed(domain.MinV3Tick)>>8, replay.compressed(domain.MaxV3Tick)>>8
	replay.first, replay.width = first*256, int(last-first+1)*256
	replay.net = make(map[int]*big.Int)
	if originalV3ReceiptMath(*pool) {
		replay.price, replay.feePips = state.SqrtPriceX96.Big(), pool.FeeNumerator
		replay.bitmap = newCoveredV3ReplayBitmap(initial, first, last)
	}
	return replay
}

func validateSwapCrossings(parent, child domain.Snapshot, blocks []domain.FactBlock) error {
	selected := make(map[string]*v3SwapReplay)
	openings := make(map[string]*domain.Pool)
	for _, block := range blocks {
		for _, swap := range block.Swaps {
			if swap.Concentrated != nil {
				selected[swap.PoolID] = nil
			}
		}
		for _, position := range block.Liquidity {
			if position.Concentrated != nil {
				selected[position.PoolID] = nil
			}
			if position.Initialization != nil {
				openings[position.PoolID] = nil
			}
		}
	}
	if len(selected) == 0 && len(openings) == 0 {
		return nil
	}
	for _, pool := range parent.Pools {
		delete(openings, pool.PoolID)
		if _, ok := selected[pool.PoolID]; !ok {
			continue
		}
		if core := pool.ConcentratedCore(); core != nil && core.TickSpacing > 0 {
			replay := newV3SwapReplay(core)
			if originalV3ReceiptMath(pool) {
				replay.price, replay.feePips = core.SqrtPriceX96.Big(), pool.FeeNumerator
				if replay.price != nil {
					replay.bitmap = newV3ReplayBitmap(core)
				}
			}
			selected[pool.PoolID] = replay
		}
	}
	if len(openings) > 0 {
		for i := range child.Pools {
			pool := &child.Pools[i]
			if _, ok := openings[pool.PoolID]; ok {
				openings[pool.PoolID] = pool
			}
		}
	}
	for _, block := range blocks {
		position := 0
		apply := func(event domain.LiquidityFact) error {
			if init := event.Initialization; init != nil {
				if replay := initializedV3Replay(openings[event.PoolID], init); replay != nil {
					selected[event.PoolID] = replay
					delete(openings, event.PoolID)
				}
				return nil
			}
			if replay := selected[event.PoolID]; replay != nil && event.Concentrated != nil {
				return replay.applyPosition(event)
			}
			return nil
		}
		for _, swap := range block.Swaps {
			for position < len(block.Liquidity) && block.Liquidity[position].LogIndex < swap.LogIndex {
				if err := apply(block.Liquidity[position]); err != nil {
					return err
				}
				position++
			}
			if replay := selected[swap.PoolID]; replay != nil {
				if swap.Concentrated == nil {
					// Older decoders can omit the price after a swap. Stop
					// using the previous price for later position events.
					delete(selected, swap.PoolID)
					continue
				}
				if err := replay.applySwap(swap); err != nil {
					return err
				}
			}
		}
		for ; position < len(block.Liquidity); position++ {
			if err := apply(block.Liquidity[position]); err != nil {
				return err
			}
		}
	}
	return nil
}
