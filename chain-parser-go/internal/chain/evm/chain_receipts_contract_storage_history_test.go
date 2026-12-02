package evm

import (
	"bytes"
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

	"xone/chain-parser-go/internal/config"
)

type avalancheHistoricalCapture map[string]struct {
	Response     string   `json:"response"`
	SHA256       string   `json:"response_sha256"`
	Status       int      `json:"http_status"`
	LogicalSlots []string `json:"logical_slots"`
}

func loadAvalancheHistoricalCapture(t *testing.T, path string) avalancheHistoricalCapture {
	t.Helper()
	file, err := os.Open(path)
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
	var capture avalancheHistoricalCapture
	if err := json.Unmarshal(raw, &capture); err != nil {
		t.Fatal(err)
	}
	return capture
}

func (capture avalancheHistoricalCapture) result(t *testing.T, name string) json.RawMessage {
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

const avalancheHistoryHeight = 99661976
const avalancheHistoryRoot = "0x676718ee981ca6567fdf997424169a96c2e020f48e0e03181f103b6b2aa27668"

func loadAvalancheContractHistory(t *testing.T) (*contractStorageFixture, avalancheHistoricalCapture) {
	t.Helper()
	const targetHash = "0x8535bd4d7d78b5341e2810782d8dc98c88238f09067c6362544dbdb2077dd184"
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976.json.gz")
	ctx := context.Background()
	genesis, _ := knownBodyGenesis("evm:43114")
	f := &contractStorageFixture{
		full: capture.result(t, "99661976"), headers: map[string]json.RawMessage{},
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
	for n := avalancheHistoryHeight + 1; n <= avalancheHistoryHeight+6; n++ {
		header := capture.result(t, fmt.Sprint(n))
		commitment, err := VerifyChainHeaderJSON(ctx, f.source.ChainKey, header)
		if err != nil || commitment.Block.ParentHash != parent.Hash || commitment.Block.Number != fmt.Sprintf("0x%x", n) {
			t.Fatal("successor", n, err)
		}
		f.headers[commitment.Block.Number] = header
		parent, settling = commitment.Block, commitment
	}
	if settling.SettledHeight == nil || *settling.SettledHeight != avalancheHistoryHeight || settling.StateRoot != avalancheHistoryRoot {
		t.Fatal("settlement", settling)
	}
	for name, expected := range map[string]ChainHeaderCommitment{"pn-target": target, "pn-successor": settling} {
		witness, err := VerifyChainHeaderJSON(ctx, f.source.ChainKey, capture.result(t, name))
		if err != nil || witness.Block.Hash != expected.Block.Hash || witness.StateRoot != expected.StateRoot {
			t.Fatal("public header witness", name, err)
		}
	}
	if err := json.Unmarshal(capture.result(t, "hash-receipts"), &f.receipts); err != nil {
		t.Fatal(err)
	}
	f.anchor = ExecutionStateAnchor{
		AccountEncodingID: "coreth-account-held-xchain-rlp/v1", Height: avalancheHistoryHeight,
		BlockHash: target.Block.Hash, StateRoot: settling.StateRoot, SettlingHeight: avalancheHistoryHeight + 6,
		SettlingHash: settling.Block.Hash, Authority: "hashed-native-successor/public-fixture",
	}
	return f, capture
}

func TestContractStorageRecapturedAvalancheHistoricalHeight(t *testing.T) {
	f, capture := loadAvalancheContractHistory(t)
	read := func(name string) json.RawMessage { return capture.result(t, name) }
	checkCode := func(name, resultKey, codeHash string) string {
		t.Helper()
		var code string
		if err := json.Unmarshal(read(resultKey), &code); err != nil || len(code) <= 2 ||
			!receiptHex(code, (len(code)-2)/2) || codeHash != crypto.Keccak256Hash(common.FromHex(code)).Hex() {
			t.Fatal(name, "runtime code commitment", err)
		}
		return code
	}

	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "contract-storage")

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
	var stateAnchor ExecutionStateAnchor
	for _, account := range accounts {
		proof, err := adapter.ReadNativeContractAccountProof(ctx, block, account.address, []string{shifted, "0x1", "0x2"})
		if err != nil {
			t.Fatal(account.name, err)
		}
		checkCode(account.name, "code-"+account.name, proof.Account.CodeHash)
		value, err := proof.StorageValue(shifted)
		if err != nil || value != account.slotZero || len(proof.Bindings) != 3 ||
			proof.Bindings[0].PhysicalKey != (common.Hash{}).Hex() || proof.Account.StateAnchor.StateRoot != avalancheHistoryRoot {
			t.Fatal(account.name, "shifted slot at settled root", value, err)
		}
		stateAnchor = proof.Account.StateAnchor
	}
	if err := adapter.RecheckQualifiedBlock(ctx, block); err != nil {
		t.Fatal(err)
	}

	const lfjPool = "0xd446eb1660f766d533beceef890df7a69d26f7d1"
	const lfjImplementation = "0xee5a90098b270596ec35d637b30d908c862c86df"
	const v3Pool = "0xfae3f424a0a47706811521e3ee268f00cfb5c45e"
	catalog := []struct {
		name    string
		address string
		slots   int
	}{
		{"Uniswap V3 factory", "0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad", 2},
		{"Uniswap V3 pool", v3Pool, 6},
		{"LFJ V2.1 factory", "0x8e42f2f4101563bf679975178e880fd87d3efd4e", 2},
		{"LFJ V2.1 pool", lfjPool, 11},
		{"LFJ V2.1 implementation", lfjImplementation, 2},
		{"USDC", accounts[0].address, 6},
		{"USDC implementation", "0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6", 0},
		{"WAVAX", accounts[1].address, 5},
	}
	for _, entry := range catalog {
		proofKey := entry.address + "-eth_getProof"
		slots := capture[proofKey].LogicalSlots
		if len(slots) != entry.slots {
			t.Fatal(entry.name, "historical slot inventory", len(slots))
		}
		proof, err := VerifyContractAccountProof(ctx, f.source, stateAnchor, slots, read(proofKey), 1<<20)
		if err != nil || !proof.Account.Exists || proof.Account.Address != entry.address || len(proof.Bindings) != entry.slots {
			t.Fatal(entry.name, "historical deployment proof", err)
		}
		code := checkCode(entry.name, entry.address+"-eth_getCode", proof.Account.CodeHash)
		switch entry.address {
		case v3Pool:
			const runtime = "c1df88e5f52f9cec10ef7881b4d75c8bce5cebc06d528cc2aa9d91eadbf38eaa"
			if fmt.Sprintf("%x", sha256.Sum256(common.FromHex(code))) != runtime {
				t.Fatal("historical Uniswap V3 runtime identity changed")
			}
			pool := config.PoolConfig{
				ID: v3Pool, Protocol: "uniswap-v3", Token0: accounts[1].address, Token1: accounts[0].address,
				V3: &config.V3PoolConfig{
					ExpectedFactory:    catalog[0].address,
					ExpectedCodeSHA256: runtime,
				},
			}
			checkAvalancheHistoricalV3Swap(t, block, receipts, pool, proof)
		case accounts[0].address:
			const implementationSlot = "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3"
			const implementation = "0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6"
			value, err := proof.StorageValue(implementationSlot)
			if err != nil || value != implementation {
				t.Fatal("historical USDC implementation slot", value, err)
			}
		case lfjPool:
			clone := "0x363d3d373d3d3d3d61002c806035363936013d73" + lfjImplementation[2:] +
				"5af43d3d93803e603357fd5bf3" + accounts[1].address[2:] + accounts[0].address[2:] + "0014002c"
			if code != clone {
				t.Fatal("historical LFJ implementation or immutable arguments changed")
			}
		}
	}
}

func checkAvalancheHistoricalV3Swap(t *testing.T, block RawBlock, receipts []Receipt, pool config.PoolConfig, proof VerifiedContractAccountCommitment) {
	t.Helper()
	const tx = "0x53535e60a1005724914e6160bca180afa23c736fa9ad5c83d5af3ca5ec93c048"
	const recipient = "0x29deccd2f4fdb046d24585d01b1dcdfb902acacd"
	ref, err := blockReference("evm:43114", block)
	if err != nil {
		t.Fatal(err)
	}
	chain := config.Chain{Key: ref.ChainKey, BlockIntegrity: ChainNativeCommitmentsV2, Pools: []config.PoolConfig{pool}}
	facts, err := decodeSwapFacts(ref, receipts, chain.Pools, HistorySwapDecoderVersion(chain))
	if err != nil || len(facts) != 1 {
		t.Fatal("expected one verified V3 swap", facts, err)
	}
	fact := facts[0]
	if fact.TxHash != tx || fact.TxIndex != 0 || fact.LogIndex != 8 ||
		fact.Amount0In.String() != "0" || fact.Amount1Out.String() != "0" ||
		fact.Amount1In.String() != "206696" || fact.Amount0Out.String() != "24911487507242034" {
		t.Fatal("historical V3 swap amounts or identity changed", fact)
	}
	logs := receipts[0].Logs
	if len(logs) <= 8 {
		t.Fatal("missing historical V3 logs")
	}
	recipientTopic := common.HexToHash(recipient).Hex()
	poolTopic := common.HexToHash(pool.ID).Hex()
	transfer := crypto.Keccak256Hash([]byte("Transfer(address,address,uint256)")).Hex()
	for _, check := range []struct {
		log                     Log
		token, from, to, amount string
	}{
		{logs[6], pool.Token0, poolTopic, recipientTopic, fact.Amount0Out.String()},
		{logs[7], pool.Token1, recipientTopic, poolTopic, fact.Amount1In.String()},
	} {
		topics := check.log.Topics
		value, err := wordUint(common.FromHex(check.log.Data), 256)
		if err != nil || check.log.Address != check.token || len(topics) != 3 ||
			topics[0] != transfer || topics[1] != check.from || topics[2] != check.to ||
			value.String() != check.amount {
			t.Fatal("historical V3 pool transfer does not match the swap", check.log, err)
		}
	}
	swap := logs[8]
	if swap.Topics[2] != recipientTopic {
		t.Fatal("historical V3 swap recipient changed", swap.Topics)
	}
	words, err := v3ABIWords(swap.Data, 5)
	if err != nil {
		t.Fatal(err)
	}
	slot0, err := proof.StorageValue("0x0")
	if err != nil {
		t.Fatal(err)
	}
	packed := common.HexToHash(slot0)
	tick := append(make([]byte, 29), packed[9:12]...)
	if tick[29]&0x80 != 0 {
		for i := range tick[:29] {
			tick[i] = 0xff
		}
	}
	liquidity, err := proof.StorageValue("0x4")
	if err != nil {
		t.Fatal(err)
	}
	provenLiquidity := common.HexToHash(liquidity)
	if !bytes.Equal(words[64:96], common.LeftPadBytes(packed[12:], 32)) ||
		!bytes.Equal(words[128:160], tick) ||
		!bytes.Equal(words[96:128], provenLiquidity[:]) {
		t.Fatal("V3 swap post-state differs from the proven Coreth storage")
	}
}
