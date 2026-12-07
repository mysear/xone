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

var errObservedTailFork = errors.New("INGEST_OBSERVED_TAIL_FORK")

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
	child, err := pinTailThrough(ctx, head, base.Number+1, tail, read)
	if err != nil {
		return nil, err
	}
	if child.ParentHash != base.Hash {
		return tail, errObservedTailFork
	}
	if !child.Extends(base) {
		return nil, errObservedHeadChanged
	}
	return tail, nil
}

// pinTailThrough extends a pinned branch down to height, inclusive.
func pinTailThrough(ctx context.Context, child domain.BlockRef, height uint64, tail map[uint64]domain.BlockRef, read func(context.Context, string) (domain.BlockRef, error)) (domain.BlockRef, error) {
	if child.Number < height {
		return domain.BlockRef{}, errObservedHeadChanged
	}
	for child.Number > height {
		if err := ctx.Err(); err != nil {
			return domain.BlockRef{}, err
		}
		if parent, known := tail[child.Number-1]; known {
			if !child.Extends(parent) {
				return domain.BlockRef{}, errObservedHeadChanged
			}
			child = parent
			continue
		}
		// Read bounded batches. Match the descending parent links before
		// admitting any block from a batch into the pinned tail.
		count := min(child.Number-height, 4)
		parents, err := prefetchTailHeaders(ctx, child.Number, count, read)
		if err != nil {
			return domain.BlockRef{}, err
		}
		for _, observed := range parents {
			parent, err := readPinnedParent(ctx, child, observed, read)
			if errors.Is(err, evm.ErrPinnedBlockMismatch) {
				return domain.BlockRef{}, errObservedHeadChanged
			}
			if err != nil {
				return domain.BlockRef{}, err
			}
			if !child.Extends(parent) {
				return domain.BlockRef{}, errObservedHeadChanged
			}
			tail[parent.Number] = parent
			child = parent
		}
	}
	return child, ctx.Err()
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
	var observedErr error
	err := s.rawMaintenance.Observe(ctx, ch.Key, RawObserveHeader, func(source context.Context) error {
		tail, observedErr = pinObservedTail(source, base, head, func(probe context.Context, tag string) (domain.BlockRef, error) {
			return readHeaderWithLease(probe, reader, writer, tag)
		})
		if errors.Is(observedErr, errObservedTailFork) {
			// The branch was observed successfully and disproves continuity
			// with the published tip. Commit the observation before recovery.
			return nil
		}
		return observedErr
	})
	if err != nil {
		return nil, err
	}
	return tail, observedErr
}
