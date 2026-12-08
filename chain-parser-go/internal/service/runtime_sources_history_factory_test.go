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
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

func TestHistoricalFactoryUsesItsOwnerArchiveWithoutRawMaintenance(t *testing.T) {
	ctx := t.Context()
	limits := ingest.ArchiveLimits{MaxBytes: 1 << 20, MaxRecords: 8, MaxRecordBytes: 4096}
	open := func() *ingest.Archive {
		t.Helper()
		archive, err := ingest.OpenArchive(t.TempDir(), limits)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { archive.Close() })
		return archive
	}
	archive := open()
	const chain = "evm:8453"
	catalog := &CatalogRuntime{options: CatalogRuntimeOptions{Chain: config.Chain{Key: chain}, Archive: archive}}
	s := &Service{}
	owner := ingest.Owner{Chain: chain, Height: 48157126, Hash: runtimeHash("a"), ProviderID: historicalFactoryProvider}
	proof := []byte(`{"test":"historical proof acquisition"}`)
	if err := s.withHistoricalFactoryRaw(ctx, catalog, owner, proof, func(ref ingest.RawRef) error {
		got, err := archive.Read(ref)
		if err != nil || string(got) != string(proof) || ref.Owner != owner {
			t.Fatalf("owner archive proof = %q, ref = %+v, error = %v", got, ref, err)
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	unexpected := func(ingest.RawRef) error {
		t.Fatal("foreign ownership reached the admission callback")
		return nil
	}
	foreign := owner
	foreign.Chain = "evm:1"
	if err := s.withHistoricalFactoryRaw(ctx, catalog, foreign, proof, unexpected); !errors.Is(err, ingest.ErrOwnership) {
		t.Fatalf("accepted another chain's proof: %v", err)
	}
	s.rawMaintenance = &RawMaintenance{cfg: config.RawMaintenanceConfig{MaxRawBytes: 4096}, chains: map[string]*rawChainMaintenance{
		chain: {recorder: newRawRecorder(chain, open())},
	}}
	if err := s.withHistoricalFactoryRaw(ctx, catalog, owner, proof, unexpected); !errors.Is(err, ingest.ErrOwnership) {
		t.Fatalf("accepted another archive's proof: %v", err)
	}
}

func TestHistoricalFactoryRequiresDistinctHistorySources(t *testing.T) {
	chain := config.Chain{
		Key: "evm:8453", Confirmation: "finalized", BlockIntegrity: evm.ChainNativeCommitmentsV2,
		DynamicCatalog: &config.DynamicCatalogConfig{Sources: []config.FactoryDeployment{{Version: ingest.SlipstreamFactory}}},
	}
	for _, tc := range []struct {
		name    string
		urls    []string
		enabled bool
	}{
		{"same host", []string{"https://archive.example/a", "https://archive.example./b"}, false},
		{"distinct hosts", []string{"https://archive-a.example/rpc", "https://archive-b.example/rpc"}, true},
		{"three hosts", []string{"https://archive-a.example/rpc", "https://archive-b.example/rpc", "https://archive-c.example/rpc"}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			history := config.History{Enabled: true, MaxShare: .15, EVMRPCURLs: map[string][]string{chain.Key: tc.urls}}
			client, err := historicalFactoryClient(history, chain, time.Second, 1<<20)
			if err != nil || (client != nil) != tc.enabled {
				t.Fatalf("historical factory client = %v, error = %v", client != nil, err)
			}
			if client != nil {
				defer client.HTTP.CloseIdleConnections()
				if count, _ := client.ProviderClients(); count != len(tc.urls) {
					t.Fatalf("configured history sources = %d, want %d", count, len(tc.urls))
				}
			}
		})
	}
}

func TestHistoricalFactoryQualifiedSourcesFallbackOnAvailabilityOnly(t *testing.T) {
	ctx := t.Context()
	const factory = "0xca143ce32fe78f1f7019d7d551a6402fc5350c73"
	const factoryCode = "0x6000"
	codeDigest, err := catalogCodeDigest(factoryCode)
	if err != nil {
		t.Fatal(err)
	}
	fixture := func() *nativeServiceFixture {
		f := nativeServicePublicFixture(t, "bsc-factory")
		f.state = map[string]json.RawMessage{"eth_getCode:" + factory: json.RawMessage(`"` + factoryCode + `"`)}
		return f
	}
	b, c := fixture(), fixture()
	limits, err := evm.NativeRuntimeLimits(b.chain)
	if err != nil {
		t.Fatal(err)
	}
	adapter := evm.Adapter{Client: b.client, Chain: b.chain}
	block, err := adapter.Block(ctx, b.block.Number)
	if err != nil {
		t.Fatal(err)
	}
	block, _, err = adapter.ReadQualifiedReceipts(ctx, block, false)
	if err != nil || block.NativeCoverage == nil {
		t.Fatal("missing original receipt proof", err)
	}
	coverage := *block.NativeCoverage
	proxy := func(mode string, source *nativeServiceFixture) string {
		t.Helper()
		target, err := url.Parse(source.client.URLs[0])
		if err != nil {
			t.Fatal(err)
		}
		forward := httputil.NewSingleHostReverseProxy(target)
		server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if mode == "unavailable" {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			raw, err := io.ReadAll(r.Body)
			var request struct {
				ID     json.RawMessage
				Method string
				Params []json.RawMessage
			}
			if err != nil || json.Unmarshal(raw, &request) != nil {
				t.Error("invalid witness request", err)
				return
			}
			if request.Method == "eth_getCode" {
				var anchor struct {
					BlockHash        string
					RequireCanonical bool
				}
				if len(request.Params) != 2 || json.Unmarshal(request.Params[1], &anchor) != nil || !anchor.RequireCanonical {
					t.Error("factory code witness was not pinned")
					return
				}
				if anchor.BlockHash != source.block.Hash {
					response := map[string]any{"jsonrpc": "2.0", "id": request.ID}
					if mode == "code pin ignored" {
						response["result"] = factoryCode
					} else {
						response["error"] = map[string]any{"code": -32000, "message": "header not found"}
					}
					_ = json.NewEncoder(w).Encode(response)
					return
				}
			}
			var replacement json.RawMessage
			switch {
			case mode == "code unavailable" && request.Method == "eth_getCode":
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			case mode == "code pin unsupported" && request.Method == "eth_getCode":
				_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "error": map[string]any{"code": -32602, "message": "invalid params"}})
				return
			case mode == "code conflict" && request.Method == "eth_getCode":
				replacement = json.RawMessage(`"0x6001"`)
			case mode == "receipt conflict" && request.Method == "eth_getBlockReceipts":
				replacement = json.RawMessage(`[]`)
			case mode == "wrong chain" && request.Method == "eth_chainId":
				replacement = json.RawMessage(`"0x1"`)
			case mode == "wrong genesis" && request.Method == "eth_getBlockByNumber" && len(request.Params) != 0 && string(request.Params[0]) == `"0x0"`:
				replacement, _ = json.Marshal(map[string]string{"hash": runtimeHash("a")})
			}
			if replacement != nil {
				_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": replacement})
				return
			}
			r.Body = io.NopCloser(bytes.NewReader(raw))
			forward.ServeHTTP(w, r)
		}))
		t.Cleanup(server.Close)
		return server.URL
	}
	for _, tc := range []struct {
		mode string
		want bool
	}{
		{"unavailable", true}, {"code unavailable", true}, {"code pin unsupported", true}, {"code pin ignored", true},
		{"code conflict", false}, {"receipt conflict", false}, {"wrong chain", false}, {"wrong genesis", false}, {"only one source", false},
	} {
		t.Run(tc.mode, func(t *testing.T) {
			firstMode := tc.mode
			if tc.mode == "only one source" {
				firstMode = "unavailable"
			}
			endpoints := []string{proxy(firstMode, b), proxy("healthy", b), proxy("healthy", c)}
			if tc.mode == "only one source" {
				endpoints[1] = proxy("unavailable", b)
			}
			chain := b.chain
			client := rpc.New(endpoints, 5*time.Second, 4<<20)
			defer client.HTTP.CloseIdleConnections()
			adapter := evm.Adapter{Chain: chain, Client: client}
			sources, err := adapter.VerifyNativeFactoryWitnesses(ctx, coverage, chain.ReceiptsMode, limits, func(getCode func(string) (string, error)) error {
				code, err := getCode(factory)
				if err != nil {
					return err
				}
				return catalogCheckCode(code, codeDigest)
			})
			if !tc.want {
				if err == nil || sources != ([2]string{}) {
					t.Fatalf("unqualified sources accepted: %v, %v", sources, err)
				}
				return
			}
			providers := client.Providers()
			if want := [2]string{providers[1].ID, providers[2].ID}; err != nil || sources != want {
				t.Fatalf("qualified source IDs = %v, want %v: %v", sources, want, err)
			}
			catalog := &CatalogRuntime{options: CatalogRuntimeOptions{Chain: chain, HistoryClient: client}}
			if err := catalog.recheckHistoricalFactoryHeader(ctx, b.block); err != nil {
				t.Fatalf("cross-epoch canonical witness fallback failed: %v", err)
			}
			changed := b.block
			changed.Hash = runtimeHash("b")
			if err := catalog.recheckHistoricalFactoryHeader(ctx, changed); !errors.Is(err, ingest.ErrFactoryStale) {
				t.Fatalf("conflicting canonical block accepted during recheck: %v", err)
			}
		})
	}
}

func TestHistoricalFactorySealOnlyCarriesForwardInItsCanonicalEpoch(t *testing.T) {
	fixture := catalogFixture(t)
	catalog, err := OpenCatalogRuntime(fixture.options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = catalog.Close() })
	// The caller has already verified the native proof. This check covers
	// whether its sealed source observations can be reused without old RPCs.
	proof := fixture.proof
	proof.Historical = &historicalFactorySeal{
		Epoch: 4, Sources: [2]string{"archival-a", "archival-b"}, Codes: map[string]string{catalogAddr(10): "0x6000"},
	}
	catalog.disk.Fence.CanonicalEpoch = 4
	if err := catalog.verifyHistoricalFactoryBlock(context.Background(), proof); err != nil {
		t.Fatalf("preserved canonical epoch required a historical connection: %v", err)
	}
	catalog.disk.Fence.CanonicalEpoch = 5
	if err := catalog.verifyHistoricalFactoryBlock(context.Background(), proof); !errors.Is(err, ingest.ErrFactoryStale) {
		t.Fatalf("reused the old historical observations after an epoch change: %v", err)
	}
}

func TestHistoricalFactoryRecoversAfterCatalogHandoffAndRawReclaim(t *testing.T) {
	ctx := context.Background()
	fixture := catalogFixture(t)
	options := fixture.options
	options.HistoryClient = options.Client
	catalog, err := OpenCatalogRuntime(options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = catalog.Close() })
	store, err := reducer.Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = store.Close() })
	queue, err := store.OpenHistoryQueue(reducer.HistoryQueueOptions{Chain: options.Chain.Key, DatasetID: strings.Repeat("ed", 32)})
	if err != nil {
		t.Fatal(err)
	}
	if err := queue.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); err != nil {
		t.Fatal(err)
	}
	claim, err := queue.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	batch := runtimeHistoryBatch(claim.Height)
	batch.Blocks[0].Block.ChainKey = options.Chain.Key
	block := batch.Blocks[0].Block
	archive := historyArchive(t)
	const pin = "factory-history-claim"
	raw, err := archive.PutPinned(ingest.Owner{Chain: block.ChainKey, Height: block.Number, Hash: block.Hash,
		ProviderID: evm.NativeHistoryArchiveKind}, []byte(`{"fixture":"history input after successful handoff"}`), pin)
	if err != nil {
		t.Fatal(err)
	}
	group := reducer.HistoryRawGroup{ID: strings.Repeat("a", 64), ReplayInput: raw.ID,
		Pins: []reducer.HistoryRawPin{{Raw: raw, Reference: pin}}}
	candidates := []reducer.HistoryCandidate{{PoolID: catalogAddr(20), Protocol: ingest.SlipstreamFactory,
		Token0: catalogAddr(1), Token1: catalogAddr(2), Factory: catalogAddr(10)}}
	if err := queue.Complete(ctx, claim, batch, candidates, group); err != nil {
		t.Fatal(err)
	}
	receipt, err := queue.RawReceipt(ctx, group.ID)
	if err != nil {
		t.Fatal(err)
	}
	bound, err := queue.RawCandidates(ctx, receipt)
	if err != nil || len(bound) != 1 || bound[0] != candidates[0] {
		t.Fatalf("durable receipt candidates = %+v, error = %v", bound, err)
	}
	forged := receipt
	forged.CatalogDigest = strings.Repeat("f", 64)
	if _, err := queue.RawCandidates(ctx, forged); err == nil {
		t.Fatal("read a projection with a forged receipt")
	}

	// Interrupt after a durable handoff and raw release, before the queue ACK.
	if err := catalog.enqueueHistoricalFactory(ctx, historicalFactoryWork{
		Block: block, CommitID: receipt.CommitID, Proof: json.RawMessage(`{}`),
	}); err != nil {
		t.Fatal(err)
	}
	if err := archive.ReleaseRaw(raw, pin); err != nil {
		t.Fatal(err)
	}
	sink, err := ingest.OpenLocalArchiveSink(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if _, err := archive.ArchiveRaw(ctx, raw, ingest.ArchiveMetadata{Namespace: ingest.NamespaceHistory,
		DecoderVersion: batch.DecoderVersion, CanonicalProof: receipt.CommitID}, sink); err != nil {
		t.Fatal(err)
	}
	if err := archive.ReclaimRaw(ctx, raw, sink); err != nil {
		t.Fatal(err)
	}
	if _, err := archive.Read(raw); !errors.Is(err, ingest.ErrRawReclaimed) {
		t.Fatalf("history input was available after reclamation: %v", err)
	}
	if err := catalog.Close(); err != nil {
		t.Fatal(err)
	}
	reopened, err := OpenCatalogRuntime(options)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = reopened.Close() })
	runtime, err := NewHistoryRuntime(HistoryRuntimeOptions{
		Queue: queue, RawArchive: archive, Config: config.History{Enabled: true, Namespace: "history", MaxShare: .15},
		ReadFacts: func(context.Context, uint64) (domain.FactBatch, []reducer.HistoryCandidate, error) {
			t.Fatal("raw recovery unexpectedly read a block")
			return domain.FactBatch{}, nil, nil
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(runtime.Close)
	runtime.beforeRawRelease = func(ctx context.Context, receipt reducer.HistoryRawReceipt) error {
		return reopened.retainHistoricalFactory(ctx, archive, receipt)
	}
	if _, err := runtime.RecoverRawPins(ctx, 16); err != nil {
		t.Fatalf("history recovery tried to reload the released input: %v", err)
	}
	reopened.mu.Lock()
	pending, err := reopened.historicalFactoryInboxLocked()
	reopened.mu.Unlock()
	if err != nil || len(pending) != 1 || pending[0].CommitID != receipt.CommitID {
		t.Fatalf("durable pending handoff = %+v, error = %v", pending, err)
	}
	if reopened.CatalogSnapshot(ingest.CatalogOnline).Ready {
		t.Fatal("recovering history changed online readiness")
	}
}
