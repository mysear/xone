package service

import (
	"context"
	"encoding/json"
	"errors"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

type parliaAuthorityState struct {
	Version   uint64          `json:"version"`
	TrustRoot common.Hash     `json:"trust_root"`
	Anchor    evm.ParliaBlock `json:"anchor"`
	Finalized domain.BlockRef `json:"finalized"`
	Lineage   *ingest.RawRef  `json:"lineage,omitempty"`
}

func readParliaAuthority(raw []byte, root common.Hash) (parliaAuthorityState, error) {
	var state parliaAuthorityState
	if len(raw) == 0 {
		return state, nil
	}
	if err := json.Unmarshal(raw, &state); err != nil || state.Version != 1 ||
		state.TrustRoot == (common.Hash{}) || state.Anchor.Hash == (common.Hash{}) || state.Anchor.Height == 0 ||
		state.Finalized.ChainKey != "evm:56" || state.Finalized.Number <= state.Anchor.Height ||
		state.Finalized.TimestampMS == 0 || !runtimeDigest(state.Finalized.Hash) || !runtimeDigest(state.Finalized.ParentHash) {
		return state, errors.New("PARLIA_AUTHORITY_STATE")
	}
	if state.TrustRoot != root {
		return state, errors.New("PARLIA_TRUST_ROOT_CHANGED")
	}
	if state.Lineage != nil && (state.Lineage.Owner.Chain != "evm:56" || state.Lineage.Owner.ProviderID != parliaLineageKind || state.Lineage.Owner.Height != state.Anchor.Height) {
		return state, errors.New("PARLIA_AUTHORITY_LINEAGE")
	}
	return state, nil
}

func parliaRotationStart(windows []evm.ParliaRotationWindow, root common.Hash, state parliaAuthorityState) (int, error) {
	if len(windows) == 0 || windows[0].AnchorHash != root &&
		(state.Version == 0 || windows[0].AnchorHash != state.Anchor.Hash) {
		return 0, errors.New("PARLIA_ROTATION_ROOT")
	}
	if state.Version == 0 {
		return 0, nil
	}
	for i, window := range windows {
		if window.AnchorHash == state.Anchor.Hash {
			return i, nil
		}
	}
	return 0, errors.New("PARLIA_ROTATION_CHECKPOINT_REQUIRED")
}

func (s *Service) parliaRotatedView(ctx context.Context, ch config.Chain, saved []byte) (*parliaOwnerView, error) {
	policy := ch.ParliaFinality
	root := common.HexToHash(policy.AnchorHash)
	state, err := readParliaAuthority(saved, root)
	if err != nil {
		return nil, err
	}
	windows, err := evm.ReadParliaRotationFile(s.cfg.Resolve(policy.RotationFile))
	if err != nil {
		return nil, err
	}
	start, err := parliaRotationStart(windows, root, state)
	if err != nil {
		return nil, err
	}
	checkpoint := start
	var lineage []evm.ParliaEvidenceWindow
	archive := s.rawSources[ch.Key] != nil
	if state.Lineage != nil {
		if !archive {
			return nil, errors.New("PARLIA_OWNER_ARCHIVE_REQUIRED")
		}
		lineage, err = s.readParliaLineage(ctx, ch.Key, root, *state.Lineage)
		if err != nil {
			return nil, err
		}
	} else if archive && state.Version != 0 && state.Anchor.Hash != root {
		if windows[0].AnchorHash != root {
			return nil, errors.New("PARLIA_OWNER_LINEAGE_REQUIRED")
		}
		// Backfill the original signed path on adoption, before accepting a
		// cropped verification index as sufficient archival evidence.
		start = 0
	}
	var previous *parliaOwnerView
	for i, window := range windows[start:] {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		view, err := s.readParliaOwnerWindow(ctx, window)
		if err != nil {
			return nil, err
		}
		if previous != nil {
			if err := evm.ValidateParliaAnchorRotation(previous.proof, view.proof); err != nil {
				return nil, err
			}
		}
		if state.Version != 0 && start+i == checkpoint && (view.proof.Anchor != state.Anchor || !view.proof.CoversFinalizedReference(state.Finalized)) {
			return nil, errors.New("PARLIA_AUTHORITY_FLOOR_CONFLICT")
		}
		if archive {
			lineage = append(lineage, view.evidenceWindow())
		}
		previous = view
	}
	store := s.stores[ch.Key]
	if err := checkParliaOwnerFloor(previous, store.DurableRef().Block); err != nil {
		return nil, err
	}
	if state.Version != 0 && !previous.proof.CoversFinalizedReference(state.Finalized) {
		return nil, errors.New("PARLIA_AUTHORITY_FLOOR_CONFLICT")
	}
	next := parliaAuthorityState{
		Version: 1, TrustRoot: root, Anchor: previous.proof.Anchor, Finalized: previous.proof.FinalizedReference(),
		Lineage: state.Lineage,
	}
	if archive {
		previous, err = previous.withArchive(root, lineage, s.parliaArchiveLimit(ch.Key))
		if err != nil {
			return nil, err
		}
		if len(lineage) > 1 && (state.Lineage == nil || state.Anchor != next.Anchor) {
			ref, err := s.archiveParliaWindows(ctx, ch.Key, parliaLineageKind, next.Anchor.Height, root, lineage[:len(lineage)-1])
			if err != nil {
				return nil, err
			}
			next.Lineage = &ref
		}
	}
	raw := saved
	if next != state {
		raw, err = json.Marshal(next)
		if err != nil {
			return nil, err
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := store.WriteParliaFinalityState(saved, raw); err != nil {
		return nil, err
	}
	return previous, nil
}
