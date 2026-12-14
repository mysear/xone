package service

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/provenance"
	"xone/chain-parser-go/internal/rpc"
)

type beaconOwnerKey struct{}
type beaconOwnerView struct {
	proof                       *provenance.VerifiedExecutionFinality
	checkpointAge, finalizedAge uint64
	hashes                      map[uint64]string
	firstAncestor               domain.BlockRef
}

func (s *Service) beaconContext(ctx context.Context, ch config.Chain) (context.Context, *beaconOwnerView, error) {
	policy := ch.BeaconFinality
	if policy == nil {
		return ctx, nil, nil
	}
	if err := ctx.Err(); err != nil {
		return ctx, nil, err
	}
	proof, err := provenance.ReadOnlineBeaconProof(s.cfg.Resolve(policy.ProofFile), policy.CheckpointRoot)
	if err != nil {
		return ctx, nil, err
	}
	view := &beaconOwnerView{proof: proof, checkpointAge: policy.MaxCheckpointAgeMS, finalizedAge: s.cfg.Config.MaxBaselineAgeMS(ch.Key)}
	if err := view.fresh(); err != nil {
		return ctx, nil, err
	}
	height, hash := proof.ExecutionBlock()
	view.hashes = map[uint64]string{height: hash}
	floor := s.stores[ch.Key].DurableRef().Block
	if floor.ChainKey != "" && (floor.Number > height || floor.Number == height && !strings.EqualFold(hash, floor.Hash)) {
		return ctx, nil, errors.New("BEACON_FINALITY_DURABLE_CONFLICT")
	}
	ctx = evm.WithBeaconExecutionFinality(ctx, proof)
	return context.WithValue(ctx, beaconOwnerKey{}, view), view, ctx.Err()
}
func (v *beaconOwnerView) fresh() error {
	return v.proof.CheckOnlineAge(time.Now(), v.checkpointAge, v.finalizedAge)
}
func (v *beaconOwnerView) check(block domain.BlockRef) error {
	if block.ChainKey != "evm:1" || !strings.EqualFold(v.hashes[block.Number], block.Hash) || block.Hash == "" {
		return errors.New("BEACON_FINALITY_BLOCK_CONFLICT")
	}
	return v.fresh()
}

// Walk backwards through verified execution headers before any short-tail
// publication. This binds every intermediate height to the signed head hash.
func (v *beaconOwnerView) admitTail(ctx context.Context, head, base domain.BlockRef, reads tailHeaderReads) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := v.check(head); err != nil {
		return err
	}
	if base.ChainKey != head.ChainKey || base.Number > head.Number || base.Hash == "" {
		return errors.New("BEACON_FINALITY_PARENT_CONFLICT")
	}
	var ancestors []domain.BlockRef
	if head.Number > base.Number {
		var err error
		ancestors, err = prefetchTailHeaders(ctx, head.Number, head.Number-base.Number-1, reads)
		if err != nil {
			return err
		}
		for i, observed := range ancestors {
			prev, err := readPinnedParent(ctx, head, observed, reads)
			if errors.Is(err, evm.ErrPinnedBlockMismatch) {
				return errors.New("BEACON_FINALITY_PARENT_CONFLICT")
			}
			if err != nil {
				return err
			}
			ancestors[i] = prev
			head = prev
		}
		if !strings.EqualFold(head.ParentHash, base.Hash) || head.TimestampMS < base.TimestampMS {
			return errors.New("BEACON_FINALITY_PARENT_CONFLICT")
		}
	} else if !strings.EqualFold(head.Hash, base.Hash) {
		return errors.New("BEACON_FINALITY_PARENT_CONFLICT")
	}
	// Keep the signed head and previously admitted hashes unchanged on every
	// failed read, ancestry check, cancellation or freshness check.
	hashes := make(map[uint64]string, len(v.hashes)+len(ancestors))
	for height, hash := range v.hashes {
		hashes[height] = hash
	}
	for _, ancestor := range ancestors {
		hashes[ancestor.Number] = ancestor.Hash
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := v.fresh(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	v.hashes = hashes
	// The backwards walk leaves head at the first unpublished child.
	// Retain its verified clock only after the full walk was admitted.
	v.firstAncestor = head
	return nil
}

// Fetch independently verified headers concurrently, retaining their requested
// descending order so admission can follow the pinned head's parent links.
func prefetchTailHeaders(ctx context.Context, head, count uint64, reads tailHeaderReads) ([]domain.BlockRef, error) {
	if count == 0 {
		return nil, ctx.Err()
	}
	numericCtx := ctx
	if deadline, ok := ctx.Deadline(); reads.hash != nil && ok {
		// Reserve part of the caller's deadline for verifying the parent
		// chain by hash if numeric lookups stall.
		var cancel context.CancelFunc
		numericCtx, cancel = context.WithTimeout(ctx, time.Until(deadline)/2)
		defer cancel()
	}
	batch, cancel := context.WithCancel(numericCtx)
	defer cancel()
	ancestors := make([]domain.BlockRef, count)
	jobs := make(chan int)
	var workers sync.WaitGroup
	var failed sync.Once
	var firstErr error
	for range min(4, len(ancestors)) {
		workers.Add(1)
		go func() {
			defer workers.Done()
			for index := range jobs {
				if batch.Err() != nil {
					return
				}
				block, err := reads.number(batch, fmt.Sprintf("0x%x", head-uint64(index)-1))
				if err != nil {
					if reads.hash != nil && !errors.Is(err, rpc.ErrRecordingFailed) {
						// Keep the other observations. The descending
						// walk can read this slot by its child's hash.
						continue
					}
					failed.Do(func() {
						firstErr = err
						cancel()
					})
					return
				}
				ancestors[index] = block
			}
		}()
	}
dispatch:
	for index := range ancestors {
		select {
		case jobs <- index:
		case <-batch.Done():
			break dispatch
		}
	}
	close(jobs)
	workers.Wait()
	if firstErr != nil {
		return nil, firstErr
	}
	return ancestors, ctx.Err()
}
