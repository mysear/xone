package domain

import (
	"encoding/hex"
	"errors"
	"fmt"
	"math/big"
	"strings"
)

// MaxHistoryFactoryCandidates is the per-block limit for discovery and commit.
const MaxHistoryFactoryCandidates = 1024

const LegacyV2SwapDecoder = "uniswap-v2/1"
const NativeBNBV2SwapDecoder = "evm-v2-swap/2"
const NativeBNBPancakeSwapDecoder = "bsc-pancake-swaps/1"
const NativeEthereumV2SwapDecoder = "ethereum-uniswap-v2-swap/1"
const NativeUniswapV3SwapDecoder = "uniswap-v2-v3-swaps/1"
const NativeOPStackSwapDecoder = "op-stack-v2-v3-swaps/1"
const NativeSlipstreamSwapDecoder = "base-slipstream-swaps/1"
const NativeArbitrumSushiSwapDecoder = "arbitrum-sushiswap-v2-swaps/1"
const NativeAvalancheV3HistoryDecoder = "avalanche-v2-v3-history/1"
const AvalancheSettlementDecoder = "avalanche-settled-swaps/1"
const AvalancheLFJLegacyHistoryDecoder = "avalanche-lfj-v21-history/1"
const AvalancheLFJHistoryDecoder = "avalanche-lfj-v21-history/2"
const AvalancheLFJLegacySettlementDecoder = "avalanche-lfj-v21-settled-swaps/1"
const AvalancheLFJSettlementDecoder = "avalanche-lfj-v21-settled-swaps/2"

func IsAvalancheSettlementDecoder(version string) bool {
	version = SettlementDecoderBase(version)
	return version == AvalancheSettlementDecoder || version == AvalancheLFJSettlementDecoder ||
		version == AvalancheLFJLegacySettlementDecoder
}

func SettlementDecoderBase(version string) string {
	version, _ = SplitSingletonJournalDecoder(version)
	version, _ = SplitCLJournalDecoder(version)
	version, _, _ = SplitSingletonHistoryDecoder(version)
	version, _, _ = SplitConcentratedStateDecoder(version)
	version = strings.TrimSuffix(version, CLLiquidityDecoderSuffix)
	return strings.TrimSuffix(version, PairLiquidityDecoderSuffix)
}

const CLSwapStateDecoderSuffix = "+cl-swap-state/1"
const CLInitializationDecoderSuffix = "+cl-initialize/1"
const FullCLJournalDecoderSuffix = "+cl-journal/1"
const LegacyV4HistoryDecoderSuffix = "+uniswap-v4-history/1"
const V4HistoryDecoderSuffix = "+uniswap-v4-history/2"
const InfinityCLHistoryDecoderSuffix = "+infinity-cl-history/1"
const SingletonHistoryTransitionsSuffix = "+singleton-transitions/1"
const SingletonJournalDecoderSuffix = "+singleton-journal/1"
const FullSingletonJournalDecoderSuffix = "+singleton-journal/2"

func SplitSingletonJournalDecoder(version string) (string, uint8) {
	if base, ok := strings.CutSuffix(version, FullSingletonJournalDecoderSuffix); ok {
		return base, 2
	}
	if base, ok := strings.CutSuffix(version, SingletonJournalDecoderSuffix); ok {
		return base, 1
	}
	return version, 0
}

func SplitSingletonHistoryDecoder(version string) (string, uint8, bool) {
	version = strings.TrimSuffix(version, SingletonHistoryTransitionsSuffix)
	version, infinity := strings.CutSuffix(version, InfinityCLHistoryDecoderSuffix)
	if base, ok := strings.CutSuffix(version, V4HistoryDecoderSuffix); ok {
		return base, 2, infinity
	}
	if base, ok := strings.CutSuffix(version, LegacyV4HistoryDecoderSuffix); ok {
		return base, 1, infinity
	}
	return version, 0, infinity
}

func SplitConcentratedStateDecoder(version string) (base string, swapState, initialization bool) {
	base, initialization = strings.CutSuffix(version, CLInitializationDecoderSuffix)
	base, swapState = strings.CutSuffix(base, CLSwapStateDecoderSuffix)
	return base, swapState, initialization
}

func SplitCLJournalDecoder(version string) (string, bool) {
	return strings.CutSuffix(version, FullCLJournalDecoderSuffix)
}

func HasFullCLJournal(version string) bool {
	version, _ = SplitSingletonJournalDecoder(version)
	_, full := SplitCLJournalDecoder(version)
	return full
}

func NativeV3JournalPool(decoder string, pool Pool) bool {
	switch decoder {
	case NativeUniswapV3SwapDecoder, NativeOPStackSwapDecoder, NativeArbitrumSushiSwapDecoder:
		return NativeUniswapV3FactPool(pool)
	case NativeSlipstreamSwapDecoder:
		return NativeUniswapV3FactPool(pool) || NativeSlipstreamFactPool(pool)
	case NativeBNBPancakeSwapDecoder:
		return NativeBNBV3FactPool(pool)
	case AvalancheSettlementDecoder, AvalancheLFJSettlementDecoder, AvalancheLFJLegacySettlementDecoder:
		return pool.ChainKey == "evm:43114" && pool.Protocol == "uniswap-v3" && pool.V3 != nil
	default:
		return false
	}
}

func NativeAvalancheLFJFactPool(pool Pool) bool {
	return pool.ChainKey == "evm:43114" && pool.Protocol == LfjProtocol && pool.Lfj != nil
}

func NativeEthereumV2FactPool(pool Pool) bool {
	return pool.ChainKey == "evm:1" && pool.Protocol == V2CompleteProtocol && pool.V2 != nil && pool.V2.Swap != nil
}

func NativeBNBV3FactPool(pool Pool) bool {
	return pool.ChainKey == "evm:56" && (pool.Protocol == "pancake-v3" && pool.V3 != nil ||
		pool.Protocol == PancakeLmProtocol && pool.PancakeLm != nil ||
		pool.Protocol == PancakeBscLmProtocol && pool.PancakeBscLm != nil)
}

// NativeUniswapV3FactChain covers the normal EVM commit path. Avalanche uses settlement commits.
func NativeUniswapV3FactChain(chain string) bool {
	switch chain {
	case "evm:1", "evm:10", "evm:137", "evm:8453", "evm:42161":
		return true
	default:
		return false
	}
}

func NativeUniswapV3FactPool(pool Pool) bool {
	return NativeUniswapV3FactChain(pool.ChainKey) && pool.Protocol == "uniswap-v3" && pool.V3 != nil
}

func NativeOPStackSwapChain(chain string) bool {
	return chain == "evm:10" || chain == "evm:8453"
}

func NativeOPStackV2FactProtocol(chain, protocol string) bool {
	switch chain {
	case "evm:10":
		return protocol == "velodrome-v2-stable" || protocol == "velodrome-v2-volatile"
	case "evm:8453":
		return protocol == "aerodrome-v2-stable" || protocol == "aerodrome-v2-volatile"
	default:
		return false
	}
}

func NativeOPStackV2FactPool(pool Pool) bool {
	return NativeOPStackV2FactProtocol(pool.ChainKey, pool.Protocol) && pool.Stable != nil
}

func NativeSlipstreamFactPool(pool Pool) bool {
	return pool.ChainKey == "evm:8453" && (pool.Protocol == "aerodrome-slipstream" && pool.V3 != nil ||
		pool.Protocol == SlipstreamContextProtocol && pool.SlipstreamContext != nil && pool.SlipstreamContext.Core != nil)
}

const ArbitrumSushiV2Factory = "0xc35dadb65012ec5796536bd9864ed8773abc74c4"
const ArbitrumSushiV2PairSHA256 = "fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0"

func NativeArbitrumSushiIdentity(chain, protocol, factory, code string) bool {
	return chain == "evm:42161" && protocol == "sushiswap-v2" &&
		factory == ArbitrumSushiV2Factory && code == ArbitrumSushiV2PairSHA256
}

func NativeArbitrumSushiFactPool(pool Pool) bool {
	return pool.V2 != nil && NativeArbitrumSushiIdentity(pool.ChainKey, pool.Protocol, pool.V2.Factory, pool.V2.CodeSHA256)
}

type SwapFact struct {
	Concentrated *ConcentratedSwapState `json:"concentrated,omitempty"`
	InfinityFee  *InfinityCLHistoryFee  `json:"infinity_fee,omitempty"`
	LFJBinID     *uint32                `json:"lfj_bin_id,omitempty"`
	AmountUnit   string                 `json:"amount_unit,omitempty"`
	EventID      string                 `json:"event_id"`
	TxHash       string                 `json:"tx_hash"`
	TxIndex      uint64                 `json:"tx_index"`
	LogIndex     uint64                 `json:"log_index"`
	PoolID       string                 `json:"pool_id"`
	Token0       string                 `json:"token0"`
	Token1       string                 `json:"token1"`
	Amount0In    Amount                 `json:"amount0_in"`
	Amount1In    Amount                 `json:"amount1_in"`
	Amount0Out   Amount                 `json:"amount0_out"`
	Amount1Out   Amount                 `json:"amount1_out"`
}

type InfinityCLHistoryFee struct {
	TotalPips    uint32 `json:"total_pips"`
	ProtocolPips uint32 `json:"protocol_pips"`
}

type ConcentratedSwapState struct {
	SqrtPriceX96 Amount `json:"sqrt_price_x96"`
	Tick         int32  `json:"tick"`
	Liquidity    Amount `json:"liquidity"`
}

func (s ConcentratedSwapState) Validate() error {
	price, priceErr := ParseAmount(string(s.SqrtPriceX96))
	liquidity, liquidityErr := ParseAmount(string(s.Liquidity))
	if priceErr != nil || liquidityErr != nil || liquidity.Big().BitLen() > 128 ||
		ValidateV3PriceTick(price.Big(), s.Tick) != nil {
		return errors.New("FACT_CL_SWAP_STATE")
	}
	return nil
}

const BentoBoxShareAmountUnit = "bentobox-share"
const TokenAtomAmountUnit = "token-atom"
const PairLiquidityDecoderSuffix = "+pair-liquidity/1"
const CLLiquidityDecoderSuffix = "+cl-liquidity/1"
const TridentShareDecoderSuffix = "+trident-shares/1"
const TridentLiquidityDecoderSuffix = "+trident-shares/2"

func SplitTridentSwapDecoder(version string) (string, bool) {
	if base, ok := strings.CutSuffix(version, TridentLiquidityDecoderSuffix); ok {
		return base, true
	}
	return strings.CutSuffix(version, TridentShareDecoderSuffix)
}

type FactBlock struct {
	Block     BlockRef        `json:"block"`
	Swaps     []SwapFact      `json:"swaps"`
	Liquidity []LiquidityFact `json:"liquidity,omitempty"`
	// NativeV3 is owner-side evidence derived from the same qualified raw
	// receipts. It is retained by staging, but not in the public fact codec.
	NativeV3 *NativeV3ReceiptWitness `json:"-"`
}

type NativeV3ReceiptScope struct {
	Oracle      bool `json:"oracle,omitempty"`
	PancakeFees bool `json:"pancake_fees,omitempty"`
}

type NativeV3ReceiptEvent struct {
	PoolID     string `json:"pool_id"`
	LogIndex   uint64 `json:"log_index"`
	Kind       string `json:"kind"`
	Amount0    Amount `json:"amount0,omitempty"`
	Amount1    Amount `json:"amount1,omitempty"`
	OldSetting uint32 `json:"old_setting,omitempty"`
	NewSetting uint32 `json:"new_setting,omitempty"`
}

type NativeV3ReceiptWitness struct {
	Pools  map[string]NativeV3ReceiptScope `json:"pools"`
	Events []NativeV3ReceiptEvent          `json:"events"`
}

type LiquidityFact struct {
	Initialization     *ConcentratedSwapState       `json:"initialization,omitempty"`
	Concentrated       *ConcentratedLiquidityChange `json:"concentrated,omitempty"`
	V4Position         *SingletonPositionChange     `json:"v4_position,omitempty"`
	InfinityCLPosition *SingletonPositionChange     `json:"infinity_cl_position,omitempty"`
	EventID            string                       `json:"event_id"`
	TxHash             string                       `json:"tx_hash"`
	TxIndex            uint64                       `json:"tx_index"`
	LogIndex           uint64                       `json:"log_index"`
	PoolID             string                       `json:"pool_id"`
	Token0             string                       `json:"token0"`
	Token1             string                       `json:"token1"`
	Kind               string                       `json:"kind"`
	Sender             string                       `json:"sender,omitempty"`
	Recipient          string                       `json:"recipient,omitempty"`
	Amount0            Amount                       `json:"amount0,omitempty"`
	Amount1            Amount                       `json:"amount1,omitempty"`
	AmountUnit         string                       `json:"amount_unit,omitempty"`
}

type ConcentratedLiquidityChange struct {
	Owner     string `json:"owner"`
	TickLower int32  `json:"tick_lower"`
	TickUpper int32  `json:"tick_upper"`
	Liquidity Amount `json:"liquidity"`
}

type SingletonPositionChange struct {
	Owner          string `json:"owner"`
	Salt           string `json:"salt"`
	TickLower      int32  `json:"tick_lower"`
	TickUpper      int32  `json:"tick_upper"`
	LiquidityDelta string `json:"liquidity_delta"`
}

func (p SingletonPositionChange) Validate() error {
	if len(p.LiquidityDelta) > 40 {
		return errors.New("FACT_V4_POSITION")
	}
	delta, ok := new(big.Int).SetString(p.LiquidityDelta, 10)
	if !ok || delta.String() != p.LiquidityDelta ||
		(delta.Sign() >= 0 && delta.BitLen() > 127) ||
		(delta.Sign() < 0 && delta.Cmp(new(big.Int).Neg(new(big.Int).Lsh(big.NewInt(1), 127))) < 0) ||
		ValidateEVMAddress(p.Owner) != nil || !rawEVMHash(p.Salt) ||
		p.TickLower < MinV3Tick || p.TickUpper > MaxV3Tick || p.TickLower >= p.TickUpper {
		return errors.New("FACT_V4_POSITION")
	}
	return nil
}

type FactBatch struct {
	SchemaVersion  uint32      `json:"schema_version"`
	DecoderVersion string      `json:"decoder_version"`
	Blocks         []FactBlock `json:"blocks"`
	RevertedBlocks []BlockRef  `json:"reverted_blocks"`
}

func SwapEventID(b BlockRef, tx, log uint64) string {
	return fmt.Sprintf("%s/%s/%d/%d", b.ChainKey, b.Hash, tx, log)
}
func rawEVMHash(h string) bool {
	b, e := hex.DecodeString(strings.TrimPrefix(h, "0x"))
	return e == nil && len(b) == 32 && strings.HasPrefix(h, "0x") && h == strings.ToLower(h)
}
func validFactBlock(b BlockRef) bool {
	return ValidateChain(b.ChainKey) == nil && strings.HasPrefix(b.ChainKey, "evm:") && rawEVMHash(b.Hash) && rawEVMHash(b.ParentHash) && b.TimestampMS > 0
}

func ValidSingletonHistoryPoolID(id string) bool {
	manager, pool, ok := strings.Cut(id, "/")
	return ok && ValidateEVMAddress(manager) == nil && manager != SingletonZeroAddress && rawEVMHash(pool)
}

func SingletonFactPool(pool Pool) bool {
	return pool.SingletonCL != nil && (pool.Protocol == "uniswap-v4" || pool.Protocol == "pancake-infinity-cl")
}

func (f FactBatch) Validate(kind string, tip BlockRef) error {
	decoderVersion, journalSingleton := SplitSingletonJournalDecoder(f.DecoderVersion)
	decoderVersion, fullCL := SplitCLJournalDecoder(decoderVersion)
	onlineSingleton := journalSingleton != 0
	historyDecoder, v4, infinity := SplitSingletonHistoryDecoder(decoderVersion)
	singleton := v4 != 0 || infinity
	if onlineSingleton && (singleton || decoderVersion != historyDecoder) {
		return errors.New("FACT_SCHEMA_OR_LIMIT")
	}
	if strings.HasSuffix(f.DecoderVersion, SingletonHistoryTransitionsSuffix) && (!singleton || v4 == 1) {
		return errors.New("FACT_SCHEMA_OR_LIMIT")
	}
	if singleton && kind != "BLOCK_COMMIT" {
		return errors.New("FACT_KIND")
	}
	if onlineSingleton {
		singleton, v4, infinity = true, 2, true
	}
	decoder, clSwap, clInit := SplitConcentratedStateDecoder(historyDecoder)
	decoder, clLiquidity := strings.CutSuffix(decoder, CLLiquidityDecoderSuffix)
	decoder, pairLiquidity := strings.CutSuffix(decoder, PairLiquidityDecoderSuffix)
	version, trident := SplitTridentSwapDecoder(decoder)
	if fullCL && (clSwap || clInit || clLiquidity || singleton && !onlineSingleton) {
		return errors.New("FACT_SCHEMA_OR_LIMIT")
	}
	nativeBNB := (version == NativeBNBV2SwapDecoder || version == NativeBNBPancakeSwapDecoder) && tip.ChainKey == "evm:56"
	nativeEthereum := version == NativeEthereumV2SwapDecoder && tip.ChainKey == "evm:1"
	nativeUniswapV3 := version == NativeUniswapV3SwapDecoder && NativeUniswapV3FactChain(tip.ChainKey)
	nativeOPStack := version == NativeOPStackSwapDecoder && NativeOPStackSwapChain(tip.ChainKey)
	slipstream := version == NativeSlipstreamSwapDecoder && tip.ChainKey == "evm:8453"
	sushi := version == NativeArbitrumSushiSwapDecoder && tip.ChainKey == "evm:42161"
	nativeAvalanche := (version == NativeAvalancheV3HistoryDecoder || version == AvalancheLFJHistoryDecoder || version == AvalancheLFJLegacyHistoryDecoder) &&
		tip.ChainKey == "evm:43114" && kind == "BLOCK_COMMIT"
	settlement := IsAvalancheSettlementDecoder(version) && tip.ChainKey == "evm:43114"
	if fullCL && !(version == NativeBNBPancakeSwapDecoder && nativeBNB || nativeUniswapV3 || nativeOPStack || slipstream || sushi || settlement) {
		return errors.New("FACT_POOL_SCOPE")
	}
	clSwap, clInit, clLiquidity = clSwap || fullCL, clInit || fullCL, clLiquidity || fullCL
	if f.SchemaVersion != 1 || (version != LegacyV2SwapDecoder && !nativeBNB && !nativeEthereum && !nativeUniswapV3 && !nativeOPStack && !slipstream && !sushi && !nativeAvalanche && !settlement) || len(f.Blocks)+len(f.RevertedBlocks) > 100000 {
		return errors.New("FACT_SCHEMA_OR_LIMIT")
	}
	if kind != "BLOCK_COMMIT" && kind != "REORG_COMMIT" {
		return errors.New("FACT_KIND")
	}
	if kind == "BLOCK_COMMIT" && (settlement && (len(f.Blocks) < 1 || len(f.Blocks) > 128) ||
		!settlement && len(f.Blocks) != 1 || len(f.RevertedBlocks) != 0) {
		return errors.New("FACT_BLOCK_REQUIRED")
	}
	seen := map[string]bool{}
	for i, b := range f.Blocks {
		if !validFactBlock(b.Block) || b.Block.ChainKey != tip.ChainKey {
			return errors.New("FACT_BLOCK_IDENTITY")
		}
		if i > 0 {
			p := f.Blocks[i-1].Block
			if !b.Block.Extends(p) {
				return errors.New("FACT_BLOCK_SEQUENCE")
			}
		}
		indices := make(map[uint64]bool)
		for j, s := range b.Swaps {
			if s.EventID != SwapEventID(b.Block, s.TxIndex, s.LogIndex) || seen[s.EventID] || indices[s.LogIndex] || !rawEVMHash(s.TxHash) || s.PoolID == "" || s.Token0 == "" || s.Token1 == "" || s.Token0 == s.Token1 {
				return errors.New("FACT_EVENT_IDENTITY")
			}
			seen[s.EventID] = true
			indices[s.LogIndex] = true
			if j > 0 {
				p := b.Swaps[j-1]
				if s.LogIndex <= p.LogIndex || s.TxIndex < p.TxIndex {
					return errors.New("FACT_EVENT_SEQUENCE")
				}
			}
			if s.LFJBinID != nil && ((version != AvalancheLFJHistoryDecoder && version != AvalancheLFJSettlementDecoder) || *s.LFJBinID > 0xffffff) {
				return errors.New("FACT_LFJ_BIN_ID")
			}
			if state := s.Concentrated; state != nil {
				if !clSwap && !(singleton && ValidSingletonHistoryPoolID(s.PoolID)) {
					return errors.New("FACT_CL_SWAP_STATE")
				}
				if err := state.Validate(); err != nil {
					return err
				}
			}
			if fee := s.InfinityFee; fee != nil && (!infinity || !ValidSingletonHistoryPoolID(s.PoolID) ||
				s.Concentrated == nil || fee.ProtocolPips > 4000 || fee.TotalPips > 1_000_000 || fee.ProtocolPips > fee.TotalPips) {
				return errors.New("FACT_INFINITY_CL_FEE")
			}
			if s.AmountUnit != "" && (s.AmountUnit != BentoBoxShareAmountUnit || !trident) {
				return errors.New("FACT_AMOUNT_UNIT")
			}
			if s.AmountUnit == BentoBoxShareAmountUnit &&
				!(s.Amount1In == "0" && s.Amount0Out == "0") &&
				!(s.Amount0In == "0" && s.Amount1Out == "0") {
				return errors.New("FACT_TRIDENT_SWAP_DIRECTION")
			}
			for _, amount := range []Amount{s.Amount0In, s.Amount1In, s.Amount0Out, s.Amount1Out} {
				if _, e := ParseAmount(string(amount)); e != nil {
					return e
				}
			}
		}
		for j, event := range b.Liquidity {
			id := SwapEventID(b.Block, event.TxIndex, event.LogIndex)
			position := event.Concentrated
			cl := clLiquidity && position != nil && event.AmountUnit == TokenAtomAmountUnit
			pair := position == nil && pairLiquidity && event.AmountUnit == TokenAtomAmountUnit
			tridentEvent := strings.HasSuffix(decoder, TridentLiquidityDecoderSuffix) && event.AmountUnit == BentoBoxShareAmountUnit
			singletonPool := singleton && ValidSingletonHistoryPoolID(event.PoolID)
			init := (clInit || singletonPool) && event.Initialization != nil && position == nil && event.AmountUnit == TokenAtomAmountUnit
			var singletonPosition *SingletonPositionChange
			if singletonPool && position == nil && event.Initialization == nil {
				if v4 >= 2 && event.InfinityCLPosition == nil {
					singletonPosition = event.V4Position
				}
				if infinity && event.V4Position == nil {
					singletonPosition = event.InfinityCLPosition
				}
			}
			if (!pair && !tridentEvent && !cl && !init && singletonPosition == nil) || position != nil && !cl ||
				(event.V4Position != nil || event.InfinityCLPosition != nil) != (singletonPosition != nil) ||
				(event.Initialization != nil) != init || event.EventID != id ||
				seen[id] || indices[event.LogIndex] || !rawEVMHash(event.TxHash) || event.Token0 >= event.Token1 {
				return errors.New("FACT_LIQUIDITY_IDENTITY")
			}
			if !(singletonPool && (init || singletonPosition != nil)) && (ValidateEVMAddress(event.PoolID) != nil || event.PoolID == SingletonZeroAddress) {
				return errors.New("FACT_LIQUIDITY_IDENTITY")
			}
			for _, address := range []string{event.Token0, event.Token1} {
				if ValidateEVMAddress(address) != nil || address == SingletonZeroAddress {
					return errors.New("FACT_LIQUIDITY_IDENTITY")
				}
			}
			if j > 0 && (event.LogIndex <= b.Liquidity[j-1].LogIndex || event.TxIndex < b.Liquidity[j-1].TxIndex) {
				return errors.New("FACT_EVENT_SEQUENCE")
			}
			if singletonPosition != nil {
				if event.Kind != "MODIFY_LIQUIDITY" || event.Sender != "" || event.Recipient != "" ||
					event.Amount0 != "" || event.Amount1 != "" || event.AmountUnit != "" {
					return errors.New("FACT_V4_POSITION")
				}
				if err := singletonPosition.Validate(); err != nil {
					return err
				}
				seen[id] = true
				indices[event.LogIndex] = true
				continue
			} else if init {
				if event.Kind != "INITIALIZE" || event.Sender != "" || event.Recipient != "" ||
					event.Amount0 != "0" || event.Amount1 != "0" || event.Initialization.Liquidity != "0" {
					return errors.New("FACT_CL_INITIALIZATION")
				}
				if err := event.Initialization.Validate(); err != nil {
					return err
				}
			} else if cl {
				liquidity, err := ParseAmount(string(position.Liquidity))
				validSender := event.Kind == "MINT" && ValidateEVMAddress(event.Sender) == nil ||
					event.Kind == "BURN" && event.Sender == ""
				if err != nil || liquidity.Big().BitLen() > 128 || !validSender || event.Recipient != "" ||
					ValidateEVMAddress(position.Owner) != nil || position.TickLower < MinV3Tick ||
					position.TickUpper > MaxV3Tick || position.TickLower >= position.TickUpper {
					return errors.New("FACT_CL_LIQUIDITY")
				}
			} else {
				switch event.Kind {
				case "MINT", "BURN":
					recipientValid := ValidateEVMAddress(event.Recipient) == nil
					if pair && event.Kind == "MINT" {
						recipientValid = event.Recipient == ""
					}
					if ValidateEVMAddress(event.Sender) != nil || !recipientValid {
						return errors.New("FACT_LIQUIDITY_PARTY")
					}
				case "SYNC":
					if event.Sender != "" || event.Recipient != "" {
						return errors.New("FACT_LIQUIDITY_PARTY")
					}
				default:
					return errors.New("FACT_LIQUIDITY_KIND")
				}
			}
			for _, raw := range []Amount{event.Amount0, event.Amount1} {
				amount, err := ParseAmount(string(raw))
				if err != nil || tridentEvent && event.Kind == "SYNC" && amount.Big().BitLen() > 112 {
					return errors.New("FACT_LIQUIDITY_AMOUNT")
				}
			}
			seen[id] = true
			indices[event.LogIndex] = true
		}
	}
	if len(f.Blocks) > 0 && f.Blocks[len(f.Blocks)-1].Block != tip {
		return errors.New("FACT_TIP_MISMATCH")
	}
	for i, b := range f.RevertedBlocks {
		if !validFactBlock(b) || b.ChainKey != tip.ChainKey {
			return errors.New("FACT_REVERT_IDENTITY")
		}
		if i > 0 {
			p := f.RevertedBlocks[i-1]
			if !p.Extends(b) {
				return errors.New("FACT_REVERT_SEQUENCE")
			}
		}
	}
	if kind == "REORG_COMMIT" {
		if len(f.RevertedBlocks) == 0 {
			return errors.New("FACT_REVERT_REQUIRED")
		}
		last := f.RevertedBlocks[len(f.RevertedBlocks)-1]
		if len(f.Blocks) > 0 {
			first := f.Blocks[0].Block
			if first.Number != last.Number || first.ParentHash != last.ParentHash {
				return errors.New("FACT_REORG_ANCESTOR")
			}
		} else if !last.Extends(tip) {
			return errors.New("FACT_REORG_ANCESTOR")
		}
	}
	return nil
}
