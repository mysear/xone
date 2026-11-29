package main

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"math/big"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"xone/chain-parser-go/internal/domain"
)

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
		return domain.BlockRef{ChainKey: "evm:8453", Number: h.Number.Uint64(), Hash: h.Hash().Hex(),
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
