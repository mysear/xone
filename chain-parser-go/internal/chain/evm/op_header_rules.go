package evm

import (
	"errors"

	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

// These parent-independent rules follow the pinned op-geth beacon engine.
// Base starts at Bedrock, while OP Mainnet includes pre-Bedrock history.
func verifyOPHeaderRules(chainKey string, header *types.Header) error {
	if chainKey == "evm:10" && header.Number.Uint64() < opBedrockHeight {
		return nil
	}
	if len(header.Extra) > int(params.MaximumExtraDataSize) {
		return errors.New("OP_HEADER_EXTRA_DATA")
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
