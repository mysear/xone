package service

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/observability"
	"xone/chain-parser-go/internal/rpc"
)

func TestExpiredProviderGateAndAutomaticRecovery(t *testing.T) {
	var ignored atomic.Bool
	var calls atomic.Int32
	client := providerFixture(t, &ignored, &calls)
	cfg := probeConfig()
	p, err := NewProviderRuntime(client, "evm:1", runtimeHash("a"), cfg)
	if err != nil {
		t.Fatal(err)
	}
	client.HTTP.Transport = &runtimeRPCTransport{upstream: client.HTTP.Transport,
		provider: p, ids: map[string]string{client.URLs[0]: client.Providers()[0].ID}}
	if err := p.Refresh(t.Context()); err != nil {
		t.Fatal(err)
	}
	// Expire an otherwise qualified observation without waiting for the TTL.
	p.mu.Lock()
	p.snapshot.Providers[0].CheckedAt = time.Now().Add(-time.Duration(cfg.MaxAgeMS+1) * time.Millisecond)
	p.mu.Unlock()
	before := calls.Load()
	params := []any{cfg.Account, map[string]any{"blockHash": runtimeHash("c"), "requireCanonical": true}}
	var code string
	err = client.Call(t.Context(), "eth_getCode", params, &code)
	if !errors.Is(err, ErrProviderGate) || rpc.Classify(err) != rpc.Transient || calls.Load() != before {
		t.Fatalf("expired provider: %v, upstream calls %d", err, calls.Load()-before)
	}
	fields := chainFailureFields(p.chain, err)
	if fields["error_code"] != "PROVIDER_CAPABILITY_NOT_READY" || len(fields) != 2 {
		t.Fatal(fields)
	}
	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	started := time.Now()
	done := make(chan struct{})
	go func() {
		defer close(done)
		p.Run(ctx)
	}()
	defer func() { cancel(); <-done }()
	for {
		if providers := p.Snapshot().Providers; len(providers) == 1 && providers[0].CheckedAt.After(started) && providerQualified(providers[0]) {
			break
		}
		if ctx.Err() != nil {
			t.Fatal("automatic provider refresh did not restore eligibility")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if err := client.Call(ctx, "eth_getCode", params, &code); err != nil || code != "0x" {
		t.Fatalf("read after automatic refresh: %q, %v", code, err)
	}
}

func TestChainSyncNetworkFailureLog(t *testing.T) {
	cfg := isolatedRPCConfig(t, false)
	gate := newIsolatedRPCGate(false)
	chain, _ := isolatedRPCChain(t, cfg.Config.Chains[0], 31406, "head", gate)
	cfg.Config.Chains = []config.Chain{chain}
	run := newIsolatedRPCRun(t, cfg, gate)
	s := run.s
	var out bytes.Buffer
	s.log.Close()
	s.log = observability.New(&out, "chain-parser-go", "owner", "r", "hash", config.Logging{Level: "info", Queue: 64, MaxBytes: 2048})
	if err := s.Start(run.ctx); err != nil {
		t.Fatal(err)
	}
	s.adapters[chain.Key].Client.HTTP.Transport = runtimeTestTransport(func(r *http.Request) (*http.Response, error) {
		return nil, fmt.Errorf("private-endpoint: %w", syscall.ECONNREFUSED)
	})
	s.Tick(run.ctx)
	s.Close()
	if strings.Contains(out.String(), "private-endpoint") {
		t.Fatal("transport error leaked into service log")
	}
	for _, line := range strings.Split(strings.TrimSpace(out.String()), "\n") {
		var row struct {
			Event  string
			Fields map[string]any
		}
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatal(err)
		}
		if row.Event == "chain_sync_failed" {
			if row.Fields["chain_key"] != chain.Key || row.Fields["error_code"] != "RPC_NETWORK" ||
				row.Fields["rpc_phase"] != "request" || row.Fields["rpc_reason"] != "connection_refused" {
				t.Fatal(row.Fields)
			}
			return
		}
	}
	t.Fatal("missing chain_sync_failed")
}

func TestRuntimeBatchEthCallCapabilityGate(t *testing.T) {
	var sent atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		sent.Add(1)
		var calls []struct{ ID int }
		if err := json.NewDecoder(r.Body).Decode(&calls); err != nil {
			t.Error(err)
			return
		}
		var replies []map[string]any
		for _, call := range calls {
			replies = append(replies, map[string]any{"jsonrpc": "2.0", "id": call.ID, "result": "0x12"})
		}
		if err := json.NewEncoder(w).Encode(replies); err != nil {
			t.Error(err)
		}
	}))
	defer server.Close()
	client := rpc.New([]string{server.URL}, time.Second, 1<<20)
	p, err := NewProviderRuntime(client, "evm:1", runtimeHash("a"), probeConfig())
	if err != nil {
		t.Fatal(err)
	}
	id := client.Providers()[0].ID
	client.HTTP.Transport = &runtimeRPCTransport{upstream: client.HTTP.Transport,
		provider: p, ids: map[string]string{server.URL: id}}
	params := make([][]any, rpc.MaxEthCallBatch)
	for i := range params {
		params[i] = []any{map[string]string{"data": "0x12"}, map[string]any{"blockHash": runtimeHash("c"), "requireCanonical": true}}
	}
	qualified := rpc.Capability{Status: rpc.Supported}
	p.snapshot.Providers = []ProviderRuntimeStatus{{ProviderID: id, Identity: qualified, Head: qualified,
		CurrentHashPinned: qualified, CurrentCodePinned: qualified, CurrentCallPinned: qualified,
		CheckedAt: time.Now().Add(-time.Hour)}}
	if _, err := client.BatchEthCall(t.Context(), params); !errors.Is(err, ErrProviderGate) || sent.Load() != 0 {
		t.Fatalf("stale batch: %v, sent %d", err, sent.Load())
	}
	p.snapshot.Providers[0].CheckedAt = time.Now()
	p.snapshot.Providers[0].CurrentCallPinned = rpc.Capability{}
	if _, err := client.BatchEthCall(t.Context(), params); !errors.Is(err, ErrProviderGate) || sent.Load() != 0 {
		t.Fatalf("unqualified batch: %v, sent %d", err, sent.Load())
	}
	p.snapshot.Providers[0].CurrentCallPinned = qualified
	for _, n := range []int{1, 2, rpc.MaxEthCallBatch} {
		result, err := client.BatchEthCall(t.Context(), params[:n])
		if err != nil || len(result) != n || result[n-1] != "0x12" {
			t.Fatalf("batch %d: %v, %v", n, result, err)
		}
	}
	if sent.Load() != 3 {
		t.Fatal(sent.Load())
	}
}

func TestRuntimeRPCMethodRejectsInvalidBatches(t *testing.T) {
	const call = `{"id":1,"jsonrpc":"2.0","method":"eth_call","params":[]}`
	var many []string
	for i := 1; i <= rpc.MaxEthCallBatch+1; i++ {
		many = append(many, strings.Replace(call, "1", fmt.Sprint(i), 1))
	}
	for _, raw := range []string{"[]", "[null]", "[" + call, "[" + call + "]{}",
		"[" + call + "," + call + "]", "[" + strings.Join(many, ",") + "]",
		"[" + call + "," + strings.Replace(many[1], "eth_call", "eth_getBalance", 1) + "]",
		"[" + strings.Replace(call, `"method"`, `"method":"eth_getBalance","method"`, 1) + "]",
		"[" + strings.Replace(call, "[]", "null", 1) + "]"} {
		if _, err := runtimeRPCMethod(strings.NewReader(raw), 1<<20); !errors.Is(err, ErrProviderGate) {
			t.Fatalf("accepted %q: %v", raw, err)
		}
	}
	if _, err := runtimeRPCMethod(io.LimitReader(strings.NewReader(call), int64(len(call))), len(call)-1); !errors.Is(err, ErrProviderGate) {
		t.Fatal("request with oversized body was not rejected")
	}
}
