package evm

import (
	"context"
	"errors"

	"xone/chain-parser-go/internal/rpc"
)

type receiptValidationError struct{ cause error }

func (e *receiptValidationError) Error() string { return e.cause.Error() }
func (e *receiptValidationError) Unwrap() error { return e.cause }

const (
	ReceiptsModePerTx    = "per-tx"
	ReceiptsModeBulkAuto = "bulk-auto"
)

func canSplitBulkReceipts(err error) bool {
	// Use the same complete receipt proof when only the transport shape fails.
	return rpc.Classify(err) == rpc.Unsupported || errors.Is(err, rpc.ErrResponseLimit)
}

// ReadReceiptsWithMode is an explicit opt-in bulk path. Empty mode preserves
// legacy per-transaction I/O. Both paths return only a complete root-verified
// receipt set. The normal caller still owns witness and final anchor checks.
// Bulk mode can retry per transaction when the method is unavailable or the
// transport rejects its response size.
func (a *Adapter) ReadReceiptsWithMode(ctx context.Context, block RawBlock, mode string) ([]Receipt, error) {
	switch mode {
	case "", ReceiptsModePerTx, ReceiptsModeBulkAuto:
	default:
		return nil, errors.New("RECEIPTS_MODE_UNSUPPORTED")
	}
	if ctx.Err() != nil {
		return nil, errors.New("RPC_DEADLINE")
	}
	if err := validateBlockTransactions(block); err != nil {
		return nil, err
	}
	if a.Client.MaxBytes < 0 || len(block.Transactions) > a.Client.MaxBytes/128 {
		return nil, errors.New("RECEIPT_BLOCK_BUDGET")
	}
	if mode == ReceiptsModeBulkAuto {
		// A hash selector pins this request to the exact anchor. Invalid params is
		// not evidence of unsupported methods and must not trigger fallback.
		var receipts []Receipt
		_, err := rpc.CallValidated(ctx, a.Client, "eth_getBlockReceipts", []any{block.Hash}, &receipts, func(candidate *[]Receipt) error {
			rows := *candidate
			if len(rows) != len(block.Transactions) {
				return &receiptValidationError{cause: errors.New("INCOMPLETE_RECEIPTS")}
			}
			remaining := a.Client.MaxBytes
			for i := range rows {
				if err := ctx.Err(); err != nil {
					return err
				}
				if !chargeReceipt(&remaining, rows[i]) {
					return errors.New("RECEIPT_BLOCK_BUDGET")
				}
				canonicalizeReadReceipt(&rows[i])
			}
			if err := VerifyChainReceiptRoot(ctx, a.Chain.Key, block, rows); err != nil {
				return &receiptValidationError{cause: err}
			}
			return nil
		})
		if err != nil && !canSplitBulkReceipts(err) {
			return nil, err
		}
		if err == nil {
			return receipts, nil
		}
	}
	receipts, err := a.readReceipts(ctx, block)
	if err != nil {
		return nil, err
	}
	if err = VerifyChainReceiptRoot(ctx, a.Chain.Key, block, receipts); err != nil {
		return nil, &receiptValidationError{cause: err}
	}
	return receipts, nil
}

func canonicalizeReadReceipt(receipt *Receipt) {
	receipt.BlockHash = canonicalReceiptIdentity(receipt.BlockHash)
	receipt.TxHash = canonicalReceiptIdentity(receipt.TxHash)
	for i := range receipt.Logs {
		receipt.Logs[i].BlockHash = canonicalReceiptIdentity(receipt.Logs[i].BlockHash)
		receipt.Logs[i].TxHash = canonicalReceiptIdentity(receipt.Logs[i].TxHash)
	}
}
