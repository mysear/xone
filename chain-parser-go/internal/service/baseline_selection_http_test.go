package service

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"slices"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
)

// Both endpoints serve the same block bytes and timestamp. Vary only pool
// reads, so ranking by identity probes or header latency cannot pass.
type selectionEndpoint struct {
	calls atomic.Int64
	fail  atomic.Bool
	stall <-chan struct{}
}

func (e *selectionEndpoint) serve(t *testing.T, upstream string, delay time.Duration) string {
	t.Helper()
	target, err := url.Parse(upstream)
	if err != nil {
		t.Fatal(err)
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		var req struct{ Method string }
		if err != nil || json.Unmarshal(body, &req) != nil {
			t.Error("invalid selection RPC request")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		if req.Method == "eth_call" {
			e.calls.Add(1)
			if e.stall != nil {
				select {
				case <-r.Context().Done():
				case <-e.stall:
				}
				return
			}
			if e.fail.Load() {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			time.Sleep(delay)
		}
		r.Body = io.NopCloser(bytes.NewReader(body))
		proxy.ServeHTTP(w, r)
	}))
	t.Cleanup(server.Close)
	return server.URL
}

func TestBaselineRPCSelectionTimedOutFirstReadPromotesHealthyPeer(t *testing.T) {
	cfg := startupIsolationConfig(t)
	cfg.Config.Journal.TimeoutMS = 15000
	ms := uint64(4000)
	chain, _ := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
	release := make(chan struct{})
	defer close(release)
	stalled := selectionEndpoint{stall: release}
	var healthy selectionEndpoint
	chain.RPCURLs = []string{stalled.serve(t, chain.RPCURLs[0], 0), healthy.serve(t, chain.RPCURLs[0], 0)}
	chain.BaselineAttemptBudgetMS = &ms
	cfg.Config.Chains = []config.Chain{chain}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	ctx := context.Background()
	if err := s.Start(ctx); !errors.Is(err, errBaselineAttemptBudget) {
		t.Fatalf("stalled pool read: %v", err)
	}
	store := s.stores[chain.Key]
	blocked := stalled.calls.Load()
	if _, ready := store.Current(); ready || store.DurableRef().JournalSeq != 0 || blocked == 0 || healthy.calls.Load() != 0 {
		t.Fatal("expected only a stalled read and no publication", blocked, healthy.calls.Load())
	}
	req := httptest.NewRequest(http.MethodGet, "/internal/chains/"+chain.Key+"/status", nil)
	req.Header.Set("Authorization", "Bearer "+cfg.Token)
	resp := httptest.NewRecorder()
	s.Handler().ServeHTTP(resp, req)
	var status struct {
		Selection selectionHTTPReport `json:"baseline_rpc_selection"`
	}
	if resp.Code != http.StatusOK || json.Unmarshal(resp.Body.Bytes(), &status) != nil || len(status.Selection.Providers) != 2 {
		t.Fatal("missing timeout status", resp.Code)
	}
	a, b := status.Selection.Providers[0], status.Selection.Providers[1]
	if status.Selection.Last != "" || a.Failed != 1 || !a.Cooling || a.Success != 0 || b.Failed != 0 || b.Cooling || b.Success != 0 {
		t.Fatalf("timeout attributed to the wrong source: %+v", status.Selection)
	}
	// Leave the first endpoint blocked. The retry has the same budget and
	// must select the other peer before another pool read can consume it.
	if err := s.Start(ctx); err != nil {
		t.Fatal("healthy peer was not promoted on retry", err)
	}
	if _, ready := store.Current(); !ready || store.DurableRef().JournalSeq != 1 || stalled.calls.Load() != blocked || healthy.calls.Load() == 0 {
		t.Fatal("retry did not publish exactly one healthy baseline", stalled.calls.Load(), healthy.calls.Load())
	}
}

type selectionHTTPReport struct {
	Last      string `json:"last_selected_id"`
	Mixed     int    `json:"mixed_reads"`
	Providers []struct {
		ID       string `json:"provider_id"`
		Success  int    `json:"successful_reads"`
		Failed   int    `json:"failed_reads"`
		Estimate int64  `json:"estimated_us"`
		Cooling  bool   `json:"cooling"`
	} `json:"providers"`
}

func TestBaselineRPCSelectionQualifiedReadsAndFallback(t *testing.T) {
	cfg := startupIsolationConfig(t)
	// History independently verifies both RPCs on the same fixture once its
	// scheduler admits backfill. Count only startup and online baseline reads.
	cfg.Config.History.Enabled = false
	cfg.Token = "selection-test"
	cfg.Config.Journal.TimeoutMS = 15000
	ms := uint64(10000)
	var slow, fast, original, unused selectionEndpoint
	chain, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
	chain.RPCURLs = []string{slow.serve(t, chain.RPCURLs[0], 180*time.Millisecond), fast.serve(t, chain.RPCURLs[0], 0)}
	chain.BaselineAttemptBudgetMS = &ms
	peer, _ := startupRPCChain(t, chain, 31338, "")
	backup, _ := startupRPCChain(t, chain, 31338, "")
	peer.RPCURLs = append(peer.RPCURLs, backup.RPCURLs...)
	control, first := startupRPCChain(t, chain, 31339, "")
	control.RPCURLs = []string{original.serve(t, control.RPCURLs[0], 180*time.Millisecond), unused.serve(t, control.RPCURLs[0], 0)}
	control.BaselineAttemptBudgetMS = nil
	cfg.Config.Chains = []config.Chain{chain, peer, control}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	ctx := context.Background()
	if err := s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	// Start returns on the first healthy chain. Wait for each initial
	// publication and for its actor to finish recording the sample before
	// counting calls or starting any manual reanchor.
	deadline := time.Now().Add(15 * time.Second)
	for _, ch := range cfg.Config.Chains {
		lock := s.chainLock(ch.Key)
		for {
			if lock.TryLock() {
				current, ready := s.stores[ch.Key].Current()
				lock.Unlock()
				if ready && current.Reference.Block.Number == 100 && current.Reference.JournalSeq == 1 {
					break
				}
			}
			if time.Now().After(deadline) {
				t.Fatal(ch.Key, "initial actor did not publish its first baseline")
			}
			time.Sleep(5 * time.Millisecond)
		}
	}
	handler := s.Handler()
	status := func(ch config.Chain) *selectionHTTPReport {
		t.Helper()
		req := httptest.NewRequest(http.MethodGet, "/internal/chains/"+ch.Key+"/status", nil)
		denied := httptest.NewRecorder()
		handler.ServeHTTP(denied, req)
		if denied.Code != http.StatusUnauthorized {
			t.Fatal("public selection status", denied.Code)
		}
		req.Header.Set("Authorization", "Bearer "+cfg.Token)
		resp := httptest.NewRecorder()
		handler.ServeHTTP(resp, req)
		var report struct {
			Ready     bool                 `json:"ready"`
			Selection *selectionHTTPReport `json:"baseline_rpc_selection"`
		}
		if resp.Code != http.StatusOK || json.Unmarshal(resp.Body.Bytes(), &report) != nil ||
			!report.Ready || bytes.Contains(resp.Body.Bytes(), []byte("127.0.0.1")) {
			t.Fatalf("%s invalid chain status %d", ch.Key, resp.Code)
		}
		if ch.BaselineAttemptBudgetMS != nil && (report.Selection == nil || len(report.Selection.Providers) != 2) {
			t.Fatalf("%s missing selection: %+v", ch.Key, report.Selection)
		}
		return report.Selection
	}
	slowCalls := slow.calls.Load()
	if slowCalls == 0 || fast.calls.Load() != 0 || original.calls.Load() == 0 {
		t.Fatal("cold start did not use the first configured source")
	}
	for height := uint64(101); height <= 103; height++ {
		node.nextLatest.Store(height)
		first.nextLatest.Store(height)
		for _, ch := range []config.Chain{chain, control} {
			if err := s.reanchor(ctx, ch, false); err != nil {
				t.Fatal(ch.Key, height, err)
			}
			if got := s.stores[ch.Key].DurableRef().Block.Number; got != height {
				t.Fatalf("%s committed %d, want %d", ch.Key, got, height)
			}
		}
	}
	if status(control) != nil || unused.calls.Load() != 0 || original.calls.Load() != slowCalls*4 {
		t.Fatal("unconfigured chain changed selection")
	}
	// Both providers are verified at startup and again for every baseline.
	if node.identityReads.Load() != 2*(1+4) || slow.calls.Load() != slowCalls || fast.calls.Load() != 3*slowCalls {
		t.Fatal("unexpected identity or state calls", node.identityReads.Load(), slow.calls.Load(), fast.calls.Load())
	}
	client := s.adapters[chain.Key].Client
	ids := client.Providers()
	got := status(chain)
	a, b := got.Providers[0], got.Providers[1]
	if !slices.Equal(client.URLs, chain.RPCURLs) || a.ID != ids[0].ID || b.ID != ids[1].ID ||
		got.Last != b.ID || a.Success != 1 || b.Success != 3 || a.Estimate <= b.Estimate || b.Estimate <= 0 {
		t.Fatalf("qualified selection %+v", got)
	}
	// The fast source provides a valid header but the slow peer must
	// supply pool state. A mixed read cannot teach either endpoint's cost.
	fast.fail.Store(true)
	node.nextLatest.Store(104)
	if err := s.reanchor(ctx, chain, false); err != nil {
		t.Fatal(err)
	}
	mixed := status(chain)
	x, y := mixed.Providers[0], mixed.Providers[1]
	if s.stores[chain.Key].DurableRef().Block.Number != 104 || mixed.Mixed != 1 || mixed.Last != b.ID ||
		x.Success != a.Success || y.Success != b.Success || x.Estimate != a.Estimate || y.Estimate != b.Estimate ||
		y.Failed != 1 || !y.Cooling || slow.calls.Load() <= slowCalls {
		t.Fatalf("mixed read polluted samples %+v", mixed)
	}
	fast.fail.Store(false)
	prior := fast.calls.Load()
	node.nextLatest.Store(105)
	if err := s.reanchor(ctx, chain, false); err != nil {
		t.Fatal(err)
	}
	if next := status(chain); next.Last != a.ID || next.Providers[0].Success != 2 || fast.calls.Load() != prior {
		t.Fatalf("failed source not cooled %+v", next)
	}
	if isolated := status(peer); isolated.Providers[0].Success != 1 || isolated.Providers[1].Success != 0 || isolated.Mixed != 0 {
		t.Fatalf("other chain learned from these reads %+v", isolated)
	}
}
