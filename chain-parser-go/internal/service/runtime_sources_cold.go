package service

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"strings"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
)

// A cold scan only produces candidate evidence and a private selection. The
// normal owner baseline is the first point at which pool state may be served.
func (s *Service) prepareColdRuntimeScope(ctx context.Context, chain config.Chain, head domain.BlockRef) (*RuntimeScopeSelection, error) {
	catalog := s.catalogRuntime[chain.Key]
	if catalog == nil {
		return nil, nil
	}
	if w := s.session(chain.Key); w != nil {
		if err := w.heartbeat(ctx); err != nil {
			return nil, err
		}
		deadline := w.renewed.Add(time.Duration(w.cfg.Config.Control.LeaseTTLMS-w.cfg.Config.Control.MinCommitMS) * time.Millisecond)
		var cancel context.CancelFunc
		ctx, cancel = context.WithDeadline(ctx, deadline)
		defer cancel()
	}
	base := s.stores[chain.Key].DurableRef()
	anchor := ingest.CatalogAnchor{Chain: chain.Key, Height: head.Number, Hash: head.Hash, Generation: max(1, base.OnlineGeneration)}
	var frozen FrozenCatalogScope
	err := s.rawMaintenance.Observe(ctx, chain.Key, RawObserveProbe, func(observed context.Context) error {
		if err := s.verifyRuntimeAnchor(observed, chain, head); err != nil {
			return err
		}
		var err error
		frozen, err = s.coldCatalogEntries(observed, chain, head, anchor)
		return err
	})
	if err != nil || len(frozen.Entries) == 0 {
		return nil, err
	}
	return &RuntimeScopeSelection{Chain: chain.Key, Owner: chain.Owner, Assignment: chain.Assignment, Base: base, Frozen: frozen, seedAnchor: &head}, nil
}

func (s *Service) coldCatalogEntries(ctx context.Context, chain config.Chain, head domain.BlockRef, anchor ingest.CatalogAnchor) (FrozenCatalogScope, error) {
	r := s.catalogRuntime[chain.Key]
	ctx, done, revision, err := r.operation(ctx)
	if err != nil {
		return FrozenCatalogScope{}, err
	}
	defer done()
	client, err := r.selectAnchorClient(ctx, anchor)
	if err != nil {
		return FrozenCatalogScope{}, err
	}
	result := FrozenCatalogScope{Anchor: anchor, Revision: revision}
	staged := map[string]RuntimeCatalogEntry{}
	options := r.factoryOptions(client)
	// Match the initial scope limit while still checking later candidates
	// if earlier pools are waiting for initialization.
	initialPools := min(initialOwnerPoolLimit, r.options.Config.MaxPools)
	var order *startupOrder
	options.VerifyCurrent = func(ctx context.Context, a ingest.CatalogAnchor) error {
		if a != anchor || !r.seedRevisionValid(revision, anchor.Hash) {
			return ingest.ErrFactoryStale
		}
		return r.verifyAnchor(ctx, client, a)
	}
	options.ReadCurrent = func(ctx context.Context, c ingest.FactoryCandidate, a ingest.CatalogAnchor) (ingest.PoolAdmission, error) {
		if len(staged) >= initialPools {
			return ingest.PoolAdmission{}, ingest.ErrFactoryCandidateDeferred
		}
		entry, err := r.readCurrent(ctx, client, c, a)
		if err == nil {
			staged[c.ID] = entry
		}
		return entry.Admission, err
	}
	options.Publish = func(ctx context.Context, batch ingest.CatalogBatch) error {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if order != nil {
			// Scheduling must not change the order of the published scope.
			sort.Slice(batch.Entries, func(i, j int) bool {
				return batch.Entries[i].Candidate.LogIndex < batch.Entries[j].Candidate.LogIndex
			})
		}
		for _, admission := range batch.Entries {
			entry, ok := staged[admission.Candidate.ID]
			if !ok || entry.Admission != admission || admission.At != anchor {
				return ingest.ErrFactoryAdmission
			}
			result.Entries = append(result.Entries, entry)
		}
		return nil
	}
	discovery, err := ingest.NewFactoryDiscovery(options)
	if err != nil {
		return FrozenCatalogScope{}, err
	}
	admit := func(b ingest.FactoryBlock) error {
		candidates, err := discovery.Discover(ctx, b)
		if err != nil || len(candidates) == 0 {
			return err
		}
		r.mu.Lock()
		if !r.seedRevisionValidLocked(revision, b.Anchor.Hash) {
			r.mu.Unlock()
			return ingest.ErrFactoryStale
		}
		err = r.rememberFactoryBlockLocked(ingest.CatalogOnline, b)
		r.mu.Unlock()
		if err != nil {
			return err
		}
		if chain.StartupPriority != nil && len(candidates) > initialPools {
			if order == nil {
				o := newStartupOrder(chain.StartupPriority)
				order = &o
			}
			order.orderCandidates(candidates)
		}
		return discovery.Admit(ctx, ingest.CatalogOnline, anchor, candidates)
	}
	// Reuse verified creation hints across startup attempts and process restarts.
	// Discover rechecks their raw evidence and canonical source at each attempt.
	r.mu.Lock()
	var saved []ingest.FactoryBlock
	for _, block := range r.disk.Blocks {
		if block.Namespace == ingest.CatalogOnline && block.Block.Anchor.Height <= head.Number && !r.revokedLocked(block.Block.Anchor.Hash) {
			saved = append(saved, block.Block)
		}
	}
	r.mu.Unlock()
	sort.SliceStable(saved, func(i, j int) bool { return saved[i].Anchor.Height > saved[j].Anchor.Height })
	window := s.cfg.Config.Startup.MaxTail
	seen := make(map[string]bool)
	for _, block := range saved[:min(len(saved), int(window))] {
		err := admit(block)
		if errors.Is(err, ingest.ErrFactoryStale) && len(result.Entries) == 0 {
			if reconcileErr := s.retireColdOrphan(ctx, chain, block, revision); reconcileErr != nil {
				return result, errors.Join(err, reconcileErr)
			}
			continue
		}
		if err != nil || len(result.Entries) > 0 {
			return result, err
		}
		seen[block.Anchor.Hash] = true
	}
	for current, scanned := head, uint64(0); scanned < window; scanned++ {
		if !seen[current.Hash] {
			if err := s.discoverColdFactoryBlock(ctx, chain, current, admit); err != nil || len(result.Entries) > 0 {
				return result, err
			}
		}
		if current.Number == 0 || scanned+1 == window {
			break
		}
		parent, err := s.adapters[chain.Key].Header(ctx, fmt.Sprintf("0x%x", current.Number-1))
		if err != nil {
			return FrozenCatalogScope{}, err
		}
		if !current.Extends(parent) {
			return FrozenCatalogScope{}, ingest.ErrFactoryStale
		}
		current = parent
	}
	return result, ctx.Err()
}

// A stale error alone is insufficient to discard retained evidence. Confirm a
// different canonical block with the normal fork witness before tombstoning it.
func (s *Service) retireColdOrphan(ctx context.Context, chain config.Chain, block ingest.FactoryBlock, revision uint64) error {
	adapter := s.adapters[chain.Key]
	replacement, err := adapter.Header(ctx, fmt.Sprintf("0x%x", block.Anchor.Height))
	if err != nil {
		return err
	}
	if replacement.ChainKey != chain.Key || replacement.Number != block.Anchor.Height || strings.EqualFold(replacement.Hash, block.Anchor.Hash) {
		return ingest.ErrFactoryStale
	}
	if err = adapter.ConfirmBlock(ctx, replacement); err != nil {
		return err
	}
	if err = ctx.Err(); err != nil {
		return err
	}
	r := s.catalogRuntime[chain.Key]
	r.mu.Lock()
	defer r.mu.Unlock()
	if !r.seedRevisionValidLocked(revision, block.Anchor.Hash) || r.online.Ready || r.history.Ready {
		return ingest.ErrFactoryStale
	}
	if len(r.disk.Revoked) >= r.options.Config.MaxCandidates {
		return ingest.ErrBudget
	}
	if err = r.flushRevokedPinsLocked(); err != nil {
		return err
	}
	previousBlocks, previousRevoked := r.disk.Blocks, r.disk.Revoked
	var kept, removed []catalogSavedBlock
	for _, saved := range previousBlocks {
		if strings.EqualFold(saved.Block.Anchor.Hash, block.Anchor.Hash) {
			removed = append(removed, saved)
		} else {
			kept = append(kept, saved)
		}
	}
	r.disk.Blocks = kept
	r.disk.Revoked = append(previousRevoked, strings.ToLower(block.Anchor.Hash))
	if err = r.saveRevokedPinsLocked(removed); err != nil {
		r.disk.Blocks, r.disk.Revoked = previousBlocks, previousRevoked
		return err
	}
	return r.flushRevokedPinsLocked()
}

func (s *Service) discoverColdFactoryBlock(ctx context.Context, chain config.Chain, ref domain.BlockRef, admit func(ingest.FactoryBlock) error) error {
	r := s.catalogRuntime[chain.Key]
	proof, err := s.readRuntimeCommittedProof(ctx, chain, ref)
	if err != nil {
		return err
	}
	for _, receipt := range proof.Receipts {
		for _, log := range receipt.Logs {
			if !r.observesFactoryCreation(ref.Number, log.Address, log.Topics) {
				continue
			}
			block, err := r.projectHTTPProofContext(ctx, proof)
			if err != nil {
				return err
			}
			raw, err := json.Marshal(proof)
			if err != nil {
				return err
			}
			if int64(len(raw)) > r.options.Config.MaxBytes {
				return ingest.ErrBudget
			}
			// Different independent collectors may retain different evidence
			// envelopes for the same block. Preserve their raw identities.
			owner := ingest.Owner{Chain: chain.Key, Height: ref.Number, Hash: ref.Hash, ProviderID: fmt.Sprintf("cold-start-complete/%x", sha256.Sum256(raw))}
			return r.options.Archive.WithRaw(owner, raw, func(rawRef ingest.RawRef) error {
				block.Raw = rawRef
				return admit(block)
			})
		}
	}
	return ctx.Err()
}

func (r *CatalogRuntime) seedRevisionValid(revision uint64, hash string) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return r.seedRevisionValidLocked(revision, hash)
}

func (r *CatalogRuntime) seedRevisionValidLocked(revision uint64, hash string) bool {
	return !r.closed && !r.blocked && r.revision == revision && !r.revokedLocked(hash)
}

func (s *Service) validateColdRuntimeScope(selection *RuntimeScopeSelection, target domain.Snapshot) error {
	ref, base := target.Reference, selection.Base
	if ref.Block != *selection.seedAnchor || ref.OwnerService != selection.Owner || ref.OwnerAssignmentVersion != selection.Assignment ||
		ref.OnlineGeneration <= base.OnlineGeneration || ref.WriterEpoch < base.WriterEpoch || ref.CanonicalEpoch < base.CanonicalEpoch || ref.JournalSeq <= base.JournalSeq {
		return ingest.ErrFactoryStale
	}
	if ref.CanonicalEpoch == base.CanonicalEpoch && base.Block.ChainKey == ref.Block.ChainKey &&
		(ref.Block.Number < base.Block.Number || ref.Block.Number == base.Block.Number && ref.Block != base.Block) {
		return ingest.ErrFactoryStale
	}
	r := s.catalogRuntime[selection.Chain]
	if r == nil || !r.seedRevisionValid(selection.Frozen.Revision, ref.Block.Hash) {
		return ingest.ErrFactoryStale
	}
	if len(target.Pools) != len(selection.Frozen.Entries) {
		return ingest.ErrFactoryAdmission
	}
	stateDigests := make(map[string]string, len(target.Pools))
	for _, pool := range target.Pools {
		digest, err := catalogPoolStateDigest(selection.Frozen.Anchor, pool)
		if err != nil {
			return err
		}
		stateDigests[pool.PoolID] = digest
	}
	for _, entry := range selection.Frozen.Entries {
		if stateDigests[entry.Config.ID] != entry.Admission.StateDigest {
			return ingest.ErrFactoryAdmission
		}
	}
	return nil
}
