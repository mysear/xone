package domain

import (
	"context"
	"errors"
	"math/big"
	"slices"
	"sort"
)

type singletonReceiptEvent struct {
	log   uint64
	swap  *SwapFact
	event *LiquidityFact
}

type singletonPositionKey struct {
	owner, salt  string
	lower, upper int32
}

// The prefix sum of tick deltas gives active liquidity at any tick. Only a
// pool initialized inside the supplied receipt window starts with known ticks.
type singletonTickDeltas struct {
	ticks []int32
	sums  []big.Int
}

func (d *singletonTickDeltas) add(tick int32, delta *big.Int) {
	index, _ := slices.BinarySearch(d.ticks, tick)
	for i := index + 1; i < len(d.sums); i += i & -i {
		d.sums[i].Add(&d.sums[i], delta)
	}
}

func (d *singletonTickDeltas) active(tick int32) *big.Int {
	sum := new(big.Int)
	for i := sort.Search(len(d.ticks), func(i int) bool { return d.ticks[i] > tick }); i > 0; i -= i & -i {
		sum.Add(sum, &d.sums[i])
	}
	return sum
}

func singletonPosition(event *LiquidityFact) *SingletonPositionChange {
	if event.V4Position != nil {
		return event.V4Position
	}
	return event.InfinityCLPosition
}

// VerifySingletonFactTransitions compares only state established by the receipts. For
// existing pools, a swap that crosses ticks supplies a new liquidity anchor.
func VerifySingletonFactTransitions(ctx context.Context, blocks []FactBlock, snapshots map[string]*SingletonCLState) error {
	return verifySingletonFactTransitions(ctx, blocks, nil, snapshots, false)
}

// ValidateSingletonParentTransition checks both regular blocks and the
// replacement spans that the owner materializes during a reorg.
func ValidateSingletonParentTransition(version string, blocks []FactBlock, parent, child []Pool) error {
	_, revision := SplitSingletonJournalDecoder(version)
	if revision == 0 {
		return nil
	}
	snapshots := make(map[string]*SingletonCLState)
	for _, pool := range child {
		if SingletonFactPool(pool) {
			snapshots[pool.PoolID] = pool.SingletonCL
		}
	}
	parents := make(map[string]*SingletonCLState)
	for _, pool := range parent {
		if SingletonFactPool(pool) && snapshots[pool.PoolID] != nil {
			parents[pool.PoolID] = pool.SingletonCL
		}
	}
	if len(parents) == 0 {
		return nil
	}
	return verifySingletonFactTransitions(context.Background(), blocks, parents, snapshots, revision >= 2)
}

func verifySingletonFactTransitions(ctx context.Context, blocks []FactBlock, parents, snapshots map[string]*SingletonCLState, complete bool) error {
	streams := make(map[string][]singletonReceiptEvent)
	if complete {
		for pool := range parents {
			streams[pool] = nil
		}
	}
	for _, block := range blocks {
		events := make([]singletonReceiptEvent, 0)
		for i := range block.Swaps {
			swap := &block.Swaps[i]
			if ValidSingletonHistoryPoolID(swap.PoolID) && swap.Concentrated != nil {
				events = append(events, singletonReceiptEvent{log: swap.LogIndex, swap: swap})
			}
		}
		for i := range block.Liquidity {
			event := &block.Liquidity[i]
			if ValidSingletonHistoryPoolID(event.PoolID) && (event.Initialization != nil || singletonPosition(event) != nil) {
				events = append(events, singletonReceiptEvent{log: event.LogIndex, event: event})
			}
		}
		sort.Slice(events, func(i, j int) bool { return events[i].log < events[j].log })
		for _, event := range events {
			if err := ctx.Err(); err != nil {
				return err
			}
			if event.swap != nil {
				streams[event.swap.PoolID] = append(streams[event.swap.PoolID], event)
			} else {
				streams[event.event.PoolID] = append(streams[event.event.PoolID], event)
			}
		}
	}
	for pool, stream := range streams {
		if err := replaySingletonPool(ctx, stream, parents[pool], snapshots[pool]); err != nil {
			return err
		}
	}
	return ctx.Err()
}

func newSingletonTickDeltas(ctx context.Context, stream []singletonReceiptEvent, prior *V3State) (*singletonTickDeltas, error) {
	var endpoints []int32
	if prior != nil {
		for _, row := range prior.Ticks {
			endpoints = append(endpoints, row.Tick)
		}
	}
	for _, row := range stream {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if row.event != nil {
			if position := singletonPosition(row.event); position != nil {
				endpoints = append(endpoints, position.TickLower, position.TickUpper)
			}
		}
	}
	slices.Sort(endpoints)
	endpoints = slices.Compact(endpoints)
	ticks := &singletonTickDeltas{ticks: endpoints, sums: make([]big.Int, len(endpoints)+1)}
	if prior != nil {
		for _, row := range prior.Ticks {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			net, err := ParseLiquidityNet(row.LiquidityNet)
			if err != nil {
				return nil, err
			}
			ticks.add(row.Tick, net)
		}
	}
	return ticks, nil
}

func singletonCoreWindow(core *ConcentratedState) *V3State {
	return &V3State{TickSpacing: core.TickSpacing, TickWords: core.TickWords, Ticks: core.Ticks}
}

func replaySingletonPool(ctx context.Context, stream []singletonReceiptEvent, parent, snapshot *SingletonCLState) error {
	var state *ConcentratedSwapState
	var ticks *singletonTickDeltas
	var positions map[singletonPositionKey]*big.Int
	var prior, covered *V3State
	var boundaries map[int32]*V3TickLiquidity
	if parent != nil {
		core := &parent.Core
		if core.TickSpacing <= 0 || core.TickSpacing != snapshot.Core.TickSpacing {
			return errors.New("SINGLETON_PARENT_TICK_SPACING")
		}
		state = &ConcentratedSwapState{SqrtPriceX96: core.SqrtPriceX96, Tick: core.Tick, Liquidity: core.Liquidity}
		prior, covered = singletonCoreWindow(core), singletonCoreWindow(&snapshot.Core)
		if slices.ContainsFunc(stream, func(row singletonReceiptEvent) bool { return row.swap != nil }) {
			var err error
			ticks, err = newSingletonTickDeltas(ctx, stream, prior)
			if err != nil {
				return err
			}
		}
		boundaries = make(map[int32]*V3TickLiquidity)
	}
	for i, row := range stream {
		if err := ctx.Err(); err != nil {
			return err
		}
		if swap := row.swap; swap != nil {
			if err := checkSingletonSwap(state, swap, ticks, prior); err != nil {
				return err
			}
			next := *swap.Concentrated
			state = &next
			continue
		}
		if initial := row.event.Initialization; initial != nil {
			if i != 0 || parent != nil {
				return errors.New("SINGLETON_INITIALIZATION_ORDER")
			}
			upper, err := SqrtRatioAtTick(initial.Tick + 1)
			if err != nil || initial.SqrtPriceX96.Big().Cmp(upper) == 0 {
				return errors.New("SINGLETON_HISTORY_INITIALIZE_TICK")
			}
			ticks, err = newSingletonTickDeltas(ctx, stream[1:], nil)
			if err != nil {
				return err
			}
			positions = make(map[singletonPositionKey]*big.Int)
			if snapshot != nil {
				covered = singletonCoreWindow(&snapshot.Core)
				boundaries = make(map[int32]*V3TickLiquidity)
			}
			next := *initial
			state = &next
			continue
		}
		change := singletonPosition(row.event)
		delta, ok := new(big.Int).SetString(change.LiquidityDelta, 10)
		if !ok {
			return errors.New("SINGLETON_POSITION_DELTA")
		}
		if positions != nil {
			key := singletonPositionKey{change.Owner, change.Salt, change.TickLower, change.TickUpper}
			if positions[key] == nil {
				positions[key] = new(big.Int)
			}
			balance := positions[key]
			balance.Add(balance, delta)
			if balance.Sign() < 0 || balance.BitLen() > 128 {
				return errors.New("SINGLETON_POSITION_LIQUIDITY")
			}
		}
		if ticks != nil {
			ticks.add(change.TickLower, delta)
			ticks.add(change.TickUpper, new(big.Int).Neg(delta))
		}
		if covered != nil {
			for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
				if !covered.CoversPositionTick(tick) || prior != nil && !prior.CoversPositionTick(tick) {
					continue
				}
				if boundaries[tick] == nil {
					if prior == nil {
						boundaries[tick] = new(V3TickLiquidity)
					} else {
						var err error
						boundaries[tick], err = prior.PositionTickLiquidity(tick)
						if err != nil {
							return err
						}
					}
				}
				if !boundaries[tick].Apply(delta, side == 1) {
					return errors.New("SINGLETON_TICK_LIQUIDITY_WIDTH")
				}
			}
		}
		if state != nil && state.Tick >= change.TickLower && state.Tick < change.TickUpper {
			active := new(big.Int).Add(state.Liquidity.Big(), delta)
			if active.Sign() < 0 || active.BitLen() > 128 {
				return errors.New("SINGLETON_ACTIVE_LIQUIDITY")
			}
			state.Liquidity = Amount(active.String())
		}
	}
	if state != nil && snapshot != nil {
		core := &snapshot.Core
		if core.SqrtPriceX96 != state.SqrtPriceX96 || core.Tick != state.Tick || core.Liquidity != state.Liquidity {
			return errors.New("SINGLETON_SNAPSHOT_RECEIPT_MISMATCH")
		}
	}
	if covered != nil {
		if prior != nil && len(boundaries) == 0 && slices.Equal(prior.Ticks, covered.Ticks) {
			return ctx.Err()
		}
		if prior != nil {
			for _, row := range prior.Ticks {
				if covered.CoversPositionTick(row.Tick) && boundaries[row.Tick] == nil {
					rowValue, err := prior.PositionTickLiquidity(row.Tick)
					if err != nil {
						return err
					}
					boundaries[row.Tick] = rowValue
				}
			}
		}
		for _, row := range covered.Ticks {
			if (prior == nil || prior.CoversPositionTick(row.Tick)) && boundaries[row.Tick] == nil {
				return errors.New("SINGLETON_SNAPSHOT_TICK_MISMATCH")
			}
		}
		for tick, expected := range boundaries {
			matches, err := expected.Matches(covered, tick)
			if err != nil {
				return err
			}
			if !matches {
				return errors.New("SINGLETON_SNAPSHOT_TICK_MISMATCH")
			}
		}
	}
	return ctx.Err()
}

func checkSingletonSwap(previous *ConcentratedSwapState, swap *SwapFact, ticks *singletonTickDeltas, prior *V3State) error {
	in0, in1 := swap.Amount0In != "0", swap.Amount1In != "0"
	if in0 && in1 || swap.Amount0Out != "0" && !in1 || swap.Amount1Out != "0" && !in0 {
		return errors.New("SINGLETON_HISTORY_SWAP_DIRECTION")
	}
	for _, input := range []Amount{swap.Amount0In, swap.Amount1In} {
		n := input.Big()
		if n.BitLen() > 127 && (n.BitLen() != 128 || n.TrailingZeroBits() != 127) {
			return errors.New("SINGLETON_SWAP_AMOUNT_WIDTH")
		}
	}
	if swap.Amount0Out.Big().BitLen() > 127 || swap.Amount1Out.Big().BitLen() > 127 {
		return errors.New("SINGLETON_SWAP_AMOUNT_WIDTH")
	}
	if previous == nil {
		return nil
	}
	next := swap.Concentrated
	direction := next.SqrtPriceX96.Big().Cmp(previous.SqrtPriceX96.Big())
	if direction == 0 {
		direction = int(next.Tick - previous.Tick)
	}
	if direction > 0 && (swap.Amount0In != "0" || swap.Amount1Out != "0") ||
		direction < 0 && (swap.Amount1In != "0" || swap.Amount0Out != "0") {
		return errors.New("SINGLETON_SWAP_PRICE_DIRECTION")
	}
	if prior != nil && singletonCrossingCovered(prior, previous.Tick, next.Tick) {
		expected := ticks.active(next.Tick)
		expected.Sub(expected, ticks.active(previous.Tick)).Add(expected, previous.Liquidity.Big())
		if expected.Cmp(next.Liquidity.Big()) != 0 {
			return errors.New("SINGLETON_SWAP_CROSSING_LIQUIDITY_MISMATCH")
		}
	} else if prior == nil && ticks != nil {
		if ticks.active(next.Tick).Cmp(next.Liquidity.Big()) != 0 {
			return errors.New("SINGLETON_SWAP_ACTIVE_LIQUIDITY")
		}
	} else if previous.Tick == next.Tick && previous.Liquidity != next.Liquidity {
		return errors.New("SINGLETON_SWAP_ACTIVE_LIQUIDITY")
	}
	return nil
}

func singletonCrossingCovered(prior *V3State, before, after int32) bool {
	// Only spacing-aligned boundaries between the two ticks contribute.
	spacing := int64(prior.TickSpacing)
	first, last := min(int64(before), int64(after)), max(int64(before), int64(after))
	first -= (first%spacing + spacing) % spacing
	last -= (last%spacing + spacing) % spacing
	if first == last {
		return true
	}
	if len(prior.TickWords) == 0 {
		return false
	}
	lower := int64(prior.TickWords[0].WordPos) * 256 * spacing
	upper := (int64(prior.TickWords[len(prior.TickWords)-1].WordPos) + 1) * 256 * spacing
	return first+spacing >= lower && last < upper
}
