package service

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type quoteHeadObservation struct {
	SnapshotRef  domain.SnapshotRef `json:"snapshotRef"`
	ObservedHead domain.BlockRef    `json:"observedHead"`
	ObservedAtMS uint64             `json:"observedAtMs"`
}

// Quote replicas can compare their committed bank against a fresh latest-tag
// observation even when online state is built from a safe or finalized tag.
func (s *Service) quoteHead(w http.ResponseWriter, r *http.Request) {
	key := r.PathValue("chain")
	store := s.stores[key]
	adapter := s.adapters[key]
	if store == nil {
		http.Error(w, "UNKNOWN_CHAIN", http.StatusNotFound)
		return
	}
	current, ready := store.CurrentReference()
	if !ready || adapter == nil || s.source != nil {
		http.Error(w, "QUOTE_HEAD_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	production := s.cfg.Config.Journal.Transport == "kafka"
	if production && !s.canServeReference(ctx, current) {
		http.Error(w, "QUOTE_HEAD_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	result := quoteHeadObservation{SnapshotRef: current}
	observe := func(ctx context.Context) error {
		head, err := adapter.QuoteHead(ctx, current.Block)
		if err != nil {
			return err
		}
		result.ObservedAtMS = uint64(time.Now().UnixMilli())
		if err := bootstrap.CheckTimestampMS(head.TimestampMS, result.ObservedAtMS, s.cfg.Config.MaxBaselineAgeMS(key)); err != nil {
			return err
		}
		if !runtimeDigest(head.Hash) || !runtimeDigest(head.ParentHash) {
			return errors.New("QUOTE_HEAD_UNAVAILABLE")
		}
		result.ObservedHead = head
		return nil
	}
	err := s.rawMaintenance.Observe(ctx, key, RawObserveHeader, observe)
	after, stillReady := store.CurrentReference()
	if err != nil || ctx.Err() != nil || !stillReady || after != current ||
		production && !s.canServeReference(ctx, current) {
		http.Error(w, "QUOTE_HEAD_UNAVAILABLE", http.StatusServiceUnavailable)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(result)
}

func (s *Service) readObservedHeader(ctx context.Context, ch config.Chain, reader interface {
	Header(context.Context, string) (domain.BlockRef, error)
}, tag string) (domain.BlockRef, error) {
	return s.readObservedReference(ctx, ch, reader.Header, tag)
}

func (s *Service) readObservedReference(ctx context.Context, ch config.Chain, reference func(context.Context, string) (domain.BlockRef, error), target string) (domain.BlockRef, error) {
	var block domain.BlockRef
	var sourceErr error
	read := func(observe context.Context) error {
		block, sourceErr = readReferenceWithLease(observe, reference, s.session(ch.Key), target)
		return sourceErr
	}
	if s.rawMaintenance != nil {
		err := s.rawMaintenance.Observe(ctx, ch.Key, RawObserveHeader, read)
		if err != nil && sourceErr == nil &&
			!errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
			// A local capture or journal error is not an RPC miss.
			err = errors.Join(rpc.ErrRecordingFailed, err)
		}
		return block, err
	}
	err := read(ctx)
	return block, err
}

// Read the fixed chain observation for an empty catalog. The observation
// ticket owns only these HTTP inputs, independently of any pool publication.
func (s *Service) observeChainHeader(ctx context.Context, chain config.Chain, tag string) (domain.BlockRef, error) {
	base := s.adapters[chain.Key]
	if base == nil {
		return domain.BlockRef{}, errors.New("RUNTIME_NORMAL_ADAPTER_REQUIRED")
	}
	adapter := base.CopyWithChain(chain)
	var head domain.BlockRef
	observe := func(source context.Context) error {
		if err := adapter.Client.VerifyEVM(source, chain.Key, chain.Genesis); err != nil {
			return err
		}
		var err error
		view, _ := ctx.Value(beaconOwnerKey{}).(*beaconOwnerView)
		parlia, _ := ctx.Value(parliaOwnerKey{}).(*parliaOwnerView)
		head, err = readHeaderWithLease(source, adapter, s.session(chain.Key), tag)
		if err == nil && view != nil {
			err = view.check(head)
		}
		if err != nil {
			return err
		}
		if parlia != nil {
			if tag == parlia.tag() && head != parlia.proof.FinalizedReference() {
				return errors.New("PARLIA_FINALITY_HEAD_CONFLICT")
			}
			if err := parlia.check(head); err != nil {
				return err
			}
		}
		return bootstrap.CheckFresh(domain.Snapshot{Reference: domain.SnapshotRef{Block: head}}, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(chain.Key))
	}
	if err := s.rawMaintenance.Observe(ctx, chain.Key, RawObserveChainBaseline, observe); err != nil {
		return domain.BlockRef{}, err
	}
	s.log.Event("info", "chain_header_observed", map[string]any{"chain_key": chain.Key, "height": head.Number, "pool_scope_ready": false})
	return head, nil
}
