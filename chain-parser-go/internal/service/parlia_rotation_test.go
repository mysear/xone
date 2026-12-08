package service

import (
	"context"
	"encoding/json"
	"testing"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/reducer"
)

func TestParliaRotationStartRequiresTheDurableCheckpoint(t *testing.T) {
	root, active, future := common.Hash{1}, common.Hash{2}, common.Hash{3}
	state := parliaAuthorityState{Version: 1, TrustRoot: root,
		Anchor: evm.ParliaBlock{Height: 2000, Hash: active}}
	for _, tc := range []struct {
		name    string
		state   parliaAuthorityState
		anchors []common.Hash
		start   int
		want    string
	}{
		{"first start from frozen root", parliaAuthorityState{}, []common.Hash{root, active}, 0, ""},
		{"untrusted initial checkpoint", parliaAuthorityState{}, []common.Hash{active, future}, 0, "PARLIA_ROTATION_ROOT"},
		{"skip retained history before checkpoint", state, []common.Hash{root, active, future}, 1, ""},
		{"reopen from compact checkpoint", state, []common.Hash{active, future}, 0, ""},
		{"rollback old index", state, []common.Hash{root}, 0, "PARLIA_ROTATION_CHECKPOINT_REQUIRED"},
		{"skip the durable checkpoint", state, []common.Hash{root, future}, 0, "PARLIA_ROTATION_CHECKPOINT_REQUIRED"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var windows []evm.ParliaRotationWindow
			for _, anchor := range tc.anchors {
				windows = append(windows, evm.ParliaRotationWindow{AnchorHash: anchor})
			}
			start, err := parliaRotationStart(windows, root, tc.state)
			if tc.want == "" && (err != nil || start != tc.start) || tc.want != "" && (err == nil || err.Error() != tc.want) {
				t.Fatalf("start=%d err=%v want %d %q", start, err, tc.start, tc.want)
			}
		})
	}
}

func TestParliaRotationKeepsTheTrustRootAndModeAcrossRestart(t *testing.T) {
	path := t.TempDir()
	store, err := reducer.Open(path, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	root, anchor, finalized, parent := common.Hash{1}, common.Hash{2}, common.Hash{3}, common.Hash{4}
	verified := parliaAuthorityState{
		Version: 1, TrustRoot: root, Anchor: evm.ParliaBlock{Height: 2000, Hash: anchor},
		Finalized: domain.BlockRef{ChainKey: "evm:56", Number: 3111, Hash: finalized.Hex(), ParentHash: parent.Hex(), TimestampMS: 1800000000000},
	}
	raw, err := json.Marshal(verified)
	if err != nil {
		t.Fatal(err)
	}
	if err = store.WriteParliaFinalityState(nil, raw); err != nil {
		t.Fatal(err)
	}
	if err = store.Close(); err != nil {
		t.Fatal(err)
	}
	store, err = reducer.Open(path, "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	state, err := store.ReadParliaFinalityState()
	if err != nil {
		t.Fatal(err)
	}
	if decoded, err := readParliaAuthority(state, root); err != nil || decoded != verified {
		t.Fatalf("reopened state=%+v err=%v", decoded, err)
	}
	if _, err := readParliaAuthority(state, common.Hash{9}); err == nil || err.Error() != "PARLIA_TRUST_ROOT_CHANGED" {
		t.Fatalf("changed root: %v", err)
	}
	if err := store.WriteParliaFinalityState(nil, raw); err == nil || err.Error() != "PARLIA_AUTHORITY_STATE_CHANGED" {
		t.Fatalf("stale store checkpoint: %v", err)
	}
	svc := &Service{stores: map[string]*reducer.Store{"evm:56": store}}
	for _, policy := range []*config.ParliaFinalityConfig{nil, {AnchorHash: root.Hex(), ProofFile: "state.ndjson"}} {
		if _, _, err := svc.parliaContext(context.Background(), config.Chain{Key: "evm:56", ParliaFinality: policy}); err == nil || err.Error() != "PARLIA_ROTATION_CONFIG_REQUIRED" {
			t.Fatalf("removed rotation config: %v", err)
		}
	}
}
