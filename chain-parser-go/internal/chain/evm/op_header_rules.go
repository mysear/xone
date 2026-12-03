package evm

import (
	"encoding/binary"
	"errors"

	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

const opHoloceneTime = uint64(1736445601)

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
