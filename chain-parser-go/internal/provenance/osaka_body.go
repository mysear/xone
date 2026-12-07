package provenance

import (
	"context"
	"errors"

	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
	"github.com/ethereum/go-ethereum/rlp"
)

// EIP-7934 reserves 2 MiB of the 10 MiB network cap for the beacon payload.
const maxOsakaBlockRLPBytes = 8 << 20

// VerifyMainnetOsakaBody checks a decoded body with authenticated roots.
func VerifyMainnetOsakaBody(header *types.Header, transactions types.Transactions, withdrawals types.Withdrawals) error {
	if !params.MainnetChainConfig.IsOsaka(header.Number, header.Time) {
		return nil
	}
	if err := checkOsakaBlockHeader(header); err != nil {
		return err
	}
	for _, tx := range transactions {
		if err := checkOsakaTransaction(tx); err != nil {
			return err
		}
	}
	body := types.Body{Transactions: transactions, Withdrawals: withdrawals}
	if types.NewBlockWithHeader(header).WithBody(body).Size() > maxOsakaBlockRLPBytes {
		return errors.New("BLOCK_INTEGRITY_OSAKA_BLOCK_SIZE")
	}
	return nil
}

// VerifyMainnetRawBody checks the raw body after its transaction trie and
// withdrawals have been authenticated. Typed envelopes occupy RLP strings in
// the body, whereas legacy transactions are already RLP lists.
func VerifyMainnetRawBody(ctx context.Context, header *types.Header, transactions [][]byte, withdrawals types.Withdrawals) error {
	if !params.MainnetChainConfig.IsOsaka(header.Number, header.Time) {
		return verifyMainnetRawBlobGas(header.BlobGasUsed, transactions)
	}
	if err := checkOsakaBlockHeader(header); err != nil {
		return err
	}
	headerBytes, err := rlp.EncodeToBytes(header)
	if err != nil {
		return err
	}
	withdrawalsBytes, err := rlp.EncodeToBytes(withdrawals)
	if err != nil {
		return err
	}
	// Mainnet Osaka blocks are post-Merge and have an empty ommers list.
	sections := uint64(len(headerBytes) + len(withdrawalsBytes) + int(rlp.ListSize(0)))
	var txContent, blobGas uint64
	for _, payload := range transactions {
		if err := ctx.Err(); err != nil {
			return err
		}
		if len(payload) == 0 {
			return errors.New("BLOCK_INTEGRITY_TRANSACTION_ENCODING")
		}
		if payload[0] >= 0xc0 {
			txContent += uint64(len(payload))
		} else {
			txContent += rlp.BytesSize(payload)
		}
		if rlp.ListSize(sections+rlp.ListSize(txContent)) > maxOsakaBlockRLPBytes {
			return errors.New("BLOCK_INTEGRITY_OSAKA_BLOCK_SIZE")
		}
		var tx types.Transaction
		if err := tx.UnmarshalBinary(payload); err != nil {
			return errors.New("BLOCK_INTEGRITY_TRANSACTION_ENCODING")
		}
		if err := checkOsakaTransaction(&tx); err != nil {
			return err
		}
		blobGas += tx.BlobGas()
	}
	return VerifyMainnetBlobGasUsed(header.BlobGasUsed, blobGas)
}

func checkOsakaBlockHeader(header *types.Header) error {
	if header.UncleHash != types.EmptyUncleHash || header.RequestsHash == nil {
		return errors.New("BLOCK_INTEGRITY_OSAKA_HEADER")
	}
	return nil
}

func checkOsakaTransaction(tx *types.Transaction) error {
	if tx.Gas() > params.MaxTxGas {
		return errors.New("BLOCK_INTEGRITY_OSAKA_TX_GAS_LIMIT")
	}
	if tx.BlobTxSidecar() != nil {
		return errors.New("BLOCK_INTEGRITY_BLOB_TRANSACTION_ENCODING")
	}
	return nil
}
