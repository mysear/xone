package evm

import (
	"context"
	"errors"
	"fmt"
	"math/big"
	"slices"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

const v3ProofBatchSize = 20

type v3StateLayout struct {
	factorySpacing, factoryPools, liquidity, ticks, bitmap int64
	lmPool                                                 int64
	feeGrowthGlobal0, observations                         uint64
}

var uniswapV3StateLayout = v3StateLayout{factorySpacing: 4, factoryPools: 5, liquidity: 4, ticks: 5, bitmap: 6, feeGrowthGlobal0: 1, observations: 8}
var pancakeV3StateLayout = v3StateLayout{factorySpacing: 1, factoryPools: 2, liquidity: 5, ticks: 6, bitmap: 7, lmPool: 65544, feeGrowthGlobal0: 2, observations: 9}

// verifyNativeV3State authenticates the fields published for quoting.
// The approved factory binds the pair, immutable fee and spacing to this pool.
// All reads use the block's native execution anchor and remaining proof budget.
func (a *Adapter) verifyNativeV3State(ctx context.Context, reader *Adapter, block RawBlock, pool domain.Pool, uninitialized bool) (err error) {
	template := config.OfficialUniswapV3Pool076
	layout := uniswapV3StateLayout
	prefix := "UNISWAP_V3_STATE_PROOF"
	var validatePoolCode func([]byte) error
	if pool.Protocol == "pancake-v3" {
		template = config.OfficialPancakeV3BSCPool076
		layout = pancakeV3StateLayout
		prefix = "PANCAKE_V3_STATE_PROOF"
		validatePoolCode = func(code []byte) error {
			_, err := VerifyPancakeV3BSCRuntime(code, PancakeV3RuntimeIdentity{
				Factory: pool.V3.Factory, Token0: pool.Token0, Token1: pool.Token1,
				Fee: uint32(pool.FeeNumerator), TickSpacing: pool.V3.TickSpacing,
			})
			return err
		}
	} else if pool.Protocol != "uniswap-v3" {
		return errors.New("V3_STATE_PROOF_PROTOCOL")
	}
	state := pool.V3
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 || block.nativeSession == nil || block.nativeSession.ctx != ctx || pool.ChainKey != a.Chain.Key || state == nil {
		return errors.New(prefix + "_CONTEXT")
	}
	defer func() {
		s := block.nativeSession
		s.mu.Lock()
		defer s.mu.Unlock()
		s.rejectOnError(&err)
	}()
	if !uninitialized {
		if err = pool.Validate(); err != nil {
			return err
		}
	}
	if state.Oracle != nil {
		timestampMS, timestampErr := checkedEVMTimestampMS(block.Timestamp)
		if timestampErr != nil || state.Oracle.BankUnixTimestamp*1000 != timestampMS {
			return errors.New("V3_ORACLE_SNAPSHOT_BANK")
		}
	}
	profile := config.V3PoolTemplateConfig{Profile: template}
	deployment, err := profile.Deployment(a.Chain.Key, a.Chain.Genesis, state.Factory, state.FactoryCodeSHA256)
	if err != nil || state.Implementation != "" || state.ImplementationCodeSHA256 != "" || pool.Token0 >= pool.Token1 {
		return errors.New(prefix + "_DEPLOYMENT")
	}
	height, err := canonicalIndex(block.Number)
	if err != nil || height < deployment.DeploymentHeight {
		return errors.New(prefix + "_DEPLOYMENT")
	}
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	if err = batch.verifyV3Slots(reader, state.Factory, state.FactoryCodeSHA256, prefix, layout.factorySlots(pool), nil); err != nil {
		return err
	}
	if uninitialized {
		return batch.verifyV3Slots(reader, pool.PoolID, state.CodeSHA256, prefix, layout.uninitializedSlots(), validatePoolCode)
	}
	slots, err := layout.poolSlots(state)
	if err != nil {
		return err
	}
	return batch.verifyV3Slots(reader, pool.PoolID, state.CodeSHA256, prefix, slots, validatePoolCode)
}

func (layout v3StateLayout) uninitializedSlots() []v3ProofSlot {
	// An uninitialized pool has zero Slot0 and active liquidity. Pancake's
	// protocol fee and lock flag are packed into the second Slot0 word.
	slots := []v3ProofSlot{{key: evmSlotWord(0)}, {key: evmSlotWord(uint64(layout.liquidity))}}
	if layout.lmPool != 0 {
		slots = append(slots, v3ProofSlot{key: evmSlotWord(1)}, v3ProofSlot{key: evmSlotWord(uint64(layout.lmPool))})
	}
	return slots
}

type v3ProofSlot struct {
	key, value common.Hash
	// A zero mask checks the entire slot. Packed quote fields can omit bytes
	// that are outside the quote state, such as oracle observation counters.
	mask common.Hash
}

func proofMappingKey(key common.Hash, slot uint64) common.Hash {
	return crypto.Keccak256Hash(key[:], evmSlotWord(slot).Bytes())
}

func proofSignedMappingKey(index int32, slot uint64) common.Hash {
	return proofMappingKey(common.HexToHash(signedArg(index)), slot)
}

func proofBoolWord(value bool) (word common.Hash) {
	if value {
		word[31] = 1
	}
	return word
}

// Packed Solidity offsets count from the least significant end of a slot.
func putPackedProofField(word *common.Hash, offset, size int, value *big.Int) {
	if value.Sign() < 0 {
		width := new(big.Int).Lsh(big.NewInt(1), uint(8*size))
		value = new(big.Int).Add(value, width)
	}
	value.FillBytes(word[32-offset-size : 32-offset])
}

func packedProofFieldMask(offset, size int) (word common.Hash) {
	for i := 32 - offset - size; i < 32-offset; i++ {
		word[i] = 0xff
	}
	return word
}

func (s v3ProofSlot) matches(value string) bool {
	actual := common.HexToHash(value)
	if s.mask != (common.Hash{}) {
		for i, bits := range s.mask {
			actual[i] &= bits
		}
	}
	return actual == s.value
}

func (layout v3StateLayout) factorySlots(pool domain.Pool) []v3ProofSlot {
	fee := common.BigToHash(new(big.Int).SetUint64(pool.FeeNumerator))
	spacingSlot := crypto.Keccak256Hash(fee[:], common.BigToHash(big.NewInt(layout.factorySpacing)).Bytes())
	registrySlot := common.BigToHash(big.NewInt(layout.factoryPools))
	memberKey := func(first, second string) common.Hash {
		outer := crypto.Keccak256(common.LeftPadBytes(common.FromHex(first), 32), registrySlot[:])
		inner := crypto.Keccak256(common.LeftPadBytes(common.FromHex(second), 32), outer)
		return crypto.Keccak256Hash(fee[:], inner)
	}
	address := common.HexToHash(pool.PoolID)
	return []v3ProofSlot{
		{key: spacingSlot, value: common.BigToHash(big.NewInt(int64(pool.V3.TickSpacing)))},
		{key: memberKey(pool.Token0, pool.Token1), value: address},
		{key: memberKey(pool.Token1, pool.Token0), value: address},
	}
}

func (layout v3StateLayout) poolSlots(state *domain.V3State) ([]v3ProofSlot, error) {
	var slot0, slot0Mask common.Hash
	state.SqrtPriceX96.Big().FillBytes(slot0[12:])
	tick := uint32(state.Tick)
	slot0[9], slot0[10], slot0[11] = byte(tick>>16), byte(tick>>8), byte(tick)
	for i := range slot0Mask {
		if i < 3 || i >= 9 {
			slot0Mask[i] = 0xff
		}
	}
	if layout.lmPool == 0 {
		slot0[1], slot0[2] = 1, byte(state.FeeProtocol)
	}
	oracle := state.Oracle
	if oracle != nil {
		putPackedProofField(&slot0, 23, 2, new(big.Int).SetUint64(uint64(oracle.ObservationIndex)))
		putPackedProofField(&slot0, 25, 2, new(big.Int).SetUint64(uint64(oracle.ObservationCardinality)))
		putPackedProofField(&slot0, 27, 2, new(big.Int).SetUint64(uint64(oracle.ObservationCardinalityNext)))
		for i := 3; i < 9; i++ {
			slot0Mask[i] = 0xff
		}
	}
	slots := make([]v3ProofSlot, 0, 4+len(state.TickWords)+2*len(state.Ticks))
	slots = append(slots, v3ProofSlot{value: slot0, mask: slot0Mask}, v3ProofSlot{
		key: common.BigToHash(big.NewInt(layout.liquidity)), value: common.BigToHash(state.Liquidity.Big()),
	})
	if layout.lmPool != 0 {
		// Pancake's uint32 feeProtocol and the unlocked byte begin the second
		// word of Slot0. This ordinary pool profile requires an empty LM pointer.
		feeAndLock := (uint64(1) << 32) | uint64(state.FeeProtocol)
		slots = append(slots,
			v3ProofSlot{key: common.BigToHash(big.NewInt(1)), value: common.BigToHash(new(big.Int).SetUint64(feeAndLock))},
			v3ProofSlot{key: common.BigToHash(big.NewInt(layout.lmPool))},
		)
	}
	if fees := state.SwapFees; fees != nil {
		var protocolFees common.Hash
		putPackedProofField(&protocolFees, 0, 16, fees.ProtocolFees0.Big())
		putPackedProofField(&protocolFees, 16, 16, fees.ProtocolFees1.Big())
		slots = append(slots,
			v3ProofSlot{key: evmSlotWord(layout.feeGrowthGlobal0), value: common.BigToHash(fees.FeeGrowthGlobal0X128.Big())},
			v3ProofSlot{key: evmSlotWord(layout.feeGrowthGlobal0 + 1), value: common.BigToHash(fees.FeeGrowthGlobal1X128.Big())},
			v3ProofSlot{key: evmSlotWord(layout.feeGrowthGlobal0 + 2), value: protocolFees},
		)
	}
	if oracle != nil {
		latest := oracle.LatestObservation
		cumulative, err := domain.ParseV3OracleCumulative(latest.TickCumulative)
		if err != nil {
			return nil, err
		}
		var observation common.Hash
		observation[0] = 1
		putPackedProofField(&observation, 0, 4, new(big.Int).SetUint64(uint64(latest.BlockTimestamp)))
		putPackedProofField(&observation, 4, 7, big.NewInt(cumulative))
		putPackedProofField(&observation, 11, 20, latest.SecondsPerLiquidityCumulativeX128.Big())
		slots = append(slots, v3ProofSlot{key: evmSlotWord(layout.observations + uint64(oracle.ObservationIndex)), value: observation})
	}
	mappingKey := func(index int32, base int64) common.Hash {
		return crypto.Keccak256Hash(common.FromHex(signedArg(index)), common.BigToHash(big.NewInt(base)).Bytes())
	}
	for _, word := range state.TickWords {
		slots = append(slots, v3ProofSlot{key: mappingKey(word.WordPos, layout.bitmap), value: common.BigToHash(word.Bitmap.Big())})
	}
	var initialized, initializedMask common.Hash
	initialized[0], initializedMask[0] = 1, 0xff
	width := new(big.Int).Lsh(big.NewInt(1), 128)
	for i, tick := range state.Ticks {
		net, err := domain.ParseLiquidityNet(tick.LiquidityNet)
		if err != nil {
			return nil, err
		}
		var liquidity common.Hash
		net.Mod(net, width).FillBytes(liquidity[:16])
		tick.LiquidityGross.Big().FillBytes(liquidity[16:])
		key := mappingKey(tick.Tick, layout.ticks)
		flag := v3ProofSlot{key: proofSlotOffset(key, 3), value: initialized, mask: initializedMask}
		if oracle != nil {
			row := oracle.Ticks[i]
			cumulative, err := domain.ParseV3OracleCumulative(row.TickCumulativeOutside)
			if err != nil {
				return nil, err
			}
			putPackedProofField(&flag.value, 0, 7, big.NewInt(cumulative))
			putPackedProofField(&flag.value, 7, 20, row.SecondsPerLiquidityOutsideX128.Big())
			putPackedProofField(&flag.value, 27, 4, new(big.Int).SetUint64(uint64(row.SecondsOutside)))
			flag.mask = common.Hash{}
		}
		slots = append(slots, v3ProofSlot{key: key, value: liquidity}, flag)
		if state.SwapFees != nil {
			fees := state.SwapFees.Ticks[i]
			slots = append(slots,
				v3ProofSlot{key: proofSlotOffset(key, 1), value: common.BigToHash(fees.FeeGrowthOutside0X128.Big())},
				v3ProofSlot{key: proofSlotOffset(key, 2), value: common.BigToHash(fees.FeeGrowthOutside1X128.Big())},
			)
		}
	}
	return slots, nil
}

func (batch *accountProofBatch) verifyV3Slots(reader *Adapter, address, codeSHA, prefix string, slots []v3ProofSlot, validateCode func([]byte) error) error {
	var codeHash string
	verifyChunk := func(chunk []v3ProofSlot) error {
		keys := make([]string, 0, len(chunk))
		for _, check := range chunk {
			keys = append(keys, check.key.Hex())
		}
		proof, err := batch.read(address, keys)
		if err != nil {
			return err
		}
		account := proof.Account
		if !account.Exists || account.Address != address {
			return errors.New(prefix + "_ACCOUNT")
		}
		if codeHash == "" {
			anchor := map[string]any{"blockHash": batch.block.Hash, "requireCanonical": true}
			code, err := reader.verifyCode(batch.ctx, address, codeSHA, anchor)
			if err != nil {
				return err
			}
			if validateCode != nil {
				if err := validateCode(code); err != nil {
					return err
				}
			}
			codeHash = crypto.Keccak256Hash(code).Hex()
		}
		if account.CodeHash != codeHash {
			return errors.New(prefix + "_CODE")
		}
		for _, check := range chunk {
			value, err := proof.StorageValue(check.key.Hex())
			if err != nil {
				return err
			}
			if !check.matches(value) {
				return fmt.Errorf("%s_VALUE:%s:%s", prefix, address, check.key.Hex())
			}
		}
		return batch.ctx.Err()
	}
	if len(slots) == 0 {
		return verifyChunk(nil)
	}
	for chunk := range slices.Chunk(slots, batch.storageProofBatchSize(v3ProofBatchSize)) {
		if err := verifyChunk(chunk); err != nil {
			return err
		}
	}
	return batch.ctx.Err()
}

func (batch *accountProofBatch) storageProofBatchSize(defaultSize int) int {
	chain := batch.adapter.Chain
	if chain.ProofRPCURL != "" && chain.ProofRPCBatchSize > 0 {
		return chain.ProofRPCBatchSize
	}
	return defaultSize
}
