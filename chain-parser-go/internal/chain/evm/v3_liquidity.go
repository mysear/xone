package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"strings"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func clLiquidityPool(chain string, pool config.PoolConfig, version string) bool {
	return swapFactPool(chain, pool, version) &&
		(uniswapV3FactPool(pool) || pancakeV3FactPool(pool) || slipstreamFactPool(chain, pool))
}

func decodeCLLiquidity(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string, positions, initialization bool) ([]domain.LiquidityFact, error) {
	scope := make(map[string]config.PoolConfig)
	for _, pool := range pools {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if clLiquidityPool(block.ChainKey, pool, version) {
			scope[pool.ID] = pool
		}
	}
	if len(scope) == 0 {
		return nil, ctx.Err()
	}
	var facts []domain.LiquidityFact
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			pool, ok := scope[strings.ToLower(log.Address)]
			if !ok || len(log.Topics) == 0 {
				continue
			}
			topic := strings.ToLower(log.Topics[0])
			isInit := initialization && topic == v3InitializeTopic
			if !isInit && (!positions || (topic != v3MintTopic && topic != v3BurnTopic)) {
				continue
			}
			tx, err := quantity(log.TxIndex)
			if err != nil {
				return nil, err
			}
			index, err := quantity(log.Index)
			if err != nil {
				return nil, err
			}
			fact := domain.LiquidityFact{
				EventID: domain.SwapEventID(block, tx, index), TxHash: strings.ToLower(receipt.TxHash),
				TxIndex: tx, LogIndex: index, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1,
				AmountUnit: domain.TokenAtomAmountUnit,
			}
			if isInit {
				if len(log.Topics) != 1 || !singletonHex(log.Data, 64) {
					return nil, errors.New("V3_PRICE_EVENT_ABI")
				}
				raw, err := hex.DecodeString(log.Data[2:])
				if err != nil {
					return nil, err
				}
				price, err := wordUint(raw[:32], 160)
				if err != nil {
					return nil, err
				}
				tick, err := wordInt(raw[32:], 24)
				if err != nil {
					return nil, err
				}
				fact.Kind, fact.Amount0, fact.Amount1 = "INITIALIZE", "0", "0"
				fact.Initialization = &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: int32(tick.Int64()), Liquidity: "0"}
				facts = append(facts, fact)
				continue
			}
			mint := topic == v3MintTopic
			bounds, data, liquidity, err := decodeV3LiquidityWords(log, mint)
			if err != nil {
				return nil, err
			}
			if !singletonHex(log.Topics[1], 32) || log.Topics[1][2:26] != strings.Repeat("0", 24) {
				return nil, errors.New("V3_LIQUIDITY_EVENT_OWNER")
			}
			fact.Kind = "BURN"
			fact.Concentrated = &domain.ConcentratedLiquidityChange{
				Owner: "0x" + strings.ToLower(log.Topics[1][26:]), TickLower: bounds[0],
				TickUpper: bounds[1], Liquidity: domain.Amount(liquidity.String()),
			}
			if mint {
				if hex.EncodeToString(data[:12]) != strings.Repeat("0", 24) {
					return nil, errors.New("V3_LIQUIDITY_EVENT_SENDER")
				}
				fact.Kind = "MINT"
				fact.Sender = "0x" + hex.EncodeToString(data[12:32])
			}
			fact.Amount0, err = domain.AmountFromBytes(data[len(data)-64 : len(data)-32])
			if err != nil {
				return nil, err
			}
			fact.Amount1, err = domain.AmountFromBytes(data[len(data)-32:])
			if err != nil {
				return nil, err
			}
			facts = append(facts, fact)
		}
	}
	return facts, ctx.Err()
}
