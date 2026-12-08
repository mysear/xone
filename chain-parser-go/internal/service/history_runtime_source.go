package service

import (
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/json"
	"errors"
	"net/http"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

// NewChainHistoryRuntime creates the normal public RPC runner. Call once per
// chain after opening the owner Store, passing the same Scheduler for all chains.
// No RPC occurs here. Start/Tick verification failures persist as retry later.
// The history client keeps its own recorder, archive and DLQ. A dedicated
// endpoint set also owns separate rate budgets and qualification state.
func (s *Service) NewChainHistoryRuntime(key string, scheduler *HistoryScheduler) (*HistoryRuntime, error) {
	return s.newChainHistoryRuntime(key, scheduler, nil)
}

// NewChainHistoryRuntimeForScope opens directly in an admitted/frozen dataset,
// avoiding a transient rebind to the static root config on runner reconstruction.
func (s *Service) NewChainHistoryRuntimeForScope(key string, scheduler *HistoryScheduler, scope config.Chain, expected domain.SnapshotRef) (*HistoryRuntime, error) {
	return s.newChainHistoryRuntime(key, scheduler, &historyScopeBinding{scope, expected})
}

type historyScopeBinding struct {
	Scope    config.Chain
	Expected domain.SnapshotRef
}

func (s *Service) newChainHistoryRuntime(key string, scheduler *HistoryScheduler, binding *historyScopeBinding) (*HistoryRuntime, error) {
	if scheduler == nil {
		return nil, errors.New("HISTORY_SHARED_SCHEDULER_REQUIRED")
	}
	store := s.stores[key]
	if store == nil {
		return nil, errors.New("HISTORY_UNKNOWN_CHAIN")
	}
	var chain config.Chain
	found := false
	for _, ch := range s.cfg.Config.Chains {
		if ch.Key == key {
			chain = ch
			found = true
			break
		}
	}
	if !found {
		return nil, errors.New("HISTORY_UNKNOWN_CHAIN")
	}
	chain, e := freezeHistoryScope(chain)
	if e != nil {
		return nil, e
	}
	var expectedOwner *domain.SnapshotRef
	if binding != nil {
		frozen, err := freezeHistoryScope(binding.Scope)
		if err != nil {
			return nil, err
		}
		if err = validateHistoryScope(frozen, chain); err != nil {
			return nil, err
		}
		chain = frozen
		expected := binding.Expected
		expectedOwner = &expected
	}
	datasetID, e := evm.HistoryDatasetID(chain)
	if e != nil {
		return nil, e
	}
	timeout := time.Duration(s.cfg.Config.Journal.TimeoutMS) * time.Millisecond
	if timeout <= 0 || timeout > 10*time.Second {
		timeout = 10 * time.Second
	}
	queue, e := store.OpenHistoryQueue(reducer.HistoryQueueOptions{Chain: key, DatasetID: datasetID,
		DecoderVersion: evm.HistorySwapDecoderVersion(chain), ExpectedOwner: expectedOwner, ClaimTTL: timeout + 5*time.Second,
		AcceptanceFixedHeight: s.fixedHistoryBlock})
	if e != nil {
		return nil, e
	}
	opts := HistoryRuntimeOptions{Queue: queue, Config: s.cfg.Config.History, Scheduler: scheduler, Timeout: timeout}
	if !opts.Config.Enabled || opts.Config.MaxShare == 0 {
		runtime, e := NewHistoryRuntime(opts)
		if e != nil {
			return nil, e
		}
		runtime.updateScope = historyScopeUpdater(queue, nil, chain)
		return runtime, nil
	}
	endpoints, dedicated := opts.Config.EVMRPCURLs[key]
	if !dedicated {
		endpoints = chain.RPCURLs
	}
	if len(endpoints) == 0 || len(endpoints) > config.MaxEVMHistoryRPCSources || dedicated && len(endpoints) < 2 {
		return nil, errors.New("HISTORY_SOURCE_COUNT_BUDGET")
	}
	maxBytes := s.cfg.Config.Journal.MaxBytes
	if maxBytes <= 0 || maxBytes > 4<<20 {
		maxBytes = 4 << 20
	}
	var client *rpc.Client
	if adapter := s.adapters[key]; !dedicated && adapter != nil && chain.RPCRateLimit != nil {
		client = adapter.Client.WithSeparateReadLimits(timeout, maxBytes)
	} else {
		transport := chain
		transport.RPCURLs = endpoints
		client, e = newChainRPC(transport, timeout, maxBytes)
		if e != nil {
			return nil, e
		}
	}
	limits := ingest.ArchiveLimits{MaxBytes: 64 << 20, MaxRecords: 4096, MaxRecordBytes: 16 << 20, ReservedBytes: 4 << 20, ReservedRecords: 64}
	if raw := s.cfg.Config.Journal.RawEvidence; raw != nil {
		if raw.MaxBytes < limits.MaxBytes {
			limits.MaxBytes = raw.MaxBytes
		}
		if raw.MaxRecords < limits.MaxRecords {
			limits.MaxRecords = raw.MaxRecords
		}
		if raw.MaxRecordBytes < limits.MaxRecordBytes {
			limits.MaxRecordBytes = raw.MaxRecordBytes
		}
		if limits.ReservedBytes >= limits.MaxBytes {
			limits.ReservedBytes = limits.MaxBytes / 8
		}
		if limits.ReservedRecords >= limits.MaxRecords {
			limits.ReservedRecords = limits.MaxRecords / 8
		}
	}
	archive, e := ingest.OpenArchive(filepath.Join(s.cfg.Resolve(s.cfg.Config.State.Path), "history", "raw-evidence", strings.ReplaceAll(key, ":", "-")), limits)
	if e != nil {
		client.HTTP.CloseIdleConnections()
		return nil, e
	}
	source := &historyPublicSource{
		adapter:   evm.Adapter{Client: client, Chain: chain},
		datasetID: datasetID,
		recorder:  newRawRecorder(key, archive),
		queue:     queue,
		maxBytes:  4 * maxBytes,
	}
	source.installNativeHistoryEvidence()
	client.SetHTTPRecorder(source.recordHTTP)
	client.SetTransportFailureRecorder(source.recordTransportFailure)
	opts.ReadFacts = source.read
	opts.RawArchive = archive
	opts.MaxRawPins = 512
	if records := archive.Limits().MaxRecords / 4; records < opts.MaxRawPins {
		opts.MaxRawPins = records
	}
	if opts.MaxRawPins < 1 {
		opts.MaxRawPins = 1
	}
	runtime, e := NewHistoryRuntime(opts)
	if e != nil {
		archive.Close()
		client.HTTP.CloseIdleConnections()
		return nil, e
	}
	runtime.updateScope = historyScopeUpdater(queue, source, chain)
	runtime.rpcSource = "online_endpoints"
	if dedicated {
		runtime.rpcSource = "dedicated_history_endpoints"
	}
	runtime.providerObservations = client.Providers
	if catalog := s.catalogRuntime[key]; catalog != nil && catalog.options.HistoryClient != nil {
		runtime.checkHistoricalFactory = func(ctx context.Context) (bool, error) {
			worked, err := catalog.checkPendingHistoricalFactory(ctx)
			if err != nil && ctx.Err() == nil {
				s.log.Event("warn", "historical_factory_seal_pending", map[string]any{"chain_key": key, "error_code": err.Error()})
			}
			return worked, err
		}
		runtime.beforeRawRelease = func(ctx context.Context, receipt reducer.HistoryRawReceipt) error {
			hints, err := queue.RawCandidates(ctx, receipt)
			if err != nil {
				return err
			}
			for _, hint := range hints {
				if hint.Protocol == historicalFactoryVersion {
					return catalog.retainHistoricalFactory(ctx, archive, receipt)
				}
			}
			return nil
		}
	}
	runtime.afterCommit = func(group string) {
		source.mu.Lock()
		if source.identityPending {
			source.identityReceipt = group
			source.identityPending = false
		}
		source.mu.Unlock()
	}
	runtime.closeSource = func() { client.HTTP.CloseIdleConnections(); _ = archive.Close() }
	return runtime, nil
}

// One source is entered by at most one scheduler worker. All successful response
// bodies and response-limit prefixes, including VerifyEVM and witnesses, share
// an aggregate transfer budget of 4*MaxResponseBytes (<=16MiB).
// Per-response RPC buffers are <=4MiB plus the overflow byte; receipt
// collections are separately bounded by that same per-response cap, with primary
// and one witness live at once. JSON/Go object overhead and transient copy cost
// are bounded by these byte/item limits, not a promise of exact process RSS.
type historyClaimContextKey struct{}
type historyEvidenceContextKey struct{}
type historyStepEvidence struct {
	Parents     []string
	ReplayInput string
	ProofBlocks []domain.BlockRef
}
type historyRawReadKey struct {
	capture *rawCapture
	digest  [sha256.Size]byte
}
type historyPublicSource struct {
	recordMu            sync.Mutex // protects the transfer budget and deduplication across concurrent pinned reads
	identityReceipt     string
	mu                  sync.RWMutex
	adapter             evm.Adapter
	datasetID           string // published together with the frozen adapter under mu
	recorder            *rawRecorder
	queue               *reducer.HistoryQueue
	maxBytes, remaining int
	identityPending     bool // a refresh can only be reused once its raw group is committed
	seen                map[historyRawReadKey]ingest.RawRef
}

func (h *historyPublicSource) record(ctx context.Context, provider, method string, params json.RawMessage, response []byte) error {
	return h.recordHTTP(ctx, provider, method, params, response, http.StatusOK)
}

func (h *historyPublicSource) recordHTTP(ctx context.Context, provider, method string, params json.RawMessage, response []byte, status int) error {
	h.recordMu.Lock()
	defer h.recordMu.Unlock()
	cost := len(params) + len(response)
	if cost > h.remaining {
		return errors.New("HISTORY_SOURCE_BUFFER_BUDGET")
	}
	h.remaining -= cost
	group, _ := ctx.Value(rawCaptureKey{}).(*rawCapture)
	key := historyRawReadKey{capture: group}
	if group != nil {
		digest := sha256.New()
		_ = binary.Write(digest, binary.BigEndian, uint16(status))
		for _, part := range [][]byte{[]byte(provider), []byte(method), params, response} {
			_ = binary.Write(digest, binary.BigEndian, uint64(len(part)))
			_, _ = digest.Write(part)
		}
		copy(key.digest[:], digest.Sum(nil))
		// The earlier exact response is already durable and held by this group.
		// Only raw content/pin ownership is shared; the RPC/re-anchor still executes.
		if ref, ok := h.seen[key]; ok {
			group.mu.Lock()
			defer group.mu.Unlock()
			if group.Sealed || group.Chain != h.recorder.chain {
				return errors.New("RAW_CAPTURE_CLOSED_OR_BUDGET")
			}
			h.recorder.mu.Lock()
			h.recorder.recent = &ref
			h.recorder.mu.Unlock()
			return ctx.Err()
		}
	}
	if e := h.recorder.captureHTTP(ctx, provider, method, params, response, status); e != nil {
		return e
	}
	if group != nil {
		if h.seen == nil {
			h.seen = map[historyRawReadKey]ingest.RawRef{}
		}
		if ref, ok := h.recorder.last(); ok {
			h.seen[key] = ref
		}
	}
	return nil
}

func (h *historyPublicSource) recordTransportFailure(ctx context.Context, provider, method string, params json.RawMessage, failure rpc.TransportFailure) error {
	h.recordMu.Lock()
	defer h.recordMu.Unlock()
	cost := len(params) + len(failure.Phase) + len(failure.Reason)
	if failure.ResponseLimit > 0 {
		// The client reads one byte past the cap to establish overflow.
		cost += failure.ResponseLimit + 1
	}
	if cost > h.remaining {
		return errors.New("HISTORY_SOURCE_BUFFER_BUDGET")
	}
	h.remaining -= cost
	return h.recorder.captureTransportFailure(ctx, provider, method, params, failure)
}

func (h *historyPublicSource) read(ctx context.Context, height uint64) (domain.FactBatch, []reducer.HistoryCandidate, error) {
	ctx = rpc.WithTransportFailureScope(ctx, ctx)
	h.recordMu.Lock()
	h.remaining = h.maxBytes
	h.seen = nil
	h.recordMu.Unlock()
	h.recorder.mu.Lock()
	h.recorder.recent = nil
	h.recorder.mu.Unlock()
	h.mu.RLock()
	adapter := h.adapter
	datasetID := h.datasetID
	pending := h.identityPending
	identityReceipt := h.identityReceipt
	h.mu.RUnlock()
	var batch domain.FactBatch
	claim, claimed := ctx.Value(historyClaimContextKey{}).(reducer.HistoryClaim)
	if claimed && datasetID != claim.DatasetID {
		return batch, nil, reducer.ErrHistoryDataset
	}
	if claimed && height != claim.Height {
		return batch, nil, reducer.ErrHistoryClaim
	}
	if claimed && h.queue != nil {
		check, err := h.queue.ClaimBlockCheck(ctx, claim)
		if err != nil {
			return batch, nil, err
		}
		ctx = evm.WithBlockReferenceCheck(ctx, func(ref domain.BlockRef) error {
			err := check(ref)
			if errors.Is(err, reducer.ErrHistoryParentDiscontinuity) ||
				errors.Is(err, reducer.ErrHistoryTimestampDiscontinuity) ||
				errors.Is(err, reducer.ErrHistoryBaselineAnchor) {
				return errors.Join(evm.ErrPinnedBlockMismatch, err)
			}
			return err
		})
	}
	// Keep prior identity evidence as a parent when refreshing. A local rate
	// limit can preserve eligibility from that earlier verified group.
	if evidence, ok := ctx.Value(historyEvidenceContextKey{}).(*historyStepEvidence); ok && identityReceipt != "" {
		evidence.Parents = []string{identityReceipt}
	}
	var err error
	if pending || identityReceipt == "" {
		h.mu.Lock()
		h.identityPending = true
		h.mu.Unlock()
		err = adapter.Client.VerifyEVM(ctx, adapter.Chain.Key, adapter.Chain.Genesis)
	} else if deadline, bounded := ctx.Deadline(); bounded {
		// Recovery is optional when the current committed identity already
		// qualifies a source. Leave most of the claim deadline for the block.
		refresh, cancel := context.WithTimeout(ctx, time.Until(deadline)/4)
		recovered, refreshErr := adapter.Client.RefreshEVMQuarantined(
			rpc.WithTransportFailureScope(refresh, ctx), adapter.Chain.Key, adapter.Chain.Genesis,
		)
		cancel()
		h.mu.Lock()
		h.identityPending = recovered || errors.Is(refreshErr, rpc.ErrRecordingFailed)
		h.mu.Unlock()
		if errors.Is(refreshErr, context.DeadlineExceeded) && ctx.Err() == nil {
			refreshErr = nil
		}
		err = refreshErr
	}
	var candidates []ingest.FactoryCandidate
	allowUnavailableWitness := adapter.Chain.BlockIntegrity == evm.ChainNativeCommitmentsV2
	if err == nil {
		if until := adapter.Client.ReceiptWitnessRetryAt(time.Now(), allowUnavailableWitness); !until.IsZero() {
			return domain.FactBatch{}, nil, &historySourceCooldown{until: until}
		}
		batch, candidates, err = h.readHistoryProjection(ctx, &adapter, claim, height)
	}
	if err != nil {
		if errors.Is(ctx.Err(), context.Canceled) {
			return domain.FactBatch{}, nil, err
		}
		// Persist only a fixed, non-sensitive code; recorder/DLQ never touch online.
		code := "HISTORY_SOURCE_RETRY"
		if catalogFailure := historyCatalogFailureCode(err); catalogFailure != "" {
			code = catalogFailure
		} else if until := adapter.Client.ReceiptWitnessRetryAt(time.Now(), allowUnavailableWitness); !until.IsZero() && !errors.Is(err, rpc.ErrRecordingFailed) {
			code = historySourceRateLimited
			err = &historySourceCooldown{until: until, cause: err}
		} else if errors.Is(err, errHistoryArchiveReprojection) {
			code = errHistoryArchiveReprojection.Error()
		}
		if e := h.recorder.quarantine(code, "history"); e != nil {
			err = errors.Join(err, e)
		}
		return domain.FactBatch{}, nil, err
	}
	return batch, historyCandidateProjection(candidates), nil
}

func historyCandidateProjection(candidates []ingest.FactoryCandidate) []reducer.HistoryCandidate {
	hints := make([]reducer.HistoryCandidate, 0, len(candidates))
	for _, c := range candidates {
		hints = append(hints, reducer.HistoryCandidate{PoolID: c.Pool, Protocol: c.Version, Token0: c.Token0, Token1: c.Token1, Factory: c.Factory})
	}
	return hints
}

// AddHistorySourceStatus augments the normal authenticated status response.
// The caller owns the map; it must never derive online readiness from history.
func AddHistorySourceStatus(ctx context.Context, status map[string]any, history *HistoryRuntime) {
	if history == nil {
		status["history"] = map[string]any{"enabled": false}
		return
	}
	st, e := history.SourceStatus(ctx)
	status["history"] = st
	if e != nil {
		status["history_status_error"] = "HISTORY_STATUS_UNAVAILABLE"
	}
}

func freezeHistoryScope(chain config.Chain) (config.Chain, error) {
	raw, e := json.Marshal(chain)
	if e != nil || len(raw) > 4<<20 {
		return config.Chain{}, errors.New("HISTORY_SCOPE_BUDGET")
	}
	var frozen config.Chain
	e = json.Unmarshal(raw, &frozen)
	return frozen, e
}

func validateHistoryScope(scope, base config.Chain) error {
	if scope.Key != base.Key || scope.Owner != base.Owner || scope.Assignment != base.Assignment || scope.Genesis != base.Genesis || scope.BlockIntegrity != base.BlockIntegrity {
		return errors.New("HISTORY_SCOPE_IDENTITY")
	}
	a, _ := json.Marshal(scope.RPCURLs)
	b, _ := json.Marshal(base.RPCURLs)
	if string(a) != string(b) || scope.ProofRPCURL != base.ProofRPCURL || scope.ProofRPCBlockNumber != base.ProofRPCBlockNumber ||
		scope.ProofRPCBatchSize != base.ProofRPCBatchSize {
		return errors.New("HISTORY_SCOPE_TRANSPORT_CHANGED")
	}
	return nil
}
func historyScopeUpdater(queue *reducer.HistoryQueue, source *historyPublicSource, base config.Chain) func(context.Context, config.Chain, domain.SnapshotRef) error {
	return func(ctx context.Context, scope config.Chain, expected domain.SnapshotRef) error {
		frozen, e := freezeHistoryScope(scope)
		if e != nil {
			return e
		}
		if e = validateHistoryScope(frozen, base); e != nil {
			return e
		}
		id, e := evm.HistoryDatasetID(frozen)
		if e != nil {
			return e
		}
		if e = queue.BindDataset(ctx, id, evm.HistorySwapDecoderVersion(frozen), expected); e != nil {
			return e
		}
		if source != nil {
			source.mu.Lock()
			source.adapter.Chain = frozen
			source.datasetID = id
			source.installNativeHistoryEvidence()
			source.mu.Unlock()
		}
		return nil
	}
}
