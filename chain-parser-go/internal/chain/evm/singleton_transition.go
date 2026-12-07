package evm

import (
	"context"
	"errors"
	"slices"
	"sort"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func (a *Adapter) verifySingletonSnapshots(ctx context.Context, blocks []domain.FactBlock, receipts [][]Receipt, pools []domain.Pool, publishFacts bool) error {
	if len(blocks) != len(receipts) {
		return errors.New("SINGLETON_RECEIPT_RANGE")
	}
	scope := make(map[string]*domain.SingletonCLState)
	for i := range pools {
		pool := &pools[i]
		if domain.SingletonFactPool(*pool) {
			scope[pool.PoolID] = pool.SingletonCL
		}
	}
	if len(scope) == 0 {
		return nil
	}
	covered := slices.DeleteFunc(slices.Clone(a.Chain.Pools), func(pool config.PoolConfig) bool {
		return scope[pool.ID] == nil || !singletonHistoryPool(pool)
	})
	if len(covered) != len(scope) {
		return errors.New("SINGLETON_RECEIPT_SCOPE")
	}
	window := make([]domain.FactBlock, len(blocks))
	for i, block := range blocks {
		window[i].Block = block.Block
		if err := decodeSingletonHistory(ctx, &window[i], receipts[i], covered, 2, true); err != nil {
			return err
		}
	}
	if err := domain.VerifySingletonFactTransitions(ctx, window, scope); err != nil {
		return err
	}
	if publishFacts {
		for i, verified := range window {
			block := &blocks[i]
			block.Swaps = append(block.Swaps, verified.Swaps...)
			block.Liquidity = append(block.Liquidity, verified.Liquidity...)
			sort.Slice(block.Swaps, func(i, j int) bool { return block.Swaps[i].LogIndex < block.Swaps[j].LogIndex })
			sort.Slice(block.Liquidity, func(i, j int) bool { return block.Liquidity[i].LogIndex < block.Liquidity[j].LogIndex })
		}
	}
	return nil
}
