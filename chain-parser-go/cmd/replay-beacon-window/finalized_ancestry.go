package main

import (
	"bufio"
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"os"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

const finalizedAncestryMaxHeaders = 4096
const finalizedAncestryMaxBytes = 128 << 20

type finalizedAncestryBounds struct {
	First domain.BlockRef `json:"first"`
	Last  domain.BlockRef `json:"last"`
}

type finalizedAncestryReport struct {
	finalizedAncestryBounds
	Headers uint64 `json:"headers"`
	SHA256  string `json:"sha256"`
}

func verifyFinalizedAncestry(ctx context.Context, path string, bounds finalizedAncestryBounds) (finalizedAncestryReport, error) {
	var report finalizedAncestryReport
	first, last := bounds.First, bounds.Last
	switch first.ChainKey {
	case "evm:1", "evm:10", "evm:56", "evm:137", "evm:8453", "evm:42161", "evm:43114":
	default:
		return report, errors.New("FINALIZED_ANCESTRY_BOUNDS")
	}
	if first.ChainKey != last.ChainKey ||
		first.Number == 0 || last.Number <= first.Number || last.Number-first.Number >= finalizedAncestryMaxHeaders ||
		first.TimestampMS == 0 || last.TimestampMS < first.TimestampMS || first.TimestampMS%1000 != 0 || last.TimestampMS%1000 != 0 {
		return report, errors.New("FINALIZED_ANCESTRY_BOUNDS")
	}
	file, err := os.Open(path)
	if err != nil {
		return report, err
	}
	defer file.Close()
	info, err := file.Stat()
	if err != nil {
		return report, err
	}
	if !info.Mode().IsRegular() || info.Size() <= 0 || info.Size() > finalizedAncestryMaxBytes {
		return report, errors.New("FINALIZED_ANCESTRY_FILE")
	}
	digest := sha256.New()
	reader := &io.LimitedReader{R: io.TeeReader(file, digest), N: finalizedAncestryMaxBytes + 1}
	scanner := bufio.NewScanner(reader)
	scanner.Buffer(make([]byte, 32<<10), 4<<20)
	var previous string
	expected := last.Number - first.Number + 1
	for scanner.Scan() {
		if report.Headers >= expected {
			return finalizedAncestryReport{}, errors.New("FINALIZED_ANCESTRY_COUNT")
		}
		height := first.Number + report.Headers
		header, err := evm.VerifyChainHeaderJSON(ctx, first.ChainKey, scanner.Bytes())
		if err != nil {
			return finalizedAncestryReport{}, fmt.Errorf("verify ancestry header %d: %w", height, err)
		}
		block := header.Block
		if block.Number != fmt.Sprintf("0x%x", height) || (previous != "" && !rpc.SameEVMHash(previous, block.ParentHash)) {
			return finalizedAncestryReport{}, errors.New("FINALIZED_ANCESTRY_LINK")
		}
		if height == last.Number && first.ChainKey == "evm:43114" && header.SettledHeight != nil && *header.SettledHeight < first.Number {
			return finalizedAncestryReport{}, errors.New("FINALIZED_ANCESTRY_UNSETTLED")
		}
		for _, endpoint := range []domain.BlockRef{first, last} {
			if height == endpoint.Number && (!rpc.SameEVMHash(block.Hash, endpoint.Hash) ||
				!rpc.SameEVMHash(block.ParentHash, endpoint.ParentHash) || block.Timestamp != fmt.Sprintf("0x%x", endpoint.TimestampMS/1000)) {
				return finalizedAncestryReport{}, errors.New("FINALIZED_ANCESTRY_ENDPOINT")
			}
		}
		previous = block.Hash
		report.Headers++
	}
	if err := scanner.Err(); err != nil {
		return finalizedAncestryReport{}, err
	}
	if report.Headers != expected || reader.N == 0 {
		return finalizedAncestryReport{}, errors.New("FINALIZED_ANCESTRY_COUNT")
	}
	report.finalizedAncestryBounds = bounds
	report.SHA256 = fmt.Sprintf("%x", digest.Sum(nil))
	return report, nil
}
