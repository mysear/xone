package evm

import (
	"context"
	"errors"
	"math/big"
	"slices"
	"sort"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type singletonReceiptEvent struct {
	log   uint64
	swap  *domain.SwapFact
	event *domain.LiquidityFact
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

func singletonPosition(event *domain.LiquidityFact) *domain.SingletonPositionChange {
	if event.V4Position != nil {
		return event.V4Position
	}
	return event.InfinityCLPosition
}

// replaySingletonFacts compares only state established by the receipts. For
// existing pools, a swap that crosses ticks supplies a new liquidity anchor.
func replaySingletonFacts(ctx context.Context, blocks []domain.FactBlock, snapshots map[string]*domain.SingletonCLState) error {
	streams := make(map[string][]singletonReceiptEvent)
	for _, block := range blocks {
		events := make([]singletonReceiptEvent, 0)
		for i := range block.Swaps {
			swap := &block.Swaps[i]
			if domain.ValidSingletonHistoryPoolID(swap.PoolID) && swap.Concentrated != nil {
				events = append(events, singletonReceiptEvent{log: swap.LogIndex, swap: swap})
			}
		}
		for i := range block.Liquidity {
			event := &block.Liquidity[i]
			if domain.ValidSingletonHistoryPoolID(event.PoolID) && (event.Initialization != nil || singletonPosition(event) != nil) {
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
		if err := replaySingletonPool(ctx, stream, snapshots[pool]); err != nil {
			return err
		}
	}
	return ctx.Err()
}

func replaySingletonPool(ctx context.Context, stream []singletonReceiptEvent, snapshot *domain.SingletonCLState) error {
	var state *domain.ConcentratedSwapState
	var ticks *singletonTickDeltas
	var positions map[singletonPositionKey]*big.Int
	var covered *domain.V3State
	var boundaries map[int32]*domain.V3TickLiquidity
	for i, row := range stream {
		if err := ctx.Err(); err != nil {
			return err
		}
		if swap := row.swap; swap != nil {
			if err := checkSingletonSwap(state, swap, ticks); err != nil {
				return err
			}
			next := *swap.Concentrated
			state = &next
			continue
		}
		if initial := row.event.Initialization; initial != nil {
			if i != 0 {
				return errors.New("SINGLETON_INITIALIZATION_ORDER")
			}
			var endpoints []int32
			for _, later := range stream[1:] {
				if err := ctx.Err(); err != nil {
					return err
				}
				if later.event != nil {
					if position := singletonPosition(later.event); position != nil {
						endpoints = append(endpoints, position.TickLower, position.TickUpper)
					}
				}
			}
			slices.Sort(endpoints)
			endpoints = slices.Compact(endpoints)
			ticks = &singletonTickDeltas{ticks: endpoints, sums: make([]big.Int, len(endpoints)+1)}
			positions = make(map[singletonPositionKey]*big.Int)
			if snapshot != nil {
				core := &snapshot.Core
				covered = &domain.V3State{TickSpacing: core.TickSpacing, TickWords: core.TickWords, Ticks: core.Ticks}
				boundaries = make(map[int32]*domain.V3TickLiquidity)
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
		if ticks != nil {
			key := singletonPositionKey{change.Owner, change.Salt, change.TickLower, change.TickUpper}
			if positions[key] == nil {
				positions[key] = new(big.Int)
			}
			balance := positions[key]
			balance.Add(balance, delta)
			if balance.Sign() < 0 || balance.BitLen() > 128 {
				return errors.New("SINGLETON_POSITION_LIQUIDITY")
			}
			ticks.add(change.TickLower, delta)
			ticks.add(change.TickUpper, new(big.Int).Neg(delta))
		}
		if covered != nil {
			for side, tick := range [2]int32{change.TickLower, change.TickUpper} {
				if !covered.CoversPositionTick(tick) {
					continue
				}
				if boundaries[tick] == nil {
					boundaries[tick] = new(domain.V3TickLiquidity)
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
			state.Liquidity = domain.Amount(active.String())
		}
	}
	if state != nil && snapshot != nil {
		core := &snapshot.Core
		if core.SqrtPriceX96 != state.SqrtPriceX96 || core.Tick != state.Tick || core.Liquidity != state.Liquidity {
			return errors.New("SINGLETON_SNAPSHOT_RECEIPT_MISMATCH")
		}
	}
	if covered != nil {
		for _, row := range covered.Ticks {
			if boundaries[row.Tick] == nil {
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

func checkSingletonSwap(previous *domain.ConcentratedSwapState, swap *domain.SwapFact, ticks *singletonTickDeltas) error {
	if previous == nil {
		return nil
	}
	next := swap.Concentrated
	direction := next.SqrtPriceX96.Big().Cmp(previous.SqrtPriceX96.Big())
	if direction > 0 && (swap.Amount0In != "0" || swap.Amount1Out != "0") ||
		direction < 0 && (swap.Amount1In != "0" || swap.Amount0Out != "0") {
		return errors.New("SINGLETON_SWAP_PRICE_DIRECTION")
	}
	if ticks != nil {
		if ticks.active(next.Tick).Cmp(next.Liquidity.Big()) != 0 {
			return errors.New("SINGLETON_SWAP_ACTIVE_LIQUIDITY")
		}
	} else if previous.Tick == next.Tick && previous.Liquidity != next.Liquidity {
		return errors.New("SINGLETON_SWAP_ACTIVE_LIQUIDITY")
	}
	return nil
}

func (a *Adapter) verifySingletonSnapshots(ctx context.Context, blocks []domain.FactBlock, receipts [][]Receipt, pools []domain.Pool) error {
	if len(blocks) != len(receipts) {
		return errors.New("SINGLETON_RECEIPT_RANGE")
	}
	scope := make(map[string]*domain.SingletonCLState)
	for i := range pools {
		pool := &pools[i]
		if pool.SingletonCL != nil && (pool.Protocol == "uniswap-v4" || pool.Protocol == "pancake-infinity-cl") {
			scope[pool.PoolID] = pool.SingletonCL
		}
	}
	if len(scope) == 0 {
		return nil
	}
	covered := slices.DeleteFunc(slices.Clone(a.Chain.Pools), func(pool config.PoolConfig) bool {
		return scope[pool.ID] == nil
	})
	window := make([]domain.FactBlock, len(blocks))
	for i, block := range blocks {
		window[i].Block = block.Block
		if err := decodeSingletonHistory(ctx, &window[i], receipts[i], covered, 2, true); err != nil {
			return err
		}
	}
	return replaySingletonFacts(ctx, window, scope)
}
