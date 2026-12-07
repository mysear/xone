package service

import (
	"context"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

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
		for _, parent := range parents {
			if parent.Hash == "" || !child.Extends(parent) {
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
