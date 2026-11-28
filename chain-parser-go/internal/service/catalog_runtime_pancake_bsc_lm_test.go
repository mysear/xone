package service

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

func TestCatalogPancakeBscLmFixedState(t *testing.T) {
	probe := os.Getenv("XONE_BSC_LM_GETTERS")
	if probe == "" {
		t.Skip("requires the proof-bound BSC getter replay")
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
	fixture := "../../../integration/test/source/deployment-catalog/evm-continuation-v2/bsc-lm-proof.CnFonFFC"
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
	anchor := ingest.CatalogAnchor{Chain: "evm:56", Height: 136166651, Hash: hash, Generation: 1}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			ID     any
			Method string
			Params []json.RawMessage
		}
		if json.NewDecoder(r.Body).Decode(&request) != nil || len(request.Params) != 2 {
			t.Error("invalid replay request")
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		var result any
		if request.Method == "eth_getBlockByNumber" && string(request.Params[0]) == fmt.Sprintf("\"0x%x\"", anchor.Height) {
			result = header.Response.Result
		} else {
			var selector struct {
				BlockHash        string `json:"blockHash"`
				RequireCanonical bool   `json:"requireCanonical"`
			}
			if json.Unmarshal(request.Params[1], &selector) == nil && selector.BlockHash == hash && selector.RequireCanonical {
				switch request.Method {
				case "eth_call":
					var call struct{ To, Data string }
					if json.Unmarshal(request.Params[0], &call) == nil {
						result = calls[[2]string{call.To, call.Data}]
					}
				case "eth_getCode":
					var address string
					if json.Unmarshal(request.Params[0], &address) == nil {
						result = code[address]
					}
				}
			}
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
		Address: "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865", Version: ingest.PancakeV3Factory,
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
	catalogConfig := config.DynamicCatalogConfig{TimeoutMS: 120000, MaxCandidates: 32, MaxPools: 32, MaxReceipts: 1024, MaxLogs: 4096, MaxBytes: 1 << 20, Sources: []config.FactoryDeployment{source}}
	if err := catalogConfig.Validate(anchor.Chain); err != nil {
		t.Fatal(err)
	}
	catalog := CatalogRuntime{options: CatalogRuntimeOptions{Config: catalogConfig, Chain: config.Chain{Key: anchor.Chain, Genesis: "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b"}}}
	candidate := ingest.FactoryCandidate{
		Factory: source.Address, Version: source.Version, ProvenanceID: source.ProvenanceID, Height: anchor.Height,
		Pool: "0x36696169c63e42cd08ce11f5deebbcebae652050", Token0: "0x55d398326f99059ff775485246999027b3197955",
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
	source.PancakeBscLm.TokenCodeSHA256[candidate.Token0] = strings.Repeat("1", 64)
	if _, err := catalog.readCurrent(context.Background(), client, candidate, anchor); err == nil {
		t.Fatal("admitted a token with an incorrect code pin")
	}
}
