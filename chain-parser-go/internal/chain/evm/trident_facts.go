package evm

import (
	"bytes"
	"context"
	"encoding/hex"
	"errors"
	"sort"
	"strings"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"

	"github.com/ethereum/go-ethereum/crypto"
)

var tridentSwapTopic = crypto.Keccak256Hash([]byte("Swap(address,address,address,uint256,uint256)")).Hex()

// TridentSwapFact records the pool's swap event in BentoBox shares.
type TridentSwapFact struct {
	EventID      string
	TxHash       string
	TxIndex      uint64
	LogIndex     uint64
	PoolID       string
	Recipient    string
	TokenIn      string
	TokenOut     string
	InputShares  domain.Amount
	OutputShares domain.Amount
}

// DecodeTridentSwapFacts binds each admitted pool event to its receipt and block.
func DecodeTridentSwapFacts(ctx context.Context, block domain.BlockRef, receipts []Receipt, pools []config.PoolConfig) ([]TridentSwapFact, error) {
	scope := make(map[string]config.PoolConfig)
	for _, pool := range pools {
		if pool.Protocol == domain.TridentProtocol && pool.TridentConstantProduct != nil {
			scope[pool.ID] = pool
		}
	}
	facts := []TridentSwapFact{}
	if len(scope) == 0 {
		return facts, ctx.Err()
	}
	for _, receipt := range receipts {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		for _, log := range receipt.Logs {
			if err := ctx.Err(); err != nil {
				return nil, err
			}
			pool, ok := scope[strings.ToLower(log.Address)]
			if !ok || len(log.Topics) == 0 || !strings.EqualFold(log.Topics[0], tridentSwapTopic) {
				continue
			}
			fact, err := decodeTridentSwapFact(block, receipt, log, pool)
			if err != nil {
				return nil, err
			}
			facts = append(facts, fact)
		}
	}
	sort.Slice(facts, func(i, j int) bool { return facts[i].LogIndex < facts[j].LogIndex })
	for i := 1; i < len(facts); i++ {
		if facts[i].LogIndex == facts[i-1].LogIndex || facts[i].TxIndex < facts[i-1].TxIndex {
			return nil, errors.New("TRIDENT_SWAP_SEQUENCE")
		}
	}
	return facts, ctx.Err()
}

func decodeTridentSwapFact(block domain.BlockRef, receipt Receipt, log Log, pool config.PoolConfig) (TridentSwapFact, error) {
	var fact TridentSwapFact
	if len(log.Topics) != 4 {
		return fact, errors.New("TRIDENT_SWAP_ABI_TOPICS")
	}
	tx, index, err := bindTridentLog(block, receipt, log)
	if err != nil {
		return fact, err
	}
	addresses := [3]string{}
	for i, topic := range log.Topics[1:] {
		if !strings.HasPrefix(topic, "0x") {
			return fact, errors.New("TRIDENT_SWAP_ABI_ADDRESS")
		}
		raw, err := hex.DecodeString(topic[2:])
		if err != nil || len(raw) != 32 || !bytes.Equal(raw[:12], make([]byte, 12)) {
			return fact, errors.New("TRIDENT_SWAP_ABI_ADDRESS")
		}
		addresses[i] = "0x" + hex.EncodeToString(raw[12:])
	}
	recipient, in, out := addresses[0], addresses[1], addresses[2]
	if (in != pool.Token0 || out != pool.Token1) && (in != pool.Token1 || out != pool.Token0) {
		return fact, errors.New("TRIDENT_SWAP_TOKEN_BINDING")
	}
	if !strings.HasPrefix(log.Data, "0x") {
		return fact, errors.New("TRIDENT_SWAP_ABI_AMOUNTS")
	}
	raw, err := hex.DecodeString(log.Data[2:])
	if err != nil || len(raw) != 64 {
		return fact, errors.New("TRIDENT_SWAP_ABI_AMOUNTS")
	}
	input, err := domain.AmountFromBytes(raw[:32])
	if err != nil {
		return fact, err
	}
	output, err := domain.AmountFromBytes(raw[32:])
	if err != nil {
		return fact, err
	}
	return TridentSwapFact{EventID: domain.SwapEventID(block, tx, index), TxHash: strings.ToLower(log.TxHash),
		TxIndex: tx, LogIndex: index, PoolID: pool.ID, Recipient: recipient, TokenIn: in, TokenOut: out,
		InputShares: input, OutputShares: output}, nil
}

func bindTridentLog(block domain.BlockRef, receipt Receipt, log Log) (uint64, uint64, error) {
	if log.Removed || receipt.Status != "0x1" || receipt.PostState != "" ||
		!singletonHex(block.Hash, 32) || !strings.EqualFold(block.Hash, receipt.BlockHash) ||
		!strings.EqualFold(block.Hash, log.BlockHash) || !singletonHex(receipt.TxHash, 32) || !strings.EqualFold(receipt.TxHash, log.TxHash) {
		return 0, 0, errors.New("TRIDENT_EVENT_RECEIPT_BINDING")
	}
	for _, field := range []string{receipt.BlockNumber, log.BlockNumber} {
		if field != "" {
			number, err := canonicalIndex(field)
			if err != nil || number != block.Number {
				return 0, 0, errors.New("TRIDENT_EVENT_RECEIPT_BINDING")
			}
		}
	}
	tx, err := canonicalIndex(log.TxIndex)
	if err != nil {
		return 0, 0, err
	}
	receiptTx, err := canonicalIndex(receipt.TxIndex)
	if err != nil || receiptTx != tx {
		return 0, 0, errors.New("TRIDENT_EVENT_RECEIPT_BINDING")
	}
	index, err := canonicalIndex(log.Index)
	if err != nil {
		return 0, 0, err
	}
	return tx, index, nil
}
