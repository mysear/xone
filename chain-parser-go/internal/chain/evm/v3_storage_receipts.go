package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"math/big"
	"strings"

	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/domain"
)

var (
	v3OracleGrowTopic = crypto.Keccak256Hash([]byte("IncreaseObservationCardinalityNext(uint16,uint16)")).Hex()
	v3SetFeeTopic     = crypto.Keccak256Hash([]byte("SetFeeProtocol(uint32,uint32,uint32,uint32)")).Hex()
	v3CollectFeeTopic = crypto.Keccak256Hash([]byte("CollectProtocol(address,address,uint128,uint128)")).Hex()
	v3FlashTopic      = crypto.Keccak256Hash([]byte("Flash(address,address,uint256,uint256,uint256,uint256)")).Hex()
)

// Only native-qualified receipt callers can attach this witness. An empty
// event list is complete evidence for the listed pools, unlike an absent witness.
func attachNativeV3ReceiptWitness(ctx context.Context, blocks []domain.FactBlock, receipts [][]Receipt, pools []domain.Pool) error {
	scope := make(map[string]domain.NativeV3ReceiptScope)
	for _, pool := range pools {
		if pool.V3 == nil || (pool.Protocol != "uniswap-v3" && pool.Protocol != "pancake-v3") {
			continue
		}
		covered := domain.NativeV3ReceiptScope{
			Oracle: pool.V3.Oracle != nil, PancakeFees: pool.Protocol == "pancake-v3" && pool.V3.SwapFees != nil,
		}
		if covered.Oracle || covered.PancakeFees {
			scope[pool.PoolID] = covered
		}
	}
	if len(scope) == 0 {
		return nil
	}
	if len(blocks) != len(receipts) {
		return errors.New("NATIVE_V3_RECEIPT_RANGE")
	}
	for i := range blocks {
		witness := &domain.NativeV3ReceiptWitness{Pools: scope, Events: []domain.NativeV3ReceiptEvent{}}
		for _, log := range qualifiedLogStream(receipts[i]) {
			if err := ctx.Err(); err != nil {
				return err
			}
			pool := strings.ToLower(log.Address)
			covered, ok := scope[pool]
			if !ok || len(log.Topics) == 0 {
				continue
			}
			event, err := decodeNativeV3ReceiptEvent(log, pool, covered)
			if err != nil {
				return err
			}
			if event.Kind != "" {
				witness.Events = append(witness.Events, event)
			}
		}
		blocks[i].NativeV3 = witness
	}
	return ctx.Err()
}

func decodeNativeV3ReceiptEvent(log Log, pool string, scope domain.NativeV3ReceiptScope) (domain.NativeV3ReceiptEvent, error) {
	var event domain.NativeV3ReceiptEvent
	topic := strings.ToLower(log.Topics[0])
	var words, topics int
	if topic == v3OracleGrowTopic && scope.Oracle {
		event.Kind, words, topics = "grow", 2, 1
	} else if scope.PancakeFees {
		switch topic {
		case pancakeV3SwapTopic:
			event.Kind, words, topics = "swap", 7, 3
		case v3FlashTopic:
			event.Kind, words, topics = "flash", 4, 3
		case v3CollectFeeTopic:
			event.Kind, words, topics = "collect", 2, 3
		case v3SetFeeTopic:
			event.Kind, words, topics = "rate", 4, 1
		}
	}
	if event.Kind == "" {
		return event, nil
	}
	invalid := errors.New("NATIVE_V3_RECEIPT_ABI")
	if log.Removed || len(log.Topics) != topics || !receiptHex(log.Data, words*32) {
		return event, invalid
	}
	index, err := canonicalIndex(log.Index)
	if err != nil {
		return event, invalid
	}
	event.PoolID, event.LogIndex = pool, index
	raw, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return event, invalid
	}
	read := func(word int) *big.Int { return new(big.Int).SetBytes(raw[word*32 : (word+1)*32]) }
	switch event.Kind {
	case "grow":
		old, next := read(0), read(1)
		if old.BitLen() > 16 || next.BitLen() > 16 || old.Sign() == 0 || next.Cmp(old) <= 0 {
			return event, invalid
		}
		event.OldSetting, event.NewSetting = uint32(old.Uint64()), uint32(next.Uint64())
	case "rate":
		var packed [2]uint32
		for i := 0; i < words; i++ {
			rate := read(i)
			if rate.BitLen() > 16 || (rate.Sign() != 0 && (rate.Uint64() < 1000 || rate.Uint64() > 4000)) {
				return event, invalid
			}
			packed[i/2] |= uint32(rate.Uint64()) << (16 * (i % 2))
		}
		event.OldSetting, event.NewSetting = packed[0], packed[1]
	default:
		if event.Kind == "swap" {
			if _, err := decodeSwapAmounts(raw, topic); err != nil {
				return event, err
			}
		}
		a, b := read(words-2), read(words-1)
		if event.Kind != "flash" && (a.BitLen() > 128 || b.BitLen() > 128) {
			return event, invalid
		}
		event.Amount0, event.Amount1 = domain.Amount(a.String()), domain.Amount(b.String())
	}
	return event, nil
}

type nativePancakeV3FeeLedger struct {
	fees [2]*big.Int
	rate uint32
}

func (l *nativePancakeV3FeeLedger) apply(event domain.NativeV3ReceiptEvent) error {
	if event.Kind == "grow" {
		return nil
	}
	if event.Kind == "rate" {
		if l.rate != event.OldSetting {
			return errors.New("PANCAKE_V3_RECEIPT_FEE_RATE_MISMATCH")
		}
		l.rate = event.NewSetting
		return nil
	}
	width128 := new(big.Int).Lsh(big.NewInt(1), 128)
	width256 := new(big.Int).Lsh(big.NewInt(1), 256)
	for i, value := range [2]domain.Amount{event.Amount0, event.Amount1} {
		amount := value.Big()
		if amount == nil || amount.Sign() < 0 || amount.BitLen() > 256 {
			return errors.New("PANCAKE_V3_RECEIPT_FEE_AMOUNT")
		}
		switch event.Kind {
		case "collect":
			if l.fees[i].Cmp(amount) < 0 {
				return errors.New("PANCAKE_V3_RECEIPT_FEE_COLLECT")
			}
			l.fees[i].Sub(l.fees[i], amount)
		case "swap", "flash":
			if event.Kind == "flash" {
				rate := (l.rate >> (16 * i)) & 65535
				// The original flash path uses Solidity 0.7 wrapping multiplication.
				amount.Mul(amount, new(big.Int).SetUint64(uint64(rate)))
				amount.Mod(amount, width256).Quo(amount, big.NewInt(10000))
			}
			l.fees[i].Add(l.fees[i], amount).Mod(l.fees[i], width128)
		default:
			return errors.New("PANCAKE_V3_RECEIPT_FEE_EVENT")
		}
	}
	return nil
}

// Replay counters only for pools covered by all verified blocks in the window.
// Older public facts can still be read without manufacturing raw evidence.
func verifyNativePancakeV3FeeReceipts(parent, child []domain.Pool, blocks []domain.FactBlock) error {
	before := make(map[string]*domain.V3State)
	for _, pool := range parent {
		if pool.Protocol == "pancake-v3" && pool.V3 != nil && pool.V3.SwapFees != nil {
			before[pool.PoolID] = pool.V3
		}
	}
	ledgers := make(map[string]*nativePancakeV3FeeLedger)
	for _, pool := range child {
		initial := before[pool.PoolID]
		if initial == nil || pool.Protocol != "pancake-v3" || pool.V3 == nil || pool.V3.SwapFees == nil {
			continue
		}
		covered := true
		for _, block := range blocks {
			if block.NativeV3 == nil || !block.NativeV3.Pools[pool.PoolID].PancakeFees {
				covered = false
				break
			}
		}
		if !covered {
			continue
		}
		fees := initial.SwapFees
		ledger := &nativePancakeV3FeeLedger{fees: [2]*big.Int{fees.ProtocolFees0.Big(), fees.ProtocolFees1.Big()}, rate: initial.FeeProtocol}
		if ledger.fees[0] == nil || ledger.fees[1] == nil {
			return errors.New("PANCAKE_V3_RECEIPT_FEE_AMOUNT")
		}
		ledgers[pool.PoolID] = ledger
	}
	if len(ledgers) == 0 {
		return nil
	}
	for _, block := range blocks {
		for _, event := range block.NativeV3.Events {
			if ledger := ledgers[event.PoolID]; ledger != nil {
				if err := ledger.apply(event); err != nil {
					return err
				}
			}
		}
	}
	for _, pool := range child {
		if ledger := ledgers[pool.PoolID]; ledger != nil {
			fees := pool.V3.SwapFees
			if ledger.rate != pool.V3.FeeProtocol || ledger.fees[0].String() != fees.ProtocolFees0.String() ||
				ledger.fees[1].String() != fees.ProtocolFees1.String() {
				return errors.New("PANCAKE_V3_RECEIPT_FEE_LEDGER_MISMATCH")
			}
		}
	}
	return nil
}
