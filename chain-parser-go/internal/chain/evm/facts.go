package evm

import (
	"bytes"
	"context"
	"encoding/hex"
	"errors"
	"math/big"
	"slices"
	"sort"
	"strings"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

// keccak256("Swap(address,uint256,uint256,uint256,uint256,address)").
const V2SwapTopic = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"

// Aerodrome and Velodrome index the recipient before the four amounts.
// keccak256("Swap(address,address,uint256,uint256,uint256,uint256)").
const opStackV2SwapTopic = "0xb3e2773606abfd36b5bd91394b3a54d1398336c65005baf7bf7a05efeffaf75b"

// keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)").
const v3SwapTopic = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"

// keccak256("Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)").
const pancakeV3SwapTopic = "0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83"

// keccak256("Swap(address,address,uint24,bytes32,bytes32,uint24,bytes32,bytes32)").
const lfjV21SwapTopic = "0xad7d6f97abf51ce18e17a38f4d70e975be9c0708474987bb3e26ad21bd93ca70"

func DecodeSwapFacts(block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig) ([]domain.SwapFact, error) {
	return decodeSwapFacts(block, receipts, pools, domain.LegacyV2SwapDecoder)
}

func nativeBNBSwapScope(chain config.Chain) bool {
	return chain.Key == "evm:56" && chain.BlockIntegrity == ChainNativeCommitmentsV2
}

func pancakeV2FactPool(p config.PoolConfig) bool {
	return p.Protocol == "pancake-v2" && p.V2 != nil && domain.ValidateEVMIdentity(p.V2.ExpectedFactory, p.V2.ExpectedCodeSHA256) == nil
}

func pancakeV3FactPool(p config.PoolConfig) bool {
	switch p.Protocol {
	case "pancake-v3":
		return p.V3 != nil && domain.ValidateEVMIdentity(p.V3.ExpectedFactory, p.V3.ExpectedCodeSHA256) == nil
	case domain.PancakeLmProtocol:
		return p.PancakeLm != nil
	case domain.PancakeBscLmProtocol:
		return p.PancakeBscLm != nil
	default:
		return false
	}
}

func swapDecoderVersion(chain config.Chain) string {
	return withLiquidityDecoders(chain,
		withTridentDecoder(chain, baseSwapDecoderVersion(chain), domain.TridentLiquidityDecoderSuffix))
}

func withTridentDecoder(chain config.Chain, version, suffix string) string {
	for _, pool := range chain.Pools {
		if pool.Protocol == domain.TridentProtocol && pool.TridentConstantProduct != nil {
			return version + suffix
		}
	}
	return version
}

func baseSwapDecoderVersion(chain config.Chain) string {
	if nativeArbitrumSushiSwapScope(chain) {
		for _, p := range chain.Pools {
			if sushiV2FactPool(chain.Key, p) {
				return domain.NativeArbitrumSushiSwapDecoder
			}
		}
	}
	if nativeSlipstreamSwapScope(chain) {
		for _, p := range chain.Pools {
			if slipstreamFactPool(chain.Key, p) {
				return domain.NativeSlipstreamSwapDecoder
			}
		}
	}
	if nativeOPStackSwapScope(chain) {
		for _, p := range chain.Pools {
			if opStackV2FactPool(chain.Key, p) {
				return domain.NativeOPStackSwapDecoder
			}
		}
	}
	if nativeUniswapV3SwapScope(chain) {
		for _, p := range chain.Pools {
			if uniswapV3FactPool(p) {
				return domain.NativeUniswapV3SwapDecoder
			}
		}
	}
	if nativeBNBSwapScope(chain) {
		v2 := false
		for _, p := range chain.Pools {
			if chain.PancakeV3Journal && pancakeV3FactPool(p) {
				return domain.NativeBNBPancakeSwapDecoder
			}
			v2 = v2 || pancakeV2FactPool(p)
		}
		if v2 {
			return domain.NativeBNBV2SwapDecoder
		}
	}
	return domain.LegacyV2SwapDecoder
}

// HistorySwapDecoderVersion identifies the closed pool scope used by history and replay.
func HistorySwapDecoderVersion(chain config.Chain) string {
	version := withLiquidityDecoders(chain, historySwapDecoderBase(chain))
	if strings.HasSuffix(version, domain.CLLiquidityDecoderSuffix) {
		version += domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
	}
	if chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		var v4, infinity bool
		for _, pool := range chain.Pools {
			if singletonHistoryPool(pool) {
				v4 = v4 || pool.Protocol == "uniswap-v4"
				infinity = infinity || pool.Protocol == "pancake-infinity-cl"
			}
		}
		if v4 {
			version += domain.V4HistoryDecoderSuffix
		}
		if infinity {
			version += domain.InfinityCLHistoryDecoderSuffix
		}
		if v4 || infinity {
			version += domain.SingletonHistoryTransitionsSuffix
		}
	}
	return version
}

func withLiquidityDecoders(chain config.Chain, version string) string {
	var pair, cl bool
	for _, pool := range chain.Pools {
		pair = pair || pairLiquidityPool(chain.Key, pool, version)
		cl = cl || clLiquidityPool(chain.Key, pool, version)
		if pair && cl {
			break
		}
	}
	if pair {
		version += domain.PairLiquidityDecoderSuffix
	}
	if cl {
		version += domain.CLLiquidityDecoderSuffix
	}
	return version
}

func historySwapDecoderBase(chain config.Chain) string {
	if AvalancheSettlementSwapDecoder(chain) == domain.AvalancheLFJSettlementDecoder {
		return withTridentDecoder(chain, domain.AvalancheLFJHistoryDecoder, domain.TridentLiquidityDecoderSuffix)
	}
	if chain.Key == "evm:43114" && chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		for _, pool := range chain.Pools {
			if uniswapV3FactPool(pool) {
				return withTridentDecoder(chain, domain.NativeAvalancheV3HistoryDecoder, domain.TridentLiquidityDecoderSuffix)
			}
		}
	}
	return withTridentDecoder(chain, baseSwapDecoderVersion(chain), domain.TridentLiquidityDecoderSuffix)
}

func AvalancheSettlementSwapDecoder(chain config.Chain) string {
	if chain.LfjV21Journal && chain.Key == "evm:43114" && chain.BlockIntegrity == ChainNativeCommitmentsV2 && chain.Confirmation == "finalized" {
		for _, pool := range chain.Pools {
			if lfjV21FactPool(chain.Key, pool) {
				return domain.AvalancheLFJSettlementDecoder
			}
		}
	}
	return domain.AvalancheSettlementDecoder
}

func lfjV21FactPool(chain string, pool config.PoolConfig) bool {
	v := pool.Lfj
	return chain == "evm:43114" && pool.Protocol == domain.LfjProtocol && v != nil &&
		domain.ValidateEVMIdentity(pool.ID, v.ExpectedCodeSHA256) == nil &&
		domain.ValidateEVMIdentity(v.ExpectedFactory, v.ExpectedFactoryCodeSHA256) == nil &&
		domain.ValidateEVMIdentity(v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256) == nil
}

func uniswapV3FactPool(pool config.PoolConfig) bool {
	return pool.Protocol == "uniswap-v3" && pool.V3 != nil && domain.ValidateEVMIdentity(pool.V3.ExpectedFactory, pool.V3.ExpectedCodeSHA256) == nil
}

func nativeUniswapV3SwapScope(chain config.Chain) bool {
	return chain.UniswapV3Journal && chain.BlockIntegrity == ChainNativeCommitmentsV2 && domain.NativeUniswapV3FactChain(chain.Key)
}

func nativeOPStackSwapScope(chain config.Chain) bool {
	return chain.OPStackSwapJournal && chain.BlockIntegrity == ChainNativeCommitmentsV2 && domain.NativeOPStackSwapChain(chain.Key)
}

func opStackV2FactPool(chain string, pool config.PoolConfig) bool {
	return domain.NativeOPStackV2FactProtocol(chain, pool.Protocol) && pool.Stable != nil &&
		domain.ValidateEVMIdentity(pool.Stable.ExpectedFactory, pool.Stable.ExpectedCodeSHA256) == nil
}

func nativeSlipstreamSwapScope(chain config.Chain) bool {
	return chain.SlipstreamJournal && chain.Key == "evm:8453" && chain.BlockIntegrity == ChainNativeCommitmentsV2
}

func nativeArbitrumSushiSwapScope(chain config.Chain) bool {
	return chain.SushiV2Journal && chain.Key == "evm:42161" && chain.BlockIntegrity == ChainNativeCommitmentsV2
}

func sushiV2FactPool(chain string, pool config.PoolConfig) bool {
	v := pool.V2
	return v != nil && domain.NativeArbitrumSushiIdentity(chain, pool.Protocol, v.ExpectedFactory, v.ExpectedCodeSHA256)
}

func slipstreamFactPool(chain string, pool config.PoolConfig) bool {
	if chain != "evm:8453" {
		return false
	}
	switch pool.Protocol {
	case "aerodrome-slipstream":
		v := pool.V3
		return v != nil && domain.ValidateEVMIdentity(v.ExpectedFactory, v.ExpectedFactoryCodeSHA256) == nil &&
			domain.ValidateEVMIdentity(pool.ID, v.ExpectedCodeSHA256) == nil
	case domain.SlipstreamContextProtocol:
		v := pool.SlipstreamContext
		return v != nil && domain.ValidateEVMIdentity(v.ExpectedFactory, v.ExpectedFactoryCodeSHA256) == nil &&
			domain.ValidateEVMIdentity(pool.ID, v.ExpectedCodeSHA256) == nil &&
			domain.ValidateEVMIdentity(v.ExpectedImplementation, v.ExpectedImplementationCodeSHA256) == nil
	default:
		return false
	}
}

func swapFactPool(chain string, pool config.PoolConfig, version string) bool {
	version = domain.SettlementDecoderBase(version)
	version, trident := domain.SplitTridentSwapDecoder(version)
	if pool.Protocol == domain.TridentProtocol {
		return trident && pool.TridentConstantProduct != nil
	}
	return pool.Protocol == "uniswap-v2" || pool.Protocol == domain.V2CompleteProtocol && !domain.IsAvalancheSettlementDecoder(version) ||
		(version == domain.NativeBNBV2SwapDecoder || version == domain.NativeBNBPancakeSwapDecoder) && pancakeV2FactPool(pool) ||
		version == domain.NativeBNBPancakeSwapDecoder && pancakeV3FactPool(pool) ||
		(version == domain.NativeOPStackSwapDecoder || version == domain.NativeSlipstreamSwapDecoder) && opStackV2FactPool(chain, pool) ||
		version == domain.NativeSlipstreamSwapDecoder && slipstreamFactPool(chain, pool) ||
		version == domain.NativeArbitrumSushiSwapDecoder && sushiV2FactPool(chain, pool) ||
		(version == domain.AvalancheLFJHistoryDecoder || version == domain.AvalancheLFJLegacyHistoryDecoder || version == domain.AvalancheLFJSettlementDecoder || version == domain.AvalancheLFJLegacySettlementDecoder) && lfjV21FactPool(chain, pool) ||
		(version == domain.NativeUniswapV3SwapDecoder || version == domain.NativeOPStackSwapDecoder || version == domain.NativeSlipstreamSwapDecoder || version == domain.NativeArbitrumSushiSwapDecoder ||
			version == domain.NativeAvalancheV3HistoryDecoder || version == domain.AvalancheLFJHistoryDecoder || version == domain.AvalancheLFJLegacyHistoryDecoder || domain.IsAvalancheSettlementDecoder(version)) && uniswapV3FactPool(pool)
}

// SwapJournalDecoder identifies the fact coverage of the admitted snapshot scope.
func SwapJournalDecoder(chain config.Chain, pools []domain.Pool) string {
	version := baseSwapJournalDecoder(chain, pools)
	for _, pool := range pools {
		if pool.TridentConstantProduct != nil {
			if version == "" {
				version = domain.LegacyV2SwapDecoder
			}
			return version + domain.TridentShareDecoderSuffix
		}
	}
	return version
}

func baseSwapJournalDecoder(chain config.Chain, pools []domain.Pool) string {
	if nativeArbitrumSushiSwapScope(chain) {
		for _, p := range pools {
			if domain.NativeArbitrumSushiFactPool(p) {
				return domain.NativeArbitrumSushiSwapDecoder
			}
		}
	}
	if nativeSlipstreamSwapScope(chain) {
		for _, p := range pools {
			if domain.NativeSlipstreamFactPool(p) {
				return domain.NativeSlipstreamSwapDecoder
			}
		}
	}
	if nativeOPStackSwapScope(chain) {
		for _, p := range pools {
			if p.ChainKey == chain.Key && domain.NativeOPStackV2FactPool(p) {
				return domain.NativeOPStackSwapDecoder
			}
		}
	}
	var legacy, nativeBNB, nativeEthereumV2 bool
	for _, p := range pools {
		if nativeUniswapV3SwapScope(chain) && p.ChainKey == chain.Key && domain.NativeUniswapV3FactPool(p) {
			return domain.NativeUniswapV3SwapDecoder
		}
		legacy = legacy || p.Protocol == "uniswap-v2"
		if nativeBNBSwapScope(chain) && p.ChainKey == chain.Key {
			if chain.PancakeV3Journal && domain.NativeBNBV3FactPool(p) {
				return domain.NativeBNBPancakeSwapDecoder
			}
			nativeBNB = nativeBNB || p.Protocol == "pancake-v2" && p.V2 != nil
		}
		if chain.V2CompleteJournal && chain.Key == "evm:1" && chain.BlockIntegrity == ChainNativeCommitmentsV2 && domain.NativeEthereumV2FactPool(p) {
			nativeEthereumV2 = true
		}
	}
	if nativeBNB {
		return domain.NativeBNBV2SwapDecoder
	}
	if nativeEthereumV2 {
		return domain.NativeEthereumV2SwapDecoder
	}
	if legacy {
		return domain.LegacyV2SwapDecoder
	}
	return ""
}

func SwapJournalFacts(chain config.Chain, pools []domain.Pool, blocks []domain.FactBlock, reverted []domain.BlockRef) *domain.FactBatch {
	return swapJournalFacts(chain, pools, blocks, reverted, false)
}

// NativeSwapJournalFacts projects facts from complete native receipt reads.
func NativeSwapJournalFacts(chain config.Chain, pools []domain.Pool, blocks []domain.FactBlock, reverted []domain.BlockRef) *domain.FactBatch {
	return swapJournalFacts(chain, pools, blocks, reverted, chain.BlockIntegrity == ChainNativeCommitmentsV2)
}

func swapJournalFacts(chain config.Chain, pools []domain.Pool, blocks []domain.FactBlock, reverted []domain.BlockRef, nativeReceipts bool) *domain.FactBatch {
	version := SwapJournalDecoder(chain, pools)
	fullSingleton := chain.BlockIntegrity == ChainNativeCommitmentsV2 && slices.ContainsFunc(pools, domain.SingletonFactPool)
	base, _ := domain.SplitTridentSwapDecoder(version)
	fullCL := nativeReceipts && len(blocks) != 0 && slices.ContainsFunc(pools, func(pool domain.Pool) bool {
		return pool.ChainKey == chain.Key && domain.NativeV3JournalPool(base, pool)
	})
	completeV2 := false
	switch base {
	case "":
		if !fullSingleton {
			return nil
		}
		version = domain.LegacyV2SwapDecoder
	case domain.NativeEthereumV2SwapDecoder, domain.NativeUniswapV3SwapDecoder, domain.NativeOPStackSwapDecoder, domain.NativeSlipstreamSwapDecoder, domain.NativeArbitrumSushiSwapDecoder:
		completeV2 = true
	}
	// Legacy journal decoders exclude the complete V2 projection.
	historyOnly := map[string]bool{}
	for _, p := range pools {
		if !completeV2 && p.Protocol == domain.V2CompleteProtocol {
			historyOnly[p.PoolID] = true
		}
	}
	if len(historyOnly) != 0 {
		blocks = append([]domain.FactBlock{}, blocks...)
		for i, b := range blocks {
			blocks[i].Swaps = []domain.SwapFact{}
			for _, swap := range b.Swaps {
				if !historyOnly[swap.PoolID] {
					blocks[i].Swaps = append(blocks[i].Swaps, swap)
				}
			}
			blocks[i].Liquidity = nil
			for _, event := range b.Liquidity {
				if !historyOnly[event.PoolID] {
					blocks[i].Liquidity = append(blocks[i].Liquidity, event)
				}
			}
		}
	}
	version = projectLiquidityDecoders(version, blocks, fullCL, fullSingleton)
	return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: blocks, RevertedBlocks: reverted}
}

func projectLiquidityDecoders(version string, blocks []domain.FactBlock, fullCL, fullSingleton bool) string {
	base, trident := domain.SplitTridentSwapDecoder(version)
	var pairLiquidity, clLiquidity, clSwap, clInit, singleton bool
	for _, block := range blocks {
		for _, swap := range block.Swaps {
			if domain.ValidSingletonHistoryPoolID(swap.PoolID) {
				singleton = true
				continue
			}
			clSwap = clSwap || swap.Concentrated != nil
		}
		for _, event := range block.Liquidity {
			if domain.ValidSingletonHistoryPoolID(event.PoolID) {
				singleton = true
				continue
			}
			switch event.AmountUnit {
			case domain.TokenAtomAmountUnit:
				pairLiquidity = pairLiquidity || (event.Concentrated == nil && event.Initialization == nil)
				clLiquidity = clLiquidity || event.Concentrated != nil
				clInit = clInit || event.Initialization != nil
			case domain.BentoBoxShareAmountUnit:
				if trident {
					version = base + domain.TridentLiquidityDecoderSuffix
				}
			}
		}
	}
	if pairLiquidity {
		version += domain.PairLiquidityDecoderSuffix
	}
	if fullCL {
		version += domain.FullCLJournalDecoderSuffix
	} else {
		if clLiquidity {
			version += domain.CLLiquidityDecoderSuffix
		}
		if clSwap {
			version += domain.CLSwapStateDecoderSuffix
		}
		if clInit {
			version += domain.CLInitializationDecoderSuffix
		}
	}
	if fullSingleton {
		version += domain.FullSingletonJournalDecoderSuffix
	} else if singleton {
		version += domain.SingletonJournalDecoderSuffix
	}
	return version
}

func decodeSwapFacts(block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string) ([]domain.SwapFact, error) {
	version, clSwap, _ := domain.SplitConcentratedStateDecoder(version)
	return decodeSwapFactsContext(context.Background(), block, receipts, pools, version, clSwap)
}

func decodeBlockFacts(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string) (domain.FactBlock, error) {
	// Online reads decode qualified receipts during Fetch, before Pipeline.Decode.
	return ingest.GuardDecode(func() (domain.FactBlock, error) {
		return decodeQualifiedFacts(ctx, block, receipts, pools, version)
	})
}

func decodeQualifiedFacts(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string) (domain.FactBlock, error) {
	facts := domain.FactBlock{Block: block}
	var err error
	verifySingleton := strings.HasSuffix(version, domain.SingletonHistoryTransitionsSuffix)
	version, v4, infinity := domain.SplitSingletonHistoryDecoder(version)
	version, clSwap, clInit := domain.SplitConcentratedStateDecoder(version)
	version, clLiquidity := strings.CutSuffix(version, domain.CLLiquidityDecoderSuffix)
	version, pairLiquidity := strings.CutSuffix(version, domain.PairLiquidityDecoderSuffix)
	facts.Swaps, err = decodeSwapFactsContext(ctx, block, receipts, pools, version, clSwap)
	if err == nil {
		if strings.HasSuffix(version, domain.TridentLiquidityDecoderSuffix) {
			facts.Liquidity, err = DecodeTridentLiquidityFacts(ctx, block, receipts, pools)
		}
	}
	if err == nil && pairLiquidity {
		pairs, decodeErr := decodePairLiquidity(ctx, block, receipts, pools, version)
		if decodeErr != nil {
			return facts, decodeErr
		}
		facts.Liquidity = append(facts.Liquidity, pairs...)
	}
	if err == nil && (clLiquidity || clInit) {
		positions, decodeErr := decodeCLLiquidity(ctx, block, receipts, pools, version, clLiquidity, clInit)
		if decodeErr != nil {
			return facts, decodeErr
		}
		facts.Liquidity = append(facts.Liquidity, positions...)
	}
	if err == nil && (v4 != 0 || infinity) {
		err = decodeSingletonHistory(ctx, &facts, receipts, pools, v4, infinity)
		sort.Slice(facts.Swaps, func(i, j int) bool {
			return facts.Swaps[i].LogIndex < facts.Swaps[j].LogIndex
		})
	}
	if pairLiquidity || clLiquidity || clInit || v4 != 0 || infinity {
		sort.Slice(facts.Liquidity, func(i, j int) bool {
			return facts.Liquidity[i].LogIndex < facts.Liquidity[j].LogIndex
		})
	}
	if err == nil && verifySingleton {
		err = domain.VerifySingletonFactTransitions(ctx, []domain.FactBlock{facts}, nil)
	}
	return facts, err
}

func decodeSwapFactsContext(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string, clSwap bool) ([]domain.SwapFact, error) {
	base, _ := domain.SplitTridentSwapDecoder(version)
	scope := map[string]config.PoolConfig{}
	for _, p := range pools {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		if p.Protocol != domain.TridentProtocol && swapFactPool(block.ChainKey, p, version) {
			scope[strings.ToLower(p.ID)] = p
		}
	}
	facts := []domain.SwapFact{}
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			p, ok := scope[strings.ToLower(log.Address)]
			if !ok {
				continue
			}
			topic := V2SwapTopic
			if p.Protocol == "uniswap-v3" || p.Protocol == "aerodrome-slipstream" || p.Protocol == domain.SlipstreamContextProtocol {
				topic = v3SwapTopic
			} else if pancakeV3FactPool(p) {
				topic = pancakeV3SwapTopic
			} else if opStackV2FactPool(block.ChainKey, p) {
				topic = opStackV2SwapTopic
			} else if p.Protocol == domain.LfjProtocol {
				topic = lfjV21SwapTopic
			}
			if len(log.Topics) == 0 || strings.ToLower(log.Topics[0]) != topic {
				continue
			}
			if len(log.Topics) != 3 {
				return nil, errors.New("SWAP_ABI_TOPICS")
			}
			for _, topic := range log.Topics[1:] {
				b, e := hex.DecodeString(strings.TrimPrefix(topic, "0x"))
				if e != nil || len(b) != 32 || !bytes.Equal(b[:12], make([]byte, 12)) {
					return nil, errors.New("SWAP_ABI_ADDRESS")
				}
			}
			raw, e := hex.DecodeString(strings.TrimPrefix(log.Data, "0x"))
			if e != nil {
				return nil, errors.New("SWAP_ABI_AMOUNTS")
			}
			tx, e := quantity(log.TxIndex)
			if e != nil {
				return nil, e
			}
			index, e := quantity(log.Index)
			if e != nil {
				return nil, e
			}
			amounts, e := decodeSwapAmounts(raw, topic)
			if e != nil {
				return nil, e
			}
			fact := domain.SwapFact{EventID: domain.SwapEventID(block, tx, index), TxHash: log.TxHash, TxIndex: tx, LogIndex: index, PoolID: p.ID, Token0: p.Token0, Token1: p.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]}
			if clSwap && (topic == v3SwapTopic || topic == pancakeV3SwapTopic) {
				// Amount decoding already checked the layout and sign extension.
				tick, err := wordInt(raw[128:160], 24)
				if err != nil {
					return nil, err
				}
				fact.Concentrated = &domain.ConcentratedSwapState{
					SqrtPriceX96: domain.Amount(new(big.Int).SetBytes(raw[64:96]).String()),
					Tick:         int32(tick.Int64()),
					Liquidity:    domain.Amount(new(big.Int).SetBytes(raw[96:128]).String()),
				}
			}
			if topic == lfjV21SwapTopic && (base == domain.AvalancheLFJHistoryDecoder || base == domain.AvalancheLFJSettlementDecoder) {
				// The ABI decoder has already checked that this word is uint24.
				bin := uint32(raw[29])<<16 | uint32(raw[30])<<8 | uint32(raw[31])
				fact.LFJBinID = &bin
			}
			facts = append(facts, fact)
		}
	}
	if _, trident := domain.SplitTridentSwapDecoder(version); trident {
		shares, err := DecodeTridentSwapFacts(ctx, block, receipts, pools)
		if err != nil {
			return nil, err
		}
		tridentPools := make(map[string]config.PoolConfig)
		for _, pool := range pools {
			if pool.Protocol == domain.TridentProtocol && pool.TridentConstantProduct != nil {
				tridentPools[pool.ID] = pool
			}
		}
		for _, share := range shares {
			pool := tridentPools[share.PoolID]
			fact := domain.SwapFact{AmountUnit: domain.BentoBoxShareAmountUnit, EventID: share.EventID, TxHash: share.TxHash,
				TxIndex: share.TxIndex, LogIndex: share.LogIndex, PoolID: share.PoolID, Token0: pool.Token0, Token1: pool.Token1,
				Amount0In: "0", Amount1In: "0", Amount0Out: "0", Amount1Out: "0"}
			if share.TokenIn == pool.Token0 {
				fact.Amount0In, fact.Amount1Out = share.InputShares, share.OutputShares
			} else {
				fact.Amount1In, fact.Amount0Out = share.InputShares, share.OutputShares
			}
			facts = append(facts, fact)
		}
	}
	sort.Slice(facts, func(i, j int) bool { return facts[i].LogIndex < facts[j].LogIndex })
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return facts, nil
}

func decodeSwapAmounts(raw []byte, topic string) ([4]domain.Amount, error) {
	var amounts [4]domain.Amount
	if topic == lfjV21SwapTopic {
		return decodeLFJV21SwapAmounts(raw)
	}
	if topic == V2SwapTopic || topic == opStackV2SwapTopic {
		if len(raw) != 128 {
			return amounts, errors.New("SWAP_ABI_AMOUNTS")
		}
		for i := range amounts {
			var err error
			amounts[i], err = domain.AmountFromBytes(raw[i*32 : (i+1)*32])
			if err != nil {
				return amounts, err
			}
		}
		return amounts, nil
	}
	var pancakeProtocolFees []byte
	if topic == pancakeV3SwapTopic {
		if len(raw) != 224 || !bytes.Equal(raw[160:176], make([]byte, 16)) || !bytes.Equal(raw[192:208], make([]byte, 16)) {
			return amounts, errors.New("SWAP_ABI_PANCAKE_V3_FEES")
		}
		pancakeProtocolFees = raw[160:]
		raw = raw[:160]
	}
	// sqrtPriceX96 and liquidity are zero-extended uint160 and uint128.
	// The first 29 bytes of the tick word must extend the int24 sign bit.
	if len(raw) != 160 || !bytes.Equal(raw[64:76], make([]byte, 12)) || !bytes.Equal(raw[96:112], make([]byte, 16)) {
		return amounts, errors.New("SWAP_ABI_V3_STATE")
	}
	tickSign := byte(int8(raw[157]) >> 7)
	if !bytes.Equal(raw[128:157], bytes.Repeat([]byte{tickSign}, 29)) {
		return amounts, errors.New("SWAP_ABI_V3_STATE")
	}
	amounts = [4]domain.Amount{"0", "0", "0", "0"}
	for token := 0; token < 2; token++ {
		word := raw[token*32 : (token+1)*32]
		amount := new(big.Int).SetBytes(word)
		output := word[0]&0x80 != 0
		if pancakeProtocolFees != nil {
			fee := new(big.Int).SetBytes(pancakeProtocolFees[token*32 : (token+1)*32])
			if (output && fee.Sign() != 0) || fee.Cmp(amount) > 0 {
				return amounts, errors.New("SWAP_ABI_PANCAKE_V3_FEES")
			}
		}
		if output {
			modulus := new(big.Int).Lsh(big.NewInt(1), 256)
			amounts[token+2] = domain.Amount(modulus.Sub(modulus, amount).String())
		} else {
			amounts[token] = domain.Amount(amount.String())
		}
	}
	if (amounts[0] != "0" && amounts[1] != "0") || (amounts[2] != "0" && amounts[3] != "0") {
		return amounts, errors.New("SWAP_ABI_V3_AMOUNTS")
	}
	return amounts, nil
}

func decodeLFJV21SwapAmounts(raw []byte) ([4]domain.Amount, error) {
	var amounts [4]domain.Amount
	if len(raw) != 192 || !bytes.Equal(raw[:29], make([]byte, 29)) || !bytes.Equal(raw[96:125], make([]byte, 29)) {
		return amounts, errors.New("SWAP_ABI_LFJ_V21_STATE")
	}
	// V2.1 emits one event per bin. X occupies the low 128 bits. The
	// amountsIn word holds the bin credit after the protocol fee was removed.
	input := [2]*big.Int{new(big.Int).SetBytes(raw[48:64]), new(big.Int).SetBytes(raw[32:48])}
	output := [2]*big.Int{new(big.Int).SetBytes(raw[80:96]), new(big.Int).SetBytes(raw[64:80])}
	totalFees := [2]*big.Int{new(big.Int).SetBytes(raw[144:160]), new(big.Int).SetBytes(raw[128:144])}
	protocolFees := [2]*big.Int{new(big.Int).SetBytes(raw[176:192]), new(big.Int).SetBytes(raw[160:176])}
	for token := range input {
		input[token].Add(input[token], protocolFees[token])
		if input[token].BitLen() > 128 || totalFees[token].Cmp(input[token]) > 0 || protocolFees[token].Cmp(totalFees[token]) > 0 {
			return amounts, errors.New("SWAP_ABI_LFJ_V21_FEES")
		}
		amounts[token] = domain.Amount(input[token].String())
		amounts[token+2] = domain.Amount(output[token].String())
	}
	if (input[0].Sign() == 0) == (input[1].Sign() == 0) ||
		input[0].Sign() > 0 && output[0].Sign() > 0 || input[1].Sign() > 0 && output[1].Sign() > 0 {
		return amounts, errors.New("SWAP_ABI_LFJ_V21_AMOUNTS")
	}
	return amounts, nil
}
