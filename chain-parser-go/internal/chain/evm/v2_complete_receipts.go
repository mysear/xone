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

type pairReserves [2]*big.Int

func decodePairSync(log Log, width int) (pairReserves, error) {
	var reserves pairReserves
	if len(log.Topics) != 1 || !singletonHex(log.Data, 64) {
		return reserves, errors.New("V2_SYNC_ABI")
	}
	data, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return reserves, err
	}
	for i := range reserves {
		reserves[i], err = wordUint(data[32*i:32*(i+1)], width)
		if err != nil {
			return reserves, err
		}
	}
	return reserves, nil
}

// Qualify original Pair transitions before either online or historical
// projection. Reserves before the first Sync may require an earlier state;
// every later Sync supplies a committed boundary for the next swap.
func verifyCompleteV2ReceiptTransitions(ctx context.Context, pools []config.PoolConfig, groups ...[]Receipt) error {
	type transition struct {
		before pairReserves
		after  pairReserves
	}
	pairs := make(map[string]transition)
	for _, pool := range pools {
		if pool.Protocol == domain.V2CompleteProtocol && pool.V2 != nil && pool.V2.ExpectedCodeSHA256 == domain.V2CompletePairCodeSHA256 {
			pairs[strings.ToLower(pool.ID)] = transition{}
		}
	}
	if len(pairs) == 0 {
		return nil
	}
	for _, receipts := range groups {
		for _, receipt := range receipts {
			for i, log := range receipt.Logs {
				if err := ctx.Err(); err != nil {
					return err
				}
				id := strings.ToLower(log.Address)
				state, tracked := pairs[id]
				if !tracked || len(log.Topics) == 0 {
					continue
				}
				switch topic := strings.ToLower(log.Topics[0]); topic {
				case v2SyncTopic:
					reserves, err := decodePairSync(log, 112)
					if err != nil {
						return err
					}
					pairs[id] = transition{before: state.after, after: reserves}
				case V2SwapTopic, pairMintTopic, pairBurnTopic:
					// Pair._update emits Sync immediately before Swap, Mint or Burn.
					if i == 0 || !precedingPairSync(receipt.Logs[i-1], id) {
						return errors.New("V2_COMPLETE_EVENT_SYNC_REQUIRED")
					}
					if topic == V2SwapTopic {
						if err := verifyCompleteV2Swap(log, state.before, state.after); err != nil {
							return err
						}
					} else {
						topics := 3
						if topic == pairMintTopic {
							topics = 2
						}
						if !completeV2PairEventABI(log, topics, 64) {
							return errors.New("V2_COMPLETE_LIQUIDITY_ABI")
						}
					}
				}
			}
		}
	}
	return ctx.Err()
}

func precedingPairSync(log Log, pair string) bool {
	return strings.EqualFold(log.Address, pair) && len(log.Topics) == 1 && strings.EqualFold(log.Topics[0], v2SyncTopic)
}

func completeV2PairEventABI(log Log, topics, dataBytes int) bool {
	if len(log.Topics) != topics || !singletonHex(log.Data, dataBytes) {
		return false
	}
	for _, address := range log.Topics[1:] {
		if !singletonHex(address, 32) || address[2:26] != strings.Repeat("0", 24) {
			return false
		}
	}
	return true
}

func verifyCompleteV2Swap(log Log, before, after pairReserves) error {
	if !completeV2PairEventABI(log, 3, 128) {
		return errors.New("V2_COMPLETE_SWAP_ABI")
	}
	data, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return err
	}
	var amounts [4]*big.Int
	for i := range amounts {
		// Both inputs and both outputs are bounded by the original Pair's
		// previous or updated uint112 reserves.
		amounts[i], err = wordUint(data[32*i:32*(i+1)], 112)
		if err != nil {
			return err
		}
	}
	if (amounts[0].Sign() == 0 && amounts[1].Sign() == 0) || (amounts[2].Sign() == 0 && amounts[3].Sign() == 0) {
		return errors.New("V2_COMPLETE_SWAP_AMOUNTS")
	}
	if before[0] == nil {
		return nil
	}
	var adjusted pairReserves
	for i := range adjusted {
		left := new(big.Int).Sub(before[i], amounts[i+2])
		if left.Sign() <= 0 {
			return errors.New("V2_COMPLETE_SWAP_RESERVE_LIMIT")
		}
		in := new(big.Int).Sub(after[i], left)
		if in.Sign() < 0 {
			in.SetInt64(0)
		}
		if in.Cmp(amounts[i]) != 0 {
			return errors.New("V2_COMPLETE_SWAP_RESERVE_DELTA")
		}
		adjusted[i] = new(big.Int).Mul(after[i], big.NewInt(1000))
		adjusted[i].Sub(adjusted[i], new(big.Int).Mul(in, big.NewInt(3)))
	}
	invariant := new(big.Int).Mul(before[0], before[1])
	invariant.Mul(invariant, big.NewInt(1_000_000))
	if new(big.Int).Mul(adjusted[0], adjusted[1]).Cmp(invariant) < 0 {
		return errors.New("V2_COMPLETE_SWAP_INVARIANT")
	}
	return nil
}
