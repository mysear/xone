package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"os"
	"strings"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/service"
)

type parliaOwnerReport struct {
	Scope          string             `json:"scope"`
	CommitID       string             `json:"commit_id"`
	Reference      domain.SnapshotRef `json:"reference"`
	TrustRoot      common.Hash        `json:"trust_root"`
	EvidenceSHA256 string             `json:"evidence_sha256"`
	ArchiveID      string             `json:"archive_id"`
	Windows        int                `json:"verified_windows"`
	Finality       evm.ParliaWindow   `json:"finality"`
}

const maxParliaOwnerUnitJSONBytes = 128 << 20

func verifyParliaOwner(unitPath, evidencePath, anchor, commitID string) (parliaOwnerReport, error) {
	var empty parliaOwnerReport
	if unitPath == "" || evidencePath == "" {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_ARGUMENTS")
	}
	trusted, err := parliaOwnerPins(anchor, commitID)
	if err != nil {
		return empty, err
	}
	rawUnit, err := readParliaOwnerInput(unitPath, maxParliaOwnerUnitJSONBytes)
	if err != nil {
		return empty, err
	}
	var unit journal.Unit
	if !decodeParliaOwnerJSON(rawUnit, &unit) ||
		(unit.Kind != "ONLINE_BASELINE_COMMIT" && unit.Kind != "BLOCK_COMMIT") {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_UNIT")
	}
	ref := unit.Snapshot.Reference
	if ref.Block.ChainKey != "evm:56" || ref.OwnerAssignmentVersion == 0 ||
		unit.Snapshot.Validate("chain-parser-go", ref.OwnerAssignmentVersion) != nil {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_UNIT")
	}
	actual, err := unit.CanonicalHash()
	if err != nil || commitID != actual {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_COMMIT")
	}
	var source service.ParliaOwnerSource
	if !decodeParliaOwnerJSON([]byte(unit.Snapshot.Source), &source) ||
		source.Version != 1 || source.Kind != service.ParliaOwnerSourceKind || source.TrustRoot != trusted ||
		!parliaOwnerSHA256(source.EvidenceSHA256) || !parliaOwnerSHA256(source.ArchiveID) {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_SOURCE")
	}
	rawEvidence, err := readParliaOwnerInput(evidencePath, evm.MaxParliaOwnerEvidenceBytes)
	if err != nil {
		return empty, err
	}
	digest := sha256.Sum256(rawEvidence)
	if hex.EncodeToString(digest[:]) != source.EvidenceSHA256 {
		return empty, errors.New("EVIDENCE_PARLIA_OWNER_DIGEST")
	}
	evidence, err := evm.DecodeParliaOwnerEvidence(rawEvidence, evm.MaxParliaOwnerEvidenceBytes)
	if err != nil {
		return empty, err
	}
	finality, err := evm.VerifyParliaOwnerEvidence(context.Background(), evidence, trusted, ref.Block)
	if err != nil {
		return empty, err
	}
	return parliaOwnerReport{
		Scope: "OFFLINE_PARLIA_OWNER_FINALITY", CommitID: actual, Reference: ref,
		TrustRoot: trusted, EvidenceSHA256: source.EvidenceSHA256, ArchiveID: source.ArchiveID,
		Windows: len(evidence.Windows), Finality: finality,
	}, nil
}

func parliaOwnerPins(anchor, commitID string) (common.Hash, error) {
	if !evidenceBlockHash(anchor) || !parliaOwnerSHA256(commitID) {
		return common.Hash{}, errors.New("EVIDENCE_PARLIA_OWNER_ARGUMENTS")
	}
	trusted := common.HexToHash(anchor)
	if trusted == (common.Hash{}) {
		return common.Hash{}, errors.New("EVIDENCE_PARLIA_OWNER_ARGUMENTS")
	}
	return trusted, nil
}

func parliaOwnerSHA256(value string) bool {
	if len(value) != 64 || value != strings.ToLower(value) {
		return false
	}
	_, err := hex.DecodeString(value)
	return err == nil
}

func decodeParliaOwnerJSON(raw []byte, dst any) bool {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	return decoder.Decode(dst) == nil && decoder.Decode(new(json.RawMessage)) == io.EOF
}

func readParliaOwnerInput(path string, limit int) ([]byte, error) {
	info, err := os.Lstat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() <= 0 || info.Size() > int64(limit) {
		return nil, errors.New("EVIDENCE_PARLIA_OWNER_INPUT")
	}
	file, err := os.Open(path)
	if err != nil {
		return nil, errors.New("EVIDENCE_PARLIA_OWNER_INPUT")
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !os.SameFile(info, opened) {
		return nil, errors.New("EVIDENCE_PARLIA_OWNER_INPUT")
	}
	raw, err := io.ReadAll(io.LimitReader(file, int64(limit)+1))
	if err != nil || len(raw) == 0 || len(raw) > limit {
		return nil, errors.New("EVIDENCE_PARLIA_OWNER_INPUT")
	}
	return raw, nil
}
