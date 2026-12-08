package evm

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"math/big"

	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

const (
	opCanyonTime   = uint64(1704992401)
	opHoloceneTime = uint64(1736445601)

	// Base v1.5.1 activates Denim at the first legacy block on or after
	// 2026-11-05 18:00 UTC. Headers retain whole-second timestamps.
	baseGenesisTime          = uint64(1686789347)
	baseDenimActivationTime  = uint64(1793901600)
	baseLegacyBlockSeconds   = uint64(2)
	baseDenimActivationBlock = (baseDenimActivationTime - baseGenesisTime + baseLegacyBlockSeconds - 1) / baseLegacyBlockSeconds
	baseDenimFirstBlockTime  = baseGenesisTime + baseDenimActivationBlock*baseLegacyBlockSeconds
	baseDenimBlocksPerSecond = uint64(5)
)

// These parent-independent rules follow the pinned op-geth beacon engine.
// Base starts at Bedrock, while OP Mainnet includes pre-Bedrock history.
func verifyOPHeaderRules(chainKey string, header *types.Header) error {
	genesis := uint64(0)
	if chainKey == "evm:10" {
		genesis = opBedrockHeight
	}
	height := header.Number.Uint64()
	if height < genesis {
		return nil
	}
	if chainKey == "evm:8453" && (height >= baseDenimActivationBlock || header.Time >= baseDenimActivationTime) {
		if height < baseDenimActivationBlock ||
			header.Time != baseDenimFirstBlockTime+(height-baseDenimActivationBlock)/baseDenimBlocksPerSecond {
			return errors.New("BASE_DENIM_HEADER_TIMESTAMP")
		}
	}
	if len(header.Extra) > int(params.MaximumExtraDataSize) {
		return errors.New("OP_HEADER_EXTRA_DATA")
	}
	if height != genesis {
		if err := verifyOPFeeExtraData(header.Time, header.Extra); err != nil {
			return err
		}
	}
	if header.Difficulty == nil || header.Difficulty.Sign() != 0 {
		return errors.New("OP_HEADER_DIFFICULTY")
	}
	if header.Nonce != (types.BlockNonce{}) {
		return errors.New("OP_HEADER_NONCE")
	}
	if header.UncleHash != types.EmptyUncleHash {
		return errors.New("OP_HEADER_UNCLE_HASH")
	}
	if header.GasLimit > params.MaxGasLimit {
		return errors.New("OP_HEADER_GAS_LIMIT")
	}
	if header.GasUsed > header.GasLimit {
		return errors.New("OP_HEADER_GAS_USED")
	}
	if header.Time < opEcotoneTime {
		if header.BlobGasUsed != nil || header.ExcessBlobGas != nil || header.ParentBeaconRoot != nil {
			return errors.New("OP_HEADER_BLOB_FIELDS_BEFORE_ECOTONE")
		}
		return nil
	}
	if header.BlobGasUsed == nil || header.ExcessBlobGas == nil || header.ParentBeaconRoot == nil ||
		*header.ExcessBlobGas != 0 {
		return errors.New("OP_HEADER_ECOTONE_BLOB_FIELDS")
	}
	// Jovian reuses blobGasUsed for the data availability footprint.
	if header.Time < opJovianTime && *header.BlobGasUsed != 0 {
		return errors.New("OP_HEADER_BLOB_GAS_BEFORE_JOVIAN")
	}
	return nil
}

func verifyOPFeeExtraData(timestamp uint64, extra []byte) error {
	size, version := 9, byte(0)
	switch {
	case timestamp < opHoloceneTime:
		if len(extra) != 0 {
			return errors.New("OP_HEADER_EXTRA_DATA_BEFORE_HOLOCENE")
		}
		return nil
	case timestamp >= opJovianTime:
		size, version = 17, 1
	}
	if len(extra) != size || extra[0] != version {
		return errors.New("OP_HEADER_FEE_EXTRA_DATA_FORMAT")
	}
	if binary.BigEndian.Uint32(extra[1:5]) == 0 || binary.BigEndian.Uint32(extra[5:9]) == 0 {
		return errors.New("OP_HEADER_FEE_EXTRA_DATA_ZERO_PARAMS")
	}
	return nil
}

func verifyOPParentBaseFee(chainKey string, parent, child *types.Header) error {
	sameSecondAllowed := chainKey == "evm:8453" && parent.Number.Uint64() >= baseDenimActivationBlock
	if parent.Number.Uint64() >= child.Number.Uint64() ||
		child.Number.Uint64()-parent.Number.Uint64() != 1 ||
		child.ParentHash != parent.Hash() || child.Time < parent.Time ||
		(child.Time == parent.Time && !sameSecondAllowed) {
		return errors.New("OP_HEADER_FEE_PARENT_IDENTITY")
	}
	if parent.BaseFee == nil || child.BaseFee == nil ||
		parent.BaseFee.Sign() < 0 || parent.BaseFee.BitLen() > 256 ||
		child.BaseFee.Sign() < 0 || child.BaseFee.BitLen() > 256 {
		return errors.New("OP_HEADER_BASE_FEE_ENCODING")
	}
	denominator, elasticity := uint64(50), uint64(6)
	if child.Time >= opCanyonTime {
		denominator = 250
	}
	metered := parent.GasUsed
	var floor uint64
	if parent.Time >= opHoloceneTime {
		if err := verifyOPFeeExtraData(parent.Time, parent.Extra); err != nil {
			return err
		}
		denominator = uint64(binary.BigEndian.Uint32(parent.Extra[1:5]))
		elasticity = uint64(binary.BigEndian.Uint32(parent.Extra[5:9]))
		if parent.Time >= opJovianTime {
			if parent.BlobGasUsed == nil {
				return errors.New("OP_HEADER_ECOTONE_BLOB_FIELDS")
			}
			metered = max(metered, *parent.BlobGasUsed)
			floor = binary.BigEndian.Uint64(parent.Extra[9:])
		}
	}
	target := parent.GasLimit / elasticity
	if target == 0 {
		return errors.New("OP_HEADER_BASE_FEE_TARGET")
	}
	want := new(big.Int).Set(parent.BaseFee)
	if metered != target {
		delta := max(metered, target) - min(metered, target)
		change := new(big.Int).Mul(new(big.Int).SetUint64(delta), parent.BaseFee)
		change.Quo(change, new(big.Int).SetUint64(target))
		change.Quo(change, new(big.Int).SetUint64(denominator))
		if metered > target {
			if change.Sign() == 0 {
				change.SetUint64(1)
			}
			want.Add(want, change)
		} else {
			want.Sub(want, change)
		}
	}
	if minimum := new(big.Int).SetUint64(floor); want.Cmp(minimum) < 0 {
		want.Set(minimum)
	}
	if child.BaseFee.Cmp(want) != 0 {
		return errors.New("OP_HEADER_BASE_FEE_MISMATCH")
	}
	return nil
}

func (header ChainHeaderCommitment) needsOPFeeParent(chainKey string) bool {
	if header.opFeeHeader == nil {
		return false
	}
	height := header.opFeeHeader.Number.Uint64()
	return height > 0 && (chainKey != "evm:10" || height > opBedrockHeight)
}

func verifyOPFeeParent(ctx context.Context, chainKey string, child ChainHeaderCommitment, raw json.RawMessage) error {
	if !child.needsOPFeeParent(chainKey) {
		return errors.New("OP_HEADER_FEE_PARENT_UNEXPECTED")
	}
	parent, err := VerifyChainHeaderJSON(ctx, chainKey, raw)
	if err != nil {
		return err
	}
	if err = checkBlockReference(ctx, chainKey, parent.Block); err != nil {
		return err
	}
	return verifyOPParentBaseFee(chainKey, parent.opFeeHeader, child.opFeeHeader)
}
