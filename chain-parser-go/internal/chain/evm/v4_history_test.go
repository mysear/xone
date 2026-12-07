package evm

import (
	"context"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestV4HistorySwitchesToManagerPoolIdentityAndCallerDeltas(t *testing.T) {
	pool := singletonTestConfig("uniswap-v4")
	v := pool.SingletonCL
	chain := config.Chain{Key: "evm:1", Genesis: "0x" + strings.Repeat("01", 32), BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{pool}}
	version := HistorySwapDecoderVersion(chain)
	legacyVersion, v4, infinity := domain.SplitSingletonHistoryDecoder(version)
	if v4 != 2 || infinity || !strings.HasSuffix(version, domain.SingletonHistoryTransitionsSuffix) {
		t.Fatal(version)
	}
	block := domain.BlockRef{ChainKey: chain.Key, Number: 1, Hash: "0x" + strings.Repeat("02", 32), ParentHash: chain.Genesis, TimestampMS: 1}
	price, _ := domain.SqrtRatioAtTick(0)
	abiAddress := func(address string) string { return "0x" + strings.Repeat("0", 24) + address[2:] }
	initialize := Log{
		Address: v.Manager, TxIndex: "0x0", Index: "0x1",
		Topics: []string{v4HistoryInitializeTopic, v.PoolID, abiAddress(pool.Token0), abiAddress(pool.Token1)},
		Data:   "0x" + singletonTestInt(3000) + singletonTestInt(60) + singletonTestInt(0) + singletonTestWord(price) + singletonTestInt(0),
	}
	swap := Log{
		Address: v.Manager, TxIndex: "0x0", Index: "0x3",
		Topics: []string{v4HistorySwapTopic, v.PoolID, abiAddress(pool.Token0)},
		Data:   "0x" + singletonTestInt(-50) + singletonTestInt(47) + singletonTestWord(price) + singletonTestInt(53) + singletonTestInt(0) + singletonTestInt(3007),
	}
	otherPool := swap
	otherPool.Index, otherPool.Data = "0x4", "0x"
	otherPool.Topics = []string{v4HistorySwapTopic, block.Hash, swap.Topics[2]}
	position := Log{
		Address: v.Manager, TxIndex: "0x0", Index: "0x5",
		Topics: []string{v4HistoryModifyLiquidityTopic, v.PoolID, abiAddress(pool.Token0)},
		Data:   "0x" + singletonTestInt(-60) + singletonTestInt(120) + singletonTestInt(-3) + block.Hash[2:],
	}
	mint := position
	mint.Index = "0x2"
	mint.Data = "0x" + singletonTestInt(-60) + singletonTestInt(120) + singletonTestInt(53) + block.Hash[2:]
	receipts := []Receipt{{TxHash: block.Hash, Logs: []Log{initialize, mint, swap, otherPool, position}}}
	facts, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, version)
	if err != nil || len(facts.Swaps) != 1 || len(facts.Liquidity) != 3 {
		t.Fatal(facts, err)
	}
	batch := domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: []domain.FactBlock{facts}}
	if err = batch.Validate("BLOCK_COMMIT", block); err != nil {
		t.Fatal(err)
	}
	seen := facts.Swaps[0]
	if seen.PoolID != pool.ID || seen.Concentrated.Liquidity != "53" || seen.Amount0In != "50" || seen.Amount1Out != "47" ||
		facts.Liquidity[0].Initialization == nil || facts.Liquidity[0].Initialization.Liquidity != "0" {
		t.Fatal(facts)
	}
	change := facts.Liquidity[2]
	if change.V4Position == nil || change.V4Position.Owner != pool.Token0 || change.V4Position.Salt != block.Hash ||
		change.V4Position.LiquidityDelta != "-3" || change.V4Position.TickLower != -60 ||
		change.V4Position.TickUpper != 120 || change.Amount0 != "" || change.Amount1 != "" {
		t.Fatal(change)
	}
	adapter := Adapter{Chain: chain}
	pools := []domain.Pool{{
		PoolID: pool.ID, Protocol: pool.Protocol,
		SingletonCL: &domain.SingletonCLState{
			Core: domain.ConcentratedState{
				SqrtPriceX96: domain.Amount(price.String()), Tick: 0, Liquidity: "50", TickSpacing: 60,
				TickWords: []domain.V3BitmapWord{
					{WordPos: -1, Bitmap: "57896044618658097711785492504343953926634992332820282019728792003956564819968"},
					{WordPos: 0, Bitmap: "4"},
				},
				Ticks: []domain.V3Tick{
					{Tick: -60, LiquidityGross: "50", LiquidityNet: "50"},
					{Tick: 120, LiquidityGross: "50", LiquidityNet: "-50"},
				},
			},
		},
	}}
	online := []domain.FactBlock{{Block: block}}
	if err = adapter.verifySingletonSnapshots(context.Background(), online, [][]Receipt{receipts}, pools, true); err != nil {
		t.Fatal(err)
	}
	onlineBatch := SwapJournalFacts(chain, pools, online, nil)
	if onlineBatch == nil || !strings.HasSuffix(onlineBatch.DecoderVersion, domain.FullSingletonJournalDecoderSuffix) ||
		len(onlineBatch.Blocks[0].Swaps) != 1 || len(onlineBatch.Blocks[0].Liquidity) != 3 {
		t.Fatalf("incomplete online projection: %+v", onlineBatch)
	}
	if err = onlineBatch.Validate("BLOCK_COMMIT", block); err != nil {
		t.Fatal(err)
	}
	quiet := SwapJournalFacts(chain, pools, []domain.FactBlock{{Block: block}}, nil)
	if quiet == nil || !strings.HasSuffix(quiet.DecoderVersion, domain.FullSingletonJournalDecoderSuffix) {
		t.Fatalf("quiet block lost online scope: %+v", quiet)
	}
	pools[0].SingletonCL.Core.Ticks[1].LiquidityNet = "-49"
	if err = adapter.verifySingletonSnapshots(context.Background(), []domain.FactBlock{facts}, [][]Receipt{receipts}, pools, false); err == nil ||
		err.Error() != "SINGLETON_SNAPSHOT_TICK_MISMATCH" {
		t.Fatal(err)
	}
	pools[0].SingletonCL.Core.Ticks[1].LiquidityNet = "-50"
	pools[0].SingletonCL.Core.Liquidity = "51"
	if err = adapter.verifySingletonSnapshots(context.Background(), []domain.FactBlock{facts}, [][]Receipt{receipts}, pools, false); err == nil ||
		err.Error() != "SINGLETON_SNAPSHOT_RECEIPT_MISMATCH" {
		t.Fatal(err)
	}
	previousVersion := legacyVersion + domain.LegacyV4HistoryDecoderSuffix
	previous, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, previousVersion)
	if err != nil || len(previous.Swaps) != 1 || len(previous.Liquidity) != 1 {
		t.Fatal(previous, err)
	}
	if _, err = historyDatasetID(chain, previousVersion); err != nil {
		t.Fatal(err)
	}
	legacy, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, legacyVersion)
	if err != nil || len(legacy.Swaps)+len(legacy.Liquidity) != 0 {
		t.Fatal(legacy, err)
	}
	oldScope, err := historyDatasetID(chain, legacyVersion)
	if err != nil {
		t.Fatal(err)
	}
	newScope, err := HistoryDatasetID(chain)
	if err != nil || oldScope == newScope {
		t.Fatal(oldScope, newScope, err)
	}
}
