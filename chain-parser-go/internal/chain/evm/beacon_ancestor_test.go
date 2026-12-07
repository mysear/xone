package evm

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestBeaconAncestorMainnet(t *testing.T) {
	data, err := os.ReadFile("../../../test/fixtures/source/testdata/ethereum-mainnet/uniswap-v2-26355865-evidence.json")
	if err != nil {
		t.Fatal(err)
	}
	var capture struct {
		Block map[string]json.RawMessage
		Hash  string `json:"expected_block_hash"`
	}
	if err = json.Unmarshal(data, &capture); err != nil {
		t.Fatal(err)
	}
	// Reproduce the standard RPC hashes-only representation of the recorded block.
	var txs []struct{ Hash string }
	if err = json.Unmarshal(capture.Block["transactions"], &txs); err != nil {
		t.Fatal(err)
	}
	hashes := make([]string, len(txs))
	for i, tx := range txs {
		hashes[i] = tx.Hash
	}
	capture.Block["transactions"], _ = json.Marshal(hashes)
	for _, tc := range []struct {
		name, tag, want string
		requests        int32
		backup          bool
	}{
		{"valid", "0x1922899", "", 1, false},
		{"tampered-parent", "0x1922899", "BLOCK_INTEGRITY_HEADER_HASH", 1, false},
		{"tampered-primary", "0x1922899", "", 2, true},
		{"height", "0x1922898", "BLOCK_HEIGHT_MISMATCH", 1, false},
		{"moving-tag", "finalized", "INVALID_HEX_QUANTITY", 0, false},
		{"alias", "0x01922899", "INVALID_HEX_QUANTITY", 0, false},
		{"cancel", "0x1922899", "context canceled", 0, false},
		{"policy-disabled", "0x1922899", "BEACON_ANCESTRY_PROFILE", 0, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var count atomic.Int32
			reply := func(w http.ResponseWriter, r *http.Request, tamper bool) {
				count.Add(1)
				var q struct {
					Method string
					Params []json.RawMessage
				}
				if err := json.NewDecoder(r.Body).Decode(&q); err != nil || q.Method != "eth_getBlockByNumber" || len(q.Params) != 2 || string(q.Params[1]) != "false" || string(q.Params[0]) != `"`+tc.tag+`"` {
					t.Errorf("unexpected request: %+v (%v)", q, err)
					return
				}
				fields := make(map[string]json.RawMessage, len(capture.Block))
				for k, v := range capture.Block {
					fields[k] = v
				}
				if tamper {
					fields["parentHash"], _ = json.Marshal("0x" + strings.Repeat("0", 64))
				}
				json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1, "result": fields})
			}
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				reply(w, r, tc.name == "tampered-parent" || tc.backup)
			}))
			defer server.Close()
			urls := []string{server.URL}
			if tc.backup {
				backup := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
					reply(w, r, false)
				}))
				defer backup.Close()
				urls = append(urls, backup.URL)
			}
			chain := config.Chain{Key: "evm:1", BlockIntegrity: ChainNativeCommitmentsV2, BeaconFinality: &config.BeaconFinalityConfig{}}
			if tc.name == "policy-disabled" {
				chain.BeaconFinality = nil
			}
			reader := BeaconAncestorReader{Adapter: &Adapter{Chain: chain, Client: rpc.New(urls, time.Second, 1<<20)}}
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			if tc.name == "cancel" {
				cancel()
			}
			ref, err := reader.Header(ctx, tc.tag)
			if tc.want == "" {
				if err != nil || ref.Hash != capture.Hash || ref.Number != 26355865 || ref.ChainKey != "evm:1" {
					t.Fatalf("ref=%+v err=%v", ref, err)
				}
			} else if err == nil || err.Error() != tc.want {
				t.Fatalf("got %v, want %s", err, tc.want)
			}
			if count.Load() != tc.requests {
				t.Fatalf("RPC count %d", count.Load())
			}
		})
	}
}
