package service

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/observability"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

func TestCatalogPancakeBscLmFixedState(t *testing.T) {
	probe := os.Getenv("XONE_BSC_LM_GETTERS")
	if probe == "" {
		t.Skip("requires the proof-bound BSC getter replay")
	}
	fixture := os.Getenv("XONE_BSC_LM_EVIDENCE")
	if !filepath.IsAbs(fixture) {
		t.Fatal("XONE_BSC_LM_EVIDENCE must be the absolute path to the fixed-block evidence directory")
	}
	read := func(path string, target any) {
		t.Helper()
		data, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(data, target); err != nil {
			t.Fatal(err)
		}
	}
	var getter struct {
		Passed bool
		Calls  []struct {
			To, Data, Value string
			Proven          bool `json:"all_code_and_storage_MPT_bound"`
		}
	}
	read(probe, &getter)
	if !getter.Passed || len(getter.Calls) == 0 {
		t.Fatal("missing successful getter replay")
	}
	calls := map[[2]string]string{}
	for _, call := range getter.Calls {
		if !call.Proven || call.Value == "" {
			t.Fatal("unproven getter", call.To, call.Data)
		}
		calls[[2]string{call.To, call.Data}] = call.Value
	}
	var state struct {
		Deployments []struct{ Address, Code string }
	}
	read(filepath.Join(fixture, "prestate-evidence-v2.json"), &state)
	code := map[string]string{}
	for _, item := range state.Deployments {
		code[item.Address] = item.Code
	}
	var header struct {
		Response struct{ Result map[string]json.RawMessage }
	}
	read(filepath.Join(fixture, "frozen-header.json"), &header)
	var receiptResponse struct {
		Response struct{ Result json.RawMessage }
	}
	read(filepath.Join(fixture, "001-block-receipts.json"), &receiptResponse)
	var txs []struct{ Hash string }
	if err := json.Unmarshal(header.Response.Result["transactions"], &txs); err != nil {
		t.Fatal(err)
	}
	hashes := make([]string, 0, len(txs))
	for _, tx := range txs {
		hashes = append(hashes, tx.Hash)
	}
	encodedHashes, err := json.Marshal(hashes)
	if err != nil {
		t.Fatal(err)
	}
	header.Response.Result["transactions"] = encodedHashes
	const hash = "0x8bc2bc2bf9d7ed2fc0f53c02d8ffc3f03e2dd5e613119a13d2920b4afe3c1728"
	const poolID = "0x36696169c63e42cd08ce11f5deebbcebae652050"
	const factory = "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865"
	const genesis = "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b"
	anchor := ingest.CatalogAnchor{Chain: "evm:56", Height: 136166651, Hash: hash, Generation: 1}
	anchorTag := fmt.Sprintf("0x%x", anchor.Height)
	before := ingest.CatalogAnchor{Chain: anchor.Chain, Height: anchor.Height - 1, Generation: 1}
	if err := json.Unmarshal(header.Response.Result["parentHash"], &before.Hash); err != nil {
		t.Fatal(err)
	}
	// The preceding bank is controlled to exercise an already admitted zero-LM
	// pool. At the real fixed bank, every pool and dependency getter is replayed.
	beforeTag := fmt.Sprintf("0x%x", before.Height)
	priorHeader := map[string]any{"number": beforeTag, "hash": before.Hash, "parentHash": runtimeHash("9"), "timestamp": header.Response.Result["timestamp"], "transactions": []string{}}
	created := readNativeServiceFixture(t, "bsc-pancake-lm-26970848")
	const createdTag = "0x19b8ae0"
	const createdHash = "0xc4264785a6b7e87fd2eae9b579a9668e53d5306510a2b59926147fbe3a4d15d1"
	staticPool := config.PoolConfig{
		ID: "0x0000000000000000000000000000000000000010", Protocol: "uniswap-v2",
		Token0: "0x0000000000000000000000000000000000000020", Token1: "0x0000000000000000000000000000000000000030",
		FeeNumerator: 30, FeeDenominator: 10000,
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			ID     any
			Method string
			Params []json.RawMessage
		}
		if json.NewDecoder(r.Body).Decode(&request) != nil {
			t.Error("invalid replay request")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		var result any
		var rpcErr any
		switch request.Method {
		case "eth_chainId":
			result = "0x38"
		case "eth_getBlockByNumber":
			var tag string
			if json.Unmarshal(request.Params[0], &tag) != nil {
				t.Error("invalid block tag")
			}
			switch tag {
			case anchorTag, "latest":
				result = header.Response.Result
			case beforeTag:
				result = priorHeader
			case createdTag:
				result = created["block"]
			case "0x0":
				result = created["genesis"]
			}
		case "eth_getBlockReceipts":
			if string(request.Params[0]) == fmt.Sprintf("%q", hash) {
				result = receiptResponse.Response.Result
			}
		case "eth_call", "eth_getCode":
			var selector struct {
				BlockHash        string `json:"blockHash"`
				RequireCanonical bool   `json:"requireCanonical"`
			}
			if json.Unmarshal(request.Params[1], &selector) == nil && selector.RequireCanonical {
				if selector.BlockHash != hash && selector.BlockHash != before.Hash && selector.BlockHash != createdHash {
					rpcErr = map[string]any{"code": -32001, "message": "missing replay block"}
					break
				}
				switch request.Method {
				case "eth_call":
					var call struct{ To, Data string }
					if json.Unmarshal(request.Params[0], &call) == nil {
						result = calls[[2]string{call.To, call.Data}]
						if call.To == staticPool.ID {
							switch call.Data {
							case "0x0dfe1681":
								result = "0x" + strings.Repeat("0", 24) + staticPool.Token0[2:]
							case "0xd21220a7":
								result = "0x" + strings.Repeat("0", 24) + staticPool.Token1[2:]
							case "0x0902f1ac":
								result = fmt.Sprintf("0x%064x%064x%064x", uint64(1e18), uint64(1e18), 0)
							}
						}
						if call.To == poolID && call.Data == "0x540d4918" && selector.BlockHash == before.Hash {
							result = "0x" + strings.Repeat("0", 64)
						}
						if call.To == factory && call.Data == "0x22afcccb"+fmt.Sprintf("%064x", 2500) {
							result = fmt.Sprintf("0x%064x", 50)
						}
					}
				case "eth_getCode":
					var address string
					if json.Unmarshal(request.Params[0], &address) == nil {
						result = code[address]
					}
				}
			}
		}
		if rpcErr != nil {
			_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "error": rpcErr})
			return
		}
		if result == nil || result == "" {
			t.Errorf("unrecorded replay request %s %s", request.Method, request.Params[0])
			w.WriteHeader(http.StatusNotFound)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": result})
	}))
	defer server.Close()
	source := config.FactoryDeployment{
		Address: factory, Version: ingest.PancakeV3Factory,
		ProvenanceID: "pancake-v3-bsc-original", Since: 26956207,
		FactoryCodeSHA256:   "d897214b5c44a04cf1e9be8546eaa60afd4bf29ad9ab17c16db40fa6c2c89d00",
		PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialPancakeV3BSCPool076},
		MaxInitializedTicks: 256, MaxSteps: 8192,
		PancakeBscLm: &config.PancakeBscLmDiscoveryConfig{
			MasterChef: "0x556b9306565093c855aea9ae92a594704c2cd59e", MasterChefCodeSHA256: "00995b24b10370a4827f027d75a5e670dd0fba0e2bf67da3d39f718bced9e217",
			Cake: "0x0e09fabb73bd3ade0a17ecc321fd13a19e81ce82", Weth: "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c", PositionManager: "0x46a15b0b27311cedf172ab29e4f4766fbe7f4364",
			TokenCodeSHA256: map[string]string{
				"0x55d398326f99059ff775485246999027b3197955": "a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50",
				"0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c": "e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742",
			},
			MaxObservations: 4096,
		},
	}
	catalogConfig := config.DynamicCatalogConfig{TimeoutMS: 120000, MaxCandidates: 32, MaxPools: 32, MaxReceipts: 1024, MaxLogs: 4096, MaxBytes: 8 << 20, Sources: []config.FactoryDeployment{source}}
	if err := catalogConfig.Validate(anchor.Chain); err != nil {
		t.Fatal(err)
	}
	chain := config.Chain{Key: anchor.Chain, Genesis: genesis, Owner: "chain-parser-go", Assignment: 1, Confirmation: "latest", ReceiptsMode: evm.ReceiptsModeBulkAuto, DynamicCatalog: &catalogConfig}
	catalog := CatalogRuntime{options: CatalogRuntimeOptions{Config: catalogConfig, Chain: chain}}
	candidate := ingest.FactoryCandidate{
		Factory: source.Address, Version: source.Version, ProvenanceID: source.ProvenanceID, Height: anchor.Height,
		Pool: poolID, Token0: "0x55d398326f99059ff775485246999027b3197955",
		Token1: source.PancakeBscLm.Weth, Fee: 500, TickSpacing: 10,
	}
	client := rpc.New([]string{server.URL}, 30*time.Second, 1<<20)
	entry, err := catalog.readCurrent(context.Background(), client, candidate, anchor)
	if err != nil {
		t.Fatal(err)
	}
	if entry.Pool.Protocol != domain.PancakeBscLmProtocol || entry.Pool.PancakeBscLm == nil || entry.Admission.At != anchor || entry.TemplateBinding == nil {
		t.Fatal("LM adapter and template binding missing")
	}
	lm := entry.Pool.PancakeBscLm
	if lm.Ledger.Lm.Address != "0x4d67dc640f5327d0e1c7c6537ed8542aaf46cf99" || len(lm.Ledger.Observations) != 2100 || len(lm.Ledger.Ticks) != 253 || len(lm.Predecessors) != 3 {
		t.Fatal("incomplete LM state")
	}
	if got := (FrozenCatalogScope{Entries: []RuntimeCatalogEntry{entry}}).Configs(); !reflect.DeepEqual(got[0], entry.Config) {
		t.Fatal("scope changes the LM config")
	}
	if !matchesCatalogPancakeBscLm(lm, lm, entry.Config.PancakeBscLm) {
		t.Fatal("scope rejected the admitted LM identity")
	}
	changed := *lm
	changed.Ledger.Lm.Address = changed.Predecessors[2].Address
	if matchesCatalogPancakeBscLm(&changed, lm, entry.Config.PancakeBscLm) {
		t.Fatal("scope accepted an LM pointer that differs from admission")
	}
	for _, mode := range []string{"inline", "staged"} {
		t.Run("generation-switch/"+mode, func(t *testing.T) {
			testCatalogPancakeLmScope(t, client, chain, catalogConfig, before, anchor, candidate, created, mode == "staged", nil)
		})
	}
	if os.Getenv("XONE_BSC_LM_ROUTER") != "" {
		t.Run("scope-expansion", func(t *testing.T) {
			testCatalogPancakeLmScope(t, client, chain, catalogConfig, before, anchor, candidate, created, false, &staticPool)
		})
	}
	source.PancakeBscLm.TokenCodeSHA256[candidate.Token0] = strings.Repeat("1", 64)
	for _, at := range []ingest.CatalogAnchor{before, anchor} {
		if _, err := catalog.readCurrent(context.Background(), client, candidate, at); err == nil {
			t.Fatalf("admitted a token with an incorrect code pin at block %d", at.Height)
		}
	}
}

func testCatalogPancakeLmScope(t *testing.T, client *rpc.Client, chain config.Chain, catalogConfig config.DynamicCatalogConfig, before, after ingest.CatalogAnchor, candidate ingest.FactoryCandidate, created nativeServiceResults, staged bool, staticPool *config.PoolConfig) {
	t.Helper()
	ctx := context.Background()
	discoveryAnchor := before
	if staticPool != nil {
		chain.Pools = []config.PoolConfig{*staticPool}
		discoveryAnchor = after
	}
	probe := probeConfig()
	probe.MaxAgeMS = catalogConfig.TimeoutMS
	provider, err := NewProviderRuntime(client, chain.Key, chain.Genesis, probe)
	if err != nil {
		t.Fatal(err)
	}
	caps := rpc.Capability{Status: rpc.Supported}
	provider.snapshot.Providers = []ProviderRuntimeStatus{{ProviderID: client.Providers()[0].ID, Identity: caps, Head: caps, HTTPHead: after, CurrentHashPinned: caps, CurrentCallPinned: caps, CurrentCodePinned: caps, CheckedAt: time.Now()}}
	provider.normal = &runtimeSourceState{}
	archive, err := ingest.OpenArchive(filepath.Join(t.TempDir(), "raw"), ingest.ArchiveLimits{MaxBytes: 32 << 20, MaxRecords: 32, MaxRecordBytes: 8 << 20})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = archive.Close() })
	f := serveNativeServiceFixture(t, nativeServiceFromResults(t, chain.Key, created["genesis"], created["block"], created["full_block"], created["receipts"]))
	native := &CatalogRuntime{options: CatalogRuntimeOptions{Chain: f.chain, Archive: archive, Config: catalogConfig}}
	store, err := reducer.Open(filepath.Join(t.TempDir(), "state"), chain.Owner, chain.Assignment, 128)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = store.Close() })
	live, err := OpenCatalogRuntime(CatalogRuntimeOptions{
		Path: filepath.Join(t.TempDir(), "catalog"), Chain: chain, Config: catalogConfig, Client: client, Providers: provider, Archive: archive, CheckFence: provider.normal.check,
		VerifyBlock: func(ctx context.Context, block ingest.FactoryBlock) error {
			return native.verifyHTTPBlock(ctx, f.client, block)
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = live.Close() })
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.Chains = []config.Chain{chain}
	cfg.Config.History.Enabled = false
	cfg.Config.Journal.TimeoutMS = catalogConfig.TimeoutMS
	cfg.Token = pancakeLmRouterToken
	a := &evm.Adapter{Client: client, Chain: chain}
	svc := &Service{
		cfg: cfg, stores: map[string]*reducer.Store{chain.Key: store}, adapters: map[string]*evm.Adapter{chain.Key: a},
		providerRuntime: map[string]*ProviderRuntime{chain.Key: provider}, catalogRuntime: map[string]*CatalogRuntime{chain.Key: live},
		log: observability.New(io.Discard, chain.Owner, "online", cfg.Release, cfg.PublicHash, cfg.Config.Logging),
	}
	if staged {
		svc.rawSources = map[string]*rawRecorder{chain.Key: newRawRecorder(chain.Key, archive)}
	}
	defer func() {
		if recovery := svc.takeRecovery(chain.Key); recovery != nil {
			_ = recovery.Close()
		}
	}()
	prior, pools, err := a.ReadState(ctx, fmt.Sprintf("0x%x", before.Height), false)
	if err != nil {
		t.Fatal(err)
	}
	if staticPool == nil {
		oldEntry, err := live.readCurrent(ctx, client, candidate, before)
		if err != nil || oldEntry.Config.V3 == nil || oldEntry.Config.PancakeBscLm != nil {
			t.Fatalf("controlled zero LM pool: %v", err)
		}
		pools = []domain.Pool{oldEntry.Pool}
	}
	current, err := domain.NewCurrentStateBaseline(prior, pools, chain.Owner, chain.Assignment, prior.Number)
	if err != nil {
		t.Fatal(err)
	}
	current.Reference.WriterEpoch = before.Generation
	current.Reference.OnlineGeneration = before.Generation
	current.Reference.JournalSeq = 1
	if err = store.InstallBaseline(current); err != nil {
		t.Fatal(err)
	}
	owner := svc.captureRuntimeOwner(chain)
	if err = live.Begin(ctx, discoveryAnchor, runtimeFence(owner.Ref)); err != nil {
		t.Fatal(err)
	}
	checkScope := func(want int) {
		t.Helper()
		body := fmt.Sprintf(`{"pool_ids":[%q],"expected_online_generation":%d}`, candidate.Pool, current.Reference.OnlineGeneration)
		req := httptest.NewRequest(http.MethodPost, "/internal/chains/"+chain.Key+"/ensure-pool-scope", strings.NewReader(body))
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("Authorization", "Bearer "+cfg.Token)
		res := httptest.NewRecorder()
		svc.Handler().ServeHTTP(res, req)
		if res.Code != want || want == http.StatusNotFound && !bytes.Contains(res.Body.Bytes(), []byte("POOL_NOT_IN_ADMITTED_CATALOG")) {
			t.Fatalf("ensure pool scope returned %d, want %d: %.1000s", res.Code, want, res.Body.Bytes())
		}
	}
	if staticPool != nil {
		checkScope(http.StatusNotFound)
	}
	creationReader := evm.Adapter{Client: f.client, Chain: f.chain}
	b, err := creationReader.Block(ctx, f.block.Number)
	if err != nil {
		t.Fatal(err)
	}
	b, receipts, err := creationReader.ReadQualifiedReceipts(ctx, b, false)
	if err != nil {
		t.Fatal(err)
	}
	proof, err := json.Marshal(factoryHTTPProof{Header: b, Receipts: receipts})
	if err != nil {
		t.Fatal(err)
	}
	var wire factoryHTTPProof
	if err = json.Unmarshal(proof, &wire); err != nil {
		t.Fatal(err)
	}
	block, err := native.projectHTTPProofContext(ctx, wire)
	if err != nil {
		t.Fatal(err)
	}
	block.Raw, err = archive.Put(ingest.Owner{Chain: chain.Key, Height: f.height(t), Hash: b.Hash, ProviderID: "fixture"}, proof)
	if err != nil {
		t.Fatal(err)
	}
	found, err := live.Discover(ctx, ingest.CatalogOnline, block)
	if err != nil {
		t.Fatal("discover historical creation:", err)
	}
	var selected []ingest.FactoryCandidate
	for _, item := range found {
		if item.Pool == candidate.Pool {
			selected = append(selected, item)
		}
	}
	if len(selected) != 1 || len(found) != 1 {
		t.Fatalf("expected one archived creation candidate, got %v", found)
	}
	if err = live.Admit(ctx, ingest.CatalogOnline, selected); err != nil {
		t.Fatal("admit prior pool:", err)
	}
	if staticPool != nil {
		checkScope(http.StatusOK)
		updated, ok := store.Current()
		if !ok || updated.Reference.Block.Hash != after.Hash || updated.Reference.OnlineGeneration != current.Reference.OnlineGeneration+1 || len(updated.Pools) != 2 {
			t.Fatalf("scope did not expand at the fixed block: %+v, %t", updated.Reference, ok)
		}
		testCatalogPancakeLmRouter(t, os.Getenv("XONE_BSC_LM_ROUTER"), svc, candidate, staticPool.ID, updated.Reference)
		return
	}
	selection, err := svc.freezeRuntimeScope(ctx, svc.runtimeCatalogChain(chain))
	if err != nil {
		t.Fatal(err)
	}
	if err := svc.syncChain(ctx, chain); err != nil {
		t.Fatal("sync across LM generation switch:", err)
	}
	updated, ok := store.Current()
	if !ok || updated.Reference.Block.Hash != after.Hash || updated.Reference.Block.Number != after.Height || updated.Reference.OnlineGeneration != current.Reference.OnlineGeneration+1 || len(updated.Pools) != 1 || updated.Pools[0].PoolID != candidate.Pool || updated.Pools[0].PancakeBscLm == nil {
		t.Fatalf("scope did not switch generation: %+v, %t", updated.Reference, ok)
	}
	if live.ValidateFrozen(ctx, selection.Frozen) == nil {
		t.Fatal("retired LM scope is still valid")
	}
}

const pancakeLmRouterToken = "pancake-bsc-fixed-block-router-test-token"

func testCatalogPancakeLmRouter(t *testing.T, binary string, svc *Service, candidate ingest.FactoryCandidate, staticPoolID string, snapshot domain.SnapshotRef) {
	t.Helper()
	token := svc.cfg.Token
	parser := httptest.NewServer(svc.Handler())
	defer parser.Close()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	request := func(url string, body any, authenticated bool) (int, []byte, error) {
		method := http.MethodGet
		var raw []byte
		if body != nil {
			method = http.MethodPost
			var err error
			raw, err = json.Marshal(body)
			if err != nil {
				return 0, nil, err
			}
		}
		req, err := http.NewRequestWithContext(ctx, method, url, bytes.NewReader(raw))
		if err != nil {
			return 0, nil, err
		}
		if authenticated {
			req.Header.Set("Authorization", "Bearer "+token)
		}
		req.Header.Set("Content-Type", "application/json")
		res, err := http.DefaultClient.Do(req)
		if err != nil {
			return 0, nil, err
		}
		defer res.Body.Close()
		raw, err = io.ReadAll(io.LimitReader(res.Body, 1<<20))
		return res.StatusCode, raw, err
	}
	chain := snapshot.Block.ChainKey
	scopeURL := parser.URL + "/internal/chains/" + chain + "/ensure-pool-scope"
	for _, check := range []struct {
		generation uint64
		auth       bool
		status     int
	}{
		{snapshot.OnlineGeneration, false, http.StatusUnauthorized},
		{snapshot.OnlineGeneration - 1, true, http.StatusConflict},
		{snapshot.OnlineGeneration, true, http.StatusOK},
	} {
		code, raw, err := request(scopeURL, map[string]any{
			"pool_ids": []string{candidate.Pool}, "expected_online_generation": check.generation,
		}, check.auth)
		if err != nil || code != check.status {
			t.Fatalf("ensure scope got %d, want %d: %s (%v)", code, check.status, raw, err)
		}
		if code == http.StatusOK {
			var scope struct {
				Ready bool               `json:"ready"`
				Ref   domain.SnapshotRef `json:"snapshot_ref"`
			}
			if err := json.Unmarshal(raw, &scope); err != nil || !scope.Ready || scope.Ref != snapshot {
				t.Fatalf("unexpected scope: %s (%v)", raw, err)
			}
		}
	}
	routerConfig := os.Getenv("XONE_BSC_LM_ROUTER_CONFIG")
	if !filepath.IsAbs(routerConfig) {
		t.Fatal("XONE_BSC_LM_ROUTER_CONFIG must be the absolute path to the Router test config")
	}
	raw, err := os.ReadFile(routerConfig)
	if err != nil {
		t.Fatal(err)
	}
	var cfg map[string]any
	if err := json.Unmarshal(raw, &cfg); err != nil {
		t.Fatal(err)
	}
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	listen := listener.Addr().String()
	if err := listener.Close(); err != nil {
		t.Fatal(err)
	}
	api := cfg["api"].(map[string]any)
	api["listen"], api["auth_token"] = listen, token
	journal := cfg["journal"].(map[string]any)
	journal["source_urls"] = []string{parser.URL}
	journal["source_auth_tokens"] = map[string]string{parser.URL: token}
	cfg["chains"] = []map[string]any{{
		"key": chain, "owner_service": snapshot.OwnerService, "assignment_version": snapshot.OwnerAssignmentVersion,
		"genesis_hash": svc.cfg.Config.Chains[0].Genesis, "rpc_urls": []string{}, "pools": []any{},
		"confirmation_tag": "latest", "auto_reorg_window": 8,
	}}
	dir := t.TempDir()
	cfg["state"].(map[string]any)["path"] = filepath.Join(dir, "state")
	cfg["history"].(map[string]any)["enabled"] = false
	configPath := filepath.Join(dir, "router.json")
	raw, err = json.Marshal(cfg)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(configPath, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(ctx, binary, "--config", configPath)
	cmd.Dir = dir
	var log bytes.Buffer
	cmd.Stdout, cmd.Stderr = &log, &log
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait(); close(done) }()
	defer func() {
		cancel()
		<-done
		if t.Failed() {
			t.Log(log.String())
		}
	}()
	router := "http://" + listen
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		var options struct {
			Chains []struct {
				Ready bool               `json:"ready"`
				Ref   domain.SnapshotRef `json:"snapshotRef"`
				Pools []struct {
					ID        string `json:"poolId"`
					Available bool   `json:"available"`
				} `json:"pools"`
			} `json:"chains"`
		}
		code, raw, err := request(router+"/v1/quote-options", nil, true)
		if err == nil && code == http.StatusOK && json.Unmarshal(raw, &options) == nil &&
			len(options.Chains) == 1 && options.Chains[0].Ready && options.Chains[0].Ref == snapshot {
			expected := map[string]bool{candidate.Pool: true, staticPoolID: true}
			for _, pool := range options.Chains[0].Pools {
				if !pool.Available || !expected[pool.ID] {
					t.Fatalf("unexpected pool in the router graph: %s", pool.ID)
				}
				delete(expected, pool.ID)
			}
			if len(expected) != 0 {
				t.Fatalf("pools missing from the router graph: %v", expected)
			}
			break
		}
		select {
		case err := <-done:
			t.Fatalf("router exited before reaching the new generation: %v", err)
		case <-ctx.Done():
			t.Fatalf("router did not reach the new generation: %d %s (%v)", code, raw, err)
		case <-ticker.C:
		}
	}
	var view string
	quote := func(sell, buy, amount string) string {
		t.Helper()
		code, raw, err := request(router+"/v1/quote", map[string]any{
			"chainKey": chain, "kind": "EXACT_IN", "sellToken": sell, "buyToken": buy, "sellAmount": amount,
			"slippageBps": 50, "verification": "FAST", "constraints": map[string]int{"maxHops": 1},
		}, true)
		var result struct {
			Kind     string             `json:"kind"`
			View     string             `json:"quoteViewId"`
			Sold     string             `json:"consumedIn"`
			Refund   string             `json:"refund"`
			Amount   string             `json:"grossBuyAmount"`
			Estimate bool               `json:"estimateOnly"`
			Ref      domain.SnapshotRef `json:"snapshotRef"`
			Routes   []struct {
				Path struct {
					Tokens []string `json:"tokens"`
					Edges  []struct {
						Pool string `json:"pool_id"`
					} `json:"edges"`
				} `json:"path"`
			} `json:"routes"`
		}
		if err != nil || code != http.StatusOK || json.Unmarshal(raw, &result) != nil ||
			result.Kind != "EXACT_IN" || result.Sold != amount || result.Refund != "0" ||
			result.View == "" || (view != "" && result.View != view) ||
			result.Ref != snapshot || !result.Estimate || result.Amount == "" || result.Amount == "0" ||
			len(result.Routes) != 1 || !reflect.DeepEqual(result.Routes[0].Path.Tokens, []string{sell, buy}) ||
			len(result.Routes[0].Path.Edges) != 1 || result.Routes[0].Path.Edges[0].Pool != candidate.Pool {
			t.Fatalf("invalid router quote %s to %s: %d %.4000s (%v)", sell, buy, code, raw, err)
		}
		view = result.View
		return result.Amount
	}
	forward := quote(candidate.Token1, candidate.Token0, "100000000000000")
	if forward != "55536458068512518" {
		t.Fatalf("pool output %s differs from the original runtime recipient delta", forward)
	}
	reverse := quote(candidate.Token0, candidate.Token1, forward)
	if reverse != "99900024681635" {
		t.Fatalf("unexpected reverse quote: %s", reverse)
	}
	t.Logf("fixed block forward output %s, reverse output %s", forward, reverse)

	// Independent single-tick V3 integer vectors from the fixed getters:
	// sqrtPriceX96=3361103556515260990738334189, liquidity=1478232592574509220581187,
	// fee=500 ppm. Round the input delta up, then gross it up by 1e6/999500
	// with ceiling. The reverse target lies on a plateau of integer outputs.
	checkExactOut := func(sell, buy, target string, minimum uint64, below string) {
		t.Helper()
		required := strconv.FormatUint(minimum, 10)
		code, raw, err := request(router+"/v1/quote-exact-out", map[string]any{
			"chainKey": chain, "kind": "EXACT_OUT", "sellToken": sell, "buyToken": buy,
			"buyAmount": target, "maxSellAmount": required, "slippageBps": 0,
			"verification": "FAST", "constraints": map[string]int{"maxHops": 1},
		}, true)
		var result struct {
			Kind, SellToken, BuyToken, BuyAmount, GrossBuyAmount, MinBuyAmount string
			RequiredSellAmount, UnusedInputBudget, OutputSurplus, QuoteViewID  string
			EstimateOnly                                                       bool
			SnapshotRef                                                        domain.SnapshotRef
			Routes                                                             []struct {
				Tokens, Amounts []string
				Edges           []struct {
					Pool       string `json:"pool_id"`
					ZeroForOne *bool  `json:"zero_for_one"`
				}
			}
		}
		if err != nil || code != http.StatusOK || json.Unmarshal(raw, &result) != nil ||
			!result.EstimateOnly || result.Kind != "EXACT_OUT" || result.SnapshotRef != snapshot ||
			result.QuoteViewID != view || result.SellToken != sell || result.BuyToken != buy ||
			result.BuyAmount != target || result.GrossBuyAmount != target || result.MinBuyAmount != target ||
			result.RequiredSellAmount != required || result.UnusedInputBudget != "0" || result.OutputSurplus != "0" ||
			len(result.Routes) != 1 || !reflect.DeepEqual(result.Routes[0].Tokens, []string{sell, buy}) ||
			!reflect.DeepEqual(result.Routes[0].Amounts, []string{required, target}) ||
			len(result.Routes[0].Edges) != 1 || result.Routes[0].Edges[0].Pool != candidate.Pool ||
			result.Routes[0].Edges[0].ZeroForOne == nil || *result.Routes[0].Edges[0].ZeroForOne != (sell == candidate.Token0) {
			t.Fatalf("invalid exact-out estimate %s to %s: %d %.4000s (%v)", sell, buy, code, raw, err)
		}
		if got := quote(sell, buy, required); got != target {
			t.Fatalf("minimum input %s produced %s, want %s", required, got, target)
		}
		if got := quote(sell, buy, strconv.FormatUint(minimum-1, 10)); got != below {
			t.Fatalf("one atom below minimum produced %s, want %s", got, below)
		}
		t.Logf("fixed block exact-out target %s requires %s, one atom less produces %s", target, required, below)
	}
	checkExactOut(candidate.Token1, candidate.Token0, forward, 100000000000000, "55536458068511962")
	checkExactOut(candidate.Token0, candidate.Token1, reverse, 55536458068512276, "99900024681634")
}
