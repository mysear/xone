package service

import (
	"context"
	"errors"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// Only initializeChain enables exclusions. An ordinary repair, fork or
// explicit admission starts with a zero limit even on an empty store.
type initialDeferrals struct {
	limit    uint64
	next     []string
	deferred []recoveryFailure
}

func (s *Service) initialBaseline(ctx context.Context, chain config.Chain, attempt *baselineAttempt) error {
	d := &attempt.initial
	if limit := chain.MaxInitialPoolDeferrals; limit != nil && *limit < initialOwnerPoolLimit &&
		!attempt.deadline.IsZero() && chain.DynamicCatalog == nil && s.catalogRuntime[chain.Key] == nil && s.source == nil {
		d.limit = *limit
	}
	for {
		// Consume the previous plan once. Only a new, indexed pool failure
		// can produce another plan. All prior capture defers run before retry.
		requested := d.next
		d.next = nil
		err := s.reanchorAttempt(ctx, chain, false, requested, nil, attempt)
		if err == nil || len(d.next) == 0 || attempt.publishing {
			return err
		}
		store := s.stores[chain.Key]
		if store.DurableRef() != (domain.SnapshotRef{}) || store.ReorgPending() || store.ReorgRevoked() ||
			hasInitialScopeFloor(s.session(chain.Key)) {
			return err
		}
		prior, checkErr := store.PriorPoolIDs()
		if checkErr != nil {
			return errors.Join(err, checkErr)
		}
		if len(prior) != 0 {
			return err
		}
		ledger, checkErr := store.ScopeState()
		if checkErr != nil {
			return errors.Join(err, checkErr)
		}
		if len(ledger) != 0 {
			return err
		}
		if expired := attempt.check(ctx); expired != nil {
			s.observeRecoveryResult(chain.Key, expired, nil)
			return expired
		}
	}
}

func hasInitialScopeFloor(w *writerSession) bool {
	return w != nil && (w.floor != (domain.SnapshotRef{}) || w.expiredFloor != nil ||
		w.reorgUnresolved != "" || w.lease.JournalSeq != 0 || w.lease.Generation != 0)
}

// Carry only identities from the actual selected batch, never state, and
// never backfill a vacancy with a lower-priority pool outside that batch.
func (d *initialDeferrals) exclude(pools []config.PoolConfig, failed int, err error) {
	if uint64(len(d.deferred)) >= d.limit || len(pools) < 2 || len(pools) > initialOwnerPoolLimit {
		return
	}
	switch err.Error() {
	case "RPC_HTTP_500", "RPC_HTTP_502", "RPC_HTTP_503", "RPC_HTTP_504", "RPC_ERROR_-32603":
		if rpc.Classify(err) != rpc.Transient {
			return
		}
	case "RPC_NULL_RESULT", "RPC_ERROR_3":
		// Code 3 may also identify a missing pinned block, not a revert.
		if rpc.Classify(err) != rpc.Unavailable || rpc.IsMissingBlockControl(err) {
			return
		}
	default:
		return
	}
	p := pools[failed]
	if _, known := domain.Protocol(p.Protocol); !known || (domain.ValidateEVMAddress(p.ID) != nil && !domain.ValidSingletonHistoryPoolID(p.ID)) {
		return
	}
	d.deferred = append(d.deferred, recoveryFailure{PoolID: p.ID, Protocol: p.Protocol, Code: recoveryCode(err, true)})
	for i, pool := range pools {
		if i != failed {
			d.next = append(d.next, pool.ID)
		}
	}
}
