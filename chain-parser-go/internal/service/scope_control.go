package service

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"sort"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

type poolScopeRequest struct {
	PoolIDs            []string `json:"pool_ids"`
	ExpectedGeneration uint64   `json:"expected_online_generation"`
	// Only the private gRPC operation accepts a full watermark.
	expectedReference *domain.SnapshotRef
}

type poolScopeResult struct {
	Reference                 domain.SnapshotRef
	PoolIDs                   []string
	StrictHistoricalBankProof bool
}

type poolScopeFailure struct {
	status             int
	reason             string
	retainedScopeReady *bool
}

// ensurePoolScope admits only configured identities. Discovery candidates must
// pass their version-specific current-state admission before entering this list.
// A control request never publishes its own online generation or history state.
func (s *Service) ensurePoolScope(w http.ResponseWriter, r *http.Request) {
	write := func(code int, value any) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(code)
		_ = json.NewEncoder(w).Encode(value)
	}
	var request poolScopeRequest
	decoder := json.NewDecoder(http.MaxBytesReader(w, r.Body, int64(s.cfg.Config.API.MaxBody)))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&request) != nil || decoder.Decode(new(any)) != io.EOF {
		write(400, map[string]any{"error": "INVALID_POOL_SCOPE", "ready": false})
		return
	}
	result, failure := s.admitPoolScope(r.Context(), r.PathValue("chain"), request)
	if failure != nil {
		if failure.status != 0 {
			body := map[string]any{"error": failure.reason, "ready": false}
			if failure.retainedScopeReady != nil {
				body["retained_scope_ready"] = *failure.retainedScopeReady
			}
			write(failure.status, body)
		}
		return
	}
	write(200, map[string]any{"ready": true, "scope": "PARSER_STATE_SCOPE", "pool_ids": result.PoolIDs, "snapshot_ref": result.Reference, "history_blocks_readiness": false, "strict_historical_bank_proof": result.StrictHistoricalBankProof})
}

func (s *Service) admitPoolScope(parent context.Context, key string, request poolScopeRequest) (poolScopeResult, *poolScopeFailure) {
	fail := func(code int, reason string) (poolScopeResult, *poolScopeFailure) {
		return poolScopeResult{}, &poolScopeFailure{status: code, reason: reason}
	}
	if len(request.PoolIDs) == 0 || len(request.PoolIDs) > 1024 {
		return fail(400, "INVALID_POOL_SCOPE")
	}
	var selected *config.Chain
	for i := range s.cfg.Config.Chains {
		if s.cfg.Config.Chains[i].Key == key {
			selected = &s.cfg.Config.Chains[i]
			break
		}
	}
	if selected == nil {
		return fail(404, "UNKNOWN_CHAIN")
	}
	ctx, finish, err := s.beginOperation(parent)
	if err != nil {
		return fail(503, "SERVICE_CLOSED")
	}
	defer finish()
	seen := map[string]bool{}
	for _, id := range request.PoolIDs {
		if seen[id] || id == "" {
			return fail(400, "INVALID_POOL_SCOPE")
		}
		seen[id] = true
	}
	actor := s.chainLock(key)
	if !actor.TryLock() {
		return fail(429, "CHAIN_ACTOR_BUSY")
	}
	defer actor.Unlock()
	if s.closed.Load() {
		return fail(503, "SERVICE_CLOSED")
	}
	store := s.stores[key]
	reference := store.DurableRef()
	if request.ExpectedGeneration == 0 || request.ExpectedGeneration != reference.OnlineGeneration {
		return fail(409, "POOL_SCOPE_GENERATION_CHANGED")
	}
	var fixed *domain.BlockRef
	if expected := request.expectedReference; expected != nil {
		// Generation alone does not fence a later block or a writer handoff.
		// Qualify the durable pre-admission watermark under the same actor
		// that may publish the expanded scope.
		if *expected != reference || reference.OwnerService != selected.Owner ||
			reference.OwnerAssignmentVersion != selected.Assignment {
			return fail(409, "POOL_SCOPE_REFERENCE_CHANGED")
		}
		owner := s.captureRuntimeOwner(*selected)
		if !owner.Valid || owner.Ref != reference || !s.canServeReference(ctx, reference) {
			return fail(503, "POOL_SCOPE_NOT_READY")
		}
		fixed = &expected.Block
	}
	// Resolve dynamic admissions only after fencing the expected generation.
	catalog := map[string]bool{}
	for _, pool := range s.runtimeCatalogChain(*selected).Pools {
		catalog[pool.ID] = true
	}
	for _, id := range request.PoolIDs {
		if !catalog[id] {
			return fail(404, "POOL_NOT_IN_ADMITTED_CATALOG")
		}
	}
	current, ready := store.Current()
	previousRef := current.Reference
	hadFreshScope := ready && bootstrap.CheckFresh(current, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(key)) == nil
	if fixed != nil && (!hadFreshScope || previousRef != reference) {
		return fail(503, "POOL_SCOPE_NOT_READY")
	}
	missing := false
	present := map[string]bool{}
	for _, pool := range current.Pools {
		present[pool.PoolID] = true
	}
	for _, id := range request.PoolIDs {
		if !present[id] {
			missing = true
		}
	}
	if missing || !hadFreshScope {
		restoreCtx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		defer cancel()
		if err := s.reanchorScopeAt(restoreCtx, *selected, false, request.PoolIDs, fixed); err != nil {
			retained, live := store.Current()
			pending, pendingErr := store.Prepared()
			owner := s.captureRuntimeOwner(*selected)
			if hadFreshScope && live && owner.Valid && owner.Ref == previousRef && retained.Reference == previousRef && pendingErr == nil && pending == nil && !store.NeedsReopen() && bootstrap.CheckFresh(retained, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(key)) == nil {
				// An unchanged local cursor cannot qualify a contradicted anchor.
				conflict := fixed != nil && (errors.Is(err, evm.ErrPinnedBlockMismatch) ||
					errors.Is(err, ingest.ErrFactoryStale) || err.Error() == "ANCHOR_REORGED")
				requireAuthority := fixed != nil || s.cfg.Config.Journal.Transport == "kafka"
				retainedReady := !conflict && (!requireAuthority || s.canServeReference(ctx, retained.Reference))
				return poolScopeResult{}, &poolScopeFailure{status: 503, reason: "POOL_SCOPE_RESTORE_FAILED", retainedScopeReady: &retainedReady}
			}
			if old, ok := store.Current(); ok {
				_ = s.revokeScope(restoreCtx, *selected, old)
			}
			store.Suspend()
			_ = s.revokeRuntimeSources(restoreCtx, *selected, nil)
			return fail(503, "POOL_SCOPE_RESTORE_FAILED")
		}
		current, ready = store.Current()
	}
	if !ready || bootstrap.CheckFresh(current, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(key)) != nil {
		return fail(503, "POOL_SCOPE_NOT_READY")
	}
	actual := map[string]domain.Pool{}
	for _, p := range current.Pools {
		actual[p.PoolID] = p
	}
	for _, id := range request.PoolIDs {
		if _, ok := actual[id]; !ok {
			return fail(503, "POOL_SCOPE_DEPENDENCIES_INCOMPLETE")
		}
	}
	// Re-read after source work: cancellation/fencing cannot return a stale handle.
	if ctx.Err() != nil {
		return fail(0, "SERVICE_CLOSED")
	}
	final, ok := store.Current()
	owner := s.captureRuntimeOwner(*selected)
	if !ok || final.Reference != current.Reference || !owner.Valid || owner.Ref != current.Reference {
		return fail(409, "POOL_SCOPE_GENERATION_CHANGED")
	}
	sort.Strings(request.PoolIDs)
	if !s.canServeReference(ctx, current.Reference) {
		return fail(503, "POOL_SCOPE_NOT_READY")
	}
	return poolScopeResult{Reference: current.Reference, PoolIDs: request.PoolIDs}, nil
}
