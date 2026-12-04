package evm

import (
	"context"
	"errors"
	"math/big"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

const pancakeLmProofPrefix = "PANCAKE_BSC_LM_STATE_PROOF"

func (a *Adapter) verifyNativePancakeLmChange(ctx context.Context, reader *Adapter, block RawBlock, id, digest string, cause error) error {
	var changed *PancakeLmPointerError
	if !errors.As(cause, &changed) {
		return cause
	}
	if changed.PoolID != id || domain.ValidateEVMAddress(changed.observed) != nil {
		return errors.New(pancakeLmProofPrefix + "_POINTER")
	}
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	// A getter mismatch starts catalog recovery only after the new pointer is
	// committed at this block. Never forward an unverified migration error.
	if err := batch.verifyV3Slots(reader, id, digest, pancakeLmProofPrefix, []v3ProofSlot{pancakeLmPointerSlot(changed.observed)}, nil); err != nil {
		return err
	}
	return cause
}

func (a *Adapter) verifyNativePancakeBscLm(ctx context.Context, reader *Adapter, block RawBlock, pool domain.Pool) (err error) {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || block.nativeSession == nil || block.nativeSession.ctx != ctx ||
		pool.ChainKey != a.Chain.Key || pool.PancakeBscLm == nil {
		return errors.New(pancakeLmProofPrefix + "_CONTEXT")
	}
	defer func() {
		s := block.nativeSession
		s.mu.Lock()
		defer s.mu.Unlock()
		s.rejectOnError(&err)
	}()
	if err = pool.Validate(); err != nil {
		return err
	}
	state := pool.PancakeBscLm
	ledger, core := &state.Ledger, state.Ledger.Core
	profile := config.V3PoolTemplateConfig{Profile: config.OfficialPancakeV3BSCPool076}
	deployment, err := profile.Deployment(a.Chain.Key, a.Chain.Genesis, core.Factory, core.FactoryCodeSHA256)
	if err != nil || core.Implementation != "" || core.ImplementationCodeSHA256 != "" || pool.Token0 >= pool.Token1 {
		return errors.New(pancakeLmProofPrefix + "_DEPLOYMENT")
	}
	ref, err := blockReference(a.Chain.Key, block)
	if err != nil || ref.Number < deployment.DeploymentHeight ||
		ref.Number != ledger.BlockNumber || ref.Hash != ledger.BlockHash ||
		ref.TimestampMS/1000 != ledger.Timestamp || ledger.Derived {
		return errors.New(pancakeLmProofPrefix + "_CONTEXT")
	}
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	// The reader matched the exact code digests to their templates and bound
	// immutable addresses and values. Tie those same bytes to each MPT proof.
	pool.V3 = core
	if err = batch.verifyV3Slots(reader, core.Factory, core.FactoryCodeSHA256, pancakeLmProofPrefix, pancakeV3StateLayout.factorySlots(pool), nil); err != nil {
		return err
	}
	if err = batch.verifyV3Slots(reader, pool.PoolID, core.CodeSHA256, pancakeLmProofPrefix, pancakeLmPoolSlots(ledger), nil); err != nil {
		return err
	}
	chef := &ledger.MasterChef
	if err = batch.verifyV3Slots(reader, chef.Address, chef.CodeSHA256, pancakeLmProofPrefix, pancakeChefSlots(pool.PoolID, chef), nil); err != nil {
		return err
	}
	lm := &ledger.Lm
	var packed common.Hash
	putPackedProofField(&packed, 0, 16, lm.Liquidity.Big())
	putPackedProofField(&packed, 16, 4, new(big.Int).SetUint64(uint64(lm.LastRewardTimestamp)))
	packed[11] = proofBoolWord(state.Initialization)[31]
	current := []v3ProofSlot{
		{key: evmSlotWord(1), value: common.BigToHash(lm.RewardGrowthGlobal.Big())},
		{key: evmSlotWord(3), value: packed},
	}
	current = append(current, pancakeLmTickSlots(lm.Ticks, state.Flags, 2)...)
	if err = batch.verifyV3Slots(reader, lm.Address, lm.CodeSHA256, pancakeLmProofPrefix, current, nil); err != nil {
		return err
	}
	for i, prev := range state.Predecessors {
		base := uint64(2)
		if i == 0 {
			base = 1
		}
		if err = batch.verifyV3Slots(reader, prev.Address, prev.CodeSHA256, pancakeLmProofPrefix, pancakeLmTickSlots(prev.Ticks, prev.Flags, base), nil); err != nil {
			return err
		}
	}
	if err = batch.verifyProvenTokenBalance(reader, pool.Token0, pool.PoolID, ledger.RawBalance0, ledger.Token0CodeSHA256); err != nil {
		return err
	}
	return batch.verifyProvenTokenBalance(reader, pool.Token1, pool.PoolID, ledger.RawBalance1, ledger.Token1CodeSHA256)
}

func pancakeLmPointerSlot(address string) v3ProofSlot {
	return v3ProofSlot{key: evmSlotWord(uint64(pancakeV3StateLayout.lmPool)), value: common.HexToHash(address)}
}

func pancakeLmPoolSlots(ledger *domain.PancakeLmState) []v3ProofSlot {
	core := ledger.Core
	var slot0, fees common.Hash
	putPackedProofField(&slot0, 0, 20, core.SqrtPriceX96.Big())
	putPackedProofField(&slot0, 20, 3, big.NewInt(int64(core.Tick)))
	putPackedProofField(&slot0, 23, 2, new(big.Int).SetUint64(uint64(ledger.ObservationIndex)))
	putPackedProofField(&slot0, 25, 2, new(big.Int).SetUint64(uint64(ledger.ObservationCardinality)))
	putPackedProofField(&slot0, 27, 2, new(big.Int).SetUint64(uint64(ledger.ObservationCardinalityNext)))
	putPackedProofField(&fees, 0, 16, ledger.ProtocolFees0.Big())
	putPackedProofField(&fees, 16, 16, ledger.ProtocolFees1.Big())
	feeAndLock := (uint64(1) << 32) | uint64(core.FeeProtocol)
	slots := []v3ProofSlot{
		{key: evmSlotWord(0), value: slot0},
		{key: evmSlotWord(1), value: evmSlotWord(feeAndLock)},
		{key: evmSlotWord(2), value: common.BigToHash(ledger.FeeGrowthGlobal0.Big())},
		{key: evmSlotWord(3), value: common.BigToHash(ledger.FeeGrowthGlobal1.Big())},
		{key: evmSlotWord(4), value: fees},
		{key: evmSlotWord(5), value: common.BigToHash(core.Liquidity.Big())},
		pancakeLmPointerSlot(ledger.Lm.Address),
	}
	for _, word := range core.TickWords {
		slots = append(slots, v3ProofSlot{key: proofSignedMappingKey(word.WordPos, 7), value: common.BigToHash(word.Bitmap.Big())})
	}
	for _, tick := range ledger.Ticks {
		key := proofSignedMappingKey(tick.Tick, 6)
		var growth common.Hash
		cumulative, _ := new(big.Int).SetString(tick.TickCumulativeOutside, 10)
		putPackedProofField(&growth, 0, 7, cumulative)
		putPackedProofField(&growth, 7, 20, tick.SecondsPerLiquidityOutsideX128.Big())
		putPackedProofField(&growth, 27, 4, new(big.Int).SetUint64(uint64(tick.SecondsOutside)))
		growth[0] = proofBoolWord(tick.Initialized)[31]
		slots = append(slots,
			v3ProofSlot{key: key, value: pancakeLiquidityWord(tick.LiquidityGross, tick.LiquidityNet)},
			v3ProofSlot{key: proofSlotOffset(key, 1), value: common.BigToHash(tick.FeeGrowthOutside0.Big())},
			v3ProofSlot{key: proofSlotOffset(key, 2), value: common.BigToHash(tick.FeeGrowthOutside1.Big())},
			v3ProofSlot{key: proofSlotOffset(key, 3), value: growth},
		)
	}
	for i, obs := range ledger.Observations {
		var value common.Hash
		cumulative, _ := new(big.Int).SetString(obs.TickCumulative, 10)
		putPackedProofField(&value, 0, 4, new(big.Int).SetUint64(uint64(obs.BlockTimestamp)))
		putPackedProofField(&value, 4, 7, cumulative)
		putPackedProofField(&value, 11, 20, obs.SecondsPerLiquidityCumulativeX128.Big())
		value[0] = proofBoolWord(obs.Initialized)[31]
		slots = append(slots, v3ProofSlot{key: evmSlotWord(9 + uint64(i)), value: value})
	}
	return slots
}

func pancakeChefSlots(poolID string, chef *domain.PancakeMasterChef) []v3ProofSlot {
	pid := common.BigToHash(chef.PoolPid.Big())
	info := proofMappingKey(pid, 6)
	feeAndToken := common.HexToHash(chef.PoolToken1)
	putPackedProofField(&feeAndToken, 20, 3, new(big.Int).SetUint64(uint64(chef.PoolFee)))
	return []v3ProofSlot{
		{key: proofMappingKey(common.HexToHash(poolID), 9), value: pid},
		{key: info, value: common.BigToHash(chef.PoolAllocPoint.Big())},
		{key: proofSlotOffset(info, 1), value: common.HexToHash(chef.PoolAddress)},
		{key: proofSlotOffset(info, 2), value: common.HexToHash(chef.PoolToken0)},
		{key: proofSlotOffset(info, 3), value: feeAndToken},
		{key: evmSlotWord(13), value: common.BigToHash(chef.TotalAllocPoint.Big())},
		{key: evmSlotWord(16), value: common.BigToHash(chef.LatestPeriodEndTime.Big())},
		{key: evmSlotWord(17), value: common.BigToHash(chef.LatestPeriodCakePerSecond.Big())},
	}
}

func pancakeLmTickSlots(ticks []domain.PancakeLmTick, flags []domain.PancakeBscLmFlag, base uint64) []v3ProofSlot {
	slots := make([]v3ProofSlot, 0, 2*len(ticks)+len(flags))
	for _, tick := range ticks {
		key := proofSignedMappingKey(tick.Tick, base)
		slots = append(slots,
			v3ProofSlot{key: key, value: pancakeLiquidityWord(tick.LiquidityGross, tick.LiquidityNet)},
			v3ProofSlot{key: proofSlotOffset(key, 1), value: common.BigToHash(tick.RewardGrowthOutside.Big())},
		)
	}
	for _, flag := range flags {
		slots = append(slots, v3ProofSlot{key: proofSignedMappingKey(flag.Tick, 0), value: proofBoolWord(flag.Migrated)})
	}
	return slots
}

func pancakeLiquidityWord(gross domain.Amount, net string) (word common.Hash) {
	signed, _ := domain.ParseLiquidityNet(net)
	putPackedProofField(&word, 0, 16, gross.Big())
	putPackedProofField(&word, 16, 16, signed)
	return word
}

func proofSlotOffset(key common.Hash, offset int64) common.Hash {
	return common.BigToHash(new(big.Int).Add(key.Big(), big.NewInt(offset)))
}
