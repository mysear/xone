package evm

import (
	"context"
	"encoding/hex"
	"errors"
	"sort"
	"strings"

	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

var (
	tridentMintTopic = crypto.Keccak256Hash([]byte("Mint(address,uint256,uint256,address)")).Hex()
	tridentBurnTopic = crypto.Keccak256Hash([]byte("Burn(address,uint256,uint256,address)")).Hex()
	tridentSyncTopic = crypto.Keccak256Hash([]byte("Sync(uint256,uint256)")).Hex()
)

// TridentLiquidityFact preserves the event amounts in BentoBox shares.
// Amount0 and Amount1 are reserve observations for Sync and flows for Mint or Burn.
type TridentLiquidityFact struct {
	EventID, TxHash   string
	TxIndex, LogIndex uint64
	PoolID, Kind      string
	Token0, Token1    string
	Sender, Recipient string
	Amount0, Amount1  domain.Amount
	AmountUnit        string
}

func DecodeTridentLiquidityFacts(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig) ([]TridentLiquidityFact, error) {
	scope := make(map[string]config.PoolConfig)
	for _, pool := range pools {
		if pool.Protocol == domain.TridentProtocol && pool.TridentConstantProduct != nil {
			scope[pool.ID] = pool
		}
	}
	facts := []TridentLiquidityFact{}
	if len(scope) == 0 {
		return facts, ctx.Err()
	}
	for _, receipt := range receipts {
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			pool, ok := scope[strings.ToLower(log.Address)]
			if !ok || len(log.Topics) == 0 {
				continue
			}
			var kind string
			switch strings.ToLower(log.Topics[0]) {
			case tridentMintTopic:
				kind = "MINT"
			case tridentBurnTopic:
				kind = "BURN"
			case tridentSyncTopic:
				kind = "SYNC"
			default:
				continue
			}
			fact, err := decodeTridentLiquidityFact(block, receipt, log, pool, kind)
			if err != nil {
				return nil, err
			}
			facts = append(facts, fact)
		}
	}
	sort.Slice(facts, func(i, j int) bool { return facts[i].LogIndex < facts[j].LogIndex })
	for i := 1; i < len(facts); i++ {
		if facts[i].LogIndex == facts[i-1].LogIndex || facts[i].TxIndex < facts[i-1].TxIndex {
			return nil, errors.New("TRIDENT_LIQUIDITY_SEQUENCE")
		}
	}
	return facts, ctx.Err()
}

func verifyTridentReserveEvents(ctx context.Context, block domain.BlockRef, receipts []Receipt, configPools []config.PoolConfig, pools []domain.Pool) error {
	facts, err := DecodeTridentLiquidityFacts(ctx, block, receipts, configPools)
	if err != nil {
		return err
	}
	last := make(map[string]TridentLiquidityFact)
	for _, fact := range facts {
		if fact.Kind == "SYNC" {
			last[fact.PoolID] = fact
		}
	}
	for _, pool := range pools {
		if sync, exists := last[pool.PoolID]; exists {
			state := pool.TridentConstantProduct
			if state == nil || sync.Token0 != pool.Token0 || sync.Token1 != pool.Token1 ||
				sync.Amount0 != state.Tokens[0].ReserveShares || sync.Amount1 != state.Tokens[1].ReserveShares {
				return errors.New("TRIDENT_SYNC_RESERVE_MISMATCH")
			}
			delete(last, pool.PoolID)
		}
	}
	if len(last) != 0 {
		return errors.New("TRIDENT_SYNC_POOL_MISSING")
	}
	return nil
}

func decodeTridentLiquidityFact(block domain.BlockRef, receipt Receipt, log Log, pool config.PoolConfig, kind string) (TridentLiquidityFact, error) {
	tx, index, err := bindTridentLog(block, receipt, log)
	if err != nil {
		return TridentLiquidityFact{}, err
	}
	fact := TridentLiquidityFact{
		EventID: domain.SwapEventID(block, tx, index), TxHash: strings.ToLower(log.TxHash), TxIndex: tx,
		LogIndex: index, PoolID: pool.ID, Kind: kind, Token0: pool.Token0, Token1: pool.Token1,
		AmountUnit: domain.BentoBoxShareAmountUnit,
	}
	if kind == "SYNC" {
		if len(log.Topics) != 1 {
			return TridentLiquidityFact{}, errors.New("TRIDENT_LIQUIDITY_ABI_TOPICS")
		}
	} else {
		if len(log.Topics) != 3 {
			return TridentLiquidityFact{}, errors.New("TRIDENT_LIQUIDITY_ABI_TOPICS")
		}
		for i, destination := range []*string{&fact.Sender, &fact.Recipient} {
			topic := log.Topics[i+1]
			if !singletonHex(topic, 32) || topic[2:26] != strings.Repeat("0", 24) {
				return TridentLiquidityFact{}, errors.New("TRIDENT_LIQUIDITY_ABI_ADDRESS")
			}
			*destination = "0x" + strings.ToLower(topic[26:])
		}
	}
	if !singletonHex(log.Data, 64) {
		return TridentLiquidityFact{}, errors.New("TRIDENT_LIQUIDITY_ABI_AMOUNTS")
	}
	data, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return TridentLiquidityFact{}, err
	}
	width := 256
	if kind == "SYNC" {
		width = 112
	}
	for i, destination := range []*domain.Amount{&fact.Amount0, &fact.Amount1} {
		word, err := wordUint(data[i*32:(i+1)*32], width)
		if err != nil {
			return TridentLiquidityFact{}, err
		}
		*destination = domain.Amount(word.String())
	}
	return fact, nil
}
