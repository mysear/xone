package evm

import (
	"context"
	"encoding/binary"
	"errors"
	"math/big"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// Keccak of the original runtime bytes pinned by V2CompletePairCodeSHA256
// and V2CompleteFactoryCodeSHA256. The state trie commits these hashes directly.
const uniswapV2PairCodeHash = "0x5b83bdbcc56b2e630f2807bbadd2b0c21619108066b92a58de081261089e9ce5"
const uniswapV2FactoryCodeHash = "0xbab145d02e7005f0d84c6c1639d39b799b0ea16df99ebbdaf5a14d9da820b4e0"
const pancakeV2PairCodeHash = "0x60e4bcb14447615ab7c14fda2c2d70ca4191570e8841c75618e627c8f72662f8"
const pancakeV2FactoryCodeHash = "0x9e8d17faaee69b053be6ac65b2b2c317741d770cb5fbdd9512536d17e9e076ca"
const sushiV2FactoryCodeHash = "0xeba2e349904f5b2c1f6086ffb00d5c7efb4a2c8ea8af2efccfd1c812c7869b6c"
const sushiV2PairCodeHash = "0xcd82e2d9daddbf51cbce8d5429a0996e16fc670c4056566f19cf8864ad45a746"

type nativeV2Deployment struct {
	factory, factoryCodeHash, pairCodeHash, errorPrefix string
	registrySlot                                        uint64
}

func nativeV2ProofDeployment(chain config.Chain, pool config.PoolConfig) (nativeV2Deployment, error) {
	switch pool.Protocol {
	case "uniswap-v2":
		if chain.Key == "evm:1" && pool.IsEthereumUniswapV2Pool() {
			return nativeV2Deployment{factory: config.EthereumUniswapV2Factory, factoryCodeHash: uniswapV2FactoryCodeHash,
				pairCodeHash: uniswapV2PairCodeHash, errorPrefix: "UNISWAP_V2_STATE_PROOF", registrySlot: 2}, nil
		}
		return nativeV2Deployment{}, errors.New("UNISWAP_V2_STATE_PROOF_CONTEXT")
	case "pancake-v2":
		if chain.Key == "evm:56" && pool.IsBNBSmartChainPancakeV2Pool() {
			return nativeV2Deployment{factory: config.BNBSmartChainPancakeV2Factory, factoryCodeHash: pancakeV2FactoryCodeHash,
				pairCodeHash: pancakeV2PairCodeHash, errorPrefix: "PANCAKE_V2_STATE_PROOF", registrySlot: 2}, nil
		}
		return nativeV2Deployment{}, errors.New("PANCAKE_V2_STATE_PROOF_CONTEXT")
	case "sushiswap-v2":
		if chain.HasArbitrumSushiV2ProofDeployment() && pool.IsArbitrumSushiV2Pool() {
			// Sushi's migrator occupies slot 2, before the token-pair registry.
			return nativeV2Deployment{factory: domain.ArbitrumSushiV2Factory, factoryCodeHash: sushiV2FactoryCodeHash,
				pairCodeHash: sushiV2PairCodeHash, errorPrefix: "SUSHISWAP_V2_STATE_PROOF", registrySlot: 3}, nil
		}
		return nativeV2Deployment{}, errors.New("SUSHISWAP_V2_STATE_PROOF_CONTEXT")
	default:
		return nativeV2Deployment{}, errors.New("V2_STATE_PROOF_PROTOCOL")
	}
}

func (a *Adapter) readNativeV2State(ctx context.Context, reader *Adapter, block RawBlock, p config.PoolConfig, profile domain.ProtocolProfile) (_ domain.Pool, err error) {
	deployment, err := nativeV2ProofDeployment(a.Chain, p)
	if err != nil {
		return domain.Pool{}, err
	}
	s := block.nativeSession
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || s == nil || s.ctx != ctx {
		return domain.Pool{}, errors.New(deployment.errorPrefix + "_CONTEXT")
	}
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.rejectOnError(&err)
	}()
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	forward := v2PairMapping(p.Token0, p.Token1, deployment.registrySlot)
	reverse := v2PairMapping(p.Token1, p.Token0, deployment.registrySlot)
	factory, err := batch.read(deployment.factory, []string{forward, reverse})
	if err != nil {
		return domain.Pool{}, err
	}
	if !factory.Account.Exists || factory.Account.CodeHash != deployment.factoryCodeHash {
		return domain.Pool{}, errors.New(deployment.errorPrefix + "_FACTORY_CODE")
	}
	for _, key := range []string{forward, reverse} {
		registered, err := factory.StorageValue(key)
		if err != nil {
			return domain.Pool{}, err
		}
		if common.HexToHash(registered) != common.HexToHash(p.ID) {
			return domain.Pool{}, errors.New(deployment.errorPrefix + "_FACTORY_PAIR")
		}
	}
	// The pinned Pair runtimes store factory, token0, token1, packed reserves and
	// blockTimestampLast, and the reentrancy lock in slots 5, 6, 7, 8 and 12.
	keys := []string{"0x5", "0x6", "0x7", "0x8", "0xc"}
	swap := p.Protocol == "pancake-v2" && a.Chain.PancakeV2SwapState
	if swap {
		keys = append(keys, "0x9", "0xa")
	}
	pair, err := batch.read(p.ID, keys)
	if err != nil {
		return domain.Pool{}, err
	}
	if !pair.Account.Exists || pair.Account.CodeHash != deployment.pairCodeHash {
		return domain.Pool{}, errors.New(deployment.errorPrefix + "_PAIR_CODE")
	}
	for _, check := range []struct{ key, expected string }{
		{"0x5", deployment.factory}, {"0x6", p.Token0}, {"0x7", p.Token1}, {"0xc", "0x1"},
	} {
		value, err := pair.StorageValue(common.HexToHash(check.key).Hex())
		if err != nil {
			return domain.Pool{}, err
		}
		if common.HexToHash(value) != common.HexToHash(check.expected) {
			return domain.Pool{}, errors.New(deployment.errorPrefix + "_PAIR_IDENTITY")
		}
	}
	value, err := pair.StorageValue(common.HexToHash("0x8").Hex())
	if err != nil {
		return domain.Pool{}, err
	}
	packed := common.HexToHash(value)
	pool := domain.Pool{ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1,
		Reserve0:     domain.Amount(new(big.Int).SetBytes(packed[18:]).String()),
		Reserve1:     domain.Amount(new(big.Int).SetBytes(packed[4:18]).String()),
		FeeNumerator: p.FeeNumerator, FeeDenominator: p.FeeDenominator,
		AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard",
		V2: &domain.V2State{Factory: deployment.factory, CodeSHA256: p.V2.ExpectedCodeSHA256}}
	if swap {
		pool.V2.Swap, err = batch.readNativePairSwap(reader, pair, pool, packed)
		if err != nil {
			return domain.Pool{}, err
		}
		pool.V2.Swap.FactoryCodeSHA256 = config.PancakeV2FactoryCodeSHA256
	}
	return pool, pool.Validate()
}

// Pair identity, both factory mappings and the lock were authenticated by
// readNativeV2State. Read both token ledgers at that same block. Unsolicited
// transfers can change either balance without changing the stored reserves.
func (batch *accountProofBatch) readNativePairSwap(reader *Adapter, pair VerifiedContractAccountCommitment, pool domain.Pool, packed common.Hash) (*domain.V2SwapState, error) {
	ref, err := blockReference(pool.ChainKey, batch.block)
	if err != nil {
		return nil, err
	}
	if reader == nil || reader.Client == nil || batch.anchor == nil || batch.anchor.Height != ref.Number || batch.anchor.BlockHash != ref.Hash {
		return nil, errors.New("PANCAKE_V2_SWAP_STATE_ANCHOR")
	}
	state := &domain.V2SwapState{
		BlockTimestampLast: binary.BigEndian.Uint32(packed[:4]), Unlocked: true,
		BankBlockNumber: ref.Number,
		BankBlockHash:   ref.Hash, BankUnixTimestamp: ref.TimestampMS / 1000,
	}
	for i, price := range []*domain.Amount{&state.Price0CumulativeLast, &state.Price1CumulativeLast} {
		raw, err := pair.StorageValue(evmSlotWord(uint64(9 + i)).Hex())
		if err != nil {
			return nil, err
		}
		*price = domain.Amount(common.HexToHash(raw).Big().String())
	}
	state.RawBalance0, err = batch.readProvenTokenBalanceFrom(reader, pool.Token0, pool.PoolID, "", pool.PoolID, false)
	if err != nil {
		return nil, err
	}
	state.RawBalance1, err = batch.readProvenTokenBalanceFrom(reader, pool.Token1, pool.PoolID, "", pool.PoolID, false)
	if err != nil {
		return nil, err
	}
	return state, nil
}
