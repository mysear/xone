package service

import (
	"context"
	"errors"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

// Shared resources are opened before this call. A failed chain attempt must not
// prevent independent chains from acquiring and publishing their own baseline.
// false, nil denotes a legitimate writer standby, not an ignored source error.
func (s *Service) initializeChain(ctx context.Context, chain config.Chain, actor *chainActor) (bool, error) {
	if s.control != nil {
		budget := min(s.cfg.Config.Control.RenewalMS, s.cfg.Config.Journal.TimeoutMS)
		check, cancel := context.WithTimeout(ctx, time.Duration(budget)*time.Millisecond)
		peerOwnsLease := s.checkStandbyAuthority(check, chain) == nil
		cancel()
		if peerOwnsLease {
			s.stores[chain.Key].Suspend()
			s.startStandby(chain, actor)
			return false, nil
		}
	}
	if err := s.waitInitialProbe(ctx, chain.Key); err != nil {
		return false, err
	}
	if s.control != nil {
		session, err := s.openSession(ctx, chain)
		if err != nil {
			if errors.Is(err, control.ErrLeaseNotOwned) {
				s.stores[chain.Key].Suspend()
				s.startStandby(chain, actor)
				return false, nil
			}
			return false, err
		}
		s.setSession(chain.Key, session)
	}
	// Probe readiness and lease/prepared-journal recovery precede collection.
	// Both identity checks and the subsequent reads share one attempt.
	attempt := newBaselineAttempt(chain)
	if a := s.adapters[chain.Key]; a != nil {
		read, cancel := attempt.limit(ctx)
		defer cancel()
		identity := func(observe context.Context) error { return a.Client.VerifyEVM(observe, chain.Key, chain.Genesis) }
		var err error
		if s.rawMaintenance != nil {
			err = s.rawMaintenance.Observe(read, chain.Key, RawObserveIdentity, identity)
		} else {
			err = identity(read)
		}
		if expired := attempt.check(read); expired != nil {
			err = expired
		}
		if err != nil {
			// The shared attempt ended before reanchorAttempt could record it.
			// No pool was read, even if the preceding attempt failed in one.
			s.observeRecoveryResult(chain.Key, err, nil)
			return false, err
		}
	}
	return true, s.initialBaseline(ctx, chain, attempt)
}

func chainFailureFields(key string, cause error) map[string]any {
	fields := map[string]any{"chain_key": key, "error_code": cause.Error()}
	if phase, reason, ok := rpc.NetworkFailureDetails(cause); ok {
		fields["rpc_phase"], fields["rpc_reason"] = phase, reason
	}
	return fields
}

// Revocation and writer cleanup are shared by startup and ordinary polling.
// Reanchor verifies identity again before state collection, so Tick can repair a
// source rejected at startup without ever publishing from an unverified source.
func (s *Service) failChain(ctx context.Context, chain config.Chain, cause error, event string) {
	stopping := (event == "chain_sync_failed" || event == "chain_start_failed") && s.traceResult(ctx, cause) == errShutdownCancelled
	if ctx.Err() != nil {
		cleanup, cancel := context.WithTimeout(context.Background(), time.Second)
		defer cancel()
		ctx = cleanup
	}
	// A failed source read must revoke other replicas as well. Only later
	// independent fork confirmation may advance canonical epoch.
	if current, ready := s.stores[chain.Key].Current(); ready {
		if err := s.revokeScope(ctx, chain, current); err != nil {
			s.log.Event("error", "scope_revocation_failed", map[string]any{"chain_key": chain.Key, "error_code": err.Error()})
		}
	}
	s.stores[chain.Key].Suspend()
	if err := s.revokeRuntimeSources(ctx, chain, nil); err != nil {
		s.log.Event("error", "source_revocation_failed", map[string]any{"chain_key": chain.Key, "error_code": err.Error()})
	}
	if tracker := s.rawSources[chain.Key]; tracker != nil {
		if err := tracker.quarantine("SOURCE_COLLECTION_FAILED", chain.Key); err != nil {
			s.log.Event("error", "source_dlq_failed", map[string]any{"chain_key": chain.Key, "error_code": "SOURCE_DLQ_WRITE"})
		}
	}
	if w := s.takeSession(chain.Key); w != nil {
		w.close()
	}
	if stopping {
		s.log.Event("info", "chain_sync_cancelled", map[string]any{"chain_key": chain.Key, "reason": "shutdown"})
		return
	}
	s.lastError.Add(1)
	fields := chainFailureFields(chain.Key, cause)
	var witness *evm.NativeWitnessError
	if errors.As(cause, &witness) {
		fields["witness_phase"], fields["witness_index"] = witness.Phase, witness.WitnessIndex
		fields["block_tag"], fields["witness_error_class"] = witness.HeightTag, witness.Class
	}
	if errors.Is(cause, rpc.ErrRecordingFailed) && errors.Is(cause, ingest.ErrBudget) {
		fields["recording_error_code"] = ingest.ErrBudget.Error()
	}
	s.log.Event("error", event, fields)
}
