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
	"math/big"
	"net/http"
	"net/http/httptest"
	"os"
	"reflect"
	"sort"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type avalancheHistoricalCapture map[string]struct {
	Request      json.RawMessage `json:"request"`
	Response     string          `json:"response"`
	SHA256       string          `json:"response_sha256"`
	Status       int             `json:"http_status"`
	LogicalSlots []string        `json:"logical_slots"`
}

func (capture avalancheHistoricalCapture) checkedResult(t *testing.T, name, method string, params []any) json.RawMessage {
	t.Helper()
	capture.checkRequest(t, name, method, params)
	return capture.result(t, name)
}

func (capture avalancheHistoricalCapture) checkRequest(t *testing.T, name, method string, params []any) {
	t.Helper()
	expected, err := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
	if err != nil {
		t.Fatal(err)
	}
	var got, want any
	if json.Unmarshal(capture[name].Request, &got) != nil || json.Unmarshal(expected, &want) != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("%s: captured request differs from the pinned call", name)
	}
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

func (capture avalancheHistoricalCapture) response(t *testing.T, name string) []byte {
	t.Helper()
	record := capture[name]
	body := []byte(record.Response)
	digest := sha256.Sum256(body)
	if record.Status != 200 || hex.EncodeToString(digest[:]) != record.SHA256 {
		t.Fatalf("%s: invalid captured response", name)
	}
	return body
}

func (capture avalancheHistoricalCapture) result(t *testing.T, name string) json.RawMessage {
	t.Helper()
	body := capture.response(t, name)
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
const avalancheHistoricalV3SwapTx = "0x53535e60a1005724914e6160bca180afa23c736fa9ad5c83d5af3ca5ec93c048"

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
	signed := checkAvalancheHistoricalSignedSwap(t, ctx, block, f.full, receipts[0])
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
			checkAvalancheHistoricalV3Swap(t, block, receipts, pool, proof, signed, f.full, capture.result(t, "99661981"))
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

func checkAvalancheHistoricalSignedSwap(t *testing.T, ctx context.Context, block RawBlock, full json.RawMessage, receipt Receipt) *types.Transaction {
	t.Helper()
	proof, err := VerifyChainBlockJSON(ctx, "evm:43114", full, 1<<20)
	if err != nil || proof.Block.Hash != block.Hash || len(proof.RawTransactions) != 1 ||
		receipt.TxHash != avalancheHistoricalV3SwapTx || receipt.TxIndex != "0x0" || receipt.Status != "0x1" {
		t.Fatal("signed swap body or receipt changed", err)
	}
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-v3-signed.json.gz")
	result := capture.checkedResult(t, "signed-swap", "eth_getRawTransactionByHash", []any{avalancheHistoricalV3SwapTx})
	var raw string
	if err := json.Unmarshal(result, &raw); err != nil || raw != proof.RawTransactions[0] {
		t.Fatal("public signed bytes differ from the verified body", err)
	}
	var tx types.Transaction
	if err := tx.UnmarshalBinary(common.FromHex(raw)); err != nil {
		t.Fatal(err)
	}
	const chainID = 43114
	sender, err := types.Sender(types.LatestSignerForChainID(big.NewInt(chainID)), &tx)
	if err != nil || tx.Hash() != common.HexToHash(avalancheHistoricalV3SwapTx) ||
		sender != common.HexToAddress("0x6c10ebad1c2aee050840dac670abfc0774b675e0") ||
		tx.Type() != types.DynamicFeeTxType || tx.ChainId().Uint64() != chainID ||
		tx.To() == nil || *tx.To() != common.HexToAddress("0xde9d7290959b6060860b983b32f2d65b2701ebc2") {
		t.Fatal("historical signed swap envelope changed", err)
	}
	return &tx
}

func checkAvalancheHistoricalV3Swap(t *testing.T, block RawBlock, receipts []Receipt, pool config.PoolConfig, proof VerifiedContractAccountCommitment, signed *types.Transaction, full, parentSettlement json.RawMessage) {
	t.Helper()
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
	if fact.TxHash != avalancheHistoricalV3SwapTx || fact.TxIndex != 0 || fact.LogIndex != 8 ||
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
	anchor := checkAvalancheHistoricalV3ParentQuote(t, block, pool, proof, parentSettlement, fact.Amount1In.String(), fact.Amount0Out.String(), words[64:96])
	verifyAvalancheHistoricalSystemState(t, full, anchor, proof.Account.StateAnchor)
	witness := checkAvalancheHistoricalAccessState(t, full, anchor, proof.Account.StateAnchor)
	checkAvalancheHistoricalV3Execution(t, full, signed, receipts[0], witness)
}

func checkAvalancheHistoricalV3ParentQuote(t *testing.T, block RawBlock, pool config.PoolConfig, post VerifiedContractAccountCommitment, settlement json.RawMessage, amountIn, amountOut string, postPrice []byte) ExecutionStateAnchor {
	t.Helper()
	const height = avalancheHistoryHeight - 1
	const chainKey = "evm:43114"
	ctx := context.Background()
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661975-v3-parent.json.gz")
	tag := fmt.Sprintf("0x%x", height)
	parent, err := VerifyChainHeaderJSON(ctx, chainKey, capture.checkedResult(t, "parent-header", "eth_getBlockByNumber", []any{tag, false}))
	if err != nil || parent.Block.Number != tag || parent.Block.Hash != block.ParentHash {
		t.Fatal("parent header is outside the verified swap ancestry", parent.Block, err)
	}
	settled, err := VerifyChainHeaderJSON(ctx, chainKey, settlement)
	if err != nil || settled.SettledHeight == nil || *settled.SettledHeight != height {
		t.Fatal("parent state has no matching Coreth settlement", settled, err)
	}
	anchor := ExecutionStateAnchor{
		AccountEncodingID: post.Account.StateAnchor.AccountEncodingID,
		Height:            height, BlockHash: parent.Block.Hash, StateRoot: settled.StateRoot,
		SettlingHeight: avalancheHistoryHeight + 5, SettlingHash: settled.Block.Hash,
		Authority: "hashed-native-successor/public-fixture",
	}
	pinned := map[string]any{"blockHash": parent.Block.Hash, "requireCanonical": true}
	slots := []string{common.Hash{}.Hex(), common.HexToHash("0x4").Hex()}
	proofBytes := capture.checkedResult(t, "hash-proof-pool", "eth_getProof", []any{pool.ID, slots, pinned})
	genesis, _ := knownBodyGenesis(chainKey)
	pre, err := VerifyContractAccountProof(ctx, ContractStorageSource{ChainKey: chainKey, GenesisHash: genesis}, anchor, slots, proofBytes, 1<<20)
	if err != nil || !pre.Account.Exists || pre.Account.Address != pool.ID || pre.Account.CodeHash != post.Account.CodeHash {
		t.Fatal("parent pool account proof or runtime identity changed", err)
	}
	preSlot, err := pre.StorageValue("0x0")
	if err != nil {
		t.Fatal(err)
	}
	prePacked := common.HexToHash(preSlot)
	if bytes.Compare(common.LeftPadBytes(prePacked[12:], 32), postPrice) >= 0 {
		t.Fatal("proven pre-swap price did not increase in the USDC to WAVAX swap")
	}
	checkAvalancheHistoricalV3ParserState(t, pool, pinned, pre)
	const quoter = "0xbe0f5544ec67e9b3b2d979aaa43f18fd87e6257f"
	call := func(name, to, data string) string {
		t.Helper()
		var result string
		raw := capture.checkedResult(t, name, "eth_call", []any{map[string]string{"to": to, "data": data}, pinned})
		if err := json.Unmarshal(raw, &result); err != nil {
			t.Fatal(name, err)
		}
		return result
	}
	factory := pool.V3.ExpectedFactory
	if call("quoter-factory", quoter, "0xc45a0155") != common.HexToHash(factory).Hex() {
		t.Fatal("historical QuoterV2 factory mismatch")
	}
	tokens := common.HexToHash(pool.Token1).Hex()[2:] + common.HexToHash(pool.Token0).Hex()[2:]
	const fee = 500
	if call("factory-pool", factory, "0x1698ee82"+tokens+fmt.Sprintf("%064x", fee)) != common.HexToHash(pool.ID).Hex() {
		t.Fatal("historical factory pair mismatch")
	}
	input, err := strconv.ParseUint(amountIn, 10, 64)
	if err != nil {
		t.Fatal(err)
	}
	checkAvalancheHistoricalV3SwapMath(t, pre, post, prePacked, input, fee, amountOut, postPrice)
	data := "0xc6a5026a" + tokens + fmt.Sprintf("%064x%064x%064x", input, fee, 0)
	words, err := v3ABIWords(call("quoter-exact-in", quoter, data), 4)
	if err != nil {
		t.Fatal(err)
	}
	out, err := wordUint(words[:32], 256)
	if err != nil || out.String() != amountOut || !bytes.Equal(words[32:64], postPrice) {
		t.Fatal("parent-block original QuoterV2 output or terminal price differs from the mined swap", out, err)
	}
	return anchor
}

func checkAvalancheHistoricalAccessState(t *testing.T, full json.RawMessage, anchor, postAnchor ExecutionStateAnchor) *avalancheReplayWitness {
	t.Helper()
	pinned := map[string]any{"blockHash": anchor.BlockHash, "requireCanonical": true}
	postPinned := map[string]any{"blockHash": postAnchor.BlockHash, "requireCanonical": true}
	var block struct {
		Miner        string
		Transactions []map[string]json.RawMessage
	}
	if err := json.Unmarshal(full, &block); err != nil || len(block.Transactions) != 1 {
		t.Fatal("historical block access request is missing its transaction", err)
	}
	tx := block.Transactions[0]
	call := map[string]json.RawMessage{"data": tx["input"]}
	for _, key := range []string{"from", "to", "gas", "value", "maxFeePerGas", "maxPriorityFeePerGas", "nonce", "accessList"} {
		call[key] = tx[key]
	}
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-v3-access-list.json.gz")
	var result struct {
		AccessList types.AccessList
		GasUsed    string
		Error      string
	}
	if err := json.Unmarshal(capture.checkedResult(t, "access-list", "eth_createAccessList", []any{call, pinned}), &result); err != nil ||
		result.Error != "" || result.GasUsed != "0x92400" || len(result.AccessList) != 20 {
		t.Fatal("unexpected historical access list", err)
	}
	keysByAddress := map[string][]string{}
	slotCount := 0
	for _, entry := range result.AccessList {
		address := strings.ToLower(entry.Address.Hex())
		if _, duplicate := keysByAddress[address]; duplicate {
			t.Fatal("duplicate historical access list address", address)
		}
		logical := make([]string, 0, len(entry.StorageKeys))
		for _, key := range entry.StorageKeys {
			logical = append(logical, key.Hex())
		}
		keysByAddress[address] = logical
		slotCount += len(entry.StorageKeys)
	}
	var sender, destination string
	if err := json.Unmarshal(tx["from"], &sender); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(tx["to"], &destination); err != nil {
		t.Fatal(err)
	}
	for _, address := range []string{sender, destination, block.Miner} {
		if _, found := keysByAddress[address]; !found {
			keysByAddress[address] = []string{}
		}
	}
	state := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-v3-access-state.json.gz")
	post := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661976-v3-post-access-state.json.gz")
	if len(keysByAddress) != 22 || slotCount != 59 || len(state) != 44 || len(post) != 22 {
		t.Fatal("historical access state inventory changed")
	}
	const chainKey = "evm:43114"
	genesis, _ := knownBodyGenesis(chainKey)
	source := ContractStorageSource{ChainKey: chainKey, GenesisHash: genesis}
	ctx := context.Background()
	encoding, err := contractStorageEncoding(source, anchor)
	if err != nil {
		t.Fatal(err)
	}
	witness := newAvalancheReplayWitness(t, anchor, postAnchor, len(keysByAddress))
	for address, logical := range keysByAddress {
		mapped := make(map[string]bool, len(logical))
		physical := make([]string, 0, len(logical))
		for _, key := range logical {
			_, k, err := contractPhysicalKey(encoding, key)
			if err != nil {
				t.Fatal(err)
			}
			if mapped[k] {
				t.Fatal("historical replay requires distinct physical slots", address, k)
			}
			mapped[k] = true
			physical = append(physical, k)
		}
		sort.Strings(physical)
		name := address + "-eth_getProof"
		raw := state.checkedResult(t, name, "eth_getProof", []any{address, physical, pinned})
		proof, err := VerifyContractAccountProof(ctx, source, anchor, logical, raw, 1<<20)
		if err != nil || proof.Account.Address != address || len(proof.Bindings) != len(logical) {
			t.Fatal("historical access account proof", address, err)
		}
		witness.addProofNodes(t, raw)
		var code string
		if err := json.Unmarshal(state.checkedResult(t, address+"-eth_getCode", "eth_getCode", []any{address, pinned}), &code); err != nil ||
			crypto.Keccak256Hash(common.FromHex(code)).Hex() != proof.Account.CodeHash {
			t.Fatal("historical access state code mismatch", address, err)
		}
		decoded := common.HexToAddress(address)
		raw = post.checkedResult(t, name, "eth_getProof", []any{address, physical, postPinned})
		final, err := VerifyContractAccountProof(ctx, source, postAnchor, logical, raw, 1<<20)
		if err != nil || final.Account.Address != address || len(final.Bindings) != len(logical) {
			t.Fatal("historical post-state account proof", address, err)
		}
		witness.before[decoded] = proof
		witness.after[decoded] = final
		if !proof.Account.Exists {
			witness.absent[decoded] = true
			continue
		}
		balance, err := hexutil.DecodeBig(proof.Account.Balance)
		if err != nil {
			t.Fatal("historical access balance", address, err)
		}
		storage := make(map[common.Hash]common.Hash, len(logical))
		for _, key := range logical {
			value, err := proof.StorageValue(key)
			if err != nil {
				t.Fatal("historical access slot", address, key, err)
			}
			storage[common.HexToHash(key)] = common.HexToHash(value)
		}
		witness.prestate[decoded] = minedEVMAccount{Balance: (*hexutil.Big)(balance), Nonce: proof.Account.Nonce, Code: common.FromHex(code), Storage: storage}
	}
	return witness
}

func checkAvalancheHistoricalV3ParserState(t *testing.T, pool config.PoolConfig, pinned map[string]any, proof VerifiedContractAccountCommitment) {
	t.Helper()
	type request struct {
		ID     int
		Method string
		Params []any
	}
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661975-v3-getters.json.gz")
	key := func(method string, params []any) string {
		data, _ := json.Marshal(params)
		return method + ":" + string(data)
	}
	results := map[string]json.RawMessage{}
	for name, record := range capture {
		var req request
		if json.Unmarshal(record.Request, &req) != nil || len(req.Params) != 2 || !reflect.DeepEqual(req.Params[1], pinned) {
			t.Fatal("getter escaped historical block scope", name)
		}
		k := key(req.Method, req.Params)
		if results[k] != nil {
			t.Fatal("duplicate getter", name)
		}
		results[k] = capture.checkedResult(t, name, req.Method, req.Params)
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req request
		var result json.RawMessage
		if json.NewDecoder(r.Body).Decode(&req) == nil && len(req.Params) == 2 && reflect.DeepEqual(req.Params[1], pinned) {
			result = results[key(req.Method, req.Params)]
		}
		if result == nil {
			t.Error("unexpected request in the historical getter replay", req)
			http.Error(w, "unrecorded request", http.StatusBadRequest)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": req.ID, "result": result})
	}))
	defer server.Close()
	adapter := Adapter{Chain: config.Chain{Key: "evm:43114"}, Client: rpc.New([]string{server.URL}, time.Second, 1<<20)}
	pool.FeeNumerator, pool.FeeDenominator = 500, 1_000_000
	pool.V3.MaxInitializedTicks, pool.V3.MaxSteps = 256, 256
	pool.V3.TickReadMulticall = true
	parsed, err := adapter.readV3Context(context.Background(), pool, pinned, v3ReadContext{height: avalancheHistoryHeight - 1})
	if err != nil || parsed.V3 == nil || len(parsed.V3.Ticks) != 174 || len(results) != 13 {
		t.Fatal("historical pool getter replay did not publish its complete word", err)
	}
	slot0, err := proof.StorageValue("0x0")
	if err != nil {
		t.Fatal(err)
	}
	liquidity, err := proof.StorageValue("0x4")
	if err != nil {
		t.Fatal(err)
	}
	packed := common.HexToHash(slot0)
	if !bytes.Equal(common.LeftPadBytes(parsed.V3.SqrtPriceX96.Big().Bytes(), 20), packed[12:]) ||
		parsed.V3.Tick != -255169 || parsed.V3.Liquidity.Big().Cmp(new(big.Int).SetBytes(common.FromHex(liquidity))) != 0 {
		t.Fatal("historical parser state differs from the native pool proof")
	}
	proofSlots, err := uniswapV3StateLayout.poolSlots(parsed.V3)
	if err != nil || !proofSlots[0].matches(slot0) || !proofSlots[1].matches(liquidity) {
		t.Fatal("normal state proof layout disagrees with the historical pool", err)
	}
	checkAvalancheHistoricalV3TickProofs(t, parsed, pinned, proof.Account, proofSlots)
	const wirePath = "../../../test/contracts/avalanche-99661975-v3-state.json"
	got, err := json.MarshalIndent(parsed, "", "  ")
	if err != nil {
		t.Fatal(err)
	}
	want, err := os.ReadFile(wirePath)
	if err != nil || !bytes.Equal(append(got, '\n'), want) {
		t.Fatal("historical parser output differs from the Router fixture", err)
	}
}

func checkAvalancheHistoricalV3TickProofs(t *testing.T, pool domain.Pool, pinned map[string]any, account VerifiedAccountCommitment, proofSlots []v3ProofSlot) {
	t.Helper()
	state := pool.V3
	if len(state.TickWords) != 1 {
		t.Fatal("expected one historical bitmap word")
	}
	mappingKey := func(index int32, base uint64) string {
		return crypto.Keccak256Hash(common.FromHex(signedArg(index) + fmt.Sprintf("%064x", base))).Hex()
	}
	word := state.TickWords[0]
	keys := []string{mappingKey(word.WordPos, 6)}
	expected := map[string]common.Hash{keys[0]: common.BigToHash(word.Bitmap.Big())}
	signedWidth := new(big.Int).Lsh(big.NewInt(1), 128)
	for _, tick := range state.Ticks {
		key := mappingKey(tick.Tick, 5)
		net, ok := new(big.Int).SetString(tick.LiquidityNet, 10)
		if !ok {
			t.Fatal("invalid historical tick liquidity", tick.Tick)
		}
		// Solidity packs liquidityGross in the lower half and signed
		// liquidityNet in the upper half of the first Tick.Info word.
		net.Mod(net, signedWidth)
		packed := net.Lsh(net, 128).Or(net, tick.LiquidityGross.Big())
		keys = append(keys, key)
		expected[key] = common.BigToHash(packed)
	}
	const batchSize = 20
	capture := loadAvalancheHistoricalCapture(t, "../../../test/fixtures/native-contract-storage/testdata/avalanche-99661975-v3-tick-proofs.json.gz")
	if len(expected) != len(keys) || len(capture) != (len(keys)+batchSize-1)/batchSize {
		t.Fatal("historical tick proof inventory mismatch")
	}
	checks := make(map[string]v3ProofSlot, len(proofSlots))
	for _, check := range proofSlots {
		checks[check.key.Hex()] = check
	}
	anchor := account.StateAnchor
	genesis, _ := knownBodyGenesis(pool.ChainKey)
	source := ContractStorageSource{ChainKey: pool.ChainKey, GenesisHash: genesis}
	ctx := context.Background()
	encoding, err := contractStorageEncoding(source, anchor)
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i < len(keys); i += batchSize {
		logical := keys[i:min(i+batchSize, len(keys))]
		physical := make([]string, 0, len(logical))
		for _, key := range logical {
			_, mapped, err := contractPhysicalKey(encoding, key)
			if err != nil {
				t.Fatal(err)
			}
			physical = append(physical, mapped)
		}
		id := strconv.Itoa(i / batchSize)
		raw := capture.checkedResult(t, id, "eth_getProof", []any{pool.PoolID, physical, pinned})
		proof, err := VerifyContractAccountProof(ctx, source, anchor, logical, raw, 1<<20)
		if err != nil || !proof.Account.Exists || proof.Account.Address != pool.PoolID || proof.Account.CodeHash != account.CodeHash {
			t.Fatal("historical tick proof changed pool identity", id, err)
		}
		for _, key := range logical {
			value, err := proof.StorageValue(key)
			if err != nil || common.HexToHash(value) != expected[key] {
				t.Fatal("historical bitmap or tick liquidity differs from the parent proof", key, err)
			}
			if check, ok := checks[key]; !ok || !check.matches(value) {
				t.Fatal("normal state proof layout disagrees with the historical bitmap or tick", key)
			}
		}
	}
}

func checkAvalancheHistoricalV3SwapMath(t *testing.T, pre, post VerifiedContractAccountCommitment, preSlot0 common.Hash, input, fee uint64, output string, price []byte) {
	t.Helper()
	postSlot0, err := post.StorageValue("0x0")
	if err != nil {
		t.Fatal(err)
	}
	postPacked := common.HexToHash(postSlot0)
	preLiquidity, err := pre.StorageValue("0x4")
	if err != nil {
		t.Fatal(err)
	}
	postLiquidity, err := post.StorageValue("0x4")
	if err != nil {
		t.Fatal(err)
	}
	liquidity := new(big.Int).SetBytes(common.FromHex(preLiquidity))
	if !bytes.Equal(preSlot0[9:12], postPacked[9:12]) ||
		common.HexToHash(preLiquidity) != common.HexToHash(postLiquidity) || liquidity.Sign() <= 0 {
		t.Fatal("historical swap is outside the proven single-tick liquidity range")
	}

	start := new(big.Int).SetBytes(preSlot0[12:])
	q96 := new(big.Int).Lsh(big.NewInt(1), 96)
	const feeScale = 1_000_000
	// USDC is token1. With one interval of constant liquidity, token1
	// increases sqrtPrice linearly; token0 output is the reciprocal delta.
	exactIn := func(gross uint64) (*big.Int, *big.Int) {
		net := new(big.Int).Mul(new(big.Int).SetUint64(gross), new(big.Int).SetUint64(feeScale-fee))
		net.Quo(net, big.NewInt(feeScale))
		delta := new(big.Int).Quo(new(big.Int).Mul(net, q96), liquidity)
		end := new(big.Int).Add(start, delta)
		numerator := new(big.Int).Mul(new(big.Int).Mul(liquidity, delta), q96)
		amountOut := new(big.Int).Quo(numerator, new(big.Int).Mul(start, end))
		return end, amountOut
	}
	end, out := exactIn(input)
	if out.String() != output || end.Cmp(new(big.Int).SetBytes(price)) != 0 {
		t.Fatal("single-tick calculation differs from mined output or terminal price", out, end)
	}
	_, lower := exactIn(input - 1)
	if lower.Cmp(out) >= 0 {
		t.Fatal("historical target is reachable with one fewer USDC base unit", lower)
	}
}
