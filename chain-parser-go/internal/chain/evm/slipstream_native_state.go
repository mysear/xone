package evm

import (
	"context"
	"errors"
	"math/big"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

const slipstreamProofPrefix = "SLIPSTREAM_STATE_PROOF"

func (a *Adapter) verifyNativeSlipstreamState(ctx context.Context, reader *Adapter, block RawBlock, pool domain.Pool) (err error) {
	if !a.Chain.HasSlipstreamProofDeployment() || block.nativeSession == nil || block.nativeSession.ctx != ctx || pool.ChainKey != a.Chain.Key {
		return errors.New(slipstreamProofPrefix + "_CONTEXT")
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
	state, core := pool.SlipstreamContext, pool.V3
	if state != nil {
		core = state.Core
	}
	height, err := canonicalIndex(block.Number)
	if err != nil || height < config.SlipstreamProofDeploymentHeight || core == nil || pool.Token0 >= pool.Token1 ||
		core.Factory != config.SlipstreamProofFactory || core.FactoryCodeSHA256 != config.SlipstreamProofFactorySHA256 ||
		core.Implementation != config.SlipstreamProofImplementation || core.ImplementationCodeSHA256 != config.SlipstreamProofImplementationSHA ||
		core.CodeSHA256 != config.SlipstreamProofCloneSHA {
		return errors.New(slipstreamProofPrefix + "_DEPLOYMENT")
	}
	if state != nil && (state.FactoryVoter != config.SlipstreamProofVoter || state.BlockHash != block.Hash || state.BlockNumber != height) {
		return errors.New(slipstreamProofPrefix + "_CONTEXT")
	}
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	implementation, err := batch.read(core.Implementation, nil)
	if err != nil {
		return err
	}
	code, err := reader.verifyCode(ctx, core.Implementation, core.ImplementationCodeSHA256, map[string]any{"blockHash": block.Hash, "requireCanonical": true})
	if err != nil {
		return err
	}
	if !implementation.Account.Exists || implementation.Account.CodeHash != crypto.Keccak256Hash(code).Hex() {
		return errors.New(slipstreamProofPrefix + "_IMPLEMENTATION")
	}
	if err = batch.verifyV3Slots(reader, core.Factory, core.FactoryCodeSHA256, slipstreamProofPrefix, slipstreamFactoryProofSlots(pool, core), nil); err != nil {
		return err
	}
	if err = batch.verifyV3Slots(reader, pool.PoolID, core.CodeSHA256, slipstreamProofPrefix, slipstreamPoolProofSlots(pool, core), nil); err != nil {
		return err
	}
	if state == nil {
		return nil
	}
	voter := []v3ProofSlot{
		{key: proofMappingKey(common.HexToHash(pool.PoolID), 8), value: common.HexToHash(state.VoterGauge)},
		{key: proofMappingKey(common.HexToHash(state.VoterGauge), 20), value: proofBoolWord(state.VoterGaugeAlive)},
	}
	if err = batch.verifyV3Slots(reader, state.FactoryVoter, state.VoterCodeSHA256, slipstreamProofPrefix, voter, nil); err != nil {
		return err
	}
	for _, module := range []domain.SlipstreamModule{state.SwapFeeModule, state.UnstakedFeeModule} {
		if module.Kind == "none" {
			continue
		}
		if err = batch.verifyV3Slots(reader, module.Address, module.CodeSHA256, slipstreamProofPrefix, slipstreamModuleProofSlots(pool.PoolID, module, state.Origins), nil); err != nil {
			return err
		}
	}
	for _, origin := range state.Origins {
		account, err := batch.read(origin.Origin, nil)
		if err != nil {
			return err
		}
		if account.Account.Exists && account.Account.CodeHash != types.EmptyCodeHash.Hex() {
			return errors.New(slipstreamProofPrefix + "_ORIGIN_CLASS")
		}
	}
	if err = batch.verifyProvenTokenBalanceFrom(reader, pool.Token0, pool.PoolID, state.RawBalance0, state.Token0CodeSHA256, state.ViewOrigin, true); err != nil {
		return err
	}
	return batch.verifyProvenTokenBalanceFrom(reader, pool.Token1, pool.PoolID, state.RawBalance1, state.Token1CodeSHA256, state.ViewOrigin, true)
}

func slipstreamFactoryProofSlots(pool domain.Pool, core *domain.V3State) []v3ProofSlot {
	registry := func(token0, token1 string) common.Hash {
		outer := proofMappingKey(common.HexToHash(token0), 6)
		inner := crypto.Keccak256Hash(common.HexToHash(token1).Bytes(), outer[:])
		return crypto.Keccak256Hash(common.FromHex(signedArg(core.TickSpacing)), inner[:])
	}
	var swap, unstaked, unstakedMask common.Hash
	fee := pool.FeeNumerator
	if state := pool.SlipstreamContext; state != nil {
		fee = uint64(state.FactoryDefaultFee)
		swap = common.HexToHash(state.SwapFeeModule.Address)
		unstaked = common.HexToHash(state.UnstakedFeeModule.Address)
		putPackedProofField(&unstaked, 20, 3, new(big.Int).SetUint64(uint64(state.FactoryDefaultUnstakedFee)))
	} else {
		unstakedMask = packedProofFieldMask(0, 20)
	}
	return []v3ProofSlot{
		{key: evmSlotWord(2), value: swap},
		{key: evmSlotWord(4), value: unstaked, mask: unstakedMask},
		{key: proofSignedMappingKey(core.TickSpacing, 5), value: evmSlotWord(fee)},
		{key: registry(pool.Token0, pool.Token1), value: common.HexToHash(pool.PoolID)},
		{key: registry(pool.Token1, pool.Token0), value: common.HexToHash(pool.PoolID)},
		{key: proofMappingKey(common.HexToHash(pool.PoolID), 7), value: evmSlotWord(1)},
	}
}

func slipstreamPoolProofSlots(pool domain.Pool, core *domain.V3State) []v3ProofSlot {
	var slot0, slot0Mask, staking, liquidity, gaugeFees common.Hash
	putPackedProofField(&slot0, 0, 20, core.SqrtPriceX96.Big())
	putPackedProofField(&slot0, 20, 3, big.NewInt(int64(core.Tick)))
	slot0[2] = 1
	putPackedProofField(&staking, 20, 3, big.NewInt(int64(core.TickSpacing)))
	putPackedProofField(&liquidity, 0, 16, core.Liquidity.Big())
	stakingMask, liquidityMask := packedProofFieldMask(20, 3), packedProofFieldMask(0, 16)
	slots := []v3ProofSlot{
		{key: evmSlotWord(0), value: common.HexToHash(core.Factory)},
		{key: evmSlotWord(1), value: common.HexToHash(pool.Token0)},
		{key: evmSlotWord(2), value: common.HexToHash(pool.Token1)},
	}
	state := pool.SlipstreamContext
	if state != nil {
		putPackedProofField(&slot0, 23, 2, new(big.Int).SetUint64(uint64(state.ObservationIndex)))
		putPackedProofField(&slot0, 25, 2, new(big.Int).SetUint64(uint64(state.ObservationCardinality)))
		putPackedProofField(&slot0, 27, 2, new(big.Int).SetUint64(uint64(state.ObservationCardinalityNext)))
		putPackedProofField(&staking, 0, 16, state.StakedLiquidity.Big())
		putPackedProofField(&staking, 16, 4, new(big.Int).SetUint64(uint64(state.LastUpdated)))
		putPackedProofField(&liquidity, 16, 16, state.MaxLiquidityPerTick.Big())
		putPackedProofField(&gaugeFees, 0, 16, state.GaugeFees0.Big())
		putPackedProofField(&gaugeFees, 16, 16, state.GaugeFees1.Big())
		stakingMask, liquidityMask = common.Hash{}, common.Hash{}
		slots = append(slots,
			v3ProofSlot{key: evmSlotWord(3), value: common.HexToHash(state.Gauge)},
			v3ProofSlot{key: evmSlotWord(4), value: common.HexToHash(state.NFT)},
			v3ProofSlot{key: evmSlotWord(5), value: common.HexToHash(state.FactoryRegistry)},
			v3ProofSlot{key: evmSlotWord(7), value: common.BigToHash(state.FeeGrowthGlobal0.Big())},
			v3ProofSlot{key: evmSlotWord(8), value: common.BigToHash(state.FeeGrowthGlobal1.Big())},
			v3ProofSlot{key: evmSlotWord(9), value: common.BigToHash(state.RewardGrowthGlobal.Big())},
			v3ProofSlot{key: evmSlotWord(10), value: gaugeFees},
			v3ProofSlot{key: evmSlotWord(11), value: common.BigToHash(state.RewardRate.Big())},
			v3ProofSlot{key: evmSlotWord(12), value: common.BigToHash(state.RewardReserve.Big())},
			v3ProofSlot{key: evmSlotWord(13), value: common.BigToHash(state.PeriodFinish.Big())},
			v3ProofSlot{key: evmSlotWord(14), value: common.BigToHash(state.Rollover.Big())},
		)
	} else {
		slot0Mask = packedProofFieldMask(0, 23)
		slot0Mask[2] = 0xff
	}
	slots = append(slots,
		v3ProofSlot{key: evmSlotWord(6), value: slot0, mask: slot0Mask},
		v3ProofSlot{key: evmSlotWord(15), value: staking, mask: stakingMask},
		v3ProofSlot{key: evmSlotWord(16), value: liquidity, mask: liquidityMask},
	)
	for _, word := range core.TickWords {
		slots = append(slots, v3ProofSlot{key: proofSignedMappingKey(word.WordPos, 18), value: common.BigToHash(word.Bitmap.Big())})
	}
	for i, tick := range core.Ticks {
		key := proofSignedMappingKey(tick.Tick, 17)
		var amounts common.Hash
		net, _ := domain.ParseLiquidityNet(tick.LiquidityNet)
		putPackedProofField(&amounts, 0, 16, tick.LiquidityGross.Big())
		putPackedProofField(&amounts, 16, 16, net)
		slots = append(slots, v3ProofSlot{key: key, value: amounts})
		if state == nil {
			var initialized common.Hash
			initialized[0] = 1
			slots = append(slots, v3ProofSlot{key: common.BigToHash(new(big.Int).Add(key.Big(), big.NewInt(5))), value: initialized, mask: packedProofFieldMask(31, 1)})
			continue
		}
		slots = appendSlipstreamTickProofSlots(slots, key, state.Ticks[i])
	}
	if state != nil {
		for i, obs := range state.Observations {
			var value common.Hash
			tick, _ := domain.SlipstreamSigned56(obs.TickCumulative)
			putPackedProofField(&value, 0, 4, new(big.Int).SetUint64(uint64(obs.BlockTimestamp)))
			putPackedProofField(&value, 4, 7, tick)
			putPackedProofField(&value, 11, 20, obs.SecondsPerLiquidityCumulativeX128.Big())
			value[0] = proofBoolWord(obs.Initialized)[31]
			slots = append(slots, v3ProofSlot{key: evmSlotWord(20 + uint64(i)), value: value})
		}
	}
	return slots
}

func appendSlipstreamTickProofSlots(slots []v3ProofSlot, key common.Hash, tick domain.SlipstreamTick) []v3ProofSlot {
	var staked, oracle common.Hash
	stake, _ := domain.ParseLiquidityNet(tick.StakedLiquidityNet)
	putPackedProofField(&staked, 0, 16, stake)
	cumulative, _ := domain.SlipstreamSigned56(tick.TickCumulativeOutside)
	putPackedProofField(&oracle, 0, 7, cumulative)
	putPackedProofField(&oracle, 7, 20, tick.SecondsPerLiquidityOutsideX128.Big())
	putPackedProofField(&oracle, 27, 4, new(big.Int).SetUint64(uint64(tick.SecondsOutside)))
	oracle[0] = proofBoolWord(tick.Initialized)[31]
	for i, value := range []common.Hash{staked, common.BigToHash(tick.FeeGrowthOutside0.Big()), common.BigToHash(tick.FeeGrowthOutside1.Big()), common.BigToHash(tick.RewardGrowthOutside.Big()), oracle} {
		slots = append(slots, v3ProofSlot{key: common.BigToHash(new(big.Int).Add(key.Big(), big.NewInt(int64(i+1)))), value: value})
	}
	return slots
}

func slipstreamModuleProofSlots(pool string, module domain.SlipstreamModule, origins []domain.SlipstreamOrigin) []v3ProofSlot {
	address := common.HexToHash(pool)
	if module.Kind == "custom" {
		return []v3ProofSlot{
			{key: evmSlotWord(0), value: common.HexToHash(module.Factory)},
			{key: proofMappingKey(address, 1), value: evmSlotWord(uint64(module.CustomFee))},
		}
	}
	d := module.Dynamic
	var fees common.Hash
	putPackedProofField(&fees, 0, 3, new(big.Int).SetUint64(uint64(d.BaseFee)))
	putPackedProofField(&fees, 3, 3, new(big.Int).SetUint64(uint64(d.FeeCap)))
	putPackedProofField(&fees, 6, 8, new(big.Int).SetUint64(d.ScalingFactor))
	fees[17] = proofBoolWord(d.InitialFeeEnabled)[31]
	putPackedProofField(&fees, 15, 3, new(big.Int).SetUint64(uint64(d.InitialFee)))
	slots := []v3ProofSlot{
		{key: evmSlotWord(0), value: evmSlotWord(d.DefaultScalingFactor)},
		{key: evmSlotWord(1), value: evmSlotWord(uint64(d.DefaultFeeCap))},
		{key: evmSlotWord(2), value: evmSlotWord(uint64(d.SecondsAgo))},
		{key: proofMappingKey(address, 4), value: fees},
	}
	for _, origin := range origins {
		slots = append(slots, v3ProofSlot{key: proofMappingKey(common.HexToHash(origin.Origin), 3), value: evmSlotWord(uint64(origin.Discount))})
	}
	return slots
}
