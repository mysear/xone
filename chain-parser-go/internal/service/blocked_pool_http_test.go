package service

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/http/httputil"
	"net/url"
	"strings"
	"sync/atomic"
	"testing"

	"xone/chain-parser-go/internal/config"
)

func TestBaselineBlockedPoolSourceStatus(t *testing.T) {
	testBlockedPoolRecovery(t, false)
}

func TestBaselineBlockedPoolStartupIdentityRetry(t *testing.T) {
	testBlockedPoolRecovery(t, true)
}

func testBlockedPoolRecovery(t *testing.T, startup bool) {
	t.Helper()
	cfg := startupIsolationConfig(t)
	cfg.Token = "blocked-pool-test"
	chain, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "wrong-chain")
	node.broken.Store(startup)
	second := chain.Pools[0]
	second.ID = "0x" + strings.Repeat("4", 40)
	chain.Pools = append(chain.Pools, second)
	target, err := url.Parse(chain.RPCURLs[0])
	if err != nil {
		t.Fatal(err)
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	var failPool, failHead atomic.Bool
	const detail = "private-provider-detail"
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		var req struct {
			Method string
			Params []json.RawMessage
		}
		if err != nil || json.Unmarshal(body, &req) != nil || len(req.Params) == 0 && req.Method != "eth_chainId" {
			t.Error("invalid fixture RPC request")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		var call struct{ To string }
		blocked := failPool.Load() && req.Method == "eth_call" &&
			json.Unmarshal(req.Params[0], &call) == nil && call.To == second.ID
		if blocked || failHead.Load() && req.Method == "eth_getBlockByNumber" && string(req.Params[0]) == `"latest"` {
			http.Error(w, detail, http.StatusServiceUnavailable)
			return
		}
		r.Body = io.NopCloser(bytes.NewReader(body))
		proxy.ServeHTTP(w, r)
	}))
	t.Cleanup(server.Close)
	chain.RPCURLs = []string{server.URL}
	cfg.Config.Chains = []config.Chain{chain}
	if !startup {
		peer, _ := startupRPCChain(t, cfg.Config.Chains[0], 31338, "")
		cfg.Config.Chains = append(cfg.Config.Chains, peer)
	}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	handler := s.Handler()
	status := func(key string) map[string]string {
		t.Helper()
		req := httptest.NewRequest(http.MethodGet, "/internal/chains/"+key+"/source-status", nil)
		denied := httptest.NewRecorder()
		handler.ServeHTTP(denied, req)
		if denied.Code != http.StatusUnauthorized || strings.Contains(denied.Body.String(), second.ID) {
			t.Fatal("unauthenticated source status", denied.Code)
		}
		req.Header.Set("Authorization", "Bearer "+cfg.Token)
		response := httptest.NewRecorder()
		handler.ServeHTTP(response, req)
		var report struct {
			Recovery map[string]json.RawMessage `json:"recovery"`
		}
		if response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &report) != nil || report.Recovery == nil {
			t.Fatal("invalid recovery status", response.Code)
		}
		for _, secret := range []string{"127.0.0.1", detail, cfg.Token} {
			if strings.Contains(response.Body.String(), secret) {
				t.Fatal("source status leaked private data")
			}
		}
		var failure map[string]string
		if raw, ok := report.Recovery["last_failure"]; ok {
			if json.Unmarshal(raw, &failure) != nil || failure["error_code"] == "" {
				t.Fatal("invalid recovery failure")
			}
		}
		return failure
	}
	ctx := context.Background()
	store := s.stores[chain.Key]
	retry := func() error {
		if startup {
			return s.Start(ctx)
		}
		return s.reanchor(ctx, chain, false)
	}
	checkIdentityFailure := func() {
		t.Helper()
		node.broken.Store(true)
		reads := node.stateReads.Load()
		if err := retry(); err == nil || store.DurableRef().JournalSeq != 0 || node.stateReads.Load() != reads {
			t.Fatal("startup identity failure reached pool state or published", err)
		}
		if f := status(chain.Key); f["error_code"] != "RPC_IDENTITY_MISMATCH" || len(f) != 1 {
			t.Fatalf("startup identity diagnostic missing or inherited a pool: %v", f)
		}
		node.broken.Store(false)
	}
	if startup {
		checkIdentityFailure()
	}
	failPool.Store(true)
	if err := retry(); err == nil || node.stateReads.Load() != 3 || store.DurableRef().JournalSeq != 0 {
		t.Fatalf("second pool failure: err=%v completed calls=%d", err, node.stateReads.Load())
	}
	if f := status(chain.Key); f["error_code"] != "RPC_TRANSIENT" || f["pool_id"] != second.ID || f["protocol"] != second.Protocol {
		t.Fatalf("wrong blocking pool: %v", f)
	}
	if startup {
		checkIdentityFailure()
	} else if status(cfg.Config.Chains[1].Key) != nil {
		t.Fatal("pool failure crossed chains")
	}
	failPool.Store(false)
	failHead.Store(true)
	if err := retry(); err == nil || store.DurableRef().JournalSeq != 0 {
		t.Fatal("header failure published a baseline", err)
	}
	if f := status(chain.Key); f["error_code"] != "RPC_TRANSIENT" || f["pool_id"] != "" || f["protocol"] != "" {
		t.Fatalf("header failure inherited a pool: %v", f)
	}
	failHead.Store(false)
	if err := retry(); err != nil {
		t.Fatal(err)
	}
	after, ready := store.Current()
	if !ready || after.Reference.JournalSeq != 1 || len(after.Pools) != 2 || status(chain.Key) != nil {
		t.Fatal("successful recovery must clear the failure and publish both pools exactly once")
	}
}
