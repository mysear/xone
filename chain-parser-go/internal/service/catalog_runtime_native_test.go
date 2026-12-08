package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/rpc"
)

type nativeServiceFixture struct {
	chain              config.Chain
	block              evm.RawBlock
	headers            map[string]json.RawMessage
	feeParents         map[string]json.RawMessage
	full               map[string]json.RawMessage
	receipts           map[string]json.RawMessage
	state              map[string]json.RawMessage
	client             *rpc.Client
	rejectNextFullRead atomic.Bool
}

func (f *nativeServiceFixture) height(t *testing.T) uint64 {
	t.Helper()
	height, err := strconv.ParseUint(f.block.Number, 0, 64)
	if err != nil {
		t.Fatal(err)
	}
	return height
}

func nativeServicePublicFixture(t *testing.T, name string) *nativeServiceFixture {
	t.Helper()
	switch name {
	case "avalanche-current":
		return serveNativeServiceFixture(t, avalancheNativeServiceFixture(t))
	case "avalanche-factory":
		return serveNativeServiceFixture(t, avalancheFactoryNativeServiceFixture(t))
	case "arbitrum-current":
		fixture := readNativeServiceFixture(t, "arbitrum-528150486")
		return serveNativeServiceFixture(t, fixture.service(t, "evm:42161", "017-block-receipts.json"))
	case "arbitrum-factory":
		fixture := readNativeServiceFixture(t, "arbitrum-527279494")
		f := nativeServiceFromResults(t, "evm:42161", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		return serveNativeServiceFixture(t, f)
	case "ethereum-factory":
		fixture := readNativeServiceFixture(t, "ethereum-26514149")
		f := nativeServiceFromResults(t, "evm:1", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		var parent evm.RawBlock
		if err := json.Unmarshal(fixture["parent"], &parent); err != nil || parent.Hash != f.block.ParentHash {
			t.Fatalf("missing Ethereum fee parent for %s: %v", f.block.Hash, err)
		}
		f.headers[parent.Number] = fixture["parent"]
		return serveNativeServiceFixture(t, f)
	case "ethereum-v2-factory":
		return nativeServiceFactoryWithFeeParent(t, "ethereum-26514620", "evm:1")
	case "base-factory":
		return nativeServiceFactoryWithFeeParent(t, "base-63467852", "evm:8453")
	case "aerodrome-factory":
		return nativeServiceFactoryWithFeeParent(t, "base-3647441", "evm:8453")
	case "velodrome-factory":
		return nativeServiceFactoryWithFeeParent(t, "optimism-109523217", "evm:10")
	case "optimism-factory":
		return nativeServiceFactoryWithFeeParent(t, "optimism-160079821", "evm:10")
	case "polygon-factory":
		fixture := readNativeServiceFixture(t, "polygon-98088499")
		f := nativeServiceFromResults(t, "evm:137", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		return serveNativeServiceFixture(t, f)
	case "bsc-factory":
		fixture := readNativeServiceFixture(t, "bsc-136279663")
		f := nativeServiceFromResults(t, "evm:56", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		return serveNativeServiceFixture(t, f)
	case "bsc-v3-factory":
		fixture := readNativeServiceFixture(t, "bsc-v3-136279227")
		f := nativeServiceFromResults(t, "evm:56", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		return serveNativeServiceFixture(t, f)
	case "polygon-synthetic":
		fixture := readNativeServiceFixture(t, "polygon-50000144")
		f := nativeServiceFromResults(t, "evm:137", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
		return serveNativeServiceFixture(t, f)
	default:
		t.Fatalf("unknown native catalog fixture %s", name)
		return nil
	}
}

func nativeServiceChain(key, genesis string) config.Chain {
	return config.Chain{Key: key, Genesis: genesis, BlockIntegrity: evm.ChainNativeCommitmentsV2, ReceiptsMode: "bulk-auto", NativeProof: &config.NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}}
}

func TestNativeBSCHistoryReplaysPancakeFactoryCreation(t *testing.T) {
	f := nativeServicePublicFixture(t, "bsc-factory")
	f.chain.DynamicCatalog = &config.DynamicCatalogConfig{
		MaxCandidates: 8,
		Sources: []config.FactoryDeployment{{
			Address:      "0xca143ce32fe78f1f7019d7d551a6402fc5350c73",
			Version:      ingest.PancakeV2Factory,
			ProvenanceID: "pancake-v2-bsc-original",
		}},
	}
	var replayed []ingest.FactoryCandidate
	a := evm.Adapter{Client: f.client, Chain: f.chain}
	a.OnHistoryEvidence = func(ctx context.Context, record evm.NativeHistoryEvidence) error {
		var err error
		_, replayed, err = evm.VerifyNativeHistoryEvidence(ctx, f.chain, record)
		return err
	}
	_, candidates, err := a.ReadFactsAndCatalog(context.Background(), f.block.Number)
	if err != nil {
		t.Fatal(err)
	}
	if len(candidates) != 1 || len(replayed) != 1 || candidates[0] != replayed[0] {
		t.Fatalf("history candidate and native replay differ: %+v, %+v", candidates, replayed)
	}
	c := candidates[0]
	if c.Version != ingest.PancakeV2Factory || c.Pool != "0xb0c97eb8edc603d8d2c2a767b163f7610d10847b" ||
		c.Height != f.height(t) || c.BlockHash != f.block.Hash || c.TransactionIndex != 46 || c.LogIndex != 188 {
		t.Fatalf("unexpected PancakeSwap creation candidate: %+v", c)
	}
}

func TestNativeBSCHistoryReplaysPancakeV3Swap(t *testing.T) {
	fixture := readNativeServiceFixture(t, "bsc-pancake-v3-136939292")
	f := serveNativeServiceFixture(t, nativeServiceFromResults(t, "evm:56", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"]))
	const blockHash = "0xfcdaaccf0237495a5957bb415be2728229f5272b33f4bf8b071ae50a06ba34e5"
	const txHash = "0x55ea3ecadf3a7c431176e82120ff7fa3b3d11732b20e07f55c214dd23fc92acd"
	pool := config.PoolConfig{
		ID: "0x4f31fa980a675570939b737ebdde0471a4be40eb", Protocol: "pancake-v3",
		Token0: "0x55d398326f99059ff775485246999027b3197955", Token1: "0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d",
		FeeNumerator: 500, FeeDenominator: 1_000_000,
		V3: &config.V3PoolConfig{ExpectedFactory: "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865",
			ExpectedCodeSHA256: "4e6b549278388c4e5f267e2da3d97f536ab375976d97fdd884ca5d83de9511c5"},
	}
	f.chain.Pools = []config.PoolConfig{pool}
	a := evm.Adapter{Client: f.client, Chain: f.chain}
	ctx := context.Background()
	var replayed domain.FactBatch
	a.OnHistoryEvidence = func(ctx context.Context, evidence evm.NativeHistoryEvidence) error {
		var err error
		replayed, _, err = evm.VerifyNativeHistoryEvidence(ctx, a.Chain, evidence)
		return err
	}
	legacy, err := a.ReadFacts(ctx, f.block.Number)
	if err != nil || legacy.DecoderVersion != domain.LegacyV2SwapDecoder || len(legacy.Blocks) != 1 || len(legacy.Blocks[0].Swaps) != 0 {
		t.Fatalf("legacy edition changed: %+v, %v", legacy, err)
	}
	a.Chain.PancakeV3Journal = true
	read, err := a.ReadFacts(ctx, f.block.Number)
	if err != nil || read.DecoderVersion != nativeHistoryExpectedDecoder(domain.NativeBNBPancakeSwapDecoder) || len(read.Blocks) != 1 {
		t.Fatalf("Pancake V3 facts: %+v, %v", read, err)
	}
	row := read.Blocks[0]
	if row.Block.Number != 136939292 || row.Block.Hash != blockHash || len(row.Swaps) != 1 || len(replayed.Blocks) != 1 || replayed.DecoderVersion != read.DecoderVersion || len(replayed.Blocks[0].Swaps) != 1 {
		t.Fatalf("wrong read or replay scope: %+v, %+v", read, replayed)
	}
	want := domain.SwapFact{EventID: domain.SwapEventID(row.Block, 1, 18), TxHash: txHash,
		TxIndex: 1, LogIndex: 18, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1,
		Amount0In: "692545782304186436232", Amount1In: "0", Amount0Out: "0", Amount1Out: "691404829627035266116",
		Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "79182663707568893616551032833", Tick: -12, Liquidity: "4032466187979901982420646966"},
	}
	if !reflect.DeepEqual(read, replayed) || !reflect.DeepEqual(row.Swaps[0], want) {
		t.Fatalf("amount or identity mismatch: %+v, %+v", row.Swaps[0], replayed.Blocks[0].Swaps[0])
	}
}

func TestNativeBaseHistoryReplaysUniswapV3Swap(t *testing.T) {
	const name = "base-uniswap-v3-64002241"
	fixture := readNativeServiceFixture(t, name)
	f := nativeServiceFromResults(t, "evm:8453", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
	attachNativeFeeParents(t, name, f)
	serveNativeServiceFixture(t, f)
	pool := config.PoolConfig{
		ID: "0xd0b53d9277642d899df5c87a3966a349a798f224", Protocol: "uniswap-v3",
		Token0: "0x4200000000000000000000000000000000000006", Token1: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
		FeeNumerator: 500, FeeDenominator: 1_000_000,
		V3: &config.V3PoolConfig{ExpectedFactory: "0x33128a8fc17869897dce68ed026d694621f6fdfd",
			ExpectedCodeSHA256: "0d14cff6e9be9c1cf4ff7a4856a44e5d17b8a92db7e1f41f2fb5e73ad8b5419a"},
	}
	f.chain.Pools = []config.PoolConfig{pool}
	a := evm.Adapter{Client: f.client, Chain: f.chain}
	ctx := context.Background()
	var replayed domain.FactBatch
	a.OnHistoryEvidence = func(ctx context.Context, evidence evm.NativeHistoryEvidence) error {
		if len(evidence.Evidence.OPFeeParent) == 0 {
			return errors.New("missing native fee parent in history evidence")
		}
		var err error
		replayed, _, err = evm.VerifyNativeHistoryEvidence(ctx, a.Chain, evidence)
		return err
	}
	legacy, err := a.ReadFacts(ctx, f.block.Number)
	if err != nil || legacy.DecoderVersion != domain.LegacyV2SwapDecoder || len(legacy.Blocks) != 1 || len(legacy.Blocks[0].Swaps) != 0 {
		t.Fatalf("legacy Base scope changed: %+v, %v", legacy, err)
	}
	a.Chain.UniswapV3Journal = true
	read, err := a.ReadFacts(ctx, f.block.Number)
	if err != nil || read.DecoderVersion != nativeHistoryExpectedDecoder(domain.NativeUniswapV3SwapDecoder) || len(read.Blocks) != 1 || len(replayed.Blocks) != 1 {
		t.Fatalf("Base facts: %+v, replayed %+v, %v", read, replayed, err)
	}
	row := read.Blocks[0]
	if row.Block.Number != 64002241 || row.Block.Hash != "0xd66bea376c05b91a2b0eae9a95929a864fdc3b3f87c678bbab94e2e63d130be0" || len(row.Swaps) != 1 || len(replayed.Blocks[0].Swaps) != 1 {
		t.Fatalf("wrong Base block or swap count: %+v, %+v", read, replayed)
	}
	want := domain.SwapFact{EventID: domain.SwapEventID(row.Block, 28, 99), TxHash: "0xcfb4a04249c930822f4bc2b6781e1347a8fde09bbccba7d221fd4caa1cebf76b",
		TxIndex: 28, LogIndex: 99, PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1,
		Amount0In: "0", Amount1In: "68602", Amount0Out: "41887168069259", Amount1Out: "0",
		Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "3205506477052187176843171", Tick: -202315, Liquidity: "673924920422273461"},
	}
	if !reflect.DeepEqual(read, replayed) || !reflect.DeepEqual(row.Swaps[0], want) {
		t.Fatalf("Base amount or identity mismatch: %+v, %+v", row.Swaps[0], replayed.Blocks[0].Swaps[0])
	}
}

func TestNativeOptimismHistoryReplaysBothUniswapV3Directions(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0x1fb3cf6e48f1e7b10213e7b6d87d4c073c7fdb7b", Protocol: "uniswap-v3",
		Token0: "0x0b2c639c533813f4aa9d7837caf62653d097ff85", Token1: "0x4200000000000000000000000000000000000006",
		FeeNumerator: 500, FeeDenominator: 1_000_000,
		V3: &config.V3PoolConfig{ExpectedFactory: "0x1f98431c8ad98523631ae4a59f267346ea31f984",
			ExpectedCodeSHA256: "c3799de2bd3cb0d8257a3e404aebd5be954cdb5bcf9cb05d056cb31de3efbd49"},
	}
	verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeUniswapV3SwapDecoder, "optimism-uniswap-v3-160197943", "evm:10", 160197943,
		"0xfa439ca0aea9b20bfa03495dbd928d216cdf02785fb0583ef1b58c2f6541f490", pool, []domain.SwapFact{
			{TxHash: "0xc33b27bcd9d7189806c6de4c1980f637aa3d5667704836b194a8e4a977fab451", TxIndex: 9, LogIndex: 25,
				Amount0In: "0", Amount1In: "20000000000000000", Amount0Out: "32561880", Amount1Out: "0",
				Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "1963134735156658767027491360465073", Tick: 202364, Liquidity: "9285621277479898"}},
			{TxHash: "0x5169bcbc6ddcfa122c86d803aa2809858a793d3de8aed2db52b644f3df67a2b2", TxIndex: 10, LogIndex: 29,
				Amount0In: "34335", Amount1In: "0", Amount0Out: "0", Amount1Out: "21069310444764",
				Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "1963134555385946382948871718929429", Tick: 202364, Liquidity: "9285621277479898"}},
		})
}

func TestNativeArbitrumHistoryReplaysUniswapV3Swap(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0xc6962004f452be9203591991d15f6b388e09e8d0", Protocol: "uniswap-v3",
		Token0: "0x82af49447d8a07e3bd95bd0d56f35241523fbab1", Token1: "0xaf88d065e77c8cc2239327c5edb3a432268e5831",
		FeeNumerator: 500, FeeDenominator: 1_000_000,
		V3: &config.V3PoolConfig{ExpectedFactory: "0x1f98431c8ad98523631ae4a59f267346ea31f984",
			ExpectedCodeSHA256: "a723f86636f9367338bcbcf899ab27aa8d56fe5a787f8bf57ec841c68e9952da"},
	}
	verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeUniswapV3SwapDecoder, "arbitrum-uniswap-v3-529368807", "evm:42161", 529368807,
		"0xfbc3656e4e96959b444494011ef41d1f12131c0f130551cc8b47ccd9f25f4ef8", pool, []domain.SwapFact{
			{TxHash: "0xaf569b401350ed292c722f3c840f7a3550765f0dbe7e03a8d0c6fa5e792a6fb1", TxIndex: 3, LogIndex: 11,
				Amount0In: "58711585181677649", Amount1In: "0", Amount0Out: "0", Amount1Out: "97885554",
				Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "3235826093628313592956667", Tick: -202127, Liquidity: "1264242314155641456"}},
		})
}

func TestNativeBaseHistoryReplaysAerodromeV2Swap(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0xcdac0d6c6c59727a65f871236188350531885c43", Protocol: "aerodrome-v2-volatile",
		Token0: "0x4200000000000000000000000000000000000006", Token1: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
		FeeNumerator: 30, FeeDenominator: 10000,
		Stable: &config.StablePoolConfig{ExpectedFactory: "0x420dd381b31aef6683db6b902084cb0ffece40da",
			ExpectedCodeSHA256:               "286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5",
			ExpectedFactoryCodeSHA256:        "103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935",
			ExpectedImplementation:           "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
			ExpectedImplementationCodeSHA256: "20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df"},
	}
	verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeOPStackSwapDecoder, "base-v2-swaps-65027083", "evm:8453", 65027083,
		"0x1134c931e1b1dc4d96836757625d7d72cd8b11a13315311c561e38484b721d09", pool, []domain.SwapFact{
			{TxHash: "0x2b7712ae49e8a005af9a40317c4b9efee68632fb0ec207ac6c0f6e22def6fb4d", TxIndex: 7, LogIndex: 17,
				Amount0In: "0", Amount1In: "5070000", Amount0Out: "3033163479232262", Amount1Out: "0"},
		})
}

func TestNativeOptimismHistoryReplaysVelodromeV2Swap(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0xf4f2657ae744354baca871e56775e5083f7276ab", Protocol: "velodrome-v2-volatile",
		Token0: "0x0b2c639c533813f4aa9d7837caf62653d097ff85", Token1: "0x4200000000000000000000000000000000000006",
		FeeNumerator: 30, FeeDenominator: 10000,
		Stable: &config.StablePoolConfig{ExpectedFactory: "0xf1046053aa5682b4f9a81b5481394da16be5ff5a",
			ExpectedCodeSHA256:               "0d8ec699b570e458378e593547d814ae86037f5f895b09963c778325b8b607cc",
			ExpectedFactoryCodeSHA256:        "c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292",
			ExpectedImplementation:           "0x95885af5492195f0754be71ad1545fe81364e531",
			ExpectedImplementationCodeSHA256: "da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3"},
	}
	verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeOPStackSwapDecoder, "optimism-v2-swaps-160298309", "evm:10", 160298309,
		"0xe17e16977c2683215f673b158c368206962732ace1b5acca76a6f3e69ccd011f", pool, []domain.SwapFact{
			{TxHash: "0xb70383dcf288cedb1fb2860cc1333fd0a3f3a26965a1acfcde018be90993a200", TxIndex: 76, LogIndex: 318,
				Amount0In: "0", Amount1In: "95935729884686", Amount0Out: "159533", Amount1Out: "0"},
		})
}

func TestNativeBaseHistoryReplaysSlipstreamSwap(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59", Protocol: domain.SlipstreamContextProtocol,
		Token0: "0x4200000000000000000000000000000000000006", Token1: "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
		FeeDenominator: 1000000,
		SlipstreamContext: &config.SlipstreamContextConfig{
			ExpectedFactory:                  "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a",
			ExpectedFactoryCodeSHA256:        "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6",
			ExpectedCodeSHA256:               "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2",
			ExpectedImplementation:           "0xec8e5342b19977b4ef8892e02d8daecfa1315831",
			ExpectedImplementationCodeSHA256: "32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a",
		},
	}
	want := []domain.SwapFact{{TxHash: "0xf33bf9c3caca3af44d058b873a4d08b96b3f7106d684a065cf0a2ddcdd95699b", TxIndex: 20, LogIndex: 120,
		Amount0In: "0", Amount1In: "223755488", Amount0Out: "133748815117474026", Amount1Out: "0",
		Concentrated: &domain.ConcentratedSwapState{SqrtPriceX96: "3240385455045567133515776", Tick: -202099, Liquidity: "114259768301300556"}}}
	verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeSlipstreamSwapDecoder, "base-slipstream-65037273", "evm:8453", 65037273,
		"0x6d57e2df145a71aef368fb485ca4368ef8c5aa91fcddce1b4bc1ef62f8389797", pool, want)
}

func TestNativeAvalancheHistoryReplaysLFJV21SwapBinsWithGrossInput(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0xd446eb1660f766d533beceef890df7a69d26f7d1", Protocol: domain.LfjProtocol,
		Token0: "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7", Token1: "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e",
		FeeDenominator: 1_000_000_000_000_000_000,
		Lfj: &config.LfjConfig{
			ExpectedCodeSHA256:               "ef6b43510eae22a8ae8f947b74c81fe5ce9700f8ccdf3aa279e8a41f0c49afbe",
			ExpectedFactory:                  "0x8e42f2f4101563bf679975178e880fd87d3efd4e",
			ExpectedFactoryCodeSHA256:        "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6",
			ExpectedImplementation:           "0xee5a90098b270596ec35d637b30d908c862c86df",
			ExpectedImplementationCodeSHA256: "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c",
			ExpectedToken0CodeSHA256:         "cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b",
			ExpectedToken1CodeSHA256:         "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b",
			BinStep:                          20, TokenPolicy: "standard", MaxBins: 4096, MaxSteps: 8192,
		},
	}
	const first = "0x8ae8dadc2ab088cb9abc8ebaa22c7e792d36fabc1f55adfd6a1573f3962587b6"
	const second = "0xac18b0008d7089468f6598d30d08b152df42b14670e455e61c900dd8ef2e085d"
	left, right := uint32(8375820), uint32(8372483)
	want := []domain.SwapFact{
		{TxHash: first, TxIndex: 0, LogIndex: 1, Amount0In: "14013034185704", Amount1In: "0", Amount0Out: "0", Amount1Out: "112", LFJBinID: &left},
		{TxHash: first, TxIndex: 0, LogIndex: 2, Amount0In: "24783328443934710", Amount1In: "0", Amount0Out: "0", Amount1Out: "249", LFJBinID: &right},
		{TxHash: second, TxIndex: 2, LogIndex: 16, Amount0In: "0", Amount1In: "257", Amount0Out: "24754084116370867", Amount1Out: "0", LFJBinID: &right},
		{TxHash: second, TxIndex: 2, LogIndex: 17, Amount0In: "0", Amount1In: "230035", Amount0Out: "28663210488666543", Amount1Out: "0", LFJBinID: &left},
	}
	t.Run("own receipt root", func(t *testing.T) {
		verifyNativeSwapHistoryFromPublicRPCs(t, domain.AvalancheLFJHistoryDecoder, "avalanche-lfj-v21-90003091", "evm:43114", 90003091,
			"0x61d927419a4bbe062a04a14fc7eb9e09245abee8ff1629fe189ba36bae3009c8", pool, want)
	})
	t.Run("successor receipt root", func(t *testing.T) {
		const tx = "0xe6862f4cdcefeedd5842fca1beab4fc2e63168bed856b36473538b107a430284"
		firstBin, secondBin, thirdBin := uint32(8375872), uint32(8375873), uint32(8375874)
		want := []domain.SwapFact{
			{TxHash: tx, TxIndex: 8, LogIndex: 36, Amount0In: "0", Amount1In: "828425", Amount0Out: "93042424600571329", Amount1Out: "0", LFJBinID: &firstBin},
			{TxHash: tx, TxIndex: 8, LogIndex: 37, Amount0In: "0", Amount1In: "498889", Amount0Out: "55918301001723220", Amount1Out: "0", LFJBinID: &secondBin},
			{TxHash: tx, TxIndex: 8, LogIndex: 38, Amount0In: "0", Amount1In: "2283", Amount0Out: "255340496423591", Amount1Out: "0", LFJBinID: &thirdBin},
		}
		verifyNativeSwapHistoryFromPublicRPCs(t, domain.AvalancheLFJHistoryDecoder, "avalanche-lfj-v21-98608171", "evm:43114", 98608171,
			"0x9cd0ab92770ae0fc04dcee000e3a88dad0559c22fa08155ebd2670aa2629f133", pool, want)
	})
}

func TestNativeArbitrumHistoryReplaysSushiV2Swaps(t *testing.T) {
	pool := config.PoolConfig{
		ID: "0x57b85fef094e10b5eecdf350af688299e9553378", Protocol: "sushiswap-v2",
		Token0: "0x82af49447d8a07e3bd95bd0d56f35241523fbab1", Token1: "0xaf88d065e77c8cc2239327c5edb3a432268e5831",
		FeeNumerator: 3, FeeDenominator: 1000,
		V2: &config.V2PoolConfig{ExpectedFactory: "0xc35dadb65012ec5796536bd9864ed8773abc74c4",
			ExpectedCodeSHA256: "fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0"},
	}
	for _, sample := range []struct {
		height uint64
		hash   string
		swap   domain.SwapFact
	}{
		{500000664, "0x1f517dbab9df7cc63936f9814cea9deba69ce64dd714d87ebf9eb48c0aaab88d", domain.SwapFact{
			TxHash: "0xaa500d768fb9d9cb37dd634daf37ea5d7e0c8a051cdc66ce777083ec13a94d61", TxIndex: 1, LogIndex: 9,
			Amount0In: "0", Amount1In: "1235136", Amount0Out: "492703273404385", Amount1Out: "0"}},
		{500000671, "0x20e5ac87068ae20b9d3652eccceec19f141ce8ca87a9bd1f5e02b0ea5a9875c3", domain.SwapFact{
			TxHash: "0xded16f21d19e20e266bdf2ae86af7597f6d54d1cadb42ca54b026ad642212c77", TxIndex: 1, LogIndex: 6,
			Amount0In: "0", Amount1In: "1677958", Amount0Out: "666997902526703", Amount1Out: "0"}},
	} {
		t.Run(fmt.Sprint(sample.height), func(t *testing.T) {
			verifyNativeSwapHistoryFromPublicRPCs(t, domain.NativeArbitrumSushiSwapDecoder, fmt.Sprintf("arbitrum-sushi-v2-%d", sample.height),
				"evm:42161", sample.height, sample.hash, pool, []domain.SwapFact{sample.swap})
		})
	}
}

func TestNativePolygonHistoryReplaysV2Swaps(t *testing.T) {
	for _, sample := range []struct {
		name, pool, factory, hash string
		height                    uint64
		swap                      domain.SwapFact
	}{
		{
			name: "uniswap-v2", pool: "0x1f0c5400a3c7e357cc7c9a3d2f7fe6ddf629d868",
			factory: "0x9e5a52f57b3038f1b8eee45f28b3c1967e22799c", height: 98331506,
			hash: "0xb1b63c979497acf0641113096f7942e7eeccb5820ba3a3a3ce1231747a7377e7",
			swap: domain.SwapFact{TxHash: "0x1e700e4f879679dca37e1099d2ac6463e57f94296ac61280215518c4f97aceb5", TxIndex: 123, LogIndex: 1085,
				Amount0In: "843212834777510524", Amount1In: "0", Amount0Out: "0", Amount1Out: "63122"},
		},
		{
			name: "quickswap-v2", pool: "0x6d9e8dbb2779853db00418d4dcf96f3987cfc9d2",
			factory: "0x5757371414417b8c6caad45baef941abc7d3ab32", height: 98330707,
			hash: "0x08187678aebede7411bc4769dc9388a587360b616640a743e6905b7166ae38df",
			swap: domain.SwapFact{TxHash: "0x39336bbcb8a26ab361a834065557a94ab5408872230ac5338f2d541126d25b5d", TxIndex: 74, LogIndex: 463,
				Amount0In: "4074954810132215630", Amount1In: "0", Amount0Out: "0", Amount1Out: "305487"},
		},
	} {
		t.Run(sample.name, func(t *testing.T) {
			pool := config.PoolConfig{
				ID: sample.pool, Protocol: "uniswap-v2",
				Token0: "0x0d500b1d8e8ef31e21c99d1db9a6444d3adf1270", Token1: "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359",
				FeeNumerator: 3, FeeDenominator: 1000,
				V2: &config.V2PoolConfig{ExpectedFactory: sample.factory,
					ExpectedCodeSHA256: "8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4"},
			}
			fixture := fmt.Sprintf("polygon-%s-%d", sample.name, sample.height)
			verifyNativeSwapHistoryFromPublicRPCs(t, domain.LegacyV2SwapDecoder, fixture, "evm:137", sample.height, sample.hash, pool, []domain.SwapFact{sample.swap})
		})
	}
}

func nativeHistoryExpectedDecoder(base string) string {
	switch base {
	case domain.NativeBNBPancakeSwapDecoder, domain.NativeUniswapV3SwapDecoder, domain.NativeSlipstreamSwapDecoder:
		return base + domain.CLLiquidityDecoderSuffix + domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
	case domain.LegacyV2SwapDecoder, domain.NativeOPStackSwapDecoder, domain.NativeArbitrumSushiSwapDecoder:
		return base + domain.PairLiquidityDecoderSuffix
	}
	return base
}

func verifyNativeHistorySync(t *testing.T, name string, row domain.FactBlock, swaps []domain.SwapFact) {
	t.Helper()
	// Each of these archived V2 swaps directly follows its pair's Sync log.
	reserves := map[string][2]domain.Amount{
		"base-v2-swaps-65027083":        {"193653115921722515089", "322729444864"},
		"optimism-v2-swaps-160298309":   {"1098355558", "658614120610115120"},
		"arbitrum-sushi-v2-500000664":   {"330333584070774679", "826849462"},
		"arbitrum-sushi-v2-500000671":   {"329666586168247976", "828527420"},
		"polygon-uniswap-v2-98331506":   {"1791722301411263664590", "134467101"},
		"polygon-quickswap-v2-98330707": {"8112877828607111624960", "609723271"},
	}
	expected, ok := reserves[name]
	if !ok {
		t.Fatalf("missing pinned Sync reserves for %s", name)
	}
	if len(swaps) != 1 || len(row.Liquidity) != 1 || swaps[0].LogIndex == 0 {
		t.Fatalf("missing unique Sync and Swap for %s: %+v", name, row)
	}
	swap := swaps[0]
	index := swap.LogIndex - 1
	want := domain.LiquidityFact{EventID: domain.SwapEventID(row.Block, swap.TxIndex, index),
		TxHash: swap.TxHash, TxIndex: swap.TxIndex, LogIndex: index, PoolID: swap.PoolID, Token0: swap.Token0,
		Token1: swap.Token1, Kind: "SYNC", Amount0: expected[0], Amount1: expected[1], AmountUnit: domain.TokenAtomAmountUnit}
	if !reflect.DeepEqual(row.Liquidity[0], want) {
		t.Fatalf("wrong native Sync fact: got %+v, want %+v", row.Liquidity[0], want)
	}
}

func verifyNativeSwapHistoryFromPublicRPCs(t *testing.T, decoder, name, chain string, height uint64, hash string, pool config.PoolConfig, want []domain.SwapFact) {
	t.Helper()
	fixture := readNativeServiceFixture(t, name)
	first := nativeServiceFromResults(t, chain, fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
	peer := nativeServiceFromResults(t, chain, fixture["peer_genesis"], fixture["peer_block"], fixture["peer_full_block"], fixture["peer_receipts"])
	if chain == "evm:10" || chain == "evm:8453" {
		attachNativeFeeParents(t, name, first, peer)
	}
	if chain == "evm:137" {
		// Match the live Polygon window's budget for the native block and both witnesses.
		first.chain.NativeProof.MaxBytes = 32 << 20
	}
	if raw, found := fixture["settlement_headers"]; found {
		for _, pair := range []struct {
			headers   json.RawMessage
			recipient *nativeServiceFixture
		}{{raw, first}, {fixture["peer_settlement_headers"], peer}} {
			var headers []json.RawMessage
			if err := json.Unmarshal(pair.headers, &headers); err != nil || len(headers) == 0 {
				t.Fatalf("invalid fixture settlement headers: %v", err)
			}
			for _, rawHeader := range headers {
				var block evm.RawBlock
				if err := json.Unmarshal(rawHeader, &block); err != nil || block.Number == "" {
					t.Fatalf("invalid fixture settlement header: %v", err)
				}
				pair.recipient.headers[block.Number] = rawHeader
			}
		}
	}
	if decoder == domain.NativeOPStackSwapDecoder {
		if err := json.Unmarshal(fixture["state"], &first.state); err != nil {
			t.Fatal(err)
		}
		if raw, ok := fixture["peer_state"]; ok {
			if err := json.Unmarshal(raw, &peer.state); err != nil {
				t.Fatal(err)
			}
		}
	}
	first.chain.Pools = []config.PoolConfig{pool}
	serveNativeServiceFixture(t, first)
	serveNativeServiceFixture(t, peer)
	client := rpc.New([]string{first.client.URLs[0], peer.client.URLs[0]}, 10*time.Second, 16<<20)
	t.Cleanup(client.HTTP.CloseIdleConnections)
	adapter := evm.Adapter{Client: client, Chain: first.chain}
	var replayed domain.FactBatch
	adapter.OnHistoryEvidence = func(ctx context.Context, evidence evm.NativeHistoryEvidence) error {
		if len(first.feeParents) != 0 && len(evidence.Evidence.OPFeeParent) == 0 {
			return errors.New("missing native fee parent in history evidence")
		}
		var err error
		replayed, _, err = evm.VerifyNativeHistoryEvidence(ctx, adapter.Chain, evidence)
		return err
	}
	ctx := context.Background()
	if decoder != domain.LegacyV2SwapDecoder {
		legacy, err := adapter.ReadFacts(ctx, first.block.Number)
		if err != nil || legacy.DecoderVersion != domain.LegacyV2SwapDecoder || len(legacy.Blocks) != 1 || len(legacy.Blocks[0].Swaps) != 0 {
			t.Fatalf("legacy scope changed: %+v, %v (cause: %v)", legacy, err, errors.Unwrap(err))
		}
	}
	adapter.Chain.UniswapV3Journal = decoder == domain.NativeUniswapV3SwapDecoder
	adapter.Chain.OPStackSwapJournal = decoder == domain.NativeOPStackSwapDecoder
	adapter.Chain.SlipstreamJournal = decoder == domain.NativeSlipstreamSwapDecoder
	adapter.Chain.SushiV2Journal = decoder == domain.NativeArbitrumSushiSwapDecoder
	if decoder == domain.AvalancheLFJHistoryDecoder {
		adapter.Chain.Confirmation = "finalized"
		adapter.Chain.LfjV21Journal = true
	}
	read, err := adapter.ReadFacts(ctx, first.block.Number)
	expectedDecoder := nativeHistoryExpectedDecoder(decoder)
	if err != nil || read.DecoderVersion != expectedDecoder || len(read.Blocks) != 1 || len(replayed.Blocks) != 1 {
		t.Fatalf("history facts: %+v, replayed %+v, %v (cause: %v)", read, replayed, err, errors.Unwrap(err))
	}
	row := read.Blocks[0]
	if row.Block.Number != height || row.Block.Hash != hash {
		t.Fatalf("wrong fact block: %+v", row.Block)
	}
	for i := range want {
		fact := &want[i]
		fact.EventID = domain.SwapEventID(row.Block, fact.TxIndex, fact.LogIndex)
		fact.PoolID, fact.Token0, fact.Token1 = pool.ID, pool.Token0, pool.Token1
	}
	if !reflect.DeepEqual(row.Swaps, want) || !reflect.DeepEqual(read, replayed) {
		t.Fatalf("amount or identity mismatch: %+v, replayed %+v", read, replayed)
	}
	if strings.HasSuffix(expectedDecoder, domain.PairLiquidityDecoderSuffix) {
		verifyNativeHistorySync(t, name, row, want)
	}
	if decoder == domain.NativeOPStackSwapDecoder {
		ref, pools, swaps, err := adapter.ReadComplete(ctx, first.block.Number)
		if err != nil || ref != row.Block || len(pools) != 1 || pools[0].PoolID != pool.ID || pools[0].Stable == nil || !reflect.DeepEqual(swaps, want) {
			t.Fatalf("complete block and pool state: %+v %+v %+v %v (cause: %v)", ref, pools, swaps, err, errors.Unwrap(err))
		}
		facts := evm.SwapJournalFacts(adapter.Chain, pools, []domain.FactBlock{{Block: ref, Swaps: swaps}}, nil)
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: domain.SnapshotRef{Block: row.Block}, Pools: pools}, NormalizedFacts: facts}
		if facts == nil || facts.DecoderVersion != decoder || unit.ValidateFacts() != nil {
			t.Fatalf("journal rejected native Swap facts: %+v", facts)
		}
		pools[0].Protocol = "aerodrome-slipstream"
		if err := unit.ValidateFacts(); err == nil || err.Error() != "FACT_POOL_SCOPE" {
			t.Fatalf("journal accepted an unrelated pool profile: %v", err)
		}
	}
	if decoder == domain.NativeSlipstreamSwapDecoder {
		state := want[len(want)-1].Concentrated
		pools := []domain.Pool{{ChainKey: chain, PoolID: pool.ID, Protocol: pool.Protocol, Token0: pool.Token0,
			Token1: pool.Token1, SlipstreamContext: &domain.SlipstreamState{Core: &domain.V3State{
				SqrtPriceX96: state.SqrtPriceX96, Tick: state.Tick, Liquidity: state.Liquidity,
			}}}}
		facts := evm.SwapJournalFacts(adapter.Chain, pools, read.Blocks, nil)
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: domain.SnapshotRef{Block: row.Block}, Pools: pools}, NormalizedFacts: facts}
		if err := unit.ValidateFacts(); facts == nil || facts.DecoderVersion != decoder+domain.CLSwapStateDecoderSuffix || err != nil {
			t.Fatalf("journal rejected native Slipstream facts: %v", err)
		}
		unit.NormalizedFacts.DecoderVersion = domain.NativeUniswapV3SwapDecoder + domain.CLSwapStateDecoderSuffix
		if err := unit.ValidateFacts(); err == nil || err.Error() != "FACT_POOL_SCOPE" {
			t.Fatalf("legacy Uniswap V3 scope accepted a Slipstream pool: %v", err)
		}
	}
	if decoder == domain.LegacyV2SwapDecoder || decoder == domain.AvalancheLFJHistoryDecoder || decoder == domain.NativeArbitrumSushiSwapDecoder {
		var witness []evm.Log
		if err := json.Unmarshal(fixture["witness_logs"], &witness); err != nil || len(witness) != len(want) {
			t.Fatalf("independent log observation: %d logs, %v", len(witness), err)
		}
		var receipts []evm.Receipt
		if err := json.Unmarshal(fixture["receipts"], &receipts); err != nil {
			t.Fatal(err)
		}
		for i, expected := range want {
			log := witness[i]
			position := fmt.Sprintf("0x%x", expected.LogIndex)
			if log.Address != pool.ID || log.Removed || log.TxHash != expected.TxHash || log.Index != position ||
				log.TxIndex != fmt.Sprintf("0x%x", expected.TxIndex) || log.BlockHash != row.Block.Hash ||
				expected.TxIndex >= uint64(len(receipts)) ||
				!slices.ContainsFunc(receipts[expected.TxIndex].Logs, func(candidate evm.Log) bool {
					return candidate.Address == pool.ID && candidate.Index == position && candidate.Data == log.Data &&
						slices.Equal(candidate.Topics, log.Topics)
				}) {
				t.Fatalf("independent log %s disagrees with native receipts", position)
			}
		}
	}
	if decoder == domain.NativeArbitrumSushiSwapDecoder {
		pools := []domain.Pool{{ChainKey: chain, PoolID: pool.ID, Protocol: pool.Protocol, Token0: pool.Token0, Token1: pool.Token1,
			Reserve0: row.Liquidity[0].Amount0, Reserve1: row.Liquidity[0].Amount1,
			V2: &domain.V2State{Factory: pool.V2.ExpectedFactory, CodeSHA256: pool.V2.ExpectedCodeSHA256}}}
		facts := evm.SwapJournalFacts(adapter.Chain, pools, read.Blocks, nil)
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: domain.SnapshotRef{Block: row.Block}, Pools: pools}, NormalizedFacts: facts}
		if err := unit.ValidateFacts(); facts == nil || facts.DecoderVersion != expectedDecoder || err != nil {
			t.Fatalf("journal rejected admitted Sushi Swap facts: %v", err)
		}
		pools[0].V2.CodeSHA256 = strings.Repeat("a", 64)
		if err := unit.ValidateFacts(); err == nil || err.Error() != "FACT_POOL_SCOPE" {
			t.Fatalf("journal accepted unqualified Sushi runtime: %v", err)
		}
	}
	if decoder == domain.AvalancheLFJHistoryDecoder {
		bin := *want[len(want)-1].LFJBinID
		parameters := new(big.Int).Lsh(new(big.Int).SetUint64(uint64(bin)), 232)
		pools := []domain.Pool{{ChainKey: chain, PoolID: pool.ID, Protocol: pool.Protocol, Token0: pool.Token0,
			Token1: pool.Token1, Lfj: &domain.LfjState{Parameters: domain.Amount(parameters.String())}}}
		facts := domain.FactBatch{SchemaVersion: 1, DecoderVersion: evm.AvalancheSettlementSwapDecoder(adapter.Chain), Blocks: read.Blocks}
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: domain.Snapshot{Reference: domain.SnapshotRef{Block: row.Block}, Pools: pools}, NormalizedFacts: &facts}
		if err := unit.ValidateFacts(); facts.DecoderVersion != domain.AvalancheLFJSettlementDecoder || err != nil {
			t.Fatalf("journal rejected native LFJ facts: %v", err)
		}
		for _, mismatch := range []struct{ decoder, code string }{
			{domain.AvalancheLFJHistoryDecoder, "FACT_POOL_SCOPE"},
			{domain.AvalancheSettlementDecoder, "FACT_LFJ_BIN_ID"},
		} {
			facts.DecoderVersion = mismatch.decoder
			if err := unit.ValidateFacts(); err == nil || err.Error() != mismatch.code {
				t.Fatalf("journal accepted LFJ facts with %s: %v", mismatch.decoder, err)
			}
		}
	}
}

func serveNativeServiceFixture(t *testing.T, f *nativeServiceFixture) *nativeServiceFixture {
	t.Helper()
	heights := map[string]string{f.chain.Genesis: "0x0"}
	for _, raw := range f.headers {
		var header evm.RawBlock
		if err := json.Unmarshal(raw, &header); err != nil {
			t.Fatal(err)
		}
		if header.Hash != "" && header.Number != "" {
			heights[header.Hash] = header.Number
		}
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var q struct {
			ID     any
			Method string
			Params []json.RawMessage
		}
		if e := json.NewDecoder(r.Body).Decode(&q); e != nil {
			t.Error(e)
			return
		}
		var result any
		switch q.Method {
		case "eth_chainId":
			id, _ := strconv.ParseUint(strings.TrimPrefix(f.chain.Key, "evm:"), 10, 64)
			result = fmt.Sprintf("0x%x", id)
		case "eth_getBlockByNumber", "eth_getBlockByHash":
			var tag string
			var full bool
			json.Unmarshal(q.Params[0], &tag)
			json.Unmarshal(q.Params[1], &full)
			if q.Method == "eth_getBlockByHash" {
				if parent, ok := f.feeParents[tag]; ok && !full {
					result = parent
					break
				}
				tag = heights[tag]
			}
			if tag == "0x0" {
				result = map[string]string{"hash": f.chain.Genesis}
			} else if full {
				if tag == f.block.Number && f.rejectNextFullRead.Swap(false) {
					w.WriteHeader(http.StatusServiceUnavailable)
					json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": q.ID, "error": map[string]int{"code": -32000}})
					return
				}
				result = f.full[tag]
			} else {
				result = f.headers[tag]
			}
		case "eth_getBlockReceipts":
			var selector string
			json.Unmarshal(q.Params[0], &selector)
			result = f.receipts[selector]
		case "eth_getCode", "eth_call":
			var anchor struct {
				BlockHash        string `json:"blockHash"`
				RequireCanonical bool   `json:"requireCanonical"`
			}
			if len(q.Params) != 2 || json.Unmarshal(q.Params[1], &anchor) != nil || anchor.BlockHash != f.block.Hash || !anchor.RequireCanonical {
				t.Errorf("unbound fixture state request %s", q.Method)
				break
			}
			var selector string
			if q.Method == "eth_getCode" {
				json.Unmarshal(q.Params[0], &selector)
			} else {
				var call struct{ To, Data string }
				json.Unmarshal(q.Params[0], &call)
				selector = call.To + ":" + call.Data
			}
			state, ok := f.state[q.Method+":"+selector]
			if !ok {
				t.Errorf("unrecorded fixture state request %s", q.Method)
			}
			result = state
		default:
			t.Errorf("unexpected public native method %s", q.Method)
		}
		json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": q.ID, "result": result})
	}))
	t.Cleanup(server.Close)
	f.client = rpc.New([]string{server.URL}, 10*time.Second, 16<<20)
	return f
}
func nativeServiceCatalog(t *testing.T, f *nativeServiceFixture) *CatalogRuntime {
	t.Helper()
	archive, e := ingest.OpenArchive(filepath.Join(t.TempDir(), "raw"), ingest.ArchiveLimits{MaxBytes: 64 << 20, MaxRecords: 64, MaxRecordBytes: 16 << 20})
	if e != nil {
		t.Fatal(e)
	}
	t.Cleanup(func() { archive.Close() })
	return &CatalogRuntime{
		options: CatalogRuntimeOptions{
			Chain: f.chain, Client: f.client, Archive: archive,
			Config:     config.DynamicCatalogConfig{TimeoutMS: 10000, MaxBytes: 16 << 20, MaxReceipts: 4096, MaxLogs: 10000},
			CheckFence: func(ctx context.Context, _ CatalogFence) error { return ctx.Err() },
		},
		client: f.client,
		active: true,
		anchor: ingest.CatalogAnchor{Chain: f.chain.Key, Height: f.height(t), Hash: f.block.Hash},
	}
}
func TestNativeFactoryActualPublicProofNormalAndReplay(t *testing.T) {
	factoryEvents := map[string]struct {
		receiptCount, txIndex int
		logIndex              uint64
		tx, factory, pool     string
		topic                 string
	}{
		"base-factory": {36, 27, 209, "0xce23732520bfac67812d4298a866787e4637490258f266a4c18b4077b68c9c52",
			"0x33128a8fc17869897dce68ed026d694621f6fdfd", "93777dc499bba92da3df070b3c7bc77a8f428421", ingest.V3PoolCreatedTopic},
		"aerodrome-factory": {8, 7, 113, "0x913e467aaf17e9bbe2ddfc35b2d35021e48e22df9ad6910d697e6f6a372cc0f2",
			"0x420dd381b31aef6683db6b902084cb0ffece40da", "cdac0d6c6c59727a65f871236188350531885c43", ingest.SolidlyPoolCreatedTopic},
		"velodrome-factory": {14, 12, 102, "0xb59b0210adfc75272a0731dd501dd64be37b87e75bad86fed0df7a6ad6e84de8",
			"0xf1046053aa5682b4f9a81b5481394da16be5ff5a", "f4f2657ae744354baca871e56775e5083f7276ab", ingest.SolidlyPoolCreatedTopic},
		"optimism-factory": {30, 24, 38, "0xe8b4ff2090c98267e801160783348605b85e7a89a26f8aaab4a0ed25f213039c",
			"0x1f98431c8ad98523631ae4a59f267346ea31f984", "19ad42fc33e7975bdde67005a6edfbe3a7e85595", ingest.V3PoolCreatedTopic},
		"polygon-factory": {60, 52, 573, "0x9171e7c14c15da8839cea5a49692f293deff1432391e59588132cd9120205798",
			"0x1f98431c8ad98523631ae4a59f267346ea31f984", "348aee207a4cab7600dc6a26f246ac079eb37eae", ingest.V3PoolCreatedTopic},
		"arbitrum-factory": {8, 4, 9, "0x2c6ca3e60d89df89174a6e57c47373ccaae8d92a500f0c0451a0fbd36618c63c",
			"0x1f98431c8ad98523631ae4a59f267346ea31f984", "98eb23a08a168b977cea3e089795d3957f336163", ingest.V3PoolCreatedTopic},
		"avalanche-factory": {7, 2, 6, "0xbe957aca9417aa9700dfb82784e211758719ad54416f8007b0f05045b94d6883",
			"0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad", "bfb8a72d418fa1fb10f8bfe984435f9cb50c749c", ingest.V3PoolCreatedTopic},
		"bsc-factory": {68, 46, 188, "0x1ba9a7caa2600bf4db6ad4bf33793a655cba5731b257ca1567f079082c5a44d7",
			"0xca143ce32fe78f1f7019d7d551a6402fc5350c73", "b0c97eb8edc603d8d2c2a767b163f7610d10847b", ingest.V2PairCreatedTopic},
		"bsc-v3-factory": {59, 37, 120, "0xc06ac7f376f2c05d174decdbf0ad01fcc2b7a8262389a0a7650925750bfe2b17",
			"0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865", "1a75c76c3eafdfa62fc7dc4e58121134e50e25d9", ingest.V3PoolCreatedTopic},
	}
	for _, name := range []string{"avalanche-current", "avalanche-factory", "arbitrum-current", "arbitrum-factory", "ethereum-factory", "ethereum-v2-factory", "base-factory", "aerodrome-factory", "velodrome-factory", "optimism-factory", "polygon-factory", "bsc-factory", "bsc-v3-factory", "polygon-synthetic"} {
		t.Run(name, func(t *testing.T) {
			f := nativeServicePublicFixture(t, name)
			r := nativeServiceCatalog(t, f)
			ctx := context.Background()
			height := f.height(t)
			if candidates, e := r.DiscoverHeight(ctx, ingest.CatalogOnline, height); e != nil || len(candidates) != 0 {
				t.Fatalf("normal discovery: %v %v", candidates, e)
			}
			a := evm.Adapter{Client: f.client, Chain: f.chain}
			b, e := a.Block(ctx, f.block.Number)
			if e != nil {
				t.Fatal(e)
			}
			b, receipts, e := a.ReadQualifiedReceipts(ctx, b, false)
			if e != nil {
				t.Fatal(e)
			}
			raw, e := json.Marshal(factoryHTTPProof{Header: b, Receipts: receipts})
			if e != nil {
				t.Fatal(e)
			}
			var proof factoryHTTPProof
			if e = json.Unmarshal(raw, &proof); e != nil {
				t.Fatal(e)
			}
			if proof.NativeEvidence == nil || proof.NativeSemanticsID == "" {
				t.Fatal("normal callback archive lost native successor/system evidence")
			}
			if len(f.feeParents) != 0 {
				parent := proof.NativeEvidence.OPFeeParent
				if f.chain.Key == "evm:1" {
					parent = proof.NativeEvidence.EthereumFeeParent
				}
				if len(parent) == 0 {
					t.Fatal("normal factory archive lost the native fee parent")
				}
			}
			projected, e := r.projectHTTPProofContext(ctx, proof)
			if e != nil {
				t.Fatal(e)
			}
			projected.Raw, e = r.options.Archive.Put(ingest.Owner{Chain: f.chain.Key, Height: height, Hash: f.block.Hash, ProviderID: "public-native-test"}, raw)
			if e != nil {
				t.Fatal(e)
			}
			if e = r.verifyHTTPBlock(ctx, f.client, projected); e != nil {
				t.Fatal("archive replay", e)
			}
			if event, ok := factoryEvents[name]; ok {
				if len(projected.Receipts) != event.receiptCount {
					t.Fatalf("receipt count = %d, want %d", len(projected.Receipts), event.receiptCount)
				}
				receipt := projected.Receipts[event.txIndex]
				if receipt.TransactionHash != event.tx {
					t.Fatalf("unexpected pool creation transaction: %s", receipt.TransactionHash)
				}
				found := false
				topics, poolOffset := 4, 26
				if event.topic == ingest.V2PairCreatedTopic {
					topics = 3
				}
				if event.topic == ingest.V3PoolCreatedTopic {
					poolOffset = 90
				}
				for _, log := range receipt.Logs {
					if log.LogIndex == event.logIndex && log.Address == event.factory &&
						len(log.Topics) == topics && log.Topics[0] == event.topic &&
						len(log.Data) == 130 && log.Data[poolOffset:poolOffset+40] == event.pool {
						found = true
						break
					}
				}
				if !found {
					t.Fatal("pool creation event missing from the verified receipt")
				}
			}
			if name == "arbitrum-current" {
				if len(proof.Receipts) == 0 || proof.Receipts[0].Type != "0x6a" {
					t.Fatal("captured ArbOS system receipt missing")
				}
				altered := proof
				altered.Receipts = append([]evm.Receipt(nil), proof.Receipts...)
				altered.Receipts[0].Type = "0x2"
				if e = r.verifyFactoryHTTPProof(ctx, altered); e == nil {
					t.Fatal("rewritten ArbOS system receipt passed replay")
				}
			}
			proof.NativeEvidence = nil
			if e = r.verifyFactoryHTTPProof(ctx, proof); e == nil {
				t.Fatal("missing native proof passed replay")
			}
		})
	}
}

func TestNativePancakeBscLmHistory(t *testing.T) {
	const pool = "0x36696169c63e42cd08ce11f5deebbcebae652050"
	type historyBlock struct {
		height        uint64
		hash, pointer string
		receipts      int
	}
	rows := []historyBlock{
		{26970848, "0xc4264785a6b7e87fd2eae9b579a9668e53d5306510a2b59926147fbe3a4d15d1", "0000000000000000000000000000000000000000", 140},
		{29238255, "0x316e991529944e52844cae54875aec3394195f72627b24f827f28a280955d623", "841382c950a9d3b369520ddba38faa84a2aba24f", 177},
		{29238256, "0x0d672da7b0ce2e296d9c4ad9e61104eb13a75a18bf7be25c8903b5f063b62f1a", "4d67dc640f5327d0e1c7c6537ed8542aaf46cf99", 122},
	}
	for i, row := range rows {
		t.Run(fmt.Sprint(row.height), func(t *testing.T) {
			fixture := readNativeServiceFixture(t, fmt.Sprintf("bsc-pancake-lm-%d", row.height))
			var pointer string
			if err := json.Unmarshal(fixture["lm_pool"], &pointer); err != nil || pointer != "0x"+strings.Repeat("0", 24)+row.pointer {
				t.Fatalf("LM pointer observation: %s %v", pointer, err)
			}
			f := serveNativeServiceFixture(t, nativeServiceFromResults(t, "evm:56", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"]))
			ctx := context.Background()
			a := evm.Adapter{Client: f.client, Chain: f.chain}
			block, err := a.Block(ctx, fmt.Sprintf("0x%x", row.height))
			if err != nil || block.Hash != row.hash || i == 2 && block.ParentHash != rows[1].hash {
				t.Fatalf("historical block identity: %s %v", block.Hash, err)
			}
			block, receipts, err := a.ReadQualifiedReceipts(ctx, block, i != 0)
			if err != nil || len(receipts) != row.receipts {
				t.Fatalf("native receipts: %d %v", len(receipts), err)
			}
			if i != 0 {
				var reads map[string]struct {
					BlockHash, StateRoot, Slot, Value string
				}
				if err := json.Unmarshal(fixture["lm_storage_observations"], &reads); err != nil {
					t.Fatal(err)
				}
				for _, source := range []string{"https://docs-demo.bsc.quiknode.pro", "https://bsc-mainnet.gateway.tatum.io"} {
					read := reads[source]
					if read.BlockHash != block.Hash || read.StateRoot != block.CurrentStateAnchor.StateRoot || read.Slot != "0x10008" || read.Value != pointer {
						t.Fatalf("LM storage observation from %s does not match the historical block and pointer: %+v", source, read)
					}
				}
			}
			runtime := nativeServiceCatalog(t, f)
			proof := factoryHTTPProof{Header: block, Receipts: receipts}
			raw, err := json.Marshal(proof)
			if err != nil {
				t.Fatal(err)
			}
			if err := json.Unmarshal(raw, &proof); err != nil {
				t.Fatal(err)
			}
			verified, err := runtime.projectHTTPProofContext(ctx, proof)
			if err != nil {
				t.Fatal(err)
			}
			switch i {
			case 0:
				const factory = "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865"
				r := verified.Receipts[84]
				if r.TransactionHash != "0xbed617f015bfb62692bee94b023a77ccfce4d7f8dc7e1ec0fdd38609cc08de91" {
					t.Fatal("creation transaction missing")
				}
				for _, log := range r.Logs {
					if log.Address == factory && log.LogIndex == 165 && len(log.Topics) == 4 && log.Topics[0] == ingest.V3PoolCreatedTopic && strings.HasSuffix(log.Data, pool[2:]) {
						return
					}
				}
				t.Fatal("V3 pool creation log missing")
			case 2:
				r := verified.Receipts[60]
				if r.TransactionHash != "0xd802e45197ff28c19ae20dfa696e2a8d800af3a38576250d8077d384ce4dcfe9" {
					t.Fatal("LM migration transaction missing")
				}
				for _, log := range r.Logs {
					if log.Address == pool && log.LogIndex == 186 && len(log.Topics) == 1 && log.Topics[0] == "0x29983690a85a11696ce8a357993744f8d5a74fde14653e517cc2f8608a7235e9" && log.Data == pointer {
						return
					}
				}
				t.Fatal("LM migration log missing")
			}
		})
	}
}

func TestNativePancakeBscLmHistoricalPointerProofs(t *testing.T) {
	proofRPC := strings.TrimSpace(os.Getenv("XONE_BSC_LM_ARCHIVE_PROOF_RPC"))
	if proofRPC == "" {
		t.Skip("requires XONE_BSC_LM_ARCHIVE_PROOF_RPC with historical eth_getProof")
	}
	const pool = "0x36696169c63e42cd08ce11f5deebbcebae652050"
	const poolCode = "0xd7248234db5666b9ac33c1a14bfc68453197ce8708dae5c1306467a43f5da4d8"
	const slot = "0x0000000000000000000000000000000000000000000000000000000000010008"
	for _, row := range []struct {
		height  uint64
		pointer string
	}{
		{29238255, "841382c950a9d3b369520ddba38faa84a2aba24f"},
		{29238256, "4d67dc640f5327d0e1c7c6537ed8542aaf46cf99"},
	} {
		t.Run(fmt.Sprint(row.height), func(t *testing.T) {
			fixture := readNativeServiceFixture(t, fmt.Sprintf("bsc-pancake-lm-%d", row.height))
			f := serveNativeServiceFixture(t, nativeServiceFromResults(t, "evm:56", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"]))
			a := evm.Adapter{Client: f.client, Chain: f.chain}
			ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
			defer cancel()
			block, err := a.Block(ctx, fmt.Sprintf("0x%x", row.height))
			if err != nil {
				t.Fatal(err)
			}
			block, _, err = a.ReadQualifiedReceipts(ctx, block, true)
			if err != nil {
				t.Fatal(err)
			}
			// The retained fixture establishes the native body, receipts and state
			// root. Only the account proof is read from the dedicated archival RPC.
			a.Chain.ProofRPCURL = proofRPC
			proof, err := a.ReadNativeContractAccountProof(ctx, block, pool, []string{slot})
			if err != nil {
				t.Fatal(err)
			}
			value, err := proof.StorageValue(slot)
			if err != nil || !proof.Account.Exists || proof.Account.CodeHash != poolCode ||
				value != "0x"+row.pointer {
				t.Fatalf("historical LM pointer proof does not match pool runtime and storage: %s %v", value, err)
			}
		})
	}
}

func TestNativeFactoryActualPublicRejectsWrongSuccessorAndAffectedSystem(t *testing.T) {
	for _, name := range []string{"avalanche-current", "avalanche-factory", "polygon-synthetic"} {
		t.Run(name, func(t *testing.T) {
			f := nativeServicePublicFixture(t, name)
			r := nativeServiceCatalog(t, f)
			ctx := context.Background()
			a := evm.Adapter{Client: f.client, Chain: f.chain}
			b, e := a.Block(ctx, f.block.Number)
			if e != nil {
				t.Fatal(e)
			}
			b, receipts, e := a.ReadQualifiedReceipts(ctx, b, false)
			if e != nil {
				t.Fatal(e)
			}
			raw, _ := json.Marshal(factoryHTTPProof{Header: b, Receipts: receipts})
			var proof factoryHTTPProof
			json.Unmarshal(raw, &proof)
			if f.chain.Key == "evm:43114" {
				proof.NativeEvidence.SAE.Headers = proof.NativeEvidence.SAE.Headers[:1]
			} else {
				r.options.Config.Sources = []config.FactoryDeployment{{Address: "0x1fdeaf938267ca43388ed1fdb879eaf91e920c7a", Since: 1, Version: ingest.UniswapV2Factory}}
			}
			if e = r.verifyFactoryHTTPProof(ctx, proof); e == nil {
				t.Fatal("unproven native factory scope accepted")
			}
		})
	}
}
