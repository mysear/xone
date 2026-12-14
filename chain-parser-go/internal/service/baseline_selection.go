package service

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"sync"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

const (
	baselineSampleTTL = 5 * time.Minute
	baselineCooldown  = 30 * time.Second
)

type baselineProvider struct {
	id                  string
	successes, failures uint64
	last, estimate      time.Duration
	success, failure    time.Time
}

func (p baselineProvider) cooling(now time.Time) bool {
	return !p.failure.IsZero() && now.Sub(p.failure) < baselineCooldown
}

func (p baselineProvider) fresh(now time.Time) bool {
	return !p.success.IsZero() && now.Sub(p.success) < baselineSampleTTL
}

func (p baselineProvider) before(other baselineProvider, now time.Time) bool {
	if p.cooling(now) != other.cooling(now) {
		return !p.cooling(now)
	}
	if p.cooling(now) {
		// With every endpoint cooling, rotate instead of repeatedly
		// preferring the same formerly fast but unavailable endpoint.
		return p.failure.Before(other.failure)
	}
	if p.fresh(now) != other.fresh(now) {
		return !p.fresh(now)
	}
	if p.fresh(now) {
		return p.estimate < other.estimate
	}
	// Use regular reads for cold and expired samples, oldest attempt first.
	return p.lastAttempt().Before(other.lastAttempt())
}

func (p baselineProvider) lastAttempt() time.Time {
	if p.failure.After(p.success) {
		return p.failure
	}
	return p.success
}

func (p *baselineProvider) record(now time.Time, elapsed time.Duration) {
	if p.fresh(now) {
		p.estimate += (elapsed - p.estimate) / 2
	} else {
		p.estimate = elapsed
	}
	p.last, p.success, p.failure = elapsed, now, time.Time{}
	p.successes++
}

// A chain retains only its current effective scope. A replacement invalidates
// in-flight samples as well as old estimates, even if the scope changes back.
type baselineSelection struct {
	mu        sync.Mutex
	scope     string
	providers []baselineProvider
	lastID    string
	mixed     uint64
}

type baselineSample struct {
	selection *baselineSelection
	preferred *baselineProvider
	read      *rpc.BaselineRead
	started   time.Time
	elapsed   time.Duration
	qualified bool
}

func (s *baselineSelection) begin(ctx context.Context, chain config.Chain, peers []rpc.ProviderObservation) (context.Context, *baselineSample, error) {
	hash := sha256.New()
	if err := json.NewEncoder(hash).Encode(chain); err != nil {
		return ctx, nil, err
	}
	scope := string(hash.Sum(nil))
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.scope != scope {
		s.scope, s.lastID, s.mixed = scope, "", 0
		s.providers = make([]baselineProvider, len(peers))
		for i, peer := range peers {
			s.providers[i].id = peer.ID
		}
	}
	now := time.Now()
	var preferred *baselineProvider
	for i, peer := range peers {
		if !peer.Quarantined && (preferred == nil || s.providers[i].before(*preferred, now)) {
			preferred = &s.providers[i]
		}
	}
	if preferred == nil {
		return ctx, nil, nil
	}
	cost, reserve, onlyHealthy := s.budget(preferred, peers, now)
	ctx, read := rpc.TrackBudgetedBaselineRead(ctx, preferred.id, cost, reserve, onlyHealthy)
	return ctx, &baselineSample{selection: s, preferred: preferred, read: read, started: now}, nil
}

// Give an unmeasured peer a trial without consuming the time needed by
// an already qualified alternative. Identity quarantine always wins.
func (s *baselineSelection) budget(preferred *baselineProvider, peers []rpc.ProviderObservation, now time.Time) (cost, reserve time.Duration, onlyHealthy bool) {
	if preferred.cooling(now) {
		return 0, 0, false
	}
	if preferred.fresh(now) {
		cost = preferred.estimate
	}
	onlyHealthy = true
	for i, peer := range peers {
		p := &s.providers[i]
		if p == preferred || peer.Quarantined || p.cooling(now) {
			continue
		}
		onlyHealthy = false
		if cost == 0 && p.fresh(now) && (reserve == 0 || p.estimate < reserve) {
			reserve = p.estimate
		}
	}
	return cost, reserve, onlyHealthy
}

func (b *baselineSample) qualify() {
	b.qualified = true
	start := b.started
	// The preferred source may have failed before returning any usable
	// data. Do not charge its wait to a single successful fallback.
	if id, _ := b.read.Result(); id != b.preferred.id {
		if first := b.read.FirstSuccessStart(); first.After(start) {
			start = first
		}
	}
	b.elapsed = time.Since(start)
}

// Rejected reads never improve the estimate. Avoid charging a failed local
// publication to any RPC, or crediting a mixed fallback to one endpoint.
func (b *baselineSample) reject() {
	id, _ := b.read.Result()
	if b.read.Failed(b.preferred.id) || id == b.preferred.id {
		b.selection.mu.Lock()
		b.preferred.failures++
		b.preferred.failure = time.Now()
		b.selection.mu.Unlock()
	}
}

func (b *baselineSample) commit() {
	id, mixed := b.read.Result()
	s := b.selection
	s.mu.Lock()
	defer s.mu.Unlock()
	now := time.Now()
	if b.read.Failed(b.preferred.id) && id != b.preferred.id {
		b.preferred.failures++
		b.preferred.failure = now
	}
	var source *baselineProvider
	current := false
	for i := range s.providers {
		p := &s.providers[i]
		current = current || p == b.preferred
		if p.id == id {
			source = p
		}
	}
	if !current {
		return
	}
	if mixed {
		s.mixed++
	} else if source != nil {
		source.record(now, b.elapsed)
		s.lastID = id
	}
}

func (s *baselineSelection) status() map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	now := time.Now()
	providers := make([]map[string]any, 0, len(s.providers))
	for _, p := range s.providers {
		providers = append(providers, map[string]any{
			"provider_id": p.id, "successful_reads": p.successes, "failed_reads": p.failures,
			"last_success_us": p.last.Microseconds(), "estimated_us": p.estimate.Microseconds(), "cooling": p.cooling(now),
		})
	}
	return map[string]any{"last_selected_id": s.lastID, "mixed_reads": s.mixed, "providers": providers}
}
