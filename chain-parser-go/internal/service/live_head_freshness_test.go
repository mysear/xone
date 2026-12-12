package service

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestQuoteHeadUsesIndependentLatestAndRequiresActiveOwner(t *testing.T) {
	cfg := startupIsolationConfig(t)
	cfg.Token = "quote-head-fixture"
	ch, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
	ch.Confirmation = "finalized"
	cfg.Config.Chains[0] = ch
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err = s.Start(context.Background()); err != nil {
		t.Fatal(err)
	}
	store := s.stores[ch.Key]
	bank, ready := store.CurrentReference()
	if !ready {
		t.Fatal("missing baseline")
	}
	read := func(token string) *httptest.ResponseRecorder {
		request := httptest.NewRequest("GET", "/internal/chains/"+ch.Key+"/quote-head", nil)
		request.Header.Set("Authorization", "Bearer "+token)
		response := httptest.NewRecorder()
		s.Handler().ServeHTTP(response, request)
		return response
	}
	node.nextLatest.Store(bank.Block.Number + 3)
	if response := read("wrong-token"); response.Code != http.StatusUnauthorized {
		t.Fatal(response.Code, response.Body.String())
	}
	response := read(cfg.Token)
	var observation quoteHeadObservation
	if response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &observation) != nil ||
		observation.SnapshotRef != bank || observation.ObservedHead.Number != bank.Block.Number+3 ||
		observation.ObservedAtMS < observation.ObservedHead.TimestampMS {
		t.Fatal(response.Code, response.Body.String())
	}
	node.nextLatest.Store(bank.Block.Number - 1)
	if response := read(cfg.Token); response.Code != http.StatusServiceUnavailable {
		t.Fatal(response.Code, response.Body.String())
	}
	if after, ready := store.CurrentReference(); !ready || after != bank {
		t.Fatal(after, ready)
	}
	store.Suspend()
	if response := read(cfg.Token); response.Code != http.StatusServiceUnavailable {
		t.Fatal(response.Code, response.Body.String())
	}
}

func TestLaggingHeadPreservesConfirmedOwner(t *testing.T) {
	for _, tag := range []string{"latest", "finalized"} {
		t.Run(tag, func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			ch, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			ch.Confirmation = tag
			cfg.Config.Chains[0] = ch
			s, err := New(cfg)
			if err != nil {
				t.Fatal(err)
			}
			defer s.Close()
			ctx := context.Background()
			if err = s.Start(ctx); err != nil {
				t.Fatal(err)
			}
			before, ready := s.stores[ch.Key].Current()
			if !ready {
				t.Fatal("missing baseline")
			}
			stateReads := node.stateReads.Load()
			if tag == "finalized" {
				node.nextFinalized.Store(before.Reference.Block.Number - 1)
			} else {
				node.nextLatest.Store(before.Reference.Block.Number - 1)
			}
			s.Tick(ctx)
			after, ready := s.stores[ch.Key].Current()
			if !ready || before.Reference != after.Reference || node.stateReads.Load() != stateReads {
				t.Fatalf("lagging head changed scope, reference or pool reads: ready=%v reference=%+v reads=%d", ready, after.Reference, node.stateReads.Load()-stateReads)
			}
			records, err := s.stores[ch.Key].Records(before.Reference.JournalSeq, 10)
			if err != nil || len(records) != 0 {
				t.Fatal("lagging head published records", records, err)
			}
		})
	}
}

func TestFinalizedCatchupReanchorsAtObservedHeight(t *testing.T) {
	cfg := startupIsolationConfig(t)
	ch, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
	witness, _ := startupRPCChain(t, ch, 31337, "")
	ch.RPCURLs = append(ch.RPCURLs, witness.RPCURLs...)
	ch.Confirmation = "finalized"
	cfg.Config.Chains[0] = ch
	cfg.Config.Startup.MaxTail = 5
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	ctx := context.Background()
	if err = s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	before, ready := s.stores[ch.Key].Current()
	if !ready {
		t.Fatal("missing baseline")
	}
	// A single newer finalized observation is followed by an older tag reply.
	observed := before.Reference.Block.Number + cfg.Config.Startup.MaxTail + 1
	node.nextFinalized.Store(observed)
	if err := s.syncChain(ctx, ch); err != nil {
		t.Fatal(err)
	}
	after, ready := s.stores[ch.Key].Current()
	if !ready || after.Reference.Block.Number != observed || after.Reference.OnlineGeneration != before.Reference.OnlineGeneration+1 || after.Reference.CanonicalEpoch != before.Reference.CanonicalEpoch {
		t.Fatalf("reanchor missed the observed finalized block: ready=%v reference=%+v", ready, after.Reference)
	}
	gap := domain.Gap{From: before.Reference.Block.Number + 1, To: observed - 1, Reason: "HEAD_FIRST_HISTORY_DECOUPLED"}
	if len(after.HistoryGaps) != len(before.HistoryGaps)+1 || after.HistoryGaps[len(after.HistoryGaps)-1] != gap {
		t.Fatal("reanchor lost skipped history range", after.HistoryGaps)
	}
}

func TestLiveHeadFreshnessRejectsBeforePoolReadsAndRevokesScope(t *testing.T) {
	for _, mode := range []string{"future", "stale", "chain-stale"} {
		t.Run(mode, func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			ch, _ := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			cfg.Config.Startup.MaxAge = 60_000
			if mode == "chain-stale" {
				cfg.Config.Startup.MaxAge = 600_000
				ch.MaxStateAgeMS = new(uint64(60_000))
			}
			cfg.Config.Chains[0] = ch
			s, err := New(cfg)
			if err != nil {
				t.Fatal(err)
			}
			defer s.Close()
			if err = s.Start(context.Background()); err != nil {
				t.Fatal(err)
			}
			original, ready := s.stores[ch.Key].Current()
			if !ready {
				t.Fatal("missing baseline")
			}
			timestamp := time.Now().Unix() + 60
			expected := "BASELINE_FUTURE_TIMESTAMP"
			if mode != "future" {
				timestamp = time.Now().Unix() - 120
				expected = "BASELINE_TOO_OLD"
			}
			var poolReads atomic.Int64
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var q struct {
					ID     json.RawMessage `json:"id"`
					Method string          `json:"method"`
				}
				if err := json.NewDecoder(r.Body).Decode(&q); err != nil {
					t.Error(err)
					return
				}
				response := map[string]any{"jsonrpc": "2.0", "id": q.ID}
				if q.Method == "eth_getBlockByNumber" {
					response["result"] = map[string]any{"number": fmt.Sprintf("0x%x", original.Reference.Block.Number+1), "hash": "0x" + strings.Repeat("a", 64), "parentHash": original.Reference.Block.Hash, "timestamp": fmt.Sprintf("0x%x", timestamp), "transactions": []string{}, "receiptsRoot": "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"}
				} else {
					poolReads.Add(1)
					response["error"] = map[string]any{"code": -32000, "message": "pool reads must not begin for an invalid head clock"}
				}
				json.NewEncoder(w).Encode(response)
			}))
			defer server.Close()
			if s.adapters[ch.Key].OnlineMaxAgeMS != 60_000 {
				t.Fatal("adapter did not inherit the effective chain age")
			}
			s.adapters[ch.Key] = &evm.Adapter{Client: rpc.New([]string{server.URL}, time.Second, 1<<20), Chain: ch, OnlineMaxAgeMS: s.adapters[ch.Key].OnlineMaxAgeMS}
			if err = s.syncChain(context.Background(), ch); err == nil || err.Error() != expected {
				t.Fatalf("bad live clock admitted or checked too late: %v, poolReads=%d", err, poolReads.Load())
			}
			if poolReads.Load() != 0 {
				t.Fatal("invalid head reached pool reads", poolReads.Load())
			}
			after, ready := s.stores[ch.Key].Current()
			if !ready || after.Reference != original.Reference {
				t.Fatal("failed clock advanced state", after.Reference)
			}
			s.Tick(context.Background())
			if _, ready = s.stores[ch.Key].Current(); ready {
				t.Fatal("invalid live head did not withdraw scope")
			}
			records, err := s.stores[ch.Key].Records(original.Reference.JournalSeq, 10)
			if err != nil || len(records) != 1 || records[0].Kind != "ONLINE_SCOPE_REVOKED" {
				t.Fatal("remote scope not revoked", records, err)
			}
		})
	}
}
