package service

import (
	"context"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

func (s *Service) currentReferenceFresh(ref domain.SnapshotRef) bool {
	return bootstrap.CheckTimestampMS(ref.Block.TimestampMS, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ref.Block.ChainKey)) == nil
}

// A caller must also check canServeReference after building its response.
func (s *Service) currentBootstrap(store *reducer.Store) (journal.Bootstrap, bool) {
	boot, err := store.Bootstrap()
	return boot, err == nil && s.currentReferenceFresh(boot.Snapshot.Reference)
}

// Check the committed control-plane projection without reading the chain
// actor's mutable lease or holding a reducer lock across I/O.
func (s *Service) canServeReference(ctx context.Context, ref domain.SnapshotRef) bool {
	store := s.stores[ref.Block.ChainKey]
	if s.closed.Load() || store == nil || !s.currentReferenceFresh(ref) {
		return false
	}
	if s.cfg.Config.Journal.Transport == "kafka" {
		s.lifecycleMu.Lock()
		pg := s.control
		s.lifecycleMu.Unlock()
		if pg == nil {
			return false
		}
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(s.cfg.Config.Control.RenewalMS)*time.Millisecond)
		defer cancel()
		lease := control.Lease{
			Chain:       ref.Block.ChainKey,
			Holder:      s.cfg.Config.Control.InstanceID,
			Owner:       ref.OwnerService,
			Assignment:  ref.OwnerAssignmentVersion,
			WriterEpoch: ref.WriterEpoch,
		}
		if pg.CheckCommittedReference(ctx, lease, ref) != nil {
			return false
		}
	}
	// The chain may have advanced, revoked its scope, or expired while the
	// control plane was checked.
	current, ready := store.CurrentReference()
	return ready && current == ref && ctx.Err() == nil && !s.closed.Load() && s.currentReferenceFresh(ref)
}

func (s *Service) hasReadyChain(ctx context.Context) bool {
	if s.cfg.Config.Journal.Transport != "kafka" {
		for _, store := range s.stores {
			if ref, ready := store.CurrentReference(); ready && s.currentReferenceFresh(ref) {
				return true
			}
		}
		return false
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	results := make(chan bool, len(s.stores))
	for _, store := range s.stores {
		go func() {
			ref, ready := store.CurrentReference()
			results <- ready && s.canServeReference(ctx, ref)
		}()
	}
	for range s.stores {
		select {
		case ready := <-results:
			if ready && ctx.Err() == nil {
				return true
			}
		case <-ctx.Done():
			return false
		}
	}
	return false
}
