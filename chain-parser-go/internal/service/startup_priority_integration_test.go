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
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/trie"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

// Preserve the normal cold-start proof path. A single receipt creates two
// pairs. Only the second pair has matching current factory and code evidence.
func TestStartupPriorityColdAdmissionBeforePoolLimit(t *testing.T) {
	s, chain, snap := runtimeQueueFixtureWithSeed(t, false, nil)
	// Keep the initial capability evidence but stop the periodic probe
	// before replacing the fixture transport and its discovery limit.
	s.providerCancel()
	s.providerWG.Wait()
	s.cfg.Config.Startup.MaxTail = 2
	catalog := s.catalogRuntime[chain.Key]
	catalog.options.Config.MaxPools = 1
	chain.StartupPriority = &config.StartupPriority{RecentPools: []string{catalogAddr(20)}}
	proof := catalogHTTPProofFixture()
	proof.Header.Number = "0xb"
	proof.Header.Hash = runtimeHash("e")
	proof.Header.ParentHash = runtimeHash("c")
	proof.Header.Timestamp = fmt.Sprintf("0x%x", snap.Reference.Block.TimestampMS/1000+1)
	r := &proof.Receipts[0]
	r.BlockHash = proof.Header.Hash
	first, second := r.Logs[0], r.Logs[0]
	first.BlockHash, second.BlockHash = r.BlockHash, r.BlockHash
	first.Topics = []string{ingest.V2PairCreatedTopic, fmt.Sprintf("0x%064x", 3), fmt.Sprintf("0x%064x", 4)}
	first.Data = fmt.Sprintf("0x%064x%064x", 19, 1)
	second.Index = "0x1"
	second.Data = fmt.Sprintf("0x%064x%064x", 20, 2)
	r.Logs = []evm.Log{first, second}
	receipt := &types.Receipt{Status: 1, CumulativeGasUsed: 21000}
	for _, log := range r.Logs {
		item := &types.Log{Address: common.HexToAddress(log.Address), Data: common.FromHex(log.Data)}
		for _, topic := range log.Topics {
			item.Topics = append(item.Topics, common.HexToHash(topic))
		}
		receipt.Logs = append(receipt.Logs, item)
	}
	receipt.Bloom = types.CreateBloom(receipt)
	r.LogsBloom = "0x" + common.Bytes2Hex(receipt.Bloom[:])
	proof.Header.ReceiptsRoot = types.DeriveSha(types.Receipts{receipt}, trie.NewStackTrie(nil)).Hex()
	client := s.adapters[chain.Key].Client
	upstream := client.HTTP.Transport
	client.HTTP.Transport = runtimeTestTransport(func(req *http.Request) (*http.Response, error) {
		body, err := req.GetBody()
		if err != nil {
			return nil, err
		}
		defer body.Close()
		var q struct {
			ID     any
			Method string
			Params []json.RawMessage
		}
		if err := json.NewDecoder(body).Decode(&q); err != nil {
			return nil, err
		}
		var value any
		switch {
		case q.Method == "eth_getBlockByNumber" && string(q.Params[0]) == `"0xb"`:
			value = proof.Header
		case q.Method == "eth_getTransactionReceipt":
			value = r
		default:
			return upstream.RoundTrip(req)
		}
		data, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": q.ID, "result": value})
		if err != nil {
			return nil, err
		}
		return &http.Response{StatusCode: http.StatusOK, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(data)), Request: req}, nil
	})
	head, err := s.adapters[chain.Key].Header(t.Context(), "0xc")
	if err != nil {
		t.Fatal(err)
	}
	selection, err := s.prepareColdRuntimeScope(t.Context(), chain, head)
	if err != nil || selection == nil || len(selection.Frozen.Entries) != 1 {
		t.Fatalf("failed to admit priority pair: %v", err)
	}
	entry := selection.Frozen.Entries[0]
	if entry.Config.ID != catalogAddr(20) || entry.Admission.Candidate.LogIndex != 1 ||
		entry.Admission.Candidate.Height != head.Number-1 || entry.Admission.At.Hash != head.Hash {
		t.Fatalf("wrong provisional admission: %+v", entry.Admission)
	}
	if catalog.CatalogSnapshot(ingest.CatalogOnline).Ready {
		t.Fatal("priority hint published an uncommitted catalog")
	}
}

// Each fixture node has its own HTTP server and RPC counters. Give the
// block they witness a single timestamp even when startup crosses a second.
func priorityFixtureEndpoint(t *testing.T, endpoint, timestamp string) string {
	t.Helper()
	target, err := url.Parse(endpoint)
	if err != nil {
		t.Fatal(err)
	}
	proxy := httputil.NewSingleHostReverseProxy(target)
	proxy.ModifyResponse = func(response *http.Response) error {
		defer response.Body.Close()
		var reply map[string]any
		if err := json.NewDecoder(response.Body).Decode(&reply); err != nil {
			return err
		}
		if block, ok := reply["result"].(map[string]any); ok {
			block["timestamp"] = timestamp
		}
		body, err := json.Marshal(reply)
		if err != nil {
			return err
		}
		response.Body = io.NopCloser(bytes.NewReader(body))
		response.ContentLength = int64(len(body))
		response.Header.Set("Content-Length", strconv.Itoa(len(body)))
		return nil
	}
	server := httptest.NewServer(proxy)
	t.Cleanup(server.Close)
	return server.URL
}

func TestStartupPriorityOwnerScopeExpansionAndRestart(t *testing.T) {
	for _, enabled := range []bool{false, true} {
		t.Run(fmt.Sprintf("configured=%t", enabled), func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			cfg.Token = "priority-test"
			cfg.Config.Journal.TimeoutMS = 30000
			cfg.Config.History.Enabled = false
			chain, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			witness, witnessNode := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			timestamp := fmt.Sprintf("0x%x", time.Now().Unix())
			chain.RPCURLs = []string{
				priorityFixtureEndpoint(t, chain.RPCURLs[0], timestamp),
				priorityFixtureEndpoint(t, witness.RPCURLs[0], timestamp),
			}
			pool := chain.Pools[0]
			chain.Pools = nil
			var ids []string
			for i := 0; i < 35; i++ {
				pool.ID = catalogAddr(100 + i)
				chain.Pools = append(chain.Pools, pool)
				ids = append(ids, pool.ID)
			}
			unknown := catalogAddr(500)
			want := slices.Clone(ids[:32])
			if enabled {
				// A scheduling hint must never admit an unknown pool.
				chain.StartupPriority = &config.StartupPriority{RecentPools: []string{unknown, ids[34], ids[33]}}
				want[30], want[31] = ids[33], ids[34]
			}
			cfg.Config.Chains = []config.Chain{chain}
			start := func() *Service {
				t.Helper()
				owner, err := New(cfg)
				if err != nil {
					t.Fatal(err)
				}
				t.Cleanup(owner.Close)
				if err := owner.Start(context.Background()); err != nil {
					t.Fatal(err)
				}
				return owner
			}
			check := func(owner *Service, expected []string) domain.SnapshotRef {
				t.Helper()
				current, ready := owner.stores[chain.Key].Current()
				var got []string
				for _, p := range current.Pools {
					got = append(got, p.PoolID)
				}
				if !ready || !slices.Equal(got, expected) {
					t.Fatalf("ready=%t, published %v, want %v", ready, got, expected)
				}
				status := owner.scopeRecoveryStatus(chain.Key)
				if status["baseline_source"] != "CURRENT_CHAIN_STATE" || status["bounded_tail_bytes"] != uint64(0) ||
					status["baseline_age_ms"] != status["online_state_age_ms"] || status["online_generation"] != current.Reference.OnlineGeneration {
					t.Fatal("recovery metrics do not match the published scope", status)
				}
				return current.Reference
			}
			owner := start()
			before := check(owner, want)
			if node.stateReads.Load() != 32*3 {
				t.Fatalf("unexpected initial state calls: %d", node.stateReads.Load())
			}
			if !enabled {
				return
			}
			ensure := func(id string, auth bool, code int) {
				t.Helper()
				body, err := json.Marshal(poolScopeRequest{PoolIDs: []string{id}, ExpectedGeneration: before.OnlineGeneration})
				if err != nil {
					t.Fatal(err)
				}
				req := httptest.NewRequest(http.MethodPost, "/internal/chains/"+chain.Key+"/ensure-pool-scope", bytes.NewReader(body))
				if auth {
					req.Header.Set("Authorization", "Bearer "+cfg.Token)
				}
				rec := httptest.NewRecorder()
				owner.Handler().ServeHTTP(rec, req)
				if rec.Code != code {
					t.Fatalf("scope expansion returned %d, want %d: %s", rec.Code, code, rec.Body)
				}
			}
			ensure(ids[31], false, http.StatusUnauthorized)
			ensure(unknown, true, http.StatusNotFound)
			if check(owner, want) != before || node.stateReads.Load() != 32*3 {
				t.Fatal("rejected expansion changed the initial scope")
			}
			ensure(ids[31], true, http.StatusOK)
			expanded := slices.Insert(want, 30, ids[31])
			after := check(owner, expanded)
			if after.OnlineGeneration <= before.OnlineGeneration || after.ScopeHash == before.ScopeHash {
				t.Fatal("missing scope handoff")
			}
			ensure(ids[32], true, http.StatusConflict)
			owner.Close()
			reads := node.stateReads.Load()
			witnessReads := witnessNode.identityReads.Load()
			restarted := check(start(), expanded)
			if restarted.OnlineGeneration <= after.OnlineGeneration || restarted.ScopeHash != after.ScopeHash || node.stateReads.Load()-reads != 33*3 {
				t.Fatal("restart did not refresh the entire expanded scope")
			}
			if witnessNode.identityReads.Load() <= witnessReads || witnessNode.stateReads.Load() != 0 {
				t.Fatal("restart must retain a distinct confirmation endpoint")
			}
		})
	}
}
