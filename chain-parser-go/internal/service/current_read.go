package service

import (
	"context"
	"errors"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

func configuredChainPositions(chains []config.Chain) map[string]int {
	positions := make(map[string]int, len(chains))
	for i := range chains {
		positions[chains[i].Key] = i
	}
	return positions
}

// Index the positions, not the age limits. A full probe or scrape can then
// read the current global and per-chain limits in linear time.
func (s *Service) maxBaselineAgeMS(key string) uint64 {
	cfg := &s.cfg.Config
	i, ok := s.chainPositions[key]
	if !ok || i >= len(cfg.Chains) || cfg.Chains[i].Key != key {
		return cfg.MaxBaselineAgeMS(key)
	}
	if age := cfg.Chains[i].MaxStateAgeMS; age != nil {
		return min(cfg.Startup.MaxAge, *age)
	}
	return cfg.Startup.MaxAge
}

func (s *Service) currentReferenceFresh(ref domain.SnapshotRef) bool {
	return s.referenceAgeReason(ref) == ""
}

func (s *Service) referenceAgeReason(ref domain.SnapshotRef) string {
	switch bootstrap.CheckTimestampMS(ref.Block.TimestampMS, uint64(time.Now().UnixMilli()), s.maxBaselineAgeMS(ref.Block.ChainKey)) {
	case nil:
		return ""
	case bootstrap.ErrBaselineFuture:
		return "BASELINE_FUTURE_TIMESTAMP"
	case bootstrap.ErrBaselineTooOld:
		return "BASELINE_TOO_OLD"
	default:
		return "STATE_UNAVAILABLE"
	}
}

// A caller must also check canServeReference after building its response.
func (s *Service) currentBootstrap(store *reducer.Store) (journal.Bootstrap, bool) {
	boot, err := store.Bootstrap()
	return boot, err == nil && s.currentReferenceFresh(boot.Snapshot.Reference)
}

func (s *Service) canServeReference(ctx context.Context, ref domain.SnapshotRef) bool {
	return s.referenceReason(ctx, ref) == ""
}

func (s *Service) referenceReason(ctx context.Context, ref domain.SnapshotRef) string {
	current, reason := s.checkedHead(ctx, ref)
	if reason == "" && current != ref {
		return "STATE_UNAVAILABLE"
	}
	return reason
}

// Check the committed control-plane projection of ref without holding a reducer
// lock across I/O. A different head is only a retry hint, never authorization.
func (s *Service) checkedHead(ctx context.Context, ref domain.SnapshotRef) (domain.SnapshotRef, string) {
	store := s.stores[ref.Block.ChainKey]
	if s.closed.Load() || store == nil {
		return domain.SnapshotRef{}, "STATE_UNAVAILABLE"
	}
	if reason := s.referenceAgeReason(ref); reason != "" {
		return domain.SnapshotRef{}, reason
	}
	if s.cfg.Config.Journal.Transport == "kafka" {
		check := s.checkCommittedReference
		if check == nil {
			s.lifecycleMu.Lock()
			pg := s.control
			s.lifecycleMu.Unlock()
			if pg == nil {
				return domain.SnapshotRef{}, "WRITER_UNAVAILABLE"
			}
			check = pg.CheckCommittedReference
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
		if err := check(ctx, lease, ref); err != nil {
			if ctx.Err() == context.DeadlineExceeded || errors.Is(err, context.DeadlineExceeded) {
				return domain.SnapshotRef{}, "PROBE_TIMEOUT"
			}
			return domain.SnapshotRef{}, "WRITER_UNAVAILABLE"
		}
	}
	// The chain may have advanced, revoked its scope, or expired while the
	// control plane was checked.
	current, ready := store.CurrentReference()
	if ctx.Err() == context.DeadlineExceeded {
		return current, "PROBE_TIMEOUT"
	}
	if !ready || ctx.Err() != nil || s.closed.Load() {
		return current, "STATE_UNAVAILABLE"
	}
	return current, s.referenceAgeReason(ref)
}

// A queued writer can commit a child between Current's pool copy and the
// readiness check. Retry once, only for that exact child under the same fences.
func (s *Service) checkedSnapshot(ctx context.Context, snapshot domain.Snapshot) (domain.Snapshot, bool) {
	ref := snapshot.Reference
	head, reason := s.checkedHead(ctx, ref)
	if reason != "" || head == ref {
		return snapshot, reason == ""
	}
	if !head.Block.Extends(ref.Block) || head.JournalSeq <= ref.JournalSeq {
		return snapshot, false
	}
	ref.Block = head.Block
	ref.JournalSeq++
	if head != ref {
		return snapshot, false
	}
	next, ready := s.stores[head.Block.ChainKey].Current()
	if !ready || next.Reference != head || !s.canServeReference(ctx, head) {
		return snapshot, false
	}
	return next, true
}

type chainReadiness struct {
	ChainKey string `json:"chainKey"`
	Ready    bool   `json:"ready"`
	Reason   string `json:"reason"`
}

func (s *Service) readinessReason(ctx context.Context, store *reducer.Store) string {
	ref, ready := store.CurrentReference()
	if !ready {
		// A durable anchor alone cannot tell suspension from an expired
		// local authority deadline. Neither is safe to serve.
		if store.DurableRef().OnlineGeneration == 0 {
			return "NO_BASELINE"
		}
		return "STATE_UNAVAILABLE"
	}
	if s.cfg.Config.Journal.Transport == "kafka" {
		return s.referenceReason(ctx, ref)
	}
	return s.referenceAgeReason(ref)
}

func (s *Service) hasReadyChain(ctx context.Context) bool {
	if s.cfg.Config.Journal.Transport != "kafka" {
		for _, store := range s.stores {
			if s.readinessReason(ctx, store) == "" {
				return true
			}
		}
		return false
	}
	return s.probeChains(ctx, nil)
}

// A nil report requests the global any-ready check, which can stop at the
// first success. Otherwise only the caller writes results, in request order.
func (s *Service) probeChains(ctx context.Context, report []chainReadiness) bool {
	ctx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	type result struct {
		index  int
		reason string
	}
	n := len(report)
	if report == nil {
		n = len(s.cfg.Config.Chains)
	}
	// Queue the deadline behind completed probes. Late workers can exit
	// even if their authority check ignores cancellation.
	results := make(chan result, n+1)
	stop := context.AfterFunc(ctx, func() { results <- result{index: -1} })
	defer stop()
	for i := range n {
		var key string
		if report == nil {
			key = s.cfg.Config.Chains[i].Key
		} else {
			key = report[i].ChainKey
			report[i] = chainReadiness{ChainKey: key, Reason: "PROBE_TIMEOUT"}
		}
		store := s.stores[key]
		go func() {
			if ctx.Err() != nil {
				return
			}
			reason := s.readinessReason(ctx, store)
			if ctx.Err() == nil {
				results <- result{i, reason}
			}
		}()
	}
	anyReady := false
	for range n {
		r := <-results
		if r.index < 0 {
			break
		}
		ready := r.reason == ""
		if report == nil {
			if ready {
				return ctx.Err() == nil
			}
			continue
		}
		report[r.index].Ready = ready
		report[r.index].Reason = r.reason
		anyReady = anyReady || ready
	}
	return anyReady
}
