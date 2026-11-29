package evm

import (
	"bytes"
	"encoding/hex"
	"errors"
	"math/big"
	"sort"
	"strings"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// keccak256("Swap(address,uint256,uint256,uint256,uint256,address)").
const V2SwapTopic = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"

// keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)").
const v3SwapTopic = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"

func DecodeSwapFacts(block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig) ([]domain.SwapFact, error) {
	return decodeSwapFacts(block, receipts, pools, domain.LegacyV2SwapDecoder)
}

func nativeBNBSwapScope(chain config.Chain) bool {
	return chain.Key == "evm:56" && chain.BlockIntegrity == ChainNativeCommitmentsV2
}

func pancakeV2FactPool(p config.PoolConfig) bool {
	return p.Protocol == "pancake-v2" && p.V2 != nil && domain.ValidateEVMIdentity(p.V2.ExpectedFactory, p.V2.ExpectedCodeSHA256) == nil
}

func swapDecoderVersion(chain config.Chain) string {
	if nativeBNBSwapScope(chain) {
		for _, p := range chain.Pools {
			if pancakeV2FactPool(p) {
				return domain.NativeBNBV2SwapDecoder
			}
		}
	}
	return domain.LegacyV2SwapDecoder
}

// HistorySwapDecoderVersion identifies the closed pool scope used by history and replay.
func HistorySwapDecoderVersion(chain config.Chain) string {
	if chain.Key == "evm:43114" && chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		for _, pool := range chain.Pools {
			if uniswapV3FactPool(pool) {
				return domain.NativeAvalancheV3HistoryDecoder
			}
		}
	}
	return swapDecoderVersion(chain)
}

func uniswapV3FactPool(pool config.PoolConfig) bool {
	return pool.Protocol == "uniswap-v3" && pool.V3 != nil && domain.ValidateEVMIdentity(pool.V3.ExpectedFactory, pool.V3.ExpectedCodeSHA256) == nil
}

func swapFactPool(pool config.PoolConfig, version string) bool {
	return pool.Protocol == "uniswap-v2" || pool.Protocol == domain.V2CompleteProtocol && version != domain.AvalancheSettlementDecoder ||
		version == domain.NativeBNBV2SwapDecoder && pancakeV2FactPool(pool) ||
		(version == domain.NativeAvalancheV3HistoryDecoder || version == domain.AvalancheSettlementDecoder) && uniswapV3FactPool(pool)
}

// V2JournalDecoder identifies the fact coverage of the admitted snapshot scope.
func V2JournalDecoder(chain config.Chain, pools []domain.Pool) string {
	var version string
	for _, p := range pools {
		if p.Protocol == "uniswap-v2" {
			version = domain.LegacyV2SwapDecoder
		}
		if nativeBNBSwapScope(chain) && p.ChainKey == chain.Key && p.Protocol == "pancake-v2" && p.V2 != nil {
			return domain.NativeBNBV2SwapDecoder
		}
		if chain.V2CompleteJournal && chain.Key == "evm:1" && chain.BlockIntegrity == ChainNativeCommitmentsV2 && domain.NativeEthereumV2FactPool(p) {
			return domain.NativeEthereumV2SwapDecoder
		}
	}
	return version
}

func V2JournalFacts(chain config.Chain, pools []domain.Pool, blocks []domain.FactBlock, reverted []domain.BlockRef) *domain.FactBatch {
	version := V2JournalDecoder(chain, pools)
	switch version {
	case "":
		return nil
	case domain.NativeEthereumV2SwapDecoder:
		return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: blocks, RevertedBlocks: reverted}
	}
	// Legacy journal decoders exclude the complete V2 projection.
	historyOnly := map[string]bool{}
	for _, p := range pools {
		if p.Protocol == domain.V2CompleteProtocol {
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
		}
	}
	return &domain.FactBatch{SchemaVersion: 1, DecoderVersion: version, Blocks: blocks, RevertedBlocks: reverted}
}

func decodeSwapFacts(block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig, version string) ([]domain.SwapFact, error) {
	scope := map[string]config.PoolConfig{}
	for _, p := range pools {
		if swapFactPool(p, version) {
			scope[strings.ToLower(p.ID)] = p
		}
	}
	facts := []domain.SwapFact{}
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			p, ok := scope[strings.ToLower(log.Address)]
			if !ok {
				continue
			}
			topic := V2SwapTopic
			if p.Protocol == "uniswap-v3" {
				topic = v3SwapTopic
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
			facts = append(facts, domain.SwapFact{EventID: domain.SwapEventID(block, tx, index), TxHash: log.TxHash, TxIndex: tx, LogIndex: index, PoolID: p.ID, Token0: p.Token0, Token1: p.Token1, Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3]})
		}
	}
	sort.Slice(facts, func(i, j int) bool { return facts[i].LogIndex < facts[j].LogIndex })
	return facts, nil
}

func decodeSwapAmounts(raw []byte, topic string) ([4]domain.Amount, error) {
	var amounts [4]domain.Amount
	if topic == V2SwapTopic {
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
		if word[0]&0x80 != 0 {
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
