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
	for key := range proofs {
		switch {
		case strings.HasSuffix(key, "-eth_getProof"):
			addXoneProof(t, proofs, key, disk)
		case strings.HasSuffix(key, "-eth_getCode"):
			var code hexutil.Bytes
			proofs.result(t, key, &code)
			if len(code) != 0 {
				rawdb.WriteCode(disk, crypto.Keccak256Hash(code), code)
			}
		default:
			t.Fatalf("unexpected historical prestate record %s", key)
		}
	}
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
	if len(result.Receipts) != 1 || len(mined) != 1 {
		t.Fatal("unexpected receipt count")
	}
	got, want := result.Receipts[0], mined[0]
	gotWire, gotErr := got.MarshalBinary()
	wantWire, wantErr := want.MarshalBinary()
	receiptRoot := types.DeriveSha(result.Receipts, trie.NewStackTrie(nil))
	if gotErr != nil || wantErr != nil || !bytes.Equal(gotWire, wantWire) ||
		got.TxHash != tx.Hash() || got.TxHash != want.TxHash || got.BlockHash != header.Hash() || got.BlockHash != want.BlockHash ||
		got.TransactionIndex != 0 || want.TransactionIndex != 0 ||
		got.GasUsed != want.GasUsed || got.EffectiveGasPrice == nil || want.EffectiveGasPrice == nil ||
		got.EffectiveGasPrice.Cmp(want.EffectiveGasPrice) != 0 ||
		receiptRoot != settlement.ReceiptHash {
		t.Fatalf("native receipt differs: status %d/%d, gas %d/%d, price %v/%v, logs %d/%d, root %s/%s (%v, %v)",
			got.Status, want.Status, got.GasUsed, want.GasUsed, got.EffectiveGasPrice, want.EffectiveGasPrice,
			len(got.Logs), len(want.Logs), receiptRoot, settlement.ReceiptHash, gotErr, wantErr)
	}
	root := statedb.IntermediateRoot(true)
	if root != settlement.Root || statedb.Error() != nil {
		t.Fatalf("native state root %s, want %s (state error %v)", root, settlement.Root, statedb.Error())
	}
	finalGas := result.FinishBy.Gas
	finalTarget, _ := hooks.GasConfigAfter(header)
	if finalGas.Unix() != after.GasUnix || finalGas.Fraction().Numerator != after.GasNumerator ||
		finalGas.Rate() != finalTarget*gastime.TargetToRate || finalGas.Excess() != after.Excess {
		t.Fatalf("native gas clock %d + %d, excess %d, want %d + %d, excess %d",
			finalGas.Unix(), finalGas.Fraction().Numerator, finalGas.Excess(), after.GasUnix, after.GasNumerator, after.Excess)
	}
	t.Logf("native block %d: tx %s, gas %d, receipt root %s, state root %s, settled gas clock %d + %d",
		height, got.TxHash, got.GasUsed, settlement.ReceiptHash, root, finalGas.Unix(), finalGas.Fraction().Numerator)
}
