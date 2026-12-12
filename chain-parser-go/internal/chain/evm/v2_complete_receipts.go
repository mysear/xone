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

// VerifyNativeV2QuietTransition preserves the complete Pair check for repair
// records predating the complete native fact projection.
func VerifyNativeV2QuietTransition(chain config.Chain, parent, child []domain.Pool, facts domain.FactBlock) error {
	if chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return nil
	}
	return verifyV2QuietTransitions(parent, child, []domain.FactBlock{facts}, func(pool *domain.Pool) bool {
		// Repair records without complete native receipts predate the
		// Pancake projection, so the absence of a Sync there proves nothing.
		return pool.Protocol == domain.V2CompleteProtocol && completeV2Pool(pool)
	})
}

func completeV2Pool(pool *domain.Pool) bool {
	return pool.HasPancakeV2Swap() || pool.Protocol == domain.V2CompleteProtocol && pool.V2 != nil && pool.V2.Swap != nil
}

func verifyNativeV2Window(chain config.Chain, parent, child []domain.Pool, blocks []domain.FactBlock) error {
	decoder := baseSwapDecoderVersion(chain)
	opDeployment, opPinned := chain.OPStackV2ProofDeployment()
	pinned := make(map[string]config.PoolConfig)
	for _, pool := range chain.Pools {
		if pool.Protocol == domain.V2CompleteProtocol || !pairLiquidityPool(chain.Key, pool, decoder) {
			continue
		}
		if opPinned && opDeployment.MatchesPool(pool) {
			pinned[strings.ToLower(pool.ID)] = pool
		} else if _, err := nativeV2ProofDeployment(chain, pool); err == nil {
			pinned[strings.ToLower(pool.ID)] = pool
		}
	}
	return verifyV2QuietTransitions(parent, child, blocks, func(pool *domain.Pool) bool {
		if completeV2Pool(pool) {
			return true
		}
		configured, ok := pinned[pool.PoolID]
		if !ok || pool.ChainKey != chain.Key || pool.Protocol != configured.Protocol ||
			pool.Token0 != configured.Token0 || pool.Token1 != configured.Token1 {
			return false
		}
		if v := configured.Stable; v != nil && opPinned && opDeployment.MatchesPool(configured) {
			state := pool.Stable
			return state != nil && state.Factory == v.ExpectedFactory && state.FactoryCodeSHA256 == v.ExpectedFactoryCodeSHA256 &&
				state.Implementation == v.ExpectedImplementation && state.ImplementationCodeSHA256 == v.ExpectedImplementationCodeSHA256 &&
				state.CodeSHA256 == v.ExpectedCodeSHA256
		}
		return configured.V2 != nil && pool.V2 != nil && pool.V2.Factory == configured.V2.ExpectedFactory &&
			pool.V2.CodeSHA256 == configured.V2.ExpectedCodeSHA256
	})
}

// The native reader already reconciles the last Sync with the child. A Pair
// whose entire window has no Sync retains its parent's stored reserves.
func verifyV2QuietTransitions(parent, child []domain.Pool, blocks []domain.FactBlock, inScope func(*domain.Pool) bool) error {
	previous := make(map[string]*domain.Pool)
	for i := range parent {
		pool := &parent[i]
		if inScope(pool) {
			previous[pool.PoolID] = pool
		}
	}
	if len(previous) == 0 {
		return nil
	}
	for _, block := range blocks {
		for _, event := range block.Liquidity {
			if event.Kind == "SYNC" {
				delete(previous, event.PoolID)
			}
		}
	}
	for i := range child {
		pool := &child[i]
		prior := previous[pool.PoolID]
		if prior == nil || prior.Protocol != pool.Protocol || !inScope(pool) {
			continue
		}
		if prior.Reserve0 != pool.Reserve0 || prior.Reserve1 != pool.Reserve1 {
			if completeV2Pool(pool) {
				return errors.New("V2_COMPLETE_RESERVES_CHANGED_WITHOUT_SYNC")
			}
			return errors.New("V2_NATIVE_RESERVES_CHANGED_WITHOUT_SYNC")
		}
		if !completeV2Pool(pool) || !completeV2Pool(prior) {
			continue
		}
		// Raw ERC-20 balances and the bank reference can advance independently.
		before, after := prior.V2.Swap, pool.V2.Swap
		if before.BlockTimestampLast != after.BlockTimestampLast || before.Price0CumulativeLast != after.Price0CumulativeLast ||
			before.Price1CumulativeLast != after.Price1CumulativeLast {
			return errors.New("V2_COMPLETE_CLOCK_CHANGED_WITHOUT_SYNC")
		}
	}
	return nil
}

const (
	pairLPTransferTopic = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
	pairZeroTopic       = "0x0000000000000000000000000000000000000000000000000000000000000000"
)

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
func verifyCompleteV2ReceiptTransitions(ctx context.Context, chain config.Chain, groups ...[]Receipt) error {
	type transition struct {
		protocol string
		before   pairReserves
		after    pairReserves
		burned   *big.Int
	}
	pairs := make(map[string]transition)
	for _, pool := range chain.Pools {
		if pool.Protocol == domain.V2CompleteProtocol && pool.V2 != nil && pool.V2.ExpectedCodeSHA256 == domain.V2CompletePairCodeSHA256 ||
			nativeBNBSwapScope(chain) && chain.PancakeV2StateProof && chain.PancakeV2SwapState && pool.IsBNBSmartChainPancakeV2Pool() {
			pairs[strings.ToLower(pool.ID)] = transition{protocol: pool.Protocol}
		}
	}
	if len(pairs) == 0 {
		return nil
	}
	for _, receipts := range groups {
		for _, receipt := range receipts {
			var lpBurns map[string]*big.Int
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
				case pairLPTransferTopic:
					if !completeV2PairEventABI(log, 3, 32) || log.Topics[2] != pairZeroTopic ||
						log.Topics[1][26:] != strings.TrimPrefix(id, "0x") || log.Data == pairZeroTopic {
						continue
					}
					liquidity, _ := new(big.Int).SetString(log.Data[2:], 16)
					if lpBurns == nil {
						lpBurns = make(map[string]*big.Int)
					}
					lpBurns[id] = liquidity
				case v2SyncTopic:
					reserves, err := decodePairSync(log, 112)
					if err != nil {
						return err
					}
					pairs[id] = transition{protocol: state.protocol, before: state.after, after: reserves, burned: lpBurns[id]}
					delete(lpBurns, id)
				case V2SwapTopic, pairMintTopic, pairBurnTopic:
					// Pair._update emits Sync immediately before Swap, Mint or Burn.
					if i == 0 || !precedingPairSync(receipt.Logs[i-1], id) {
						return errors.New("V2_COMPLETE_EVENT_SYNC_REQUIRED")
					}
					var err error
					switch topic {
					case V2SwapTopic:
						err = verifyCompleteV2Swap(state.protocol, log, state.before, state.after)
					case pairMintTopic:
						if i < 2 || !completeV2LPMint(receipt.Logs[i-2], id) {
							return errors.New("V2_COMPLETE_LP_MINT_REQUIRED")
						}
						err = verifyCompleteV2Liquidity(log, state.before, state.after, nil)
					case pairBurnTopic:
						if state.burned == nil {
							return errors.New("V2_COMPLETE_LP_BURN_REQUIRED")
						}
						err = verifyCompleteV2Liquidity(log, state.before, state.after, state.burned)
					}
					if err != nil {
						return err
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

func completeV2LPMint(log Log, pair string) bool {
	return strings.EqualFold(log.Address, pair) && completeV2PairEventABI(log, 3, 32) &&
		strings.EqualFold(log.Topics[0], pairLPTransferTopic) && log.Topics[1] == pairZeroTopic && log.Data != pairZeroTopic
}

func verifyCompleteV2Liquidity(log Log, before, after pairReserves, burned *big.Int) error {
	topics, width := 2, 112
	if burned != nil {
		topics, width = 3, 256
	}
	if !completeV2PairEventABI(log, topics, 64) {
		return errors.New("V2_COMPLETE_LIQUIDITY_ABI")
	}
	data, err := hex.DecodeString(log.Data[2:])
	if err != nil {
		return err
	}
	var amounts pairReserves
	for i := range amounts {
		amounts[i], err = wordUint(data[32*i:32*(i+1)], width)
		if err != nil {
			return err
		}
	}
	if burned == nil {
		return domain.ValidateV2CompleteMintReserves(before, after, amounts)
	}
	for _, amount := range amounts {
		if amount.Sign() == 0 {
			return errors.New("V2_COMPLETE_LIQUIDITY_AMOUNTS")
		}
		// Burn uses live balances before transfer. Those can differ from
		// the last Sync. Each balance is at least the withdrawn amount,
		// and the original Pair multiplies it by burned LP with SafeMath.
		if new(big.Int).Mul(amount, burned).BitLen() > 256 {
			return errors.New("V2_COMPLETE_BURN_AMOUNT_OVERFLOW")
		}
	}
	return nil
}

func verifyCompleteV2Swap(protocol string, log Log, before, after pairReserves) error {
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
	return domain.ValidateV2CompleteSwapReserves(protocol, before, after, amounts)
}
