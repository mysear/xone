package service

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

// A policy is issued for the actual frozen scope, not the startup catalog.
// Only commits extending that same baseline may carry it. A prepared Unit
// reconciled after restart is never relabelled with the new configuration.
type scopePolicy struct {
	ref    domain.SnapshotRef
	digest string
}

func (p scopePolicy) forUnit(unit journal.Unit) string {
	r := unit.Snapshot.Reference
	expected := p.ref
	if unit.Kind == "BLOCK_COMMIT" && r.JournalSeq > expected.JournalSeq {
		expected.Block, expected.JournalSeq = r.Block, r.JournalSeq
	} else if unit.Kind != "ONLINE_BASELINE_COMMIT" {
		return ""
	}
	if expected != r {
		return ""
	}
	return p.digest
}

func recoveryDigest(chain config.Chain) (string, error) {
	// Hash the entire effective scope including genesis, adapter policies,
	// contract/code expectations, dependencies, proof and finality settings.
	// No endpoint, credential or pool data is placed in Kafka headers.
	raw, err := json.Marshal(chain)
	if err != nil {
		return "", err
	}
	h := sha256.Sum256(raw)
	return hex.EncodeToString(h[:]), nil
}

type committedBaseline struct {
	snapshot domain.Snapshot
	evidence journal.RecoveryEvidence
	standby  bool
}

func (b *committedBaseline) source() string {
	if b.standby {
		return "STANDBY_CHECKPOINT_AND_KAFKA"
	}
	return "RECENT_VERIFIED_SNAPSHOT"
}

// The terminal state and receipt set are already qualified. Reserve most of
// the remaining deadline for its final canonical and authority checks. A lack
// of optional history is not a reason to lose the direct HEAD_FIRST path.
func (s *Service) alignCommittedTail(ctx context.Context, a *evm.Adapter, base *committedBaseline, policy string, head domain.BlockRef, pools []domain.Pool, terminal []evm.Receipt) (*scopeBaseline, error) {
	ref := base.snapshot.Reference
	parent := ref.Block
	cfg := s.cfg.Config
	if head.Number <= parent.Number || head.Number-parent.Number > cfg.Startup.MaxTail ||
		head.TimestampMS < parent.TimestampMS || head.TimestampMS-parent.TimestampMS > cfg.MaxBaselineAgeMS(head.ChainKey) {
		return nil, nil
	}
	end, ok := ctx.Deadline()
	if !ok {
		return nil, nil
	}
	if w := s.session(head.ChainKey); w != nil {
		reserve := w.renewed.Add(time.Duration(cfg.Control.LeaseTTLMS-cfg.Control.MinCommitMS) * time.Millisecond)
		if reserve.Before(end) {
			end = reserve
		}
	}
	probe, cancel := context.WithTimeout(ctx, time.Until(end)/4)
	defer cancel()
	if !base.available(probe, a.Chain, parent, policy, cfg.MaxBaselineAgeMS(head.ChainKey), a.Client.MaxBytes, nil) {
		return nil, nil
	}
	tail, err := s.readObservedTail(probe, a.Chain, a, parent, head)
	var window *evm.RecoveryWindow
	if err == nil {
		window, err = a.VerifyRecoveryWindow(probe, base.snapshot, head, pools, terminal, tail, uint64(cfg.Journal.MaxBytes))
	}
	if err != nil {
		if ctx.Err() != nil || errors.Is(err, rpc.ErrRecordingFailed) {
			return nil, err
		}
		if errors.Is(err, evm.ErrCommittedReceiptLimit) || errors.Is(err, rpc.ErrResponseLimit) {
			return nil, nil
		}
		switch rpc.Classify(err) {
		case rpc.Unavailable, rpc.RateLimited, rpc.Transient, rpc.Unsupported, rpc.Deadline, rpc.BudgetExceeded:
			return nil, nil
		}
		return nil, err
	}
	// A transition conflict is a consistency error, never a transient RPC
	// failure. The baseline commit does not otherwise run the block reducer.
	if err := reducer.ValidateRecoveryTransition(base.snapshot, head, pools, window.Blocks, window.DecoderVersion); err != nil {
		return nil, err
	}
	if probe.Err() != nil || bootstrap.CheckFresh(base.snapshot, uint64(time.Now().UnixMilli()), cfg.MaxBaselineAgeMS(head.ChainKey)) != nil {
		return nil, nil
	}
	return &scopeBaseline{source: base.source(), anchor: bootstrap.ScopeAnchor{
		Height: parent.Number, Hash: parent.Hash, TimestampMS: parent.TimestampMS, Cursor: ref.JournalSeq,
	}, tailBytes: window.Bytes}, nil
}

// The authoritatively fenced tail scan already paid the download cost.
// Measure actual validation work against the live provider estimate; leave
// at least three quarters of the remaining attempt for a cold RPC fallback.
func (b *committedBaseline) available(ctx context.Context, chain config.Chain, block domain.BlockRef, policy string, maxAge uint64, maxBytes int, sample *baselineSample) bool {
	if b == nil || policy == "" || policy != b.evidence.Policy || block != b.snapshot.Reference.Block ||
		len(chain.Pools) != len(b.snapshot.Pools) || block.ChainKey != chain.Key ||
		bootstrap.CheckFresh(b.snapshot, uint64(time.Now().UnixMilli()), maxAge) != nil {
		return false
	}
	start := time.Now()
	var deadline time.Time
	if end, ok := ctx.Deadline(); ok {
		deadline = start.Add(end.Sub(start) / 4)
	}
	if sample != nil {
		sample.selection.mu.Lock()
		if sample.preferred.fresh(start) {
			eta := sample.started.Add(sample.preferred.estimate)
			if deadline.IsZero() || eta.Before(deadline) {
				deadline = eta
			}
		}
		sample.selection.mu.Unlock()
	}
	expired := func() bool { return ctx.Err() != nil || !deadline.IsZero() && !time.Now().Before(deadline) }
	if expired() || b.snapshot.Validate(chain.Owner, chain.Assignment) != nil {
		return false
	}
	for i, pool := range b.snapshot.Pools {
		want := chain.Pools[i]
		if expired() || pool.PoolID != want.ID || pool.Protocol != want.Protocol || pool.Token0 != want.Token0 || pool.Token1 != want.Token1 {
			return false
		}
		data, err := json.Marshal(pool)
		if err != nil || len(data)+256 > maxBytes {
			return false
		}
		maxBytes -= len(data) + 256
	}
	reconstructed, err := domain.NewCurrentStateBaseline(block, b.snapshot.Pools, chain.Owner, chain.Assignment, block.Number)
	return err == nil && reconstructed.Reference.AdapterSetHash == b.snapshot.Reference.AdapterSetHash && !expired()
}

// Preserve the original Unit alongside the new owner's actual RPC evidence.
// The physical topic, partition and half-open offset interval identify its
// COMMIT. Together with the raw digest the policy reproduces the header.
func (b *committedBaseline) retain(r *rawRecorder) (ingest.RawRef, error) {
	e := b.evidence
	block := b.snapshot.Reference.Block
	locator := fmt.Sprintf("kafka-unit/%s/%d/%d/%d/%s", e.TopicID, e.Position.Cursor.Partition, e.Position.BeginOffset, e.Position.Cursor.Offset, e.Policy)
	ref, err := r.archive.Put(ingest.Owner{Chain: block.ChainKey, Height: block.Number, Hash: block.Hash, ProviderID: locator}, e.Payload)
	if err != nil {
		return ingest.RawRef{}, err
	}
	if ref.Digest != e.PayloadSHA256 {
		return ingest.RawRef{}, ingest.ErrCorrupt
	}
	return ref, nil
}
