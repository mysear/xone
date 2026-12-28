package service

import (
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/checkpoint"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/observability"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

// SnapshotSource supplies a current baseline; normal services use their RPC adapters.
type SnapshotSource func(context.Context, config.Chain) (domain.Snapshot, error)

type Service struct {
	checkpointAutoAttempts    atomic.Uint64
	checkpointAutoFailures    atomic.Uint64
	checkpointAutoCompletions atomic.Uint64
	checkpointAutoNoop        atomic.Uint64
	checkpointContext         context.Context
	checkpointStop            context.CancelFunc
	checkpointGate            chan struct{}
	checkpointNotices         sync.Map // chain key -> *journal.CheckpointNotice
	checkpointBlockMS         sync.Map // chain key -> uint64, last successfully published source block
	checkpointLifecycle       sync.Mutex
	checkpointCancel          context.CancelFunc
	checkpointWG              sync.WaitGroup
	checkpointCycles          atomic.Uint64
	checkpointErrors          atomic.Uint64
	checkpointActive          atomic.Bool

	rawMaintenance    *RawMaintenance
	parliaProof       atomic.Pointer[parliaOwnerView]
	constructedAt     time.Time
	scopeTimings      map[string]*scopeRestoreStats
	baselineRouting   map[string]*baselineSelection
	historyMu         sync.Mutex
	historyRuntime    map[string]*HistoryRuntime
	historyScheduler  *HistoryScheduler
	historyContext    context.Context
	historyCancel     context.CancelFunc
	historyInitErrors map[string]string
	historyBoundScope map[string]domain.SnapshotRef
	fixedHistoryBlock uint64
	closed            atomic.Bool
	providerRuntime   map[string]*ProviderRuntime
	manualProbes      bool
	catalogRuntime    map[string]*CatalogRuntime
	providerCancel    context.CancelFunc
	providerWG        sync.WaitGroup
	recoveries        map[string]*bootstrap.EmbeddedScopeStore
	wake              chan struct{}
	wsCancel          context.CancelFunc
	wsWG              sync.WaitGroup
	rawSources        map[string]*rawRecorder
	lifecycleMu       sync.Mutex
	runContext        context.Context
	runCancel         context.CancelFunc
	activeContext     context.Context
	operationWG       sync.WaitGroup
	actorWG           sync.WaitGroup
	standbyWG         sync.WaitGroup
	actors            map[string]*chainActor
	startup           *startupAttempt
	sessionsMu        sync.RWMutex
	recoveryMu        sync.Mutex
	source            SnapshotSource
	sourceGate        chan struct{}
	control           *control.Postgres
	sessions          map[string]*writerSession
	cfg               *config.Snapshot
	chainPositions    map[string]int
	stores            map[string]*reducer.Store
	adapters          map[string]*evm.Adapter
	log               *observability.Logger
	started           atomic.Bool
	lastError         atomic.Uint64

	// Defaults to the current control-plane client's committed reference check.
	checkCommittedReference func(context.Context, control.Lease, domain.SnapshotRef) error
}

func newChainRPC(chain config.Chain, timeout time.Duration, maxBytes int) (*rpc.Client, error) {
	client := rpc.New(append([]string(nil), chain.RPCURLs...), timeout, maxBytes)
	var policy rpc.Policy
	if retry := chain.RPCRetry; retry != nil {
		policy.MaxAttempts = retry.MaxAttempts
		policy.BaseBackoff = time.Duration(retry.BaseBackoffMS) * time.Millisecond
		policy.MaxBackoff = time.Duration(retry.MaxBackoffMS) * time.Millisecond
		policy.AttemptTimeout = time.Duration(retry.AttemptTimeoutMS) * time.Millisecond
	}
	if rate := chain.RPCRateLimit; rate != nil {
		policy.RequestsPerSecond = rate.RequestsPerSecond
		policy.Burst = rate.Burst
		policy.MaxRateWait = time.Duration(rate.MaxWaitMS) * time.Millisecond
	}
	if policy != (rpc.Policy{}) {
		err := client.SetPolicy(policy)
		if err != nil {
			client.HTTP.CloseIdleConnections()
			return nil, err
		}
	}
	return client, nil
}

func New(cfg *config.Snapshot) (*Service, error) { return NewWithSource(cfg, nil) }

func NewWithSource(cfg *config.Snapshot, source SnapshotSource) (*Service, error) {
	return newService(cfg, source, nil, false)
}

// NewWithBlockHashControls runs the normal RPC owner with a supplied control
// source and optional manual probe scheduling for the acceptance harness.
func NewWithBlockHashControls(cfg *config.Snapshot, controls rpc.BlockHashControlSource, manualProbes bool) (*Service, error) {
	return newService(cfg, nil, controls, manualProbes)
}

// NewParserAcceptance is used only by the dedicated acceptance application.
// Normal configuration and the online HTTP API cannot set the fixed height.
func NewParserAcceptance(cfg *config.Snapshot, controls rpc.BlockHashControlSource, manualProbes bool, historyHeight uint64) (*Service, error) {
	if historyHeight != 0 && (len(cfg.Config.Chains) != 1 || cfg.Config.Chains[0].Key != "evm:8453" ||
		cfg.Config.Chains[0].Confirmation != "finalized" || cfg.Config.Service.Mode != "rpc" ||
		cfg.Config.Journal.Transport != "http-development" || cfg.Config.Control.Backend != "disabled" ||
		!cfg.Config.History.Enabled || cfg.Config.API.TransactionSubmissionEnabled || cfg.Token == "") {
		return nil, errors.New("ACCEPTANCE_BASE_SLIPSTREAM_HISTORY_REQUIRED")
	}
	s, err := NewWithBlockHashControls(cfg, controls, manualProbes)
	if err != nil {
		return nil, err
	}
	s.fixedHistoryBlock = historyHeight
	return s, nil
}

func newService(cfg *config.Snapshot, source SnapshotSource, controls rpc.BlockHashControlSource, manualProbes bool) (*Service, error) {
	if e := cfg.Config.Validate("chain-parser-go"); e != nil {
		return nil, e
	}
	if cfg.Config.Service.Role != "online" {
		return nil, errors.New("ANALYTICS_REQUIRES_JOB_ENTRY")
	}
	if source != nil {
		for _, ch := range cfg.Config.Chains {
			if ch.OPOrigin != nil {
				return nil, errors.New("OP_ORIGIN_NORMAL_SOURCE_REQUIRED")
			}
			if ch.BeaconFinality != nil {
				return nil, errors.New("BEACON_NORMAL_SOURCE_REQUIRED")
			}
			if ch.ParliaFinality != nil {
				return nil, errors.New("PARLIA_NORMAL_SOURCE_REQUIRED")
			}
		}
	}
	checkpointContext, checkpointStop := context.WithCancel(context.Background())
	runContext, runCancel := context.WithCancel(context.Background())
	s := &Service{runContext: runContext, runCancel: runCancel, actors: map[string]*chainActor{}, checkpointContext: checkpointContext, checkpointStop: checkpointStop, checkpointGate: make(chan struct{}, 1), constructedAt: time.Now(), scopeTimings: map[string]*scopeRestoreStats{}, recoveries: map[string]*bootstrap.EmbeddedScopeStore{}, cfg: cfg, source: source, stores: map[string]*reducer.Store{}, adapters: map[string]*evm.Adapter{}, log: observability.New(os.Stdout, "chain-parser-go", cfg.Config.Service.Role, cfg.Release, cfg.PublicHash, cfg.Config.Logging)}
	s.manualProbes = manualProbes
	s.sourceGate = make(chan struct{}, 1)
	s.rawSources = map[string]*rawRecorder{}
	s.wake = make(chan struct{}, 1)
	s.baselineRouting = make(map[string]*baselineSelection)
	s.chainPositions = configuredChainPositions(cfg.Config.Chains)
	for _, chain := range cfg.Config.Chains {
		s.actorLocked(chain.Key)
	}
	for _, chain := range cfg.Config.Chains {
		s.scopeTimings[chain.Key] = newScopeRestoreStats(chain)
		store, e := reducer.OpenWithLogger(filepath.Join(cfg.Resolve(cfg.Config.State.Path), strings.ReplaceAll(chain.Key, ":", "-")), chain.Owner, chain.Assignment, chain.ReorgWindow, observability.PebbleLogger{Log: s.log})
		if e != nil {
			s.Close()
			return nil, e
		}
		s.stores[chain.Key] = store
		if source == nil {
			client, err := newChainRPC(chain, time.Duration(cfg.Config.Journal.TimeoutMS)*time.Millisecond, cfg.Config.Journal.MaxBytes)
			if err != nil {
				s.Close()
				return nil, err
			}
			client.SetBlockHashControls(controls)
			if chain.BaselineAttemptBudgetMS != nil && len(chain.RPCURLs) > 1 {
				if peers := client.Providers(); len(peers) > 1 {
					s.baselineRouting[chain.Key] = &baselineSelection{}
				}
			}
			s.adapters[chain.Key] = &evm.Adapter{Client: client, Chain: chain, OnlineMaxAgeMS: cfg.Config.MaxBaselineAgeMS(chain.Key)}
			if chain.OPOrigin != nil {
				s.adapters[chain.Key].OPOriginProofFile = cfg.Resolve(chain.OPOrigin.ProofFile)
				s.adapters[chain.Key].OPOriginMaxAgeMS = cfg.Config.MaxBaselineAgeMS(chain.Key)
			}
			if raw := cfg.Config.Journal.RawEvidence; raw != nil {
				archive, err := ingest.OpenArchive(filepath.Join(cfg.Resolve(cfg.Config.State.Path), "raw-evidence", strings.ReplaceAll(chain.Key, ":", "-")), ingest.ArchiveLimits{MaxBytes: raw.MaxBytes, MaxRecords: raw.MaxRecords, MaxRecordBytes: raw.MaxRecordBytes})
				if err != nil {
					s.Close()
					return nil, err
				}
				tracker := newRawRecorder(chain.Key, archive)
				s.rawSources[chain.Key] = tracker
				s.adapters[chain.Key].Client.SetHTTPRecorder(tracker.captureHTTP)
				s.adapters[chain.Key].Client.SetTransportFailureRecorder(tracker.captureTransportFailure)
			}
		}
	}
	if e := s.initRuntimeSources(); e != nil {
		s.Close()
		return nil, e
	}
	maintenance, e := NewRawMaintenance(s, cfg.Config.Journal.RawMaintenance)
	if e != nil {
		s.Close()
		return nil, e
	}
	s.rawMaintenance = maintenance
	return s, nil
}
func (s *Service) Start(ctx context.Context) (result error) {
	parent := ctx
	ctx, finish, err := s.beginOperation(ctx)
	if err != nil {
		return err
	}
	defer finish()
	s.lifecycleMu.Lock()
	if s.closed.Load() {
		s.lifecycleMu.Unlock()
		return errors.New("SERVICE_CLOSED")
	}
	if s.started.Load() {
		if s.activeContext != nil && s.activeContext.Err() != nil {
			err := s.activeContext.Err()
			s.lifecycleMu.Unlock()
			return err
		}
		s.lifecycleMu.Unlock()
		return nil
	}
	if previous := s.startup; previous != nil {
		s.lifecycleMu.Unlock()
		completed := func() error {
			if previous.err != nil {
				return previous.err
			}
			return ctx.Err()
		}
		select {
		case <-ctx.Done():
			if parent.Err() == nil && !s.closed.Load() {
				<-previous.done
				return completed()
			}
			return ctx.Err()
		case <-previous.done:
			return completed()
		}
	}
	attempt := &startupAttempt{done: make(chan struct{}), lifetime: parent}
	s.startup = attempt
	run, cancelRun := context.WithCancel(s.runContext)
	stopParent := context.AfterFunc(parent, cancelRun)
	s.activeContext = run
	s.lifecycleMu.Unlock()
	defer func() {
		if result != nil {
			stopParent()
			cancelRun()
			s.resetStartupRun()
			s.lifecycleMu.Lock()
			if s.startup == attempt {
				s.startup = nil
				s.activeContext = nil
			}
			s.lifecycleMu.Unlock()
		}
		attempt.err = result
		close(attempt.done)
	}()
	if err := ctx.Err(); err != nil {
		return err
	}
	if s.cfg.Config.Journal.Transport == "kafka" && s.control == nil {
		cfg := s.cfg.Config.Control
		pg, e := control.OpenConfigured(ctx, s.cfg.ControlDSN, filepath.Dir(s.cfg.Resolve(cfg.DSNFile)), cfg.AllowPlaintext)
		if e != nil {
			return e
		}
		s.lifecycleMu.Lock()
		s.control = pg
		s.lifecycleMu.Unlock()
	}
	s.initHistoryLifecycle(run)
	s.startRuntimeSourcesAsync(run)
	results := make(chan chainStartResult, len(s.cfg.Config.Chains))
	s.lifecycleMu.Lock()
	if s.closed.Load() || ctx.Err() != nil {
		s.lifecycleMu.Unlock()
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return errors.New("SERVICE_CLOSED")
	}
	if err := s.startDecoderPublisher(run); err != nil {
		s.lifecycleMu.Unlock()
		return err
	}
	s.actorWG.Add(len(s.cfg.Config.Chains))
	for index, chain := range s.cfg.Config.Chains {
		go s.runChainActor(run, chain, index, results)
	}
	s.lifecycleMu.Unlock()
	failures := make([]error, len(s.cfg.Config.Chains))
	for range s.cfg.Config.Chains {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case first := <-results:
			failures[first.index] = first.err
			if first.err != nil {
				continue
			}
			// The first completed active chain or legitimate standby opens the
			// service. Other registered attempts remain owned by their workers.
			s.lifecycleMu.Lock()
			if s.closed.Load() || ctx.Err() != nil {
				s.lifecycleMu.Unlock()
				if ctx.Err() != nil {
					return ctx.Err()
				}
				return errors.New("SERVICE_CLOSED")
			}
			if err := s.startWebsockets(run); err != nil {
				s.lifecycleMu.Unlock()
				return err
			}
			if err := s.rawMaintenance.Start(run); err != nil {
				s.lifecycleMu.Unlock()
				return err
			}
			if err := ctx.Err(); err != nil {
				s.lifecycleMu.Unlock()
				return err
			}
			s.started.Store(true)
			s.startCheckpointWorker(run)
			s.lifecycleMu.Unlock()
			return nil
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	// Preserve the configured first-error contract even when completion order
	// differs. A source error is never treated as a legitimate writer standby.
	return failures[0]
}
func (s *Service) reanchor(ctx context.Context, chain config.Chain, fork bool) error {
	return s.reanchorScope(ctx, chain, fork, nil)
}
func (s *Service) reanchorScope(ctx context.Context, chain config.Chain, fork bool, requested []string) error {
	return s.reanchorScopeAt(ctx, chain, fork, requested, nil)
}

func (s *Service) reanchorScopeAt(ctx context.Context, chain config.Chain, fork bool, requested []string, fixed *domain.BlockRef) error {
	return s.reanchorAttempt(ctx, chain, fork, requested, fixed, newBaselineAttempt(chain))
}

func (s *Service) reanchorAttempt(parent context.Context, chain config.Chain, fork bool, requested []string, fixed *domain.BlockRef, attempt *baselineAttempt) (result error) {
	started := time.Now()
	var observed domain.BlockRef
	var publishedRef *domain.SnapshotRef
	defer func() {
		if result != nil || publishedRef != nil {
			s.traceBlock(chain.Key, "baseline", started, observed, publishedRef, fork, s.traceResult(parent, result))
		}
	}()
	ctx, cancel := attempt.limit(parent)
	defer cancel()
	attempt.recoveredFrom = ""
	attempt.alignment = nil
	var blocked *config.PoolConfig
	defer func() {
		if !attempt.publishing && attempt.check(parent) == errBaselineAttemptBudget {
			result = errBaselineAttemptBudget
		}
		// A cold catalog can return without publishing a replacement.
		// Only a real publication clears the preceding recovery failure.
		if result != nil || attempt.publishing {
			s.observeRecoveryResult(chain.Key, result, blocked)
		}
	}()
	// A different chain may already have opened the HTTP service while this
	// chain is still acquiring its writer. Control requests cannot use the
	// local-development publication path in the absence of that Kafka lease.
	if s.cfg.Config.Journal.Transport == "kafka" && s.session(chain.Key) == nil {
		return errors.New("LEASE_NOT_OWNED")
	}
	chain = s.runtimeCatalogChain(chain)
	selected, err := s.targetScopeChain(chain, requested)
	if err != nil {
		return err
	}
	chain = selected
	ctx, beaconView, err := s.beaconContext(ctx, chain)
	if err != nil {
		return err
	}
	ctx, parliaView, err := s.parliaContext(ctx, chain)
	if err != nil {
		return err
	}
	anchorTag := chain.Confirmation
	if beaconView != nil {
		anchorTag = beaconView.proof.BlockTag()
	}
	if parliaView != nil {
		anchorTag = parliaView.tag()
	}
	if fixed != nil {
		if parliaView != nil {
			if err := parliaView.check(*fixed); err != nil {
				return err
			}
		}
		anchorTag = fmt.Sprintf("0x%x", fixed.Number)
	}
	var selection *RuntimeScopeSelection
	currentHeadRequest := fixed == nil && len(requested) == 0
	if len(chain.Pools) == 0 && s.source == nil {
		s.setScopeTarget(chain.Key, 0)
		head, err := s.observeChainHeader(ctx, chain, anchorTag)
		observed = head
		if err != nil {
			return err
		}
		if fixed != nil && head != *fixed {
			return ingest.ErrFactoryStale
		}
		selection, err = s.prepareColdRuntimeScope(ctx, chain, head)
		if err != nil || selection == nil {
			return err
		}
		chain.Pools = selection.Frozen.Configs()
		fixed = &head
		anchorTag = fmt.Sprintf("0x%x", head.Number)
	}
	finishMetrics := s.startScopeMetrics(chain.Key)
	defer func() { finishMetrics(result) }()
	// Retain the checked finality views for the commit gates and sidecars,
	// without making their lifetime depend on the acquisition deadline.
	sidecarContext := parent
	if beaconView != nil {
		sidecarContext = evm.WithBeaconExecutionFinality(sidecarContext, beaconView.proof)
		sidecarContext = context.WithValue(sidecarContext, beaconOwnerKey{}, beaconView)
	}
	if parliaView != nil {
		sidecarContext = context.WithValue(sidecarContext, parliaOwnerKey{}, parliaView)
	}
	owner := sidecarContext
	endCapture := func() {}
	if s.rawMaintenance != nil {
		captured, finish, err := s.rawMaintenance.BeginBaselineCapture(owner, chain.Key)
		if err != nil {
			return err
		}
		owner = captured
		var stop context.CancelFunc
		ctx, stop = attempt.limit(owner)
		defer stop()
		endCapture = finish
		defer finish()
	}
	s.setScopeTarget(chain.Key, len(chain.Pools))
	if selection == nil {
		selection, err = s.freezeRuntimeScope(ctx, chain)
		if err != nil {
			return err
		}
	}
	buffer, err := s.beginScopeAcquisition(chain)
	if err != nil {
		return err
	}
	store := s.stores[chain.Key]
	defer func() {
		if err := store.ReleaseScopeBuffer(buffer); err != nil && len(attempt.initial.next) != 0 {
			attempt.initial.next = nil
			result = errors.Join(result, err)
		}
	}()
	old, oldHistoryGaps := store.DurableRefAndHistoryGaps()
	revoked := store.ReorgRevoked()
	if w := s.session(chain.Key); w != nil {
		revoked = revoked || w.reorgUnresolved == "ONLINE_SCOPE_REVOKED"
		if w.expiredFloor != nil && old.JournalSeq == 0 {
			old = w.expiredFloor.Reference
			oldHistoryGaps = w.expiredFloor.HistoryGaps
		}
	}
	var snapshot domain.Snapshot
	var digest string
	var sample *baselineSample
	if s.source != nil {
		var e error
		select {
		case s.sourceGate <- struct{}{}:
		case <-ctx.Done():
			return ctx.Err()
		}
		if e = attempt.check(ctx); e != nil {
			<-s.sourceGate
			return e
		}
		snapshot, e = s.source(ctx, chain)
		observed = snapshot.Reference.Block
		<-s.sourceGate
		if e != nil {
			return e
		}
		if e = snapshot.Validate(chain.Owner, chain.Assignment); e != nil {
			return e
		}
		if snapshot.Reference.Block.ChainKey != chain.Key {
			return errors.New("BASELINE_WRONG_CHAIN")
		}
		if fixed != nil && snapshot.Reference.Block != *fixed {
			return ingest.ErrFactoryStale
		}
	} else {
		base := s.adapters[chain.Key]
		a := base.CopyWithChain(chain)
		if e := a.Client.VerifyEVM(ctx, chain.Key, chain.Genesis); e != nil {
			return e
		}
		stateCtx := ctx
		if fixed != nil {
			stateCtx = evm.WithPinnedBlockReference(ctx, *fixed)
		}
		if group, _ := ctx.Value(rawCaptureKey{}).(*rawCapture); group != nil {
			stateCtx = group.captureNativeBody(stateCtx)
		}
		// Track only the current state read. Identity, explicit witnesses,
		// pinned recovery and subsequent confirmation keep their own routing.
		if selector := s.baselineRouting[chain.Key]; selector != nil && fixed == nil && chain.BaselineAttemptBudgetMS != nil {
			stateCtx, sample, err = selector.begin(stateCtx, chain, a.Client.Providers())
			if err != nil {
				return err
			}
			defer func() {
				if sample != nil && !sample.qualified && parent.Err() == nil && !errors.Is(result, rpc.ErrRecordingFailed) {
					// A provider timing out under our budget should not lead
					// every subsequent attempt. Never penalize caller cancellation.
					if ctx.Err() == nil || context.Cause(ctx) == errBaselineAttemptBudget && sample.read.Failed(sample.preferred.id) {
						sample.reject()
					}
				}
			}()
		}
		var committed *evm.BaselineLookup
		var chosen *committedBaseline
		raw := s.rawSources[chain.Key]
		if w := s.session(chain.Key); w != nil {
			digest, err = recoveryDigest(chain)
			if err != nil {
				return err
			}
			candidate := w.recovery
			w.recovery = nil
			if candidate != nil && w.takeover && !fork && currentHeadRequest && !revoked &&
				w.reorgUnresolved == "" && !store.ReorgPending() && s.rawMaintenance == nil &&
				(raw == nil || int64(len(candidate.evidence.Payload)) <= raw.archive.Limits().MaxRecordBytes) {
				committed = &evm.BaselineLookup{}
				committed.SameBlock = func(read context.Context, ref domain.BlockRef) []domain.Pool {
					if !candidate.available(read, chain, ref, digest, s.cfg.Config.MaxBaselineAgeMS(chain.Key), a.Client.MaxBytes, sample) {
						return nil
					}
					chosen = candidate
					attempt.recoveredFrom = candidate.source()
					// The provider supplied witnesses, not the complete pool read.
					sample = nil
					return candidate.snapshot.Pools
				}
				committed.Align = func(read context.Context, ref domain.BlockRef, pools []domain.Pool, receipts []evm.Receipt) error {
					aligned, err := s.alignCommittedTail(read, a, candidate, digest, ref, pools, receipts)
					if err == nil && aligned != nil {
						chosen, sample = candidate, nil
						attempt.alignment = aligned
					}
					return err
				}
			}
		}
		block, pools, failedPool, e := a.ReadBaselineStateFrom(stateCtx, anchorTag, committed)
		observed = block
		if e != nil {
			if failedPool >= 0 {
				blocked = &chain.Pools[failedPool]
				if !fork && fixed == nil && stateCtx.Err() == nil {
					attempt.initial.exclude(chain.Pools, failedPool, e)
				}
			}
			return e
		}
		if fixed != nil && block != *fixed {
			return ingest.ErrFactoryStale
		}
		if chosen != nil && raw != nil {
			receipt, err := chosen.retain(raw)
			if err != nil {
				return errors.Join(rpc.ErrRecordingFailed, err)
			}
			s.log.Event("info", "baseline_unit_archived", map[string]any{
				"chain_key": chain.Key, "journal_seq": chosen.snapshot.Reference.JournalSeq, "raw_id": receipt.ID,
				"source": receipt.Owner.ProviderID, "payload_sha256": receipt.Digest, "bytes": receipt.Bytes,
			})
		}
		if old.Block.ChainKey == block.ChainKey && old.Block.Hash == block.Hash && old.Block != block {
			return errors.New("BASELINE_BLOCK_METADATA_CONFLICT")
		}
		if beaconView != nil {
			if err := beaconView.check(block); err != nil {
				return err
			}
		}
		if parliaView != nil {
			if fixed == nil && block != parliaView.proof.FinalizedReference() {
				return errors.New("PARLIA_FINALITY_HEAD_CONFLICT")
			}
			if err := parliaView.check(block); err != nil {
				return err
			}
		}
		unresolved := store.ReorgPending()
		if w := s.session(chain.Key); w != nil {
			unresolved = unresolved || w.reorgUnresolved != ""
		}
		if unresolved {
			if e := a.ConfirmBlock(ctx, block); e != nil {
				return e
			}
			if revoked {
				previous := old
				if w := s.session(chain.Key); w != nil && w.floor.JournalSeq > previous.JournalSeq {
					previous = w.floor
				}
				if previous.Block.Number > block.Number {
					fork = true
				} else {
					anchor, e := a.Header(ctx, fmt.Sprintf("0x%x", previous.Block.Number))
					if e != nil {
						return e
					}
					if e = a.ConfirmBlock(ctx, anchor); e != nil {
						return e
					}
					if anchor.Hash == previous.Block.Hash && anchor != previous.Block {
						return errors.New("BASELINE_BLOCK_METADATA_CONFLICT")
					}
					if chain.Confirmation == "finalized" && anchor.Number == block.Number && anchor != block {
						return errors.New("FINALIZED_BASELINE_CONFLICT")
					}
					fork = anchor.Hash != previous.Block.Hash
				}
			}
		}
		snapshot, e = domain.NewCurrentStateBaseline(block, pools, chain.Owner, chain.Assignment, old.Block.Number)
		if e != nil {
			return e
		}
		if !fork && (block.Number > old.Block.Number || block.Number == old.Block.Number && block.Hash == old.Block.Hash) {
			// Reanchoring the online scope does not backfill earlier history.
			snapshot.HistoryGaps = append(oldHistoryGaps, snapshot.HistoryGaps...)
		}
	}
	snapshot.Reference.OnlineGeneration = old.OnlineGeneration + 1
	snapshot.Reference.WriterEpoch = old.WriterEpoch + 1
	// Expanding at the current block changes scope, not the writer. The
	// development transport has no lease allocator to supply this epoch.
	sameBlockExpansion := !fork && fixed != nil && len(requested) != 0 && *fixed == old.Block
	if sameBlockExpansion {
		snapshot.Reference.WriterEpoch = old.WriterEpoch
	}
	snapshot.Reference.JournalSeq = old.JournalSeq + 1
	if old.CanonicalEpoch > snapshot.Reference.CanonicalEpoch {
		snapshot.Reference.CanonicalEpoch = old.CanonicalEpoch
	}
	if fork && s.control == nil {
		snapshot.Reference.CanonicalEpoch++
	}
	if e := bootstrap.CheckFresh(snapshot, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(chain.Key)); e != nil {
		return e
	}
	if e := s.verifyRuntimeAnchor(ctx, chain, snapshot.Reference.Block); e != nil {
		return e
	}
	if e := attempt.check(ctx); e != nil {
		return e
	}
	if sample != nil {
		sample.qualify()
	}
	if w := s.session(chain.Key); w != nil {
		// Generation allocation has its own bounded PG operation. Its elapsed
		// time still counts against the same acquisition deadline.
		if e := w.baseline(owner, &snapshot, fork); e != nil {
			return e
		}
		if e := attempt.check(ctx); e != nil {
			return e
		}
	}
	if sameBlockExpansion && (snapshot.Reference.WriterEpoch != old.WriterEpoch || snapshot.Reference.CanonicalEpoch != old.CanonicalEpoch) {
		return errors.New("POOL_SCOPE_REFERENCE_CHANGED")
	}
	if e := s.bindParliaSnapshot(ctx, &snapshot); e != nil {
		return e
	}
	if w := s.session(chain.Key); w != nil && s.source == nil {
		w.policy = scopePolicy{ref: snapshot.Reference, digest: digest}
	}
	if e := s.publishRecoveredScope(ctx, owner, attempt, chain, snapshot, buffer, old, selection); e != nil {
		return e
	}
	publishedRef = &snapshot.Reference
	if sample != nil {
		sample.commit()
	}
	endCapture()
	ctx = sidecarContext
	s.recordHistoryBaseline(ctx, chain, snapshot)
	if err := s.tickRuntimeSources(ctx, chain); err != nil {
		s.log.Event("warn", "catalog_qualification_pending", chainFailureFields(chain.Key, err))
	}
	s.log.Event("info", "baseline_committed", map[string]any{"chain_key": chain.Key, "online_generation": snapshot.Reference.OnlineGeneration, "journal_seq": snapshot.Reference.JournalSeq, "history_gap_count": len(snapshot.HistoryGaps)})
	return nil
}
func (s *Service) Tick(ctx context.Context) {
	ctx, finish, err := s.beginOperation(ctx)
	if err != nil {
		return
	}
	defer finish()
	var running sync.WaitGroup
	for _, chain := range s.cfg.Config.Chains {
		actor := s.actor(chain.Key)
		// Concurrent explicit ticks must not accumulate goroutines waiting for
		// an already busy chain. Production wakeups use the bounded queue.
		if !actor.mu.TryLock() {
			continue
		}
		running.Add(1)
		go func(chain config.Chain, actor *chainActor) {
			defer running.Done()
			defer actor.mu.Unlock()
			s.tickChain(ctx, chain, actor)
		}(chain, actor)
	}
	running.Wait()
}

func (s *Service) tickChain(ctx context.Context, chain config.Chain, actor *chainActor) {
	if s.closed.Load() {
		return
	}
	// WS and polling share the explicit polling check budget. Hints cannot
	// multiply source requests or bypass backoff via
	// repeated reanchor/lease acquisition. Cancellation still revokes promptly.
	now := time.Now()
	eligible := chain.Websocket == nil || ctx.Err() != nil || !now.Before(actor.nextHTTP)
	if eligible && chain.Websocket != nil {
		actor.nextHTTP = now.Add(time.Duration(s.cfg.Config.Journal.PollMS) * time.Millisecond)
	}
	if s.control != nil {
		w := s.session(chain.Key)
		if w == nil {
			if !eligible {
				return
			}
			writer, e := s.openSession(ctx, chain)
			if e != nil {
				if errors.Is(e, control.ErrLeaseNotOwned) {
					s.startStandby(chain, actor)
				}
				return
			}
			s.setSession(chain.Key, writer)
			if e = s.reanchor(ctx, chain, false); e != nil {
				s.failChain(ctx, chain, e, "chain_sync_failed")
			}
			return
		} else {
			if e := w.heartbeat(ctx); e != nil {
				s.failChain(ctx, chain, e, "writer_lease_lost")
				return
			}
		}
	}
	if !eligible {
		return
	}
	s.retryHistoryBaseline(ctx, chain)
	if s.source != nil {
		return
	}
	if e := s.syncChain(ctx, chain); e != nil {
		s.failChain(ctx, chain, e, "chain_sync_failed")
	} else if e := s.tickRuntimeSources(ctx, chain); e != nil {
		s.log.Event("warn", "catalog_qualification_pending", chainFailureFields(chain.Key, e))
	}
}
func (s *Service) syncChain(ctx context.Context, ch config.Chain) (result error) {
	store, a := s.stores[ch.Key], s.adapters[ch.Key]
	current, ready := store.Current()
	if !ready {
		return s.reanchor(ctx, ch, false)
	}
	started, stage := time.Now(), "head"
	var observed domain.BlockRef
	var readFailure error
	defer func() {
		// An alternate read or a successful reanchor can mask a failed
		// block. Keep its observation distinct from the recovery span.
		if readFailure != nil {
			s.traceBlock(ch.Key, stage, started, observed, nil, false, s.traceResult(ctx, readFailure))
		} else if result != nil {
			s.traceBlock(ch.Key, stage, started, observed, nil, false, s.traceResult(ctx, result))
		}
	}()
	ctx, beaconView, e := s.beaconContext(ctx, ch)
	if e != nil {
		return e
	}
	ctx, parliaView, e := s.parliaContext(ctx, ch)
	if e != nil {
		return e
	}
	tag := ch.Confirmation
	if beaconView != nil {
		tag = beaconView.proof.BlockTag()
	}
	if parliaView != nil {
		tag = parliaView.tag()
	}
	var reader interface {
		Header(context.Context, string) (domain.BlockRef, error)
	} = a
	settlement := ch.Key == "evm:43114" && ch.BlockIntegrity == evm.ChainNativeCommitmentsV2 && tag == "finalized"
	var avalancheHead *avalancheHeadReader
	if settlement {
		avalancheHead = &avalancheHeadReader{adapter: a}
		reader = avalancheHead
	} else if ch.OPOrigin != nil {
		reader = evm.OPCurrentHeaderReader{Adapter: a, Current: current.Reference.Block}
	}
	head, e := s.readObservedHeader(ctx, ch, reader, tag)
	observed = head
	if e != nil {
		return e
	}
	stateCtx := avalancheHead.withSuccessors(ctx)
	if beaconView != nil {
		if err := beaconView.check(head); err != nil {
			return err
		}
	}
	if parliaView != nil {
		if head != parliaView.proof.FinalizedReference() {
			return errors.New("PARLIA_FINALITY_HEAD_CONFLICT")
		}
		if err := parliaView.check(current.Reference.Block); err != nil {
			return err
		}
	}
	published := current.Reference.Block
	if head.ChainKey != published.ChainKey || (head.Hash == published.Hash && head != published) {
		return errors.New("INGEST_CURRENT_BLOCK_IDENTITY")
	}
	if head.Number < published.Number {
		// Different providers can serve the same chain at different head
		// heights. Use the canonical numeric lookup before declaring a fork.
		confirmed, err := s.readObservedHeader(ctx, ch, reader, fmt.Sprintf("0x%x", published.Number))
		if err != nil {
			return err
		}
		if confirmed.ChainKey != published.ChainKey || confirmed.Number != published.Number ||
			(confirmed.Hash == published.Hash && confirmed != published) {
			if tag == "finalized" {
				return errors.New("FINALIZED_CURRENT_BLOCK_IDENTITY")
			}
			return errors.New("INGEST_CURRENT_BLOCK_IDENTITY")
		}
		if confirmed == published {
			return bootstrap.CheckFresh(current, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key))
		}
	}
	// Live updates obey the same clock admission as HEAD_FIRST recovery.
	candidate := current
	candidate.Reference.Block = head
	if e := bootstrap.CheckFresh(candidate, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
		return e
	}
	reanchorHead := func() error {
		if e := bootstrap.CheckFresh(candidate, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
			return e
		}
		if s.catalogRuntime[ch.Key] != nil {
			canonical, err := s.readObservedHeader(ctx, ch, reader, fmt.Sprintf("0x%x", published.Number))
			if err != nil {
				return err
			}
			if canonical.ChainKey != published.ChainKey || canonical.Number != published.Number ||
				(canonical.Hash == published.Hash && canonical != published) {
				return errors.New("INGEST_CURRENT_BLOCK_IDENTITY")
			}
			if canonical == published {
				// Qualify the new catalog anchor while the current owner can
				// still authorize it. Publish the replacement atomically.
				owner := s.captureRuntimeOwner(ch)
				if !owner.Valid || owner.Ref != current.Reference {
					return ingest.ErrFactoryStale
				}
				ref := owner.Ref
				ref.Block = head
				if err = s.ensureRuntimeCatalogAnchor(ctx, ch, ref); err != nil {
					return err
				}
				return s.reanchorScopeAt(stateCtx, ch, false, nil, &head)
			}
		}
		// Revoke the old scope before admitting a new baseline. Reanchor
		// distinguishes a canonical gap from a fork at the old anchor.
		if e := s.revokeScope(ctx, ch, current); e != nil {
			return e
		}
		return s.reanchorScopeAt(stateCtx, ch, false, nil, &head)
	}
	if head.Number > current.Reference.Block.Number && head.Number-current.Reference.Block.Number > s.cfg.Config.Startup.MaxTail {
		return reanchorHead()
	}
	if beaconView != nil {
		tailCtx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		number := evm.BeaconAncestorReader{Adapter: a}
		hash := evm.TailHeaderReader{Adapter: a}
		reads := tailHeaderReads{
			number: func(c context.Context, tag string) (domain.BlockRef, error) {
				return s.readObservedReference(c, ch, number.Header, tag)
			},
			hash: func(c context.Context, id string) (domain.BlockRef, error) {
				return s.readObservedReference(c, ch, hash.HeaderByHash, id)
			},
		}
		err := beaconView.admitTail(tailCtx, head, current.Reference.Block, reads)
		cancel()
		if err != nil {
			return err
		}
	}
	if head == current.Reference.Block {
		// The committed scope already covers this block. Let the catalog tick
		// qualify its new fence even if the scope request's deadline elapsed.
		return s.verifyRuntimeAnchor(ctx, ch, head)
	}
	if head.Number < current.Reference.Block.Number {
		return s.recoverFork(ctx, ch, current, nil)
	}
	if head.Number == current.Reference.Block.Number {
		return s.recoverForkFrom(stateCtx, ch, current, nil, &forkObservation{head: head})
	}
	tail := map[uint64]domain.BlockRef{head.Number: head}
	stage = "ancestry"
	var tailErr error
	if beaconView == nil && parliaView == nil {
		// A directory qualification can fail before pool state is read.
		// Decide a proven fork from the head's own ancestry, even when the
		// old anchor still appears in a lagging source's numeric lookup.
		tail, tailErr = s.readObservedTail(ctx, ch, a, published, head)
		if errors.Is(tailErr, rpc.ErrRecordingFailed) {
			return tailErr
		}
		if errors.Is(tailErr, errObservedTailFork) {
			return s.recoverForkFrom(stateCtx, ch, current, nil, &forkObservation{head: head, tail: tail})
		}
	}
	// Staged and sequential reads both publish each intermediate block.
	// Avalanche settlement publishes a whole group at its final boundary.
	if tailErr == nil && !settlement && head.Number-published.Number > 1 {
		first := tail[published.Number+1]
		if beaconView != nil {
			first = beaconView.firstAncestor
		} else if parliaView != nil {
			first, _ = parliaView.proof.FinalizedAncestor(published.Number + 1)
		}
		if expiredPinnedTail(published, head, first, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)) {
			if err := ctx.Err(); err != nil {
				return err
			}
			s.observeExpiredTail(ch.Key)
			return reanchorHead()
		}
	}
	stage = "scope"
	a, selection, err := s.runtimeScopeAdapter(ctx, ch, current)
	if err != nil {
		if errors.Is(err, errHistoricalFactoryRequalificationPending) && tailErr == nil {
			// Keep the committed branch within its existing freshness bound and
			// let the catalog tick retry after the history worker checks the seal.
			return bootstrap.CheckFresh(current, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key))
		}
		// A newly orphaned anchor can fail qualification before any
		// replacement state is read. Check its identity while the old
		// snapshot is still available for a bounded reorg.
		if !errors.Is(err, ingest.ErrFactoryStale) {
			return err
		}
		anchor, check := s.readObservedHeader(ctx, ch, reader, fmt.Sprintf("0x%x", published.Number))
		if check != nil {
			return err
		}
		if anchor.ChainKey != published.ChainKey || anchor.Number != published.Number ||
			(anchor.Hash == published.Hash && anchor != published) {
			return errors.New("INGEST_CURRENT_BLOCK_IDENTITY")
		}
		if anchor.Hash != published.Hash {
			return s.recoverFork(ctx, ch, current, nil)
		}
		return err
	}
	recoverRead := func(cause error) error {
		readFailure = cause
		if errors.Is(cause, bootstrap.ErrBaselineTooOld) && head.Number > current.Reference.Block.Number {
			return reanchorHead()
		}
		// Recheck the latest committed block before treating the failed
		// read as a transient source or catalog problem.
		published := current.Reference.Block
		anchor, check := s.readObservedHeader(ctx, ch, a, fmt.Sprintf("0x%x", published.Number))
		if check != nil {
			return cause
		}
		if anchor.ChainKey != published.ChainKey || anchor.Number != published.Number ||
			(anchor.Hash == published.Hash && anchor != published) {
			return errors.New("INGEST_CURRENT_BLOCK_IDENTITY")
		}
		if anchor.Hash != published.Hash {
			return s.recoverFork(ctx, ch, current, a)
		}
		return s.recoverCatalogPancakeLm(ctx, ch, current, head, selection, cause)
	}
	if tailErr != nil {
		stage = "ancestry"
		return recoverRead(tailErr)
	}
	readCtx := evm.WithBlockReferenceCheck(stateCtx, func(ref domain.BlockRef) error {
		if ref.ChainKey != ch.Key || ref.Number <= published.Number || ref.Number > head.Number {
			return nil
		}
		if expected, pinned := tail[ref.Number]; pinned && ref == expected {
			return nil
		}
		if beaconView != nil && strings.EqualFold(ref.Hash, beaconView.hashes[ref.Number]) && ref.Hash != "" {
			return nil
		}
		if parliaView != nil && parliaView.proof.CoversFinalizedReference(ref) {
			return nil
		}
		return evm.ErrPinnedBlockMismatch
	})
	if settlement || s.rawSources[ch.Key] != nil {
		// The target may be many heights beyond the failing worker.
		started, observed = time.Now(), domain.BlockRef{}
		if settlement {
			stage = "settlement"
			err = s.syncAvalancheSettlement(readCtx, ch, current, head, a, selection, tail)
		} else {
			stage = "staged"
			err = s.syncStagedRuntime(readCtx, ch, current, head.Number, a, evm.TailHeaderReader{Adapter: a}, selection, tail)
		}
		if err != nil {
			readFailure = err
			var failed *ingest.StageError
			if errors.As(err, &failed) {
				observed = tail[failed.Height]
				if observed.ChainKey == "" {
					observed = domain.BlockRef{ChainKey: ch.Key, Number: failed.Height}
				}
			}
			applied, ok := store.Current()
			if ok {
				current = applied
			}
			if strings.Contains(err.Error(), "INGEST_PARENT_HASH_MISMATCH") {
				return s.recoverFork(ctx, ch, current, a)
			}
			return recoverRead(err)
		}
		return nil
	}
	for current.Reference.Block.Number < head.Number {
		h := current.Reference.Block.Number + 1
		started, stage = time.Now(), "sequential"
		observed = domain.BlockRef{ChainKey: ch.Key, Number: h}
		block, pools, facts, e := readCompleteWithLease(readCtx, a, s.session(ch.Key), fmt.Sprintf("0x%x", h))
		if e != nil {
			return recoverRead(e)
		}
		if block.Number != h {
			return recoverRead(errors.New("INGEST_BLOCK_HEIGHT_MISMATCH"))
		}
		observed = block
		if block.ParentHash != current.Reference.Block.Hash {
			return s.recoverFork(ctx, ch, current, a)
		}
		if !block.Extends(current.Reference.Block) {
			return recoverRead(errors.New("INGEST_BLOCK_CONTINUITY"))
		}
		if expected, pinned := tail[h]; pinned && block != expected {
			return recoverRead(errObservedHeadChanged)
		}
		if e := evm.VerifyNativePoolTransitions(a.Chain, current.Pools, pools, []domain.FactBlock{facts}); e != nil {
			return recoverRead(e)
		}
		next := current
		next.Reference.Block = block
		next.Reference.JournalSeq++
		next.Pools = pools
		if e := bootstrap.CheckFresh(next, uint64(time.Now().UnixMilli()), s.cfg.Config.MaxBaselineAgeMS(ch.Key)); e != nil {
			return recoverRead(e)
		}
		unit := journal.Unit{Kind: "BLOCK_COMMIT", Snapshot: next,
			NormalizedFacts: evm.NativeSwapJournalFacts(ch, next.Pools, []domain.FactBlock{facts}, nil)}
		gate := s.runtimeScopeGate(ctx, selection, next)
		var applyError error
		if w := s.session(ch.Key); w != nil {
			applyError = w.publishOwner(ctx, unit, nil, gate)
		} else {
			if e := gate(); e != nil {
				return e
			}
			applyError = store.ApplyLocalGuard(unit, gate)
		}
		if e = applyError; e != nil {
			return e
		}
		s.traceBlock(ch.Key, stage, started, block, &next.Reference, false, nil)
		current = next
	}
	return nil
}
func (s *Service) Handler() http.Handler {
	mux := http.NewServeMux()
	if s.manualProbes {
		mux.HandleFunc("POST /internal/chains/{chain}/acceptance-provider-refresh", s.acceptanceProviderRefresh)
	}
	mux.HandleFunc("POST /internal/chains/{chain}/ensure-pool-scope", s.ensurePoolScope)
	mux.HandleFunc("GET /internal/chains/{chain}/source-status", s.runtimeSourceStatus)
	mux.HandleFunc("GET /internal/chains/{chain}/quote-head", s.quoteHeadWithBudget)
	mux.HandleFunc("GET /internal/chains/{chain}/parlia-owner/{sequence}", s.parliaOwnerUnit)
	mux.HandleFunc("GET /internal/chains/{chain}/parlia-evidence/{id}", s.parliaOwnerEvidence)
	mux.HandleFunc("GET /internal/chains/{chain}/committed-body-source/{commit_id}", s.committedBodySource)
	if s.rawMaintenance != nil {
		mux.Handle("/internal/chains/", s.rawMaintenance.Handler())
	}
	mux.HandleFunc("GET /internal/chains/{chain}/source-evidence", func(w http.ResponseWriter, r *http.Request) {
		key := r.PathValue("chain")
		if s.stores[key] == nil {
			w.WriteHeader(404)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		profile, confirmation, policy := "", "", "CONFIGURED_PROVIDER_TAG"
		for _, chain := range s.cfg.Config.Chains {
			if chain.Key == key {
				profile, confirmation = chain.BlockIntegrity, chain.Confirmation
				if chain.BeaconFinality != nil {
					policy = "PINNED_BEACON_FINALITY"
				} else if chain.ParliaFinality != nil {
					policy = "PINNED_PARLIA_FINALITY"
				} else if chain.OPOrigin != nil {
					policy = "PROVIDER_TAG_WITH_FINALIZED_L1_ORIGIN"
				}
				break
			}
		}
		tracker := s.rawSources[key]
		if tracker == nil {
			_ = json.NewEncoder(w).Encode(map[string]any{"enabled": false, "source_kind": "raw-json-rpc-response", "block_integrity_profile": profile, "confirmation_tag": confirmation, "confirmation_policy": policy, "consensus_verified": false, "r02_complete": false})
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"enabled": true, "source_kind": "raw-json-rpc-response", "limits": tracker.archive.Limits(), "block_integrity_profile": profile, "confirmation_tag": confirmation, "confirmation_policy": policy, "consensus_verified": false, "r02_complete": false})
	})

	write := func(w http.ResponseWriter, status int, v any) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		json.NewEncoder(w).Encode(v)
	}
	mux.HandleFunc("GET /internal/chains/{chain}/history/liquidity", func(w http.ResponseWriter, r *http.Request) {
		s.historyLiquidity(w, r, write)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/history/swaps", func(w http.ResponseWriter, r *http.Request) {
		s.historySwaps(w, r, write)
	})
	mux.HandleFunc("GET /health/live", func(w http.ResponseWriter, r *http.Request) {
		live := !s.closed.Load()
		for _, store := range s.stores {
			if store.NeedsReopen() {
				live = false
			}
		}
		status := 200
		if !live {
			status = 503
		}
		write(w, status, map[string]bool{"live": live})
	})
	mux.HandleFunc("GET /health/startup", func(w http.ResponseWriter, r *http.Request) {
		code := 200
		if !s.started.Load() {
			code = 503
		}
		write(w, code, map[string]bool{"started": s.started.Load()})
	})
	mux.HandleFunc("GET /health/ready", func(w http.ResponseWriter, r *http.Request) {
		ready := s.hasReadyChain(r.Context())
		code := 200
		if !ready {
			code = 503
		}
		write(w, code, map[string]any{"ready": ready, "scope": "PARSER_STATE_SCOPE"})
	})
	mux.HandleFunc("GET /health/ready/chains", func(w http.ResponseWriter, r *http.Request) {
		report := make([]chainReadiness, len(s.cfg.Config.Chains))
		for i := range report {
			report[i].ChainKey = s.cfg.Config.Chains[i].Key
		}
		s.probeChains(r.Context(), report)
		write(w, 200, map[string][]chainReadiness{"chains": report})
	})
	mux.HandleFunc("GET /health/ready/{chain}", func(w http.ResponseWriter, r *http.Request) {
		key := r.PathValue("chain")
		if s.stores[key] == nil {
			write(w, 404, chainReadiness{ChainKey: key, Reason: "UNKNOWN_CHAIN"})
			return
		}
		report := []chainReadiness{{ChainKey: key}}
		code := 200
		if !s.probeChains(r.Context(), report) {
			code = 503
		}
		write(w, code, report[0])
	})
	metrics := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		for key, store := range s.stores {
			ready := 0
			if ref, ok := store.CurrentReference(); ok && s.currentReferenceFresh(ref) {
				ready = 1
			}
			fmt.Fprintf(w, "xone_parser_chain_ready{chain=%q} %d\n", key, ready)
		}
		fmt.Fprintf(w, "xone_checkpoint_cycles_total %d\nxone_checkpoint_failures_total %d\n", s.checkpointCycles.Load(), s.checkpointErrors.Load())
		fmt.Fprintf(w, "xone_checkpoint_auto_attempts_total %d\nxone_checkpoint_auto_failures_total %d\nxone_checkpoint_auto_completions_total %d\nxone_checkpoint_auto_noop_total %d\n", s.checkpointAutoAttempts.Load(), s.checkpointAutoFailures.Load(), s.checkpointAutoCompletions.Load(), s.checkpointAutoNoop.Load())
		fmt.Fprintf(w, "xone_log_dropped_total %d\nxone_log_write_errors_total %d\nxone_chain_sync_errors_total %d\n", s.log.Dropped.Load(), s.log.WriteErrors.Load(), s.lastError.Load())
		s.writeRecoveryMetrics(w)
		s.writeCheckpointAgeMetrics(w, uint64(time.Now().UnixMilli()))
		s.writeStorageMetrics(w)
		s.writeHistoryMetrics(r.Context(), w)
	})
	mux.Handle("GET /metrics", http.TimeoutHandler(metrics, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond, "METRICS_TIMEOUT"))
	mux.HandleFunc("GET /internal/config", func(w http.ResponseWriter, r *http.Request) {
		write(w, 200, map[string]any{"release": s.cfg.Release, "public_hash": s.cfg.PublicHash, "economic_hash": s.cfg.EconomicHash})
	})
	mux.HandleFunc("GET /internal/chains/{chain}/bootstrap", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		if store == nil {
			write(w, 404, map[string]string{"error": "UNKNOWN_CHAIN"})
			return
		}
		boot, ready := s.currentBootstrap(store)
		if !ready {
			write(w, 503, map[string]string{"error": "BOOTSTRAP_NOT_READY"})
			return
		}
		raw, e := journal.EncodeBootstrap(boot)
		if e != nil {
			write(w, 500, map[string]string{"error": "BOOTSTRAP_ENCODE"})
			return
		}
		if !s.canServeReference(r.Context(), boot.Snapshot.Reference) {
			write(w, 503, map[string]string{"error": "BOOTSTRAP_NOT_READY"})
			return
		}
		w.Header().Set("Content-Type", "application/x-protobuf")
		w.WriteHeader(200)
		_, _ = w.Write(raw)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/baseline", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		if store == nil {
			write(w, 404, map[string]string{"error": "UNKNOWN_CHAIN"})
			return
		}
		snapshot, ok := store.Current()
		if ok {
			snapshot, ok = s.checkedSnapshot(r.Context(), snapshot)
		}
		if !ok {
			write(w, 503, map[string]string{"error": "CHAIN_NOT_READY"})
			return
		}
		write(w, 200, snapshot)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/status", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		if store == nil {
			write(w, 404, map[string]string{"error": "UNKNOWN_CHAIN"})
			return
		}
		snapshot, ready := store.Current()
		if ready {
			snapshot, ready = s.checkedSnapshot(r.Context(), snapshot)
		}
		report := map[string]any{"ready": ready, "snapshot_ref": snapshot.Reference, "history_gaps": snapshot.HistoryGaps, "readiness_scope": "PARSER_STATE_SCOPE"}
		if selector := s.baselineRouting[r.PathValue("chain")]; selector != nil {
			report["baseline_rpc_selection"] = selector.status()
		}
		write(w, 200, report)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/journal", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		if store == nil {
			write(w, 404, map[string]string{"error": "UNKNOWN_CHAIN"})
			return
		}
		after, e := strconv.ParseUint(r.URL.Query().Get("after"), 10, 64)
		if e != nil {
			write(w, 400, map[string]string{"error": "INVALID_CURSOR"})
			return
		}
		records, e := store.Records(after, 100)
		if e != nil {
			write(w, 500, map[string]string{"error": "JOURNAL_READ_FAILED"})
			return
		}
		write(w, 200, records)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/checkpoint-recovery-catalog", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		c := s.cfg.Config.Journal.CheckpointStore
		if s.closed.Load() || store == nil || c == nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_UNAVAILABLE"})
			return
		}
		head, cursor, e := store.BootstrapHead()
		if e != nil || !s.canServeReference(r.Context(), head) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_NOT_READY"})
			return
		}
		remote, e := checkpoint.NewRemote(*c, s.cfg.Config.Journal.SourceAuthTokens[c.BaseURL], s.cfg.Config.Journal.MaxBytes, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_REMOTE_CONFIG"})
			return
		}
		defer remote.Close()
		dir := filepath.Join(s.cfg.Resolve(s.cfg.Config.State.Path), "checkpoints", strings.ReplaceAll(r.PathValue("chain"), ":", "-"))
		catalog, e := remote.RecoveryCatalog(dir, head, cursor, s.cfg.Config.Journal.Kafka.MaxTailRecords)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_RECOVERY_CATALOG_UNAVAILABLE"})
			return
		}
		if !s.canServeReference(r.Context(), head) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_SOURCE_CHANGED"})
			return
		}
		after, position, e := store.BootstrapHead()
		if s.closed.Load() || e != nil || after != head || position != cursor || !s.currentReferenceFresh(after) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_SOURCE_CHANGED"})
			return
		}
		write(w, 200, catalog)
	})
	mux.HandleFunc("GET /internal/chains/{chain}/checkpoint-catalog", func(w http.ResponseWriter, r *http.Request) {
		store := s.stores[r.PathValue("chain")]
		remoteConfig := s.cfg.Config.Journal.CheckpointStore
		if s.closed.Load() || store == nil || remoteConfig == nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_UNAVAILABLE"})
			return
		}
		boot, e := store.Bootstrap()
		if e != nil || !s.canServeReference(r.Context(), boot.Snapshot.Reference) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_NOT_READY"})
			return
		}
		remote, e := checkpoint.NewRemote(*remoteConfig, s.cfg.Config.Journal.SourceAuthTokens[remoteConfig.BaseURL], s.cfg.Config.Journal.MaxBytes, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_REMOTE_CONFIG"})
			return
		}
		defer remote.Close()
		dir := filepath.Join(s.cfg.Resolve(s.cfg.Config.State.Path), "checkpoints", strings.ReplaceAll(r.PathValue("chain"), ":", "-"))
		publication, e := remote.Catalog(dir, boot)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_UNPUBLISHED"})
			return
		}
		if !s.canServeReference(r.Context(), boot.Snapshot.Reference) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_SOURCE_CHANGED"})
			return
		}
		current, cursor, e := store.BootstrapHead()
		if s.closed.Load() || e != nil || current != boot.Snapshot.Reference || cursor != boot.Cursor || !s.currentReferenceFresh(current) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_CATALOG_SOURCE_CHANGED"})
			return
		}
		write(w, 200, publication)
	})
	mux.HandleFunc("GET /internal/checkpoints/status", func(w http.ResponseWriter, r *http.Request) {
		interval := uint64(0)
		if c := s.cfg.Config.Journal.CheckpointStore; c != nil {
			interval = c.PublishIntervalMS
		}
		write(w, 200, map[string]any{"enabled": interval > 0, "active": s.checkpointActive.Load(), "publish_interval_ms": interval, "completed_cycles": s.checkpointCycles.Load(), "failed_cycles": s.checkpointErrors.Load(), "auto_reclaim_enabled": s.checkpointAutomaticEnabled(), "auto_reclaim_attempts": s.checkpointAutoAttempts.Load(), "auto_reclaim_failures": s.checkpointAutoFailures.Load(), "auto_reclaim_completions": s.checkpointAutoCompletions.Load(), "auto_reclaim_noop": s.checkpointAutoNoop.Load(), "local_budget": func() *config.CheckpointBudget {
			if c := s.cfg.Config.Journal.CheckpointStore; c != nil {
				return c.LocalBudget
			}
			return nil
		}()})
	})
	mux.HandleFunc("GET /internal/chains/{chain}/checkpoint-retention-plan", func(w http.ResponseWriter, r *http.Request) {
		c := s.cfg.Config.Journal.CheckpointStore
		store := s.stores[r.PathValue("chain")]
		if s.closed.Load() || c == nil || c.LocalRetention == nil || store == nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_RETENTION_UNAVAILABLE"})
			return
		}
		ctx, cancel := context.WithTimeout(r.Context(), time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		defer cancel()
		stop := context.AfterFunc(s.checkpointContext, cancel)
		defer stop()
		select {
		case <-ctx.Done():
			write(w, 503, map[string]string{"error": "CHECKPOINT_RETENTION_CANCELLED"})
			return
		case s.checkpointGate <- struct{}{}:
		}
		defer func() { <-s.checkpointGate }()
		boot, e := store.Bootstrap()
		if e != nil || s.cfg.Config.Journal.Transport == "kafka" && !s.canServeReference(ctx, boot.Snapshot.Reference) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_RETENTION_NOT_READY"})
			return
		}
		guard := s.checkpointRetentionGuard(ctx, r.PathValue("chain"), boot)
		remote, e := checkpoint.NewRemote(*c, s.cfg.Config.Journal.SourceAuthTokens[c.BaseURL], s.cfg.Config.Journal.MaxBytes, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_REMOTE_CONFIG"})
			return
		}
		defer remote.Close()
		dir := filepath.Join(s.cfg.Resolve(s.cfg.Config.State.Path), "checkpoints", strings.ReplaceAll(r.PathValue("chain"), ":", "-"))
		plan, e := remote.PlanRetention(dir, boot, *c.LocalRetention, time.Now(), guard)
		if e != nil {
			write(w, 503, map[string]string{"error": "CHECKPOINT_RETENTION_PLAN_REJECTED"})
			return
		}
		if s.cfg.Config.Journal.Transport == "kafka" && (!s.canServeReference(ctx, boot.Snapshot.Reference) || guard() != nil) {
			write(w, 503, map[string]string{"error": "CHECKPOINT_RETENTION_PLAN_REJECTED"})
			return
		}
		write(w, 200, plan)
	})
	s.mountCheckpointReclaim(mux)
	mux.HandleFunc("POST /internal/checkpoints", func(w http.ResponseWriter, r *http.Request) {
		result, code := s.publishCheckpoints(r.Context())
		if code != "" {
			status := 503
			if code == "CHECKPOINT_FAILED" {
				status = 500
			}
			write(w, status, map[string]string{"error": code})
			return
		}
		write(w, 200, result)
	})

	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/internal/") && s.cfg.Token != "" {
			if !s.matchesAPIBearer(r.Header.Get("Authorization")) {
				write(w, 401, map[string]string{"error": "UNAUTHORIZED"})
				return
			}
		}
		mux.ServeHTTP(w, r)
	})
}

// quoteHeadWithBudget lets a caller shorten the configured quote-head request
// lifetime. The timer cancels the request with context.Canceled so provider
// accounting treats an abandoned caller as a cancellation, rather than a
// source failure. Invalid headers are ignored and therefore retain the
// configured request timeout.
func (s *Service) quoteHeadWithBudget(w http.ResponseWriter, r *http.Request) {
	arrived := time.Now()
	budget, ok := quoteHeadBudget(r.Header)
	if !ok {
		s.quoteHead(w, r)
		return
	}
	ctx, cancel := context.WithCancel(r.Context())
	budgetDeadline := arrived.Add(budget)
	deadline := budgetDeadline
	configured := time.Duration(s.cfg.Config.Journal.TimeoutMS) * time.Millisecond
	if configured < budget {
		deadline = arrived.Add(configured)
	}
	var timer *time.Timer
	if parentDeadline, ok := r.Context().Deadline(); ok {
		if parentDeadline.Before(deadline) {
			deadline = parentDeadline
		}
	}
	timer = time.AfterFunc(time.Until(deadline), cancel)
	defer func() {
		if timer != nil {
			timer.Stop()
		}
		cancel()
	}()
	s.quoteHead(w, r.WithContext(quoteHeadDeadlineContext{Context: ctx, deadline: deadline}))
}

// quoteHeadDeadlineContext exposes the caller's cutoff to RPC deadline
// sharing while retaining context.Canceled as the cancellation reason when
// the caller budget expires.
type quoteHeadDeadlineContext struct {
	context.Context
	deadline time.Time
}

func (c quoteHeadDeadlineContext) Deadline() (time.Time, bool) { return c.deadline, true }

func quoteHeadBudget(headers http.Header) (time.Duration, bool) {
	values := headers.Values("x-xone-head-budget-ms")
	if len(values) != 1 {
		return 0, false
	}
	raw := values[0]
	if len(raw) == 0 || len(raw) > 5 || (len(raw) > 1 && raw[0] == '0') {
		return 0, false
	}
	for i := 0; i < len(raw); i++ {
		if raw[i] < '0' || raw[i] > '9' {
			return 0, false
		}
	}
	ms, err := strconv.ParseUint(raw, 10, 64)
	if err != nil || ms == 0 || ms > 60000 {
		return 0, false
	}
	return time.Duration(ms) * time.Millisecond, true
}

func (s *Service) matchesAPIBearer(value string) bool {
	return s.cfg.Token != "" && subtle.ConstantTimeCompare([]byte(value), []byte("Bearer "+s.cfg.Token)) == 1
}

func (s *Service) Close() {
	s.lifecycleMu.Lock()
	if !s.closed.CompareAndSwap(false, true) {
		s.lifecycleMu.Unlock()
		return
	}
	s.started.Store(false)
	if s.runCancel != nil {
		s.runCancel()
	}
	s.lifecycleMu.Unlock()
	s.stopCheckpointWorker()
	if s.rawMaintenance != nil {
		_ = s.rawMaintenance.Close()
	}
	// Every ordinary source is canceled even with raw maintenance disabled.
	// Wait without holding lifecycle, chain or session locks; registered startup,
	// scope/replay calls and workers may still need those locks to unwind.
	s.actorWG.Wait()
	s.operationWG.Wait()
	s.standbyWG.Wait()
	s.closeHistoryLifecycle()
	s.closeRuntimeSources()
	if s.wsCancel != nil {
		s.wsCancel()
		s.wsWG.Wait()
	}
	for _, recorder := range s.rawSources {
		_ = recorder.archive.Close()
	}
	s.sessionsMu.Lock()
	writers := s.sessions
	s.sessions = nil
	s.sessionsMu.Unlock()
	for _, w := range writers {
		w.close()
	}
	if s.control != nil {
		s.control.Close()
	}
	s.recoveryMu.Lock()
	recoveries := s.recoveries
	s.recoveries = nil
	s.recoveryMu.Unlock()
	for _, recovery := range recoveries {
		_ = recovery.Close()
	}
	for _, adapter := range s.adapters {
		if adapter != nil && adapter.Client != nil && adapter.Client.HTTP != nil {
			adapter.Client.HTTP.CloseIdleConnections()
		}
	}
	for _, store := range s.stores {
		store.Close()
	}
	if s.log != nil {
		s.log.Close()
	}
}
