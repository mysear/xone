package service

import (
	"context"
	"errors"
	"fmt"
	"strconv"
	"sync/atomic"
	"testing"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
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
	reads := tailHeaderReads{number: read}
	tail, err := pinObservedTail(context.Background(), base, head, reads)
	if err != nil || len(tail) != len(headers) || tail[base.Number+1] != headers[base.Number+1] || tail[head.Number] != head {
		t.Fatal(tail, err)
	}
	// This block still extends the published base and would be a valid
	// independent block read. It cannot extend this observation of the head.
	first := headers[base.Number+1]
	fork := first
	fork.Hash = "different-child"
	headers[fork.Number] = fork
	tail, err = pinObservedTail(context.Background(), base, head, reads)
	if !errors.Is(err, errObservedHeadChanged) || tail != nil {
		t.Fatal("mixed ancestry was admitted", tail, err)
	}
	base.Hash = "other-published-tip"
	headers[first.Number] = first
	tail, err = pinObservedTail(context.Background(), base, head, reads)
	if !errors.Is(err, errObservedTailFork) || len(tail) != len(headers) || tail[base.Number+1].ParentHash != "base" {
		t.Fatal("the verified alternative branch was lost", tail, err)
	}
}

func TestObservedTailFollowsTheParentHashAcrossNumericProviderChanges(t *testing.T) {
	base := domain.BlockRef{ChainKey: "evm:1", Number: 20, Hash: "base", TimestampMS: 1000}
	parent := domain.BlockRef{ChainKey: base.ChainKey, Number: 21, Hash: "pinned-parent", ParentHash: base.Hash, TimestampMS: 2000}
	head := domain.BlockRef{ChainKey: base.ChainKey, Number: 22, Hash: "observed-head", ParentHash: parent.Hash, TimestampMS: 3000}
	wrong := parent
	wrong.Hash = "other-parent"
	unavailable := errors.New("RPC_SOURCE_UNAVAILABLE")
	for _, test := range []struct {
		name      string
		numberErr error
		hashRef   domain.BlockRef
		want      error
	}{
		{"number-moved", nil, parent, nil},
		{"number-unavailable", unavailable, parent, nil},
		{"hash-returned-another-branch", nil, wrong, errObservedHeadChanged},
		{"recording-failure", rpc.ErrRecordingFailed, parent, rpc.ErrRecordingFailed},
	} {
		t.Run(test.name, func(t *testing.T) {
			hashReads := 0
			var numberReads atomic.Int32
			reads := tailHeaderReads{
				number: func(_ context.Context, _ string) (domain.BlockRef, error) {
					if test.numberErr != nil {
						return domain.BlockRef{}, test.numberErr
					}
					if numberReads.Add(1) > 1 {
						return domain.BlockRef{}, evm.ErrPinnedBlockMismatch
					}
					return wrong, nil
				},
				hash: func(_ context.Context, hash string) (domain.BlockRef, error) {
					hashReads++
					if hash != parent.Hash {
						t.Fatalf("requested %q instead of parent %q", hash, parent.Hash)
					}
					return test.hashRef, nil
				},
			}
			tail, err := pinObservedTail(t.Context(), base, head, reads)
			if !errors.Is(err, test.want) {
				t.Fatalf("tail = %v, error = %v, want %v", tail, err, test.want)
			}
			if test.want == nil && tail[parent.Number] != parent {
				t.Fatalf("pinned parent missing: %v", tail)
			}
			if (hashReads == 0) != errors.Is(test.want, rpc.ErrRecordingFailed) {
				t.Fatalf("hash reads = %d", hashReads)
			}
		})
	}
}
