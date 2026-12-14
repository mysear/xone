package rpc

import (
	"context"
	"sync"
	"time"
)

type baselineReadKey struct{}

// BaselineRead summarizes one owner read, including concurrent pool calls.
// It retains fingerprints only, independent of the number of requests.
type BaselineRead struct {
	preferred   string
	estimate    time.Duration
	reserve     time.Duration
	onlyHealthy bool
	mu          sync.Mutex
	source      string
	first       time.Time
	mixed       bool
	failed      bool
}

// TrackBaselineRead gives ordinary calls a local preference. Identity reads
// and confirmations use direct attempts, with their original ordering.
func TrackBaselineRead(ctx context.Context, preferredID string) (context.Context, *BaselineRead) {
	return TrackBudgetedBaselineRead(ctx, preferredID, 0, 0, false)
}

// TrackBudgetedBaselineRead carries the owner's current snapshot of source
// costs. A cold probe can reserve time for a known healthy alternate.
func TrackBudgetedBaselineRead(ctx context.Context, preferredID string, estimate, reserve time.Duration, onlyHealthy bool) (context.Context, *BaselineRead) {
	read := &BaselineRead{preferred: preferredID, estimate: estimate, reserve: reserve, onlyHealthy: onlyHealthy}
	return context.WithValue(ctx, baselineReadKey{}, read), read
}

// PrimaryReadTimeout shares the enclosing deadline without shortening a
// promoted endpoint below its measured acquisition time. A sole healthy
// source keeps the entire window; early failures still fall back.
func (c *Client) PrimaryReadTimeout(ctx context.Context, deadline time.Time, count int) time.Duration {
	remaining := time.Until(deadline)
	equal := remaining / time.Duration(count)
	read, _ := ctx.Value(baselineReadKey{}).(*BaselineRead)
	if remaining <= 0 || count == 1 || !c.baselinePrimary || read == nil || endpointID(c.URLs[0]) != read.preferred {
		return equal
	}
	return read.share(remaining, equal)
}

func (r *BaselineRead) share(remaining, equal time.Duration) time.Duration {
	allowance := func(cost time.Duration) time.Duration {
		if cost >= remaining {
			return remaining - remaining/10
		}
		return cost + min(cost/5, (remaining-cost)/2)
	}
	switch {
	case r.onlyHealthy:
		return remaining
	case r.estimate > 0:
		return max(equal, allowance(r.estimate))
	case r.reserve > 0:
		return min(equal, remaining-allowance(r.reserve))
	default:
		return equal
	}
}

// PrimaryProviderClients creates private pinned clients for a primary read.
// A promoted peer can fall back to the configured first endpoint on a
// method mismatch. ProviderClients and ProofProvider remain witness-only.
func (c *Client) PrimaryProviderClients(ctx context.Context) (providers []*Client, promoted *Client) {
	_, providers = c.ProviderClients()
	read, _ := ctx.Value(baselineReadKey{}).(*BaselineRead)
	if read == nil {
		return providers, nil
	}
	for i, provider := range providers {
		provider.baselinePrimary = true
		if i > 0 && endpointID(provider.URLs[0]) == read.preferred {
			promoted = provider
			copy(providers[1:i+1], providers[:i])
			providers[0] = promoted
		}
	}
	return providers, promoted
}

// RejectBaselineProvider records a semantic rejection after RPC decoding.
func RejectBaselineProvider(ctx context.Context, id string) {
	if read, _ := ctx.Value(baselineReadKey{}).(*BaselineRead); read != nil {
		read.observe(id, false, time.Time{})
	}
}

func (r *BaselineRead) observe(id string, success bool, start time.Time) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if !success {
		r.failed = r.failed || id == r.preferred
	} else if r.source == "" {
		r.source, r.first = id, start
	} else if id != r.source {
		r.mixed = true
	} else if start.Before(r.first) {
		r.first = start
	}
}

// FirstSuccessStart excludes unsuccessful earlier attempts by other sources.
func (r *BaselineRead) FirstSuccessStart() time.Time {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.mixed {
		return time.Time{}
	}
	return r.first
}

// Result returns a source only when all successful primary calls agree.
func (r *BaselineRead) Result() (id string, mixed bool) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.mixed {
		return "", true
	}
	return r.source, false
}

// Failed reports whether the requested preference failed any attempt.
func (r *BaselineRead) Failed(id string) bool {
	r.mu.Lock()
	defer r.mu.Unlock()
	return id == r.preferred && r.failed
}
