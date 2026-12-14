package evm

import (
	"context"
	"errors"
	"fmt"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

var errHeadProviderDisagreement = errors.New("HEAD_PROVIDER_DISAGREEMENT")

func (a *Adapter) selectFreshPlainHead(ctx context.Context, tag, originalProvider string, original domain.BlockRef) (RawBlock, error) {
	rpc.RejectBaselineProvider(ctx, originalProvider)
	providers, promoted := a.Client.PrimaryProviderClients(ctx)
	backups := providers[:0]
	for _, provider := range providers {
		if provider.Providers()[0].ID != originalProvider {
			backups = append(backups, provider)
		}
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	deadline, _ := ctx.Deadline()
	anchors := []domain.BlockRef{original}
	rejection := bootstrap.ErrBaselineTooOld
	for i, provider := range backups {
		if err := ctx.Err(); err != nil {
			return RawBlock{}, err
		}
		attempt, stop := context.WithTimeout(ctx, provider.PrimaryReadTimeout(ctx, deadline, len(backups)-i))
		peer := *a
		peer.Client = provider
		block, stale, err := peer.probePlainHead(rpc.WithTransportFailureScope(attempt, ctx), tag, anchors)
		attemptErr := attempt.Err()
		stop()
		if ctx.Err() != nil {
			return RawBlock{}, ctx.Err()
		}
		if err == nil && attemptErr == nil {
			return block, nil
		}
		if errors.Is(err, bootstrap.ErrBaselineTooOld) {
			if stale.Hash != "" {
				anchors = append(anchors, stale)
			}
			continue
		}
		if errors.Is(err, errHeadProviderDisagreement) || errors.Is(err, bootstrap.ErrBaselineFuture) {
			// Keep an observed canonical conflict ahead of a clock rejection.
			// Either diagnosis is stronger than the originally stale head.
			if !errors.Is(rejection, errHeadProviderDisagreement) {
				rejection = err
			}
			continue
		}
		if err == nil {
			err = attemptErr
		}
		switch rpc.Classify(err) {
		case rpc.IdentityMismatch, rpc.Transient, rpc.Unavailable, rpc.RateLimited, rpc.InvalidResponse:
		case rpc.Unsupported, rpc.InvalidRequest:
			if provider != promoted {
				return RawBlock{}, err
			}
		case rpc.Deadline:
			if !errors.Is(attemptErr, context.DeadlineExceeded) {
				return RawBlock{}, err
			}
		default:
			return RawBlock{}, err
		}
	}
	return RawBlock{}, rejection
}

func (a *Adapter) probePlainHead(ctx context.Context, tag string, anchors []domain.BlockRef) (RawBlock, domain.BlockRef, error) {
	if err := a.Client.VerifyEVM(ctx, a.Chain.Key, a.Chain.Genesis); err != nil {
		return RawBlock{}, domain.BlockRef{}, err
	}
	block, _, err := a.plainBlock(ctx, tag, true)
	if err != nil {
		return RawBlock{}, domain.BlockRef{}, err
	}
	ref, err := blockReference(a.Chain.Key, block)
	if err != nil {
		return RawBlock{}, domain.BlockRef{}, err
	}
	freshnessErr := bootstrap.CheckTimestampMS(ref.TimestampMS, uint64(time.Now().UnixMilli()), a.OnlineMaxAgeMS)
	if freshnessErr != nil && !errors.Is(freshnessErr, bootstrap.ErrBaselineTooOld) {
		return RawBlock{}, domain.BlockRef{}, freshnessErr
	}
	if err := ctx.Err(); err != nil {
		return RawBlock{}, domain.BlockRef{}, err
	}
	same := func(left, right domain.BlockRef) bool {
		return left.Number == right.Number && left.TimestampMS == right.TimestampMS &&
			rpc.SameEVMHash(left.Hash, right.Hash) && rpc.SameEVMHash(left.ParentHash, right.ParentHash)
	}
	readAncestors := false
	for _, anchor := range anchors {
		if ref.Number < anchor.Number {
			return RawBlock{}, domain.BlockRef{}, bootstrap.ErrBaselineTooOld
		}
		if ref.Number > anchor.Number &&
			(ref.TimestampMS < anchor.TimestampMS ||
				(ref.Number-anchor.Number == 1 && !rpc.SameEVMHash(ref.ParentHash, anchor.Hash))) {
			return RawBlock{}, domain.BlockRef{}, errHeadProviderDisagreement
		}
		confirmed := ref
		if ref.Number > anchor.Number {
			readAncestors = true
			confirmed, err = a.Header(ctx, fmt.Sprintf("0x%x", anchor.Number))
			if err != nil {
				return RawBlock{}, domain.BlockRef{}, err
			}
		}
		if !same(confirmed, anchor) {
			return RawBlock{}, domain.BlockRef{}, errHeadProviderDisagreement
		}
	}
	if readAncestors {
		// The provider may reorganize between the tag read and the numbered
		// ancestor reads. Close the check on the same height and endpoint.
		confirmed, err := a.Header(ctx, fmt.Sprintf("0x%x", ref.Number))
		if err != nil {
			return RawBlock{}, domain.BlockRef{}, err
		}
		if !same(confirmed, ref) {
			return RawBlock{}, domain.BlockRef{}, errHeadProviderDisagreement
		}
	}
	if freshnessErr != nil {
		// A stale peer can constrain later peers only after recognizing all
		// prior anchors. Its head must not introduce an unrelated fork.
		return RawBlock{}, ref, freshnessErr
	}
	return block, domain.BlockRef{}, nil
}
