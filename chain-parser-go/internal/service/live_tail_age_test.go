package service

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"slices"
	"strconv"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/domain"
)

func TestLiveTailAgeUsesPinnedHeadersBeforeCompleteReads(t *testing.T) {
	for _, mode := range []string{"expired", "fresh", "conflicting-parent"} {
		t.Run(mode, func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			cfg.Config.Startup.MaxTail = 2
			cfg.Config.Startup.MaxAge = 600_000
			cfg.Config.History.Enabled = false
			ch, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			ch.MaxStateAgeMS = new(uint64(60_000))
			target, err := url.Parse(ch.RPCURLs[0])
			if err != nil {
				t.Fatal(err)
			}
			// Two confirmation endpoints agree on the fixed blocks. Only the
			// first latest observation sees 102, so re-reading latest cannot
			// accidentally pass the pinned recovery check.
			now := time.Now().Unix()
			var middleReads atomic.Int64
			proxy := httputil.NewSingleHostReverseProxy(target)
			proxy.ModifyResponse = func(resp *http.Response) error {
				defer resp.Body.Close()
				var reply map[string]any
				if err := json.NewDecoder(resp.Body).Decode(&reply); err != nil {
					return err
				}
				if block, ok := reply["result"].(map[string]any); ok {
					ts := now
					switch block["number"] {
					case "0x64":
						ts -= 180
					case "0x65":
						reads := middleReads.Add(1)
						ts -= 120
						switch mode {
						case "fresh":
							ts = now - 10
						case "conflicting-parent":
							block["hash"] = fmt.Sprintf("0x%064x", 999)
						case "expired":
							// The ancestry probe succeeds, but a subsequent
							// complete read of this block is unavailable.
							if reads > 1 {
								delete(reply, "result")
								reply["error"] = map[string]any{"code": -32000, "message": "historical block unavailable"}
							}
						}
					}
					block["timestamp"] = fmt.Sprintf("0x%x", ts)
					block["receiptsRoot"] = "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
				}
				raw, err := json.Marshal(reply)
				if err != nil {
					return err
				}
				resp.Body = io.NopCloser(bytes.NewReader(raw))
				resp.ContentLength = int64(len(raw))
				resp.Header.Set("Content-Length", strconv.Itoa(len(raw)))
				return nil
			}
			primary, witness := httptest.NewServer(proxy), httptest.NewServer(proxy)
			t.Cleanup(primary.Close)
			t.Cleanup(witness.Close)
			ch.RPCURLs = []string{primary.URL, witness.URL}
			cfg.Config.Chains[0] = ch
			s, err := New(cfg)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(s.Close)
			ctx := context.Background()
			// Model elapsed time without sleeping or weakening the live clock.
			adapter := s.adapters[ch.Key]
			if err := adapter.Client.VerifyEVM(ctx, ch.Key, ch.Genesis); err != nil {
				t.Fatal(err)
			}
			block, pools, err := adapter.ReadState(ctx, "0x64", false)
			if err != nil {
				t.Fatal(err)
			}
			before, err := domain.NewCurrentStateBaseline(block, pools, ch.Owner, ch.Assignment, 0)
			if err != nil {
				t.Fatal(err)
			}
			before.Reference.WriterEpoch, before.Reference.OnlineGeneration, before.Reference.JournalSeq = 1, 1, 1
			store := s.stores[ch.Key]
			if err = store.InstallBaseline(before); err != nil {
				t.Fatal(err)
			}
			node.nextLatest.Store(102)
			err = s.syncChain(ctx, ch)
			after, ready := store.Current()
			attempts := s.scopeRecoveryStatus(ch.Key)["expired_tail_reanchor_attempts"]
			if mode == "conflicting-parent" {
				if err == nil || store.DurableRef() != before.Reference || attempts != uint64(0) {
					t.Fatalf("unverified tail triggered reanchor: %v, ref=%+v attempts=%v", err, store.DurableRef(), attempts)
				}
				return
			}
			if err != nil || !ready || after.Reference.Block.Number != 102 || after.Reference.CanonicalEpoch != before.Reference.CanonicalEpoch {
				t.Fatalf("failed to reach observed head: %v, ready=%v ref=%+v", err, ready, after.Reference)
			}
			records, err := store.Records(before.Reference.JournalSeq, 10)
			if err != nil || len(records) != 2 {
				t.Fatalf("unexpected publication count %d: %v", len(records), err)
			}
			if mode == "fresh" {
				if attempts != uint64(0) || middleReads.Load() <= 1 || records[0].Kind != "BLOCK_COMMIT" || records[1].Kind != "BLOCK_COMMIT" ||
					after.Reference.OnlineGeneration != 1 || !slices.Equal(after.HistoryGaps, before.HistoryGaps) {
					t.Fatalf("fresh tail skipped: attempts=%v middle=%d ref=%+v gaps=%v", attempts, middleReads.Load(), after.Reference, after.HistoryGaps)
				}
				return
			}
			want := append(slices.Clone(before.HistoryGaps), domain.Gap{From: 101, To: 101, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"})
			if attempts != uint64(1) || middleReads.Load() != 1 || records[0].Kind != "ONLINE_SCOPE_REVOKED" || records[1].Kind != "ONLINE_BASELINE_COMMIT" ||
				after.Reference.OnlineGeneration != 2 || !slices.Equal(after.HistoryGaps, want) {
				t.Fatalf("expired tail recovery: attempts=%v middle=%d ref=%+v gaps=%v", attempts, middleReads.Load(), after.Reference, after.HistoryGaps)
			}
		})
	}
}
