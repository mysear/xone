package service

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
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
	proof   evm.ParliaWindow
	digest  [32]byte
	maxAge  uint64
	headers []byte
	archive *parliaArchiveEvidence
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
	if ch.Key != "evm:56" && policy == nil {
		return ctx, nil, nil
	}
	store := s.stores[ch.Key]
	if store == nil {
		return ctx, nil, errors.New("PARLIA_OWNER_STORE_REQUIRED")
	}
	saved, err := store.ReadParliaFinalityState()
	if err != nil {
		return ctx, nil, err
	}
	if len(saved) != 0 && (policy == nil || policy.RotationFile == "") {
		return ctx, nil, errors.New("PARLIA_ROTATION_CONFIG_REQUIRED")
	}
	if policy == nil {
		return ctx, nil, nil
	}
	if err := ctx.Err(); err != nil {
		return ctx, nil, err
	}
	var view *parliaOwnerView
	if policy.RotationFile != "" {
		view, err = s.parliaRotatedView(ctx, ch, saved)
	} else {
		view, err = s.readParliaOwnerWindow(ctx, evm.ParliaRotationWindow{
			AnchorHash: common.HexToHash(policy.AnchorHash), ProofFile: s.cfg.Resolve(policy.ProofFile),
		})
		if err == nil {
			err = checkParliaOwnerFloor(view, store.DurableRef().Block)
		}
		if err == nil && s.rawSources[ch.Key] != nil {
			view, err = view.withArchive(view.proof.Anchor.Hash, []evm.ParliaEvidenceWindow{view.evidenceWindow()}, s.parliaArchiveLimit(ch.Key))
		}
	}
	if err != nil {
		return ctx, nil, err
	}
	if err := ctx.Err(); err != nil {
		return ctx, nil, err
	}
	s.parliaProof.Store(view)
	return context.WithValue(ctx, parliaOwnerKey{}, view), view, nil
}

func (s *Service) readParliaOwnerWindow(ctx context.Context, window evm.ParliaRotationWindow) (*parliaOwnerView, error) {
	data, err := evm.ReadParliaProof(window.ProofFile)
	if err != nil {
		return nil, errors.New("PARLIA_OWNER_PROOF_FILE")
	}
	digest := sha256.Sum256(data)
	if window.SHA256 != "" && window.SHA256 != hex.EncodeToString(digest[:]) {
		return nil, errors.New("PARLIA_ROTATION_PROOF_DIGEST")
	}
	view := s.parliaProof.Load()
	if view == nil || view.digest != digest || view.proof.Anchor.Hash != window.AnchorHash {
		proof, err := evm.VerifyParliaWindow(ctx, bytes.NewReader(data), window.AnchorHash)
		if err != nil {
			return nil, err
		}
		view = &parliaOwnerView{proof: proof, digest: digest, maxAge: s.cfg.Config.MaxBaselineAgeMS(proof.FinalizedReference().ChainKey), headers: data}
	}
	return view, nil
}

func checkParliaOwnerFloor(view *parliaOwnerView, floor domain.BlockRef) error {
	if err := view.check(view.proof.FinalizedReference()); err != nil {
		return err
	}
	if floor.ChainKey != "" {
		if err := view.check(floor); err != nil {
			return errors.New("PARLIA_FINALITY_DURABLE_CONFLICT")
		}
	}
	return nil
}
