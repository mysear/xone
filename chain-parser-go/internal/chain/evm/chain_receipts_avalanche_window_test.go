package evm

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestSAEAvalancheHistoricalFiveBlockWindow(t *testing.T) {
	const (
		chainKey        = "evm:43114"
		start           = 99661977
		end             = 99661981
		settlingHeight  = 99661983
		settlingHash    = "0x10b5cf12ac5828f46c8c77a73618e011785978e545279fb2300a838465b59d34"
		settledState    = "0xc1684cff838ac45e91c360962f2c9537da78d19c995cf5e1f0d5a5dced541ffa"
		settledReceipts = "0x12c48aaf0d8e76e03705eeb4d36b689186b3b523fd19f5497f8128babd047da5"
	)
	ctx := t.Context()
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661977-99661981-window.json.gz")
	blocks := map[int]RawBlock{}
	total := 0
	for n := start; n <= end; n++ {
		tag := fmt.Sprintf("0x%x", n)
		full := capture.checkedResult(t, fmt.Sprint(n), "eth_getBlockByNumber", []any{tag, true})
		body, err := VerifyChainBlockJSON(ctx, chainKey, full, 1<<20)
		if err != nil || body.Block.Number != tag || len(body.RawTransactions) != len(body.Block.Transactions) {
			t.Fatal("historical block body", n, err)
		}
		for i, tx := range body.Block.Transactions {
			raw := capture.checkedResult(t, fmt.Sprintf("signed-%d-%d", n, i), "eth_getRawTransactionByHash", []any{tx})
			var signed string
			if err := json.Unmarshal(raw, &signed); err != nil || signed != body.RawTransactions[i] {
				t.Fatal("original signed transaction differs from committed body", n, i, err)
			}
		}
		blocks[n] = body.Block
		total += len(body.RawTransactions)
	}
	if total != 11 {
		t.Fatal("unexpected historical transaction count", total)
	}
	settlingTag := fmt.Sprintf("0x%x", settlingHeight)
	third := capture.checkedResult(t, "publicnode-99661983", "eth_getBlockByNumber", []any{settlingTag, false})
	header, err := VerifyChainHeaderJSON(ctx, chainKey, third)
	if err != nil || header.Block.Hash != settlingHash || header.StateRoot != settledState || header.ReceiptsRoot != settledReceipts {
		t.Fatal("independent settlement header changed", err)
	}
	checkAvalancheWindowParentProofs(t, capture, blocks[start], blocks[end])

	primary := avalancheWindowRPC(t, capture, "", start, end, settlingHeight, blocks)
	witness := avalancheWindowRPC(t, capture, "publicnode-", start, end, settlingHeight, blocks)
	genesis, err := knownBodyGenesis(chainKey)
	if err != nil {
		t.Fatal(err)
	}
	a := Adapter{
		Chain: config.Chain{
			Key: chainKey, Genesis: genesis, BlockIntegrity: ChainNativeCommitmentsV2, ReceiptsMode: "bulk-auto",
			NativeProof: &config.NativeProofConfig{
				MaxBytes: 16 << 20, MaxHeaders: 16, MaxWindowBlocks: 8, MaxTransactions: 32, MaxLookahead: 12,
			},
		},
		Client: rpc.New([]string{primary.URL, witness.URL}, 5*time.Second, 1<<20),
	}
	for n := start; n <= end; n++ {
		t.Run(fmt.Sprint(n), func(t *testing.T) {
			ctx := t.Context()
			block, err := a.Block(ctx, blocks[n].Number)
			if err != nil || block.Hash != blocks[n].Hash {
				t.Fatal("normal historical block", err)
			}
			block, receipts, err := a.ReadQualifiedReceipts(ctx, block, n == end)
			if err != nil || len(receipts) != len(block.Transactions) || block.NativeCoverage == nil {
				var witnessErr *NativeWitnessError
				if errors.As(err, &witnessErr) {
					t.Fatalf("witness %d %s at %s: %v (%v)", witnessErr.WitnessIndex, witnessErr.Phase, witnessErr.HeightTag, err, witnessErr.Unwrap())
				}
				t.Fatal("normal historical receipt coverage", err)
			}
			coverage := block.NativeCoverage
			anchor := coverage.StateAnchor
			if coverage.WindowStart != start || coverage.WindowEnd != end || coverage.ReceiptRoot != settledReceipts ||
				anchor == nil || anchor.Height != end || anchor.BlockHash != blocks[end].Hash || anchor.StateRoot != settledState ||
				anchor.SettlingHeight != settlingHeight || anchor.SettlingHash != settlingHash {
				t.Fatal("unexpected historical settlement scope", anchor)
			}
			if err := coverage.RequireWholeBlockEvents(); err != nil {
				t.Fatal(err)
			}
			if n == end {
				if block.CurrentStateAnchor == nil || *block.CurrentStateAnchor != *anchor {
					t.Fatal("terminal block lost its direct state authority")
				}
			} else if _, err := coverage.TargetStateAnchor(); !errors.Is(err, ErrExecutionStateNotDirectlySettled) || block.CurrentStateAnchor != nil {
				t.Fatal("window state escaped scope of terminal block", err)
			}
		})
	}
}

func checkAvalancheWindowParentProofs(t *testing.T, capture avalancheHistoricalCapture, first, last RawBlock) {
	t.Helper()
	const chainKey = "evm:43114"
	const height = avalancheHistoryHeight + 6
	raw := capture.checkedResult(t, fmt.Sprint(height), "eth_getBlockByNumber", []any{fmt.Sprintf("0x%x", height), false})
	header, err := VerifyChainHeaderJSON(t.Context(), chainKey, raw)
	if err != nil || header.SettledHeight == nil || *header.SettledHeight != avalancheHistoryHeight ||
		header.StateRoot != avalancheHistoryRoot || header.Block.ParentHash != last.Hash {
		t.Fatal("unexpected window parent settlement", err)
	}
	anchor := ExecutionStateAnchor{
		AccountEncodingID: "coreth-account-held-xchain-rlp/v1", Height: avalancheHistoryHeight,
		BlockHash: first.ParentHash, StateRoot: header.StateRoot, SettlingHeight: height,
		SettlingHash: header.Block.Hash, Authority: "coreth-sae-settled-state-root",
	}
	genesis, err := knownBodyGenesis(chainKey)
	if err != nil {
		t.Fatal(err)
	}
	source := ContractStorageSource{ChainKey: chainKey, GenesisHash: genesis}
	pinned := map[string]any{"blockHash": anchor.BlockHash, "requireCanonical": true}
	state := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-window-state.json.gz")
	accounts, slots := 0, 0
	for name, record := range state {
		address, ok := strings.CutSuffix(name, "-eth_getProof")
		if !ok {
			continue
		}
		var request struct{ Params []json.RawMessage }
		var keys []string
		if json.Unmarshal(record.Request, &request) != nil || len(request.Params) != 3 ||
			json.Unmarshal(request.Params[1], &keys) != nil || keys == nil {
			t.Fatal("unexpected parent proof request", address)
		}
		raw := state.checkedResult(t, name, "eth_getProof", []any{address, keys, pinned})
		proof, err := VerifyContractAccountProof(t.Context(), source, anchor, keys, raw, 1<<20)
		if err != nil || proof.Account.Address != address || len(proof.Bindings) != len(keys) {
			t.Fatal("invalid window parent state proof", address, err)
		}
		for i, binding := range proof.Bindings {
			if binding.PhysicalKey != keys[i] {
				t.Fatal("unexpected parent storage partition binding", address, binding)
			}
		}
		var code string
		if err := json.Unmarshal(state.checkedResult(t, address+"-eth_getCode", "eth_getCode", []any{address, pinned}), &code); err != nil ||
			crypto.Keccak256Hash(common.FromHex(code)).Hex() != proof.Account.CodeHash {
			t.Fatal("invalid window parent runtime code", address, err)
		}
		accounts++
		slots += len(keys)
	}
	if accounts != 24 || len(state) != 2*accounts || slots != 34 {
		t.Fatal("unexpected window parent proof inventory", accounts, slots)
	}
}

func avalancheWindowRPC(t *testing.T, capture avalancheHistoricalCapture, provider string, start, end, settling int, blocks map[int]RawBlock) *httptest.Server {
	t.Helper()
	type request struct {
		Method string `json:"method"`
		Params []any  `json:"params"`
	}
	type response struct {
		Result json.RawMessage `json:"result,omitempty"`
		Error  json.RawMessage `json:"error,omitempty"`
	}
	results := map[string]response{}
	record := func(name, method string, params []any, unsupported bool) {
		t.Helper()
		key, err := json.Marshal(request{Method: method, Params: params})
		if err != nil {
			t.Fatal(err)
		}
		if !unsupported {
			results[string(key)] = response{Result: capture.checkedResult(t, name, method, params)}
			return
		}
		capture.checkRequest(t, name, method, params)
		var rpc struct {
			JSONRPC string
			ID      int
			Error   json.RawMessage
		}
		var fault struct{ Code int }
		if json.Unmarshal(capture.response(t, name), &rpc) != nil || rpc.JSONRPC != "2.0" || rpc.ID != 1 ||
			json.Unmarshal(rpc.Error, &fault) != nil || fault.Code != -32601 {
			t.Fatal("unexpected archived bulk RPC failure", name)
		}
		results[string(key)] = response{Error: rpc.Error}
	}
	identity := provider
	if identity == "" {
		identity = "primary-"
	}
	record(identity+"chain", "eth_chainId", []any{}, false)
	record(identity+"genesis", "eth_getBlockByNumber", []any{"0x0", false}, false)
	for n := start; n <= settling; n++ {
		tag := fmt.Sprintf("0x%x", n)
		header := fmt.Sprintf("%sheader-%d", identity, n)
		switch {
		case provider == "" && n > end:
			header = fmt.Sprint(n)
		case provider != "" && n == settling:
			header = fmt.Sprintf("%s%d", provider, n)
		}
		record(header, "eth_getBlockByNumber", []any{tag, false}, false)
		if n > end {
			continue
		}
		name := fmt.Sprintf("%sblock-%d", provider, n)
		if provider == "" {
			name = fmt.Sprint(n)
		}
		record(name, "eth_getBlockByNumber", []any{tag, true}, false)
		record(fmt.Sprintf("%sbulk-%d", identity, n), "eth_getBlockReceipts", []any{blocks[n].Hash}, provider == "")
		if provider == "" {
			for i, hash := range blocks[n].Transactions {
				record(fmt.Sprintf("receipt-%d-%d", n, i), "eth_getTransactionReceipt", []any{hash}, false)
				record(fmt.Sprintf("signed-%d-%d", n, i), "eth_getRawTransactionByHash", []any{hash}, false)
			}
		}
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			request
			ID json.RawMessage
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Errorf("%s invalid archived RPC request: %v", identity, err)
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}
		key, _ := json.Marshal(req.request)
		result, ok := results[string(key)]
		if !ok {
			t.Errorf("%s requested unarchived RPC %s", identity, key)
			http.Error(w, "unarchived request", http.StatusNotFound)
			return
		}
		_ = json.NewEncoder(w).Encode(struct {
			JSONRPC string `json:"jsonrpc"`
			ID      json.RawMessage
			response
		}{JSONRPC: "2.0", ID: req.ID, response: result})
	}))
	t.Cleanup(server.Close)
	return server
}
