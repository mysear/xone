package service

import (
	"context"
	"errors"
	"time"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
)

var errBaselineAttemptBudget = errors.New("BASELINE_ATTEMPT_BUDGET_EXCEEDED")

// One absolute deadline per actor attempt. Capturing raw data introduces its
// own cancellation authority, so derive each read context from its immediate
// parent rather than restarting the clock or detaching the capture.
type baselineAttempt struct {
	recoveredFrom string
	alignment     *scopeBaseline
	deadline      time.Time
	publishing    bool
	initial       initialDeferrals
}

func newBaselineAttempt(chain config.Chain) *baselineAttempt {
	a := &baselineAttempt{}
	if ms := chain.BaselineAttemptBudgetMS; ms != nil {
		a.deadline = time.Now().Add(time.Duration(*ms) * time.Millisecond)
	}
	return a
}

func (a *baselineAttempt) limit(parent context.Context) (context.Context, context.CancelFunc) {
	if a.deadline.IsZero() {
		return parent, func() {}
	}
	return context.WithDeadlineCause(parent, a.deadline, errBaselineAttemptBudget)
}

func (a *baselineAttempt) check(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		if context.Cause(ctx) == errBaselineAttemptBudget {
			return errBaselineAttemptBudget
		}
		return err
	}
	// A slow source can ignore cancellation or return before the timer runs.
	if !a.deadline.IsZero() && !time.Now().Before(a.deadline) {
		if earlier, ok := ctx.Deadline(); ok && earlier.Before(a.deadline) {
			return context.DeadlineExceeded
		}
		return errBaselineAttemptBudget
	}
	return nil
}

// Recovery verifies the current anchor again after assembling the scope.
// Only after that last read and all staging checks can we switch back to
// the owner's context. In particular, the timeout cannot interrupt a Kafka
// transaction between its durable prepare and the matching local apply.
type baselineScopeStore struct {
	bootstrap.ScopeStore
	attempt *baselineAttempt
	owner   context.Context
}

func (s baselineScopeStore) Publish(ctx context.Context, j bootstrap.ScopeJob, p bootstrap.Publication) error {
	if err := s.attempt.check(ctx); err != nil {
		return err
	}
	s.attempt.publishing = true
	return s.ScopeStore.Publish(s.owner, j, p)
}
