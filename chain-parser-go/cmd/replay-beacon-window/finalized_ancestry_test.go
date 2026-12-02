package main

import (
	"bytes"
	"compress/gzip"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
)

func TestAvalancheFinalizedAncestryRequiresSettledExecution(t *testing.T) {
	source, err := os.Open("../../test/fixtures/historical-receipts/avalanche-current/settlement.json.gz")
	if err != nil {
		t.Fatal(err)
	}
	defer source.Close()
	compressed, err := gzip.NewReader(source)
	if err != nil {
		t.Fatal(err)
	}
	defer compressed.Close()
	var proof evm.SAEExecutionProof
	if err = json.NewDecoder(compressed).Decode(&proof); err != nil || len(proof.Headers) < 3 {
		t.Fatalf("settlement header fixture: %d headers (%v)", len(proof.Headers), err)
	}
	ctx := context.Background()
	reference := func(raw json.RawMessage) domain.BlockRef {
		t.Helper()
		header, err := evm.VerifyChainHeaderJSON(ctx, "evm:43114", raw)
		if err != nil {
			t.Fatal(err)
		}
		number, nerr := strconv.ParseUint(header.Block.Number[2:], 16, 64)
		stamp, terr := strconv.ParseUint(header.Block.Timestamp[2:], 16, 64)
		if nerr != nil || terr != nil {
			t.Fatal(nerr, terr)
		}
		return domain.BlockRef{ChainKey: "evm:43114", Number: number, Hash: header.Block.Hash,
			ParentHash: header.Block.ParentHash, TimestampMS: stamp * 1000}
	}
	var data bytes.Buffer
	path := filepath.Join(t.TempDir(), "headers.ndjson")
	check := func(first int) (finalizedAncestryReport, error) {
		t.Helper()
		data.Reset()
		for _, header := range proof.Headers[first:] {
			if err := json.Compact(&data, header); err != nil {
				t.Fatal(err)
			}
			data.WriteByte('\n')
		}
		if err := os.WriteFile(path, data.Bytes(), 0o600); err != nil {
			t.Fatal(err)
		}
		bounds := finalizedAncestryBounds{First: reference(proof.Headers[first]), Last: reference(proof.Headers[len(proof.Headers)-1])}
		return verifyFinalizedAncestry(ctx, path, bounds)
	}
	report, err := check(0)
	if err != nil || report.Headers != uint64(len(proof.Headers)) {
		t.Fatalf("settled ancestry: %+v (%v)", report, err)
	}
	if _, err = check(len(proof.Headers) - 2); err == nil || err.Error() != "FINALIZED_ANCESTRY_UNSETTLED" {
		t.Fatalf("unsettled ancestry: %v", err)
	}
}

func TestFinalizedAncestryRequiresEveryNativeHeaderAndBothAnchors(t *testing.T) {
	headers := make([]*types.Header, 3)
	raw := make([]string, len(headers))
	parent := common.HexToHash("0x1234")
	for i := range headers {
		header := &types.Header{Number: big.NewInt(int64(100 + i)), ParentHash: parent,
			Difficulty: new(big.Int), Time: uint64(1000 + i), GasLimit: 100}
		headers[i] = header
		parent = header.Hash()
		encoded, err := json.Marshal(header)
		if err != nil {
			t.Fatal(err)
		}
		raw[i] = string(encoded)
	}
	reference := func(h *types.Header) domain.BlockRef {
		return domain.BlockRef{ChainKey: "evm:56", Number: h.Number.Uint64(), Hash: h.Hash().Hex(),
			ParentHash: h.ParentHash.Hex(), TimestampMS: h.Time * 1000}
	}
	bounds := finalizedAncestryBounds{First: reference(headers[0]), Last: reference(headers[2])}
	path := filepath.Join(t.TempDir(), "headers.ndjson")
	write := func(rows []string) []byte {
		t.Helper()
		data := []byte(strings.Join(rows, "\n") + "\n")
		if err := os.WriteFile(path, data, 0o600); err != nil {
			t.Fatal(err)
		}
		return data
	}
	data := write(raw)
	report, err := verifyFinalizedAncestry(context.Background(), path, bounds)
	if err != nil || report.Headers != 3 || report.SHA256 != fmt.Sprintf("%x", sha256.Sum256(data)) {
		t.Fatalf("unexpected path result: %+v %v", report, err)
	}
	for _, chain := range []string{"evm:1", "evm:137"} {
		chainBounds := bounds
		chainBounds.First.ChainKey = chain
		chainBounds.Last.ChainKey = chain
		if report, err := verifyFinalizedAncestry(context.Background(), path, chainBounds); err != nil || report.Headers != 3 {
			t.Fatalf("unexpected %s path result: %+v %v", chain, report, err)
		}
	}
	wrongEndpoint := bounds
	wrongEndpoint.Last.TimestampMS += 1000
	if _, err := verifyFinalizedAncestry(context.Background(), path, wrongEndpoint); err == nil || err.Error() != "FINALIZED_ANCESTRY_ENDPOINT" {
		t.Fatalf("wrong finalized endpoint: %v", err)
	}
	write([]string{raw[0], raw[2]})
	if _, err := verifyFinalizedAncestry(context.Background(), path, bounds); err == nil || err.Error() != "FINALIZED_ANCESTRY_LINK" {
		t.Fatalf("missing header: %v", err)
	}
	write([]string{raw[0], strings.Replace(raw[1], `"gasLimit":"0x64"`, `"gasLimit":"0x65"`, 1), raw[2]})
	if _, err := verifyFinalizedAncestry(context.Background(), path, bounds); err == nil || !strings.Contains(err.Error(), "BLOCK_INTEGRITY_HEADER_HASH") {
		t.Fatalf("tampered native header: %v", err)
	}
}
