package service

import (
	"context"
	"errors"
	"math"
	"slices"
	"sync"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

var ErrHistoryClosed = errors.New("HISTORY_CLOSED")
var ErrHistoryBusy = errors.New("HISTORY_BUSY")

const historySourceRateLimited = "HISTORY_SOURCE_RATE_LIMITED"

type historySourceCooldown struct {
	until time.Time
	cause error
}

func (e *historySourceCooldown) Error() string { return historySourceRateLimited }
func (e *historySourceCooldown) Unwrap() error { return e.cause }

func historyCatalogFailureCode(err error) string {
	for _, failure := range []error{evm.ErrHistoryCatalogBudget, evm.ErrHistoryCatalogDeadline} {
		if errors.Is(err, failure) {
			return failure.Error()
		}
	}
	return ""
}

// HistorySink is the worker's entire write capability. In particular it cannot
// install snapshots, commit online records, publish or change ready/generation.
type HistorySink interface {
	Claim(context.Context, time.Time) (reducer.HistoryClaim, error)
	Complete(context.Context, reducer.HistoryClaim, domain.FactBatch, []reducer.HistoryCandidate, ...reducer.HistoryRawGroup) error
	Retry(context.Context, reducer.HistoryClaim, time.Time, string) error
	Status(context.Context) (reducer.HistoryQueueStatus, error)
}
type HistoryReadFacts func(context.Context, uint64) (domain.FactBatch, []reducer.HistoryCandidate, error)
type HistoryRuntimeOptions struct {
	RawArchive *ingest.Archive
	MaxRawPins int
	Queue      *reducer.HistoryQueue
	Config     config.History
	ReadFacts  HistoryReadFacts
	// Share one Scheduler across every chain in a service. It serializes all
	// history sources and imposes a single aggregate duty-cycle budget.
	Scheduler                                 *HistoryScheduler
	Timeout, RetryMin, RetryMax, PollInterval time.Duration
}

// HistoryScheduler bounds duty cycle, not OS CPU, network bytes/sec or Pebble
// I/O latency. Each nonpreemptible step is <=one block with a source deadline.
// After work w, idle >=w*(1/share-1); a window can overshoot by at most one step
// plus timer/OS/fsync jitter. No hard realtime or physical I/O isolation claim.
type HistoryScheduler struct {
	mu      sync.Mutex
	busy    bool
	next    time.Time
	waiters []historyWaiter
}

type historyWaiter struct {
	runtime *HistoryRuntime
	until   time.Time
}

func (s *HistoryScheduler) enter(now time.Time, runtime *HistoryRuntime) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.waiters = slices.DeleteFunc(s.waiters, func(waiter historyWaiter) bool {
		return !now.Before(waiter.until)
	})
	poll := runtime.options.PollInterval
	until := now.Add(poll).Add(poll)
	index := slices.IndexFunc(s.waiters, func(waiter historyWaiter) bool { return waiter.runtime == runtime })
	if index < 0 {
		s.waiters = append(s.waiters, historyWaiter{runtime: runtime, until: until})
		index = len(s.waiters) - 1
	} else {
		s.waiters[index].until = until
	}
	if s.busy || now.Before(s.next) || index != 0 {
		return false
	}
	s.waiters = slices.Delete(s.waiters, 0, 1)
	s.busy = true
	return true
}

func (s *HistoryScheduler) forget(runtime *HistoryRuntime) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.waiters = slices.DeleteFunc(s.waiters, func(waiter historyWaiter) bool { return waiter.runtime == runtime })
}
func (s *HistoryScheduler) leave(work time.Duration, share float64) time.Duration {
	idle := float64(work) * (1/share - 1)
	if idle > float64(math.MaxInt64) {
		idle = float64(math.MaxInt64)
	}
	cooldown := time.Duration(idle)
	if cooldown < 0 {
		cooldown = time.Duration(math.MaxInt64)
	}
	s.mu.Lock()
	s.busy = false
	s.next = time.Now().Add(cooldown)
	s.mu.Unlock()
	return cooldown
}

type HistoryRuntimeStatus struct {
	Enabled, Paused, Running, Closed bool
	MaxShare                         float64
	LastWork, Cooldown               time.Duration
	LastError                        string
	CompletedBlocks                  uint64
	LastCompletedAt                  time.Time
	RepairETASeconds                 *float64 `json:",omitempty"`
	Queue                            reducer.HistoryQueueStatus
	RPCSource                        string                    `json:"rpc_source,omitempty"`
	ProviderObservations             []rpc.ProviderObservation `json:"provider_observations,omitempty"`
}
type HistoryRuntime struct {
	afterCommit             func(string)
	beforeRawRelease        func(context.Context, reducer.HistoryRawReceipt) error
	checkHistoricalFactory  func(context.Context) (bool, error)
	historicalFactoryTurn   bool
	scopePending            bool
	updateScope             func(context.Context, config.Chain, domain.SnapshotRef) error
	recoverMu               sync.Mutex
	recoveryCursor          string
	recoveryPassFailed      bool
	closeSource             func()
	rpcSource               string
	providerObservations    func() []rpc.ProviderObservation
	closeOnce               sync.Once
	mu                      sync.Mutex
	wg                      sync.WaitGroup
	options                 HistoryRuntimeOptions
	sink                    HistorySink
	scheduler               *HistoryScheduler
	cancel                  context.CancelFunc
	stepCancel              context.CancelFunc
	closed, paused, started bool
	lastWork, cooldown      time.Duration
	lastError               string
	rawRecoveryError        string
	completedBlocks         uint64
	lastCompletedAt         time.Time
	lastScopeCompletion     time.Time
	completionInterval      time.Duration
}

const historyCompletionSampleMaxAge = time.Minute

func NewHistoryRuntime(o HistoryRuntimeOptions) (*HistoryRuntime, error) {
	if o.Queue == nil || o.Config.Namespace != "history" || o.Config.OnlineWrite || math.IsNaN(o.Config.MaxShare) || math.IsInf(o.Config.MaxShare, 0) || o.Config.MaxShare < 0 {
		return nil, errors.New("HISTORY_RUNTIME_CONFIG")
	}
	if o.Config.MaxShare > .15 {
		o.Config.MaxShare = .15
	}
	if o.Config.Enabled && o.Config.MaxShare > 0 && o.ReadFacts == nil {
		return nil, errors.New("HISTORY_SOURCE_REQUIRED")
	}
	if o.Timeout == 0 {
		o.Timeout = 10 * time.Second
	}
	if o.RetryMin == 0 {
		o.RetryMin = time.Second
	}
	if o.RetryMax == 0 {
		o.RetryMax = time.Minute
	}
	if o.PollInterval == 0 {
		o.PollInterval = 250 * time.Millisecond
	}
	if o.Timeout <= 0 || o.Timeout > time.Hour || o.RetryMin <= 0 || o.RetryMax < o.RetryMin || o.PollInterval < time.Millisecond {
		return nil, errors.New("HISTORY_RUNTIME_LIMITS")
	}
	if o.MaxRawPins == 0 {
		o.MaxRawPins = 128
	}
	if o.MaxRawPins < 1 || o.MaxRawPins > 512 {
		return nil, errors.New("HISTORY_RAW_PINS_LIMIT")
	}
	if o.Scheduler == nil {
		o.Scheduler = &HistoryScheduler{}
	}
	return &HistoryRuntime{options: o, sink: o.Queue, scheduler: o.Scheduler}, nil
}

// Start returns without RPC work or historical replay. Start after first scope
// publication; history startup errors must be reported on history status only.
func (r *HistoryRuntime) Start(ctx context.Context) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return ErrHistoryClosed
	}
	if r.started {
		return nil
	}
	if e := ctx.Err(); e != nil {
		return e
	}
	ctx, r.cancel = context.WithCancel(ctx)
	r.started = true
	r.wg.Add(1)
	go func() {
		defer r.wg.Done()
		timer := time.NewTicker(r.options.PollInterval)
		defer timer.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
				_, _ = r.Tick(ctx)
			}
		}
	}()
	return nil
}

// Tick is a nonqueued, bounded step. It may also be used without Start from a
// separate history loop, never synchronously on the online scope/commit path.
func (r *HistoryRuntime) Tick(ctx context.Context) (bool, error) {
	if e := ctx.Err(); e != nil {
		return false, e
	}
	r.mu.Lock()
	if r.closed {
		r.mu.Unlock()
		return false, ErrHistoryClosed
	}
	if r.paused || r.scopePending || !r.options.Config.Enabled || r.options.Config.MaxShare == 0 {
		r.mu.Unlock()
		return false, nil
	}
	if r.stepCancel != nil {
		r.mu.Unlock()
		return false, ErrHistoryBusy
	}
	if !r.scheduler.enter(time.Now(), r) {
		r.mu.Unlock()
		return false, nil
	}
	started := time.Now()
	step, cancel := context.WithTimeout(ctx, r.options.Timeout)
	checkFactory := r.checkHistoricalFactory != nil && r.historicalFactoryTurn
	r.historicalFactoryTurn = !r.historicalFactoryTurn
	r.stepCancel = cancel
	r.wg.Add(1)
	r.mu.Unlock()
	defer func() {
		cancel()
		work := time.Since(started)
		cooldown := r.scheduler.leave(work, r.options.Config.MaxShare)
		r.mu.Lock()
		r.stepCancel = nil
		r.lastWork = work
		r.cooldown = cooldown
		r.mu.Unlock()
		r.wg.Done()
	}()
	if checkFactory {
		if worked, err := r.checkHistoricalFactory(step); worked || err != nil {
			return worked, err
		}
	}
	return r.work(step)
}
func (r *HistoryRuntime) work(ctx context.Context) (worked bool, err error) {
	// Progress the maintenance cursor without making each block wait for a
	// full scan of earlier receipts or recovery of a different block's pins.
	if r.options.RawArchive != nil {
		// Reserve most of the step for claiming, reading and committing the
		// next block, even when archive recovery has accumulated work.
		deadline, _ := ctx.Deadline() // Tick always sets a step deadline.
		recovery, cancel := context.WithTimeout(ctx, min(time.Until(deadline)/4, time.Second))
		_, recoveryErr := r.RecoverRawPins(recovery, 16)
		if recovery.Err() == nil {
			recoveryErr = errors.Join(recoveryErr, r.options.Queue.BackfillReplayInputs(recovery, evm.NativeHistoryArchiveKind, 16))
		}
		cancel()
		if recoveryErr != nil {
			defer func() {
				err = errors.Join(err, recoveryErr)
			}()
		}
	}
	if e := ctx.Err(); e != nil {
		return false, e
	}
	claim, e := r.sink.Claim(ctx, time.Now())
	if errors.Is(e, reducer.ErrHistoryIdle) {
		return false, nil
	}
	if errors.Is(e, reducer.ErrHistoryCapacity) {
		r.setError("HISTORY_CAPACITY_RETRY")
		return false, e
	}
	if e != nil {
		r.setError("HISTORY_QUEUE_RETRY")
		return false, e
	}
	group := &rawCapture{ID: rawGroup(), Chain: r.options.Queue.Chain(), Max: r.options.MaxRawPins}
	ctx = context.WithValue(ctx, rawCaptureKey{}, group)
	ctx = context.WithValue(ctx, historyClaimContextKey{}, claim)
	evidence := &historyStepEvidence{}
	ctx = context.WithValue(ctx, historyEvidenceContextKey{}, evidence)
	facts, candidates, e := r.options.ReadFacts(ctx, claim.Height)
	group.mu.Lock()
	pins := append([]RawPin(nil), group.Pins...)
	group.mu.Unlock()
	var rawGroups []reducer.HistoryRawGroup
	if len(pins) > 0 {
		if r.options.RawArchive == nil {
			e = errors.Join(e, errors.New("HISTORY_RAW_ARCHIVE_REQUIRED"))
		} else {
			g := reducer.HistoryRawGroup{
				ID: group.ID, Parents: evidence.Parents, ReplayInput: evidence.ReplayInput,
				ProofBlocks: evidence.ProofBlocks,
			}
			for _, pin := range pins {
				g.Pins = append(g.Pins, reducer.HistoryRawPin{Raw: pin.Raw, Reference: pin.Reference})
			}
			rawGroups = append(rawGroups, g)
		}
	}
	// Pause/Close revoke the in-flight context. Hold this small mutex through the
	// final sink call so a completed Pause can never be followed by an old commit.
	if e == nil {
		r.mu.Lock()
		e = ctx.Err()
		if e == nil && !r.closed && !r.paused && !r.scopePending {
			e = r.sink.Complete(ctx, claim, facts, candidates, rawGroups...)
			if e == nil {
				r.completedBlocks++
				now := time.Now()
				interval := now.Sub(r.lastScopeCompletion)
				switch {
				case interval <= 0 || interval > historyCompletionSampleMaxAge:
					r.completionInterval = 0
				case r.completionInterval == 0:
					r.completionInterval = interval
				default:
					r.completionInterval += (interval - r.completionInterval) / 4
				}
				r.lastScopeCompletion = now
				r.lastCompletedAt = now
			}
		} else if e == nil {
			e = context.Canceled
		}
		r.mu.Unlock()
	}
	if e == nil {
		r.setError("")
	}
	if e == nil && len(rawGroups) > 0 {
		// The owner receipt is durable before archive pin cleanup. Publish its
		// identity dependency even if cleanup has to resume on a later tick.
		if r.afterCommit != nil {
			r.afterCommit(rawGroups[0].ID)
		}
		e = r.releaseRawGroup(ctx, rawGroups[0].ID)
		if e != nil {
			r.setRawRecoveryError("HISTORY_RAW_RELEASE_RETRY")
			return true, e
		}
	}
	if e == nil {
		return true, nil
	}
	code := "HISTORY_SOURCE_RETRY"
	catalogFailure := historyCatalogFailureCode(e)
	var sourceCooldown *historySourceCooldown
	errors.As(e, &sourceCooldown)
	switch {
	case errors.Is(ctx.Err(), context.Canceled) || errors.Is(e, context.Canceled):
		code = reducer.HistoryCanceledRetry
	case errors.Is(e, errHistoryArchiveReprojection):
		code = errHistoryArchiveReprojection.Error()
	case sourceCooldown != nil:
		code = historySourceRateLimited
	case errors.Is(ctx.Err(), context.DeadlineExceeded):
		code = "HISTORY_SOURCE_DEADLINE"
	case errors.Is(e, reducer.ErrHistoryCapacity):
		code = "HISTORY_CAPACITY_RETRY"
	case catalogFailure != "":
		code = catalogFailure
	case errors.Is(e, reducer.ErrHistoryParentDiscontinuity):
		code = reducer.ErrHistoryParentDiscontinuity.Error()
	case errors.Is(e, reducer.ErrHistoryTimestampDiscontinuity):
		code = reducer.ErrHistoryTimestampDiscontinuity.Error()
	case errors.Is(e, reducer.ErrHistoryBaselineAnchor):
		code = reducer.ErrHistoryBaselineAnchor.Error()
	case errors.Is(e, reducer.ErrHistoryRevision):
		code = reducer.ErrHistoryRevision.Error()
	case errors.Is(e, reducer.ErrHistoryDataset):
		code = reducer.ErrHistoryDataset.Error()
	}
	// Releasing a claim is local durable cleanup, independent of source cancel.
	// No source request, private-data escalation or online callback occurs here.
	cleanup, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	retry := r.options.RetryMin
	var attempts uint64
	if claim.Attempts != nil {
		attempts = *claim.Attempts
	}
	for n := uint64(0); n < attempts && retry < r.options.RetryMax; n++ {
		if retry > r.options.RetryMax/2 {
			retry = r.options.RetryMax
			break
		}
		retry *= 2
	}
	if retry > r.options.RetryMax {
		retry = r.options.RetryMax
	}
	retryAt := time.Now().Add(retry)
	if code == reducer.HistoryCanceledRetry {
		// Administrative cancellation did not consume a source attempt.
		retryAt = time.Time{}
	} else if sourceCooldown != nil && sourceCooldown.until.After(retryAt) {
		retryAt = sourceCooldown.until
	}
	releaseErr := r.sink.Retry(cleanup, claim, retryAt, code)
	r.setError(code)
	return true, errors.Join(e, releaseErr)
}
func (r *HistoryRuntime) setError(code string) { r.mu.Lock(); r.lastError = code; r.mu.Unlock() }

func (r *HistoryRuntime) setRawRecoveryError(code string) {
	r.mu.Lock()
	r.rawRecoveryError = code
	r.mu.Unlock()
}
func (r *HistoryRuntime) Pause(paused bool) {
	r.mu.Lock()
	if r.paused != paused {
		r.lastScopeCompletion = time.Time{}
		r.completionInterval = 0
	}
	r.paused = paused
	if paused {
		r.scheduler.forget(r)
	}
	if paused && r.stepCancel != nil {
		r.stepCancel()
	}
	r.mu.Unlock()
}
func (r *HistoryRuntime) EnqueueBaseline(ctx context.Context, s domain.Snapshot) error {
	return r.options.Queue.EnqueueBaseline(ctx, s)
}
func (r *HistoryRuntime) Enqueue(ctx context.Context, gaps []domain.Gap) error {
	return r.options.Queue.Enqueue(ctx, gaps)
}

// SourceStatus is suitable for the authenticated normal source status handler.
// It reads bounded local metadata and makes no RPC calls; never use it for ready.
func (r *HistoryRuntime) SourceStatus(ctx context.Context) (HistoryRuntimeStatus, error) {
	r.mu.Lock()
	pending := r.scopePending
	st := HistoryRuntimeStatus{Enabled: r.options.Config.Enabled, Paused: r.paused || r.options.Config.MaxShare == 0, Running: r.stepCancel != nil, Closed: r.closed, MaxShare: r.options.Config.MaxShare, LastWork: r.lastWork, Cooldown: r.cooldown, LastError: r.lastError}
	st.CompletedBlocks = r.completedBlocks
	st.LastCompletedAt = r.lastCompletedAt
	interval := r.completionInterval
	lastScopeCompletion := r.lastScopeCompletion
	if st.LastError == "" {
		st.LastError = r.rawRecoveryError
	}
	r.mu.Unlock()
	st.RPCSource = r.rpcSource
	if r.providerObservations != nil {
		st.ProviderObservations = r.providerObservations()
	}
	var e error
	st.Queue, e = r.sink.Status(ctx)
	if pending {
		st.LastError = "HISTORY_SCOPE_UPDATE_RETRY"
		st.Queue.ScopeStale = true
		st.Queue.Complete = false
		st.Queue.Covered = nil
	}
	if e == nil && !st.Queue.ScopeStale && st.Enabled && !st.Paused && !st.Closed {
		if st.Queue.Complete {
			done := 0.0
			st.RepairETASeconds = &done
		} else if st.LastError == "" && interval > 0 &&
			time.Since(lastScopeCompletion) <= historyCompletionSampleMaxAge {
			eta := float64(st.Queue.BacklogBlocks) * interval.Seconds()
			st.RepairETASeconds = &eta
		}
	}
	return st, e
}
func (r *HistoryRuntime) Close() {
	r.mu.Lock()
	r.closed = true
	r.scheduler.forget(r)
	if r.cancel != nil {
		r.cancel()
	}
	if r.stepCancel != nil {
		r.stepCancel()
	}
	r.mu.Unlock()
	r.wg.Wait()
	r.closeOnce.Do(func() {
		if r.options.RawArchive != nil {
			cleanup, cancel := context.WithTimeout(context.Background(), time.Second)
			defer cancel()
			for cleanup.Err() == nil {
				more, e := r.RecoverRawPins(cleanup, 16)
				if e != nil {
					r.setRawRecoveryError("HISTORY_RAW_CLOSE_RECOVERY_RETRY")
				}
				if !more || e != nil {
					break
				}
			}
			if cleanup.Err() != nil {
				r.setRawRecoveryError("HISTORY_RAW_CLOSE_RECOVERY_RETRY")
			}
		}
		if r.closeSource != nil {
			r.closeSource()
		}
	})
}

// UpdateScope accepts a frozen, admitted scope from the chain actor (for example
// runtimeCatalogChain after reanchor/Expand). It never edits root configuration.
// Canonical/scope CAS and dataset reset are one owner transaction. Old network
// work is canceled and cannot commit after this method's successful return.
func (r *HistoryRuntime) UpdateScope(ctx context.Context, scope config.Chain, expected domain.SnapshotRef) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return ErrHistoryClosed
	}
	if r.updateScope == nil {
		return errors.New("HISTORY_NORMAL_SCOPE_REQUIRED")
	}
	r.suspendScopeLocked()
	e := r.updateScope(ctx, scope, expected)
	if e == nil {
		r.scopePending = false
	}
	return e
}

func (r *HistoryRuntime) suspendScope() {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.suspendScopeLocked()
}

func (r *HistoryRuntime) suspendScopeLocked() {
	r.scopePending = true
	r.scheduler.forget(r)
	r.lastScopeCompletion = time.Time{}
	r.completionInterval = 0
	if r.stepCancel != nil {
		r.stepCancel()
	}
}

func (r *HistoryRuntime) HistoryArchive() *ingest.Archive { return r.options.RawArchive }
func (r *HistoryRuntime) releaseRawGroup(ctx context.Context, group string) error {
	proof, e := r.options.Queue.RawReceipt(ctx, group)
	if e != nil {
		return e
	}
	return r.releaseRawReceipt(ctx, proof)
}

func (r *HistoryRuntime) releaseRawReceipt(ctx context.Context, proof reducer.HistoryRawReceipt) error {
	if r.options.RawArchive == nil {
		return errors.New("HISTORY_RAW_ARCHIVE_REQUIRED")
	}
	if r.beforeRawRelease != nil {
		if err := r.beforeRawRelease(ctx, proof); err != nil {
			return err
		}
	}
	for _, pin := range proof.Pins {
		if e := ctx.Err(); e != nil {
			return e
		}
		if e := r.options.RawArchive.ReleaseRaw(pin.Raw, pin.Reference); e != nil {
			return e
		}
	}
	return r.options.Queue.AcknowledgeRaw(ctx, proof)
}

// RecoverRawPins releases only groups proven by the same owner DB's immutable
// facts+receipt transaction. Failed/uncommitted/orphan pins remain held. It also
// reconciles unknown commit results after the owner Store has been reopened.
// Each call scans at most limit receipts and performs no source RPC calls.
func (r *HistoryRuntime) RecoverRawPins(ctx context.Context, limit int) (more bool, err error) {
	if r.options.RawArchive == nil {
		return false, nil
	}
	if e := ctx.Err(); e != nil {
		return false, e
	}
	if !r.recoverMu.TryLock() {
		return true, errors.New("HISTORY_RAW_RECOVERY_BUSY")
	}
	defer r.recoverMu.Unlock()
	defer func() {
		if err != nil {
			r.recoveryPassFailed = true
			r.setRawRecoveryError("HISTORY_RAW_RECOVERY_RETRY")
		}
		if r.recoveryCursor == "" {
			if !r.recoveryPassFailed {
				r.setRawRecoveryError("")
			}
			r.recoveryPassFailed = false
		}
	}()
	pending, next, e := r.options.Queue.RawReceiptPage(ctx, r.recoveryCursor, limit)
	if e != nil && len(pending) == 0 && next == "" {
		return false, e
	}
	releaseErr := e
	for _, p := range pending {
		if e = ctx.Err(); e != nil {
			return true, errors.Join(releaseErr, e)
		}
		if e = r.releaseRawReceipt(ctx, p); e != nil {
			releaseErr = errors.Join(releaseErr, e)
			if ctx.Err() != nil {
				// Revisit the interrupted receipt on the next step. Previously
				// visited receipts are already behind the cursor.
				return true, releaseErr
			}
		}
		// Failed receipts remain unacknowledged and are revisited next pass.
		r.recoveryCursor = p.Group
	}
	r.recoveryCursor = next
	return next != "", releaseErr
}
