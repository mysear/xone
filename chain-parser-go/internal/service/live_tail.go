package service

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

var errObservedTailFork = errors.New("INGEST_OBSERVED_TAIL_FORK")

// Only call after the entire branch has been pinned. Timestamps on that
// branch are nondecreasing, so the first block that must be committed is
// sufficient. A stale cursor alone does not imply that this child is stale.
func expiredPinnedTail(base, head, first domain.BlockRef, now, maxAge uint64) bool {
	return head.ChainKey == base.ChainKey && first.Hash != "" && first.Extends(base) &&
		first.Number < head.Number && first.TimestampMS <= head.TimestampMS &&
		bootstrap.CheckTimestampMS(first.TimestampMS, now, maxAge) == bootstrap.ErrBaselineTooOld
}

type tailHeaderReads struct {
	number func(context.Context, string) (domain.BlockRef, error)
	hash   func(context.Context, string) (domain.BlockRef, error)
}

func adapterTailHeaderReads(adapter *evm.Adapter, writer *writerSession) tailHeaderReads {
	reader := evm.TailHeaderReader{Adapter: adapter}
	reads := tailHeaderReads{number: func(ctx context.Context, tag string) (domain.BlockRef, error) {
		return readHeaderWithLease(ctx, reader, writer, tag)
	}}
	if adapter.Chain.BlockIntegrity == evm.ChainNativeCommitmentsV2 {
		reads.hash = func(ctx context.Context, hash string) (domain.BlockRef, error) {
			return readReferenceWithLease(ctx, reader.HeaderByHash, writer, hash)
		}
	}
	return reads
}

func readPinnedParent(ctx context.Context, child, observed domain.BlockRef, reads tailHeaderReads) (domain.BlockRef, error) {
	pinned := func(parent domain.BlockRef) error {
		if parent.ChainKey != child.ChainKey || parent.Number != child.Number-1 || parent.Hash == "" ||
			!strings.EqualFold(child.ParentHash, parent.Hash) || parent.TimestampMS > child.TimestampMS {
			return evm.ErrPinnedBlockMismatch
		}
		return nil
	}
	if pinned(observed) == nil {
		return observed, nil
	}
	probe := evm.WithBlockReferenceCheck(ctx, pinned)
	if reads.hash != nil {
		parent, err := reads.hash(probe, child.ParentHash)
		if errors.Is(err, rpc.ErrRecordingFailed) {
			return domain.BlockRef{}, err
		}
		if err := ctx.Err(); err != nil {
			return domain.BlockRef{}, err
		}
		if err == nil && pinned(parent) == nil {
			return parent, nil
		}
	}
	// Providers without hash lookup can still qualify a matching numeric
	// read through the child's parent hash.
	parent, err := reads.number(probe, fmt.Sprintf("0x%x", child.Number-1))
	if err != nil {
		return domain.BlockRef{}, err
	}
	return parent, pinned(parent)
}

func pinObservedTail(ctx context.Context, base, head domain.BlockRef, reads tailHeaderReads) (map[uint64]domain.BlockRef, error) {
	if head.ChainKey != base.ChainKey || head.Number <= base.Number || head.Hash == "" || base.Hash == "" {
		return nil, errObservedHeadChanged
	}
	tail := map[uint64]domain.BlockRef{head.Number: head}
	child, err := pinTailThrough(ctx, head, base.Number+1, tail, reads)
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
func pinTailThrough(ctx context.Context, child domain.BlockRef, height uint64, tail map[uint64]domain.BlockRef, reads tailHeaderReads) (domain.BlockRef, error) {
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
		parents, err := prefetchTailHeaders(ctx, child.Number, count, reads)
		if err != nil {
			return domain.BlockRef{}, err
		}
		for _, observed := range parents {
			parent, err := readPinnedParent(ctx, child, observed, reads)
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
	reads := adapterTailHeaderReads(adapter, s.session(ch.Key))
	var tail map[uint64]domain.BlockRef
	var observedErr error
	err := s.rawMaintenance.Observe(ctx, ch.Key, RawObserveHeader, func(source context.Context) error {
		tail, observedErr = pinObservedTail(source, base, head, reads)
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
