package evm

import (
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"os"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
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
	replayMinedEthereumTransaction(t, &header, fixture.RawTransaction, fixture.Prestate, body.Block, fixture.Receipts, mined)
}
