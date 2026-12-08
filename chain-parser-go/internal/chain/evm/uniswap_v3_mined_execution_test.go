package evm

import (
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"io"
	"os"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/rawdb"
	"github.com/ethereum/go-ethereum/core/state"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/params"
	"github.com/ethereum/go-ethereum/triedb"
)

func TestUniswapV3MinedMainnetReverseSwap(t *testing.T) {
	const anchor = "0x48ab82e7129eccd5b626d74dbdb9d60f5e3825272f7f89b1afa89b2c8df8abef"
	const txHash = "0x0d1bb0d4f7e570fbee8258114372328bdf03d78eb0b22d3688599399939be81e"
	const pool = "0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640"
	const swapTopic = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"
	const fixturePath = "../../../test/fixtures/native-catalog-replay/ethereum-26511767-v3-signed.json.gz"
	const fixtureDigest = "0653d52b5acd7623e24810627d5ebf4f8f03c0ebad60f35d0abe8adb022e5f06"

	compressed, err := os.ReadFile(fixturePath)
	if err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256(compressed)
	if hex.EncodeToString(digest[:]) != fixtureDigest {
		t.Fatal("mainnet replay fixture hash mismatch")
	}
	z, err := gzip.NewReader(bytes.NewReader(compressed))
	if err != nil {
		t.Fatal(err)
	}
	defer z.Close()
	var fixture struct {
		Block          json.RawMessage                    `json:"block"`
		Receipts       []Receipt                          `json:"receipts"`
		Prestate       map[common.Address]minedEVMAccount `json:"prestate"`
		RawTransaction hexutil.Bytes                      `json:"raw_transaction"`
	}
	if err := json.NewDecoder(io.LimitReader(z, 4<<20)).Decode(&fixture); err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	body, err := VerifyChainBlockJSON(ctx, "evm:1", fixture.Block, 4<<20)
	if err != nil {
		t.Fatal(err)
	}
	if body.Block.Hash != anchor || len(body.RawTransactions) != 226 || len(fixture.Receipts) != 226 {
		t.Fatal("unexpected mainnet block")
	}
	if hexutil.Encode(fixture.RawTransaction) != body.RawTransactions[0] {
		t.Fatal("public raw transaction differs from the committed transaction")
	}
	if err := VerifyReceiptRoot(ctx, body.Block, fixture.Receipts); err != nil {
		t.Fatal(err)
	}
	mined := fixture.Receipts[0]
	if mined.TxHash != txHash || mined.TxIndex != "0x0" || mined.Status != "0x1" {
		t.Fatal("unexpected receipt")
	}
	matches := 0
	for _, log := range mined.Logs {
		if log.Address != pool || len(log.Topics) == 0 || log.Topics[0] != swapTopic {
			continue
		}
		// The pool takes USDC (token0) and pays WETH (token1).
		const amounts = "0x00000000000000000000000000000000000000000000000000000000aca66c33" +
			"ffffffffffffffffffffffffffffffffffffffffffffffffe7babcec5efd3928"
		if len(log.Data) != 322 || log.Data[:len(amounts)] != amounts {
			t.Fatal("unexpected pool swap amounts")
		}
		matches++
	}
	if matches != 1 {
		t.Fatalf("matched %d pool swaps", matches)
	}
	var header types.Header
	if err := json.Unmarshal(body.Header, &header); err != nil {
		t.Fatal(err)
	}
	db := readV3ParentState(t, &header, fixture.Prestate)
	poolAddress := common.HexToAddress(pool)
	previousObservationSlot := common.HexToHash("0x33") // observations[43] at slot 8 + 43.
	previousObservation := db.GetState(poolAddress, previousObservationSlot)
	replayMinedEthereumTransaction(t, &header, fixture.RawTransaction, db, nil, body.Block, fixture.Receipts, mined)
	slot0 := db.GetState(poolAddress, common.Hash{})
	if head := binary.BigEndian.Uint16(slot0[7:9]); head != 44 {
		t.Fatalf("observation index = %d, want 44", head)
	}
	if got := db.GetState(poolAddress, previousObservationSlot); got != previousObservation {
		t.Fatalf("observations[43] = %s, want unchanged %s", got, previousObservation)
	}
	// The 48-second interval used tick 202202 and the pre-swap liquidity.
	const expectedObservation = "0x01000000000000000204fbb1227799a73049928278001fb5a04e693b6b0a6cd7"
	if got := db.GetState(poolAddress, common.HexToHash("0x34")); got != common.HexToHash(expectedObservation) {
		t.Fatalf("observations[44] = %s, want %s", got, expectedObservation)
	}
}

func readV3ParentState(t *testing.T, header *types.Header, prestate map[common.Address]minedEVMAccount) *state.StateDB {
	t.Helper()
	const fixturePath = "../../../test/fixtures/native-catalog-replay/ethereum-26511767-v3-parent-state.json.gz"
	const fixtureDigest = "1bb7b3211956777a3f148200f865060db28990328184b8ba1fd5d54d1e197403"

	compressed, err := os.ReadFile(fixturePath)
	if err != nil {
		t.Fatal(err)
	}
	digest := sha256.Sum256(compressed)
	if hex.EncodeToString(digest[:]) != fixtureDigest {
		t.Fatal("parent-state fixture hash mismatch")
	}
	z, err := gzip.NewReader(bytes.NewReader(compressed))
	if err != nil {
		t.Fatal(err)
	}
	defer z.Close()
	var fixture struct {
		Header     types.Header                     `json:"parent_header"`
		Nodes      []hexutil.Bytes                  `json:"nodes"`
		SystemCode map[common.Address]hexutil.Bytes `json:"system_code"`
	}
	if err := json.NewDecoder(io.LimitReader(z, 4<<20)).Decode(&fixture); err != nil {
		t.Fatal(err)
	}
	if fixture.Header.Hash() != header.ParentHash || fixture.Header.Number.Uint64()+1 != header.Number.Uint64() {
		t.Fatal("parent-state witness is not anchored to the transaction block")
	}
	disk := rawdb.NewMemoryDatabase()
	for _, node := range fixture.Nodes {
		rawdb.WriteLegacyTrieNode(disk, crypto.Keccak256Hash(node), node)
	}
	for _, account := range prestate {
		if len(account.Code) != 0 {
			rawdb.WriteCode(disk, crypto.Keccak256Hash(account.Code), account.Code)
		}
	}
	for _, code := range fixture.SystemCode {
		rawdb.WriteCode(disk, crypto.Keccak256Hash(code), code)
	}
	trieDB := triedb.NewDatabase(disk, triedb.HashDefaults)
	t.Cleanup(func() {
		if err := trieDB.Close(); err != nil {
			t.Error(err)
		}
	})
	db := newMinedEVMState(t, fixture.Header.Root, state.NewDatabase(trieDB, nil))
	for address, account := range prestate {
		if account.Balance == nil || db.GetBalance(address).ToBig().Cmp(account.Balance.ToInt()) != 0 ||
			db.GetNonce(address) != account.Nonce || !bytes.Equal(db.GetCode(address), account.Code) {
			t.Fatalf("parent state differs from the trace for %s, state error: %v", address, db.Error())
		}
		for slot, value := range account.Storage {
			if db.GetState(address, slot) != value {
				t.Fatalf("parent storage differs from the trace at %s slot %s, state error: %v", address, slot, db.Error())
			}
		}
	}
	for _, address := range []common.Address{params.BeaconRootsAddress, params.HistoryStorageAddress} {
		if code := db.GetCode(address); len(code) == 0 || !bytes.Equal(code, fixture.SystemCode[address]) {
			t.Fatalf("missing or uncommitted system contract code at %s", address)
		}
	}
	if db.Error() != nil {
		t.Fatalf("parent-state witness: %v", db.Error())
	}
	t.Logf("Verified the transaction prestate against parent root %s using a %d-node witness", fixture.Header.Root, len(fixture.Nodes))
	return db
}
