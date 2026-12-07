package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"math/big"
	"strings"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// PoolManager events from Uniswap/v4-core bea7f6d1.
var v4HistorySwapTopic = "0x" + hex.EncodeToString(singletonKeccak([]byte("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)")))
var v4HistoryInitializeTopic = "0x" + hex.EncodeToString(singletonKeccak([]byte("Initialize(bytes32,address,address,uint24,int24,address,uint160,int24)")))
var v4HistoryModifyLiquidityTopic = "0x" + hex.EncodeToString(singletonKeccak([]byte("ModifyLiquidity(bytes32,address,int24,int24,int256,bytes32)")))

// CLPoolManager uses the same position event and different initialization
// and swap layouts at pancakeswap/infinity-core 3c5ef1be.
var infinityCLHistorySwapTopic = "0x" + hex.EncodeToString(singletonKeccak([]byte("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24,uint16)")))
var infinityCLHistoryInitializeTopic = "0x" + hex.EncodeToString(singletonKeccak([]byte("Initialize(bytes32,address,address,address,uint24,bytes32,uint160,int24)")))

func singletonHistoryPool(pool config.PoolConfig) bool {
	v := pool.SingletonCL
	if (pool.Protocol != "uniswap-v4" && pool.Protocol != "pancake-infinity-cl") || v == nil ||
		domain.ValidateEVMIdentity(v.Manager, v.ExpectedManagerCodeSHA256) != nil ||
		pool.FeeDenominator != 1_000_000 || pool.FeeNumerator != uint64(v.LPFee) {
		return false
	}
	id, err := domain.SingletonPoolID(pool.Protocol, v.Manager, pool.Token0, pool.Token1, v.LPFee, v.TickSpacing, v.Parameters)
	return err == nil && v.PoolID == id && pool.ID == v.Manager+"/"+id
}

func singletonHistoryPoolEnabled(pool config.PoolConfig, v4 uint8, infinity bool) bool {
	return (v4 != 0 && pool.Protocol == "uniswap-v4" || infinity && pool.Protocol == "pancake-infinity-cl") &&
		singletonHistoryPool(pool)
}

func decodeSingletonHistory(ctx context.Context, facts *domain.FactBlock, receipts []Receipt, pools []config.PoolConfig, v4 uint8, infinity bool) error {
	scope := map[string]map[string]config.PoolConfig{}
	for _, pool := range pools {
		if err := ctx.Err(); err != nil {
			return err
		}
		if singletonHistoryPoolEnabled(pool, v4, infinity) {
			v := pool.SingletonCL
			if scope[v.Manager] == nil {
				scope[v.Manager] = map[string]config.PoolConfig{}
			}
			scope[v.Manager][v.PoolID] = pool
		}
	}
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return err
			}
			manager := scope[strings.ToLower(log.Address)]
			if manager == nil || len(log.Topics) == 0 {
				continue
			}
			topic := strings.ToLower(log.Topics[0])
			switch topic {
			case v4HistorySwapTopic, v4HistoryInitializeTopic:
				if v4 == 0 {
					continue
				}
			case infinityCLHistorySwapTopic, infinityCLHistoryInitializeTopic:
				if !infinity {
					continue
				}
			case v4HistoryModifyLiquidityTopic:
				if v4 < 2 && !infinity {
					continue
				}
			default:
				continue
			}
			if len(log.Topics) < 2 || !receiptHex(log.Topics[1], 32) {
				return errors.New("SINGLETON_HISTORY_POOL_TOPIC")
			}
			pool, ok := manager[strings.ToLower(log.Topics[1])]
			if !ok {
				continue
			}
			infinityPool := pool.Protocol == "pancake-infinity-cl"
			swap, initialize := v4HistorySwapTopic, v4HistoryInitializeTopic
			if infinityPool {
				swap, initialize = infinityCLHistorySwapTopic, infinityCLHistoryInitializeTopic
			}
			if topic == v4HistoryModifyLiquidityTopic && !infinityPool && v4 < 2 {
				continue
			}
			if topic != swap && topic != initialize && topic != v4HistoryModifyLiquidityTopic {
				return errors.New("SINGLETON_HISTORY_PROTOCOL_TOPIC")
			}
			tx, err := quantity(log.TxIndex)
			if err != nil {
				return err
			}
			index, err := quantity(log.Index)
			if err != nil {
				return err
			}
			id := domain.SwapEventID(facts.Block, tx, index)
			switch topic {
			case swap:
				amounts, post, fee, err := decodeSingletonHistorySwap(log, pool.SingletonCL.LPFee, infinityPool)
				if err != nil {
					return err
				}
				facts.Swaps = append(facts.Swaps, domain.SwapFact{
					EventID: id, TxHash: receipt.TxHash, TxIndex: tx, LogIndex: index,
					PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Concentrated: post, InfinityFee: fee,
					Amount0In: amounts[0], Amount1In: amounts[1], Amount0Out: amounts[2], Amount1Out: amounts[3],
				})
			case initialize:
				post, err := decodeSingletonHistoryInitialize(log, pool, infinityPool)
				if err != nil {
					return err
				}
				facts.Liquidity = append(facts.Liquidity, domain.LiquidityFact{
					EventID: id, TxHash: receipt.TxHash, TxIndex: tx, LogIndex: index,
					PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1, Initialization: post,
					Kind: "INITIALIZE", Amount0: "0", Amount1: "0", AmountUnit: domain.TokenAtomAmountUnit,
				})
			case v4HistoryModifyLiquidityTopic:
				change, err := decodeSingletonHistoryPosition(log, pool.SingletonCL.TickSpacing)
				if err != nil {
					return err
				}
				event := domain.LiquidityFact{
					EventID: id, TxHash: receipt.TxHash, TxIndex: tx, LogIndex: index,
					PoolID: pool.ID, Token0: pool.Token0, Token1: pool.Token1,
					Kind: "MODIFY_LIQUIDITY",
				}
				if infinityPool {
					event.InfinityCLPosition = change
				} else {
					event.V4Position = change
				}
				facts.Liquidity = append(facts.Liquidity, event)
			}
		}
	}
	return ctx.Err()
}

func decodeSingletonHistoryPosition(log Log, spacing int32) (*domain.SingletonPositionChange, error) {
	if len(log.Topics) != 3 || !receiptHex(log.Data, 128) {
		return nil, errors.New("SINGLETON_HISTORY_POSITION_ABI")
	}
	raw, _ := hex.DecodeString(log.Data[2:])
	lower, err0 := wordInt(raw[:32], 24)
	upper, err1 := wordInt(raw[32:64], 24)
	delta, err2 := wordInt(raw[64:96], 128)
	if err0 != nil || err1 != nil || err2 != nil || spacing <= 0 ||
		lower.Int64()%int64(spacing) != 0 || upper.Int64()%int64(spacing) != 0 {
		return nil, errors.New("SINGLETON_HISTORY_POSITION_ABI")
	}
	change := &domain.SingletonPositionChange{
		Owner: singletonHistoryAddressWord(log.Topics[2]), Salt: "0x" + hex.EncodeToString(raw[96:]),
		TickLower: int32(lower.Int64()), TickUpper: int32(upper.Int64()), LiquidityDelta: delta.String(),
	}
	if err := change.Validate(); err != nil {
		return nil, err
	}
	return change, nil
}

func singletonHistoryAddressWord(topic string) string {
	if !receiptHex(topic, 32) || topic[2:26] != strings.Repeat("0", 24) {
		return ""
	}
	return "0x" + strings.ToLower(topic[26:])
}

func decodeSingletonHistorySwap(log Log, lpFee uint32, infinity bool) ([4]domain.Amount, *domain.ConcentratedSwapState, *domain.InfinityCLHistoryFee, error) {
	amounts := [4]domain.Amount{"0", "0", "0", "0"}
	width := 192
	if infinity {
		width = 224
	}
	if len(log.Topics) != 3 || singletonHistoryAddressWord(log.Topics[2]) == "" || !receiptHex(log.Data, width) {
		return amounts, nil, nil, errors.New("SINGLETON_HISTORY_SWAP_ABI")
	}
	raw, _ := hex.DecodeString(log.Data[2:])
	delta0, err0 := wordInt(raw[:32], 128)
	delta1, err1 := wordInt(raw[32:64], 128)
	price, err2 := wordUint(raw[64:96], 160)
	liquidity, err3 := wordUint(raw[96:128], 128)
	tick, err4 := wordInt(raw[128:160], 24)
	fee, err5 := wordUint(raw[160:192], 24)
	if err0 != nil || err1 != nil || err2 != nil || err3 != nil || err4 != nil || err5 != nil {
		return amounts, nil, nil, errors.New("SINGLETON_HISTORY_SWAP_ABI")
	}
	var infinityFee *domain.InfinityCLHistoryFee
	if infinity {
		protocolFee, err := wordUint(raw[192:], 16)
		if err != nil || protocolFee.Uint64() > 4000 || fee.Uint64() != singletonHistoryCombinedFee(lpFee, protocolFee.Uint64()) {
			return amounts, nil, nil, errors.New("INFINITY_CL_HISTORY_SWAP_FEE")
		}
		infinityFee = &domain.InfinityCLHistoryFee{TotalPips: uint32(fee.Uint64()), ProtocolPips: uint32(protocolFee.Uint64())}
	} else if fee.Uint64() < uint64(lpFee) || fee.Uint64() > singletonHistoryCombinedFee(lpFee, 1000) {
		return amounts, nil, nil, errors.New("V4_HISTORY_SWAP_FEE")
	}
	// PoolManager emits caller deltas. Negative values are owed to the
	// manager, positive values are received. A swap can round output to zero.
	if delta0.Sign() > 0 && delta1.Sign() >= 0 ||
		delta1.Sign() > 0 && delta0.Sign() >= 0 ||
		delta0.Sign() < 0 && delta1.Sign() < 0 {
		return amounts, nil, nil, errors.New("SINGLETON_HISTORY_SWAP_DIRECTION")
	}
	for i, delta := range []*big.Int{delta0, delta1} {
		if delta.Sign() < 0 {
			amounts[i] = domain.Amount(delta.Neg(delta).String())
		} else {
			amounts[i+2] = domain.Amount(delta.String())
		}
	}
	post := &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: int32(tick.Int64()), Liquidity: domain.Amount(liquidity.String())}
	if err := post.Validate(); err != nil {
		return amounts, nil, nil, err
	}
	return amounts, post, infinityFee, nil
}

func singletonHistoryCombinedFee(lpFee uint32, protocolFee uint64) uint64 {
	return uint64(lpFee) + protocolFee - uint64(lpFee)*protocolFee/1_000_000
}

func decodeSingletonHistoryInitialize(log Log, pool config.PoolConfig, infinity bool) (*domain.ConcentratedSwapState, error) {
	if len(log.Topics) != 4 || singletonHistoryAddressWord(log.Topics[2]) != pool.Token0 ||
		singletonHistoryAddressWord(log.Topics[3]) != pool.Token1 || !receiptHex(log.Data, 160) {
		return nil, errors.New("SINGLETON_HISTORY_INITIALIZE_ABI")
	}
	raw, _ := hex.DecodeString(log.Data[2:])
	v := pool.SingletonCL
	hookWord, feeWord := raw[64:96], raw[:32]
	if infinity {
		hookWord, feeWord = raw[:32], raw[32:64]
		if "0x"+hex.EncodeToString(raw[64:96]) != v.Parameters {
			return nil, errors.New("INFINITY_CL_HISTORY_INITIALIZE_PARAMETERS")
		}
	} else {
		spacing, err := wordInt(raw[32:64], 24)
		if err != nil || spacing.Int64() != int64(v.TickSpacing) {
			return nil, errors.New("V4_HISTORY_INITIALIZE_SPACING")
		}
	}
	fee, err0 := wordUint(feeWord, 24)
	hooks, err1 := wordUint(hookWord, 160)
	price, err2 := wordUint(raw[96:128], 160)
	tick, err3 := wordInt(raw[128:], 24)
	if err0 != nil || err1 != nil || err2 != nil || err3 != nil || fee.Uint64() != uint64(v.LPFee) || hooks.Sign() != 0 {
		return nil, errors.New("SINGLETON_HISTORY_INITIALIZE_KEY")
	}
	initial := &domain.ConcentratedSwapState{SqrtPriceX96: domain.Amount(price.String()), Tick: int32(tick.Int64()), Liquidity: "0"}
	if err := initial.Validate(); err != nil {
		return nil, err
	}
	upper, _ := domain.SqrtRatioAtTick(initial.Tick + 1)
	if price.Cmp(upper) == 0 {
		return nil, errors.New("SINGLETON_HISTORY_INITIALIZE_TICK")
	}
	return initial, nil
}
