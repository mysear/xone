package service

import (
	"context"
	"errors"
	"net/http"
	"sync"
	"testing"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

func TestBaselineAttemptSharedDeadlineAndEarlierParent(t *testing.T) {
	parent := context.Background()
	ms := uint64(30000)
	attempt := newBaselineAttempt(config.Chain{BaselineAttemptBudgetMS: &ms})
	first, stop := attempt.limit(parent)
	defer stop()
	second, cancel := attempt.limit(parent)
	defer cancel()
	for _, ctx := range []context.Context{first, second} {
		if d, ok := ctx.Deadline(); !ok || !d.Equal(attempt.deadline) {
			t.Fatalf("lost or renewed deadline: %v", d)
		}
	}
	shorter, release := context.WithTimeout(parent, time.Second)
	defer release()
	bounded, finish := attempt.limit(shorter)
	defer finish()
	prior, _ := shorter.Deadline()
	if d, ok := bounded.Deadline(); !ok || !d.Equal(prior) {
		t.Fatalf("extended caller deadline: %v", d)
	}
	release()
	if err := attempt.check(bounded); !errors.Is(err, context.Canceled) {
		t.Fatalf("caller cancellation misclassified: %v", err)
	}
	disabled, done := newBaselineAttempt(config.Chain{}).limit(parent)
	defer done()
	if disabled != parent {
		t.Fatal("unconfigured attempt changed caller context")
	}
}

func TestBaselineAttemptLateSourceCannotCommitAndRetryStartsFresh(t *testing.T) {
	cfg := startupIsolationConfig(t)
	ms := uint64(500)
	ch := &cfg.Config.Chains[0]
	ch.BaselineAttemptBudgetMS = &ms
	base := testSnapshotSource(t)
	var first time.Time
	s, err := NewWithSource(cfg, func(ctx context.Context, chain config.Chain) (domain.Snapshot, error) {
		end, ok := ctx.Deadline()
		if !ok {
			return domain.Snapshot{}, errors.New("unbounded baseline")
		}
		if first.IsZero() {
			first = end
			<-ctx.Done()
		} else if !end.After(first) {
			return domain.Snapshot{}, errors.New("stale attempt deadline")
		}
		// Deliberately return a valid, fresh snapshot after the timeout.
		snapshot, err := base(ctx, chain)
		snapshot.Reference.Block.TimestampMS = uint64(time.Now().UnixMilli())
		return snapshot, err
	})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.Start(context.Background()); !errors.Is(err, errBaselineAttemptBudget) {
		t.Fatalf("late baseline: %v", err)
	}
	store := s.stores[ch.Key]
	if _, ready := store.Current(); ready || store.DurableRef().JournalSeq != 0 {
		t.Fatal("expired acquisition changed durable or readable state")
	}
	if err := s.Start(context.Background()); err != nil {
		t.Fatal(err)
	}
	assertStartupBaselineHTTP(t, s, ch.Key, http.StatusOK)
	if store.DurableRef().JournalSeq != 1 {
		t.Fatal("retry did not commit exactly one baseline")
	}
}

func TestBaselineAttemptStalledIdentityIsolatedAndRecovers(t *testing.T) {
	cfg := startupIsolationConfig(t)
	slow, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
	good, _ := startupRPCChain(t, cfg.Config.Chains[0], 31338, "")
	// Keep one configured attempt budget for both reads. The retry must
	// also stage a complete scope on disk under the race detector. The
	// stalled RPC cannot finish before the shorter acquisition deadline.
	const budget = 4 * time.Second
	const rpcTimeout = 15 * time.Second
	cfg.Config.Journal.TimeoutMS = uint64(rpcTimeout.Milliseconds())
	ms := uint64(budget.Milliseconds())
	slow.BaselineAttemptBudgetMS = &ms
	cfg.Config.Chains = []config.Chain{slow, good}
	entered, resume := make(chan struct{}), make(chan struct{})
	unblock := sync.OnceFunc(func() { close(resume) })
	defer unblock()
	node.onIdentity = func() {
		if node.identityReads.Load() == 1 {
			close(entered)
			<-resume
		}
	}
	s, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	started := time.Now()
	if err := s.Start(context.Background()); err != nil {
		t.Fatal(err)
	}
	// Measure from before startup, not from the healthy peer's completion.
	// A slow peer startup must not let the ordinary RPC timeout pass this test.
	deadline := started.Add((budget + rpcTimeout) / 2)
	select {
	case <-entered:
	case <-time.After(time.Until(deadline)):
		t.Fatal("missing identity RPC")
	}
	assertStartupBaselineHTTP(t, s, good.Key, http.StatusOK)
	// The identity server is still blocked. Its actor must release the chain
	// before the ordinary (longer) RPC timeout, without contacting any pool.
	actor := s.actor(slow.Key)
	done := make(chan struct{})
	go func() {
		actor.mu.Lock()
		actor.mu.Unlock()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(time.Until(deadline)):
		t.Fatal("initial identity read did not use the chain deadline")
	}
	if elapsed := time.Since(started); elapsed < budget || elapsed >= rpcTimeout {
		t.Fatalf("identity failure did not respect acquisition budget: %v", elapsed)
	}
	if node.identityReads.Load() != 1 || node.stateReads.Load() != 0 {
		t.Fatal("expired identity triggered additional reads")
	}
	if got := s.scopeRecoveryStatus(slow.Key)["last_failure"]; got != (recoveryFailure{Code: "BASELINE_ATTEMPT_BUDGET_EXCEEDED"}) {
		t.Fatalf("startup identity timeout diagnostic: %+v", got)
	}
	assertStartupBaselineHTTP(t, s, slow.Key, http.StatusServiceUnavailable)
	unblock()
	s.Tick(context.Background())
	if node.identityReads.Load() < 2 || node.stateReads.Load() == 0 {
		t.Fatal("retry did not reacquire identity and state")
	}
	assertStartupBaselineHTTP(t, s, slow.Key, http.StatusOK)
	assertStartupBaselineHTTP(t, s, good.Key, http.StatusOK)
}

type baselineCommitProbe struct {
	bootstrap.ScopeStore
	publish func(context.Context) error
}

func (p baselineCommitProbe) Publish(ctx context.Context, _ bootstrap.ScopeJob, _ bootstrap.Publication) error {
	return p.publish(ctx)
}

func TestBaselineAttemptHandoffPreservesOwnerCancellation(t *testing.T) {
	owner, revoke := context.WithCancel(context.Background())
	defer revoke()
	attempt := &baselineAttempt{deadline: time.Now().Add(-time.Second)}
	store := baselineScopeStore{owner: owner, attempt: attempt}
	if err := store.Publish(owner, bootstrap.ScopeJob{}, bootstrap.Publication{}); err != errBaselineAttemptBudget || attempt.publishing {
		t.Fatalf("admitted expired acquisition: %v", err)
	}
	attempt.deadline = time.Now().Add(time.Minute)
	read, stop := attempt.limit(owner)
	defer stop()
	store.ScopeStore = baselineCommitProbe{publish: func(ctx context.Context) error {
		stop()
		if ctx != owner || ctx.Err() != nil {
			t.Fatal("read cancellation leaked into publication")
		}
		revoke()
		return ctx.Err()
	}}
	if err := store.Publish(read, bootstrap.ScopeJob{}, bootstrap.Publication{}); err != context.Canceled || !attempt.publishing {
		t.Fatalf("lost owner cancellation: %v", err)
	}
}
