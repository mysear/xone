package evm

import (
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
)

func TestContractStorageRecapturedAvalancheHistoricalHeight(t *testing.T) {
	const height = 99661976
	const targetHash = "0x8535bd4d7d78b5341e2810782d8dc98c88238f09067c6362544dbdb2077dd184"
	const settledRoot = "0x676718ee981ca6567fdf997424169a96c2e020f48e0e03181f103b6b2aa27668"
	file, err := os.Open("../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976.json.gz")
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	compressed, err := gzip.NewReader(file)
	if err != nil {
		t.Fatal(err)
	}
	defer compressed.Close()
	raw, err := io.ReadAll(io.LimitReader(compressed, (1<<20)+1))
	if err != nil || len(raw) > 1<<20 {
		t.Fatal("capture size", len(raw), err)
	}
	var capture map[string]struct {
		Response string `json:"response"`
		SHA256   string `json:"response_sha256"`
		Status   int    `json:"http_status"`
	}
	if err := json.Unmarshal(raw, &capture); err != nil {
		t.Fatal(err)
	}
	read := func(name string) json.RawMessage {
		t.Helper()
		record := capture[name]
		body := []byte(record.Response)
		digest := sha256.Sum256(body)
		if record.Status != 200 || hex.EncodeToString(digest[:]) != record.SHA256 {
			t.Fatalf("%s: invalid captured response", name)
		}
		var response struct {
			JSONRPC string
			ID      int
			Result  json.RawMessage
			Error   json.RawMessage
		}
		if err := json.Unmarshal(body, &response); err != nil || response.JSONRPC != "2.0" || response.ID != 1 ||
			len(response.Result) == 0 || string(response.Result) == "null" || len(response.Error) != 0 {
			t.Fatalf("%s: missing captured result (%v)", name, err)
		}
		return response.Result
	}

	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "contract-storage")
	genesis, _ := knownBodyGenesis("evm:43114")
	f := &contractStorageFixture{
		full: read("99661976"), headers: map[string]json.RawMessage{},
		source: ContractStorageSource{ChainKey: "evm:43114", GenesisHash: genesis},
	}
	header, _, err := projectFullRPCBlock(f.full)
	if err != nil {
		t.Fatal(err)
	}
	target, err := VerifyChainHeaderJSON(ctx, f.source.ChainKey, header)
	if err != nil || target.Block.Hash != targetHash {
		t.Fatal("target", target.Block.Hash, err)
	}
	f.target = target.Block
	f.headers[target.Block.Number] = header
	parent := target.Block
	var settling ChainHeaderCommitment
	for n := height + 1; n <= height+6; n++ {
		header := read(fmt.Sprint(n))
		commitment, err := VerifyChainHeaderJSON(ctx, f.source.ChainKey, header)
		if err != nil || commitment.Block.ParentHash != parent.Hash || commitment.Block.Number != fmt.Sprintf("0x%x", n) {
			t.Fatal("successor", n, err)
		}
		f.headers[commitment.Block.Number] = header
		parent, settling = commitment.Block, commitment
	}
	if settling.SettledHeight == nil || *settling.SettledHeight != height || settling.StateRoot != settledRoot {
		t.Fatal("settlement", settling)
	}
	for name, expected := range map[string]ChainHeaderCommitment{"pn-target": target, "pn-successor": settling} {
		witness, err := VerifyChainHeaderJSON(ctx, f.source.ChainKey, read(name))
		if err != nil || witness.Block.Hash != expected.Block.Hash || witness.StateRoot != expected.StateRoot {
			t.Fatal("public header witness", name, err)
		}
	}
	if err := json.Unmarshal(read("hash-receipts"), &f.receipts); err != nil {
		t.Fatal(err)
	}

	accounts := []struct{ name, address, slotZero string }{
		{"usdc", "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e", "0x4b7c0fed7e7bf8ecdd731fcbda18da25d060508e"},
		{"wavax", "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7", "0x5772617070656420415641580000000000000000000000000000000000000018"},
	}
	for _, account := range accounts {
		f.accounts = append(f.accounts, contractFixtureAccount{Address: account.address, Proof: read("hash-proof-" + account.name)})
	}
	adapter := f.adapter(t)
	block, err := adapter.Block(ctx, f.target.Number)
	if err != nil {
		t.Fatal(err)
	}
	block, receipts, err := adapter.ReadQualifiedReceipts(ctx, block, true)
	if err != nil || len(receipts) != 1 {
		t.Fatal("native receipt coverage", len(receipts), err)
	}
	shifted := "0x01" + strings.Repeat("00", 31)
	for _, account := range accounts {
		proof, err := adapter.ReadNativeContractAccountProof(ctx, block, account.address, []string{shifted, "0x1", "0x2"})
		if err != nil {
			t.Fatal(account.name, err)
		}
		var code string
		err = json.Unmarshal(read("code-"+account.name), &code)
		if err != nil || !receiptHex(code, (len(code)-2)/2) || proof.Account.CodeHash != crypto.Keccak256Hash(common.FromHex(code)).Hex() {
			t.Fatal(account.name, "runtime code commitment", err)
		}
		value, err := proof.StorageValue(shifted)
		if err != nil || value != account.slotZero || len(proof.Bindings) != 3 ||
			proof.Bindings[0].PhysicalKey != (common.Hash{}).Hex() || proof.Account.StateAnchor.StateRoot != settledRoot {
			t.Fatal(account.name, "shifted slot at settled root", value, err)
		}
	}
	if err := adapter.RecheckQualifiedBlock(ctx, block); err != nil {
		t.Fatal(err)
	}
}
