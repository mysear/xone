package evm

import (
	"context"
	"errors"
	"fmt"
	"math/big"
	"strings"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type TridentReplayAccountRequest struct {
	Address string   `json:"address"`
	Slots   []string `json:"slots"`
}

type TridentReplayStorage struct {
	Slot  string `json:"slot"`
	Value string `json:"value"`
}

// TridentReplayAccount uses the local EVM FixtureAccount JSON shape.
type TridentReplayAccount struct {
	Address string                 `json:"address"`
	Exists  bool                   `json:"exists"`
	Balance domain.Amount          `json:"balance"`
	Nonce   uint64                 `json:"nonce"`
	Code    string                 `json:"code"`
	Storage []TridentReplayStorage `json:"storage"`
}

type TridentReplayAccounts struct {
	StateRoot string                 `json:"state_root"`
	Accounts  []TridentReplayAccount `json:"accounts"`
}

func (a *Adapter) ReadTridentReplayAccounts(ctx context.Context, block domain.BlockRef, requests []TridentReplayAccountRequest) (TridentReplayAccounts, error) {
	var result TridentReplayAccounts
	if block.ChainKey != a.Chain.Key || !singletonHex(block.Hash, 32) || len(requests) == 0 || len(requests) > 32 {
		return result, errors.New("TRIDENT_REPLAY_SCOPE")
	}
	totalSlots := 0
	addresses := make(map[string]bool)
	for _, request := range requests {
		if domain.ValidateEVMAddress(request.Address) != nil || addresses[request.Address] ||
			len(request.Slots) > 64 || totalSlots+len(request.Slots) > 256 {
			return result, errors.New("TRIDENT_REPLAY_SCOPE")
		}
		addresses[request.Address] = true
		totalSlots += len(request.Slots)
		seen := make(map[string]bool)
		for _, slot := range request.Slots {
			if !singletonHex(slot, 32) || seen[slot] {
				return result, errors.New("TRIDENT_REPLAY_STORAGE_KEY")
			}
			seen[slot] = true
		}
	}
	proofAnchor, err := a.observedTridentStateAnchor(ctx, block, "")
	if err != nil {
		return result, err
	}
	proofRead := a.newTridentProofRead(len(requests))
	anchor := map[string]any{"blockHash": block.Hash, "requireCanonical": true}
	result.StateRoot = proofAnchor.StateRoot
	for _, request := range requests {
		slots := append([]string{}, request.Slots...)
		proof, err := a.readTridentProof(ctx, proofAnchor, request.Address, slots, &proofRead)
		if err != nil {
			return TridentReplayAccounts{}, err
		}
		row := TridentReplayAccount{
			Address: request.Address, Exists: proof.Exists, Nonce: proof.Nonce, Code: "0x",
			Storage: []TridentReplayStorage{},
		}
		balance, ok := new(big.Int).SetString(strings.TrimPrefix(proof.Balance, "0x"), 16)
		if !ok || (!row.Exists && len(slots) != 0) {
			return TridentReplayAccounts{}, errors.New("TRIDENT_REPLAY_ACCOUNT_STATE")
		}
		row.Balance = domain.Amount(balance.String())
		if row.Exists {
			_, err := rpc.CallValidated(ctx, a.Client, "eth_getCode", []any{request.Address, anchor}, &row.Code, func(candidate *string) error {
				code := common.FromHex(*candidate)
				if !singletonHex(*candidate, len(code)) || len(code) > 24_576 || crypto.Keccak256Hash(code).Hex() != proof.CodeHash {
					return errors.New("TRIDENT_REPLAY_CODE_MISMATCH")
				}
				return nil
			})
			if err != nil {
				return TridentReplayAccounts{}, err
			}
		}
		for _, slot := range slots {
			quantity, found := proof.StorageValues[slot]
			value, ok := new(big.Int).SetString(strings.TrimPrefix(quantity, "0x"), 16)
			if !found || !ok {
				return TridentReplayAccounts{}, errors.New("TRIDENT_REPLAY_STORAGE_VALUE")
			}
			row.Storage = append(row.Storage, TridentReplayStorage{Slot: slot, Value: fmt.Sprintf("0x%064x", value)})
		}
		result.Accounts = append(result.Accounts, row)
	}
	if err := a.ConfirmBlock(ctx, block); err != nil {
		return TridentReplayAccounts{}, err
	}
	return result, nil
}
