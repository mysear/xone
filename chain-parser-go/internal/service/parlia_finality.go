package service

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"time"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

type parliaOwnerKey struct{}

type parliaOwnerView struct {
	proof  evm.ParliaWindow
	digest [32]byte
	maxAge uint64
}

func (v *parliaOwnerView) tag() string {
	return fmt.Sprintf("0x%x", v.proof.Finalized.Height)
}

func (v *parliaOwnerView) check(block domain.BlockRef) error {
	if !v.proof.CoversFinalizedReference(block) {
		return errors.New("PARLIA_FINALITY_BLOCK_CONFLICT")
	}
	return bootstrap.CheckTimestampMS(v.proof.FinalizedReference().TimestampMS, uint64(time.Now().UnixMilli()), v.maxAge)
}

func (s *Service) parliaContext(ctx context.Context, ch config.Chain) (context.Context, *parliaOwnerView, error) {
	policy := ch.ParliaFinality
	if policy == nil {
		return ctx, nil, nil
	}
	if err := ctx.Err(); err != nil {
		return ctx, nil, err
	}
	data, err := evm.ReadParliaProof(s.cfg.Resolve(policy.ProofFile))
	if err != nil {
		return ctx, nil, errors.New("PARLIA_OWNER_PROOF_FILE")
	}
	anchor := common.HexToHash(policy.AnchorHash)
	digest := sha256.Sum256(data)
	view := s.parliaProof.Load()
	if view == nil || view.digest != digest || view.proof.Anchor.Hash != anchor {
		proof, err := evm.VerifyParliaWindow(ctx, bytes.NewReader(data), anchor)
		if err != nil {
			return ctx, nil, err
		}
		view = &parliaOwnerView{proof: proof, digest: digest, maxAge: s.cfg.Config.Startup.MaxAge}
	}
	if err := view.check(view.proof.FinalizedReference()); err != nil {
		return ctx, nil, err
	}
	floor := s.stores[ch.Key].DurableRef().Block
	if floor.ChainKey != "" {
		if err := view.check(floor); err != nil {
			return ctx, nil, errors.New("PARLIA_FINALITY_DURABLE_CONFLICT")
		}
	}
	if err := ctx.Err(); err != nil {
		return ctx, nil, err
	}
	s.parliaProof.Store(view)
	return context.WithValue(ctx, parliaOwnerKey{}, view), view, nil
}
