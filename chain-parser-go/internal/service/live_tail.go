package service

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func readPinnedParent(ctx context.Context, child, observed domain.BlockRef, read func(context.Context, string) (domain.BlockRef, error)) (domain.BlockRef, error) {
	pinned := func(parent domain.BlockRef) error {
		if parent.ChainKey != child.ChainKey || parent.Number != child.Number-1 || parent.Hash == "" ||
			!strings.EqualFold(child.ParentHash, parent.Hash) {
			return evm.ErrPinnedBlockMismatch
		}
		return nil
	}
	if observed.ChainKey != child.ChainKey || observed.Number != child.Number-1 ||
		observed.Hash == "" || strings.EqualFold(child.ParentHash, observed.Hash) {
		return observed, pinned(observed)
	}
	// The prefetched height is on another branch. Retry only this height
	// with the child's parent hash inside provider validation.
	parent, err := read(evm.WithBlockReferenceCheck(ctx, pinned), fmt.Sprintf("0x%x", child.Number-1))
	if err != nil {
		return domain.BlockRef{}, err
	}
	return parent, pinned(parent)
}

func pinObservedTail(ctx context.Context, base, head domain.BlockRef, read func(context.Context, string) (domain.BlockRef, error)) (map[uint64]domain.BlockRef, error) {
	if head.ChainKey != base.ChainKey || head.Number <= base.Number || head.Hash == "" || base.Hash == "" {
		return nil, errObservedHeadChanged
	}
	tail := map[uint64]domain.BlockRef{head.Number: head}
	child := head
	for child.Number-base.Number > 1 {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		// Read bounded batches. Match the descending parent links before
		// admitting any block from a batch into the pinned tail.
		count := min(child.Number-base.Number-1, 4)
		parents, err := prefetchTailHeaders(ctx, child.Number, count, read)
		if err != nil {
			return nil, err
		}
		for _, observed := range parents {
			parent, err := readPinnedParent(ctx, child, observed, read)
			if errors.Is(err, evm.ErrPinnedBlockMismatch) {
				return nil, errObservedHeadChanged
			}
			if err != nil {
				return nil, err
			}
			if !child.Extends(parent) {
				return nil, errObservedHeadChanged
			}
			tail[parent.Number] = parent
			child = parent
		}
	}
	if !child.Extends(base) {
		return nil, errObservedHeadChanged
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return tail, nil
}

// The caller bounds the number of tail blocks by startup.max_tail_blocks.
// All header probes share one deadline and one raw observation.
func (s *Service) readObservedTail(ctx context.Context, ch config.Chain, adapter *evm.Adapter, base, head domain.BlockRef) (map[uint64]domain.BlockRef, error) {
	if head.Hash != "" && base.Hash != "" && head.Extends(base) {
		return map[uint64]domain.BlockRef{head.Number: head}, ctx.Err()
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	reader := evm.TailHeaderReader{Adapter: adapter}
	writer := s.session(ch.Key)
	var tail map[uint64]domain.BlockRef
	err := s.rawMaintenance.Observe(ctx, ch.Key, RawObserveHeader, func(source context.Context) error {
		var err error
		tail, err = pinObservedTail(source, base, head, func(probe context.Context, tag string) (domain.BlockRef, error) {
			return readHeaderWithLease(probe, reader, writer, tag)
		})
		return err
	})
	if err != nil {
		return nil, err
	}
	return tail, nil
}
