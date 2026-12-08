package service

import (
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"net/url"
	"path/filepath"
	"testing"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/testfixture"
)

func avalancheNativeServiceFixture(t *testing.T) *nativeServiceFixture {
	t.Helper()
	fixture := readNativeServiceFixture(t, "avalanche-101597996")
	f := fixture.service(t, "evm:43114", "023-block-receipts.json")
	for _, name := range []string{"007-sae-successor.json", "008-sae-successor.json", "009-sae-successor.json", "010-sae-successor.json", "011-sae-successor.json"} {
		var block evm.RawBlock
		if err := json.Unmarshal(fixture[name], &block); err != nil {
			t.Fatal(err)
		}
		f.headers[block.Number] = fixture[name]
	}
	previousFull := fixture["021-sae-receipt-window-block.json"]
	var previous struct {
		Number, Hash string
		Transactions []struct{ Hash string }
	}
	var header map[string]json.RawMessage
	if err := json.Unmarshal(previousFull, &previous); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(previousFull, &header); err != nil {
		t.Fatal(err)
	}
	hashes := make([]string, len(previous.Transactions))
	for i, tx := range previous.Transactions {
		hashes[i] = tx.Hash
	}
	header["transactions"], _ = json.Marshal(hashes)
	compact, err := json.Marshal(header)
	if err != nil {
		t.Fatal(err)
	}
	f.headers[previous.Number] = compact
	f.full[previous.Number] = previousFull
	f.receipts[previous.Number] = fixture["022-block-receipts.json"]
	f.receipts[previous.Hash] = fixture["022-block-receipts.json"]
	return f
}

func avalancheFactoryNativeServiceFixture(t *testing.T) *nativeServiceFixture {
	t.Helper()
	fixture := readNativeServiceFixture(t, "avalanche-100869613")
	f := nativeServiceFromResults(t, "evm:43114", fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
	var successors []json.RawMessage
	if err := json.Unmarshal(fixture["successors"], &successors); err != nil {
		t.Fatal(err)
	}
	for _, raw := range successors {
		var block evm.RawBlock
		if err := json.Unmarshal(raw, &block); err != nil {
			t.Fatal(err)
		}
		f.headers[block.Number] = raw
	}
	var windowBlock struct{ Number, Hash string }
	if err := json.Unmarshal(fixture["window_block"], &windowBlock); err != nil {
		t.Fatal(err)
	}
	f.full[windowBlock.Number] = fixture["window_block"]
	f.receipts[windowBlock.Number] = fixture["window_receipts"]
	f.receipts[windowBlock.Hash] = fixture["window_receipts"]
	return f
}

type nativeServiceResults map[string]json.RawMessage

func (r nativeServiceResults) service(t *testing.T, key, receiptFile string) *nativeServiceFixture {
	t.Helper()
	return nativeServiceFromResults(t, key, r["002-genesis.json"], r["006-witness-header.json"], r["005-finalized-header.json"], r[receiptFile])
}

func nativeServiceFromResults(t *testing.T, key string, genesisRaw, header, body, receipts json.RawMessage) *nativeServiceFixture {
	t.Helper()
	var genesis, current evm.RawBlock
	if err := json.Unmarshal(genesisRaw, &genesis); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(header, &current); err != nil {
		t.Fatal(err)
	}
	return &nativeServiceFixture{
		chain:    nativeServiceChain(key, genesis.Hash),
		block:    current,
		headers:  map[string]json.RawMessage{current.Number: header},
		full:     map[string]json.RawMessage{current.Number: body},
		receipts: map[string]json.RawMessage{current.Number: receipts, current.Hash: receipts},
	}
}

func readNativeServiceFixture(t *testing.T, name string) nativeServiceResults {
	t.Helper()
	var results nativeServiceResults
	readCatalogReplayFixture(t, name, &results)
	return results
}

// Native fee verification reads the actual parent by hash before
// qualifying the native receipts. Keep each provider's original RPC body.
func attachNativeFeeParents(t *testing.T, name string, sources ...*nativeServiceFixture) {
	t.Helper()
	var bundle struct {
		Schema int `json:"schema_version"`
		Cases  map[string][]struct {
			Endpoint string
			Method   string
			Params   []json.RawMessage
			Response []byte
			SHA256   string
		}
	}
	readCatalogReplayFixture(t, "native-fee-parents", &bundle)
	members := bundle.Cases[name]
	if bundle.Schema != 1 || len(sources) == 0 || len(sources) > 2 || len(members) != 2 {
		t.Fatalf("invalid native fee parent inventory for %s", name)
	}
	child := sources[0]
	wantHash := child.block.ParentHash
	wantNumber := fmt.Sprintf("0x%x", child.height(t)-1)
	for _, source := range sources {
		if source.chain.Key != child.chain.Key || source.block.Hash != child.block.Hash ||
			source.block.Number != child.block.Number || source.block.ParentHash != wantHash {
			t.Fatalf("different target blocks for %s", name)
		}
	}
	hosts := make(map[string]bool, 2)
	for i, member := range members {
		endpoint, err := url.Parse(member.Endpoint)
		if err != nil || endpoint.Scheme != "https" || endpoint.Hostname() == "" || hosts[endpoint.Hostname()] {
			t.Fatalf("non-independent native fee parent source for %s: %q", name, member.Endpoint)
		}
		hosts[endpoint.Hostname()] = true
		var hash string
		if member.Method != "eth_getBlockByHash" || len(member.Params) != 2 ||
			json.Unmarshal(member.Params[0], &hash) != nil || hash != wantHash || string(member.Params[1]) != "false" ||
			fmt.Sprintf("%x", sha256.Sum256(member.Response)) != member.SHA256 {
			t.Fatalf("incorrect native fee parent request or digest for %s", name)
		}
		var envelope struct {
			JSONRPC string `json:"jsonrpc"`
			ID      int
			Result  json.RawMessage
			Error   json.RawMessage
		}
		if err := json.Unmarshal(member.Response, &envelope); err != nil || envelope.JSONRPC != "2.0" ||
			envelope.ID != 1 || len(envelope.Error) != 0 {
			t.Fatalf("invalid native fee parent RPC for %s: %v", name, err)
		}
		parent, err := evm.VerifyChainHeaderJSON(t.Context(), child.chain.Key, envelope.Result)
		if err != nil || parent.Block.Hash != wantHash || parent.Block.Number != wantNumber {
			t.Fatalf("invalid native fee parent header for %s: %v", name, err)
		}
		if i < len(sources) {
			sources[i].feeParents = map[string]json.RawMessage{hash: envelope.Result}
		}
	}
}

func nativeServiceFactoryWithFeeParent(t *testing.T, name, chain string) *nativeServiceFixture {
	t.Helper()
	fixture := readNativeServiceFixture(t, name)
	f := nativeServiceFromResults(t, chain, fixture["genesis"], fixture["block"], fixture["full_block"], fixture["receipts"])
	attachNativeFeeParents(t, name, f)
	return serveNativeServiceFixture(t, f)
}

func readCatalogReplayFixture(t *testing.T, name string, dest any) {
	t.Helper()
	root := "../../test/fixtures/native-catalog-replay"
	testfixture.ReadGzipJSON(t, filepath.Join(root, name+".json.gz"), dest)
}
