package service

import (
	"context"
	"errors"
	"fmt"
	"strconv"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestObservedTailRequiresEveryParentLinkThroughThePublishedBlock(t *testing.T) {
	base := domain.BlockRef{ChainKey: "evm:1", Number: 20, Hash: "base", TimestampMS: 1000}
	headers := make(map[uint64]domain.BlockRef)
	head := base
	for range 7 {
		head.ParentHash = head.Hash
		head.Number++
		head.Hash = fmt.Sprintf("block-%d", head.Number)
		head.TimestampMS += 1000
		headers[head.Number] = head
	}
	read := func(_ context.Context, tag string) (domain.BlockRef, error) {
		height, err := strconv.ParseUint(tag[2:], 16, 64)
		if err != nil {
			return domain.BlockRef{}, err
		}
		return headers[height], nil
	}
	tail, err := pinObservedTail(context.Background(), base, head, read)
	if err != nil || len(tail) != len(headers) || tail[base.Number+1] != headers[base.Number+1] || tail[head.Number] != head {
		t.Fatal(tail, err)
	}
	// This block still extends the published base and would be a valid
	// independent block read. It cannot extend this observation of the head.
	first := headers[base.Number+1]
	fork := first
	fork.Hash = "different-child"
	headers[fork.Number] = fork
	tail, err = pinObservedTail(context.Background(), base, head, read)
	if !errors.Is(err, errObservedHeadChanged) || tail != nil {
		t.Fatal("mixed ancestry was admitted", tail, err)
	}
	base.Hash = "other-published-tip"
	headers[first.Number] = first
	tail, err = pinObservedTail(context.Background(), base, head, read)
	if !errors.Is(err, errObservedTailFork) || len(tail) != len(headers) || tail[base.Number+1].ParentHash != "base" {
		t.Fatal("the verified alternative branch was lost", tail, err)
	}
}
