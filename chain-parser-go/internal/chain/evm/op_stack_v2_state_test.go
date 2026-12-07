package evm

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestOPStackV2FactoryFeeOverrides(t *testing.T) {
	for _, tc := range []struct {
		name       string
		base, pool common.Hash
		want       uint64
		reject     bool
	}{
		{name: "use default", base: evmSlotWord(30), want: 30},
		{name: "override", base: evmSlotWord(30), pool: evmSlotWord(100), want: 100},
		{name: "explicitly free", base: evmSlotWord(30), pool: evmSlotWord(420)},
		{name: "invalid default", base: evmSlotWord(420), reject: true},
		{name: "invalid override", base: evmSlotWord(30), pool: evmSlotWord(301), reject: true},
		{name: "out of range high bits", base: evmSlotWord(30), pool: common.Hash{0: 1, 31: 20}, reject: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := opStackV2EffectiveFee(tc.base, tc.pool)
			if (err != nil) != tc.reject || got != tc.want {
				t.Fatalf("got fee %d and error %v, want fee %d and reject %t", got, err, tc.want, tc.reject)
			}
		})
	}
}

func TestOPStackV2ReadsBothRawBalancesAtThePoolAnchor(t *testing.T) {
	protocol := "aerodrome-v2-volatile"
	profile, _ := domain.Protocol(protocol)
	pool := domain.Pool{
		ChainKey: "evm:8453", Protocol: protocol, PoolID: "0x" + strings.Repeat("a", 40),
		Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40),
		Reserve0: "1000", Reserve1: "2000", FeeNumerator: 20, FeeDenominator: profile.FeeDenominator,
		AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard",
		Stable: &domain.StableState{
			CodeSHA256: strings.Repeat("a", 64), Factory: "0x" + strings.Repeat("c", 40), FactoryCodeSHA256: strings.Repeat("b", 64),
			Rate0: "1000000", Rate1: "1000000", Amplification: "0", MaxIterations: 255,
		},
	}
	hash := "0x" + strings.Repeat("4", 64)
	anchor := map[string]any{"blockHash": hash, "requireCanonical": true}
	balances := map[string]string{pool.Token0: fmt.Sprintf("0x%064x", 1100), pool.Token1: fmt.Sprintf("0x%064x", 2200)}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			ID     json.RawMessage   `json:"id"`
			Method string            `json:"method"`
			Params []json.RawMessage `json:"params"`
		}
		var call map[string]string
		var at map[string]any
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil || request.Method != "eth_call" || len(request.Params) != 2 ||
			json.Unmarshal(request.Params[0], &call) != nil || json.Unmarshal(request.Params[1], &at) != nil ||
			call["from"] != pool.PoolID || call["data"] != "0x70a08231"+strings.Repeat("0", 24)+pool.PoolID[2:] ||
			at["blockHash"] != hash || at["requireCanonical"] != true || balances[call["to"]] == "" {
			t.Error("balance call did not preserve the account and block anchor")
			http.Error(w, "unexpected request", http.StatusBadRequest)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": request.ID, "result": balances[call["to"]]})
	}))
	defer server.Close()
	adapter := Adapter{Client: rpc.New([]string{server.URL}, time.Second, 4096)}
	if err := adapter.readOPStackV2RawBalances(t.Context(), anchor, &pool); err != nil {
		t.Fatal(err)
	}
	if pool.Reserve0 != "1000" || pool.Reserve1 != "2000" || pool.Stable.RawBalance0 != "1100" || pool.Stable.RawBalance1 != "2200" {
		t.Fatalf("raw balances must coexist with the original reserves: %+v", pool.Stable)
	}
}
