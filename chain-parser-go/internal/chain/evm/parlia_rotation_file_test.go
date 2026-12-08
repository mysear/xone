package evm

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
)

func TestParliaRotationIndexPinsPredecessorsAndKeepsTheTipRefreshable(t *testing.T) {
	path := filepath.Join(t.TempDir(), "rotation.json")
	root, next := (common.Hash{1}).Hex(), (common.Hash{2}).Hex()
	saved := strings.Repeat("ab", 32)
	index := func(older, digest string) string {
		return fmt.Sprintf(`{"version":1,"windows":[{"anchor_hash":%q,"proof_file":%q,"sha256":%q},{"anchor_hash":%q,"proof_file":"tip.ndjson"}]}`, root, older, digest, next)
	}
	for _, tc := range []struct {
		name string
		raw  string
		want string
	}{
		{"frozen old and mutable new", index("old.ndjson", saved), ""},
		{"missing predecessor digest", index("old.ndjson", ""), "PARLIA_ROTATION_PROOF_DIGEST"},
		{"path escapes index directory", index("../old.ndjson", saved), "PARLIA_ROTATION_FILE_LAYOUT"},
		{"proof files alias", index("tip.ndjson", saved), "PARLIA_ROTATION_FILE_LAYOUT"},
		{"trailing JSON", index("old.ndjson", saved) + "{}", "PARLIA_ROTATION_FILE_LAYOUT"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.WriteFile(path, []byte(tc.raw), 0600); err != nil {
				t.Fatal(err)
			}
			windows, err := ReadParliaRotationFile(path)
			if tc.want != "" {
				if err == nil || err.Error() != tc.want {
					t.Fatalf("err=%v want %s", err, tc.want)
				}
				return
			}
			if err != nil || len(windows) != 2 || windows[0].SHA256 != saved || windows[1].SHA256 != "" ||
				windows[1].ProofFile != filepath.Join(filepath.Dir(path), "tip.ndjson") {
				t.Fatalf("windows=%+v err=%v", windows, err)
			}
		})
	}
}
