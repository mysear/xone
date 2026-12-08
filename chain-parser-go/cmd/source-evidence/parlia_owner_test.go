package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/service"
)

func TestParliaOwnerAuditRejectsUnboundInputs(t *testing.T) {
	dir := t.TempDir()
	unitPath, evidencePath := filepath.Join(dir, "owner-unit.json"), filepath.Join(dir, "evidence.json")
	write := func(path string, data []byte) {
		t.Helper()
		if err := os.WriteFile(path, data, 0600); err != nil {
			t.Fatal(err)
		}
	}
	fixture, err := os.ReadFile("../../test/fixtures/evm/baseline.json")
	if err != nil {
		t.Fatal(err)
	}
	unit := journal.Unit{Kind: "ONLINE_BASELINE_COMMIT"}
	if err := json.Unmarshal(fixture, &unit.Snapshot); err != nil {
		t.Fatal(err)
	}
	unit.Snapshot.Reference.Block.ChainKey = "evm:56"
	for i := range unit.Snapshot.Pools {
		unit.Snapshot.Pools[i].ChainKey = "evm:56"
	}
	anchor := common.Hash{1}
	// A matching bundle digest cannot replace signed headers.
	unsigned, err := evm.EncodeParliaOwnerEvidence(evm.ParliaOwnerEvidence{
		Version: 1, TrustRoot: anchor,
		Windows: []evm.ParliaEvidenceWindow{{AnchorHash: anchor, Headers: []byte("{}\n")}},
	}, evm.MaxParliaOwnerEvidenceBytes)
	if err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256(unsigned)
	source, err := json.Marshal(service.ParliaOwnerSource{
		Version: 1, Kind: service.ParliaOwnerSourceKind, OriginalSource: unit.Snapshot.Source,
		TrustRoot: anchor, EvidenceSHA256: hex.EncodeToString(digest[:]), ArchiveID: strings.Repeat("1", 64),
	})
	if err != nil {
		t.Fatal(err)
	}
	unit.Snapshot.Source = string(source)
	commitID, err := unit.CanonicalHash()
	if err != nil {
		t.Fatal(err)
	}
	data, err := json.Marshal(unit)
	if err != nil {
		t.Fatal(err)
	}
	write(unitPath, data)
	write(evidencePath, append(append([]byte(nil), unsigned...), '\n'))
	for _, tc := range []struct {
		name, anchor, commit, want string
	}{
		{"missing external root", "", commitID, "EVIDENCE_PARLIA_OWNER_ARGUMENTS"},
		{"wrong canonical commit", anchor.Hex(), strings.Repeat("2", 64), "EVIDENCE_PARLIA_OWNER_COMMIT"},
		{"wrong external root", (common.Hash{2}).Hex(), commitID, "EVIDENCE_PARLIA_OWNER_SOURCE"},
		{"changed raw bytes", anchor.Hex(), commitID, "EVIDENCE_PARLIA_OWNER_DIGEST"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := verifyParliaOwner(unitPath, evidencePath, tc.anchor, tc.commit); err == nil || err.Error() != tc.want {
				t.Fatalf("got %v, want %s", err, tc.want)
			}
		})
	}
	write(evidencePath, unsigned)
	if _, err := verifyParliaOwner(unitPath, evidencePath, anchor.Hex(), commitID); err == nil || !strings.HasPrefix(err.Error(), "Parlia evidence window 0:") {
		t.Fatalf("digest-bound input with no signed headers: %v", err)
	}
}
