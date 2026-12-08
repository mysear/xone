package service

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"strconv"
	"sync"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

const ParliaOwnerSourceKind = "parlia-owner-evidence-v1"
const parliaLineageKind = "parlia-owner-lineage-v1"

// ParliaOwnerSource is part of the canonical journal Unit. Its digest and
// locator pin the exact independently replayable evidence used by the owner.
type ParliaOwnerSource struct {
	Version        int         `json:"version"`
	Kind           string      `json:"kind"`
	OriginalSource string      `json:"original_source"`
	TrustRoot      common.Hash `json:"trust_root"`
	EvidenceSHA256 string      `json:"evidence_sha256"`
	ArchiveID      string      `json:"archive_id"`
}

type parliaArchiveEvidence struct {
	root common.Hash
	data []byte
	mu   sync.Mutex
	ref  ingest.RawRef
}

func (v *parliaOwnerView) evidenceWindow() evm.ParliaEvidenceWindow {
	return evm.ParliaEvidenceWindow{AnchorHash: v.proof.Anchor.Hash, Headers: v.headers}
}

func (v *parliaOwnerView) withArchive(root common.Hash, windows []evm.ParliaEvidenceWindow, maxBytes int) (*parliaOwnerView, error) {
	data, err := evm.EncodeParliaOwnerEvidence(evm.ParliaOwnerEvidence{Version: 1, TrustRoot: root, Windows: windows}, maxBytes)
	if err != nil {
		return nil, err
	}
	copy := *v
	copy.archive = &parliaArchiveEvidence{root: root, data: data}
	return &copy, nil
}

func (s *Service) parliaArchiveLimit(key string) int {
	limit := s.rawSources[key].archive.Limits().MaxRecordBytes
	if m := s.rawMaintenance; m != nil {
		limit = min(limit, m.cfg.MaxRawBytes)
	}
	return int(min(limit, int64(evm.MaxParliaOwnerEvidenceBytes)))
}

func (s *Service) archiveParliaWindows(ctx context.Context, key, kind string, height uint64, root common.Hash, windows []evm.ParliaEvidenceWindow) (ingest.RawRef, error) {
	data, err := evm.EncodeParliaOwnerEvidence(evm.ParliaOwnerEvidence{Version: 1, TrustRoot: root, Windows: windows}, s.parliaArchiveLimit(key))
	if err != nil {
		return ingest.RawRef{}, err
	}
	if err := ctx.Err(); err != nil {
		return ingest.RawRef{}, err
	}
	return s.rawSources[key].archive.Put(ingest.Owner{Chain: key, Height: height, Hash: rawDigest(data), ProviderID: kind}, data)
}

func (s *Service) readParliaLineage(ctx context.Context, key string, root common.Hash, ref ingest.RawRef) ([]evm.ParliaEvidenceWindow, error) {
	data, err := s.readParliaArchive(ctx, key, ref)
	if err != nil {
		return nil, err
	}
	evidence, err := evm.DecodeParliaOwnerEvidence(data, s.parliaArchiveLimit(key))
	if err != nil || evidence.TrustRoot != root || ref.Digest != ref.Owner.Hash {
		return nil, errors.New("PARLIA_OWNER_LINEAGE")
	}
	return evidence.Windows, nil
}

func (s *Service) readParliaArchive(ctx context.Context, key string, ref ingest.RawRef) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if m := s.rawMaintenance; m != nil {
		return m.readEvidence(ctx, key, ref)
	}
	return s.rawSources[key].archive.Read(ref)
}

// Bind before any owner Unit encoding or state prepare, on the same context
// that selected the finalized source. Existing non-Parlia states are unchanged.
func (s *Service) bindParliaSnapshot(ctx context.Context, snapshot *domain.Snapshot) error {
	key := snapshot.Reference.Block.ChainKey
	if key != "evm:56" || s.rawSources[key] == nil {
		return nil
	}
	view, _ := ctx.Value(parliaOwnerKey{}).(*parliaOwnerView)
	if view == nil {
		var inherited ParliaOwnerSource
		if json.Unmarshal([]byte(snapshot.Source), &inherited) == nil && inherited.Kind == ParliaOwnerSourceKind {
			return errors.New("PARLIA_OWNER_ARCHIVE_AUTHORITY_REQUIRED")
		}
		return nil
	}
	if view.archive == nil {
		return errors.New("PARLIA_OWNER_ARCHIVE_REQUIRED")
	}
	if err := view.check(snapshot.Reference.Block); err != nil {
		return err
	}
	bundle := view.archive
	bundle.mu.Lock()
	defer bundle.mu.Unlock()
	if bundle.ref.ID == "" {
		if err := ctx.Err(); err != nil {
			return err
		}
		ref, err := s.rawSources[key].archive.Put(ingest.Owner{
			Chain: key, Height: view.proof.Finalized.Height, Hash: rawDigest(bundle.data), ProviderID: ParliaOwnerSourceKind,
		}, bundle.data)
		if err != nil {
			return err
		}
		if s.rawMaintenance != nil {
			if _, err := s.readParliaArchive(ctx, key, ref); err != nil {
				return err
			}
		}
		bundle.ref = ref
	}
	var previous ParliaOwnerSource
	original := snapshot.Source
	if json.Unmarshal([]byte(original), &previous) == nil && previous.Kind == ParliaOwnerSourceKind {
		original = previous.OriginalSource
	}
	data, err := json.Marshal(ParliaOwnerSource{Version: 1, Kind: ParliaOwnerSourceKind, OriginalSource: original,
		TrustRoot: bundle.root, EvidenceSHA256: bundle.ref.Digest, ArchiveID: bundle.ref.ID})
	if err != nil {
		return err
	}
	snapshot.Source = string(data)
	return nil
}

func (s *Service) appendParliaOwnerRecord(unit journal.Unit, records map[string]json.RawMessage) (map[string]json.RawMessage, error) {
	if unit.Snapshot.Reference.Block.ChainKey != "evm:56" || s.rawMaintenance == nil {
		return records, nil
	}
	var source ParliaOwnerSource
	if json.Unmarshal([]byte(unit.Snapshot.Source), &source) != nil || source.Kind != ParliaOwnerSourceKind {
		return records, nil
	}
	archive := s.rawSources["evm:56"].archive
	ref, err := archive.RawReference(source.ArchiveID)
	if err != nil || source.Version != 1 || ref.Digest != source.EvidenceSHA256 || ref.Owner.ProviderID != ParliaOwnerSourceKind {
		return nil, errors.New("PARLIA_OWNER_ARCHIVE_BINDING")
	}
	id, err := unit.CanonicalHash()
	if err != nil {
		return nil, err
	}
	data, err := json.Marshal(rawOwnerProof{Kind: ParliaOwnerSourceKind, CommitID: id, Reference: unit.Snapshot.Reference, Raw: ref, DecoderVersion: ParliaOwnerSourceKind})
	if err != nil {
		return nil, err
	}
	if records == nil {
		records = map[string]json.RawMessage{}
	}
	records[parliaOwnerRecordKey(id)] = data
	return records, nil
}

func parliaOwnerRecordKey(commitID string) string {
	return "online-replay/" + rawDigest([]byte(ParliaOwnerSourceKind+"/"+commitID))
}

// parliaOwnerUnit exports only the current, committed BSC unit. The receipt
// locator is derived from the deterministic protobuf and resolved through the
// regular owner ledger, including after retirement from the reducer index.
func (s *Service) parliaOwnerUnit(w http.ResponseWriter, r *http.Request) {
	key := r.PathValue("chain")
	store := s.stores[key]
	if key != "evm:56" || s.cfg.Token == "" || store == nil || s.rawMaintenance == nil || s.rawSources[key] == nil {
		http.NotFound(w, r)
		return
	}
	sequence, err := strconv.ParseUint(r.PathValue("sequence"), 10, 64)
	if err != nil || sequence == 0 {
		http.Error(w, "PARLIA_OWNER_SEQUENCE", http.StatusBadRequest)
		return
	}
	unit, err := store.CurrentOwnerUnit(sequence)
	if errors.Is(err, reducer.ErrOwnerUnitMoved) {
		http.Error(w, err.Error(), http.StatusConflict)
		return
	}
	if err != nil {
		http.Error(w, "PARLIA_OWNER_UNIT_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	var source ParliaOwnerSource
	if json.Unmarshal([]byte(unit.Snapshot.Source), &source) != nil || source.Kind != ParliaOwnerSourceKind || source.Version != 1 {
		http.NotFound(w, r)
		return
	}
	commitID, err := unit.CanonicalHash()
	if err != nil {
		http.Error(w, "PARLIA_OWNER_UNIT_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	record, err := s.rawMaintenance.lookupOwnerRecord(key, parliaOwnerRecordKey(commitID))
	if err != nil {
		http.Error(w, "PARLIA_OWNER_RECEIPT_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	proof, err := decodeOwnerProof(record, key)
	if err != nil || record.CommitID != commitID || record.Reference != unit.Snapshot.Reference || record.Kind != unit.Kind ||
		proof.Kind != ParliaOwnerSourceKind || proof.Raw.ID != source.ArchiveID || proof.Raw.Digest != source.EvidenceSHA256 {
		http.Error(w, "PARLIA_OWNER_RECEIPT_BINDING", http.StatusConflict)
		return
	}
	data, err := json.Marshal(struct {
		Unit    journal.Unit        `json:"unit"`
		Receipt reducer.OwnerRecord `json:"receipt"`
	}{Unit: unit, Receipt: record})
	if err != nil || len(data) > 128<<20 {
		http.Error(w, "PARLIA_OWNER_UNIT_LIMIT", http.StatusServiceUnavailable)
		return
	}
	current, ready := store.CurrentReference()
	if !ready || current != unit.Snapshot.Reference {
		http.Error(w, reducer.ErrOwnerUnitMoved.Error(), http.StatusConflict)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	_, _ = w.Write(data)
}

func (s *Service) parliaOwnerEvidence(w http.ResponseWriter, r *http.Request) {
	key := r.PathValue("chain")
	recorder := s.rawSources[key]
	if key != "evm:56" || recorder == nil || s.cfg.Token == "" {
		http.NotFound(w, r)
		return
	}
	ref, err := recorder.archive.RawReference(r.PathValue("id"))
	if err != nil || ref.Owner.ProviderID != ParliaOwnerSourceKind {
		http.NotFound(w, r)
		return
	}
	data, err := s.readParliaArchive(r.Context(), key, ref)
	if err != nil {
		http.Error(w, "PARLIA_OWNER_ARCHIVE_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	_, _ = w.Write(data)
}
