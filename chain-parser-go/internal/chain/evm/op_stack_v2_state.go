package evm

import (
	"context"
	"encoding/binary"
	"errors"
	"strings"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func (a *Adapter) readOPStackV2State(ctx context.Context, block RawBlock, p config.PoolConfig, profile domain.ProtocolProfile) (_ domain.Pool, err error) {
	d, ok := a.Chain.OPStackV2ProofDeployment()
	height, heightErr := canonicalIndex(block.Number)
	s := block.nativeSession
	if !ok || heightErr != nil || height < d.DeploymentHeight || s == nil || s.ctx != ctx || !d.MatchesPool(p) {
		return domain.Pool{}, errors.New("OP_STACK_V2_STATE_PROOF_CONTEXT")
	}
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.rejectOnError(&err)
	}()
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	stable := p.Protocol == d.Version+"-stable"
	fee, err := batch.readOPStackV2Factory(d, p, stable)
	if err != nil {
		return domain.Pool{}, err
	}
	if _, err = batch.readOPStackV2Proof(d.Implementation, d.ImplementationCodeHash); err != nil {
		return domain.Pool{}, err
	}

	// EIP-1167 code delegates to the proven implementation, with layout
	// applied to the clone account where swaps read and write its state.
	clone := common.FromHex("0x363d3d373d3d3d363d73" + d.Implementation[2:] + "5af43d82803e903d91602b57fd5bf3")
	cloneHash := crypto.Keccak256Hash(clone).Hex()
	const (
		statusSlot   = 9
		stableSlot   = 12 // _voter at offset 0, stable at byte offset 20
		token0Slot   = 13
		token1Slot   = 14
		factorySlot  = 16
		rate0Slot    = 18
		rate1Slot    = 19
		reserve0Slot = 20
		reserve1Slot = 21
	)
	proof, err := batch.readOPStackV2Proof(p.ID, cloneHash,
		evmSlotWord(statusSlot), evmSlotWord(stableSlot), evmSlotWord(token0Slot), evmSlotWord(token1Slot),
		evmSlotWord(factorySlot), evmSlotWord(rate0Slot), evmSlotWord(rate1Slot), evmSlotWord(reserve0Slot), evmSlotWord(reserve1Slot))
	if err != nil {
		return domain.Pool{}, err
	}
	// Clone storage starts with a zero guard word. A completed guarded call
	// leaves it at one. The entered sentinel is two.
	if status := proof[evmSlotWord(statusSlot)]; status != (common.Hash{}) && status != evmSlotWord(1) {
		return domain.Pool{}, errors.New("OP_STACK_V2_STATE_PROOF_LOCKED")
	}
	stableWord := proof[evmSlotWord(stableSlot)]
	if stableWord[11] != evmBoolByte(stable) ||
		proof[evmSlotWord(token0Slot)] != common.HexToHash(p.Token0) ||
		proof[evmSlotWord(token1Slot)] != common.HexToHash(p.Token1) ||
		proof[evmSlotWord(factorySlot)] != common.HexToHash(d.Factory) {
		return domain.Pool{}, errors.New("OP_STACK_V2_STATE_PROOF_POOL_IDENTITY")
	}
	state := &domain.StableState{
		CodeSHA256: d.CloneSHA256, Factory: d.Factory, FactoryCodeSHA256: d.FactorySHA256,
		Implementation: d.Implementation, ImplementationCodeSHA256: d.ImplementationSHA256,
		Rate0:         domain.Amount(proof[evmSlotWord(rate0Slot)].Big().String()),
		Rate1:         domain.Amount(proof[evmSlotWord(rate1Slot)].Big().String()),
		Amplification: "0", MaxIterations: 255,
	}
	pool := domain.Pool{
		ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1,
		Reserve0:     domain.Amount(proof[evmSlotWord(reserve0Slot)].Big().String()),
		Reserve1:     domain.Amount(proof[evmSlotWord(reserve1Slot)].Big().String()),
		FeeNumerator: fee, FeeDenominator: profile.FeeDenominator,
		AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard", Stable: state,
	}
	return pool, pool.Validate()
}

// The Pair reads token balances as the caller of balanceOf. Pin the two RPC
// observations to the same block as the Pair's reserves and fee settings.
func (a *Adapter) readOPStackV2RawBalances(ctx context.Context, anchor map[string]any, pool *domain.Pool) error {
	if pool.Stable == nil || domain.ValidateEVMAddress(pool.PoolID) != nil {
		return errors.New("OP_STACK_V2_RAW_BALANCE_POOL")
	}
	data := "0x70a08231" + strings.Repeat("0", 24) + pool.PoolID[2:]
	var balances [2]domain.Amount
	for i, token := range [...]string{pool.Token0, pool.Token1} {
		var result string
		_, err := rpc.CallValidated(ctx, a.Client, "eth_call", []any{
			map[string]string{"from": pool.PoolID, "to": token, "data": data}, anchor,
		}, &result, func(response *string) error {
			raw, err := v2CompleteDecode(*response, 32)
			if err != nil {
				return errors.New("OP_STACK_V2_RAW_BALANCE_ABI")
			}
			balances[i], err = domain.AmountFromBytes(raw)
			return err
		})
		if err != nil {
			return err
		}
	}
	pool.Stable.RawBalance0, pool.Stable.RawBalance1 = balances[0], balances[1]
	return pool.Validate()
}

func evmSlotWord(i uint64) (key common.Hash) {
	binary.BigEndian.PutUint64(key[24:], i)
	return key
}

func evmBoolByte(value bool) byte {
	if value {
		return 1
	}
	return 0
}

func (batch *accountProofBatch) readOPStackV2Factory(d config.OPStackV2Deployment, p config.PoolConfig, stable bool) (uint64, error) {
	address := common.HexToHash(p.ID)
	member := opStackV2MappingSlot(address, evmSlotWord(d.IsPoolSlot))
	custom := opStackV2MappingSlot(address, evmSlotWord(d.CustomFeeSlot))
	forward := opStackV2RegistryKey(d.RegistrySlot, p.Token0, p.Token1, stable)
	reverse := opStackV2RegistryKey(d.RegistrySlot, p.Token1, p.Token0, stable)
	defaultFee := evmSlotWord(2)
	if stable {
		defaultFee = evmSlotWord(1)
	}
	paused := evmSlotWord(0)
	proof, err := batch.readOPStackV2Proof(d.Factory, d.FactoryCodeHash, paused, defaultFee, member, custom, forward, reverse)
	if err != nil {
		return 0, err
	}
	if proof[paused][31] != 0 {
		return 0, errors.New("AERO_FACTORY_PAUSED")
	}
	if proof[member] != evmSlotWord(1) || proof[forward] != address || proof[reverse] != address {
		return 0, errors.New("OP_STACK_V2_STATE_PROOF_FACTORY_REGISTRY")
	}
	return opStackV2EffectiveFee(proof[defaultFee], proof[custom])
}

func opStackV2MappingSlot(key, base common.Hash) common.Hash {
	return crypto.Keccak256Hash(key[:], base[:])
}

func opStackV2RegistryKey(slot uint64, first, second string, stable bool) common.Hash {
	pair := opStackV2MappingSlot(common.HexToHash(first), evmSlotWord(slot))
	pair = opStackV2MappingSlot(common.HexToHash(second), pair)
	return opStackV2MappingSlot(common.Hash{31: evmBoolByte(stable)}, pair)
}

func opStackV2EffectiveFee(defaultFee, customFee common.Hash) (uint64, error) {
	switch customFee {
	case evmSlotWord(420):
		return 0, nil // ZERO_FEE_INDICATOR in both original factories
	case common.Hash{}:
		customFee = defaultFee
	}
	value := customFee.Big()
	if !value.IsUint64() || value.Uint64() > 300 {
		return 0, errors.New("OP_STACK_V2_STATE_PROOF_FEE")
	}
	return value.Uint64(), nil
}

func (batch *accountProofBatch) readOPStackV2Proof(address, codeHash string, keys ...common.Hash) (map[common.Hash]common.Hash, error) {
	logical := make([]string, 0, len(keys))
	for _, key := range keys {
		logical = append(logical, key.Hex())
	}
	proof, err := batch.read(address, logical)
	if err != nil {
		return nil, err
	}
	if !proof.Account.Exists || proof.Account.Address != address || proof.Account.CodeHash != codeHash {
		return nil, errors.New("OP_STACK_V2_STATE_PROOF_CODE")
	}
	storage := make(map[common.Hash]common.Hash, len(keys))
	for i, key := range keys {
		value, err := proof.StorageValue(logical[i])
		if err != nil {
			return nil, err
		}
		storage[key] = common.HexToHash(value)
	}
	return storage, nil
}
