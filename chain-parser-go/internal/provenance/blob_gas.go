package provenance

import (
	"errors"

	"github.com/ethereum/go-ethereum/consensus/misc/eip4844"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

func VerifyMainnetBlobGasHeader(header *types.Header) error {
	config := params.MainnetChainConfig
	if !config.IsCancun(header.Number, header.Time) {
		if header.BlobGasUsed != nil || header.ExcessBlobGas != nil {
			return errors.New("BLOCK_INTEGRITY_BLOB_GAS_BEFORE_CANCUN")
		}
		return nil
	}
	if header.BlobGasUsed == nil || header.ExcessBlobGas == nil ||
		*header.BlobGasUsed > eip4844.MaxBlobGasPerBlock(config, header.Time) ||
		*header.BlobGasUsed%params.BlobTxBlobGasPerBlob != 0 {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_HEADER")
	}
	return nil
}

func VerifyMainnetBlobGasUsed(expected *uint64, actual uint64) error {
	if expected == nil && actual != 0 || expected != nil && *expected != actual {
		return errors.New("BLOCK_INTEGRITY_BLOB_GAS_BODY")
	}
	return nil
}

// VerifyMainnetRawBlobGas checks the blob envelopes in an ordered execution
// body whose transaction hashes and trie root have already been verified.
func VerifyMainnetRawBlobGas(expected *uint64, transactions [][]byte) error {
	var used uint64
	for _, payload := range transactions {
		if len(payload) == 0 || payload[0] != types.BlobTxType {
			continue
		}
		var tx types.Transaction
		if err := tx.UnmarshalBinary(payload); err != nil || tx.BlobTxSidecar() != nil {
			return errors.New("BLOCK_INTEGRITY_BLOB_TRANSACTION_ENCODING")
		}
		used += tx.BlobGas()
	}
	return VerifyMainnetBlobGasUsed(expected, used)
}
