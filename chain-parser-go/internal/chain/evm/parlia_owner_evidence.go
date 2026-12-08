package evm

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/domain"
)

const MaxParliaOwnerEvidenceBytes = 64 << 20
const MaxParliaOwnerEvidenceWindows = 16

var errParliaOwnerEvidenceBudget = errors.New("PARLIA_OWNER_EVIDENCE_BUDGET")
var errParliaOwnerEvidenceEncoding = errors.New("PARLIA_OWNER_EVIDENCE_ENCODING")
var errParliaOwnerEvidenceRoot = errors.New("PARLIA_OWNER_EVIDENCE_TRUST_ROOT")
var errParliaOwnerEvidenceTarget = errors.New("PARLIA_OWNER_EVIDENCE_TARGET")

// ParliaEvidenceWindow retains the exact NDJSON consumed by VerifyParliaWindow.
// JSON encodes Headers as base64 so archive readers can recover the original bytes.
type ParliaEvidenceWindow struct {
	AnchorHash common.Hash `json:"anchor_hash"`
	Headers    []byte      `json:"headers"`
}

// ParliaOwnerEvidence includes every window from the independently pinned
// root to the window used by the owner. No external proof files are needed.
type ParliaOwnerEvidence struct {
	Version   int                    `json:"version"`
	TrustRoot common.Hash            `json:"trust_root"`
	Windows   []ParliaEvidenceWindow `json:"windows"`
}

func checkParliaOwnerEvidenceSize(maxBytes int) error {
	if maxBytes <= 0 || maxBytes > MaxParliaOwnerEvidenceBytes {
		return errParliaOwnerEvidenceBudget
	}
	return nil
}

func (e ParliaOwnerEvidence) validate(maxBytes int) error {
	if err := checkParliaOwnerEvidenceSize(maxBytes); err != nil {
		return err
	}
	if len(e.Windows) > MaxParliaOwnerEvidenceWindows {
		return errParliaOwnerEvidenceBudget
	}
	if e.Version != 1 || len(e.Windows) == 0 {
		return errParliaOwnerEvidenceEncoding
	}
	if e.TrustRoot == (common.Hash{}) || e.Windows[0].AnchorHash != e.TrustRoot {
		return errParliaOwnerEvidenceRoot
	}
	seen := make(map[common.Hash]bool, len(e.Windows))
	for _, window := range e.Windows {
		if len(window.Headers) > MaxParliaProofBytes || base64.StdEncoding.EncodedLen(len(window.Headers)) > maxBytes {
			return errParliaOwnerEvidenceBudget
		}
		if window.AnchorHash == (common.Hash{}) || seen[window.AnchorHash] || len(window.Headers) == 0 {
			return errParliaOwnerEvidenceEncoding
		}
		seen[window.AnchorHash] = true
		maxBytes -= base64.StdEncoding.EncodedLen(len(window.Headers))
	}
	return nil
}

// EncodeParliaOwnerEvidence returns the bytes to retain and hash in the archive.
// A caller must verify finality separately before associating them with a block.
func EncodeParliaOwnerEvidence(evidence ParliaOwnerEvidence, maxBytes int) ([]byte, error) {
	if err := evidence.validate(maxBytes); err != nil {
		return nil, err
	}
	raw, err := json.Marshal(evidence)
	if err != nil {
		return nil, errParliaOwnerEvidenceEncoding
	}
	if len(raw) > maxBytes {
		return nil, errParliaOwnerEvidenceBudget
	}
	return raw, nil
}

type boundedParliaEvidenceWindows []ParliaEvidenceWindow

func (windows *boundedParliaEvidenceWindows) UnmarshalJSON(raw []byte) error {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if token, err := decoder.Token(); err != nil || token != json.Delim('[') {
		return errParliaOwnerEvidenceEncoding
	}
	for decoder.More() {
		if len(*windows) == MaxParliaOwnerEvidenceWindows {
			return errParliaOwnerEvidenceBudget
		}
		var entry struct {
			AnchorHash common.Hash `json:"anchor_hash"`
			Headers    string      `json:"headers"`
		}
		if err := decoder.Decode(&entry); err != nil {
			return errParliaOwnerEvidenceEncoding
		}
		headers, err := base64.StdEncoding.Strict().DecodeString(entry.Headers)
		if err != nil {
			return errParliaOwnerEvidenceEncoding
		}
		*windows = append(*windows, ParliaEvidenceWindow{AnchorHash: entry.AnchorHash, Headers: headers})
	}
	if token, err := decoder.Token(); err != nil || token != json.Delim(']') {
		return errParliaOwnerEvidenceEncoding
	}
	return nil
}

// DecodeParliaOwnerEvidence admits a single bounded JSON bundle and checks its
// structure. Use VerifyParliaOwnerEvidence to check trust and signatures.
func DecodeParliaOwnerEvidence(raw []byte, maxBytes int) (ParliaOwnerEvidence, error) {
	if err := checkParliaOwnerEvidenceSize(maxBytes); err != nil || len(raw) == 0 || len(raw) > maxBytes {
		return ParliaOwnerEvidence{}, errParliaOwnerEvidenceBudget
	}
	if err := rejectDuplicateReceiptKeys(raw); err != nil {
		return ParliaOwnerEvidence{}, errParliaOwnerEvidenceEncoding
	}
	var wire struct {
		Version   int                          `json:"version"`
		TrustRoot common.Hash                  `json:"trust_root"`
		Windows   boundedParliaEvidenceWindows `json:"windows"`
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&wire); err != nil {
		if errors.Is(err, errParliaOwnerEvidenceBudget) {
			return ParliaOwnerEvidence{}, err
		}
		return ParliaOwnerEvidence{}, errParliaOwnerEvidenceEncoding
	}
	evidence := ParliaOwnerEvidence{Version: wire.Version, TrustRoot: wire.TrustRoot, Windows: wire.Windows}
	if err := evidence.validate(maxBytes); err != nil {
		return ParliaOwnerEvidence{}, err
	}
	return evidence, nil
}

// ReadParliaOwnerEvidenceBytes returns bounded original bytes for digest checks.
func ReadParliaOwnerEvidenceBytes(path string, maxBytes int) ([]byte, error) {
	if err := checkParliaOwnerEvidenceSize(maxBytes); err != nil {
		return nil, err
	}
	return readParliaArtifact(path, int64(maxBytes))
}

func ReadParliaOwnerEvidence(path string, maxBytes int) (ParliaOwnerEvidence, error) {
	raw, err := ReadParliaOwnerEvidenceBytes(path, maxBytes)
	if err != nil {
		return ParliaOwnerEvidence{}, err
	}
	return DecodeParliaOwnerEvidence(raw, maxBytes)
}

// VerifyParliaOwnerEvidence independently checks each signed successor from the
// caller's trusted root. Only the terminal window can authorize the exact
// target BlockRef. Archive verification does not impose a live freshness limit.
func VerifyParliaOwnerEvidence(ctx context.Context, evidence ParliaOwnerEvidence, trustedRoot common.Hash, target domain.BlockRef) (ParliaWindow, error) {
	if err := ctx.Err(); err != nil {
		return ParliaWindow{}, err
	}
	if trustedRoot == (common.Hash{}) || trustedRoot != evidence.TrustRoot {
		return ParliaWindow{}, errParliaOwnerEvidenceRoot
	}
	if err := evidence.validate(MaxParliaOwnerEvidenceBytes); err != nil {
		return ParliaWindow{}, err
	}
	if target.ChainKey != "evm:56" {
		return ParliaWindow{}, errParliaOwnerEvidenceTarget
	}
	var previous ParliaWindow
	for i, window := range evidence.Windows {
		if err := ctx.Err(); err != nil {
			return ParliaWindow{}, err
		}
		next, err := VerifyParliaWindow(ctx, bytes.NewReader(window.Headers), window.AnchorHash)
		if err != nil {
			return ParliaWindow{}, fmt.Errorf("Parlia evidence window %d: %w", i, err)
		}
		if i > 0 {
			if err := ValidateParliaAnchorRotation(previous, next); err != nil {
				return ParliaWindow{}, fmt.Errorf("Parlia evidence window %d: %w", i, err)
			}
		}
		previous = next
	}
	if !previous.CoversFinalizedReference(target) {
		return ParliaWindow{}, errParliaOwnerEvidenceTarget
	}
	return previous, nil
}
