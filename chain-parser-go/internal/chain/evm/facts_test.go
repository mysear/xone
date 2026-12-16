package evm

import (
	"compress/gzip"
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"os"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type panicDecoderContext struct{ context.Context }

func (panicDecoderContext) Err() error { panic("private input") }

func TestBlockDecoderPanicDiscardsPartialFacts(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 100}
	pools := []config.PoolConfig{{Protocol: "uniswap-v2"}}
	facts, err := decodeBlockFacts(panicDecoderContext{t.Context()}, block, nil, pools, domain.LegacyV2SwapDecoder)
	if err == nil || err.Error() != "DECODER_PANIC" || facts.Block != (domain.BlockRef{}) ||
		facts.Swaps != nil || facts.Liquidity != nil || facts.NativeV3 != nil {
		t.Fatal(facts, err)
	}
}

func TestSwapFactsUseFullReceiptPositionAndRawIntegerAmounts(t *testing.T) {
	b := domain.BlockRef{ChainKey: "evm:31337", Number: 100, Hash: "0x" + strings.Repeat("1", 64), ParentHash: "0x" + strings.Repeat("0", 64), TimestampMS: 1000}
	pool := config.PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: "uniswap-v2", Token0: "A", Token1: "B"}
	log := Log{Address: pool.ID, BlockHash: b.Hash, TxHash: "0x" + strings.Repeat("a", 64), TxIndex: "0x0", Index: "0x3", Topics: []string{V2SwapTopic, "0x" + strings.Repeat("0", 64), "0x" + strings.Repeat("0", 64)}, Data: "0x" + fmt.Sprintf("%064x%064x%064x%064x", 10, 0, 0, 20)}
	facts, e := DecodeSwapFacts(b, []Receipt{{Logs: []Log{log}}}, []config.PoolConfig{pool})
	if e != nil || len(facts) != 1 {
		t.Fatal(facts, e)
	}
	if facts[0].EventID != domain.SwapEventID(b, 0, 3) || facts[0].Amount0In != "10" || facts[0].Amount1Out != "20" {
		t.Fatal(facts)
	}
	log.Data = "0x01"
	if _, e = DecodeSwapFacts(b, []Receipt{{Logs: []Log{log}}}, []config.PoolConfig{pool}); e == nil {
		t.Fatal("malformed swap silently skipped")
	}
}

func TestEthereumCompleteV2JournalKeepsSwapsWithVersionedCoverage(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 100, Hash: "0x" + strings.Repeat("1", 64), ParentHash: "0x" + strings.Repeat("0", 64), TimestampMS: 1000}
	pool := config.PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: domain.V2CompleteProtocol, Token0: "A", Token1: "B"}
	log := Log{Address: pool.ID, BlockHash: block.Hash, TxHash: "0x" + strings.Repeat("a", 64), TxIndex: "0x1", Index: "0x3", Topics: []string{V2SwapTopic, "0x" + strings.Repeat("0", 64), "0x" + strings.Repeat("0", 64)}, Data: "0x" + fmt.Sprintf("%064x%064x%064x%064x", 10, 0, 0, 20)}
	sync := log
	sync.Index, sync.Topics, sync.Data = "0x2", []string{v2SyncTopic}, fmt.Sprintf("0x%064x%064x", 110, 180)
	receipts := []Receipt{{TxHash: log.TxHash, Logs: []Log{sync, log}}}
	chain := config.Chain{Key: block.ChainKey, BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{pool}}
	historyVersion := HistorySwapDecoderVersion(chain)
	if want := domain.LegacyV2SwapDecoder + domain.PairLiquidityDecoderSuffix; historyVersion != want {
		t.Fatalf("history decoder = %q, want %q", historyVersion, want)
	}
	history, err := decodeBlockFacts(t.Context(), block, receipts, chain.Pools, historyVersion)
	if err != nil || len(history.Swaps) != 1 || len(history.Liquidity) != 1 {
		t.Fatal(history, err)
	}
	if after := history.Liquidity[0]; after.Kind != "SYNC" || after.LogIndex != 2 || after.Amount0 != "110" || after.Amount1 != "180" {
		t.Fatal("wrong history reserve projection", after)
	}
	pools := []domain.Pool{{ChainKey: block.ChainKey, PoolID: pool.ID, Protocol: pool.Protocol, V2: &domain.V2State{Swap: &domain.V2SwapState{}}}}
	blocks := []domain.FactBlock{{Block: block, Swaps: history.Swaps}}
	if got := SwapJournalFacts(chain, pools, blocks, nil); got != nil {
		t.Fatal("legacy archive acquired new journal facts", got)
	}
	chain.V2CompleteJournal = true
	got := SwapJournalFacts(chain, pools, blocks, nil)
	if got == nil || got.DecoderVersion != domain.NativeEthereumV2SwapDecoder || len(got.Blocks[0].Swaps) != 1 || got.Blocks[0].Swaps[0] != history.Swaps[0] {
		t.Fatal(got)
	}
	if err := got.Validate("BLOCK_COMMIT", block); err != nil {
		t.Fatal(err)
	}
	if HistorySwapDecoderVersion(chain) != historyVersion {
		t.Fatal("online journal changed history decoder identity")
	}
	legacy, err := decodeBlockFacts(t.Context(), block, receipts, chain.Pools, domain.LegacyV2SwapDecoder)
	if err != nil || len(legacy.Swaps) != 1 || legacy.Swaps[0] != history.Swaps[0] || len(legacy.Liquidity) != 0 {
		t.Fatal("legacy archive layout changed", legacy, err)
	}
}

func TestPancakeV3FactABIAndMixedScope(t *testing.T) {
	const factory = "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865"
	v2 := config.PoolConfig{Protocol: "pancake-v2", V2: &config.V2PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: strings.Repeat("a", 64)}}
	v3 := config.PoolConfig{Protocol: "pancake-v3", V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: strings.Repeat("b", 64)}}
	chain := config.Chain{Key: "evm:56", BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{v2, v3}}
	if version := swapDecoderVersion(chain); domain.SettlementDecoderBase(version) != domain.NativeBNBV2SwapDecoder {
		t.Fatal(version)
	}
	chain.PancakeV3Journal = true
	version := swapDecoderVersion(chain)
	if domain.SettlementDecoderBase(version) != domain.NativeBNBPancakeSwapDecoder || !swapFactPool(chain.Key, v2, version) || !swapFactPool(chain.Key, v3, version) {
		t.Fatal("mixed V2/V3 coverage", version)
	}
	if swap := SwapJournalDecoder(chain, []domain.Pool{{ChainKey: chain.Key, Protocol: v2.Protocol, V2: &domain.V2State{}}, {ChainKey: chain.Key, Protocol: v3.Protocol, V3: &domain.V3State{}}}); swap != domain.NativeBNBPancakeSwapDecoder {
		t.Fatal("journal uses a different fact version", swap)
	}
	chain.Key = "evm:1"
	if swapDecoderVersion(chain) != domain.LegacyV2SwapDecoder {
		t.Fatal("enabled BSC Swap outside BSC")
	}
	raw, err := hex.DecodeString(strings.Repeat("f", 62) + "f8" + fmt.Sprintf("%064x%064x%064x%064x%064x%064x", 12, 10, 11, 1, 0, 2))
	if err != nil {
		t.Fatal(err)
	}
	if amounts, err := decodeSwapAmounts(raw, pancakeV3SwapTopic); err != nil || amounts != ([4]domain.Amount{"0", "12", "8", "0"}) {
		t.Fatal(amounts, err)
	}
	if _, err := decodeSwapAmounts(raw[:160], pancakeV3SwapTopic); err == nil {
		t.Fatal("accepted Uniswap-width data under the Pancake topic")
	}
	for _, index := range []int{64, 96, 128, 160, 192} {
		invalid := append([]byte(nil), raw...)
		invalid[index] = 1
		if _, err := decodeSwapAmounts(invalid, pancakeV3SwapTopic); err == nil {
			t.Fatalf("accepted noncanonical word at byte %d", index)
		}
	}
}

func TestPancakeV3ProtocolFeesFollowInputOnMinedBSCReceipts(t *testing.T) {
	file, err := os.Open("../../../test/fixtures/native-catalog-replay/bsc-pancake-v3-136939292.json.gz")
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	compressed, err := gzip.NewReader(file)
	if err != nil {
		t.Fatal(err)
	}
	defer compressed.Close()
	var fixture struct {
		Block    RawBlock  `json:"block"`
		Receipts []Receipt `json:"receipts"`
	}
	if err := json.NewDecoder(io.LimitReader(compressed, 8<<20)).Decode(&fixture); err != nil {
		t.Fatal(err)
	}
	if fixture.Block.Hash != "0xfcdaaccf0237495a5957bb415be2728229f5272b33f4bf8b071ae50a06ba34e5" || len(fixture.Receipts) != 128 {
		t.Fatal("unexpected BSC receipt fixture")
	}
	if err := VerifyReceiptRoot(t.Context(), fixture.Block, fixture.Receipts); err != nil {
		t.Fatal(err)
	}
	for _, sample := range []struct {
		pool, logIndex string
		inputToken     int
		amounts        [4]domain.Amount
		fee            string
	}{
		{"0x4f31fa980a675570939b737ebdde0471a4be40eb", "0x12", 0,
			[4]domain.Amount{"692545782304186436232", "0", "0", "691404829627035266116"}, "117732782991711694"},
		{"0x172fcd41e0913e95784454622d1c3724f546f849", "0x81", 1,
			[4]domain.Amount{"0", "78930482627504", "44790768909628889", "0"}, "2604705926"},
	} {
		t.Run(sample.logIndex, func(t *testing.T) {
			var raw []byte
			for _, receipt := range fixture.Receipts {
				for _, log := range receipt.Logs {
					if log.Address != sample.pool || log.Index != sample.logIndex || len(log.Topics) == 0 || log.Topics[0] != pancakeV3SwapTopic {
						continue
					}
					decoded, err := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
					if err != nil {
						t.Fatal(err)
					}
					raw = decoded
				}
			}
			amounts, err := decodeSwapAmounts(raw, pancakeV3SwapTopic)
			if err != nil || amounts != sample.amounts {
				t.Fatalf("mined swap: got %v, want %v, error %v", amounts, sample.amounts, err)
			}
			inputFeeOffset := 160 + sample.inputToken*32
			outputFeeOffset := 160 + (1-sample.inputToken)*32
			if fee := new(big.Int).SetBytes(raw[inputFeeOffset : inputFeeOffset+32]); fee.String() != sample.fee {
				t.Fatalf("mined fee: got %s, want %s", fee, sample.fee)
			}
			input := sample.amounts[sample.inputToken].Big()
			mutated := append([]byte(nil), raw...)
			input.FillBytes(mutated[inputFeeOffset : inputFeeOffset+32])
			if _, err := decodeSwapAmounts(mutated, pancakeV3SwapTopic); err != nil {
				t.Fatalf("fee equal to input: %v", err)
			}
			new(big.Int).Add(input, big.NewInt(1)).FillBytes(mutated[inputFeeOffset : inputFeeOffset+32])
			if _, err := decodeSwapAmounts(mutated, pancakeV3SwapTopic); err == nil || err.Error() != "SWAP_ABI_PANCAKE_V3_FEES" {
				t.Fatalf("fee larger than input: %v", err)
			}
			copy(mutated, raw)
			mutated[outputFeeOffset+31] = 1
			if _, err := decodeSwapAmounts(mutated, pancakeV3SwapTopic); err == nil || err.Error() != "SWAP_ABI_PANCAKE_V3_FEES" {
				t.Fatalf("fee on output token: %v", err)
			}
			clear(mutated[:64])
			clear(mutated[160:])
			if zero, err := decodeSwapAmounts(mutated, pancakeV3SwapTopic); err != nil || zero != ([4]domain.Amount{"0", "0", "0", "0"}) {
				t.Fatalf("zero swap: %v, %v", zero, err)
			}
			mutated[inputFeeOffset+31] = 1
			if _, err := decodeSwapAmounts(mutated, pancakeV3SwapTopic); err == nil || err.Error() != "SWAP_ABI_PANCAKE_V3_FEES" {
				t.Fatalf("fee on zero input: %v", err)
			}
		})
	}
}

func TestUniswapV3JournalPreservesLegacyScopeAndIncludesCompleteV2(t *testing.T) {
	chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, V2CompleteJournal: true}
	v3 := config.PoolConfig{ID: "v3", Protocol: "uniswap-v3", V3: &config.V3PoolConfig{
		ExpectedFactory: "0x1f98431c8ad98523631ae4a59f267346ea31f984", ExpectedCodeSHA256: strings.Repeat("a", 64)}}
	chain.Pools = []config.PoolConfig{{ID: "v2", Protocol: domain.V2CompleteProtocol}, v3}
	poolV2 := domain.Pool{ChainKey: chain.Key, PoolID: "v2", Protocol: domain.V2CompleteProtocol, V2: &domain.V2State{Swap: &domain.V2SwapState{}}}
	poolV3 := domain.Pool{ChainKey: chain.Key, PoolID: "v3", Protocol: "uniswap-v3", V3: &domain.V3State{}}
	pools := []domain.Pool{poolV2, poolV3}
	legacyHistory := domain.LegacyV2SwapDecoder + domain.PairLiquidityDecoderSuffix
	if version := SwapJournalDecoder(chain, pools); version != domain.NativeEthereumV2SwapDecoder || HistorySwapDecoderVersion(chain) != legacyHistory {
		t.Fatal("unexpected V2 decoder", version, HistorySwapDecoderVersion(chain))
	}
	legacyDataset, err := HistoryDatasetID(chain)
	if err != nil {
		t.Fatal(err)
	}
	chain.UniswapV3Journal = true
	version := HistorySwapDecoderVersion(chain)
	if version != domain.NativeUniswapV3SwapDecoder+domain.PairLiquidityDecoderSuffix+domain.CLLiquidityDecoderSuffix+domain.CLSwapStateDecoderSuffix+domain.CLInitializationDecoderSuffix ||
		!swapFactPool(chain.Key, v3, version) || !swapFactPool(chain.Key, chain.Pools[0], version) {
		t.Fatal("new scope did not cover both admitted protocols", version)
	}
	currentDataset, err := HistoryDatasetID(chain)
	if err != nil || currentDataset == legacyDataset {
		t.Fatal("expanded decoder reused the V2 dataset", err)
	}
	if got, err := historyDatasetID(chain, legacyHistory); err != nil || got != legacyDataset ||
		swapFactPool(chain.Key, v3, legacyHistory) || !swapFactPool(chain.Key, chain.Pools[0], legacyHistory) {
		t.Fatal("expanded scope changed the published V2 pair dataset or eligible pools", got, err)
	}
	withoutV2 := chain
	withoutV2.Pools = []config.PoolConfig{v3}
	if _, err := historyDatasetID(withoutV2, legacyHistory); err == nil {
		t.Fatal("approved pair archive replay without any eligible V2 pool")
	}
	facts := []domain.FactBlock{{Swaps: []domain.SwapFact{{PoolID: "v2"}, {PoolID: "v3"}}}}
	for _, ordered := range [][]domain.Pool{pools, {poolV3, poolV2}} {
		batch := SwapJournalFacts(chain, ordered, facts, nil)
		if batch == nil || batch.DecoderVersion != domain.NativeUniswapV3SwapDecoder || len(batch.Blocks[0].Swaps) != 2 {
			t.Fatalf("mixed journal scope depends on pool order: %+v", batch)
		}
	}
	chain.Key = "evm:43114"
	if got := HistorySwapDecoderVersion(chain); domain.SettlementDecoderBase(got) != domain.NativeAvalancheV3HistoryDecoder {
		t.Fatal("settlement history version changed", got)
	}
}

func TestFullCLJournalDeclaresCoverageInQuietBlock(t *testing.T) {
	chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, UniswapV3Journal: true}
	pools := []domain.Pool{{ChainKey: chain.Key, PoolID: "pool", Protocol: "uniswap-v3", V3: &domain.V3State{}}}
	block := domain.BlockRef{ChainKey: chain.Key, Number: 2, TimestampMS: 1000,
		Hash: "0x" + strings.Repeat("1", 64), ParentHash: "0x" + strings.Repeat("2", 64)}
	blocks := []domain.FactBlock{{Block: block}}
	batch := NativeSwapJournalFacts(chain, pools, blocks, nil)
	if batch == nil || !domain.HasFullCLJournal(batch.DecoderVersion) ||
		domain.SettlementDecoderBase(batch.DecoderVersion) != domain.NativeUniswapV3SwapDecoder {
		t.Fatalf("full coverage declaration: %+v", batch)
	}
	if err := batch.Validate("BLOCK_COMMIT", block); err != nil {
		t.Fatal(err)
	}
	legacy := SwapJournalFacts(chain, pools, blocks, nil)
	if legacy == nil || legacy.DecoderVersion != domain.NativeUniswapV3SwapDecoder {
		t.Fatalf("legacy projection changed: %+v", legacy)
	}
	batch.DecoderVersion = domain.LegacyV2SwapDecoder + domain.FullCLJournalDecoderSuffix
	if err := batch.Validate("BLOCK_COMMIT", block); err == nil {
		t.Fatal("legacy V2 projection asserted complete CL receipts")
	}
}

func TestOPStackSwapJournalPreservesUniswapV3InMixedPoolScope(t *testing.T) {
	identity := "0x420dd381b31aef6683db6b902084cb0ffece40da"
	code := strings.Repeat("a", 64)
	stable := config.PoolConfig{Protocol: "aerodrome-v2-stable", Stable: &config.StablePoolConfig{
		ExpectedFactory: identity, ExpectedCodeSHA256: code,
	}}
	v3 := config.PoolConfig{Protocol: "uniswap-v3", V3: &config.V3PoolConfig{
		ExpectedFactory: identity, ExpectedCodeSHA256: code,
	}}
	chain := config.Chain{Key: "evm:8453", BlockIntegrity: ChainNativeCommitmentsV2,
		UniswapV3Journal: true, Pools: []config.PoolConfig{v3, stable}}
	pools := []domain.Pool{
		{ChainKey: chain.Key, PoolID: "v3", Protocol: v3.Protocol, V3: &domain.V3State{}},
		{ChainKey: chain.Key, PoolID: "aerodrome", Protocol: stable.Protocol, Stable: &domain.StableState{}},
	}
	if got := SwapJournalDecoder(chain, pools); got != domain.NativeUniswapV3SwapDecoder {
		t.Fatalf("existing decoder changed without explicit admission: %s", got)
	}
	chain.OPStackSwapJournal = true
	version := HistorySwapDecoderVersion(chain)
	if domain.SettlementDecoderBase(version) != domain.NativeOPStackSwapDecoder || SwapJournalDecoder(chain, pools) != domain.NativeOPStackSwapDecoder ||
		!swapFactPool(chain.Key, stable, version) || !swapFactPool(chain.Key, v3, version) ||
		swapFactPool("evm:10", stable, version) {
		t.Fatalf("unexpected combined scope: %s", version)
	}
	if got := SwapJournalDecoder(chain, pools[:1]); got != domain.NativeUniswapV3SwapDecoder {
		t.Fatalf("nonadmitted Aerodrome pool changed the published decoder: %s", got)
	}
}

func TestSlipstreamJournalRequiresAdmittedBasePoolAndKeepsMixedFacts(t *testing.T) {
	const factory = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a"
	code := strings.Repeat("a", 64)
	pool := config.PoolConfig{ID: "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59", Protocol: "aerodrome-slipstream",
		V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: code, ExpectedFactoryCodeSHA256: code}}
	stable := config.PoolConfig{Protocol: "aerodrome-v2-volatile", Stable: &config.StablePoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: code}}
	chain := config.Chain{Key: "evm:8453", BlockIntegrity: ChainNativeCommitmentsV2, OPStackSwapJournal: true,
		Pools: []config.PoolConfig{pool, stable}}
	pools := []domain.Pool{
		{ChainKey: chain.Key, Protocol: pool.Protocol, V3: &domain.V3State{}},
		{ChainKey: chain.Key, Protocol: stable.Protocol, Stable: &domain.StableState{}},
	}
	if got := SwapJournalDecoder(chain, pools); got != domain.NativeOPStackSwapDecoder || swapFactPool(chain.Key, pool, got) {
		t.Fatalf("existing archives changed scope: %s", got)
	}
	chain.SlipstreamJournal = true
	version := HistorySwapDecoderVersion(chain)
	if domain.SettlementDecoderBase(version) != domain.NativeSlipstreamSwapDecoder || SwapJournalDecoder(chain, pools) != domain.NativeSlipstreamSwapDecoder ||
		!swapFactPool(chain.Key, stable, version) || !swapFactPool(chain.Key, pool, version) || swapFactPool("evm:10", pool, version) {
		t.Fatalf("unexpected Slipstream scope: %s", version)
	}
	pools[0].Protocol = domain.SlipstreamContextProtocol
	pools[0].V3 = nil
	pools[0].SlipstreamContext = &domain.SlipstreamState{}
	if got := SwapJournalDecoder(chain, pools); got != domain.NativeOPStackSwapDecoder {
		t.Fatalf("missing core state admitted to journal: %s", got)
	}
	pools[0].SlipstreamContext.Core = &domain.V3State{}
	if got := SwapJournalDecoder(chain, pools); got != domain.NativeSlipstreamSwapDecoder {
		t.Fatalf("context profile missing from journal: %s", got)
	}
	pool.V3.ExpectedFactoryCodeSHA256 = ""
	if swapFactPool(chain.Key, pool, version) {
		t.Fatal("unqualified factory admitted to history")
	}
}

func TestAvalancheV3HistorySwapAmountsAndScope(t *testing.T) {
	const (
		poolID = "0xfae3f424a0a47706811521e3ee268f00cfb5c45e"
		// Public Avalanche block 101672460, transaction 2, log 5.
		payload = "0000000000000000000000000000000000000000000000045803232b8df225bd" +
			"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffe14c4976" +
			"00000000000000000000000000000000000000002a8b7335d307ae0000000000" +
			"000000000000000000000000000000000000000000000000137d9666551dfdbe" +
			"fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffc114f"
		// Public Avalanche block 101672190, transaction 4, log 11.
		reversePayload = "fffffffffffffffffffffffffffffffffffffffffffffffd807611f3706e9790" +
			"0000000000000000000000000000000000000000000000000000000011aeeb31" +
			"000000000000000000000000000000000000000000002a8f40cbcc709ea4340b" +
			"000000000000000000000000000000000000000000000000137d9666551dfdbe" +
			"fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffc1156"
	)
	chain := config.Chain{Key: "evm:43114", BlockIntegrity: ChainNativeCommitmentsV2}
	chain.Genesis, _ = knownBodyGenesis(chain.Key)
	legacyID, err := HistoryDatasetID(chain)
	if err != nil {
		t.Fatal(err)
	}
	chain.Pools = []config.PoolConfig{{ID: poolID, Protocol: "uniswap-v3", Token0: "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7", Token1: "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e",
		V3: &config.V3PoolConfig{ExpectedFactory: "0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad", ExpectedCodeSHA256: "c1df88e5f52f9cec10ef7881b4d75c8bce5cebc06d528cc2aa9d91eadbf38eaa"}}}
	version := HistorySwapDecoderVersion(chain)
	newID, err := HistoryDatasetID(chain)
	if err != nil || newID == legacyID || domain.SettlementDecoderBase(version) != domain.NativeAvalancheV3HistoryDecoder {
		t.Fatalf("unexpected version or scope %s %s %v", version, newID, err)
	}
	if oldID, err := historyDatasetID(chain, domain.LegacyV2SwapDecoder); err != nil || oldID != legacyID {
		t.Fatalf("legacy scope changed to %s: %v", oldID, err)
	}
	block := domain.BlockRef{ChainKey: chain.Key, Number: 101672460, Hash: "0x73435f55360cdfe891cdd72e2fea5a7c7ec02af85dc7a63c2c03bccf9e612898"}
	log := Log{Address: poolID, TxHash: "0x9bfa3fb6a454a7a9484735ad91425f0d4e76363134696a66ddec73e49fcbb9c6",
		TxIndex: "0x2", Index: "0x5", Data: "0x" + payload, Topics: []string{v3SwapTopic,
			"0x000000000000000000000000518396844a57e0bf3e6eb6f13f05de96644c8ad9", "0x00000000000000000000000051c72848c68a965f66fa7a88855f9f7784502a7f"}}
	receipts := []Receipt{{Logs: []Log{log}}}
	if old, err := DecodeSwapFacts(block, receipts, chain.Pools); err != nil || len(old) != 0 {
		t.Fatal(old, err)
	}
	facts, err := decodeSwapFacts(block, receipts, chain.Pools, version)
	if err != nil || len(facts) != 1 {
		t.Fatal(facts, err)
	}
	if swap := facts[0]; swap.EventID != domain.SwapEventID(block, 2, 5) || swap.Amount0In != "80128927665078019517" ||
		swap.Amount1Out != "515094154" || swap.Amount1In != "0" || swap.Amount0Out != "0" {
		t.Fatal(swap)
	}
	if state := facts[0].Concentrated; state == nil || state.Tick != -257713 ||
		state.Liquidity != domain.Amount(new(big.Int).SetUint64(0x137d9666551dfdbe).String()) {
		t.Fatal("historical swap lost its concentrated state", state)
	}
	previousVersion, _, _ := domain.SplitConcentratedStateDecoder(version)
	previousID, err := historyDatasetID(chain, previousVersion)
	if err != nil || previousID == newID {
		t.Fatal("previous history dataset lost its identity", previousID, err)
	}
	init := log
	init.Topics = []string{v3InitializeTopic}
	init.Index = "0x4"
	init.Data = "0x" + fmt.Sprintf("%064x%064x", new(big.Int).Lsh(big.NewInt(1), 96), 0)
	receipts[0].TxHash = log.TxHash
	receipts[0].Logs = []Log{init, log}
	decoded, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, version)
	if err != nil || len(decoded.Liquidity) != 1 ||
		decoded.Liquidity[0].Initialization == nil || decoded.Liquidity[0].Initialization.Liquidity != "0" {
		t.Fatal("historical initialization was not projected", decoded.Liquidity, err)
	}
	legacy, err := decodeBlockFacts(context.Background(), block, receipts, chain.Pools, previousVersion)
	if err != nil || len(legacy.Liquidity) != 0 || len(legacy.Swaps) != 1 || legacy.Swaps[0].Concentrated != nil {
		t.Fatal("replay changed the old projection", legacy, err)
	}
	reverse, err := hex.DecodeString(reversePayload)
	if err != nil {
		t.Fatal(err)
	}
	amounts, err := decodeSwapAmounts(reverse, v3SwapTopic)
	if err != nil || amounts != ([4]domain.Amount{"0", "296676145", "46083626399761000560", "0"}) {
		t.Fatal(amounts, err)
	}
	raw, err := hex.DecodeString(payload)
	if err != nil {
		t.Fatal(err)
	}
	raw[128] = 0
	if _, err = decodeSwapAmounts(raw, v3SwapTopic); err == nil {
		t.Fatal("accepted a noncanonical tick word")
	}
}

func TestSushiV2JournalExtendsArbitrumScopeWithoutChangingTheOldDataset(t *testing.T) {
	const factory = "0xc35dadb65012ec5796536bd9864ed8773abc74c4"
	const code = "fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0"
	sushi := config.PoolConfig{ID: "0x" + strings.Repeat("1", 40), Protocol: "sushiswap-v2",
		V2: &config.V2PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: code}}
	v3 := config.PoolConfig{ID: "0x" + strings.Repeat("2", 40), Protocol: "uniswap-v3",
		V3: &config.V3PoolConfig{ExpectedFactory: factory, ExpectedCodeSHA256: strings.Repeat("a", 64)}}
	chain := config.Chain{Key: "evm:42161", BlockIntegrity: ChainNativeCommitmentsV2, UniswapV3Journal: true,
		Pools: []config.PoolConfig{sushi, v3}}
	chain.Genesis, _ = knownBodyGenesis(chain.Key)
	pools := []domain.Pool{{ChainKey: chain.Key, PoolID: sushi.ID, Protocol: sushi.Protocol, V2: &domain.V2State{Factory: factory, CodeSHA256: code}},
		{ChainKey: chain.Key, PoolID: v3.ID, Protocol: v3.Protocol, V3: &domain.V3State{}}}
	previousVersion := HistorySwapDecoderVersion(chain)
	legacy, err := HistoryDatasetID(chain)
	if err != nil || SwapJournalDecoder(chain, pools) != domain.NativeUniswapV3SwapDecoder ||
		swapFactPool(chain.Key, sushi, domain.NativeUniswapV3SwapDecoder) {
		t.Fatalf("old coverage changed: %v", err)
	}
	chain.SushiV2Journal = true
	version := HistorySwapDecoderVersion(chain)
	current, err := HistoryDatasetID(chain)
	if err != nil || current == legacy || domain.SettlementDecoderBase(version) != domain.NativeArbitrumSushiSwapDecoder || SwapJournalDecoder(chain, pools) != domain.NativeArbitrumSushiSwapDecoder ||
		!swapFactPool(chain.Key, sushi, version) || !swapFactPool(chain.Key, v3, version) {
		t.Fatalf("incorrect mixed Sushi coverage: %v", err)
	}
	previous, err := historyDatasetID(chain, previousVersion)
	if err != nil || previous != legacy {
		t.Fatalf("prior dataset changed: %s %v", previous, err)
	}
	sushi.V2.ExpectedFactory = "0x" + strings.Repeat("3", 40)
	if swapFactPool(chain.Key, sushi, version) || swapFactPool("evm:137", sushi, version) {
		t.Fatal("unqualified Sushi pool admitted")
	}
	pools[0].V2.CodeSHA256 = strings.Repeat("b", 64)
	if got := SwapJournalDecoder(chain, pools); got != domain.NativeUniswapV3SwapDecoder {
		t.Fatalf("journal chose the Sushi decoder for an unqualified runtime: %s", got)
	}
}

func TestLFJV21SwapRejectsInvalidPackingAndPreservesFeeOnlyBin(t *testing.T) {
	raw := make([]byte, 192)
	raw[29], raw[30], raw[31] = 127, 255, 255
	raw[47], raw[95], raw[143], raw[175] = 200, 10, 12, 3
	if amounts, err := decodeSwapAmounts(raw, lfjV21SwapTopic); err != nil || amounts != ([4]domain.Amount{"0", "203", "10", "0"}) {
		t.Fatal(amounts, err)
	}
	raw[95], raw[143], raw[175] = 0, 203, 3
	if amounts, err := decodeSwapAmounts(raw, lfjV21SwapTopic); err != nil || amounts != ([4]domain.Amount{"0", "203", "0", "0"}) {
		t.Fatal("a fee-only bin can precede a positive output in the same swap", amounts, err)
	}
	for _, tc := range []struct {
		index int
		value byte
		error string
	}{
		{0, 1, "SWAP_ABI_LFJ_V21_STATE"},
		{124, 1, "SWAP_ABI_LFJ_V21_STATE"},
		{63, 1, "SWAP_ABI_LFJ_V21_AMOUNTS"},
		{79, 1, "SWAP_ABI_LFJ_V21_AMOUNTS"},
		{143, 204, "SWAP_ABI_LFJ_V21_FEES"},
		{143, 2, "SWAP_ABI_LFJ_V21_FEES"},
		{159, 1, "SWAP_ABI_LFJ_V21_FEES"},
	} {
		data := append([]byte(nil), raw...)
		data[tc.index] = tc.value
		if _, err := decodeSwapAmounts(data, lfjV21SwapTopic); err == nil || err.Error() != tc.error {
			t.Errorf("byte %d: expected %s, got %v", tc.index, tc.error, err)
		}
	}
	for i := 32; i < 48; i++ {
		raw[i] = 255
	}
	if _, err := decodeSwapAmounts(raw, lfjV21SwapTopic); err == nil || err.Error() != "SWAP_ABI_LFJ_V21_FEES" {
		t.Fatal("accepted overflowing gross input", err)
	}
	if _, err := decodeSwapAmounts(raw[:191], lfjV21SwapTopic); err == nil {
		t.Fatal("accepted an incomplete log")
	}
}

func TestLFJV21HistoryExpansionPreservesAvalancheV3Dataset(t *testing.T) {
	address := func(digit string) string { return "0x" + strings.Repeat(digit, 40) }
	code := strings.Repeat("a", 64)
	chain := config.Chain{Key: "evm:43114", BlockIntegrity: ChainNativeCommitmentsV2, Confirmation: "finalized"}
	chain.Genesis, _ = knownBodyGenesis(chain.Key)
	chain.Pools = []config.PoolConfig{
		{ID: address("1"), Protocol: "uniswap-v3", V3: &config.V3PoolConfig{ExpectedFactory: address("2"), ExpectedCodeSHA256: code}},
		{ID: address("3"), Protocol: domain.LfjProtocol, Lfj: &config.LfjConfig{
			ExpectedCodeSHA256: code, ExpectedFactory: address("4"), ExpectedFactoryCodeSHA256: code,
			ExpectedImplementation: address("5"), ExpectedImplementationCodeSHA256: code,
		}},
	}
	oldVersion := HistorySwapDecoderVersion(chain)
	old, err := HistoryDatasetID(chain)
	if err != nil || domain.SettlementDecoderBase(oldVersion) != domain.NativeAvalancheV3HistoryDecoder ||
		AvalancheSettlementSwapDecoder(chain) != domain.AvalancheSettlementDecoder {
		t.Fatalf("old coverage changed: %v", err)
	}
	chain.LfjV21Journal = true
	current, err := HistoryDatasetID(chain)
	if err != nil || current == old || domain.SettlementDecoderBase(HistorySwapDecoderVersion(chain)) != domain.AvalancheLFJHistoryDecoder ||
		AvalancheSettlementSwapDecoder(chain) != domain.AvalancheLFJSettlementDecoder {
		t.Fatalf("LFJ coverage did not expand: %v", err)
	}
	replay, err := historyDatasetID(chain, oldVersion)
	if err != nil || replay != old {
		t.Fatalf("existing Avalanche V3 archive cannot be read: %s %v", replay, err)
	}
	chain.Pools[1].Lfj.ExpectedImplementationCodeSHA256 = ""
	if version := AvalancheSettlementSwapDecoder(chain); version != domain.AvalancheSettlementDecoder {
		t.Fatalf("unqualified LFJ implementation admitted: %s", version)
	}
}
