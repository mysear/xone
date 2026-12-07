package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"strings"

	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

var (
	pairMintTopic   = crypto.Keccak256Hash([]byte("Mint(address,uint256,uint256)")).Hex()
	pairBurnTopic   = crypto.Keccak256Hash([]byte("Burn(address,uint256,uint256,address)")).Hex()
	opPairBurnTopic = crypto.Keccak256Hash([]byte("Burn(address,address,uint256,uint256)")).Hex()
)

func pairLiquidityPool(chain string, pool config.PoolConfig, version string) bool {
	profile, known := domain.Protocol(pool.Protocol)
	return swapFactPool(chain, pool, version) &&
		((known && profile.Family == "v2") || opStackV2FactPool(chain, pool))
}

func decodePairLiquidity(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string) ([]domain.LiquidityFact, error) {
	scope := make(map[string]config.PoolConfig)
	for _, pool := range pools {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if pairLiquidityPool(block.ChainKey, pool, version) {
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
			burn, sync, width := pairBurnTopic, v2SyncTopic, 112
			if opStackV2FactPool(block.ChainKey, pool) {
				burn, sync, width = opPairBurnTopic, sync256Topic, 256
			}
			kind, topics, bits := "", 0, 256
			switch strings.ToLower(log.Topics[0]) {
			case pairMintTopic:
				kind, topics = "MINT", 2
			case burn:
				kind, topics = "BURN", 3
			case sync:
				kind, topics, bits = "SYNC", 1, width
			default:
				continue
			}
			if len(log.Topics) != topics || !singletonHex(log.Data, 64) {
				return nil, errors.New("PAIR_LIQUIDITY_ABI")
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
				TxIndex: tx, LogIndex: index, PoolID: pool.ID, Kind: kind, Token0: pool.Token0,
				Token1: pool.Token1, AmountUnit: domain.TokenAtomAmountUnit,
			}
			for i, party := range []*string{&fact.Sender, &fact.Recipient}[:topics-1] {
				topic := log.Topics[i+1]
				if !singletonHex(topic, 32) || topic[2:26] != strings.Repeat("0", 24) {
					return nil, errors.New("PAIR_LIQUIDITY_ABI_ADDRESS")
				}
				*party = "0x" + strings.ToLower(topic[26:])
			}
			data, err := hex.DecodeString(log.Data[2:])
			if err != nil {
				return nil, err
			}
			for i, destination := range []*domain.Amount{&fact.Amount0, &fact.Amount1} {
				value, err := wordUint(data[i*32:(i+1)*32], bits)
				if err != nil {
					return nil, err
				}
				*destination = domain.Amount(value.String())
			}
			facts = append(facts, fact)
		}
	}
	return facts, ctx.Err()
}
