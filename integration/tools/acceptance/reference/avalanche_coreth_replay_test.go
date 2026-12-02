// The acceptance runner stages this test in the pinned upstream cchain package.
package cchain

import (
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	avagenesis "github.com/ava-labs/avalanchego/genesis"
	"github.com/ava-labs/avalanchego/graft/coreth/plugin/evm/customtypes"
	"github.com/ava-labs/avalanchego/snow"
	"github.com/ava-labs/avalanchego/upgrade"
	"github.com/ava-labs/avalanchego/utils/constants"
	"github.com/ava-labs/avalanchego/utils/logging"
	"github.com/ava-labs/avalanchego/vms/components/gas"
	"github.com/ava-labs/avalanchego/vms/saevm/blocks"
	"github.com/ava-labs/avalanchego/vms/saevm/gastime"
	"github.com/ava-labs/avalanchego/vms/saevm/hook"
	"github.com/ava-labs/avalanchego/vms/saevm/proxytime"
	"github.com/ava-labs/avalanchego/vms/saevm/saetest"
	"github.com/ava-labs/avalanchego/vms/saevm/saexec"
	"github.com/ava-labs/libevm/common"
	"github.com/ava-labs/libevm/common/hexutil"
	"github.com/ava-labs/libevm/consensus"
	"github.com/ava-labs/libevm/core/rawdb"
	"github.com/ava-labs/libevm/core/state"
	"github.com/ava-labs/libevm/core/types"
	"github.com/ava-labs/libevm/crypto"
	"github.com/ava-labs/libevm/ethdb"
	"github.com/ava-labs/libevm/trie"
	"github.com/ava-labs/libevm/triedb"
)

type xoneCapture map[string]struct {
	Status   int    `json:"http_status"`
	Body     string `json:"response"`
	Checksum string `json:"response_sha256"`
}

func readXoneCapture(t *testing.T, name string) xoneCapture {
	t.Helper()
	directory := os.Getenv("XONE_CORETH_REPLAY_FIXTURES")
	if directory == "" {
		t.Fatal("missing XONE_CORETH_REPLAY_FIXTURES")
	}
	path := filepath.Join(directory, "avalanche-"+name+".json.gz")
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
	const limit = 1 << 20
	raw, err := io.ReadAll(io.LimitReader(compressed, limit+1))
	if err != nil || len(raw) > limit {
		t.Fatalf("read capture %s (%d bytes): %v", name, len(raw), err)
	}
	var capture xoneCapture
	if err := json.Unmarshal(raw, &capture); err != nil {
		t.Fatal(err)
	}
	return capture
}

func (c xoneCapture) result(t *testing.T, key string, out any) {
	t.Helper()
	record := c[key]
	digest := sha256.Sum256([]byte(record.Body))
	if record.Status != 200 || hex.EncodeToString(digest[:]) != record.Checksum {
		t.Fatalf("bad captured response %s", key)
	}
	var rpc struct {
		JSONRPC string
		ID      int
		Result  json.RawMessage
		Error   json.RawMessage
	}
	if err := json.Unmarshal([]byte(record.Body), &rpc); err != nil || rpc.JSONRPC != "2.0" || rpc.ID != 1 ||
		len(rpc.Result) == 0 || string(rpc.Result) == "null" || len(rpc.Error) != 0 {
		t.Fatalf("bad JSON-RPC response %s: %v", key, err)
	}
	if err := json.Unmarshal(rpc.Result, out); err != nil {
		t.Fatalf("decode result %s: %v", key, err)
	}
}

func (c xoneCapture) header(t *testing.T, key string) *types.Header {
	t.Helper()
	var hash struct{ Hash common.Hash }
	var header types.Header
	c.result(t, key, &header)
	c.result(t, key, &hash)
	if header.Hash() != hash.Hash {
		t.Fatalf("native header %s hash %s, want %s", key, header.Hash(), hash.Hash)
	}
	return &header
}

func addXoneProof(t *testing.T, capture xoneCapture, key string, disk ethdb.Database) {
	t.Helper()
	var proof struct {
		AccountProof []hexutil.Bytes
		StorageProof []struct{ Proof []hexutil.Bytes }
	}
	capture.result(t, key, &proof)
	for _, node := range proof.AccountProof {
		rawdb.WriteLegacyTrieNode(disk, crypto.Keccak256Hash(node), node)
	}
	for _, slot := range proof.StorageProof {
		for _, node := range slot.Proof {
			rawdb.WriteLegacyTrieNode(disk, crypto.Keccak256Hash(node), node)
		}
	}
}

func addXoneStateRecords(t *testing.T, capture xoneCapture, disk ethdb.Database) {
	t.Helper()
	for key := range capture {
		switch {
		case strings.HasSuffix(key, "-eth_getProof"):
			addXoneProof(t, capture, key, disk)
		case strings.HasSuffix(key, "-eth_getCode"):
			var code hexutil.Bytes
			capture.result(t, key, &code)
			if len(code) != 0 {
				rawdb.WriteCode(disk, crypto.Keccak256Hash(code), code)
			}
		default:
			t.Fatalf("unexpected historical prestate record %s", key)
		}
	}
}

type xoneHistoryContext struct {
	t       *testing.T
	headers map[uint64]*types.Header
}

func (c xoneHistoryContext) GetHeader(hash common.Hash, height uint64) *types.Header {
	c.t.Helper()
	header := c.headers[height]
	if header == nil || header.Hash() != hash {
		c.t.Fatalf("missing BLOCKHASH witness for %d %s", height, hash)
	}
	return types.CopyHeader(header)
}

func (c xoneHistoryContext) Engine() consensus.Engine {
	c.t.Helper()
	c.t.Fatal("unexpected call to historical consensus engine")
	return nil
}

func TestXoneReplayHistoricalCorethSwap(t *testing.T) {
	const height = 99661976
	log := logging.NoLog{}
	network := &snow.Context{NetworkID: constants.MainnetID, NetworkUpgrades: upgrade.Mainnet, Log: log}
	chainGenesis, err := parseGenesis(network, []byte(avagenesis.MainnetConfig.CChainGenesis))
	if err != nil {
		t.Fatal(err)
	}
	hooks := &hooks{builder: builder{ctx: network, chainConfig: chainGenesis.Config}}
	history := readXoneCapture(t, "99661976")
	parent := readXoneCapture(t, "99661975-v3-parent").header(t, "parent-header")
	header := history.header(t, fmt.Sprint(height))
	if header.Hash() != common.HexToHash("0x8535bd4d7d78b5341e2810782d8dc98c88238f09067c6362544dbdb2077dd184") ||
		header.Number.Uint64() != height || header.ParentHash != parent.Hash() || parent.Number.Uint64()+1 != height ||
		customtypes.GetHeaderExtra(header).ExtDataHash != customtypes.EmptyExtDataHash {
		t.Fatal("unexpected historical block identity or cross-chain data")
	}
	chainContext := xoneHistoryContext{t: t, headers: map[uint64]*types.Header{height - 1: parent}}
	ancestor := header
	var parentSettlement, settlement *types.Header
	for n := uint64(height + 1); n <= height+6; n++ {
		next := history.header(t, fmt.Sprint(n))
		if next.ParentHash != ancestor.Hash() || next.Number.Uint64() != n {
			t.Fatalf("broken settlement lineage at %d", n)
		}
		ancestor = next
		switch n {
		case height + 5:
			parentSettlement = next
		case height + 6:
			settlement = next
		}
	}
	before := hooks.SettledBy(parentSettlement)
	after := hooks.SettledBy(settlement)
	if before.Height != height-1 || after.Height != height ||
		settlement.Hash() != common.HexToHash("0x8ce57871093cfbc1d72b9a539533cfff12b2b8b4ff9261287b97b48e8de23e26") {
		t.Fatal("unexpected native settlement")
	}

	var wire hexutil.Bytes
	readXoneCapture(t, "99661976-v3-signed").result(t, "signed-swap", &wire)
	var tx types.Transaction
	if err := tx.UnmarshalBinary(wire); err != nil {
		t.Fatal(err)
	}
	txs := types.Transactions{&tx}
	if types.DeriveSha(txs, trie.NewStackTrie(nil)) != header.TxHash {
		t.Fatal("signed transaction fails the native transaction root")
	}
	target := types.NewBlockWithHeader(header).WithBody(types.Body{Transactions: txs})
	if err := hooks.VerifyBlockSyntax(target); err != nil {
		t.Fatal(err)
	}
	parentBlock, err := blocks.New(types.NewBlockWithHeader(parent), nil, nil, hooks, log)
	if err != nil {
		t.Fatal(err)
	}
	block, err := blocks.New(target, parentBlock, nil, hooks, log)
	if err != nil || block.Synchronous() || parentBlock.Synchronous() {
		t.Fatalf("failed to construct asynchronous native block: %v", err)
	}

	disk := rawdb.NewMemoryDatabase()
	defer disk.Close()
	proofs := readXoneCapture(t, "99661976-v3-access-state")
	if len(proofs) != 44 {
		t.Fatal("unexpected historical prestate inventory")
	}
	addXoneStateRecords(t, proofs, disk)
	addXoneProof(t, readXoneCapture(t, "99661976-beacon-roots"), "parent-beacon-roots", disk)
	nodes := triedb.NewDatabase(disk, triedb.HashDefaults)
	defer nodes.Close()
	statedb, err := state.New(parentSettlement.Root, state.NewDatabaseWithNodeDB(disk, nodes), nil)
	if err != nil {
		t.Fatal(err)
	}

	targetGas, priceConfig := hooks.GasConfigAfter(parent)
	rate := targetGas * gastime.TargetToRate
	if before.GasNumerator >= rate {
		t.Fatal("parent settlement gas time is not canonical")
	}
	clock := proxytime.New[gas.Gas](before.GasUnix, before.GasNumerator, rate)
	parentGasClock, err := gastime.FromProxyTime(clock, before.Excess, priceConfig)
	if err != nil || parentGasClock.Excess() != before.Excess {
		t.Fatalf("restore parent gas clock: %v", err)
	}
	// Seed the already-settled parent's state and gas clock. The archived
	// parent receipts and parent execution base fee are unused by Execute.
	xdb := saetest.NewExecutionResultsDB()
	if err := parentBlock.MarkExecuted(disk, xdb, parentGasClock, time.Time{}, parent.BaseFee, nil, parentSettlement.Root, nil); err != nil {
		t.Fatal(err)
	}
	result, err := saexec.Execute(block, statedb, hooks, chainGenesis.Config, chainContext, log)
	if err != nil {
		t.Fatal(err)
	}
	var mined types.Receipts
	history.result(t, "hash-receipts", &mined)
	checkXoneReceipts(t, header, txs, result.Receipts, mined)
	receiptRoot := types.DeriveSha(result.Receipts, trie.NewStackTrie(nil))
	if receiptRoot != settlement.ReceiptHash {
		t.Fatalf("native receipt root %s, want %s", receiptRoot, settlement.ReceiptHash)
	}
	root := statedb.IntermediateRoot(true)
	if root != settlement.Root || statedb.Error() != nil {
		t.Fatalf("native state root %s, want %s (state error %v)", root, settlement.Root, statedb.Error())
	}
	checkXoneGasClock(t, hooks, header, result.FinishBy.Gas, after)
	got := result.Receipts[0]
	t.Logf("native block %d: tx %s, gas %d, receipt root %s, state root %s, settled gas clock %d + %d",
		height, got.TxHash, got.GasUsed, settlement.ReceiptHash, root, after.GasUnix, after.GasNumerator)
	t.Run("following_settlement_window", func(t *testing.T) {
		replayXoneCorethWindow(t, hooks, block, result, settlement)
	})
}

func checkXoneGasClock(t *testing.T, hooks *hooks, header *types.Header, finalGas *gastime.Time, after hook.Settled) {
	t.Helper()
	finalTarget, _ := hooks.GasConfigAfter(header)
	if finalGas.Unix() != after.GasUnix || finalGas.Fraction().Numerator != after.GasNumerator ||
		finalGas.Rate() != finalTarget*gastime.TargetToRate || finalGas.Excess() != after.Excess {
		t.Fatalf("native gas clock %d + %d, excess %d, want %d + %d, excess %d",
			finalGas.Unix(), finalGas.Fraction().Numerator, finalGas.Excess(), after.GasUnix, after.GasNumerator, after.Excess)
	}
}

func checkXoneReceipts(t *testing.T, header *types.Header, txs types.Transactions, got, want types.Receipts) {
	t.Helper()
	if len(got) != len(want) || len(got) != len(txs) {
		t.Fatalf("unexpected receipt count at %s: %d/%d for %d transactions", header.Number, len(got), len(want), len(txs))
	}
	hash := header.Hash()
	for i, receipt := range got {
		expected := want[i]
		wire, gotErr := receipt.MarshalBinary()
		expectedWire, wantErr := expected.MarshalBinary()
		if gotErr != nil || wantErr != nil || !bytes.Equal(wire, expectedWire) ||
			receipt.TxHash != txs[i].Hash() || receipt.TxHash != expected.TxHash || receipt.BlockHash != hash || expected.BlockHash != hash ||
			receipt.TransactionIndex != uint(i) || expected.TransactionIndex != uint(i) ||
			receipt.GasUsed != expected.GasUsed || receipt.EffectiveGasPrice == nil || expected.EffectiveGasPrice == nil ||
			receipt.EffectiveGasPrice.Cmp(expected.EffectiveGasPrice) != 0 {
			t.Fatalf("native receipt %s/%d differs: status %d/%d, gas %d/%d, price %v/%v, logs %d/%d (%v, %v)",
				header.Number, i, receipt.Status, expected.Status, receipt.GasUsed, expected.GasUsed, receipt.EffectiveGasPrice,
				expected.EffectiveGasPrice, len(receipt.Logs), len(expected.Logs), gotErr, wantErr)
		}
	}
}

func replayXoneCorethWindow(t *testing.T, hooks *hooks, parent *blocks.Block, prior *saexec.ExecutionResults, firstSettlement *types.Header) {
	t.Helper()
	const (
		start = 99661977
		end   = 99661981
		last  = 99661983
	)
	history := readXoneCapture(t, "99661977-99661981-window")
	headers := map[uint64]*types.Header{start - 1: parent.Header()}
	for n := uint64(start); n <= last; n++ {
		header := history.header(t, fmt.Sprint(n))
		if header.Number.Uint64() != n || header.ParentHash != headers[n-1].Hash() {
			t.Fatalf("broken continuous native lineage at %d", n)
		}
		headers[n] = header
	}
	settlement := headers[last]
	settled := hooks.SettledBy(settlement)
	if headers[last-1].Hash() != firstSettlement.Hash() ||
		settlement.Hash() != common.HexToHash("0x10b5cf12ac5828f46c8c77a73618e011785978e545279fb2300a838465b59d34") ||
		history.header(t, "publicnode-99661983").Hash() != settlement.Hash() || settled.Height != end {
		t.Fatal("unexpected native settlement boundary")
	}
	disk := rawdb.NewMemoryDatabase()
	defer disk.Close()
	capture := readXoneCapture(t, "99661976-window-state")
	if len(capture) != 48 {
		t.Fatal("unexpected native window state inventory")
	}
	addXoneStateRecords(t, capture, disk)
	nodes := triedb.NewDatabase(disk, triedb.HashDefaults)
	defer nodes.Close()
	db := state.NewDatabaseWithNodeDB(disk, nodes)
	root := firstSettlement.Root
	xdb := saetest.NewExecutionResultsDB()
	if err := parent.MarkExecuted(disk, xdb, prior.FinishBy.Gas, prior.FinishBy.Wall, prior.BaseFee.ToBig(), prior.Receipts, root, nil); err != nil {
		t.Fatal(err)
	}

	log := logging.NoLog{}
	chainContext := xoneHistoryContext{t: t, headers: headers}
	var receipts types.Receipts
	for n := uint64(start); n <= end; n++ {
		header := headers[n]
		if customtypes.GetHeaderExtra(header).ExtDataHash != customtypes.EmptyExtDataHash {
			t.Fatalf("unarchived cross-chain data at %d", n)
		}
		txs, mined := readXoneWindowBody(t, history, header)
		eth := types.NewBlockWithHeader(header).WithBody(types.Body{Transactions: txs})
		if err := hooks.VerifyBlockSyntax(eth); err != nil {
			t.Fatalf("native block syntax at %d: %v", n, err)
		}
		block, err := blocks.New(eth, parent, nil, hooks, log)
		if err != nil || block.Synchronous() {
			t.Fatalf("construct asynchronous block %d: %v", n, err)
		}
		statedb, err := state.New(root, db, nil)
		if err != nil {
			t.Fatalf("open state before block %d: %v", n, err)
		}
		result, err := saexec.Execute(block, statedb, hooks, hooks.chainConfig, chainContext, log)
		if err != nil {
			t.Fatalf("execute native block %d: %v", n, err)
		}
		checkXoneReceipts(t, header, txs, result.Receipts, mined)
		root, err = statedb.Commit(n, true)
		if err != nil || statedb.Error() != nil {
			t.Fatalf("commit native block %d: %v (state %v)", n, err, statedb.Error())
		}
		if err := block.MarkExecuted(disk, xdb, result.FinishBy.Gas, result.FinishBy.Wall, result.BaseFee.ToBig(), result.Receipts, root, nil); err != nil {
			t.Fatalf("record native block %d: %v", n, err)
		}
		receipts = append(receipts, result.Receipts...)
		parent, prior = block, result
	}
	wantReceiptRoot := settlement.ReceiptHash
	if len(receipts) != 11 || root != settlement.Root ||
		types.DeriveSha(receipts, trie.NewStackTrie(nil)) != wantReceiptRoot || types.CreateBloom(receipts) != settlement.Bloom {
		t.Fatalf("native window commitment differs: %d receipts, state root %s/%s", len(receipts), root, settlement.Root)
	}
	checkXoneGasClock(t, hooks, headers[end], prior.FinishBy.Gas, settled)
	t.Logf("native window %d–%d: %d receipts, receipt root %s, state root %s, settled gas clock %d + %d",
		start, end, len(receipts), wantReceiptRoot, root, settled.GasUnix, settled.GasNumerator)
}

func readXoneWindowBody(t *testing.T, capture xoneCapture, header *types.Header) (types.Transactions, types.Receipts) {
	t.Helper()
	n := header.Number.Uint64()
	var full struct{ Transactions []struct{ Hash common.Hash } }
	capture.result(t, fmt.Sprint(n), &full)
	txs := make(types.Transactions, len(full.Transactions))
	receipts := make(types.Receipts, len(full.Transactions))
	for i, item := range full.Transactions {
		var wire hexutil.Bytes
		capture.result(t, fmt.Sprintf("signed-%d-%d", n, i), &wire)
		tx := new(types.Transaction)
		if err := tx.UnmarshalBinary(wire); err != nil || tx.Hash() != item.Hash {
			t.Fatalf("unexpected signed transaction at %d/%d: %v", n, i, err)
		}
		txs[i] = tx
		receipts[i] = new(types.Receipt)
		capture.result(t, fmt.Sprintf("receipt-%d-%d", n, i), receipts[i])
	}
	if types.DeriveSha(txs, trie.NewStackTrie(nil)) != header.TxHash {
		t.Fatalf("signed transactions do not match native body at %d", n)
	}
	return txs, receipts
}
