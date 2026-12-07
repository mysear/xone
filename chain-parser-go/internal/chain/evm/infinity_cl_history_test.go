package evm

import (
	"context"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestInfinityCLHistoryParametersAndDirectionalFee(t *testing.T) {
	pool := singletonTestConfig("pancake-infinity-cl")
	v := pool.SingletonCL
	chain := config.Chain{Key: "evm:56", Genesis: "0x" + strings.Repeat("01", 32), BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{pool}}
	version := HistorySwapDecoderVersion(chain)
	_, v4, infinity := domain.SplitSingletonHistoryDecoder(version)
	if v4 != 0 || !infinity || !strings.HasSuffix(version, domain.SingletonHistoryTransitionsSuffix) {
		t.Fatal(version)
	}
	block := domain.BlockRef{ChainKey: chain.Key, Number: 1, Hash: "0x" + strings.Repeat("02", 32), ParentHash: chain.Genesis, TimestampMS: 1}
	price, _ := domain.SqrtRatioAtTick(0)
	nextPrice, _ := domain.SqrtRatioAtTick(60)
	abiAddress := func(address string) string { return "0x" + strings.Repeat("0", 24) + address[2:] }
	logs := []Log{
		{
			Address: v.Manager, TxIndex: "0x0", Index: "0x1",
			Topics: []string{infinityCLHistoryInitializeTopic, v.PoolID, abiAddress(pool.Token0), abiAddress(pool.Token1)},
			Data:   "0x" + singletonTestInt(0) + singletonTestInt(3000) + v.Parameters[2:] + singletonTestWord(price) + singletonTestInt(0),
		},
		{
			Address: v.Manager, TxIndex: "0x0", Index: "0x2",
			Topics: []string{v4HistoryModifyLiquidityTopic, v.PoolID, abiAddress(pool.Token1)},
			Data:   "0x" + singletonTestInt(-60) + singletonTestInt(60) + singletonTestInt(53) + block.Hash[2:],
		},
		{
			Address: v.Manager, TxIndex: "0x0", Index: "0x3",
			Topics: []string{infinityCLHistorySwapTopic, v.PoolID, abiAddress(pool.Token0)},
			Data:   "0x" + singletonTestInt(42) + singletonTestInt(-45) + singletonTestWord(price) + singletonTestInt(53) + singletonTestInt(0) + singletonTestInt(4496) + singletonTestInt(1500),
		},
		{
			Address: v.Manager, TxIndex: "0x0", Index: "0x4",
			Topics: []string{v4HistoryModifyLiquidityTopic, v.PoolID, abiAddress(pool.Token1)},
			Data:   "0x" + singletonTestInt(60) + singletonTestInt(120) + singletonTestInt(80) + block.Hash[2:],
		},
		{
			Address: v.Manager, TxIndex: "0x0", Index: "0x5",
			Topics: []string{infinityCLHistorySwapTopic, v.PoolID, abiAddress(pool.Token0)},
			Data:   "0x" + singletonTestInt(42) + singletonTestInt(-45) + singletonTestWord(nextPrice) + singletonTestInt(80) + singletonTestInt(60) + singletonTestInt(4496) + singletonTestInt(1500),
		},
	}
	receipts := []Receipt{{TxHash: block.Hash, Logs: logs}}
	facts, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, version)
	if err != nil || len(facts.Swaps) != 2 || len(facts.Liquidity) != 3 {
		t.Fatal(facts, err)
	}
	batch := domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: []domain.FactBlock{facts}}
	if err = batch.Validate("BLOCK_COMMIT", block); err != nil {
		t.Fatal(err)
	}
	swap := facts.Swaps[0]
	position := facts.Liquidity[1].InfinityCLPosition
	if swap.PoolID != pool.ID || swap.Amount1In != "45" || swap.Amount0Out != "42" ||
		swap.InfinityFee == nil || swap.InfinityFee.TotalPips != 4496 || swap.InfinityFee.ProtocolPips != 1500 ||
		position == nil || position.LiquidityDelta != "53" || position.Owner != pool.Token1 {
		t.Fatal(facts)
	}
	logs[2].Data = logs[2].Data[:len(logs[2].Data)-64] + singletonTestInt(1501)
	if _, err = decodeBlockFacts(context.Background(), block, receipts, chain.Pools, version); err == nil {
		t.Fatal("accepted an incorrect protocol fee")
	}
	logs[2].Data = logs[2].Data[:len(logs[2].Data)-64] + singletonTestInt(1500)
	original := logs[4].Data
	logs[4].Data = original[:2+3*64] + singletonTestInt(79) + original[2+4*64:]
	if _, err = decodeBlockFacts(context.Background(), block, receipts, chain.Pools, version); err == nil ||
		err.Error() != "SINGLETON_SWAP_ACTIVE_LIQUIDITY" {
		t.Fatal(err)
	}
	previous := strings.TrimSuffix(version, domain.SingletonHistoryTransitionsSuffix)
	if _, err = decodeBlockFacts(context.Background(), block, receipts, chain.Pools, previous); err != nil {
		t.Fatal(err)
	}
}
