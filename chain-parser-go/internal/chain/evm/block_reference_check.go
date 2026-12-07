package evm

import (
	"context"
	"errors"

	"xone/chain-parser-go/internal/domain"
)

// ErrPinnedBlockMismatch means a response describes a different branch at an
// already qualified height. It is distinct from an invalid header or proof.
var ErrPinnedBlockMismatch = errors.New("EVM_PINNED_BLOCK_MISMATCH")

type blockReferenceCheckKey struct{}

// WithBlockReferenceCheck binds provider responses to an already observed
// branch. The check may be called concurrently and should leave unrelated
// heights alone. It runs before downstream body, receipt and pool reads.
func WithBlockReferenceCheck(ctx context.Context, check func(domain.BlockRef) error) context.Context {
	if previous, ok := ctx.Value(blockReferenceCheckKey{}).(func(domain.BlockRef) error); ok {
		next := check
		check = func(ref domain.BlockRef) error {
			if err := previous(ref); err != nil {
				return err
			}
			return next(ref)
		}
	}
	return context.WithValue(ctx, blockReferenceCheckKey{}, check)
}

// WithPinnedBlockReference qualifies reads at the expected chain and height
// while leaving separate parent and settlement lookahead reads available.
func WithPinnedBlockReference(ctx context.Context, expected domain.BlockRef) context.Context {
	return WithBlockReferenceCheck(ctx, func(ref domain.BlockRef) error {
		if ref.ChainKey == expected.ChainKey && ref.Number == expected.Number && ref != expected {
			return ErrPinnedBlockMismatch
		}
		return nil
	})
}

func checkBlockReference(ctx context.Context, chain string, block RawBlock) error {
	check := blockReferenceCheck(ctx)
	if check == nil {
		return nil
	}
	ref, err := blockReference(chain, block)
	if err != nil {
		return err
	}
	return check(ref)
}

func blockReferenceCheck(ctx context.Context) func(domain.BlockRef) error {
	check, _ := ctx.Value(blockReferenceCheckKey{}).(func(domain.BlockRef) error)
	return check
}
