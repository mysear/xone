package evm

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"path/filepath"
	"strings"

	"github.com/ethereum/go-ethereum/common"
)

const maxParliaRotationWindows = 8
const maxParliaRotationFileBytes = 16 << 10

type ParliaRotationWindow struct {
	AnchorHash common.Hash `json:"anchor_hash"`
	ProofFile  string      `json:"proof_file"`
	SHA256     string      `json:"sha256,omitempty"`
}

// ReadParliaRotationFile reads an atomically installed index of existing NDJSON
// windows. Predecessor files are immutable. The last can still be refreshed.
func ReadParliaRotationFile(path string) ([]ParliaRotationWindow, error) {
	raw, err := readParliaArtifact(path, maxParliaRotationFileBytes)
	if err != nil {
		return nil, errors.New("PARLIA_ROTATION_FILE")
	}
	var manifest struct {
		Version uint64                 `json:"version"`
		Windows []ParliaRotationWindow `json:"windows"`
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	var trailing json.RawMessage
	if err = decoder.Decode(&manifest); err != nil || decoder.Decode(&trailing) != io.EOF ||
		manifest.Version != 1 || len(manifest.Windows) == 0 || len(manifest.Windows) > maxParliaRotationWindows {
		return nil, errors.New("PARLIA_ROTATION_FILE_LAYOUT")
	}
	anchors := make(map[common.Hash]bool, len(manifest.Windows))
	files := make(map[string]bool, len(manifest.Windows))
	for i := range manifest.Windows {
		window := &manifest.Windows[i]
		name := window.ProofFile
		if window.AnchorHash == (common.Hash{}) || anchors[window.AnchorHash] ||
			name == "" || name == "." || name == ".." || filepath.Base(name) != name ||
			strings.ContainsAny(name, "\\\x00") || strings.TrimSpace(name) != name || files[name] {
			return nil, errors.New("PARLIA_ROTATION_FILE_LAYOUT")
		}
		if window.SHA256 != "" || i+1 < len(manifest.Windows) {
			if _, err := hex.DecodeString(window.SHA256); err != nil ||
				len(window.SHA256) != 64 || window.SHA256 != strings.ToLower(window.SHA256) {
				return nil, errors.New("PARLIA_ROTATION_PROOF_DIGEST")
			}
		}
		anchors[window.AnchorHash] = true
		files[name] = true
		window.ProofFile = filepath.Join(filepath.Dir(path), name)
	}
	return manifest.Windows, nil
}
